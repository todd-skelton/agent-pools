#Requires -Version 7.2
<#
.SYNOPSIS
Connect this Windows user to the Agent Pools machine gateway over Tailscale.
.DESCRIPTION
Init generates a DPAPI CurrentUser key locally. Give the owner only the printed
registration command. Check verifies registration; Codex installs a provider that keeps Codex's
ChatGPT sign-in and reads the protected key on demand for X-Api-Key, and the agent-pools skill, the
agents' guide to the pool. Do not run the helper by hand.
Smoke tests the provider even with -KeepDefaultProvider. Status is read-only.
Uninstall restores the previous default and leaves the key unless given -RemoveKey.
.EXAMPLE
.\Connect-Machine.ps1 Init -Name work-laptop -Url 'https://<host>.<tailnet>.ts.net:8330'
.EXAMPLE
.\Connect-Machine.ps1 Check
.\Connect-Machine.ps1 Codex
.\Connect-Machine.ps1 Smoke
.EXAMPLE
.\Connect-Machine.ps1 Uninstall -RemoveKey
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory, Position=0)][ValidateSet('Init','Check','Codex','Smoke','Status','Uninstall')][string]$Action,
  [string]$Root = (Join-Path $HOME '.agent-pools'),
  [string]$CodexHome = $(if ($env:CODEX_HOME) { $env:CODEX_HOME } else { Join-Path $HOME '.codex' }),
  [string]$Name, [string]$Url, [switch]$Rotate, [switch]$KeepDefaultProvider,
  [string]$Model, [switch]$RemoveKey
)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'This script requires Windows DPAPI.' }
$Root = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Root)
$CodexHome = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($CodexHome)
$config = Join-Path $CodexHome 'config.toml'
$record = Join-Path $Root 'machine.json'
$keyFile = Join-Path $Root 'machine-key.dpapi'
$helper = Join-Path $Root 'bin\print-machine-key.ps1'
$begin = '# >>> agent-pools machine (managed by Connect-Machine; edits inside are replaced) >>>'
$end = '# <<< agent-pools machine <<<'
$defaultLine = 'model_provider = "agent_pools"'
$utf8 = [Text.UTF8Encoding]::new($false, $true)

