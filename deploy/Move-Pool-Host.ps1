<#
.SYNOPSIS
Moves the install at -Root to a Linux host (install-pool-rs.sh --units there), and back.

.DESCRIPTION
The two pools never run at once (both would refresh the same tokens). Every file of the install
is carried but its builds (build\, pool-rs\, proxy\, node_modules\): the usage ledger and samples,
the state documents, the event logs, the credentials. The Linux host keeps its own pool-rs\ and
proxy\ builds. -Overlay is a JSON file, {"install": {...}, "paths": {...}}: the install.json
settings that differ there (proxyBinary, claudeCode, orchestratorRoot), and the Windows paths
outside the install that proxy.yaml or the tunnel config name, each with its path there (the
proxy's installed-clients). Paths inside the install are rewritten without it; a Windows path
left over fails the switch before anything starts there.

  Presync  While the pool runs here: everything but the credentials and secrets (auth\,
           state\secrets.json, the certificates, the tunnel's, proxy.yaml) goes over, and both
           sides' SHA-256 are compared; a file that differs is marked to be sent again. Nothing here
           changes. Run it again to refresh it.
  Switch   The outage. Disables and stops this machine's moving tasks (-Move) and the proxy;
           sends what changed since the presync and every credential, compares their SHA-256 and
           every file's size; applies -Overlay and the Linux auth-dir; starts the Linux units; starts
           "<TaskPrefix> - forward" (ssh -L for the proxy, service, desktop relay and gateway ports,
           so this machine's clients keep their addresses) and, with -ClaudeProfile,
           "<TaskPrefix> - claude split" (the splitter runs here: its key is DPAPI-sealed). Healthy
           within -HealthSeconds, the Linux units are enabled. Otherwise, or on any failure after
           the stop, it rolls back: the Linux units and processes stop, every file Linux wrote
           comes back (a refreshed token above all), and this machine's tasks start again.
  Back     The same return as a rollback, for an install that moved.
  Status   The last result, this machine's tasks and the Linux units.

The inference relay stays here: it checks this machine's Codex sign-in. With -Detach the phase
runs as the one-time task "<TaskPrefix> - move host" (sessions on this pool survive the outage
only if the switch does not depend on them), logging to %LOCALAPPDATA%\agent-pools-move\<name>.
-RehearseFailure (rehearsals only) fails a switch on purpose to prove the rollback.
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory)][string]$Root,
  [Parameter(Mandatory)][ValidateSet('Presync', 'Switch', 'Back', 'Status')][string]$Phase,
  [Parameter(Mandatory)][string]$SshHost,
  [Parameter(Mandatory)][ValidatePattern('^/[A-Za-z0-9._/-]+$')][string]$RemoteRoot,
  [string]$ForwardHost,
  [string]$Overlay,
  [ValidateSet('service', 'gateway', 'tunnel', 'backup')][string[]]$Move = @('service', 'gateway', 'tunnel', 'backup'),
  [string]$ClaudeProfile,
  [string]$TaskPrefix = 'Agent Pools (rs)',
  [int]$HealthSeconds = 90,
  [ValidateSet('', 'copy', 'health')][string]$RehearseFailure = '',
  [switch]$Detach,
  [switch]$Live
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'common.ps1')
$target = Resolve-PoolRoot $Root $Live.IsPresent
$Root = $target.Root
if ($RehearseFailure -and $Live) { throw '-RehearseFailure is for rehearsals only' }
if (-not $ForwardHost) { $ForwardHost = $SshHost }
if ('service' -notin $Move) { throw '-Move must include service' }
$work = Join-Path $env:LOCALAPPDATA ('agent-pools-move\' + (Split-Path -Leaf $Root))
New-Item -ItemType Directory -Force $work | Out-Null
$utf8 = [Text.UTF8Encoding]::new($false)

if ($Detach) {
  # A copy of the scripts runs, so a checkout changing under it changes nothing.
  $bin = Join-Path $work 'bin'
  New-Item -ItemType Directory -Force $bin | Out-Null
  foreach ($f in 'Move-Pool-Host.ps1', 'common.ps1', 'pool-host-remote.sh') { Copy-Item -LiteralPath (Join-Path $PSScriptRoot $f) -Destination $bin -Force }
  $quoted = foreach ($kv in $PSBoundParameters.GetEnumerator()) {
    if ($kv.Key -eq 'Detach') { continue }
    $v = $kv.Value
    if ($v -is [switch]) { if ($v) { "-$($kv.Key)" } }
    elseif ($v -is [array]) { "-$($kv.Key) " + (($v | ForEach-Object { "'$_'" }) -join ',') }
    else { "-$($kv.Key) '$v'" }
  }
  $pwsh = (Get-Command pwsh).Source
  $command = "& '$(Join-Path $bin 'Move-Pool-Host.ps1')' $($quoted -join ' ')"
  $action = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument "--headless `"$pwsh`" -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command `"$($command.Replace('"', '\"'))`"" -WorkingDirectory $work
  $name = "$TaskPrefix - move host"
  # Priority 4 is a normal process with normal I/O; the default, 7, lists files several times
  # slower, which a switch would add to the outage.
  $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Hours 3) -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -Priority 4
  Register-ScheduledTask -TaskName $name -Action $action -Settings $settings -Description "Move-Pool-Host.ps1 -Phase $Phase, started once" -Force | Out-Null
  Start-ScheduledTask -TaskName $name
  "started '$name' ($Phase); log and result in $work"
  return
}

