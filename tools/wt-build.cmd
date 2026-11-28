@echo off
rem Сборка obsos.exe в рабочем дереве feat/freeos-webrtc (без GStreamer).
rem Аргументы передаются cargo build (например: --features native-media).
cd /d %~dp0..
set PATH=%USERPROFILE%\.cargo\bin;%PATH%
set CC=clang-cl
set CXX=clang-cl
if exist C:\Python314\python.exe set PYTHON3=C:\Python314\python.exe
if exist C:\Python313\python.exe set PYTHON3=C:\Python313\python.exe
if exist C:\Python312\python.exe set PYTHON3=C:\Python312\python.exe
cargo xtask vendor || exit /b 1
cargo build --release %* 2>&1
