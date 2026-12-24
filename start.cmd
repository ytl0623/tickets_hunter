@echo off
setlocal
chcp 65001 >nul
pushd "%~dp0" || exit /b 1
set "url=http://127.0.0.1:16888/settings.html"
set "server=%CD%\rust\target\release\tickets-hunter-settings.exe"
call :ready && goto open
if not exist "%server%" (
    echo 找不到設定程式，請先建置 Rust 發行版。
    goto failed
)
start "Tickets Hunter" /min "%server%" --app-root "%CD%\src" --port 16888
for /l %%i in (1,1,10) do (
    call :ready && goto open
    powershell.exe -NoProfile -Command "Start-Sleep -Milliseconds 300"
)
echo 無法開啟設定頁，請確認連接埠 16888 是否已被其他程式占用。
:failed
popd
pause
exit /b 1

:ready
curl.exe --noproxy "*" -fs --max-time 2 -o NUL "%url%"
exit /b %errorlevel%

:open
echo %url%
if /i not "%~1"=="--no-open" start "" "%url%"
popd
exit /b 0
