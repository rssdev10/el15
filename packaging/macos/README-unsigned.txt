EL15 controller for macOS

Needs macOS 11 or newer. Take the file for your Mac (Apple menu > About This Mac):
  arm64     Apple M1 and later
  x86_64    Intel


INSTALL

1. Open the .dmg file.
2. Drag EL15 onto the Applications folder next to it.


FIRST LAUNCH

EL15 is not registered with Apple, so macOS blocks it once.

macOS 15 or newer:
  1. Open EL15 from Applications. macOS says it was not opened. Click Done.
  2. Open System Settings > Privacy & Security and scroll down to Security.
  3. Click "Open Anyway" next to EL15 and confirm.

macOS 14 or older:
  Control-click EL15 in Applications, choose Open, then Open again.

Or, on any version, run this in Terminal:
  xattr -dr com.apple.quarantine /Applications/EL15.app


BLUETOOTH

Click Allow when macOS asks for Bluetooth access. If you refused, or EL15 finds no
device after an update, switch EL15 off and on again in
System Settings > Privacy & Security > Bluetooth.


FIRMWARE UPDATE

Uses a USB cable and needs no driver. On the device, open Settings > Others > DFU first.


COMMAND LINE

  /Applications/EL15.app/Contents/MacOS/el15 --help


START THE SCPI SERVER AT LOGIN (optional)

The scripts are in the .zip archive of the release. Install EL15 in Applications and open it once
to allow Bluetooth. Then quit it (only one program can use the device at a time) and run,
in the folder of the extracted archive:

  bash packaging/macos/install-service.sh
  bash packaging/macos/uninstall-service.sh      (to remove it)

Another port:
  PORT=5556 bash packaging/macos/install-service.sh

Anyone on your network can control the load through this server. See docs/SECURITY.md.
