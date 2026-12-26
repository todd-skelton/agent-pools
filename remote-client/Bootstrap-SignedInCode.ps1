#Requires -Version 7.2
<#
.SYNOPSIS
Installs the pool's local client (the splitter) from this repository's latest client release. No
admin rights and no local build. Neither Claude Code nor Codex has to be installed.

.DESCRIPTION
The splitter carries messages between conversations and machines, shows the pool's alerts and
routes Claude Code to the pool. Claude's settings are written even where Claude is not installed
yet, so it uses the pool from its first start. Run from a clone of this repo, on a machine set up
with Connect-Machine.ps1 or one that reaches the pool through Claude Desktop's 'Agent Pools'
gateway entry (Connect-AgentPools.ps1 without -SignedInCode):

  pwsh -NoProfile -ExecutionPolicy Bypass -File .\remote-client\Bootstrap-SignedInCode.ps1

1. Reads the pool URL and this machine's pool key from the gateway entry Desktop has applied
   (%LOCALAPPDATA%\Claude-3p\configLibrary), and checks the key with one request to the pool
   before installing anything. Desktop saves the key DPAPI-encrypted for this user; the script
   opens it the same way. The key is never printed (only the start of its SHA-256); it goes into
   the client's DPAPI store, replacing a stored one. Without an entry, an installed client's key
   is used, then the URL and key set up by Connect-Machine.ps1 under -MachineRoot
   (default $HOME\.agent-pools). -PromptKey asks for the key instead (hidden input).
2. Downloads pools-rs.exe and its .sha256 from the GitHub release (-Release, default the one the
   pool approved, or the latest when it approved none) and refuses a file whose hash does not match.
3. Runs Connect-ClaudeCode.ps1 (protected client directory, at-logon task, health and pool
   checks, Claude settings), then Register-ClaudeModels.ps1 (OpenAI and Claude picker entries
   and pool subagents) and restarts the client so it serves them.

