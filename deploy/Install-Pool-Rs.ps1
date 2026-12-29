<#
.SYNOPSIS
Installs a build of the port into <Root>\pool-rs\<Version>\ and points the wrapper at it.

.DESCRIPTION
1. Copies pools-shadow.exe, pools-rs.exe and pool-proxy.exe into <Root>\pool-rs\<Version>\,
   with build.json (their SHA-256 values and the commit). The stylesheets and static files are
   built into the program (corten::assets::embed!), so there is no static folder. A version is
   never replaced: the same version again must be the same files.
2. Writes pool-rs.json ("current", "previous", "tailnet"). Which proxy runs (state\install.json's
   proxyBinary) does not change, and is said.
3. Points each of the port's tasks that is registered at the new version's pools-rs.exe (the
   action only). With -RegisterTasks, registers "<TaskPrefix> - subscriptions",
   "- public gateway", "- cloudflare tunnel" and "- backup"; a task registered here for
   the first time is left Disabled (Enable-ScheduledTask, or ops\Set-Public-Gateway.ps1
   for the gateway's and the tunnel's, enables it). An existing task keeps its triggers,
   settings and state; only its action changes, and a keepalive registered before 0.2.28 that
   ended its running task every day (StopAtDurationEnd) is corrected.

-Use <Version> points "current" and the tasks at a version already installed (a rollback).
Either way a running command keeps its version until Restart-Pool-Rs.ps1 starts it again.

-SelectProxy, with either, points proxyBinary at the version's pool-proxy.exe. On the live install
that needs, or nothing is changed:
  - "token-refresh-owner: true" in proxy.yaml, set by hand: the proxy refreshes the tokens, and
    no other proxy may use its auth-dir;
  - -CanarySha256, the SHA-256 of the pool-proxy build that passed the canary: this build.
state\proxy-cutover.json records it with the proxy it replaces and that build's SHA-256. The
service checks the same before it retires a running proxy.
-RollbackProxy selects that recorded proxy again. Either takes effect at the service's next start,
whatever starts it; Restart-Pool-Rs.ps1 does it with -ProxyCutover.

The live install is refused without -Live, as the program refuses it.
#>
[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
  [Parameter(Mandatory)][string]$Root,
  [Parameter(ParameterSetName = 'Install', Mandatory)][string]$Exe,
  [Parameter(ParameterSetName = 'Install', Mandatory)][ValidatePattern('^[0-9A-Za-z][0-9A-Za-z._-]*$')][string]$Version,
  [Parameter(ParameterSetName = 'Use', Mandatory)][ValidatePattern('^[0-9A-Za-z][0-9A-Za-z._-]*$')][string]$Use,
  [Parameter(ParameterSetName = 'Install')][Parameter(ParameterSetName = 'Use')][switch]$SelectProxy,
  [Parameter(ParameterSetName = 'Install')][Parameter(ParameterSetName = 'Use')][ValidatePattern('^[0-9A-Fa-f]{64}$')][string]$CanarySha256,
  [Parameter(ParameterSetName = 'RollbackProxy', Mandatory)][switch]$RollbackProxy,
  [string]$TaskPrefix = 'Agent Pools (rs)',
  [string]$TailnetOrigin,
  [string]$TailnetOwner,
  [switch]$RegisterTasks,
  [switch]$Live
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'common.ps1')
$target = Resolve-PoolRoot $Root $Live.IsPresent
$Root = $target.Root
$repo = Split-Path -Parent $PSScriptRoot
$homeDir = Join-Path $Root 'pool-rs'
$settingsFile = Join-Path $homeDir 'pool-rs.json'
$settings = Read-Json $settingsFile
if (-not $settings) { $settings = [pscustomobject]@{} }

if ($CanarySha256 -and -not $SelectProxy) { throw '-CanarySha256 goes with -SelectProxy' }
$cutoverFile = Join-Path $Root 'state\proxy-cutover.json'

function Set-Current([string]$v) {
  if (-not (Test-Path -LiteralPath (Join-Path $homeDir "$v\pools-shadow.exe"))) { throw "version $v is not installed in $homeDir" }
  $was = $settings.current
  $settings | Add-Member -Force NoteProperty current $v
  if ($was -and $was -ne $v) { $settings | Add-Member -Force NoteProperty previous $was }
}

function Set-ProxyBinary([string]$binary) {
  $installPath = Join-Path $Root 'state\install.json'
  $install = Read-Json $installPath
  if (-not $install) { throw "$installPath is missing or is not JSON" }
  $install | Add-Member -Force NoteProperty proxyBinary $binary
  Write-Json $installPath $install
}

# Points proxyBinary at version $v's pool-proxy.exe (Assert-ProxyCutover passed). The record goes
# first: alone it selects nothing.
function Select-ProxyOf([string]$v) {
  $was = Get-SelectedProxy $Root
  $binary = "pool-rs/$v/pool-proxy.exe"
  $legacy = $legacyHash = $null
  if (Test-Path -LiteralPath $cutoverFile -PathType Leaf) {
    $legacy = $was
    $legacyHash = (Get-FileHash -LiteralPath (Resolve-ProxyPath $Root $legacy) -Algorithm SHA256).Hash.ToLowerInvariant()
  }
  $record = [ordered]@{ proxyBinary = $binary; canarySha256 = "$CanarySha256".ToLowerInvariant(); legacyProxyBinary = $legacy; legacySha256 = $legacyHash; selectedAt = (Get-Date).ToUniversalTime().ToString('o') }
  Write-Json $cutoverFile $record
  Set-ProxyBinary $binary
  "proxy: $binary selected (was $was); the service's next start switches to it, whatever starts it"
  if ($legacy) { 'back to the previous proxy: Install-Pool-Rs.ps1 -RollbackProxy, then Restart-Pool-Rs.ps1 -Step service -ProxyCutover' }
}

