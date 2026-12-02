@echo off
rem SPDX-License-Identifier: GPL-3.0-or-later
rem Copyright (C) 2026 Nova contributors
setlocal
set "HERE=%~dp0"
cd /d "%HERE%.."
where py >nul 2>nul
if %ERRORLEVEL%==0 (
  py -3 -m unittest discover -s tests -t . -v %*
) else (
  python -m unittest discover -s tests -t . -v %*
)
exit /b %ERRORLEVEL%
