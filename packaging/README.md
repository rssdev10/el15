# Packaging

- `macos/`, `linux/`, `windows/`: user instructions and scripts that start the SCPI server at login.
  The release archives include them.
- `macos/create_app_bundle.sh`: builds `EL15.app` and `EL15.dmg`. The release workflow
  (`.github/workflows/release.yml`) uses it too.

## Build and install the macOS app locally

You need Rust and the Xcode Command Line Tools (`xcode-select --install`). From the repository root:

```bash
./packaging/macos/create_app_bundle.sh --release --dmg
open dist/EL15.dmg
```

Quit EL15 if it is running, then drag it onto the Applications folder in the window that opens.
Choose Replace if an older version is there.

To install without the disk image:

```bash
./packaging/macos/create_app_bundle.sh --release
rm -rf /Applications/EL15.app
ditto dist/EL15.app /Applications/EL15.app
```

The app is built for this Mac's processor. macOS does not block the first launch of an app built on
the same Mac, but may ask for Bluetooth access again after each new build.

Other options: `./packaging/macos/create_app_bundle.sh --help`.