The gateway entry is left in place. Afterwards, to use Claude, sign in to Claude.ai (claude auth login
--claudeai), switch Claude Desktop to 'Sign in with Claude.ai' and local Code, and turn on
Remote Control. -StageOnly downloads and stages the client without changing Claude or tasks.
Later releases install with <client directory>\update.cmd, which needs no clone; rerunning this
script upgrades too.
#>
[CmdletBinding()]
param(
  [string]$Url,
  [string]$Release,
  [string]$Repo = 'todd-skelton/agent-pools',
  [string]$ClientRoot = (Join-Path $HOME '.agent-pools\claude-split'),
  [string]$ClaudeProfile = $(if ($env:CLAUDE_CONFIG_DIR) { $env:CLAUDE_CONFIG_DIR } else { Join-Path $HOME '.claude' }),
  [switch]$SkipModels,
  [switch]$StageOnly,
  [switch]$PromptKey,
  [string]$MachineRoot = (Join-Path $HOME '.agent-pools')
)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'The client uses Windows DPAPI and Task Scheduler.' }
if ($Repo -notmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') { throw '-Repo must be owner/name.' }
if ($Release -and $Release -notmatch '^[A-Za-z0-9_.-]+$') { throw '-Release must be latest or a release tag.' }
$ClientRoot = [IO.Path]::GetFullPath($ClientRoot)
$taskName = 'Agent Pools - Claude split'

# 1. Pool URL and key from the gateway entry Claude Desktop has applied (the one it is using),
#    else the first 'Agent Pools' entry.
$entry = $null; $entryName = $null
$library = Join-Path $env:LOCALAPPDATA 'Claude-3p\configLibrary'
$metaPath = Join-Path $library '_meta.json'
if (Test-Path -LiteralPath $metaPath) {
  $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
  $candidates = @($meta.entries | Where-Object { $_.id -eq $meta.appliedId }) + @($meta.entries | Where-Object { $_.name -eq 'Agent Pools' -and $_.id -ne $meta.appliedId })
  foreach ($c in $candidates) {
    if ($c.id -notmatch '^[A-Za-z0-9-]+$') { continue }
    $path = Join-Path $library "$($c.id).json"
    if (-not (Test-Path -LiteralPath $path)) { continue }
    $e = Get-Content -LiteralPath $path -Raw | ConvertFrom-Json
    if ($e.inferenceGatewayBaseUrl -and $e.inferenceGatewayApiKey) { $entry = $e; $entryName = "'$($c.name)'$(if ($c.id -eq $meta.appliedId) { ' (applied)' })"; break }
  }
}
if (-not $Url -and $entry) { $Url = $entry.inferenceGatewayBaseUrl }
$existing = Join-Path $ClientRoot 'splitter.json'
if (-not $Url -and (Test-Path -LiteralPath $existing)) { $Url = (Get-Content -LiteralPath $existing -Raw | ConvertFrom-Json).poolOrigin }
$machine = Join-Path $MachineRoot 'machine.json'
if (-not $Url -and (Test-Path -LiteralPath $machine)) { $Url = (Get-Content -LiteralPath $machine -Raw | ConvertFrom-Json).url }
if (-not $Url) { throw "No gateway entry, installed client or machine setup to take the pool URL from; pass -Url https://<pool host>." }
$Url = $Url.TrimEnd('/')
$connect = @{ Url = $Url; ClientRoot = $ClientRoot; ClaudeProfile = $ClaudeProfile; StageOnly = $StageOnly }
# Claude Desktop keeps a saved key encrypted at rest: a short marker, then a base64 Windows DPAPI
# blob for this user (every such blob starts with the same provider header, AQAAANCMnd8B... in
# base64). The same user opens it with one DPAPI call; the key then goes only to the client's
# own DPAPI store. Desktop's native binding (app 19.9903) protects with the entropy
# 'anthropic.claude.crossProfileSecret.v1' and wraps the key as
# '<that string>:{"configLibrary":{"key":"inferenceGatewayApiKey","value":"<key>"}}'.
# Nothing here may put a decrypted value in an error or output.
$desktopSecret = 'anthropic.claude.crossProfileSecret.v1'
function Open-DesktopKey([string]$value) {
  $at = $value.IndexOf('AQAAANCMnd8BFdERjHoAwE', [StringComparison]::Ordinal)
  if ($at -lt 0) { return $value.Trim() }
  try { $blob = [Convert]::FromBase64String([regex]::Match($value.Substring($at), '^[A-Za-z0-9+/]+=*').Value) } catch { return $null }
  foreach ($entropy in @($null, [Text.Encoding]::UTF8.GetBytes($desktopSecret))) {
    try { $plain = [Text.Encoding]::UTF8.GetString([Security.Cryptography.ProtectedData]::Unprotect($blob, $entropy, [Security.Cryptography.DataProtectionScope]::CurrentUser)).Trim() }
    catch { continue }
    if ($plain.StartsWith("${desktopSecret}:", [StringComparison]::Ordinal)) {
      try { $wrapped = $plain.Substring($desktopSecret.Length + 1) | ConvertFrom-Json -ErrorAction Stop } catch { return $null }
      if ($wrapped.configLibrary.key -cne 'inferenceGatewayApiKey') { return $null }
      return ([string]$wrapped.configLibrary.value).Trim()
    }
    return $plain
  }
  $null
}
# The gateway entry's key wins over a stored one, so a rerun replaces a key that was wrong.
$key = $null; $keySource = $null
$stored = Join-Path $ClientRoot 'pool-key.dpapi'
$machineKey = Join-Path $MachineRoot 'machine-key.dpapi'
if ($PromptKey) {
  if ([Console]::IsInputRedirected) { throw '-PromptKey needs a terminal for the hidden prompt.' }
  $secure = Read-Host 'Registered Agent Pools machine key' -AsSecureString
  $key = [Management.Automation.PSCredential]::new('k', $secure).GetNetworkCredential().Password.Trim(); $keySource = 'the prompt'
} elseif ($entry) {
  $key = Open-DesktopKey ([string]$entry.inferenceGatewayApiKey); $keySource = "Claude Desktop's gateway entry $entryName"
  if (-not $key) { throw "Could not open the key Claude Desktop saved in $entryName (it is encrypted and this user's DPAPI could not read it). Rerun in a terminal with -PromptKey. Nothing was installed." }
} elseif (Test-Path -LiteralPath $stored) {
  $key = [Text.Encoding]::UTF8.GetString([Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($stored), $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)); $keySource = 'the installed client'
} elseif (Test-Path -LiteralPath $machineKey) {
  $key = [Text.Encoding]::UTF8.GetString([Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($machineKey), $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)); $keySource = "this machine's key (Connect-Machine.ps1)"
} elseif ([Console]::IsInputRedirected) {
  throw "No pool key: no gateway entry here and no installed client. Run this in a terminal to enter the key, or issue one on the pool host with ops\Remote-Client.ps1 -Add <name>."
} else {
  $secure = Read-Host 'Registered Agent Pools machine key' -AsSecureString
  $key = [Management.Automation.PSCredential]::new('k', $secure).GetNetworkCredential().Password.Trim(); $keySource = 'the prompt'
}
# One authenticated read, sent the way the client sends it, before anything is installed. The
# pool compares keys by SHA-256; the prefix printed here can be matched against the pool's
# state/remote-clients.json without showing the key. Errors from here on name only the status
# and the exception type: a request's exception message can quote its headers, and so the key.
$prefix = -join ([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes([string]$key))[0..5] | ForEach-Object { $_.ToString('x2') })
"Pool key from $keySource (sha256 $prefix...)."
if ($key -notmatch '^[A-Za-z0-9._~+/=-]{16,512}$') { throw "The key from $keySource (sha256 $prefix...) is not in a usable form, so it was not sent. Nothing was installed." }
try { $null = Invoke-RestMethod -Uri "$Url/v1/agent-pools/models" -Headers @{ Authorization = "Bearer $key" } -NoProxy -TimeoutSec 30 -MaximumRedirection 0 }
catch {
  $code = if ($_.Exception.Response) { [int]$_.Exception.Response.StatusCode } else { 0 }
  if ($code -eq 401) { throw "The pool at $Url rejected the key from $keySource (sha256 $prefix...). Nothing was installed." }
  if ($code -eq 429) { throw "The pool at $Url is refusing this address after too many failed keys; wait 15 minutes. Nothing was installed." }
  throw "Could not check the key against $Url (HTTP $code, $($_.Exception.GetType().Name)). Nothing was installed."
}
"The pool accepted the key."
if (-not $Release) {
  # The release the pool approved for its machines. A pool without one, or an older gateway, answers 404.
  $Release = 'latest'
  try { $approved = [string](Invoke-RestMethod -Uri "$Url/v1/agent-pools/client" -Headers @{ Authorization = "Bearer $key" } -NoProxy -TimeoutSec 30 -MaximumRedirection 0).version }
  catch {
    $code = if ($_.Exception.Response) { [int]$_.Exception.Response.StatusCode } else { 0 }
    if ($code -ne 404) { throw "Could not read the pool's approved client release (HTTP $code, $($_.Exception.GetType().Name)). Nothing was installed; pass -Release to choose one." }
    $approved = $null
  }
  if ($approved) {
    if ($approved -notmatch '^[A-Za-z0-9][A-Za-z0-9_.-]*$') { throw "The pool's approved client release has an invalid name. Nothing was installed." }
    $Release = $approved
  }
}
$connect.PoolKey = ConvertTo-SecureString -String $key -AsPlainText -Force
$key = $null

# 2. The release binary, checked against its published hash.
$base = if ($Release -eq 'latest') { "https://github.com/$Repo/releases/latest/download" } else { "https://github.com/$Repo/releases/download/$Release" }
# From PowerShell 7.4 -TimeoutSec limits only the connection: a transfer that stops part way would
# wait for ever, so limit the silence between reads too, and try again.
function Save-Download([string]$uri, [string]$file) {
  $limits = @{ TimeoutSec = 300 }
  if ((Get-Command Invoke-WebRequest).Parameters.ContainsKey('OperationTimeoutSeconds')) { $limits = @{ ConnectionTimeoutSeconds = 30; OperationTimeoutSeconds = 30 } }
  for ($try = 1; ; $try++) {
    try { Invoke-WebRequest -Uri $uri -OutFile $file @limits; return }
    catch { if ($try -ge 4) { throw }; "Download stopped ($($_.Exception.Message)); trying again." | Out-Host; Start-Sleep -Seconds $try }
  }
}
$download = Join-Path ([IO.Path]::GetTempPath()) ('agent-pools-client-' + [Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($download) | Out-Null
try {
  $exe = Join-Path $download 'pools-rs.exe'
  try {
    Save-Download "$base/pools-rs.exe" $exe
    Save-Download "$base/pools-rs.exe.sha256" "$exe.sha256"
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
  $port = [int](Get-Content -LiteralPath $existing -Raw | ConvertFrom-Json).port
  $localKey = [IO.File]::ReadAllText((Join-Path $ClientRoot 'proxy-key.txt'))
  $headers = @{ 'Proxy-Authorization' = 'Basic ' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('probe:' + $localKey)) }
  function Get-Instance {
    try { $h = Invoke-RestMethod "http://127.0.0.1:$port/health" -Headers $headers -NoProxy -TimeoutSec 1 } catch { return $null }
    if ($h.service -eq 'agent-pools-claude-split') { $h.instanceId }
  }
  # Stopping a task only asks for it. A start before the old process is gone does nothing, and
  # that process may still answer: wait for it to go, then for another instance.
  $before = Get-Instance
  Stop-ScheduledTask -TaskName $taskName
  for ($i = 0; $i -lt 60 -and ((Get-ScheduledTask -TaskName $taskName).State -eq 'Running' -or (Get-Instance)); $i++) { Start-Sleep -Milliseconds 250 }
  Start-ScheduledTask -TaskName $taskName
  $healthy = $false
  for ($i = 0; $i -lt 60 -and -not $healthy; $i++) {
    $now = Get-Instance
    $healthy = $now -and $now -ne $before
    if (-not $healthy) { Start-Sleep -Milliseconds 250 }
  }
  if (-not $healthy) { throw "The client did not come back after loading the model picker; check the '$taskName' task." }
  'Client running with the model picker loaded.'
  'Restart Claude and Codex, where installed, to load the messaging tools.'
  'To use Claude, as yourself: claude auth login --claudeai; switch Claude Desktop to "Sign in with Claude.ai" and local Code (quit and reopen it); turn on Remote Control.'
} finally {
  Remove-Item -LiteralPath $download -Recurse -Force -ErrorAction SilentlyContinue
}
