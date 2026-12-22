<p align="center">
  <img src="icon.png" width="128" height="128" alt="Memrium Link, light icon">
  &nbsp;&nbsp;
  <img src="icon-dark.png" width="128" height="128" alt="Memrium Link, dark icon">
</p>

# Memrium Link

A local ecosystem of the phone and the computer: pairing, the phone's files mounted on the desktop, notifications, clipboard, screen and sound. `core/` is the protocol (also built into the phone app, [memrium-mobile](https://github.com/Supchik22/memrium-mobile)), `daemon/` the desktop side. See [LINK.md](LINK.md).

There is no workspace at the top: build a part with `cargo build --release --manifest-path daemon/Cargo.toml`.

Part of the [Memrium desktop](https://github.com/Supchik22/memrium-desktop), built with the [chebrium](https://github.com/Supchik22/chebrium) toolkit. It builds on its own (`cargo build --release`) or with the whole desktop from memrium-desktop.

This repository is synced from the desktop's working tree; changes made here directly may be overwritten.

License: [GPL 3.0 or later](LICENSE).
