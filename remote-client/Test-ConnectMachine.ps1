#Requires -Version 7.2
# Checks Connect-Machine's edits of config.toml on scratch files. No Codex, pool or real settings used.
$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ('agent-pools-machine-test-' + [Guid]::NewGuid().ToString('N'))
$codex = Join-Path $root 'codex'; $config = Join-Path $codex 'config.toml'
$script = Join-Path $PSScriptRoot 'Connect-Machine.ps1'
$end = '# <<< agent-pools machine <<<'
function Assert([bool]$ok, [string]$what) { if (-not $ok) { throw "FAIL: $what" } }
try {
  [IO.Directory]::CreateDirectory($codex) | Out-Null
  & $script -Action Init -Name fixture -Url https://pool.example.ts.net:8330 -Root (Join-Path $root 'machine') | Out-Null
  $run = @{ Root = (Join-Path $root 'machine'); CodexHome = $codex }
  # Without a trailing newline, which the block has to add and take away again.
  $mine = "model = `"m`"`n[projects.x]`ntrust_level = `"trusted`""
  [IO.File]::WriteAllText($config, $mine)
  & $script -Action Codex @run | Out-Null
  $first = [IO.File]::ReadAllText($config)
  & $script -Action Codex @run | Out-Null
  Assert ([IO.File]::ReadAllText($config) -ceq $first) 'a second run changed the config'
  # `codex mcp add` writes its table there when the config has no other server.
  $added = "[mcp_servers.agent-pools]`ncommand = `"cmd`"`nargs = [`n  `"/d`",`n  `"[x]`",`n]`n"
  [IO.File]::WriteAllText($config, $first.Replace($end, "`n$added$end"))
  & $script -Action Codex @run | Out-Null
  $text = [IO.File]::ReadAllText($config)
  Assert ($text.Contains($added) -and $text.IndexOf($added) -lt $text.IndexOf('# >>> agent-pools machine')) "Codex's own table was not moved out of the block"
  Assert (([regex]::Matches($text, [regex]::Escape('[model_providers.agent_pools]'))).Count -eq 1) 'the provider is not there once'
  & $script -Action Codex @run | Out-Null
  Assert ([IO.File]::ReadAllText($config) -ceq $text) 'another run changed the config'
  & $script -Action Uninstall @run | Out-Null
  Assert ([IO.File]::ReadAllText($config).TrimEnd() -ceq "$mine`n$added".TrimEnd()) 'uninstall did not leave what is not ours'
  'PASS: repeated runs are stable, and a table Codex adds inside the managed block is kept by a rerun and by uninstall.'
} finally {
  if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Recurse -Force }
}
