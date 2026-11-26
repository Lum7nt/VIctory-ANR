# Uninstalls ANR FG (Apex Neural Rendering) from a game folder, restoring what it backed up (uninstall.cmd runs this).
param([string]$Game)
$ErrorActionPreference = "Stop"
if (-not $Game) { $Game = Read-Host "The folder of the game's .exe" }
$Game = $Game.Trim('"')
$opti = Join-Path $Game "OptiScaler"
$record = Join-Path $opti "nr_fg_install.json"
if (-not (Test-Path $record)) { throw "no install of ours in $Game" }
function Hash($p) { (Get-FileHash $p -Algorithm SHA256).Hash.ToLower() }
$info = Get-Content $record -Raw | ConvertFrom-Json
$proxy = if ($info.proxy) { $info.proxy } else { "dxgi.dll" }
foreach ($f in $proxy, "OptiScaler.ini") {
    $current = Join-Path $Game $f
    $backup = Join-Path $opti "nr_fg_backup\$f"
    $original = $info.originals.$f
    if ($original) {
        if ((Hash $backup) -ne $original) { throw "$backup does not match the original; nothing changed" }
        Copy-Item -Force $backup $current
    } elseif (Test-Path $current) {
        Remove-Item -Force $current
    }
}
Remove-Item -Force (Join-Path $Game "OptiScaler.log") -ErrorAction SilentlyContinue
Remove-Item -Recurse -Force $opti
Write-Host "ANR FG (Apex Neural Rendering) uninstalled from $Game"
