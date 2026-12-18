@echo off
setlocal
cd /d "%~dp0" || exit /b 1
call npm.cmd run check:checkout || exit /b 1
call npm.cmd run pos:tauri:dev -- --features onboarding-preview --config onboarding-preview.json
exit /b %errorlevel%
