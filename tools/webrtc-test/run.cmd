@echo off
rem Живая проверка звонков OBSOS (native-media) на этом ПК:
rem   tools\webrtc-test\run.cmd [auto|automic]
rem Сервер страницы — 127.0.0.1:8765, разрешения — только ему, журнал — out.log.
setlocal
cd /d %~dp0
set MODE=%1
if "%MODE%"=="" set MODE=auto
start "webrtc-test-http" /min C:\Python314\python.exe -m http.server 8765 --bind 127.0.0.1
set OBSOS_MEDIA_AUTOALLOW=http://127.0.0.1:8765
set OBSOS_MEDIA_STATS=1
echo wait 3000> control.txt
echo go http://127.0.0.1:8765/index.html?%MODE%>> control.txt
echo waitload>> control.txt
echo wait 20000>> control.txt
echo eval document.title>> control.txt
echo eval document.getElementById^('log'^).textContent>> control.txt
echo shot %~dp0shot.bmp>> control.txt
echo quit>> control.txt
..\..\target\release\obsos.exe --profile webrtc-test --control %~dp0control.txt > out.log 2>&1
taskkill /fi "WINDOWTITLE eq webrtc-test-http*" /f >nul 2>&1
endlocal
