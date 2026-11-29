#Requires -Version 7.5
<#
.SYNOPSIS
Export dated plan confirmations from this user's encrypted pool backups for forecast replay.
.DESCRIPTION
Reads only the pool-state member of each archive in memory. Writes a NEW file, not the
raw usage logs. Stage and review the result before installing as state/weekly-plan-history.json.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BackupDirectory,
    [Parameter(Mandatory)][string]$PoolState,
    [Parameter(Mandatory)][string]$OutputFile
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Security.Cryptography.ProtectedData
function Select-PlanSnapshot($state) {
    if (!$state.checkedAt -or !$state.accounts) { throw 'Invalid pool-state snapshot' }
    $accounts = @(foreach ($a in $state.accounts) {
        if ($a.provider -notin 'claude','codex' -or !$a.id -or $a.disabled -or $a.planError) { continue }
        if (!$a.plan.plan -or !$a.plan.readAt) { continue }
        $weekly = @($a.quotaWindows | Where-Object { $_.common -eq $true -and $_.durationSeconds -eq 604800 } | ForEach-Object { $_.id })
        if ($weekly.Count -ne 1) { continue }
        $item = [ordered]@{ provider=$a.provider; id=$a.id; plan=$a.plan.plan; at=$a.plan.readAt; window=$weekly[0] }
        if ($null -ne $a.weeklyPlanWeight) { $item.stamp = $a.weeklyPlanWeight | Select-Object plan,weight,source }
        $item
    })
    [ordered]@{ checkedAt=$state.checkedAt; accounts=$accounts }
}
$files = @(Get-ChildItem -LiteralPath $BackupDirectory -File -Filter 'agentpools-*.zip.dpapi')
if (!$files.Count) { throw 'No pool backups found' }
$snapshots = @(foreach ($f in $files) {
    $bytes = [Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($f.FullName), $null, 'CurrentUser')
    try {
        $stream = [IO.MemoryStream]::new($bytes)
        try {
            $zip = [IO.Compression.ZipArchive]::new($stream)
            try {
                $entry = $zip.GetEntry('state/pool-state.json')
                if (!$entry) { throw 'Backup missing pool-state member' }
                $reader = [IO.StreamReader]::new($entry.Open())
                try { Select-PlanSnapshot ($reader.ReadToEnd() | ConvertFrom-Json -DateKind String) }
                finally { $reader.Dispose() }
            } finally { $zip.Dispose() }
        } finally { $stream.Dispose() }
    } finally { [Array]::Clear($bytes, 0, $bytes.Length) }
})
$snapshots += Select-PlanSnapshot (Get-Content -Raw -LiteralPath $PoolState | ConvertFrom-Json -DateKind String)
$json = @{format='weekly-plan-history/v1'; snapshots=$snapshots} | ConvertTo-Json -Depth 8 -Compress
$file = [IO.File]::Open([IO.Path]::GetFullPath($OutputFile), 'CreateNew', 'Write', 'None')
try { $bytes = [Text.Encoding]::UTF8.GetBytes($json); $file.Write($bytes, 0, $bytes.Length) } finally { $file.Dispose() }
"Exported $($snapshots.Count) plan snapshots; raw logs unchanged."
