@echo off
rem Start the EL15 SCPI server at login, as a Task Scheduler task of the current user.
rem Run from an administrator command prompt.
rem
rem Usage:   install-service.bat [path\to\el15.exe] [port]
rem Default: el15.exe of the extracted release archive, port 5555
rem
rem It is a task and not a Windows service: el15.exe does not implement the service protocol,
rem and Bluetooth belongs to the logged-in user.

setlocal
set "EL15_BIN=%~f1"
if "%~1"=="" set "EL15_BIN=%~dp0..\..\el15.exe"
for %%I in ("%EL15_BIN%") do set "EL15_BIN=%%~fI"
set "EL15_PORT=%~2"
if "%~2"=="" set "EL15_PORT=5555"

if not exist "%EL15_BIN%" (
    echo Not found: "%EL15_BIN%"
    echo Usage: install-service.bat path\to\el15.exe [port]
    exit /b 1
)
net session >nul 2>&1
if errorlevel 1 (
    echo Run this from an administrator command prompt.
    exit /b 1
)

rem Versions up to 0.1.4 created a Windows service here, which could not start.
sc query EL15 >nul 2>&1 && sc delete EL15 >nul

powershell -NoProfile -Command ^
  "$ErrorActionPreference = 'Stop';" ^
  "$port = 0; if (-not [int]::TryParse($env:EL15_PORT, [ref]$port) -or $port -lt 1 -or $port -gt 65535) { throw 'The port must be 1-65535.' };" ^
  "$user = [Security.Principal.WindowsIdentity]::GetCurrent().Name;" ^
  "$action = New-ScheduledTaskAction -Execute $env:EL15_BIN -Argument ('--no-gui --port ' + $port);" ^
  "$trigger = New-ScheduledTaskTrigger -AtLogOn -User $user;" ^
  "$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive;" ^
  "$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 10 -RestartInterval (New-TimeSpan -Minutes 1);" ^
  "Stop-ScheduledTask -TaskName EL15 -ErrorAction SilentlyContinue;" ^
  "Register-ScheduledTask -TaskName EL15 -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null;" ^
  "Start-ScheduledTask -TaskName EL15"
if errorlevel 1 (
    echo The task was not installed or started.
    exit /b 1
)

echo The EL15 SCPI server was started and will start when you log in.
echo   program   : %EL15_BIN%
echo   port      : %EL15_PORT%
echo   status    : schtasks /query /tn EL15
echo   stop      : schtasks /end /tn EL15
echo   uninstall : uninstall-service.bat
endlocal
