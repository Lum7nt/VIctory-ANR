# Build/run the KLBF Lab certified BM-v1 scorecard separately from a regular play run.
# The title must be at the fixed BM-v1 save: male lead's house, fishing book picked up,
# save slot 1. Choose Continue, then leave input untouched for five minutes.
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$AnrFgDll = '',
    [string]$Player = 'Lum7nt',
    [string]$Results = (Join-Path ([Environment]::GetFolderPath('MyDocuments')) 'victoryexta\bench-results'),
    [ValidateSet('diag', 'release')][string]$Build = 'diag',
    [switch]$Safe
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$toml = Join-Path $repo 'victory.toml'
if (-not $AnrFgDll -and (Test-Path $toml)) {
    $match = Select-String -Path $toml -Pattern '^\s*anr_fg_dll\s*=\s*["'']([^"'']+)["'']\s*(?:#.*)?$' | Select-Object -First 1
    if ($match) { $AnrFgDll = $match.Matches[0].Groups[1].Value }
}
if (-not (Test-Path $Exe)) { throw "Game executable not found: $Exe" }
if (-not $AnrFgDll -or -not (Test-Path $AnrFgDll)) { throw "Set a valid -AnrFgDll path or anr_fg_dll in victory.toml." }
if (-not (Test-Path $Results)) { New-Item -ItemType Directory -Path $Results -Force | Out-Null }
$env:KLBF_BENCH = 'bm-v1'
$env:KLBF_BENCH_PLAYER = $Player
$env:KLBF_BENCH_DIR = (Resolve-Path $Results).Path
Write-Host "KLBF BM-v1 results: $env:KLBF_BENCH_DIR"
Write-Host 'Prerequisite: BM-v1 save in slot 1 at the male lead house after picking up the fishing book.'
Write-Host 'Choose Continue, then leave input untouched for 5:00. The certificate appears when scoring finishes.'
$play = Join-Path $PSScriptRoot 'play.ps1'
$playArgs = @{
    Exe = $Exe
    AnrFgDll = $AnrFgDll
    Build = $Build
    More = @{ VICTORY_ANR_FG_SHOW = '1' }
}
if ($Safe) {
    $playArgs.Safe = $true
    # Keep the scorecard at the existing 60 Hz, 1080p test point while
    # leaving renderer optimizations off for diagnosis.
    $playArgs.More.VICTORY_FRAME_INTERVAL_MS = '16.667'
    $playArgs.More.VICTORY_OUTPUT = '1920x1080'
}
& $play @playArgs
exit $LASTEXITCODE