$stamp = (Get-Date).ToUniversalTime().ToString('yyyyMMddTHHmmssZ')
Start-Transcript -LiteralPath (Join-Path $work "$($Phase.ToLower())-$stamp.log") | Out-Null
function Say([string]$s) { Write-Host "$((Get-Date).ToUniversalTime().ToString('HH:mm:ss'))Z $s" }

$install = Read-Json (Join-Path $Root 'state\install.json')
$ports = [ordered]@{
  proxy   = if ($install.proxyPort) { [int]$install.proxyPort } else { 8317 }
  service = if ($install.supervisorPort) { [int]$install.supervisorPort } else { 8318 }
  desktop = if ($install.desktopRelayPort) { [int]$install.desktopRelayPort } else { 8000 }
}
if ('gateway' -in $Move) { $ports.gateway = if ($install.publicGateway.port) { [int]$install.publicGateway.port } else { 8330 } }
$splitPort = $null
if ($ClaudeProfile) {
  $split = Read-Json (Join-Path $ClaudeProfile 'splitter.json')
  if (-not $split -or -not $split.port) { throw "$ClaudeProfile has no splitter.json with a port" }
  $splitPort = [int]$split.port
}
$tasks = @(Get-PoolRsTasks $TaskPrefix | Where-Object Key -in $Move)
$forwardTask = "$TaskPrefix - forward"
$splitTask = "$TaskPrefix - claude split"
$current = (Read-Json (Join-Path $Root 'pool-rs\pool-rs.json')).current
$poolsExe = Join-Path $Root "pool-rs\$current\pools-rs.exe"

# --- the copy set -------------------------------------------------------------------------------
$skipDirs = 'build', 'pool-rs', 'proxy', 'node_modules'
# Never in a presync: credentials and secrets go over only while neither pool runs.
$secret = '^(auth/|state/secrets\.json$|state/compaction-keys|state/certs/|state/cloudflared/|state/remote-clients\.json$|proxy\.yaml$)|\.dpapi$'
# Still written here after the switch (the inference relay stays): carried, not compared.
$staysHere = '^logs/inference-events\.jsonl'
$never = '^state/(guardian-stop\.request|process-proxy\.json)$'
# Rewritten there by prepare (the overlay): sent at every switch, whatever the presync holds.
$rewritten = '^state/install\.json$'

