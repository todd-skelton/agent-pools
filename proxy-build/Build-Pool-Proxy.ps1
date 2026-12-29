<#
.SYNOPSIS
Tests and builds the pool proxy.

.DESCRIPTION
Runs the tests and the release build, then writes the pool-proxy executable requested by the caller.
The version is an install label; the binary version is the Rust package version.
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory)][ValidatePattern('^[0-9A-Za-z][0-9A-Za-z._-]*$')][string]$Version,
  [string]$Root,
  [string]$Output
)
$ErrorActionPreference = 'Stop'
$common = Join-Path $PSScriptRoot '..\deploy\common.ps1'
if (Test-Path -LiteralPath $common) { . $common }
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Root) { $Root = $script:LiveRoot }
if (-not $Output) { $Output = Join-Path $Root 'build/pool-proxy.exe' }
$Output = [IO.Path]::GetFullPath($Output)
$target = Join-Path $repo 'target/release/pool-proxy.exe'

Push-Location -LiteralPath $repo
try {
  # Its own workspace, built into the common target directory.
  & cargo test --locked --manifest-path pool-proxy/Cargo.toml --target-dir target --no-fail-fast
  if ($LASTEXITCODE -ne 0) { throw 'Rust pool-proxy tests failed' }
  & cargo build --locked --release --manifest-path pool-proxy/Cargo.toml --target-dir target
  if ($LASTEXITCODE -ne 0) { throw 'Rust pool-proxy build failed' }
} finally { Pop-Location }

if (-not (Test-Path -LiteralPath $target)) { throw "$target was not produced" }
[IO.Directory]::CreateDirectory((Split-Path -Parent $Output)) | Out-Null
Copy-Item -LiteralPath $target -Destination $Output -Force
Write-Output "Built Rust pool-proxy $Output for install version $Version"
