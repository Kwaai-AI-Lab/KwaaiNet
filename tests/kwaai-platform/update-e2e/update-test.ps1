# End-to-end test of `kwaainet update` restarting the binary it installed (#333, #382).
# Usage: .\update-test.ps1 <kwaainet.exe built from the fix, labelled 0.7.6> [work dir]
# Everything lives in the work dir: its own home, config and ports. It joins no
# network and does not touch an installed kwaainet or its node.
param([Parameter(Mandatory)][string]$Src, [string]$Base = "C:\src\kwu")
$ErrorActionPreference = "Stop"
if (Test-Path $Base) { throw "work dir $Base already exists; remove it first" }
if ((& $Src --version) -notmatch '0\.7\.6') { throw "the binary must say 0.7.6" }
$script:fail = 0
function Check($what, $got, $want) { if ("$got" -eq "$want") { "  PASS ${what}: $got" } else { "  FAIL ${what}: got '$got', want '$want'"; $script:fail = 1 } }
function ExeOf($id) { (Get-CimInstance Win32_Process -Filter "ProcessId=$id" -ErrorAction SilentlyContinue).ExecutablePath }
# Output goes to files, not PowerShell's `*>`: that reads a pipe until it closes, and
# a daemon started by the command inherits the pipe and holds it open. For the same
# reason this waits for the one process, not `-Wait`, which waits for its children too.
function Run($name, $minutes, [string[]]$argv) {
  $p = Start-Process "$bin\kwaainet.exe" -ArgumentList $argv -NoNewWindow -PassThru -RedirectStandardOutput "$Base\$name.log" -RedirectStandardError "$Base\$name.err.log"
  $null = $p.Handle   # without this, Windows PowerShell 5.1 loses the exit code
  if (-not $p.WaitForExit($minutes * 60000)) { throw "'kwaainet $argv' still running after $minutes minutes (logs in $Base)" }
  $script:code = $p.ExitCode
}
$bin = "$Base\bin"; $other = "$Base\other"; $k = "$Base\k"; $tmp = "$Base\tmp"
New-Item -ItemType Directory -Force $bin, $other, $k, $tmp | Out-Null
Copy-Item $Src "$bin\kwaainet.exe"; Copy-Item $Src "$other\kwaainet.exe"   # a different copy, first on PATH
@"
announce_self: false
initial_peers: []
trusted_relays: []
enable_upnp: false
enable_mdns: false
port: 0
grpc_port: 0
vpk_enabled: false
ollama_manage: false
ollama_port: 1
no_relay: true
decentralized_dht: false
health_monitoring:
  enabled: false
  api_endpoint: http://127.0.0.1:1/
contribute:
  storage: false
  shards: false
  auto_update: false
"@ | Set-Content -Encoding ascii "$k\config.yaml"
$free = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0); $free.Start(); $port = $free.LocalEndpoint.Port; $free.Stop()
$saved = @{}
$vars = @{ KWAAINET_HOME = $k; KWAAINET_SOCKET = "/ip4/127.0.0.1/tcp/$port"; KWAAINET_GRPC_PORT = "0"; KWAAINET_NO_AUTO_UPDATE = "1"; TEMP = $tmp; TMP = $tmp; PATH = "$other;$env:PATH" }
foreach ($v in $vars.Keys) { $saved[$v] = [Environment]::GetEnvironmentVariable($v); Set-Item "env:$v" $vars[$v] }
$new = $null
try {
  $ErrorActionPreference = "Continue"
  $pidFile = "$k\run\kwaainet.pid"
  Run start 2 @('start', '--daemon', '--no-contribute')
  for ($i = 0; $i -lt 40 -and -not (Test-Path $pidFile); $i++) { Start-Sleep -Milliseconds 500 }
  Start-Sleep 5
  $old = (Get-Content $pidFile).Trim()
  Check "node started from the old binary" (ExeOf $old) "$bin\kwaainet.exe"
  Run update 30 @('update', '--force')
  "  update exit=$script:code"
  for ($i = 0; $i -lt 60; $i++) {
    $new = if (Test-Path $pidFile) { (Get-Content $pidFile).Trim() } else { $null }
    if ($new -and $new -ne $old -and (ExeOf $new)) { break }
    Start-Sleep -Milliseconds 500
  }
  Start-Sleep 2
  Check "daemon runs the installed binary" (ExeOf $new) "$bin\kwaainet.exe"
  Check "installed version" ((& "$bin\kwaainet.exe" --version) -split ' ')[1] "0.7.7"
  Check "the other copy on PATH is untouched" ((& "$other\kwaainet.exe" --version) -split ' ')[1] "0.7.6"
  Check "temp files left" (@(Get-ChildItem $tmp -Filter "kwaainet-up*").Count) 0
  Get-ChildItem $bin | Select-Object Name, Length | Format-Table | Out-String
  Get-Content "$Base\update.log", "$Base\update.err.log" | Select-Object -Last 12
  Run stop 2 @('stop'); Start-Sleep 3
  if ($new -and (ExeOf $new)) { "  FAIL node $new still running"; $script:fail = 1 }
} finally {
  # Whatever happened, leave nothing of ours running. Only programs in the work dir.
  Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -like "$Base\*" } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  foreach ($v in $saved.Keys) { if ($null -eq $saved[$v]) { Remove-Item "env:$v" -ErrorAction SilentlyContinue } else { Set-Item "env:$v" $saved[$v] } }
}
if ($script:fail) { "FAILURES ABOVE (logs in $Base)" } else { "ALL PASS" }
exit $script:fail
