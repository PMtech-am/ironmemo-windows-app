# Positive control for scan-kill-by-name.mjs: every line below must be reported.
taskkill /F /IM ironmemo-recorder.exe
Stop-Process -Name msedgewebview2 -Force
Get-Process -Name ironmemo-recorder | Stop-Process
