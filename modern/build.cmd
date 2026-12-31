@echo off
setlocal
set "VSWHERE=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe"
for /f "usebackq tokens=*" %%i in (`"%VSWHERE%" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do set "VS=%%i"
if not defined VS exit /b 1
call "%VS%\VC\Auxiliary\Build\vcvars64.bat" >nul || exit /b 1
pushd "%~dp0.."
if not exist target\debug mkdir target\debug
if not exist target\modern mkdir target\modern
set "FLAGS=/nologo /W4 /WX /std:c++20 /permissive- /EHsc /utf-8 /DUNICODE /D_UNICODE /DNOMINMAX /O2 /MT /guard:cf"
rc /nologo /fotarget\modern\menu.res modern\menu.rc || exit /b 1
cl %FLAGS% /LD modern\menu.cpp target\modern\menu.res /Fotarget\modern\menu.obj /Fetarget\debug\PineZipShell.dll /link /DEF:modern\menu.def /IMPLIB:target\modern\PineZipShell.lib /guard:cf windowsapp.lib ole32.lib shell32.lib shlwapi.lib || exit /b 1
popd
