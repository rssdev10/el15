EL15 controller for Windows 10 and 11 (x86_64)

START

Extract the whole archive and open el15.exe.
Windows may warn about an unknown publisher: click "More info", then "Run anyway".

Command line:  el15.exe --help


BLUETOOTH

Needs a Bluetooth LE adapter. No extra driver.


FIRMWARE UPDATE

Uses a USB cable and needs no extra driver. On the device, open Settings > Others > DFU first.


START THE SCPI SERVER AT LOGIN (optional)

Close the application first: only one program can use the device at a time.
In the extracted folder, open a command prompt as administrator:

  packaging\windows\install-service.bat
  packaging\windows\uninstall-service.bat      (to remove it)

Another program or port:
  packaging\windows\install-service.bat C:\Path\To\el15.exe 5556

It creates a task named EL15 in Task Scheduler, which runs while you are logged in.
Keep the extracted folder where it is afterwards: the server runs from there.

Anyone on your network can control the load through this server. See docs\SECURITY.md.
