@echo off
rem vvremote one-click self-test. ASCII only on purpose: batch files in other encodings break on Chinese Windows.
cd /d "%~dp0"
if not exist "vvremote.exe" (
    echo vvremote.exe not found next to this file.
    pause
    exit /b 1
)
echo Running the vvremote self-test, about three minutes. A window showing this screen will appear; do not click it.
start "" /wait "vvremote.exe" --headless selftest --report "%~dp0selftest-report.txt"
if exist "%~dp0selftest-report.txt" (
    start "" notepad "%~dp0selftest-report.txt"
) else (
    echo The self-test did not produce a report. Please tell the developer.
    pause
)
