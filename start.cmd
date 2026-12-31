@echo off
cd /d "%~dp0"
set PRED_DASHBOARD_NO_OPEN=1
target\release\prediction-arb.exe --dashboard
pause
