# vigem-rust

[![Crates.io](https://img.shields.io/crates/v/vigem-rust)](https://crates.io/crates/vigem-rust)
[![Documentation](https://docs.rs/vigem-rust/badge.svg)](https://docs.rs/vigem-rust)
[![CI](https://github.com/arounre/vigem-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/arounre/vigem-rust/actions/workflows/ci.yml)

Create virtual Xbox 360 and DualShock 4 controllers on Windows. Games see them as real
controllers: you send the buttons and sticks, and get rumble and LED changes back.

## Requirements

- Windows with the [ViGEmBus driver](https://github.com/nefarius/ViGEmBus/releases)
  installed. Use 1.22.0, the final release.
- Rust 1.88 or newer.

```toml
[dependencies]
vigem-rust = "0.2"
```

## Example

This plugs in an Xbox 360 controller, holds A for one second and prints any rumble.

```rust,no_run
use std::{thread, time::Duration};
use vigem_rust::{Client, ClientError, X360Button, X360Report};

fn main() -> Result<(), ClientError> {
    let client = Client::connect()?;
    let pad = client.new_x360_target().plug()?.wait_for_ready()?;

    let notifications = pad.register_notification()?;
    thread::spawn(move || {
        while let Ok(n) = notifications.recv() {
            println!("rumble: large={} small={}", n.large_motor, n.small_motor);
        }
    });

    let mut report = X360Report::default();
    report.buttons.insert(X360Button::A);
    pad.update(&report)?;
    thread::sleep(Duration::from_secs(1));

    pad.update(&X360Report::default())?; // release everything
    Ok(()) // the controller is unplugged when `pad` is dropped
}
```

For a DualShock 4, use `new_ds4_target()` and `Ds4Report`.

The [examples](https://github.com/arounre/vigem-rust/tree/master/examples) folder has a program
for each controller, and one for the DS4 touchpad and motion sensors. Run one with
`cargo run --example x360`.

## Good to know

- Each report is the full state of the controller, so send everything that is currently held.
- `update` returns `TargetNotReady` if the game was not reading at that moment. If you send
  reports in a loop, you can ignore it.
- Keep both the `Client` and the controller handle alive. Dropping either one unplugs the
  controller, and so does calling `unplug()`.
- Handles can be cloned and shared between threads. A clone is the same controller.

If `Client::connect` fails with `BusNotFound`, ViGEmBus is not installed or not running.

Everything else is in the [documentation](https://docs.rs/vigem-rust).

## Cargo features

| Feature | Default | Adds |
|---|---|---|
| `x360` | yes | Xbox 360 controllers |
| `ds4` | yes | DualShock 4 controllers |
| `serde` | no | `Serialize` and `Deserialize` for reports and notifications |
| `windows-error` | no | Conversion of error codes to `windows::core::Error` |

At least one of `x360` and `ds4` must be enabled.

## Contributing

Issues and pull requests are welcome. Before opening one, run:

```bash
cargo clippy --all-features --all-targets -- -D warnings
cargo test --all-features
```

If you changed how the crate talks to the driver, also run the tests that need ViGEmBus. They
plug in real virtual controllers, so CI skips them:

```bash
cargo test -- --ignored --nocapture
```

## License

Licensed under either of [Apache-2.0](https://github.com/arounre/vigem-rust/blob/master/LICENSE-APACHE)
or [MIT](https://github.com/arounre/vigem-rust/blob/master/LICENSE-MIT), at your option.
