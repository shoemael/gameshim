@echo off
copy /Y "%~dp0target\release\gameshim.exe" "%~dp0target\release\gameshim-live.exe" >nul 2>&1
start "" "%~dp0target\release\gameshim-live.exe" %*
