EL15 controller for Linux (x86_64)

Run the commands below in the folder of the extracted archive (or of the source code).


START

  ./el15             the application
  ./el15 --help      the command line

If it reports a missing libusb-1.0.so.0:  sudo apt install libusb-1.0-0
If the window does not open under Wayland:  WAYLAND_DISPLAY= ./el15


BLUETOOTH

Needs BlueZ 5.50 or newer and a running bluetooth service:
  systemctl status bluetooth

If the connection is refused, add yourself to the bluetooth group and log in again:
  sudo usermod -aG bluetooth "$USER"


FIRMWARE UPDATE

Uses a USB cable. To update without sudo, install the udev rule once:

  sudo install -m 0644 packaging/linux/99-el15.rules /etc/udev/rules.d/
  sudo udevadm control --reload-rules && sudo udevadm trigger

Then open Settings > Others > DFU on the device.


START THE SCPI SERVER AT LOGIN (optional)

Close the application first: only one program can use the device at a time.

  bash packaging/linux/install-service.sh
  bash packaging/linux/uninstall-service.sh      (to remove it)

Keep the archive's folder where it is afterwards: the server runs from there.
Another port or program:
  PORT=5556 EL15_BIN=/opt/el15/el15 bash packaging/linux/install-service.sh

Anyone on your network can control the load through this server. See docs/SECURITY.md.


BUILD FROM SOURCE (Debian, Ubuntu)

  sudo apt install pkg-config libasound2-dev libdbus-1-dev libfontconfig1-dev \
    libfreetype6-dev libgl1-mesa-dev libudev-dev libusb-1.0-0-dev libwayland-dev \
    libx11-dev libxcursor-dev libxi-dev libxinerama-dev libxkbcommon-dev libxrandr-dev
