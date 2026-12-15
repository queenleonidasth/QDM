# QDM (Queen Download Manager)

This branch contains the re-engineered Windows version: a Rust download engine, a Windows desktop interface using WebView2, and a browser extension with a native messaging host. The previous Slint implementation and published releases are unchanged on the main branch.

## Build

Requirements: Windows x64, Rust 1.92 or newer with the MSVC toolchain, and the Microsoft Edge WebView2 Runtime.

```powershell
cargo build --locked --release
cargo test --locked
```

The build produces `qdm-gui.exe`, `qdm.exe`, and `qdm-host.exe` in `target/release`.
The Chromium extension is in `extension/`; Windows install and removal scripts are in `installer/`. Review the scripts before running them.

This branch does not publish an installer or replace the existing GitHub releases. Generated binaries, local logs, downloads, and QA evidence are intentionally excluded.
