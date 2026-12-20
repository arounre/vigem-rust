//! ViGEmBus device handle and IOCTL helpers.
//!
//! `METHOD_BUFFERED`: input copied at submit; output at IRP completion.
//! Output and OVERLAPPED must outlive the IRP. Input and output must not alias.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(feature = "ds4")]
use crate::internal::ds4_output_router::{Ds4OutputRouter, RouterCore};
use crate::internal::notification_hub::Fanout;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_TIMEOUT, GENERIC_READ, GENERIC_WRITE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
    FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, OVERLAPPED};
use windows::core::{GUID, PCWSTR};

#[cfg(feature = "ds4")]
use crate::controller::ds4::{
    Ds4Notification, Ds4OutputBuffer, Ds4Report, Ds4ReportEx, Ds4SubmitReport, Ds4SubmitReportEx,
};
#[cfg(feature = "x360")]
use crate::controller::x360::{X360Notification, X360Report, XusbSubmitReport};
use crate::error::{BusError, Operation, Win32Error};
use crate::internal::ioctl::*;
use crate::internal::notification_workers::*;
use crate::internal::overlapped::{
    BusHandle, IOCTL_TEARDOWN_TIMEOUT_MS, IoctlBuffers, OverlappedCall, WAIT_POLL_MS,
    ensure_full_transfer,
};
use crate::target::{Target, TargetType};

/// Longest [`Bus::unplug`] waits for the driver to create a pad it has not
/// started yet. On a host busy with 144 plugs at once the longest wait seen
/// was 1.3 s.
const UNPLUG_ENUMERATION_WAIT: Duration = Duration::from_secs(5);
const UNPLUG_ENUMERATION_POLL: Duration = Duration::from_millis(5);

const VIGEM_GUID: GUID = GUID::from_values(
    0x96E42B22,
    0xF5E9,
    0x42F8,
    [0xB0, 0x43, 0xED, 0x0F, 0x93, 0x2F, 0x01, 0x4F],
);

/// Mirrors `VIGEM_COMMON_VERSION` in ViGEmBusShared.h.
const VIGEM_COMMON_VERSION: u32 = 0x0001;

// SetupAPI detail struct needs align >= 4; `Vec<u32>` provides that.
const _: () = assert!(
    core::mem::align_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() <= core::mem::align_of::<u32>()
);

/// SetupAPI `cbSize` (not always Rust `size_of` on 32-bit).
///
/// C packing: 8 on x64, 6 on x86; the `windows` crate type is 8 on both.
/// Passing 8 on i686 fails with `ERROR_INVALID_USER_BUFFER`.
#[cfg(target_pointer_width = "64")]
const DETAIL_DATA_CB_SIZE: u32 = wire_size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();

/// See the 64-bit definition above for the SetupAPI packing rationale.
#[cfg(target_pointer_width = "32")]
const DETAIL_DATA_CB_SIZE: u32 = {
    // DevicePath is a single WCHAR at offset 4; no padding under pshpack1.
    // Values are tiny (4 + 2); the u32 cast is lossless on every pointer width.
    #[allow(clippy::cast_possible_truncation)]
    {
        (core::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath) as u32)
            + (core::mem::size_of::<u16>() as u32)
    }
};

#[cfg(not(any(target_pointer_width = "32", target_pointer_width = "64")))]
compile_error!(
    "DETAIL_DATA_CB_SIZE is only defined for 32-bit and 64-bit targets; \
     SetupAPI packing is unknown on this pointer width"
);

#[cfg(target_pointer_width = "64")]
const _: () = assert!(DETAIL_DATA_CB_SIZE == 8);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(DETAIL_DATA_CB_SIZE == 6);

/// Access denied wins; else `VersionMismatch` if `CHECK_VERSION` failed with
/// `ERROR_NOT_SUPPORTED` (see [`Win32Error::is_version_mismatch`]); else `BusNotFound` (with
/// last error if an interface was seen).
fn classify_connect_failure(
    saw_interface: bool,
    version_mismatch: bool,
    last_error: Option<Win32Error>,
) -> BusError {
    const ERROR_ACCESS_DENIED: u32 = 5;
    if let Some(e) = last_error
        && e.win32_code() == Some(ERROR_ACCESS_DENIED)
    {
        return BusError::AccessDenied {
            operation: Operation::OPEN_BUS,
            serial_no: None,
        };
    }
    if version_mismatch {
        BusError::VersionMismatch {
            requested: VIGEM_COMMON_VERSION,
        }
    } else if saw_interface {
        BusError::BusNotFound { source: last_error }
    } else {
        BusError::BusNotFound { source: None }
    }
}

