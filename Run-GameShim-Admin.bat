@echo off
title GameShim - Dynamic CCD ^& GPU Telemetry Controller
net session >nul 2>&1
if %errorlevel% neq 0 (
    if "%~1"=="" (
        powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    ) else (
        powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath '%~f0' -ArgumentList '%*' -Verb RunAs"
    )
    exit /b
)

copy /Y "%~dp0target\release\gameshim.exe" "%~dp0target\release\gameshim-live.exe" >nul
"%~dp0target\release\gameshim-live.exe" %*
pause
