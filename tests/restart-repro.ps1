# Runs tests/restart-repro.sh around a real `wsl --shutdown`: a container with a
# wslc-remote share is stopped, WSL is shut down, then `wslc start` brings the
# share back. Run from PowerShell on Windows:
#
#   powershell -ExecutionPolicy Bypass -File tests\restart-repro.ps1 [-Distro NAME]
#
# WARNING: `wsl --shutdown` stops every running WSL distro, including VS Code
# Remote windows and terminals: close them first. The output is also written to
# tests\restart-repro.log.
param([string]$Distro = "")

$d = @()
if ($Distro) { $d = @("-d", $Distro) }
$sh = (& wsl.exe @d --exec wslpath -a "$PSScriptRoot\restart-repro.sh" | Out-String).Trim()
function Phase([string]$p) { & wsl.exe @d --exec bash -l $sh $p }

& {
  "== setup"
  Phase setup
  "== wsl --shutdown"
  wsl.exe --shutdown
  Start-Sleep -Seconds 3
  "== check"
  Phase check
  "== cleanup"
  Phase cleanup
} | Tee-Object -FilePath "$PSScriptRoot\restart-repro.log"
