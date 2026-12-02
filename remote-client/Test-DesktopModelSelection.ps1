#Requires -Version 7.2
$ErrorActionPreference = 'Stop'
$installer = Join-Path $PSScriptRoot 'Connect-AgentPools.ps1'
$root = Join-Path ([IO.Path]::GetTempPath()) ('pool-desktop-models-' + [guid]::NewGuid().ToString('N'))
$savedLocalAppData = $env:LOCALAPPDATA
[IO.Directory]::CreateDirectory($root) | Out-Null
$env:LOCALAPPDATA = $root

function Read-Host {
  param([string]$Prompt, [switch]$AsSecureString)
  ConvertTo-SecureString 'fixture-desktop-key' -AsPlainText -Force
}

function Invoke-RestMethod {
  param($Uri, $Headers, $TimeoutSec, $MaximumRedirection)
  if ($Uri -cne 'https://fixture.invalid/v1/agent-pools/models' -or
      $Headers['x-api-key'] -cne 'fixture-desktop-key' -or $MaximumRedirection -ne 0) {
    throw 'Unexpected request for the model catalog.'
  }
  [pscustomobject]@{
    schema = 'agent-pools-model-catalog/v1'
    models = @(
      [pscustomobject]@{ id = 'claude-fable-5-2'; provider = 'anthropic'; admittedEfforts = @('high') }
      [pscustomobject]@{ id = 'claude-opus-5-5'; provider = 'anthropic'; admittedEfforts = @('high') }
      [pscustomobject]@{ id = 'claude-haiku-5-5'; provider = 'anthropic'; admittedEfforts = @() }
      [pscustomobject]@{ id = 'gpt-6.2-sol'; provider = 'openai'; admittedEfforts = @('high') }
    )
  }
}

function Test-Path {
  param([string]$LiteralPath)
  if ($LiteralPath -like '*Agent Pools forwarder.lnk') { return $false }
  Microsoft.PowerShell.Management\Test-Path -LiteralPath $LiteralPath
}

try {
  $null = & $installer -Url 'https://fixture.invalid'
  $library = Join-Path $root 'Claude-3p/configLibrary'
  $meta = Get-Content (Join-Path $library '_meta.json') -Raw | ConvertFrom-Json
  $config = Join-Path $library "$($meta.appliedId).json"
  $hash = (Get-FileHash -LiteralPath $config).Hash
  $entry = Get-Content -LiteralPath $config -Raw | ConvertFrom-Json
  if (($entry.inferenceModels -join ',') -cne 'claude-fable-5-2,claude-opus-5-5' -or
      $entry.modelDiscoveryEnabled) { throw 'Unexpected Claude Desktop roster.' }
  $refused = $false
  try { $null = & $installer -Url 'https://fixture.invalid' -Models 'claude-fable-5-1' }
  catch {
    if ($_ -notmatch 'current Claude models') { throw }
    $refused = $true
  }
  if (-not $refused -or (Get-FileHash -LiteralPath $config).Hash -cne $hash) {
    throw 'A stale explicit selector was not rejected before writing settings.'
  }
  'PASS: Desktop installs current admitted Claude models and refuses an explicit stale selector.'
} finally {
  $env:LOCALAPPDATA = $savedLocalAppData
  $full = [IO.Path]::GetFullPath($root)
  $parent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
  if (-not $full.StartsWith($parent, [StringComparison]::OrdinalIgnoreCase) -or
      [IO.Path]::GetFileName($full) -notmatch '^pool-desktop-models-[0-9a-f]{32}$') {
    throw 'Unsafe fixture cleanup path.'
  }
  Remove-Item -LiteralPath $full -Recurse -Force
}