/// Open the bus device at `path` (NUL-terminated UTF-16) for overlapped I/O.
fn open_device(path: &[u16]) -> windows::core::Result<windows::Win32::Foundation::HANDLE> {
    debug_assert_eq!(path.last(), Some(&0), "device path must be NUL-terminated");
    // SAFETY: `path` is NUL-terminated and outlives the call.
    unsafe {
        CreateFileW(
            PCWSTR::from_raw(path.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL
                | FILE_FLAG_NO_BUFFERING
                | FILE_FLAG_WRITE_THROUGH
                | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
}

/// Send `CHECK_VERSION` on a newly opened handle.
fn check_version(bus: &Arc<BusHandle>) -> windows::core::Result<()> {
    let version = CheckVersion {
        size: wire_size_of::<CheckVersion>(),
        version: VIGEM_COMMON_VERSION,
    };
    // SAFETY: `version` lives for the call; no output buffer.
    unsafe {
        OverlappedCall::ioctl_sync(
            bus,
            IOCTL_VIGEM_CHECK_VERSION,
            core::ptr::from_ref(&version).cast::<c_void>(),
            version.size,
            core::ptr::null_mut(),
            0,
        )
    }
    .map(|_| ())
}

/// One client's connection to ViGEmBus. Clones share the same state.
#[derive(Clone)]
pub(crate) struct Bus {
    inner: Arc<BusShared>,
}

struct BusShared {
    /// The client's main handle: plug, unplug, reports, per-pad notifications.
    handle: Arc<BusHandle>,
    /// Instance id of the ViGEmBus device node `handle` was opened on
    /// (NUL-terminated UTF-16). `None` if it could not be read - serial
    /// discovery then degrades to [`crate::SerialDiscovery::Off`].
    devnode_id: Option<Vec<u16>>,
    /// Device interface path `handle` was opened with (NUL-terminated UTF-16),
    /// kept so a second handle to the same bus device can be opened.
    /// `None` only in unit tests.
    #[cfg(feature = "ds4")]
    device_path: Option<Vec<u16>>,
    #[cfg(feature = "ds4")]
    ds4_output: Mutex<Ds4OutputSlot>,
    /// Pads plugged on this handle that the driver had not confirmed started
    /// when [`Bus::plug`] returned. [`Bus::unplug`] waits for these to exist.
    unstarted: Mutex<HashMap<u32, TargetType>>,
}

/// The DS4 await-output router and the bus handle it listens on.
///
/// The listener does not use the client's main handle. It has its own, which
/// is replaced by a newly opened one at every DS4 plug while no router is
/// running; see `ds4_output_router` for the driver behaviour behind this.
#[cfg(feature = "ds4")]
#[derive(Default)]
struct Ds4OutputSlot {
    /// The one router for this client (the driver queues the await-output
    /// IOCTL per file object, not per pad).
    router: std::sync::Weak<Ds4OutputRouter>,
    /// Handle the current or next router listens on. `None` until the first
    /// DS4 plug or raw subscription, or if opening it failed.
    handle: Option<Arc<BusHandle>>,
}

impl Bus {
    fn new(
        handle: Arc<BusHandle>,
        devnode_id: Option<Vec<u16>>,
        #[cfg_attr(not(feature = "ds4"), allow(unused_variables))] device_path: Option<Vec<u16>>,
    ) -> Self {
        Self {
            inner: Arc::new(BusShared {
                handle,
                devnode_id,
                #[cfg(feature = "ds4")]
                device_path,
                #[cfg(feature = "ds4")]
                ds4_output: Mutex::new(Ds4OutputSlot::default()),
                unstarted: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Driver-free bus with a null handle and no device path.
    #[cfg(test)]
    pub(crate) fn null_for_tests() -> Self {
        Self::new(
            Arc::new(BusHandle::new(windows::Win32::Foundation::HANDLE::default())),
            None,
            None,
        )
    }

    /// The main handle, for calls that keep the device open across an IOCTL.
    #[inline]
    pub(crate) fn handle(&self) -> &Arc<BusHandle> {
        &self.inner.handle
    }

    /// For serial discovery so the PnP walk can run without holding the client mutex.
    #[inline]
    pub(crate) fn devnode_id_cloned(&self) -> Option<Vec<u16>> {
        self.inner.devnode_id.clone()
    }
}

/// `*const OVERLAPPED` wrapper so the worker slot is `Send`.
///
/// Used only as `CancelIoEx`'s `lpOverlapped` identity - never dereferenced.
#[derive(Clone, Copy)]
struct SendOverlappedPtr(*const OVERLAPPED);

// SAFETY: published only while the worker's boxed `OverlappedCall` is alive with an
// outstanding IRP; cleared under the same mutex before that call drops.
unsafe impl Send for SendOverlappedPtr {}

/// Worker shutdown flag and in-flight OVERLAPPED under one lock.
///
/// Lock spans check -> submit -> publish so Drop always sees a cancel target.
struct WorkerSlot {
    shutdown: bool,
    overlapped: Option<SendOverlappedPtr>,
}

/// Shared by the notification worker and its handle (`Arc<BusHandle>` for cancel).
struct WorkerState {
    slot: Mutex<WorkerSlot>,
    bus: Arc<BusHandle>,
}

/// Slot mutex; recover from poison so Drop can always join.
fn lock_slot(state: &WorkerState) -> std::sync::MutexGuard<'_, WorkerSlot> {
    state.slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// Notification worker. Drop: shutdown, cancel, join.
pub(crate) struct NotificationWorkerHandle {
    state: Arc<WorkerState>,
    join: Option<JoinHandle<()>>,
}

impl Drop for NotificationWorkerHandle {
    fn drop(&mut self) {
        {
            let mut slot = lock_slot(&self.state);
            slot.shutdown = true;

            if let Some(SendOverlappedPtr(ptr)) = slot.overlapped
                && !ptr.is_null()
            {
                // SAFETY: `state.bus` keeps the device handle open (only
                // BusHandle::drop closes it). `ptr` is the worker's live OVERLAPPED;
                // the worker cannot free it while we hold the slot lock.
                unsafe {
                    let _ = CancelIoEx(self.state.bus.handle, Some(ptr));
                }
            }
        } // release slot lock before join

        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Where a notification worker sends results, and when it should stop.
pub(crate) trait NotificationSink<N>: Send + Sync + 'static {
    /// Hand over one completion. `false` => nobody is listening; stop.
    fn deliver(&self, item: Result<N, BusError>) -> bool;
    /// `true` => stop and cancel the in-flight IRP. Called before every
    /// re-arm and at least every [`WAIT_POLL_MS`] while waiting; may do
    /// housekeeping. Called under the worker's slot lock: never take a lock
    /// here that is held while dropping a [`NotificationWorkerHandle`].
    fn should_stop(&self) -> bool;
    /// Worker exited: disconnect every receiver.
    fn close(&self);
}

impl<N, S: NotificationSink<N> + ?Sized> NotificationSink<N> for Arc<S> {
    fn deliver(&self, item: Result<N, BusError>) -> bool {
        (**self).deliver(item)
    }
    fn should_stop(&self) -> bool {
        (**self).should_stop()
    }
    fn close(&self) {
        (**self).close();
    }
}

/// One pad, one kind: deliver to its fan-out; stop when the pad dies.
///
/// `alive` is the target's shared liveness flag, cleared under the client
/// mutex on unplug, so the worker never re-arms against a recycled serial.
pub(crate) struct PadSink<N> {
    pub(crate) fanout: Arc<Fanout<N>>,
    pub(crate) alive: Arc<AtomicBool>,
}

impl<N: Clone + Send + 'static> NotificationSink<N> for PadSink<N> {
    fn deliver(&self, item: Result<N, BusError>) -> bool {
        self.fanout.deliver(item)
    }
    fn should_stop(&self) -> bool {
        !self.alive.load(Ordering::Acquire)
    }
    fn close(&self) {
        self.fanout.close();
    }
}

/// What [`Bus::plug`] learned about the host having started the new pad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlugReadiness {
    /// `IOCTL_VIGEM_WAIT_DEVICE_READY` succeeded: the driver saw the host's
    /// start-up traffic (LED packet for XUSB, report-descriptor fetch for DS4).
    Confirmed,
    /// The driver did not confirm it, so `wait_for_ready` has to find out
    /// itself. Either the wait IOCTL is not implemented, or the driver's own
    /// 1 s wait for the host ran out (see [`readiness_after_wait_error`]).
    Unknown,
}

/// What a failed `WAIT_DEVICE_READY` means for the plug: `Some(Unknown)` keeps
/// the pad and leaves the decision to `wait_for_ready`; `None` fails the plug.
fn readiness_after_wait_error(err: &windows::core::Error) -> Option<PlugReadiness> {
    let err = Win32Error::from_hresult(err.code().0);
    (err.is_wait_device_ready_unsupported() || err.is_wait_device_ready_driver_timeout())
        .then_some(PlugReadiness::Unknown)
}

#[inline]
fn map_ioctl(
    operation: Operation,
    serial_no: Option<u32>,
) -> impl FnOnce(windows::core::Error) -> BusError {
    move |source| BusError::from_ioctl(operation, serial_no, source)
}

/// Consecutive transient failures before ending a notification subscription.
const NOTIFICATION_MAX_CONSECUTIVE_FAILURES: u32 = 8;

impl Bus {
    pub(crate) fn connect() -> Result<Self, BusError> {
        // SAFETY: static ViGEm GUID; present device interfaces only.
        let devices = unsafe {
            SetupDiGetClassDevsW(
                Some(&VIGEM_GUID as *const _),
                None,
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .map_err(BusError::enumeration)?;

        struct DevInfoGuard(HDEVINFO);
        impl Drop for DevInfoGuard {
            fn drop(&mut self) {
                // SAFETY: sole owner from SetupDiGetClassDevsW.
                unsafe {
                    let _ = SetupDiDestroyDeviceInfoList(self.0);
                }
            }
        }
        let _guard = DevInfoGuard(devices);

        let mut saw_interface = false;
        let mut version_mismatch = false;
        let mut last_error: Option<Win32Error> = None;

        for iface_result in DeviceInterfaceIterator::new(devices) {
            let iface = match iface_result {
                Ok(iface) => iface,
                Err(e) => {
                    // Systemic enum failure; keep for BusNotFound.
                    last_error = Some(Win32Error::from(e));
                    break;
                }
            };
            saw_interface = true;

            let mut needed: u32 = 0;
            // SAFETY: size probe only; no detail buffer. Failure often means
            // ERROR_INSUFFICIENT_BUFFER with `needed` filled - that is success for us.
            let probe_result = unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    devices,
                    &iface as *const _,
                    None,
                    0,
                    Some(&mut needed as *mut _),
                    None,
                )
            };

            if needed == 0 {
                // No size means the probe really failed; keep why for BusNotFound.
                // (An `Ok` with zero size should not happen; leave last_error as is.)
                if let Err(e) = probe_result {
                    last_error = Some(Win32Error::from(e));
                }
                continue;
            }

            let words = (needed as usize).div_ceil(core::mem::size_of::<u32>());
            let mut buf: Vec<u32> = vec![0u32; words];
            let detail_ptr = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();

            // Capture this interface's device node (multiple ViGEmBus forks can coexist).
            // `cbSize` is Rust `size_of` for SP_DEVINFO_DATA, not DETAIL_DATA_CB_SIZE.
            let mut devinfo = SP_DEVINFO_DATA {
                cbSize: u32::try_from(core::mem::size_of::<SP_DEVINFO_DATA>())
                    .expect("SP_DEVINFO_DATA size fits u32"),
                ..Default::default()
            };

            // SAFETY: `buf` is >= `needed` and 4-byte aligned (`Vec<u32>`); set `cbSize`
            // first to the C packing size, not Rust `size_of`.
            let fill_result = unsafe {
                let cb_size_ptr = &raw mut (*detail_ptr).cbSize;
                *cb_size_ptr = DETAIL_DATA_CB_SIZE;
                SetupDiGetDeviceInterfaceDetailW(
                    devices,
                    &iface as *const _,
                    Some(detail_ptr),
                    needed,
                    Some(&mut needed as *mut _),
                    Some(&raw mut devinfo),
                )
            };
            if let Err(e) = fill_result {
                last_error = Some(Win32Error::from(e));
                continue;
            }

            // Copy the path out of the Vec allocation (not through DevicePath's
            // [u16; 1] field, which only carries 2-byte provenance).
            let path_offset = core::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
            let path_capacity = (core::mem::size_of_val(buf.as_slice()) - path_offset)
                / core::mem::size_of::<u16>();
            // SAFETY: `path_capacity` u16s starting at `path_offset` lie inside
            // `buf`, which SetupAPI filled; the offset is 2-byte aligned.
            let path_units = unsafe {
                core::slice::from_raw_parts(
                    buf.as_ptr().cast::<u8>().add(path_offset).cast::<u16>(),
                    path_capacity,
                )
            };
            let path_len = path_units
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(path_capacity);
            let mut device_path = path_units[..path_len].to_vec();
            device_path.push(0);

            let handle = match open_device(&device_path) {
                Ok(h) => h,
                Err(e) => {
                    last_error = Some(Win32Error::from(e));
                    continue;
                }
            };

            // Wrap immediately so the version-check IOCTL can hold Arc like every other call.
            let candidate = Arc::new(BusHandle::new(handle));

            match check_version(&candidate) {
                Ok(()) => {
                    // Best-effort: failure degrades serial discovery to Off.
                    let devnode_id =
                        crate::internal::devnode::read_device_instance_id(devinfo.DevInst).ok();
                    return Ok(Bus::new(candidate, devnode_id, Some(device_path)));
                }
                Err(e) => {
                    let e = Win32Error::from(e);
                    // Only the driver's real mismatch status counts; a timeout or a
                    // device that vanished mid-connect surfaces as BusNotFound.
                    version_mismatch |= e.is_version_mismatch();
                    last_error = Some(e);
                }
            }
        }

        Err(classify_connect_failure(
            saw_interface,
            version_mismatch,
            last_error,
        ))
    }

    /// Plug `target` at `serial_no`, then ask the driver to wait for the host.
    ///
    /// Returns whether the driver confirmed the host has started the pad
    /// (see [`PlugReadiness`]). A missing wait IOCTL or the driver's own 1 s
    /// wait running out is not fatal: the pad stays plugged as `Unknown`.
    /// Any other wait failure unplugs the pad and fails.
    ///
    /// If `PLUGIN_TARGET` times out locally, the driver may still have created
    /// the pad, so a best-effort unplug is issued before returning the error.
    /// The caller holds `serial_no` reserved until this returns.
    pub(crate) fn plug(&self, target: &Target, serial_no: u32) -> Result<PlugReadiness, BusError> {
        // Before the pad exists, so nothing the host sends to it is lost.
        #[cfg(feature = "ds4")]
        if target.kind == crate::target::TargetType::DualShock4 {
            self.discard_stale_ds4_output();
        }

        let plugin = PluginTarget {
            size: wire_size_of::<PluginTarget>(),
            serial_no,
            target_type: target.kind,
            vendor_id: target.vendor_id,
            product_id: target.product_id,
        };

        // SAFETY: stack-local input; no output.
        let plugin_result = unsafe {
            OverlappedCall::ioctl_sync(
                self.handle(),
                IOCTL_VIGEM_PLUGIN_TARGET,
                core::ptr::from_ref(&plugin).cast::<c_void>(),
                plugin.size,
                core::ptr::null_mut(),
                0,
            )
        };
        if let Err(e) = plugin_result {
            if Win32Error::from_hresult(e.code().0).is_local_ioctl_timeout() {
                // The call has been cancelled and drained by now; if the driver
                // created the pad anyway, nobody would own it. Unplug only
                // touches this handle's pads, and the serial is still ours.
                self.unstarted().insert(serial_no, target.kind);
                let _ = self.unplug(serial_no);
            }
            return Err(BusError::from_ioctl(
                Operation::PLUGIN_TARGET,
                Some(serial_no),
                e,
            ));
        }

        // Until the driver confirms the pad, unplug has to wait for it to exist.
        self.unstarted().insert(serial_no, target.kind);

        let wait_ready = WaitDeviceReady {
            size: wire_size_of::<WaitDeviceReady>(),
            serial_no,
        };

        // SAFETY: stack-local input; no output.
        let wait_result = unsafe {
            OverlappedCall::ioctl_sync(
                self.handle(),
                IOCTL_VIGEM_WAIT_DEVICE_READY,
                core::ptr::from_ref(&wait_ready).cast::<c_void>(),
                wait_ready.size,
                core::ptr::null_mut(),
                0,
            )
        };

        match wait_result {
            Ok(_) => {
                self.unstarted().remove(&serial_no);
                Ok(PlugReadiness::Confirmed)
            }
            Err(e) => {
                if let Some(readiness) = readiness_after_wait_error(&e) {
                    return Ok(readiness);
                }
                let _ = self.unplug(serial_no);
                Err(BusError::from_ioctl(
                    Operation::WAIT_DEVICE_READY,
                    Some(serial_no),
                    e,
                ))
            }
        }
    }

    fn unstarted(&self) -> std::sync::MutexGuard<'_, HashMap<u32, TargetType>> {
        self.inner
            .unstarted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wait until the driver has created pad `serial_no`.
    ///
    /// A plugged pad does not exist in the driver until Windows has enumerated
    /// it. Until then a submit answers "no such device", so a neutral report
    /// is used as the probe; any other answer means the pad is there.
    ///
    /// Fails with `ERROR_TIMEOUT` if the pad is still missing after
    /// [`UNPLUG_ENUMERATION_WAIT`].
    fn wait_until_enumerated(
        &self,
        serial_no: u32,
        kind: TargetType,
    ) -> Result<(), windows::core::Error> {
        let mut call = OverlappedCall::new(Arc::clone(self.handle()))?;
        let deadline = Instant::now() + UNPLUG_ENUMERATION_WAIT;
        loop {
            let probe = match kind {
                #[cfg(feature = "x360")]
                TargetType::Xbox360 => {
                    self.update_x360_on(&mut call, serial_no, &X360Report::default())
                }
                #[cfg(feature = "ds4")]
                TargetType::DualShock4 => {
                    self.update_ds4_on(&mut call, serial_no, &Ds4Report::default())
                }
                #[allow(unreachable_patterns)]
                _ => return Ok(()),
            };
            if !matches!(probe, Err(BusError::DeviceGone { .. })) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(ERROR_TIMEOUT.to_hresult().into());
            }
            std::thread::sleep(UNPLUG_ENUMERATION_POLL);
        }
    }

    /// Unplug pad `serial_no` if this handle plugged it.
    ///
    /// The driver's unplug, and its clean-up when the handle closes, only see
    /// pads Windows has already enumerated. For a pad that is still on its way
    /// both do nothing, and the unplug IOCTL still succeeds. A pad the driver
    /// did not confirm at plug is therefore waited for first, which can take up
    /// to [`UNPLUG_ENUMERATION_WAIT`] on top of the IOCTL itself.
    ///
    /// If that wait fails, the unplug is still sent in case the pad has just
    /// appeared, but the wait's error is returned: the driver's success would
    /// not mean the pad is gone.
    pub(crate) fn unplug(&self, serial_no: u32) -> Result<(), BusError> {
        let unstarted = self.unstarted().remove(&serial_no);
        let enumerated = match unstarted {
            Some(kind) => self.wait_until_enumerated(serial_no, kind),
            None => Ok(()),
        };

        let unplug = UnPlugTarget {
            size: wire_size_of::<UnPlugTarget>(),
            serial_no,
        };

        // SAFETY: stack-local input; no output. Teardown-bounded so Drop cannot hang.
        unsafe {
            OverlappedCall::ioctl_sync_timeout(
                self.handle(),
                IOCTL_VIGEM_UNPLUG_TARGET,
                core::ptr::from_ref(&unplug).cast::<c_void>(),
                unplug.size,
                core::ptr::null_mut(),
                0,
                IOCTL_TEARDOWN_TIMEOUT_MS,
            )
        }
        .map_err(map_ioctl(Operation::UNPLUG_TARGET, Some(serial_no)))?;

        enumerated.map_err(map_ioctl(Operation::UNPLUG_TARGET, Some(serial_no)))
    }

    #[cfg(feature = "x360")]
    pub(crate) fn update_x360_on(
        &self,
        call: &mut OverlappedCall,
        serial_no: u32,
        report: &X360Report,
    ) -> Result<(), BusError> {
        let submit_report = XusbSubmitReport {
            size: wire_size_of::<XusbSubmitReport>(),
            serial_no,
            report: *report,
        };

        // SAFETY: stack-local input; no output; `call` address-stable for the call.
        unsafe {
            call.ioctl(
                IOCTL_XUSB_SUBMIT_REPORT,
                core::ptr::from_ref(&submit_report).cast::<c_void>(),
                submit_report.size,
                core::ptr::null_mut(),
                0,
            )
        }
        .map_err(map_ioctl(Operation::XUSB_SUBMIT_REPORT, Some(serial_no)))?;

        Ok(())
    }

    /// One-shot submit (allocates event) for tests without a handle.
    #[cfg(all(test, feature = "x360"))]
    pub(crate) fn update_x360(&self, serial_no: u32, report: &X360Report) -> Result<(), BusError> {
        let mut call = OverlappedCall::new(Arc::clone(self.handle()))
            .map_err(map_ioctl(Operation::CREATE_EVENT_W, Some(serial_no)))?;
        self.update_x360_on(&mut call, serial_no, report)
    }

    #[cfg(feature = "ds4")]
    pub(crate) fn update_ds4_on(
        &self,
        call: &mut OverlappedCall,
        serial_no: u32,
        report: &Ds4Report,
    ) -> Result<(), BusError> {
        let submit_report = Ds4SubmitReport::new(serial_no, report);

        // SAFETY: stack-local input; no output; `call` address-stable for the call.
        unsafe {
            call.ioctl(
                IOCTL_DS4_SUBMIT_REPORT,
                core::ptr::from_ref(&submit_report).cast::<c_void>(),
                submit_report.size,
                core::ptr::null_mut(),
                0,
            )
        }
        .map_err(map_ioctl(Operation::DS4_SUBMIT_REPORT, Some(serial_no)))?;

        Ok(())
    }

    #[cfg(feature = "ds4")]
    pub(crate) fn update_ds4_ex_on(
        &self,
        call: &mut OverlappedCall,
        serial_no: u32,
        report: &Ds4ReportEx,
    ) -> Result<(), BusError> {
        let submit_report = Ds4SubmitReportEx {
            size: wire_size_of::<Ds4SubmitReportEx>(),
            serial_no,
            report: *report,
        };

        // Same IOCTL as basic DS4; driver picks format by Size.
        // SAFETY: stack-local input; no output; `call` address-stable for the call.
        unsafe {
            call.ioctl(
                IOCTL_DS4_SUBMIT_REPORT,
                core::ptr::from_ref(&submit_report).cast::<c_void>(),
                submit_report.size,
                core::ptr::null_mut(),
                0,
            )
        }
        .map_err(map_ioctl(Operation::DS4_SUBMIT_REPORT_EX, Some(serial_no)))?;

        Ok(())
    }

    /// Spawn a notification worker delivering into `sink`.
    ///
    /// `serial_no` goes into the request and error context; `None` sends
    /// serial `0` (bus-wide requests) and reports errors without a serial.
    pub(crate) fn spawn_notification_thread<W, S>(
        &self,
        serial_no: Option<u32>,
        sink: S,
    ) -> Result<NotificationWorkerHandle, BusError>
    where
        W: NotificationWorker,
        S: NotificationSink<W::Notification>,
    {
        Self::spawn_notification_thread_on::<W, S>(Arc::clone(self.handle()), serial_no, sink)
    }

    /// [`spawn_notification_thread`](Self::spawn_notification_thread) on an
    /// explicit bus handle.
    fn spawn_notification_thread_on<W, S>(
        bus: Arc<BusHandle>,
        serial_no: Option<u32>,
        sink: S,
    ) -> Result<NotificationWorkerHandle, BusError>
    where
        W: NotificationWorker,
        S: NotificationSink<W::Notification>,
    {
        let state = Arc::new(WorkerState {
            slot: Mutex::new(WorkerSlot {
                shutdown: false,
                overlapped: None,
            }),
            bus: Arc::clone(&bus),
        });
        let state_thread = Arc::clone(&state);

        let (sync_tx, sync_rx) = mpsc::channel::<Result<(), BusError>>();

        // Named so the worker is identifiable in debuggers; `Builder::spawn`
        // returns an error instead of panicking when the OS refuses a thread.
        let thread_name = match serial_no {
            Some(n) => format!("vigem-notify-{n}"),
            None => "vigem-notify-bus".to_owned(),
        };
        let builder = std::thread::Builder::new().name(thread_name);
        let spawn_result = builder.spawn(move || {
            let serial = serial_no;
            let op = W::OPERATION;

            // Fail fast before acknowledging startup so the spawner sees CreateEventW errors.
            let mut io = match IoctlBuffers::new(
                Arc::clone(&bus),
                Box::new(W::create_request(serial_no.unwrap_or(0))),
                Box::default(),
            ) {
                Ok(io) => io,
                Err(e) => {
                    let _ = sync_tx.send(Err(BusError::from_ioctl(op, serial, e)));
                    return;
                }
            };
            let req_size = wire_size_of::<W::Request>();

            if sync_tx.send(Ok(())).is_err() {
                let _ = io.finish();
                return;
            }

            let mut consecutive_failures: u32 = 0;

            let should_stop = |state: &WorkerState| lock_slot(state).shutdown || sink.should_stop();

            loop {
                if should_stop(&state_thread) {
                    break;
                }

                // Drain any leftover IRP before touching buffers it may still own.
                // `wait_cancellable` can leave `pending` set on abort or when
                // GetOverlappedResult fails while Internal is still STATUS_PENDING;
                // zeroing the shared `response` box in that state is a write-race.
                if let Err(e) = io.call().reset() {
                    let _ = sink.deliver(Err(BusError::from_ioctl(op, serial, e)));
                    break;
                }

                // Clear stale bytes so a prior short transfer cannot surface later.
                *io.response_mut() = W::Request::default();

                let submit = {
                    let mut slot = lock_slot(&state_thread);
                    if slot.shutdown || sink.should_stop() {
                        break;
                    }

                    let in_ptr = io.request_as_void();
                    let out_ptr = io.response_as_void_mut();
                    // SAFETY: distinct heap in/out owned by `io`; both outlive the IRP.
                    let r = unsafe {
                        io.call()
                            .submit(W::IOCTL_CODE, in_ptr, req_size, out_ptr, req_size)
                    };

                    if r.is_ok() {
                        // Publish for CancelIoEx even on sync completion.
                        slot.overlapped = Some(SendOverlappedPtr(io.call().overlapped_ptr()));
                    }
                    r
                };

                // Poll so shutdown and target death are seen even if CancelIoEx never completes.
                let outcome = match submit {
                    Ok(()) => {
                        match io
                            .call()
                            .wait_cancellable(WAIT_POLL_MS, || should_stop(&state_thread))
                        {
                            Ok(transferred) => ensure_full_transfer(transferred, W::MIN_TRANSFER)
                                .map(|()| transferred),
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                };

                let stop = {
                    let mut slot = lock_slot(&state_thread);
                    slot.overlapped = None;
                    slot.shutdown || sink.should_stop()
                };

                if stop {
                    break;
                }

                match outcome {
                    Ok(_) => {
                        consecutive_failures = 0;
                        let notification = W::process_response(io.response());
                        if !sink.deliver(Ok(notification)) {
                            break;
                        }
                    }
                    Err(e) => {
                        let bus_err = BusError::from_ioctl(op, serial, e);
                        // Drop cancel / target death: exit without sending ABORTED.
                        if bus_err
                            .win32_source()
                            .is_some_and(Win32Error::is_operation_aborted)
                        {
                            break;
                        }

                        if bus_err.is_fatal_notification_error() {
                            let _ = sink.deliver(Err(bus_err));
                            break;
                        }

                        consecutive_failures = consecutive_failures.saturating_add(1);
                        if consecutive_failures >= NOTIFICATION_MAX_CONSECUTIVE_FAILURES {
                            let _ = sink.deliver(Err(bus_err));
                            break;
                        }
                    }
                }
            }

            lock_slot(&state_thread).overlapped = None;

            let _ = io.finish();
            // Every receiver sees `Disconnected` once the worker exits.
            sink.close();
        });

        let join = spawn_result.map_err(|e| BusError::Ioctl {
            operation: Operation::from_static("spawn notification worker"),
            serial_no,
            source: e.raw_os_error().map_or_else(
                || Win32Error::from_hresult(windows::Win32::Foundation::E_FAIL.0),
                |code| Win32Error::from_win32(code as u32),
            ),
        })?;

        match sync_rx.recv() {
            Ok(Ok(())) => Ok(NotificationWorkerHandle {
                state,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = join.join();
                // Synthetic status: thread panicked before acknowledging startup.
                // Keep as unclassified Ioctl (not a driver HRESULT).
                Err(BusError::Ioctl {
                    operation: W::OPERATION,
                    serial_no,
                    source: Win32Error::from_hresult(windows::Win32::Foundation::E_FAIL.0),
                })
            }
        }
    }

    #[cfg(feature = "x360")]
    pub(crate) fn start_x360_notification_thread(
        &self,
        serial_no: u32,
        alive: Arc<AtomicBool>,
        fanout: Arc<Fanout<X360Notification>>,
    ) -> Result<NotificationWorkerHandle, BusError> {
        self.spawn_notification_thread::<X360NotificationWorker, _>(
            Some(serial_no),
            PadSink { fanout, alive },
        )
    }

    #[cfg(feature = "ds4")]
    pub(crate) fn start_ds4_notification_thread(
        &self,
        serial_no: u32,
        alive: Arc<AtomicBool>,
        fanout: Arc<Fanout<Ds4Notification>>,
    ) -> Result<NotificationWorkerHandle, BusError> {
        self.spawn_notification_thread::<Ds4NotificationWorker, _>(
            Some(serial_no),
            PadSink { fanout, alive },
        )
    }

    /// Route this handle's DS4 raw output for `serial_no` into `fanout`,
    /// starting the bus-wide await-output worker if none is running.
    ///
    /// The returned router must be kept alive for as long as the route is
    /// wanted (see `Ds4OutputRoute`).
    #[cfg(feature = "ds4")]
    pub(crate) fn add_ds4_output_route(
        &self,
        serial_no: u32,
        alive: Arc<AtomicBool>,
        fanout: Arc<Fanout<Ds4OutputBuffer>>,
    ) -> Result<Arc<Ds4OutputRouter>, BusError> {
        // Held across "upgrade or create" so two threads cannot start two routers.
        let mut slot = self.lock_ds4_output();

        if let Some(router) = slot.router.upgrade()
            && router.add_route(serial_no, Arc::clone(&alive), Arc::clone(&fanout))
        {
            return Ok(router);
        }

        // None running, or the old one is shutting down: start fresh with this
        // route already in place so the worker never sees an empty table.
        //
        // It listens on the output handle from the last DS4 plug, which holds
        // what the host has sent since then. If there is none (opening it
        // failed at plug), open one now: that loses this pad's earlier output,
        // but cannot replay another pad's.
        let listen_on = if let Some(handle) = &slot.handle {
            Arc::clone(handle)
        } else if let Some(opened) = self.open_ds4_output_handle() {
            let handle = opened?;
            slot.handle = Some(Arc::clone(&handle));
            handle
        } else {
            // No device path (unit tests): the main handle. Not stored in the
            // slot, which holds only handles opened for the listener.
            Arc::clone(self.handle())
        };
        let core = Arc::new(RouterCore::default());
        let inserted = core.insert(serial_no, alive, fanout);
        debug_assert!(inserted, "fresh router core must accept a route");
        let worker = Self::spawn_notification_thread_on::<Ds4OutputWorker, _>(
            listen_on,
            None,
            Arc::clone(&core),
        )?;
        let router = Arc::new(Ds4OutputRouter::new(core, worker));
        slot.router = Arc::downgrade(&router);
        Ok(router)
    }

    #[cfg(feature = "ds4")]
    fn lock_ds4_output(&self) -> std::sync::MutexGuard<'_, Ds4OutputSlot> {
        self.inner
            .ds4_output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Open another handle to this bus device for the DS4 output listener.
    ///
    /// `None` if this bus has no recorded device path (unit tests).
    #[cfg(feature = "ds4")]
    fn open_ds4_output_handle(&self) -> Option<Result<Arc<BusHandle>, BusError>> {
        let path = self.inner.device_path.as_deref()?;
        Some((|| {
            let handle = open_device(path).map_err(map_ioctl(Operation::OPEN_BUS, None))?;
            let inner = Arc::new(BusHandle::new(handle));
            check_version(&inner).map_err(map_ioctl(Operation::CHECK_VERSION, None))?;
            Ok(inner)
        })())
    }

    /// Throw away DS4 output reports the driver has queued for this client.
    /// Called just before a DS4 pad is plugged.
    ///
    /// ViGEmBus keeps the newest 64 DS4 output reports per open bus handle,
    /// from every DS4 pad on the machine, whether or not a request is waiting,
    /// and does not clear them when a pad is unplugged. Reports carry only the
    /// pad's serial, so a new pad on a reused serial would receive the previous
    /// pad's reports on its first raw subscription (measured on 1.21.442; see
    /// `ds4_output_router`). The driver has no call to clear that queue, but a
    /// newly opened handle starts with an empty one, so the listener's handle
    /// is replaced here.
    ///
    /// Skipped while a router is running: it reads continuously and drops
    /// reports for pads without a route, so its handle's queue is empty, and
    /// the subscribed pads must keep their handle. If opening fails, the slot
    /// is left empty and the next subscription opens a handle itself.
    #[cfg(feature = "ds4")]
    fn discard_stale_ds4_output(&self) {
        let mut slot = self.lock_ds4_output();
        if slot.router.upgrade().is_some_and(|r| !r.is_closed()) {
            return;
        }
        // Drop the old handle first; its queue goes with it.
        slot.handle = None;
        slot.handle = self.open_ds4_output_handle().and_then(Result::ok);
    }

    #[cfg(feature = "x360")]
    /// Query the pad's XInput user index.
    ///
    /// - `Err` with Win32 650: the host has not assigned a slot yet.
    /// - `Ok(Some(index))`: assigned, and the driver returned the value.
    /// - `Ok(None)`: assigned, but the driver returned no data. ViGEmBus
    ///   1.21.442 completes the request successfully with 0 bytes once a slot
    ///   is assigned (measured), so the value never reaches user mode.
    pub(crate) fn get_x360_user_index(&self, serial_no: u32) -> Result<Option<u32>, BusError> {
        // Separate in/out buffers - no aliasing through one object.
        let size = wire_size_of::<XusbGetUserIndex>();
        let mut io = IoctlBuffers::new(
            Arc::clone(self.handle()),
            Box::new(XusbGetUserIndex {
                size,
                serial_no,
                user_index: 0,
            }),
            Box::new(XusbGetUserIndex {
                size,
                serial_no,
                user_index: 0,
            }),
        )
        .map_err(map_ioctl(Operation::XUSB_GET_USER_INDEX, Some(serial_no)))?;

        let in_ptr = io.request_as_void();
        let out_ptr = io.response_as_void_mut();
        // A short transfer is a valid answer here, so no full-transfer check.
        // SAFETY: two distinct heap buffers owned by `io` for the IRP lifetime.
        let ioctl_result = unsafe {
            io.call().ioctl_timeout_any_len(
                IOCTL_XUSB_GET_USER_INDEX,
                in_ptr,
                size,
                out_ptr,
                size,
                crate::internal::overlapped::IOCTL_DEFAULT_TIMEOUT_MS,
            )
        };

        if io.finish() {
            // Never free or read response after poison (kernel may still write it).
            return Err(map_ioctl(Operation::XUSB_GET_USER_INDEX, Some(serial_no))(
                ioctl_result.err().unwrap_or_else(|| {
                    windows::core::Error::from(windows::Win32::Foundation::ERROR_TIMEOUT)
                }),
            ));
        }

        let transferred =
            ioctl_result.map_err(map_ioctl(Operation::XUSB_GET_USER_INDEX, Some(serial_no)))?;
        Ok((transferred >= size).then(|| io.response().user_index))
    }
}

pub(crate) struct DeviceInterfaceIterator {
    devices: HDEVINFO,
    index: u32,
    /// After end-of-list or a non-`ERROR_NO_MORE_ITEMS` failure, stop forever.
    /// Without this, a persistent enum error re-queries the same index and hangs
    /// `Bus::connect` / `Client::connect`.
    done: bool,
}

impl DeviceInterfaceIterator {
    pub(crate) fn new(devices: HDEVINFO) -> Self {
        DeviceInterfaceIterator {
            devices,
            index: 0,
            done: false,
        }
    }
}

impl Iterator for DeviceInterfaceIterator {
    type Item = Result<SP_DEVICE_INTERFACE_DATA, windows::core::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        let mut data = SP_DEVICE_INTERFACE_DATA {
            cbSize: wire_size_of::<SP_DEVICE_INTERFACE_DATA>(),
            ..Default::default()
        };

        // SAFETY: `devices` valid for the iterator's lifetime.
        let result = unsafe {
            SetupDiEnumDeviceInterfaces(
                self.devices,
                None,
                &VIGEM_GUID as *const _,
                self.index,
                &mut data as *mut _,
            )
        };

        match result {
            Ok(_) => {
                self.index += 1;
                Some(Ok(data))
            }
            Err(e) if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

impl core::iter::FusedIterator for DeviceInterfaceIterator {}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_TIMEOUT;

    fn win32(code: u32) -> windows::core::Error {
        windows::core::Error::from(windows::Win32::Foundation::WIN32_ERROR(code))
    }

    /// Which `WAIT_DEVICE_READY` failures keep the pad as `Unknown`.
    #[test]
    fn wait_device_ready_errors_that_keep_the_pad() {
        for (code, keep) in [
            (483, true),   // ERROR_DEVICE_HARDWARE_ERROR: driver's 1 s wait ran out
            (87, true),    // ERROR_INVALID_PARAMETER: wait IOCTL not implemented
            (50, true),    // ERROR_NOT_SUPPORTED
            (1, true),     // ERROR_INVALID_FUNCTION
            (1460, false), // ERROR_TIMEOUT: our own 5 s wait gave up
            (55, false),   // ERROR_DEV_NOT_EXIST
            (5, false),    // ERROR_ACCESS_DENIED
            (995, false),  // ERROR_OPERATION_ABORTED
        ] {
            let expected = keep.then_some(PlugReadiness::Unknown);
            assert_eq!(
                readiness_after_wait_error(&win32(code)),
                expected,
                "code {code}"
            );
        }
    }

    /// Only our own wait timeout triggers the cleanup unplug.
    #[test]
    fn local_ioctl_timeout_is_error_timeout_only() {
        assert!(
            Win32Error::from_hresult(
                windows::core::Error::new(
                    ERROR_TIMEOUT.to_hresult(),
                    "OverlappedCall: IOCTL wait timed out; IRP still pending",
                )
                .code()
                .0
            )
            .is_local_ioctl_timeout()
        );
        for code in [87, 183, 5, 55, 483, 995, 121] {
            assert!(
                !Win32Error::from_hresult(win32(code).code().0).is_local_ioctl_timeout(),
                "code {code}"
            );
        }
    }

    #[test]
    fn fatal_notification_error_is_device_gone_only() {
        let gone = BusError::DeviceGone {
            operation: Operation::XUSB_REQUEST_NOTIFICATION,
            serial_no: Some(1),
        };
        assert!(gone.is_fatal_notification_error());

        let aborted = BusError::classify_ioctl(
            Operation::XUSB_REQUEST_NOTIFICATION,
            Some(1),
            Win32Error::from_win32(995), // ERROR_OPERATION_ABORTED
        );
        assert!(
            !aborted.is_fatal_notification_error(),
            "ABORT is handled via shutdown flag, not as a fatal bus death"
        );
        assert!(
            aborted
                .win32_source()
                .is_some_and(Win32Error::is_operation_aborted)
        );

        let invalid = BusError::classify_ioctl(
            Operation::XUSB_REQUEST_NOTIFICATION,
            Some(1),
            Win32Error::from_win32(87), // ERROR_INVALID_PARAMETER
        );
        assert!(!invalid.is_fatal_notification_error());

        let classified = BusError::classify_ioctl(
            Operation::XUSB_REQUEST_NOTIFICATION,
            Some(1),
            Win32Error::from_win32(433), // ERROR_NO_SUCH_DEVICE
        );
        assert!(classified.is_fatal_notification_error());
    }

    #[test]
    fn classify_connect_failure_matrix() {
        let err = classify_connect_failure(false, false, None);
        match err {
            BusError::BusNotFound { source: None } => {}
            other => panic!("expected BusNotFound {{ source: None }}, got {other:?}"),
        }
        assert!(
            err.to_string().contains("vigem.org"),
            "BusNotFound display should mention the install URL"
        );

        let source = Win32Error::from_win32(2); // ERROR_FILE_NOT_FOUND
        let err = classify_connect_failure(true, false, Some(source));
        match err {
            BusError::BusNotFound { source: Some(e) } => {
                assert_eq!(e.win32_code(), Some(2));
            }
            other => panic!("expected BusNotFound with source, got {other:?}"),
        }

        // Access denied dominates BusNotFound and VersionMismatch (4-way).
        let denied = Win32Error::from_win32(5); // ERROR_ACCESS_DENIED
        for (saw_interface, version_mismatch) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            let err = classify_connect_failure(saw_interface, version_mismatch, Some(denied));
            match err {
                BusError::AccessDenied {
                    operation: Operation::OPEN_BUS,
                    serial_no: None,
                } => {}
                other => panic!(
                    "expected AccessDenied(OPEN_BUS) for saw={saw_interface} vm={version_mismatch}, got {other:?}"
                ),
            }
        }

        let source = Win32Error::from_win32(2); // ERROR_FILE_NOT_FOUND
        let err = classify_connect_failure(true, true, Some(source));
        match err {
            BusError::VersionMismatch { requested } => {
                assert_eq!(requested, VIGEM_COMMON_VERSION);
            }
            other => panic!("expected VersionMismatch, got {other:?}"),
        }
        let msg = err.to_string();
        assert!(
            msg.contains("version mismatch"),
            "VersionMismatch display should mention mismatch, got: {msg}"
        );

        // CHECK_VERSION failures: only ERROR_NOT_SUPPORTED is a version mismatch;
        // everything else ends up as BusNotFound carrying the real error.
        for (code, expect_mismatch) in [
            (50, true),    // ERROR_NOT_SUPPORTED (driver's STATUS_NOT_SUPPORTED)
            (87, false),   // ERROR_INVALID_PARAMETER
            (1460, false), // ERROR_TIMEOUT
            (55, false),   // ERROR_DEV_NOT_EXIST
            (433, false),  // ERROR_NO_SUCH_DEVICE
            (1167, false), // ERROR_DEVICE_NOT_CONNECTED
            (995, false),  // ERROR_OPERATION_ABORTED
        ] {
            let e = Win32Error::from_win32(code);
            assert_eq!(e.is_version_mismatch(), expect_mismatch, "code {code}");
            match classify_connect_failure(true, e.is_version_mismatch(), Some(e)) {
                BusError::VersionMismatch { requested } if expect_mismatch => {
                    assert_eq!(requested, VIGEM_COMMON_VERSION);
                }
                BusError::BusNotFound { source: Some(src) } if !expect_mismatch => {
                    assert_eq!(src.win32_code(), Some(code));
                }
                other => panic!(
                    "code {code}: expected {}, got {other:?}",
                    if expect_mismatch {
                        "VersionMismatch"
                    } else {
                        "BusNotFound with source"
                    }
                ),
            }
        }
    }

    /// Live pin: unknown serial classifies as [`BusError::DeviceGone`].
    ///
    /// Empirical capture (ViGEmBus): never-plugged submit / get-user-index /
    /// notification return Win32 **55** (`ERROR_DEV_NOT_EXIST`,
    /// `STATUS_DEVICE_DOES_NOT_EXIST`). That code is mapped in `classify_ioctl`;
    /// `DeviceGone` does not retain the raw status, so this test asserts the
    /// public variant. Unplug of an unknown serial is a no-op (`Ok`).
    /// Notification workers treat `DeviceGone` as fatal (no 8x transient retry).
    /// Sync submit also fails fast (no event wait).
    #[test]
    #[ignore = "requires ViGEmBus driver"]
    #[cfg(feature = "x360")]
    fn unknown_serial_classifies_as_device_gone() {
        use std::time::{Duration, Instant};

        use crate::controller::x360::X360Report;
        use crate::error::BusError;

        let bus = Bus::connect().expect("ViGEmBus must be installed for this test");
        let never = 99_999u32;

        let assert_gone = |label: &str, err: BusError| {
            assert!(
                matches!(err, BusError::DeviceGone { .. }),
                "{label}: expected DeviceGone, got {err:?}"
            );
        };

        let start = Instant::now();
        let submit_err = bus
            .update_x360(never, &X360Report::default())
            .expect_err("never-plugged submit must fail");
        let elapsed = start.elapsed();
        assert_gone("XUSB_SUBMIT_REPORT", submit_err);
        assert!(
            elapsed < Duration::from_millis(500),
            "submit returned an error but took {elapsed:?} - it should not have waited"
        );

        assert_gone(
            "XUSB_GET_USER_INDEX",
            bus.get_x360_user_index(never)
                .expect_err("never-plugged get_user_index must fail"),
        );

        bus.unplug(never)
            .expect("never-plugged unplug should be Ok (no-op)");

        let fanout = Arc::new(crate::internal::notification_hub::Fanout::new());
        let (_id, rx) = fanout
            .subscribe(crate::NotificationBuffer::Bounded { capacity: 4 })
            .expect("subscribe");
        let alive = Arc::new(AtomicBool::new(true));
        let handle = bus
            .start_x360_notification_thread(never, Arc::clone(&alive), Arc::clone(&fanout))
            .expect("spawn notification worker");
        let first = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("notification worker should send a result within 2s");
        match first {
            Err(e) => assert_gone("XUSB_REQUEST_NOTIFICATION", e),
            Ok(n) => panic!("unexpected notification on never-plugged serial: {n:?}"),
        }
        // Worker exits after the fatal send.
        match rx.recv_timeout(Duration::from_secs(2)) {
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
            other => panic!("expected disconnect after DeviceGone, got {other:?}"),
        }
        alive.store(false, Ordering::Release);
        drop(handle);
    }

    /// Unplugging a pad that never appears reports a timeout, not success.
    ///
    /// The driver accepts an unplug for a pad it has not created yet and does
    /// nothing. A serial that was never plugged, marked as still starting,
    /// looks exactly like such a pad.
    #[test]
    #[ignore = "requires ViGEmBus driver"]
    #[cfg(feature = "x360")]
    fn unplug_of_a_pad_that_never_appears_times_out() {
        let bus = Bus::connect().expect("ViGEmBus must be installed for this test");
        let never = 99_998u32;
        bus.unstarted().insert(never, TargetType::Xbox360);

        let start = Instant::now();
        let err = bus
            .unplug(never)
            .expect_err("the pad never appeared, so the unplug did nothing");
        assert!(start.elapsed() >= UNPLUG_ENUMERATION_WAIT);
        assert!(
            err.win32_source()
                .is_some_and(Win32Error::is_local_ioctl_timeout),
            "expected a timeout, got {err:?}"
        );
        assert!(
            bus.unstarted().is_empty(),
            "the serial must not stay marked as starting"
        );
    }

    /// Spawning and dropping notification workers releases Arc clones and does not
    /// grow process handle count (each worker owns one event for its lifetime;
    /// clean cancel+join must close it - poison path may leak deliberately).
    #[test]
    #[ignore = "requires ViGEmBus driver"]
    #[cfg(feature = "x360")]
    fn worker_spawn_drop_leaks_nothing() {
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

        fn process_handle_count() -> u32 {
            let mut count = 0u32;
            // SAFETY: current process pseudo-handle; out-param is a live u32.
            unsafe {
                GetProcessHandleCount(GetCurrentProcess(), &mut count)
                    .expect("GetProcessHandleCount");
            }
            count
        }

        let bus = Bus::connect().expect("ViGEmBus must be installed for this test");
        let arc_baseline = Arc::strong_count(bus.handle());

        // Warm one cycle so thread/CRT allocations settle before sampling baseline.
        {
            let fanout = Arc::new(crate::internal::notification_hub::Fanout::new());
            let (_id, _rx) = fanout
                .subscribe(crate::NotificationBuffer::Bounded { capacity: 4 })
                .expect("subscribe");
            let handle = bus
                .start_x360_notification_thread(
                    99_999,
                    Arc::new(AtomicBool::new(true)),
                    Arc::clone(&fanout),
                )
                .expect("spawn notification worker");
            drop(handle);
        }
        let handle_baseline = process_handle_count();

        // 50 cycles is enough to prove flatness; longer runs overlap stress churn.
        for i in 0..50 {
            let fanout = Arc::new(crate::internal::notification_hub::Fanout::new());
            let (_id, _rx) = fanout
                .subscribe(crate::NotificationBuffer::Bounded { capacity: 4 })
                .expect("subscribe");
            let handle = bus
                .start_x360_notification_thread(
                    99_999,
                    Arc::new(AtomicBool::new(true)),
                    Arc::clone(&fanout),
                )
                .expect("spawn notification worker");
            assert!(
                Arc::strong_count(bus.handle()) > arc_baseline,
                "worker/handle should hold at least one extra Arc clone while alive"
            );
            drop(handle);
            assert_eq!(
                Arc::strong_count(bus.handle()),
                arc_baseline,
                "worker / handle must release all Arc clones after drop (cycle {i})"
            );
            let now = process_handle_count();
            assert!(
                now <= handle_baseline.saturating_add(8),
                "handle count grew from {handle_baseline} to {now} after {i} spawn/drop cycles \
                 (expected flat with one event per worker)"
            );
        }

        let final_count = process_handle_count();
        assert!(
            final_count <= handle_baseline.saturating_add(8),
            "handle count after 50 cycles: baseline={handle_baseline}, final={final_count}"
        );
        assert_eq!(
            Arc::strong_count(bus.handle()),
            arc_baseline,
            "Arc count must return to baseline after 50 spawn/drop cycles"
        );
    }
}
