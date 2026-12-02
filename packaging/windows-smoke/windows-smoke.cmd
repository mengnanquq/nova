@echo off
rem SPDX-License-Identifier: GPL-3.0-or-later
rem Copyright (C) 2026 Nova contributors
rem
rem Nova Windows 桌面验收入口（cmd 包装，只转发到 Python）。
rem
rem   packaging\windows-smoke\windows-smoke.cmd capability [--binary PATH]
rem   packaging\windows-smoke\windows-smoke.cmd run --binary PATH [--report FILE] [--work-dir DIR]
rem   packaging\windows-smoke\windows-smoke.cmd selftest [-v]
rem
rem 退出码：0 通过 / 1 证据不通过 / 2 环境能力不足（blocked） / 3 装配错误。
setlocal
set "HERE=%~dp0"
set "COMMAND=%~1"
if "%COMMAND%"=="" goto usage
shift
set "ARGS="
:collect
if "%~1"=="" goto dispatch
set "ARGS=%ARGS% "%~1""
shift
goto collect

:dispatch
if /I "%COMMAND%"=="selftest" goto selftest
if /I "%COMMAND%"=="run" goto python
if /I "%COMMAND%"=="capability" goto python
if /I "%COMMAND%"=="-h" goto usage
if /I "%COMMAND%"=="--help" goto usage
if /I "%COMMAND%"=="help" goto usage
echo 未知子命令：%COMMAND%（用 --help 看用法） 1>&2
exit /b 64

:python
where py >nul 2>nul
if %ERRORLEVEL%==0 (
  py -3 "%HERE%driver\windows_smoke.py" %COMMAND% %ARGS%
) else (
  python "%HERE%driver\windows_smoke.py" %COMMAND% %ARGS%
)
exit /b %ERRORLEVEL%

:selftest
call "%HERE%tests\run.cmd" %ARGS%
exit /b %ERRORLEVEL%

:usage
echo Nova Windows 桌面验收入口
echo   windows-smoke.cmd capability [--binary PATH]
echo   windows-smoke.cmd run --binary PATH [--report FILE] [--work-dir DIR]
echo   windows-smoke.cmd selftest [-v]
echo 退出码：0 通过 / 1 证据不通过 / 2 blocked / 3 装配错误。
exit /b 64
