#Requires -Version 7.2
<#
.SYNOPSIS
Installs signed-in Claude Code routing from this repository's latest client release. No admin
rights and no local build.

.DESCRIPTION
Meant for a machine that already reaches the pool through Claude Desktop's 'Agent Pools'
gateway entry (Connect-AgentPools.ps1 without -SignedInCode), run from a clone of this repo:

  pwsh -NoProfile -ExecutionPolicy Bypass -File .\remote-client\Bootstrap-SignedInCode.ps1

1. Reads the pool URL and this machine's pool key from that gateway entry
   (%LOCALAPPDATA%\Claude-3p\configLibrary). The key is never printed; it goes straight into
   the client's DPAPI store. Without the entry, pass -Url; the key is then prompted for
   (hidden input), so run it in a terminal. A client that is already installed keeps its key.
2. Downloads pools-rs.exe and its .sha256 from the GitHub release (-Release, default the
   latest) and refuses a file whose hash does not match.
3. Runs Connect-ClaudeCode.ps1 (protected client directory, at-logon task, health and pool
   checks, Claude settings), then Register-ClaudeModels.ps1 (OpenAI and Claude picker entries
   and pool subagents) and restarts the client so it serves them.

The gateway entry is left in place. Afterwards sign in to Claude.ai (claude auth login
--claudeai), switch Claude Desktop to 'Sign in with Claude.ai' and local Code, and turn on
Remote Control. -StageOnly downloads and stages the client without changing Claude or tasks.
Rerun it to upgrade to a newer release.
#>
[CmdletBinding()]
param(
  [string]$Url,
  [string]$Release = 'latest',
  [string]$Repo = 'todd-skelton/agent-pools',
  [string]$ClientRoot = (Join-Path $HOME '.agent-pools\claude-split'),
  [string]$ClaudeProfile = $(if ($env:CLAUDE_CONFIG_DIR) { $env:CLAUDE_CONFIG_DIR } else { Join-Path $HOME '.claude' }),
  [switch]$SkipModels,
  [switch]$StageOnly
)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'The client uses Windows DPAPI and Task Scheduler.' }
if ($Repo -notmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') { throw '-Repo must be owner/name.' }
if ($Release -ne 'latest' -and $Release -notmatch '^[A-Za-z0-9_.-]+$') { throw '-Release must be latest or a release tag.' }
$ClientRoot = [IO.Path]::GetFullPath($ClientRoot)
$taskName = 'Agent Pools - Claude split'

# 1. Pool URL and key from Claude Desktop's gateway entry, when there is one.
$entry = $null
$library = Join-Path $env:LOCALAPPDATA 'Claude-3p\configLibrary'
$metaPath = Join-Path $library '_meta.json'
if (Test-Path -LiteralPath $metaPath) {
  $ours = @((Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json).entries | Where-Object { $_.name -eq 'Agent Pools' }) | Select-Object -First 1
  if ($ours -and $ours.id -match '^[A-Za-z0-9-]+$') {
    $entryPath = Join-Path $library "$($ours.id).json"
    if (Test-Path -LiteralPath $entryPath) { $entry = Get-Content -LiteralPath $entryPath -Raw | ConvertFrom-Json }
  }
}
if (-not $Url -and $entry) { $Url = $entry.inferenceGatewayBaseUrl }
$existing = Join-Path $ClientRoot 'splitter.json'
if (-not $Url -and (Test-Path -LiteralPath $existing)) { $Url = (Get-Content -LiteralPath $existing -Raw | ConvertFrom-Json).poolOrigin }
if (-not $Url) { throw "No 'Agent Pools' gateway entry or installed client to take the pool URL from; pass -Url https://<pool host>." }
$connect = @{ Url = $Url.TrimEnd('/'); ClientRoot = $ClientRoot; ClaudeProfile = $ClaudeProfile; StageOnly = $StageOnly }
$hasKey = (Test-Path -LiteralPath (Join-Path $ClientRoot 'pool-key.dpapi')) -or (Test-Path -LiteralPath (Join-Path $ClientRoot 'pool-key.clixml'))
if (-not $hasKey) {
  if ($entry -and $entry.inferenceGatewayApiKey) {
    $connect.PoolKey = ConvertTo-SecureString -String ([string]$entry.inferenceGatewayApiKey).Trim() -AsPlainText -Force
    "Using this machine's pool key from Claude Desktop's 'Agent Pools' gateway entry."
  } elseif ([Console]::IsInputRedirected) {
    throw "No pool key: no 'Agent Pools' gateway entry here and no installed client. Run this in a terminal to enter the key, or issue one on the pool host with ops\Remote-Client.ps1 -Add <name>."
  }
}

# 2. The release binary, checked against its published hash.
$base = if ($Release -eq 'latest') { "https://github.com/$Repo/releases/latest/download" } else { "https://github.com/$Repo/releases/download/$Release" }
$download = Join-Path ([IO.Path]::GetTempPath()) ('agent-pools-client-' + [Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($download) | Out-Null
try {
  $exe = Join-Path $download 'pools-rs.exe'
  try {
    Invoke-WebRequest -Uri "$base/pools-rs.exe" -OutFile $exe -TimeoutSec 300
    Invoke-WebRequest -Uri "$base/pools-rs.exe.sha256" -OutFile "$exe.sha256" -TimeoutSec 60
    $published = (Get-Content -LiteralPath "$exe.sha256" -Raw).Trim().Split(' ')[0].ToLowerInvariant()
  } catch { throw "Could not download the client release from $base ($($_.Exception.Message))." }
  $actual = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($published -notmatch '^[0-9a-f]{64}$' -or $actual -ne $published) { throw "Downloaded pools-rs.exe does not match the release's SHA-256; nothing was installed." }
  "Downloaded pools-rs.exe ($Release, sha256 $actual)."

  # 3. Install, then the model picker.
  & (Join-Path $PSScriptRoot 'Connect-ClaudeCode.ps1') -Exe $exe @connect
  $native = Join-Path $ClientRoot "bin\$actual\pools-rs.exe"
  if ($StageOnly -or $SkipModels) { return }
  & (Join-Path $PSScriptRoot 'Register-ClaudeModels.ps1') -Exe $native -ClientRoot $ClientRoot -ClaudeProfile $ClaudeProfile
  Stop-ScheduledTask -TaskName $taskName
  Start-ScheduledTask -TaskName $taskName
  $port = [int](Get-Content -LiteralPath $existing -Raw | ConvertFrom-Json).port
  $localKey = [IO.File]::ReadAllText((Join-Path $ClientRoot 'proxy-key.txt'))
  $headers = @{ 'Proxy-Authorization' = 'Basic ' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('probe:' + $localKey)) }
  $healthy = $false
  for ($i = 0; $i -lt 60 -and -not $healthy; $i++) {
    try { $healthy = (Invoke-RestMethod "http://127.0.0.1:$port/health" -Headers $headers -NoProxy -TimeoutSec 1).service -eq 'agent-pools-claude-split' } catch { Start-Sleep -Milliseconds 250 }
  }
  if (-not $healthy) { throw "The client did not come back after loading the model picker; check the '$taskName' task." }
  'Client running with the model picker loaded.'
  'Next, as yourself: claude auth login --claudeai; switch Claude Desktop to "Sign in with Claude.ai" and local Code (quit and reopen it); turn on Remote Control.'
} finally {
  Remove-Item -LiteralPath $download -Recurse -Force -ErrorAction SilentlyContinue
}