function Get-Origin([string]$Value) {
  $uri = $null
  if ($Value -notmatch '\Ahttps://[^/\\?#@\s]+/?\z' -or
      -not [uri]::TryCreate($Value, [UriKind]::Absolute, [ref]$uri) -or -not $uri.Host) {
    throw 'Use an HTTPS origin without credentials, path, query or fragment.'
  }
  $uri.GetLeftPart([UriPartial]::Authority)
}
function Write-Bytes([string]$Path, [byte[]]$Bytes) {
  $tmp = "$Path.$([guid]::NewGuid().ToString('N')).tmp"
  try {
    [IO.File]::WriteAllBytes($tmp, $Bytes)
    if ([IO.File]::Exists($Path)) { [IO.File]::Replace($tmp, $Path, [NullString]::Value) }
    else { [IO.File]::Move($tmp, $Path) }
  } finally { [IO.File]::Delete($tmp) }
}
function Save-Machine {
  Write-Bytes $record $utf8.GetBytes(($machine | ConvertTo-Json -Depth 5))
}
function Protect-Root {
  [IO.Directory]::CreateDirectory($Root) | Out-Null
  $acl = [Security.AccessControl.DirectorySecurity]::new()
  $acl.SetAccessRuleProtection($true, $false)
  $owner = [Security.Principal.WindowsIdentity]::GetCurrent().User
  foreach ($sid in @($owner, [Security.Principal.SecurityIdentifier]::new('S-1-5-18'))) {
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
  }
  [IO.FileSystemAclExtensions]::SetAccessControl([IO.DirectoryInfo]::new($Root), $acl)
}
function Read-KeyBytes {
  return ,([Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($keyFile), $null, 'CurrentUser'))
}
function Get-KeyHash([byte[]]$Bytes) {
  [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($Bytes)).ToLowerInvariant()
}
function Show-Registration {
  $replace = if ($machine.rotated) { ' --replace' } else { '' }
  "ssh <pool-host> 'bash -s' -- add $($machine.name) $($machine.keySha256)$replace < ops/remote-client.sh"
}
# The agents' guide to the pool, as the client's skill.rs installs it: a skill of this name
# without the marker is the user's own. The pool works without it, so a failure is only reported.
function Update-Skill([switch]$Remove) {
  $marker = '<!-- Installed by Agent Pools; an update replaces changes made here. -->'
  $target = Join-Path $CodexHome 'skills\agent-pools'
  $main = Join-Path $target 'SKILL.md'
  $names = 'SKILL.md','capacity.md'
  try {
    $foreign = if ([IO.File]::Exists($main)) { -not [IO.File]::ReadAllText($main).Contains($marker) }
      else { [IO.Directory]::Exists($target) -and [IO.Directory]::GetFileSystemEntries($target).Count -gt 0 }
    if ($foreign) {
      if (-not $Remove) { "Skill agent-pools left alone: $target is not the pool's." }
      return
    }
    if ($Remove) {
      if (-not [IO.File]::Exists($main)) { return }
      foreach ($file in $names) { [IO.File]::Delete((Join-Path $target $file)) }
      if (-not [IO.Directory]::GetFileSystemEntries($target).Count) { [IO.Directory]::Delete($target) }
      return
    }
    $uri = [uri]$machine.url
    $dashboard = if ($uri.Host -like '*.ts.net') { "https://$($uri.Host):8443" } else { "<the pool's dashboard: ask the user for its address>" }
    $texts = @(foreach ($file in $names) {
      $source = [IO.File]::ReadAllText((Join-Path $PSScriptRoot "skill\agent-pools\$file")).Replace("`r`n", "`n")
      $source.Replace('{{dashboard}}', $dashboard).TrimEnd() + "`n`n$marker`n"
    })
    [IO.Directory]::CreateDirectory($target) | Out-Null
    for ($i = 0; $i -lt $names.Count; $i++) { Write-Bytes (Join-Path $target $names[$i]) $utf8.GetBytes($texts[$i]) }
    'Skill agent-pools installed.'
  } catch { "Skill agent-pools not changed: $($_.Exception.Message)" }
}
$machine = if ([IO.File]::Exists($record)) {
  Get-Content -LiteralPath $record -Raw | ConvertFrom-Json -AsHashtable
}
if ($machine) {
  if ($machine.schema -cne 'agent-pools-machine/v1' -or $machine.name -cnotmatch '\A[A-Za-z0-9][A-Za-z0-9_.-]{0,47}\z' -or
      $machine.keySha256 -cnotmatch '\A[a-f0-9]{64}\z') { throw 'Invalid machine.json.' }
  $machine.url = Get-Origin $machine.url
}
if ($Action -eq 'Init') {
  if ($Name -cnotmatch '\A[A-Za-z0-9][A-Za-z0-9_.-]{0,47}\z') { throw 'Init requires a valid -Name (1 to 48 ASCII letters, digits, dots, dashes or underscores; start with a letter or digit).' }
  $Url = Get-Origin $Url
  if ($machine -and -not $Rotate -and ($machine.name -cne $Name -or $machine.url -ne $Url)) {
    throw 'Refusing to reuse this machine key for a different name or origin. Use a separate -Root or -Rotate.'
  }
  Protect-Root
  $new = $Rotate -or -not [IO.File]::Exists($keyFile)
  $bytes = if ($new) {
    $token = [Convert]::ToBase64String([Security.Cryptography.RandomNumberGenerator]::GetBytes(32)).TrimEnd('=').Replace('+','-').Replace('/','_')
    ,$utf8.GetBytes("ap-m-$token")
  } else { Read-KeyBytes }
  try {
    $hash = Get-KeyHash $bytes
    if ($new) {
      Write-Bytes $keyFile ([Security.Cryptography.ProtectedData]::Protect($bytes, $null, 'CurrentUser'))
    } elseif ($machine -and $hash -cne $machine.keySha256) { throw 'Key hash does not match machine.json. Resolve the mismatch or use -Rotate.' }
  } finally { [Array]::Clear($bytes); $token = $null }
  if (-not $machine) { $machine = [ordered]@{schema='agent-pools-machine/v1'} }
  if ($new -or -not $machine.createdAt) {
    $machine.createdAt = [datetime]::UtcNow.ToString('o')
    $machine.rotated = [bool]$Rotate
    $machine.Remove('lastCheck')
  }
  $machine.name = $Name; $machine.url = $Url; $machine.keySha256 = $hash
  $helperText = @'
# Runs under Windows PowerShell 5.1 (a stable path on every Windows install) or pwsh.
$ErrorActionPreference = 'Stop'
try {
  Add-Type -AssemblyName System.Security
  $blob = [IO.File]::ReadAllBytes('__KEY_FILE__')
  $bytes = [Security.Cryptography.ProtectedData]::Unprotect($blob, $null, 'CurrentUser')
  try { [Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length) }
  finally { [Array]::Clear($bytes, 0, $bytes.Length) }
} catch { [Console]::Error.WriteLine('Machine key unavailable.'); exit 1 }
'@
  [IO.Directory]::CreateDirectory((Split-Path -Parent $helper)) | Out-Null
  Write-Bytes $helper $utf8.GetBytes($helperText.Replace('__KEY_FILE__', $keyFile.Replace("'","''")))
  Save-Machine
  "Machine: $Name (sha256 $hash)"
  Show-Registration
  return
}
if (-not $machine -and $Action -ne 'Status') { throw 'No machine setup found. Run Init first.' }
if ($Action -eq 'Check') {
  $bytes = Read-KeyBytes
  try {
    if ((Get-KeyHash $bytes) -cne $machine.keySha256) { throw 'Key hash does not match machine.json.' }
    $headers = @{Authorization = 'Bearer ' + $utf8.GetString($bytes)}
    try {
      $response = Invoke-WebRequest -Uri "$($machine.url)/v1/models" -Headers $headers -NoProxy -MaximumRedirection 0 -TimeoutSec 20 -Verbose:$false -Debug:$false
      $code = [int]$response.StatusCode; $type = 'no exception'
    } catch {
      $code = if ($_.Exception.Response) { [int]$_.Exception.Response.StatusCode } else { 0 }
      $type = $_.Exception.GetType().Name
    }
  } finally { [Array]::Clear($bytes); $headers = $null }
  $machine.lastCheck = $code
  Save-Machine
  switch ($code) {
    200 { 'HTTP 200: registered.'; return }
    401 { 'HTTP 401: not registered yet.'; Show-Registration }
    429 { 'HTTP 429: locked out. Wait 15 minutes.' }
    default { "HTTP $code ($type)." }
  }
  exit 1
}

