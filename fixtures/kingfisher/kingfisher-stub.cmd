@echo off
rem Kingfisher stub for ai-key-scanner tests. NOT a real scanner.
rem
rem Mode selection (first match wins):
rem   1. AKC_KINGFISHER_STUB_MODE environment variable
rem   2. an argument of the form --akc-stub-mode=<mode> or --mode=<mode>
rem   3. a bare mode argument
rem   4. default: normal
setlocal EnableExtensions
set "HERE=%~dp0"
set "MODE=%AKC_KINGFISHER_STUB_MODE%"
if defined MODE goto :mode_ready
call :parse_args %*
:mode_ready
if not defined MODE set "MODE=normal"
set "SLEEP=%AKC_KINGFISHER_STUB_SLEEP%"
if not defined SLEEP set "SLEEP=600"
set "EXITCODE=%AKC_KINGFISHER_STUB_EXIT%"
if not defined EXITCODE set "EXITCODE=3"

if /I "%MODE%"=="normal" goto :mode_normal
if /I "%MODE%"=="timeout" goto :mode_timeout
if /I "%MODE%"=="exit-nonzero" goto :mode_exit_nonzero
if /I "%MODE%"=="invalid-json" goto :mode_invalid_json
if /I "%MODE%"=="duplicate-coverage" goto :mode_duplicate
echo AKC kingfisher stub: unknown mode: %MODE% 1>&2
exit /b 64

:mode_normal
type "%HERE%samples\normal.json"
exit /b 0

:mode_timeout
type "%HERE%samples\timeout.json"
rem Wait long enough for the adapter timeout to kill the process tree.
ping -n %SLEEP% 127.0.0.1 >nul 2>&1
exit /b 0

:mode_exit_nonzero
type "%HERE%samples\exit-nonzero.json"
echo AKC kingfisher stub: simulated scanner failure (fixture mode: exit-nonzero) 1>&2
exit /b %EXITCODE%

:mode_invalid_json
type "%HERE%samples\invalid-json.json"
exit /b 0

:mode_duplicate
type "%HERE%samples\duplicate-coverage.json"
exit /b 0

:parse_args
if "%~1"=="" goto :eof
set "ARG=%~1"
if /I "%ARG%"=="normal" set "MODE=normal"
if /I "%ARG%"=="timeout" set "MODE=timeout"
if /I "%ARG%"=="exit-nonzero" set "MODE=exit-nonzero"
if /I "%ARG%"=="invalid-json" set "MODE=invalid-json"
if /I "%ARG%"=="duplicate-coverage" set "MODE=duplicate-coverage"
if /I "%ARG:~0,16%"=="--akc-stub-mode=" set "MODE=%ARG:~16%"
if /I "%ARG:~0,7%"=="--mode=" set "MODE=%ARG:~7%"
shift
goto :parse_args
