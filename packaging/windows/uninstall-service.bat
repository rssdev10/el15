@echo off
rem Remove the EL15 SCPI server task. Run from an administrator command prompt.
net session >nul 2>&1
if errorlevel 1 (
    echo Run this from an administrator command prompt.
    exit /b 1
)
rem Versions up to 0.1.4 created a Windows service.
sc query EL15 >nul 2>&1 && sc delete EL15 >nul

schtasks /query /tn EL15 >nul 2>&1
if errorlevel 1 (
    echo The EL15 task is not installed.
    exit /b 0
)
schtasks /end /tn EL15 >nul 2>&1
schtasks /delete /tn EL15 /f
