@echo off
rem Lets the Android NDK's yasm stand in for nasm when building openh264 (much faster video).
if "%~1"=="-v" (echo NASM version 2.14.02) else ("%YASM%" %*)
