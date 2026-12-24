@echo off
rem Installs or updates Spotifast in D:\spotifast\app and keeps it updated.
rem Double-click this file.
set "SCRIPT=%TEMP%\spotifast-install.ps1"
powershell -NoProfile -ExecutionPolicy Bypass -Command "$ProgressPreference='SilentlyContinue'; [Net.ServicePointManager]::SecurityProtocol='Tls12'; Invoke-WebRequest -UseBasicParsing 'https://github.com/__REPO__/releases/download/latest/install.ps1' -OutFile $env:TEMP\spotifast-install.ps1"
if errorlevel 1 (
  echo Couldn't reach GitHub. Check your connection and try again.
  pause
  exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -File "%SCRIPT%"
echo.
pause
