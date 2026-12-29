# Shared by Install-Pool-Rs.ps1, Restart-Pool-Rs.ps1, ops\ and proxy-build\.
$script:LiveRoot = 'D:\Users\ToddS\AgentPools'

# The install at $Root, refused as Install::open refuses it: the live install only with -Live,
# -Live only on the live install, anything else only as a rehearsal outside the live install.
function Resolve-PoolRoot([string]$Root, [bool]$Live) {
  $r = (Resolve-Path -LiteralPath $Root).ProviderPath.TrimEnd('\')
  $l = (Resolve-Path -LiteralPath $script:LiveRoot -ErrorAction SilentlyContinue).ProviderPath
  if ($l) { $l = $l.TrimEnd('\') }
  $isLive = $l -and ($r -ieq $l)
  if ($isLive -and -not $Live) { throw "$r is the live install: pass -Live (cutover only)" }
  if (-not $isLive -and $Live) { throw "-Live names the live install, and $r is not it" }
  if (-not $isLive) {
    if (-not (Test-Path -LiteralPath (Join-Path $r 'state\rehearsal.json'))) { throw "$r is not a rehearsal (state\rehearsal.json is missing)" }
    if ($l -and (($r + '\').StartsWith($l + '\', [StringComparison]::OrdinalIgnoreCase) -or ($l + '\').StartsWith($r + '\', [StringComparison]::OrdinalIgnoreCase))) { throw "$r overlaps the live install" }
  }
  [pscustomobject]@{ Root = $r; Live = [bool]$isLive }
}

function Read-Json([string]$Path) {
  if (-not (Test-Path -LiteralPath $Path)) { return $null }
  (Get-Content -LiteralPath $Path -Raw) | ConvertFrom-Json
}

# UTF-8 without a byte-order mark.
function Write-Json([string]$Path, $Value) {
  [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 6) + "`n", [Text.UTF8Encoding]::new($false))
}

# --- which proxy runs: state\install.json's proxyBinary ------------------------------------------

# install.json's proxyBinary, or the default the service takes without one.
function Get-SelectedProxy([string]$Root) {
  $path = Join-Path $Root 'state\install.json'
  $install = Read-Json $path
  if (-not $install) { throw "$path is missing or is not JSON" }
  if ($install.proxyBinary) { $install.proxyBinary } else { 'pool-rs/current/pool-proxy.exe' }
}

# $Binary as a whole path, as the service reads it.
function Resolve-ProxyPath([string]$Root, [string]$Binary) {
  if ([IO.Path]::IsPathRooted($Binary)) { [IO.Path]::GetFullPath($Binary) } else { [IO.Path]::GetFullPath((Join-Path $Root $Binary)) }
}

# Throws unless the pool-proxy file $File may be selected: what check_proxy asks of it in the
# service (shadow/src/live/mod.rs), and the proxy selected now to go back to. Before the first
# cutover no proxy ran that could be gone back to.
function Assert-ProxyCutover([string]$Root, [bool]$Live, [string]$File, [string]$CanarySha256) {
  if (-not (Test-Path -LiteralPath $File -PathType Leaf)) { throw "$File is not there" }
  $was = Get-SelectedProxy $Root
  $recorded = Test-Path -LiteralPath (Join-Path $Root 'state\proxy-cutover.json') -PathType Leaf
  if ($recorded -and -not (Test-Path -LiteralPath (Resolve-ProxyPath $Root $was) -PathType Leaf)) { throw "the selected proxy $was is not there, so nothing could be rolled back to" }
  if (-not $Live) { return }
  if (-not $CanarySha256) { throw 'selecting a proxy on the live install needs -CanarySha256: the SHA-256 of the pool-proxy build that passed the canary' }
  $hash = (Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash
  if ($hash -ine $CanarySha256) { throw "$File is $($hash.ToLowerInvariant()), not the build that passed the canary ($CanarySha256)" }
  $yaml = Join-Path $Root 'proxy.yaml'
  $lines = @(Get-Content -LiteralPath $yaml | Where-Object { $_ -clike 'token-refresh-owner:*' })
  if ($lines.Count -ne 1 -or $lines[0] -cnotmatch '^token-refresh-owner: +true( +#.*)?\s*$') { throw "$yaml does not have the line 'token-refresh-owner: true': nothing would refresh the tokens" }
}

# The executable of the proxy the service recorded, when that process still runs.
function Get-RunningProxy([string]$Root) {
  $id = (Read-Json (Join-Path $Root 'state\process-proxy.json')).pid
  if (-not $id) { return }
  (Get-CimInstance Win32_Process -Filter "ProcessId=$([int]$id)" | Where-Object Name -eq 'pool-proxy.exe').ExecutablePath
}

# The port's tasks: each starts <Root>\pool-rs\<version>\pools-rs.exe (no console window, so no
# wscript.exe wrapper) with its command. Keepalive: logon plus every 5 minutes, IgnoreNew, no time
# limit; the backup runs daily at 03:30 and at logon.
function Get-PoolRsTasks([string]$Prefix) {
  @(
    [pscustomobject]@{ Key = 'service';   Name = "$Prefix - subscriptions";    Command = 'guardian';        Live = $true;  Keepalive = $true;  Restart = $false; Priority = $null; Description = 'Agent Pools on Corten: the guardian, the service and the proxy.' }
    [pscustomobject]@{ Key = 'gateway';   Name = "$Prefix - public gateway";   Command = 'serve-gateway';   Live = $true;  Keepalive = $true;  Restart = $true;  Priority = 4;     Description = 'Agent Pools on Corten: the public gateway.' }
    [pscustomobject]@{ Key = 'tunnel';    Name = "$Prefix - cloudflare tunnel"; Command = 'tunnel';          Live = $false; Keepalive = $true;  Restart = $true;  Priority = 4;     Description = 'Agent Pools on Corten: cloudflared for the public gateway hostname.' }
    [pscustomobject]@{ Key = 'backup';    Name = "$Prefix - backup";            Command = 'backup';          Live = $false; Keepalive = $false; Restart = $false; Priority = 7;     Description = 'Agent Pools on Corten: the DPAPI-protected backup of the credentials and state.' }
  )
}

# The task action for $Task on $Version of the install at $Root.
function New-PoolRsAction([string]$Root, [string]$Version, $Task, [bool]$Live) {
  $exe = Join-Path $Root "pool-rs\$Version\pools-rs.exe"
  if (-not (Test-Path -LiteralPath $exe)) { throw "$exe is not installed" }
  $arguments = $Task.Command + ' "' + $Root + '"'
  if ($Task.Live -and $Live) { $arguments += ' --live' }
  New-ScheduledTaskAction -Execute $exe -Argument $arguments -WorkingDirectory $Root
}

# Registers $Task (disabled when new; an existing task keeps its state) or, with -ActionOnly,
# points an existing one at $Version and changes nothing else, but for a keepalive that ends its
# running task each day (below), which is corrected.
function Set-PoolRsTask([string]$Root, [string]$Version, $Task, [bool]$Live, [switch]$ActionOnly) {
  $action = New-PoolRsAction $Root $Version $Task $Live
  $existing = Get-ScheduledTask -TaskName $Task.Name -ErrorAction SilentlyContinue
  if ($ActionOnly) {
    if (-not $existing) { return }
    $ending = @($existing.Triggers | Where-Object { $_.Repetition.Interval -and $_.Repetition.StopAtDurationEnd })
    if ($ending) {
      foreach ($t in $ending) { $t.Repetition.StopAtDurationEnd = $false }
      Set-ScheduledTask -TaskName $Task.Name -Action $action -Trigger $existing.Triggers | Out-Null
      return "task '$($Task.Name)' -> $Version; its keepalive no longer ends the running task each day"
    }
    Set-ScheduledTask -TaskName $Task.Name -Action $action | Out-Null
    return "task '$($Task.Name)' -> $Version"
  }
  $user = "$env:USERDOMAIN\$env:USERNAME"
  $triggers = @(New-ScheduledTaskTrigger -AtLogOn -User $user)
  if ($Task.Keepalive) {
    $keepalive = New-ScheduledTaskTrigger -Daily -At '00:00'
    $keepalive.Repetition = (New-ScheduledTaskTrigger -Once -At '00:00' -RepetitionInterval (New-TimeSpan -Minutes 5) -RepetitionDuration (New-TimeSpan -Days 1)).Repetition
    # New-ScheduledTaskTrigger sets this, and Task Scheduler then ends the running task when the
    # day's repetition ends: the gateway and the tunnel were cut every night, and the guardian was ended while its
    # service ran on, which every later guardian stepped aside for (guardian-duplicate).
    $keepalive.Repetition.StopAtDurationEnd = $false
    $triggers += $keepalive
    $opts = @{ ExecutionTimeLimit = [TimeSpan]::Zero; MultipleInstances = 'IgnoreNew'; DontStopIfGoingOnBatteries = $true; AllowStartIfOnBatteries = $true; StartWhenAvailable = $true }
  } else {
    $triggers = @((New-ScheduledTaskTrigger -Daily -At '03:30'), $triggers[0])
    $opts = @{ ExecutionTimeLimit = (New-TimeSpan -Minutes 10); MultipleInstances = 'IgnoreNew'; StartWhenAvailable = $true }
  }
  if ($Task.Restart) { $opts.RestartCount = 999; $opts.RestartInterval = New-TimeSpan -Minutes 1 }
  if ($Task.Priority) { $opts.Priority = $Task.Priority }
  $settingsSet = New-ScheduledTaskSettingsSet @opts
  $settingsSet.Enabled = if ($existing) { $existing.Settings.Enabled } else { $false }
  Register-ScheduledTask -TaskName $Task.Name -Action $action -Trigger $triggers -Settings $settingsSet -Description $Task.Description -Force | Out-Null
  "task '$($Task.Name)': $(if ($settingsSet.Enabled) { 'enabled' } else { 'disabled' }) ($($Task.Command) on $Version)"
}

# The port's processes running $Command for $Root (pools-rs.exe from the tasks; pools-shadow.exe
# by hand or from an older version's wrapper).
function Get-PoolRsProcess([string]$Root, [string]$Command) {
  # The task quotes the root; the guardian's child (Rust's argument quoting) only when it must.
  $want = '(^|\s)' + [regex]::Escape($Command) + '\s+"?' + [regex]::Escape($Root) + '"?(\s|$)'
  Get-CimInstance Win32_Process -Filter "Name='pools-shadow.exe' OR Name='pools-rs.exe'" | Where-Object { $_.CommandLine -and $_.CommandLine -imatch $want }
}

# The process listening on 127.0.0.1:$Port, from netstat (Get-NetTCPConnection took 27 s here).
function Get-PortOwner([int]$Port) {
  foreach ($line in (netstat -ano -p tcp)) {
    if ($line -match ('^\s*TCP\s+127\.0\.0\.1:' + $Port + '\s+\S+\s+LISTENING\s+(\d+)\s*$')) { return Get-CimInstance Win32_Process -Filter "ProcessId=$($Matches[1])" }
  }
}

function Wait-Until([scriptblock]$Test, [int]$Seconds, [string]$What) {
  for ($i = 0; $i -lt $Seconds; $i++) { if (& $Test) { return }; Start-Sleep 1 }
  throw "timed out after $Seconds s waiting for $What"
}