if ($RollbackProxy) {
  $was = Get-SelectedProxy $Root
  $legacy = (Read-Json $cutoverFile).legacyProxyBinary
  if (-not $legacy) { throw "$cutoverFile names no proxy to go back to" }
  if (-not (Test-Path -LiteralPath (Resolve-ProxyPath $Root $legacy) -PathType Leaf)) { throw "the previous proxy $legacy is not there" }
  Set-ProxyBinary $legacy
  "proxy: $legacy selected (was $was); Restart-Pool-Rs.ps1 -Step service -ProxyCutover switches to it"
  'the service starts it only while it is the build legacySha256 names and proxy.yaml has token-refresh-owner: true'
  return
}

if ($PSCmdlet.ParameterSetName -eq 'Use') {
  if ($SelectProxy) { Assert-ProxyCutover $Root $target.Live (Join-Path $homeDir "$Use\pool-proxy.exe") $CanarySha256 }
  Set-Current $Use
  Write-Json $settingsFile $settings
  foreach ($t in Get-PoolRsTasks $TaskPrefix) { Set-PoolRsTask $Root $Use $t $target.Live -ActionOnly }
  if ($SelectProxy) { Select-ProxyOf $Use } else { "proxy: $(Get-SelectedProxy $Root), not changed" }
  "current: $Use (previous: $($settings.previous)); Restart-Pool-Rs.ps1 runs it"
  return
}

$Exe = (Resolve-Path -LiteralPath $Exe).ProviderPath
$proxyExe = Join-Path (Split-Path -Parent $Exe) 'pool-proxy.exe'
if (-not (Test-Path -LiteralPath $proxyExe)) { throw "$proxyExe is missing: build pool-proxy too (cargo build --release --manifest-path pool-proxy/Cargo.toml --target-dir target)" }
if ($SelectProxy) { Assert-ProxyCutover $Root $target.Live $proxyExe $CanarySha256 }
$hash = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash.ToLowerInvariant()
$proxyHash = (Get-FileHash -LiteralPath $proxyExe -Algorithm SHA256).Hash.ToLowerInvariant()
$dir = Join-Path $homeDir $Version
if (Test-Path -LiteralPath $dir) {
  $had = Read-Json (Join-Path $dir 'build.json')
  if (-not $had -or $had.sha256 -ne $hash -or $had.proxySha256 -ne $proxyHash) { throw "$dir exists with another build; versions are not replaced" }
  "version $Version is already installed (same build)"
} else {
  New-Item -ItemType Directory -Path $dir | Out-Null
  Copy-Item -LiteralPath $Exe -Destination (Join-Path $dir 'pools-shadow.exe')
  # The same program with no console window, for the tasks (built beside it).
  $windowless = Join-Path (Split-Path -Parent $Exe) 'pools-rs.exe'
  if (-not (Test-Path -LiteralPath $windowless)) { throw "$windowless is missing: build both binaries (cargo build -p pools-shadow --release)" }
  Copy-Item -LiteralPath $windowless -Destination (Join-Path $dir 'pools-rs.exe')
  Copy-Item -LiteralPath $proxyExe -Destination (Join-Path $dir 'pool-proxy.exe')
  $commit = (& git -C $repo rev-parse HEAD 2>$null)
  $dirty = [bool](& git -C $repo status --porcelain 2>$null)
  $windowlessHash = (Get-FileHash -LiteralPath $windowless -Algorithm SHA256).Hash.ToLowerInvariant()
  Write-Json (Join-Path $dir 'build.json') ([ordered]@{ version = $Version; sha256 = $hash; proxySha256 = $proxyHash; windowlessSha256 = $windowlessHash; commit = $commit; dirty = $dirty; installedAt = (Get-Date).ToUniversalTime().ToString('o') })
  "installed $Version in $dir"
}
Set-Current $Version
if ($TailnetOrigin -or $TailnetOwner) {
  if (-not ($TailnetOrigin -and $TailnetOwner)) { throw 'pass both -TailnetOrigin and -TailnetOwner, or neither' }
  $settings | Add-Member -Force NoteProperty tailnet ([ordered]@{ origin = $TailnetOrigin; owner = $TailnetOwner })
}
Write-Json $settingsFile $settings
"current: $($settings.current) (previous: $($settings.previous))"
if ($SelectProxy) { Select-ProxyOf $Version } else { "proxy: $(Get-SelectedProxy $Root), not changed" }

foreach ($t in Get-PoolRsTasks $TaskPrefix) {
  # An existing task gets the new action only (a running instance carries on until restarted).
  $exists = [bool](Get-ScheduledTask -TaskName $t.Name -ErrorAction SilentlyContinue)
  if ($RegisterTasks -and -not $exists) { Set-PoolRsTask $Root $Version $t $target.Live } else { Set-PoolRsTask $Root $Version $t $target.Live -ActionOnly }
}

# The wrapper older versions' tasks started (Run-Pool-Rs.vbs), once no task names it.
$wrapper = Join-Path $homeDir 'Run-Pool-Rs.vbs'
if ((Test-Path -LiteralPath $wrapper) -and -not (Get-ScheduledTask | Where-Object { $_.Actions.Arguments -like "*$wrapper*" })) {
  Remove-Item -LiteralPath $wrapper -ErrorAction SilentlyContinue
  if (Test-Path -LiteralPath $wrapper) { "left $wrapper (still open); the next install removes it" } else { "removed $wrapper (no task starts it)" }
}
