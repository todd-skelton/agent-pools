<#
.SYNOPSIS
Adds the pool's OpenAI models to the signed-in Claude desktop app's Code model picker, through
the Claude splitter's optional desktop picker listener.

.DESCRIPTION
The splitter (`serve-claude-split`) runs the listener when its splitter.json has a `desktopPicker`
block. The listener accepts only claude.ai, relays every request unchanged except that the Code
surfaces of `model_selector_config` gain one row per OpenAI model in the client's
model-catalog.json, and logs metadata only to splitter-events.jsonl. Claude's own Effort control
picks the effort. Claude Desktop uses it only when started with the listener's PAC URL.

  .\Set-ClaudeDesktopPicker.ps1 -Exe <pools-rs.exe> -Enable   add desktopPicker, create and trust its CA
                                                             (constrained to claude.ai; Windows asks to confirm)
  .\Set-ClaudeDesktopPicker.ps1 -Launch                       start Claude Desktop through it (quit Claude first)
  .\Set-ClaudeDesktopPicker.ps1 -Disable                      remove desktopPicker, the CA's trust and its files
  .\Set-ClaudeDesktopPicker.ps1                               show the listener's state

Restart the splitter after -Enable or -Disable. Started normally, Claude Desktop connects directly.
#>
[CmdletBinding()]
param(
  [string]$Exe,
  [string]$ClientRoot = (Join-Path $HOME '.agent-pools\claude-split'),
  [int]$Port = 8327,
  [switch]$Enable,
  [switch]$Disable,
  [switch]$Launch
)
$ErrorActionPreference = 'Stop'
$ClientRoot = [IO.Path]::GetFullPath($ClientRoot)
$splitter = Join-Path $ClientRoot 'splitter.json'
$certs = Join-Path $ClientRoot 'desktop-picker-certs'
if (-not (Test-Path -LiteralPath $splitter)) { throw "No splitter.json in $ClientRoot; pass -ClientRoot." }

function Read-Splitter { Get-Content -LiteralPath $splitter -Raw | ConvertFrom-Json }
function Save-Splitter($Config) {
  Copy-Item -LiteralPath $splitter -Destination "$splitter.bak-desktop-picker" -Force
  $Config | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $splitter -Encoding utf8
}
function Get-Ca {
  $pem = Join-Path $certs 'ca.pem'
  if (Test-Path -LiteralPath $pem) { [Security.Cryptography.X509Certificates.X509Certificate2]::new($pem) }
}
function Test-Trusted($Ca) { $Ca -and (Get-ChildItem Cert:\CurrentUser\Root | Where-Object Thumbprint -eq $Ca.Thumbprint) }
# Works in Windows PowerShell 5.1 too, which has no Invoke-RestMethod -NoProxy.
function Get-Health([int]$ListenPort) {
  Add-Type -AssemblyName System.Net.Http
  $handler = [Net.Http.HttpClientHandler]::new()
  $handler.UseProxy = $false
  $client = [Net.Http.HttpClient]::new($handler)
  $client.Timeout = [TimeSpan]::FromSeconds(1)
  try { $client.GetStringAsync("http://127.0.0.1:$ListenPort/health").GetAwaiter().GetResult() | ConvertFrom-Json }
  finally { $client.Dispose() }
}

if ($Enable -and $Disable) { throw 'Pass -Enable or -Disable, not both.' }

if ($Enable) {
  if (-not $Exe -or -not (Test-Path -LiteralPath $Exe)) { throw 'Pass -Exe with the pools-rs.exe (or pools-shadow.exe) the splitter runs.' }
  $config = Read-Splitter
  $config | Add-Member -NotePropertyName desktopPicker -NotePropertyValue ([pscustomobject]@{ port = $Port }) -Force
  Save-Splitter $config
  # pools-rs.exe has no console, so wait for it explicitly. Validates desktopPicker and creates the CA.
  $init = Start-Process -FilePath $Exe -ArgumentList ('init-claude-split "' + $ClientRoot + '"') -WindowStyle Hidden -Wait -PassThru
  if ($init.ExitCode) { throw 'init-claude-split failed; splitter.json.bak-desktop-picker has the previous settings.' }
  $ca = Get-Ca
  if (-not (Test-Trusted $ca)) {
    $store = [Security.Cryptography.X509Certificates.X509Store]::new('Root', 'CurrentUser')
    $store.Open('ReadWrite')
    try { $store.Add($ca) } finally { $store.Close() }
  }
  "Enabled the desktop picker on 127.0.0.1:$Port and trusted CA $($ca.Thumbprint) ($($ca.Subject)) for the current user."
  'Restart the splitter to start the listener, then run -Launch.'
  return
}

if ($Disable) {
  $config = Read-Splitter
  if ($config.PSObject.Properties.Name -contains 'desktopPicker') {
    $config.PSObject.Properties.Remove('desktopPicker')
    Save-Splitter $config
    'Removed desktopPicker from splitter.json.'
  }
  $ca = Get-Ca
  if (Test-Trusted $ca) {
    Remove-Item -LiteralPath "Cert:\CurrentUser\Root\$($ca.Thumbprint)"
    "Removed the CA $($ca.Thumbprint) from your trusted roots."
  }
  if (Test-Path -LiteralPath $certs) {
    if ([IO.Path]::GetDirectoryName($certs) -ne $ClientRoot) { throw "Unexpected certificate directory: $certs" }
    Remove-Item -LiteralPath $certs -Recurse -Force
    "Deleted $certs."
  }
  'Restart the splitter to stop the listener. Start Claude Desktop normally to connect directly.'
  return
}

$picker = (Read-Splitter).desktopPicker
if (-not $picker) { throw 'The desktop picker is not enabled; run with -Exe <pools-rs.exe> -Enable.' }
$listenPort = [int]$picker.port
$health = $null
try { $health = Get-Health $listenPort } catch {}
if ($health.service -ne 'agent-pools-desktop-picker') { throw "No desktop picker on 127.0.0.1:$listenPort; restart the splitter and check splitter-events.jsonl for desktop-picker events." }
if (-not (Test-Trusted (Get-Ca))) { throw 'The desktop picker CA is not trusted; run -Enable again.' }
"Desktop picker on 127.0.0.1:$listenPort with $($health.rows) models for surfaces: $($health.surfaces -join ', ')."

$running = Get-Process claude -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$env:LOCALAPPDATA\AnthropicClaude\*" }
if ($Launch) {
  if ($running) { throw 'Claude Desktop is running. Quit it from the tray icon (Quit, not close), then rerun with -Launch.' }
  $app = Get-ChildItem (Join-Path $env:LOCALAPPDATA 'AnthropicClaude') -Directory -Filter 'app-*' |
    Sort-Object { [version]($_.Name -replace '^app-', '') } -Descending | Select-Object -First 1
  if (-not $app) { throw 'Claude Desktop is not installed for this user.' }
  Start-Process -FilePath (Join-Path $app.FullName 'claude.exe') -ArgumentList "--proxy-pac-url=http://127.0.0.1:$listenPort/proxy.pac"
  "Started $($app.Name) through the desktop picker."
} elseif ($running) {
  # The PAC script falls back to DIRECT, and Chromium sets a failed proxy aside for about 5 minutes.
  'If Claude Desktop was started with -Launch while the listener was down, it connects directly for up to 5 minutes; reload (Ctrl+R) after that.'
}