# Keep each physical line with its original terminator. The scanner only needs
# locations, not decoded TOML values; unknown settings are never serialized.
function Get-Layout($Lines) {
  $layout = @{ first=-1; last=-1; provider=-1; foreign=$false; kept=[Collections.Generic.List[string]]::new() }
  $inBlock = $false; $theirs = $false; $table = ''; $multi = ''; $depth = 0
  $part = '(?:model_providers|"model_providers"|''model_providers'')'
  $pool = '(?:agent_pools|"agent_pools"|''agent_pools'')'
  for ($i = 0; $i -lt $Lines.Count; $i++) {
    $line = $Lines[$i].TrimEnd([char[]]@([char]13,[char]10))
    if (-not $multi -and $depth -eq 0) {
      if ($line -ceq $begin) {
        if ($layout.first -ge 0) { throw 'Duplicate managed block marker.' }
        $layout.first = $i; $inBlock = $true; $theirs = $false; continue
      }
      if ($line -ceq $end) {
        if (-not $inBlock) { throw 'Unexpected managed block end marker.' }
        $layout.last = $i; $inBlock = $false; continue
      }
      if ($line -cmatch '^\s*\[') {
        $table = $line
        $own = $line -cmatch "^\s*\[+\s*$part\s*\.\s*$pool\s*[\].]"
        if ($own -and -not $inBlock) { $layout.foreign = $true }
        $theirs = -not $own
      } elseif (-not $inBlock) {
        if ((-not $table -and $line -cmatch "^\s*$part\s*\.\s*$pool\s*[.=]") -or
            ($table -cmatch "^\s*\[\s*$part\s*\]" -and $line -cmatch "^\s*$pool\s*[.=]")) { $layout.foreign = $true }
        if (-not $table -and $line -cmatch '^\s*(?:model_provider|"model_provider"|''model_provider'')\s*=(.*)$') {
          if ($layout.provider -ge 0) { throw 'Duplicate top-level model_provider.' }
          $layout.provider = $i
          $layout.raw = $Matches[1]
        }
      }
    }
    # Codex adds a table (`codex mcp add`) after the last one, before the end marker: not ours to replace.
    if ($inBlock -and $theirs) { $layout.kept.Add($Lines[$i]) }
    # Consume quoted strings and comments before counting array/inline-table
    # delimiters. In a multiline basic string a backslash escapes the next char.
    for ($j=0; $j -lt $line.Length; $j++) {
      $c = $line[$j]
      if ($multi) {
        if ($multi -eq '"' -and $c -eq '\') { $j++; continue }
        if ($c -ne $multi) { continue }
        $start = $j
        while ($j+1 -lt $line.Length -and $line[$j+1] -eq $c) { $j++ }
        if ($j-$start -ge 2) { $multi = '' }
      } elseif ($c -eq '#') { break }
      elseif ($c -in "'",'"') {
        if ($j+2 -lt $line.Length -and $line[$j+1] -eq $c -and $line[$j+2] -eq $c) {
          $multi = [string]$c; $j += 2
        } else {
          for ($j++; $j -lt $line.Length; $j++) {
            if ($c -eq '"' -and $line[$j] -eq '\') { $j++; continue }
            if ($line[$j] -eq $c) { break }
          }
        }
      } elseif ($c -in '[','{') { $depth++ }
      elseif ($c -in ']','}') { $depth-- }
    }
  }
  if ($inBlock -or $multi -or $depth -ne 0) { throw 'Unclosed managed block, TOML string or table/array; config left unchanged.' }
  $layout
}

$exists = [IO.File]::Exists($config)
[byte[]]$original = if ($exists) { ,([IO.File]::ReadAllBytes($config)) } else { ,([byte[]]::new(0)) }
$contents = $utf8.GetString($original)
$bom = $contents.StartsWith([string][char]0xfeff, [StringComparison]::Ordinal)
if ($bom) { $contents = $contents.Substring(1) }
$lines = [Collections.Generic.List[string]]::new()
foreach ($match in [regex]::Matches($contents, '[^\r\n]*(?:\r\n|\n|\r)|[^\r\n]+\z')) { $lines.Add($match.Value) }
$nl = [regex]::Match($contents, '\r\n|\n|\r').Value
if (-not $nl) { $nl = [Environment]::NewLine }
$layout = Get-Layout $lines

if ($Action -eq 'Status') {
  if ($machine) {
    "Machine: $($machine.name)"; "URL: $($machine.url)"; "SHA256: $($machine.keySha256.Substring(0,12))..."
    if ($machine.Contains('lastCheck')) { "Last Check: HTTP $($machine.lastCheck)" }
  } else { 'Machine: not initialized' }
  "Key file: $([IO.File]::Exists($keyFile)); helper: $([IO.File]::Exists($helper)); Codex block: $($layout.first -ge 0)"
  $provider = if ($layout.provider -lt 0) { '(absent)' }
    elseif ($layout.raw -cmatch '^\s*["'']([a-zA-Z0-9_.-]+)["'']\s*(?:#.*)?$' -and $Matches[1] -notlike 'ap-m-*') { $Matches[1] }
    else { '(set)' }
  "model_provider: $provider"
  return
}
if ($Action -eq 'Smoke') {
  if ($layout.first -lt 0) { throw 'Run Codex before Smoke.' }
  # An unregistered key makes Codex retry every 401, which reaches the gateway's lockout fast.
  $global:LASTEXITCODE = 0
  & $PSCommandPath -Action Check -Root $Root -CodexHome $CodexHome | Where-Object { $_ -notlike 'HTTP 200*' }
  if ($LASTEXITCODE -ne 0) { 'Smoke not run: Check must pass first.'; exit 1 }
  $codex = Get-Command codex -CommandType Application,ExternalScript | Select-Object -First 1
  $arguments = @('exec','--ephemeral','--skip-git-repo-check','-s','read-only','--json','-c','model_provider="agent_pools"')
  if ($Model) { $arguments += @('-m',$Model) }
  $arguments += 'Reply with exactly: gateway-ok'
  $savedHome = $env:CODEX_HOME
  $lastMessage = ''; $diagnostic = ''
  try {
    $env:CODEX_HOME = $CodexHome
    $PSNativeCommandUseErrorActionPreference = $false
    & $codex.Source @arguments 2>&1 | ForEach-Object {
      # Never echo arbitrary CLI errors, HTTP bodies, or model-generated text.
      $line = [string]$_
      try { $event = ConvertFrom-Json -InputObject $line -ErrorAction Stop } catch { $event = $null }
      if ($event.type -eq 'item.completed' -and $event.item.type -eq 'agent_message') { $lastMessage = [string]$event.item.text }
      if ($line -match '\b401\b|Invalid API key') {
        $diagnostic = @(if ($line -match '\b401\b') { 'HTTP 401' }; if ($line -match 'Invalid API key') { 'Invalid API key' }) -join ': '
      } elseif (-not $diagnostic -and $line -match '\b(403|404|429|5[0-9]{2})\b') { $diagnostic = "HTTP $($Matches[1])" }
    }
    $code = $LASTEXITCODE
  } finally { $env:CODEX_HOME = $savedHome }
  if ($code -eq 0 -and $lastMessage.Contains('gateway-ok')) { 'Smoke passed: gateway-ok'; return }
  "Smoke failed (codex exit $code)$(if ($diagnostic) { ": $diagnostic" })."
  exit 1
}

$state = $machine.codex
if ($state -and $state.path -ine $config) { throw 'Another Codex home is managed by this machine setup. Uninstall there first.' }
if ($layout.first -ge 0 -and -not $state) { throw 'Managed block has no matching rollback record; config left unchanged.' }
if ($state -and $layout.first -lt 0) { throw 'Expected managed block is missing; config left unchanged.' }
if ($state.managesDefault -and ($layout.provider -lt 0 -or
    $lines[$layout.provider] -cnotmatch '^model_provider = "agent_pools"(?:\r\n|\r|\n)?\z')) {
  throw 'Top-level model_provider changed since install; config left unchanged.'
}
if ($layout.first -ge 0) {
  $lines.RemoveRange($layout.first, $layout.last-$layout.first+1)
  $lines.InsertRange($layout.first, $layout.kept)
  if ($state.addedNewline -and $layout.first -eq $lines.Count -and $lines.Count) {
    $lines[$lines.Count-1] = $lines[$lines.Count-1].TrimEnd([char[]]@([char]13,[char]10))
  }
  $layout = Get-Layout $lines
}

if ($Action -eq 'Codex') {
  if ($layout.foreign) { throw 'Foreign [model_providers.agent_pools] definition outside the managed block; config left unchanged.' }
  if (-not ([IO.File]::Exists($keyFile) -and [IO.File]::Exists($helper))) { throw 'Key file or helper missing. Run Init first.' }
  # Not the running pwsh: an agent's pwsh may be bundled in a versioned app folder that moves on update.
  $shell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
  if (-not [IO.File]::Exists($shell)) { throw "Windows PowerShell not found at $shell." }
  if ($helper.Contains("'") -or $shell.Contains("'")) { throw 'TOML literal paths cannot contain a single quote.' }
  if (-not $state) { $state = [ordered]@{path=$config; fileExisted=$exists; managesDefault=$false} }
  if (-not $KeepDefaultProvider -and -not $state.managesDefault) {
    $state.managesDefault = $true
    $state.previousModelProvider = $layout.raw
    if ($layout.provider -ge 0) {
      if ($layout.raw -cnotmatch '^\s*(?:"[^"]*"|''[^'']*'')\s*(?:#.*)?$') { throw 'Unsupported top-level model_provider value; config left unchanged.' }
      $prior = $lines[$layout.provider].TrimEnd([char[]]@([char]13,[char]10))
      $state.previousLine = $prior
      $lines[$layout.provider] = $defaultLine + $lines[$layout.provider].Substring($prior.Length)
    } else { $lines.Insert(0, $defaultLine + $nl) }
  }
  $state.addedNewline = $lines.Count -gt 0 -and $lines[$lines.Count-1] -notmatch '[\r\n]\z'
  if ($state.addedNewline) { $lines[$lines.Count-1] += $nl }
  $block = @($begin,'[model_providers.agent_pools]','name = "Agent Pools"',('base_url = "{0}/v1"' -f $machine.url),
    # Codex drops a list it finds by itself when it is over 1 MiB, as the pool's is; one named here has no limit.
    ('model_catalog_url = "{0}/v1/models"' -f $machine.url),
    'wire_api = "responses"','requires_openai_auth = true','request_max_retries = 5','stream_max_retries = 6',
    # Codex compacts locally, without tools, unless told otherwise; that misses Claude's whole prompt cache.
    'capabilities = { remote_compaction = "v2" }','',
    '[model_providers.agent_pools.gateway_oauth]','delivery = { kind = "header", name = "X-Api-Key", scheme = "Bearer" }','',
    '[model_providers.agent_pools.gateway_oauth.credential_export]',"command = '$shell'",
    ('args = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", ''{0}'']' -f $helper),$end)
  $lines.Add(($block -join $nl) + $nl)
} elseif ($state -and $state.managesDefault) {
  if ($null -eq $state.previousModelProvider) { $lines.RemoveAt($layout.provider) }
  else { $lines[$layout.provider] = $state.previousLine + $lines[$layout.provider].Substring($defaultLine.Length) }
}

$updated = $lines -join ''
if ($updated -cne $contents) {
  [IO.Directory]::CreateDirectory($CodexHome) | Out-Null
  if ($Action -eq 'Codex' -and $exists) {
    $backupDir = Join-Path $Root 'backups'
    [IO.Directory]::CreateDirectory($backupDir) | Out-Null
    [IO.File]::Copy($config, (Join-Path $backupDir ('config.toml.' + [datetime]::UtcNow.ToString('yyyyMMddTHHmmssfffffffZ'))))
  }
  if ($Action -eq 'Uninstall' -and -not $state.fileExisted -and -not $updated) { [IO.File]::Delete($config) }
  else {
    if ($bom) { $updated = [char]0xfeff + $updated }
    Write-Bytes $config $utf8.GetBytes($updated)
  }
}
if ($Action -eq 'Codex') {
  $machine.codex = $state; Save-Machine
  'Agent Pools Codex provider configured.'
  Update-Skill
} else {
  Update-Skill -Remove
  $machine.Remove('codex')
  if ($RemoveKey) {
    foreach ($file in @($helper,$keyFile,$record)) { [IO.File]::Delete($file) }
    "Local machine setup removed. Run remove $($machine.name) on the pool host."
  } else { Save-Machine; 'Uninstalled Codex integration; machine key retained.' }
}