# The install's files but its builds and, at a switch, the folders the presync found frozen.
function Get-CopySet([string[]]$Frozen = @()) {
  $set = [Collections.Generic.Dictionary[string, object]]::new([StringComparer]::Ordinal)
  $opts = [IO.EnumerationOptions]@{ RecurseSubdirectories = $true; AttributesToSkip = 0; IgnoreInaccessible = $false }
  foreach ($e in [IO.Directory]::EnumerateFileSystemEntries($Root)) {
    $name = [IO.Path]::GetFileName($e)
    $files = if ([IO.Directory]::Exists($e)) {
      if ($name -in $skipDirs -or $name -in $Frozen) { continue }
      [IO.Directory]::EnumerateFiles($e, '*', $opts)
    } else { , $e }
    foreach ($f in $files) {
      $rel = $f.Substring($Root.Length + 1).Replace('\', '/')
      if ($rel -match $never) { continue }
      if ($rel -match '[^\x20-\x7e]') { throw "a file name tar may not carry: $rel" }
      $i = [IO.FileInfo]::new($f)
      $set[$rel] = [pscustomobject]@{ Len = $i.Length; Ticks = $i.LastWriteTimeUtc.Ticks }
    }
  }
  $set
}

function Get-LocalHash([string]$rel) {
  $s = [IO.File]::Open((Join-Path $Root $rel), 'Open', 'Read', [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete)
  try { [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($s)).ToLowerInvariant() } finally { $s.Dispose() }
}

function Write-List([string]$name, [string[]]$rels) {
  $p = Join-Path $work $name
  [IO.File]::WriteAllText($p, (($rels -join "`n") + "`n"), $utf8)
  $p
}

# --- the Linux host -----------------------------------------------------------------------------
$sshOpts = @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', '-o', 'ServerAliveInterval=15')
$helper = '~/.cache/agent-pools-move/pool-host-remote.sh'
# ssh with its stdin written and closed, and a deadline. An ssh left with a console for stdin (as
# under a task's headless console) was seen to outlive its finished remote command.
function Invoke-Ssh([string]$line, [string]$InputText = '', [int]$TimeoutSec = 600) {
  $psi = [Diagnostics.ProcessStartInfo]::new('ssh.exe')
  foreach ($a in @($sshOpts) + $SshHost + $line) { $psi.ArgumentList.Add($a) }
  $psi.UseShellExecute = $false; $psi.CreateNoWindow = $true
  $psi.RedirectStandardInput = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true
  $psi.StandardInputEncoding = $utf8; $psi.StandardOutputEncoding = $utf8; $psi.StandardErrorEncoding = $utf8
  $p = [Diagnostics.Process]::Start($psi)
  try {
    $out = $p.StandardOutput.ReadToEndAsync(); $err = $p.StandardError.ReadToEndAsync()
    if ($InputText) { $p.StandardInput.Write($InputText.Replace("`r", '')); if (-not $InputText.EndsWith("`n")) { $p.StandardInput.Write("`n") } }
    $p.StandardInput.Close()
    if (-not $p.WaitForExit($TimeoutSec * 1000)) { $p.Kill($true); throw "ssh $SshHost timed out after $TimeoutSec s: $line" }
    $p.WaitForExit()
    [pscustomobject]@{ Code = $p.ExitCode; Out = @($out.Result -split "`n" | Where-Object { $_ -ne '' }); Err = $err.Result.Trim() }
  } finally { $p.Dispose() }
}
function Remote([string]$cmd, [string[]]$rest = @(), [string]$InputText = '') {
  $r = Invoke-Ssh "bash $helper $cmd $RemoteRoot $($rest -join ' ')" $InputText
  if ($r.Code) { throw "remote $cmd failed ($($r.Code)): $(($r.Out + $r.Err) -join ' | ')" }
  $r.Out
}
function Send-Helper {
  $r = Invoke-Ssh "mkdir -p ~/.cache/agent-pools-move && cat > $helper" (Get-Content -LiteralPath (Join-Path $PSScriptRoot 'pool-host-remote.sh') -Raw) 60
  if ($r.Code) { throw "could not reach $SshHost`: $($r.Err)" }
}
# tar here | ssh | tar there: through cmd, whose pipe carries bytes as they are. The owners'
# names are left out (the files are unpacked as the Linux user anyway), and the Windows file
# attributes, which GNU tar warns about once per file.
# ssh compresses the stream: the install is mostly JSON text, and Wi-Fi upload is the limit.
function Send-Files([string]$listFile) {
  cmd /c "tar --no-fflags --numeric-owner -cf - -C `"$Root`" -T `"$listFile`" | ssh -C -o BatchMode=yes -o ConnectTimeout=15 $SshHost `"bash $helper receive $RemoteRoot`""
  if ($LASTEXITCODE) { throw "the copy to $SshHost failed ($LASTEXITCODE)" }
}
function Compare-Hashes([string[]]$rels, [string]$what) {
  $remote = @{}
  foreach ($l in (Remote 'hash' -InputText ($rels -join "`n"))) { if ($l -match '^([0-9a-f]{64})  (.+)$') { $remote[$Matches[2]] = $Matches[1] } }
  $bad = @(foreach ($r in $rels) { if ($remote[$r] -ne (Get-LocalHash $r)) { $r } })
  Say "$what`: $($rels.Count - $bad.Count) of $($rels.Count) files identical by SHA-256"
  $bad
}

# --- this machine -------------------------------------------------------------------------------
function Running([string]$command) { @(Get-PoolRsProcess $Root $command) }
function Tunnel-Processes {
  $config = Join-Path $Root 'state\cloudflared\config.yml'
  @(Get-CimInstance Win32_Process -Filter "Name='cloudflared.exe'" | Where-Object { $_.CommandLine -and $_.CommandLine.IndexOf($config, [StringComparison]::OrdinalIgnoreCase) -ge 0 })
}
function Proxy-Processes {
  $dir = (Join-Path $Root 'proxy') + '\'
  @(Get-CimInstance Win32_Process -Filter "Name='cli-proxy-api.exe'" | Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith($dir, [StringComparison]::OrdinalIgnoreCase) })
}
function Healthy-Here([int]$port) {
  try { (Invoke-RestMethod "http://127.0.0.1:$port/api/health" -TimeoutSec 3 -NoProxy).service -eq 'agent-pools' } catch { $false }
}
function Listening([int]$port) {
  $c = [Net.Sockets.TcpClient]::new()
  try { $c.ConnectAsync('127.0.0.1', $port).Wait(1500) -and $c.Connected } catch { $false } finally { $c.Dispose() }
}

function Stop-Here {
  foreach ($t in $tasks) { Disable-ScheduledTask -TaskName $t.Name | Out-Null }
  Say "disabled: $(($tasks.Name) -join ', ')"
  foreach ($t in $tasks | Where-Object Key -in 'gateway', 'tunnel') {
    Stop-ScheduledTask -TaskName $t.Name -ErrorAction SilentlyContinue
    foreach ($p in Running $t.Command) { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
    if ($t.Key -eq 'tunnel') { foreach ($p in Tunnel-Processes) { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue } }
  }
  if (Running 'guardian') {
    New-Item -ItemType File -Force -Path (Join-Path $Root 'state\guardian-stop.request') | Out-Null
  } elseif (Running 'serve-service') {
    $key = (Read-Json (Join-Path $Root 'state\secrets.json')).managementKey
    Invoke-RestMethod -Method Post "http://127.0.0.1:$($ports.service)/api/shutdown" -Headers @{ Authorization = "Bearer $key" } -TimeoutSec 5 -NoProxy | Out-Null
  }
  Wait-Until { -not (Running 'guardian') -and -not (Running 'serve-service') } 90 'the guardian and its service to stop'
  # The service leaves its proxy for the next service to adopt; here none is coming.
  foreach ($p in Proxy-Processes) { Stop-Process -Id $p.ProcessId -Force }
  Wait-Until { -not (Proxy-Processes) -and -not (Tunnel-Processes) -and -not (Running 'serve-gateway') } 30 'the proxy, gateway and tunnel to stop'
  $held = @($ports.Values + @($splitPort) | Where-Object { $_ })
  Wait-Until { -not ($held | Where-Object { Listening $_ }) } 30 "ports $($held -join ', ') to be free"
  Remove-Item -LiteralPath (Join-Path $Root 'state\guardian-stop.request') -ErrorAction SilentlyContinue
  Say "stopped here; ports $($held -join ', ') free"
}

function Start-Here([string[]]$enabled) {
  foreach ($t in $tasks | Where-Object Name -in $enabled) { Enable-ScheduledTask -TaskName $t.Name | Out-Null }
  foreach ($t in $tasks | Where-Object { $_.Name -in $enabled -and $_.Key -ne 'backup' }) { Start-ScheduledTask -TaskName $t.Name }
  Wait-Until { Healthy-Here $ports.service } 90 'the service here to answer'
  Wait-Until { try { @((Invoke-RestMethod "http://127.0.0.1:$($ports.service)/api/status" -TimeoutSec 10 -NoProxy).processes | Where-Object name -eq 'proxy')[0].pid } catch { $false } } 90 'the proxy here to run'
  Say "running here again: $(($enabled) -join ', ')"
}

function Set-ExtraTask([string]$name, $action, [string]$description) {
  $user = "$env:USERDOMAIN\$env:USERNAME"
  $keepalive = New-ScheduledTaskTrigger -Daily -At '00:00'
  $keepalive.Repetition = (New-ScheduledTaskTrigger -Once -At '00:00' -RepetitionInterval (New-TimeSpan -Minutes 5) -RepetitionDuration (New-TimeSpan -Days 1)).Repetition
  $keepalive.Repetition.StopAtDurationEnd = $false
  $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1)
  $settings.Enabled = $false
  Register-ScheduledTask -TaskName $name -Action $action -Trigger @((New-ScheduledTaskTrigger -AtLogOn -User $user), $keepalive) -Settings $settings -Description $description -Force | Out-Null
}

function Register-Extras {
  $bin = Join-Path $work 'bin'
  New-Item -ItemType Directory -Force $bin | Out-Null
  $forward = Join-Path $bin 'Pool-Forward.ps1'
  $spec = ($ports.Values | ForEach-Object { "'-L', 'localhost:$($_):127.0.0.1:$($_)'" }) -join ', '
  [IO.File]::WriteAllText($forward, @"
# Written by Move-Pool-Host.ps1: this machine's pool ports, forwarded to $ForwardHost$RemoteRoot.
`$forwards = @($spec)
while (`$true) {
  & ssh.exe -N -n -o BatchMode=yes -o ExitOnForwardFailure=yes -o ServerAliveInterval=10 -o ServerAliveCountMax=3 -o StrictHostKeyChecking=accept-new @forwards '$ForwardHost'
  Start-Sleep -Seconds 2
}
"@, $utf8)
  $pwsh = (Get-Command pwsh).Source
  Set-ExtraTask $forwardTask (New-ScheduledTaskAction -Execute 'conhost.exe' -Argument "--headless `"$pwsh`" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$forward`"" -WorkingDirectory $bin) "Agent Pools: this machine's pool ports ($(@($ports.Values) -join ', ')) forwarded to the pool on $ForwardHost."
  if ($ClaudeProfile) {
    Set-ExtraTask $splitTask (New-ScheduledTaskAction -Execute $poolsExe -Argument "serve-claude-split `"$ClaudeProfile`"" -WorkingDirectory $Root) 'Agent Pools: the Claude Code splitter, on this machine while the pool runs elsewhere.'
  }
}

function Stop-Extras {
  foreach ($n in $forwardTask, $splitTask) {
    if (Get-ScheduledTask -TaskName $n -ErrorAction SilentlyContinue) { Disable-ScheduledTask -TaskName $n | Out-Null; Stop-ScheduledTask -TaskName $n -ErrorAction SilentlyContinue }
  }
  $script = Join-Path $work 'bin\Pool-Forward.ps1'
  foreach ($p in Get-CimInstance Win32_Process -Filter "Name='pwsh.exe' OR Name='ssh.exe' OR Name='pools-rs.exe'") {
    $c = "$($p.CommandLine)"
    $mine = ($p.Name -eq 'pwsh.exe' -and $c.Contains($script)) -or
      ($p.Name -eq 'ssh.exe' -and $c.Contains('ExitOnForwardFailure') -and $c.Contains("localhost:$($ports.service):127.0.0.1:$($ports.service)")) -or
      ($ClaudeProfile -and $p.Name -eq 'pools-rs.exe' -and $c.Contains('serve-claude-split') -and $c.Contains($ClaudeProfile))
    if ($mine) { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
  }
  $held = @($ports.Values + @($splitPort) | Where-Object { $_ })
  Wait-Until { -not ($held | Where-Object { Listening $_ }) } 30 "ports $($held -join ', ') to be free of the forward"
}

function Save-Result($result) {
  Write-Json (Join-Path $work 'last.json') $result
  $result | ConvertTo-Json -Depth 4
}

# Linux back to here: its units and processes stop; every file it wrote since $since comes back.
function Return-Here([long]$since, [string[]]$enabled) {
  Remote 'stop' $Move | ForEach-Object { Say $_ }
  Remote 'disable' $Move | ForEach-Object { Say $_ }
  Stop-Extras
  $back = 0
  if ($since) {
    $rels = @(Remote 'changed' @("$since") | Where-Object { $_ })
    if ($rels.Count) {
      $tarFile = Join-Path $work "back-$stamp.tar"
      $listFile = Write-List "back-$stamp.txt" $rels
      cmd /c "ssh -C -o BatchMode=yes -o ConnectTimeout=15 $SshHost `"bash $helper send $RemoteRoot`" < `"$listFile`" > `"$tarFile`""
      if ($LASTEXITCODE) { throw "the copy back from $SshHost failed ($LASTEXITCODE); this machine's tasks stay disabled" }
      tar -xf $tarFile -C $Root
      if ($LASTEXITCODE) { throw "unpacking the copy back failed ($LASTEXITCODE); this machine's tasks stay disabled" }
      $bad = @(Compare-Hashes $rels 'copied back')
      if ($bad.Count) { throw "files differ after the copy back: $($bad -join ', '); this machine's tasks stay disabled" }
      Remove-Item -LiteralPath $tarFile, $listFile
      $back = $rels.Count
    }
    Say "copied back $back files Linux wrote: $(($rels | Select-Object -First 12) -join ', ')$(if ($rels.Count -gt 12) { ', ...' })"
  }
  Start-Here $enabled
  $back
}

# --- the phases ---------------------------------------------------------------------------------
Send-Helper
switch ($Phase) {
  'Status' {
    Read-Json (Join-Path $work 'last.json') | ConvertTo-Json -Depth 4
    foreach ($n in @($tasks.Name) + $forwardTask + $splitTask) { $t = Get-ScheduledTask -TaskName $n -ErrorAction SilentlyContinue; if ($t) { '{0,-45} {1,-9} enabled={2}' -f $n, $t.State, $t.Settings.Enabled } }
    Remote 'status' @($ports.Values)
  }

  'Presync' {
    $check = Remote 'check' @($ports.Values)
    Say ($check -join ' ')
    $t0 = Get-Date
    # The snapshot is taken before tar reads: a file written meanwhile differs from it and is sent
    # again by the switch.
    $set = Get-CopySet
    $rels = @($set.Keys | Where-Object { $_ -notmatch $secret } | Sort-Object)
    $bytes = ($rels | ForEach-Object { $set[$_].Len } | Measure-Object -Sum).Sum
    Say "presync: $($rels.Count) files, $([math]::Round($bytes / 1MB)) MB (secrets left for the switch: $(@($set.Keys | Where-Object { $_ -match $secret }).Count) files)"
    # A file written in the last 15 minutes (a live log the service appends to and rotates) is
    # held for the switch: one that changes under Windows tar ends the whole stream.
    $recent = (Get-Date).ToUniversalTime().AddMinutes(-15).Ticks
    $held = @($rels | Where-Object { $set[$_].Ticks -gt $recent })
    $toSend = @($rels | Where-Object { $set[$_].Ticks -le $recent })
    # Incremental: a file already there with the same size and modification second (tar keeps
    # the time) is not sent again, so a presync repeated before the switch sends only changes,
    # and a broken stream is retried from what arrived.
    $epoch = [DateTime]::UnixEpoch.Ticks
    for ($try = 1; ; $try++) {
      $there = @{}
      foreach ($l in (Remote 'list')) { $f = $l.Split("`t", 3); if ($f.Count -eq 3) { $there[$f[2]] = "$($f[0])`t$($f[1])" } }
      $send = @($toSend | Where-Object { $there[$_] -ne "$($set[$_].Len)`t$([long][Math]::Floor(($set[$_].Ticks - $epoch) / 1e7))" })
      $sendBytes = ($send | ForEach-Object { $set[$_].Len } | Measure-Object -Sum).Sum
      Say "already there and unchanged: $($toSend.Count - $send.Count) files; sending $($send.Count) ($([math]::Round($sendBytes / 1MB)) MB); held for the switch: $($held.Count)"
      if (-not $send.Count) { break }
      try { Send-Files (Write-List 'presync-list.txt' $send); break }
      catch { if ($try -ge 3) { throw }; Say "attempt $try failed ($($_.Exception.Message)); retrying" }
    }
    $t1 = Get-Date
    Say "sent in $([int]($t1 - $t0).TotalSeconds) s"
    # Those sent are compared by SHA-256; the rest matched by size and time.
    $bad = @(if ($send.Count) { Compare-Hashes $send 'presync' })
    foreach ($r in $bad + $held) { $set[$r].Ticks = 0 }
    $lines = foreach ($r in $rels) { "$r`t$($set[$r].Len)`t$($set[$r].Ticks)" }
    [IO.File]::WriteAllLines((Join-Path $work 'presync.tsv'), [string[]]$lines, $utf8)
    # A top-level folder nothing has written to for a week (Node-era archives: 130k files that
    # take ~25 s to list) is verified here and not listed again during the outage.
    $weekAgo = (Get-Date).ToUniversalTime().AddDays(-7).Ticks
    $newest = @{}
    foreach ($r in $rels) { $top = $r.Split('/')[0]; if ($r.Contains('/') -and ($set[$r].Ticks -eq 0 -or $set[$r].Ticks -gt [long]$newest[$top])) { $newest[$top] = if ($set[$r].Ticks -eq 0) { [long]::MaxValue } else { $set[$r].Ticks } } }
    $frozen = @($newest.Keys | Where-Object { $newest[$_] -lt $weekAgo -and $_ -notin 'auth', 'state', 'logs' } | Sort-Object)
    [IO.File]::WriteAllLines((Join-Path $work 'presync-frozen.txt'), [string[]]$frozen, $utf8)
    Say "frozen (not listed again at the switch): $($frozen -join ', ')"
    [IO.File]::WriteAllText((Join-Path $work 'presync-target.txt'), "${SshHost}:$RemoteRoot", $utf8)
    Save-Result ([ordered]@{ phase = 'Presync'; outcome = 'ok'; at = (Get-Date).ToUniversalTime().ToString('o'); files = $rels.Count; megabytes = [math]::Round($bytes / 1MB); sent = $send.Count; sentMegabytes = [math]::Round($sendBytes / 1MB); seconds = [int]((Get-Date) - $t0).TotalSeconds; resendAtSwitch = $bad.Count + $held.Count; heldAsRecent = $held.Count; attempts = $try; changedWhileSent = @($bad | Select-Object -First 20) })
  }

  'Switch' {
    $manifest = Join-Path $work 'presync.tsv'
    if (-not (Test-Path -LiteralPath $manifest)) { throw 'no presync: run -Phase Presync first' }
    $age = (Get-Date) - (Get-Item -LiteralPath $manifest).LastWriteTime
    if ($age.TotalHours -gt 24) { throw "the presync is $([int]$age.TotalHours) h old: run it again" }
    $presyncTarget = Get-Content -LiteralPath (Join-Path $work 'presync-target.txt') -Raw -ErrorAction SilentlyContinue
    if ($presyncTarget -ne "${SshHost}:$RemoteRoot") { throw "the presync went to $presyncTarget, not ${SshHost}:${RemoteRoot}; run it again" }
    $overlayText = if ($Overlay) { Get-Content -LiteralPath $Overlay -Raw } else { '{}' }
    $null = $overlayText | ConvertFrom-Json
    $check = Remote 'check' @($ports.Values)
    if (($check -join ' ') -notmatch '^ok ') { throw "remote check: $check" }
    if (-not (Test-Path -LiteralPath $poolsExe)) { throw "$poolsExe is missing" }
    $enabled = @($tasks | Where-Object { (Get-ScheduledTask -TaskName $_.Name -ErrorAction Stop).Settings.Enabled } | ForEach-Object Name)
    if (-not (Healthy-Here $ports.service)) { throw "the service here does not answer on $($ports.service): nothing to move" }
    Register-Extras
    Say "preflight ok; enabled here: $($enabled -join ', '); forwarding $(@($ports.Values) -join ', ') via $ForwardHost"

    $pre = @{}
    foreach ($l in [IO.File]::ReadAllLines($manifest)) { $f = $l.Split("`t"); $pre[$f[0]] = "$($f[1])`t$($f[2])" }
    $t0 = Get-Date
    $since = 0
    $result = [ordered]@{ phase = 'Switch'; outcome = $null; startedAt = $t0.ToUniversalTime().ToString('o') }
    try {
      Stop-Here
      $frozenFile = Join-Path $work 'presync-frozen.txt'
      $frozen = if (Test-Path -LiteralPath $frozenFile) { @([IO.File]::ReadAllLines($frozenFile) | Where-Object { $_ }) } else { @() }
      foreach ($k in @($pre.Keys)) { if ($k.Split('/')[0] -in $frozen) { $pre.Remove($k) } }
      $set = Get-CopySet $frozen
      $send =@($set.Keys | Where-Object { $_ -match $secret -or $_ -match $rewritten -or $pre["$_"] -ne "$($set[$_].Len)`t$($set[$_].Ticks)" } | Sort-Object)
      $gone = @($pre.Keys | Where-Object { -not $set.ContainsKey($_) })
      Remote 'clear' @('auth') | Out-Null
      if ($gone.Count) { Remote 'remove' -InputText ($gone -join "`n") | Out-Null }
      Send-Files (Write-List 'switch-list.txt' $send)
      $sendBytes = ($send | ForEach-Object { $set[$_].Len } | Measure-Object -Sum).Sum
      Say "sent $($send.Count) changed files and credentials ($([math]::Round($sendBytes / 1MB, 1)) MB), removed $($gone.Count)"
      $bad = @(Compare-Hashes @($send | Where-Object { $_ -notmatch $staysHere }) 'switch')
      if ($bad.Count) { throw "files differ after the copy: $($bad -join ', ')" }
      $all = @($set.Keys | Where-Object { $_ -notmatch $staysHere })
      $sizes = @{}
      foreach ($l in (Remote 'sizes' -InputText ($all -join "`n"))) { if ($l -match '^(\d+) (.+)$') { $sizes[$Matches[2]] = [long]$Matches[1] } }
      $off = @($all | Where-Object { $sizes[$_] -ne $set[$_].Len })
      if ($off.Count) { throw "$($off.Count) files are missing or differ in size there: $(($off | Select-Object -First 10) -join ', ')" }
      $total = ($all | ForEach-Object { $set[$_].Len } | Measure-Object -Sum).Sum
      Say "all $($all.Count) files there, $([math]::Round($total / 1MB)) MB, sizes equal"
      $result.files = $all.Count; $result.megabytes = [math]::Round($total / 1MB); $result.sentAtSwitch = $send.Count
      Remote 'prepare' @("'$($Root.Replace('\', '/'))'") -InputText $overlayText | ForEach-Object { Say $_ }
      if ($RehearseFailure -eq 'copy') { throw 'rehearsed failure after the copy' }

      # Linux's clock: what it writes from here on comes back on a rollback.
      $since = [long]((Invoke-Ssh 'date +%s' '' 30).Out | Select-Object -Last 1) - 1
      $result.since = $since; $result.enabledHere = $enabled
      Remote 'start' $Move | ForEach-Object { Say $_ }
      Enable-ScheduledTask -TaskName $forwardTask | Out-Null
      Start-ScheduledTask -TaskName $forwardTask
      $deadline = $t0.AddSeconds($HealthSeconds + 120)
      $ok = $false
      while ((Get-Date) -lt $deadline) {
        if (Healthy-Here $ports.service) { $ok = $true; break }
        Start-Sleep 1
      }
      if (-not $ok) { throw "the Linux service did not answer through the forward on $($ports.service)" }
      if ($ClaudeProfile) { Enable-ScheduledTask -TaskName $splitTask | Out-Null; Start-ScheduledTask -TaskName $splitTask }
      $key = (Read-Json (Join-Path $Root 'state\secrets.json')).clientKey
      $healthy = $false
      $until = (Get-Date).AddSeconds($HealthSeconds)
      $why = ''
      while ((Get-Date) -lt $until) {
        $why = ''
        try { Invoke-RestMethod "http://127.0.0.1:$($ports.proxy)/v1/models" -Headers @{ Authorization = "Bearer $key" } -TimeoutSec 10 -NoProxy | Out-Null } catch { $why += "proxy: $($_.Exception.Message); " }
        if (-not (Listening $ports.desktop)) { $why += 'desktop relay not listening; ' }
        if ($ports.gateway -and -not (Listening $ports.gateway)) { $why += 'gateway not listening; ' }
        if ($ClaudeProfile) { $null = & $poolsExe check-claude-split $ClaudeProfile 2>&1; if ($LASTEXITCODE) { $why += 'claude splitter check failed; ' } }
        $status = Remote 'status' @($ports.Values)
        $theirs = @($status | Where-Object { $_ -match '^port (\d+) \d+ (.+)$' -and $Matches[2].StartsWith("$RemoteRoot/") })
        if ($theirs.Count -ne $ports.Count) { $why += "Linux listens on $($theirs.Count) of $($ports.Count) ports; " }
        if (-not $why) {
          $healthy = $true
          Say "healthy: /api/health and /v1/models through the forward, the desktop relay$(if ($ports.gateway) { ', the gateway' })$(if ($ClaudeProfile) { ', the Claude splitter check' }), Linux on all $($ports.Count) ports"
          break
        }
        Start-Sleep 3
      }
      if ($RehearseFailure -eq 'health') { $healthy = $false; $why = 'rehearsed failure at the health check' }
      if (-not $healthy) { throw "not healthy within $HealthSeconds s: $why" }
      $outage = [int]((Get-Date) - $t0).TotalSeconds
      Remote 'enable' $Move | ForEach-Object { Say $_ }
      $result.outcome = 'moved'; $result.outageSeconds = $outage
      Say "moved: healthy through the forward after $outage s"
    } catch {
      $err = $_.Exception.Message
      Say "FAILED: $err; rolling back"
      $result.failure = $err
      try {
        $result.copiedBack = Return-Here $since $enabled
        $result.outcome = 'rolled back'
        $result.outageSeconds = [int]((Get-Date) - $t0).TotalSeconds
        Say "rolled back after $($result.outageSeconds) s"
      } catch {
        $result.outcome = 'rollback failed'
        $result.rollbackFailure = $_.Exception.Message
        Say "ROLLBACK FAILED: $($_.Exception.Message)"
      }
    }
    Save-Result $result
  }

  'Back' {
    $last = Read-Json (Join-Path $work 'last.json')
    # After a move, or a rollback that did not finish (it recorded when Linux started).
    if (-not $last -or $last.outcome -notin 'moved', 'rollback failed' -or -not $last.enabledHere) { throw "the last result is not a move ($($last.outcome)): nothing to bring back" }
    $t0 = Get-Date
    $n = Return-Here ([long]$last.since) @($last.enabledHere)
    Save-Result ([ordered]@{ phase = 'Back'; outcome = 'back'; at = (Get-Date).ToUniversalTime().ToString('o'); copiedBack = $n; outageSeconds = [int]((Get-Date) - $t0).TotalSeconds })
  }
}
Stop-Transcript | Out-Null
