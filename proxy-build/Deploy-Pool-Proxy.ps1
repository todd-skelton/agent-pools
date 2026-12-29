<#
.SYNOPSIS
Builds and installs the pool proxy with the pool runtime, switches to it when asked, or goes back to
the proxy before.

.DESCRIPTION
-Version <v> builds pool-proxy and the two pools-shadow binaries and installs them through
deploy\Install-Pool-Rs.ps1. Nothing is restarted and the running proxy stays selected.

-Version <v> -Cutover also selects that pool-proxy and restarts the service, which retires the
running proxy and starts this one. On the live install it needs "token-refresh-owner: true" in
proxy.yaml and -CanarySha256, the SHA-256 of the pool-proxy build that passed the canary. A new
build is another file, so a cutover normally takes the canary's build with -SkipBuild.

-Rollback selects the proxy the cutover replaced (state\proxy-cutover.json) and restarts the
service. No build is removed by any of these.

Cut over when no turn is streaming: the old proxy is stopped, so requests on it fail. A cutover is
refused while requests are held open by the proxy's outage hold, or when that cannot be read, unless
-Force. The live install is refused without -Live.
#>
[CmdletBinding(DefaultParameterSetName = 'Deploy')]
param(
  [Parameter(ParameterSetName = 'Deploy', Mandatory)][ValidatePattern('^[0-9A-Za-z][0-9A-Za-z._-]*$')][string]$Version,
  [Parameter(ParameterSetName = 'Deploy')][switch]$SkipBuild,
  [Parameter(ParameterSetName = 'Deploy')][switch]$Cutover,
  [Parameter(ParameterSetName = 'Deploy')][ValidatePattern('^[0-9A-Fa-f]{64}$')][string]$CanarySha256,
  [Parameter(ParameterSetName = 'Deploy')][switch]$Force,
  [Parameter(ParameterSetName = 'Deploy')][switch]$RegisterTasks,
  [Parameter(ParameterSetName = 'Rollback', Mandatory)][switch]$Rollback,
  [Parameter(Mandatory)][string]$Root,
  [string]$TaskPrefix = 'Agent Pools (rs)',
  [switch]$Live
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '..\deploy\common.ps1')
$target = Resolve-PoolRoot $Root $Live.IsPresent
$poolRoot = $target.Root
$repo = Split-Path -Parent $PSScriptRoot
$installer = Join-Path $PSScriptRoot '..\deploy\Install-Pool-Rs.ps1'
$restart = Join-Path $PSScriptRoot '..\deploy\Restart-Pool-Rs.ps1'
$common = @{ Root = $poolRoot; TaskPrefix = $TaskPrefix; Live = $target.Live }

function Assert-NoHeldRequests {
  $port = (Read-Json (Join-Path $poolRoot 'state\install.json')).supervisorPort
  if (-not $port) { $port = 8318 }
  try { $active = [int](Invoke-RestMethod -Uri "http://127.0.0.1:$port/api/status" -TimeoutSec 5).holds.active }
  catch { throw "cannot read held requests from the service on port $port ($($_.Exception.Message)); pass -Force to cut over anyway" }
  if ($active -gt 0) { throw "$active request(s) are held open by the proxy's outage hold and would fail. Wait for the hold to clear or pass -Force." }
}

if ($Rollback) {
  & $installer @common -RollbackProxy
  & $restart @common -Step service -ProxyCutover
  return
}

if ($CanarySha256 -and -not $Cutover) { throw '-CanarySha256 goes with -Cutover' }
$release = Join-Path $repo 'target\release'
if (-not $SkipBuild) {
  Push-Location -LiteralPath $repo
  try {
    & cargo build --locked --release -p pools-shadow
    if ($LASTEXITCODE -ne 0) { throw 'Rust pool binaries failed to build' }
    & cargo build --locked --release --manifest-path pool-proxy/Cargo.toml --target-dir target
    if ($LASTEXITCODE -ne 0) { throw 'Rust pool binaries failed to build' }
  } finally { Pop-Location }
}
$shadow = Join-Path $release 'pools-shadow.exe'
if (-not (Test-Path -LiteralPath $shadow)) { throw "$shadow is missing" }
$install = @{ Exe = $shadow; Version = $Version; RegisterTasks = $RegisterTasks }
if (-not $Cutover) {
  & $installer @common @install
  "installed, not cut over; pool-proxy.exe is $((Get-FileHash -LiteralPath (Join-Path $release 'pool-proxy.exe') -Algorithm SHA256).Hash.ToLowerInvariant())"
  return
}

if (-not $Force) { Assert-NoHeldRequests }
$select = @{ SelectProxy = $true }
if ($CanarySha256) { $select.CanarySha256 = $CanarySha256 }
& $installer @common @install @select
try { & $restart @common -Step service -ProxyCutover }
catch { throw "the cutover did not finish: $($_.Exception.Message). Back to the proxy before: Deploy-Pool-Proxy.ps1 -Root '$poolRoot' -Rollback$(if ($target.Live) { ' -Live' })" }
"cut over to $(Get-SelectedProxy $poolRoot)"
