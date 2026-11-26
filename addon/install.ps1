# Installs ANR FG (Apex Neural Rendering) with OptiScaler into a game folder (install.cmd runs this).
#   install.cmd "<folder of the game's .exe>" [dxgi.dll | winmm.dll | version.dll]
param([string]$Game, [string]$Proxy)
$ErrorActionPreference = "Stop"
$src = Join-Path $PSScriptRoot "game"
if (-not $Game) { $Game = Read-Host "The folder of the game's .exe" }
$Game = $Game.Trim('"')
if (-not (Test-Path (Join-Path $Game "*.exe"))) { throw "no .exe in $Game" }
$running = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith((Resolve-Path $Game).Path, [StringComparison]::OrdinalIgnoreCase) })
if ($running) { throw "close the game first ($($running[0].ProcessName) is running); nothing changed" }
$opti = Join-Path $Game "OptiScaler"
$record = Join-Path $opti "nr_fg_install.json"
$backup = Join-Path $opti "nr_fg_backup"
if ((Test-Path $opti) -and -not (Test-Path $record)) { throw "$opti exists and is not ours (for an OptiScaler you installed, use the add-on package); nothing changed" }
function Hash($p) { (Get-FileHash $p -Algorithm SHA256).Hash.ToLower() }
# The name OptiScaler loads as: an earlier install's, the second argument, else dxgi.dll, or winmm.dll in a Vulkan game
# that never loads DXGI (the folder's largest .exe names vulkan-1.dll and none of dxgi.dll, d3d12.dll, d3d11.dll; names
# in ASCII or UTF-16).
$previous = if (Test-Path $record) { (Get-Content $record -Raw | ConvertFrom-Json).proxy } else { $null }
if ((Test-Path $record) -and -not $previous) { $previous = "dxgi.dll" }
if ($previous) { $Proxy = $previous }
if (-not $Proxy) {
    $Proxy = "dxgi.dll"
    $exe = Get-ChildItem $Game -Filter *.exe | Sort-Object Length -Descending | Select-Object -First 1
    $named = @(Select-String -Path $exe.FullName -AllMatches -Pattern 'v\x00?u\x00?l\x00?k\x00?a\x00?n\x00?-\x00?1\x00?\.\x00?d\x00?l\x00?l', 'd\x00?x\x00?g\x00?i\x00?\.\x00?d\x00?l\x00?l', 'd\x00?3\x00?d\x00?1\x00?[12]\x00?\.\x00?d\x00?l\x00?l' |
        ForEach-Object { $_.Matches } | ForEach-Object { ($_.Value -replace "\x00", "").ToLower() } | Sort-Object -Unique)
    if (($named -contains "vulkan-1.dll") -and -not ($named | Where-Object { $_ -ne "vulkan-1.dll" })) { $Proxy = "winmm.dll" }
}
if ($Proxy -notin "dxgi.dll", "winmm.dll", "version.dll") { throw "OptiScaler loads as dxgi.dll, winmm.dll or version.dll, not $Proxy" }
New-Item -ItemType Directory -Force -Path $backup | Out-Null
$info = @{originals = @{}; proxy = $Proxy}
if (Test-Path $record) {
    $old = Get-Content $record -Raw | ConvertFrom-Json
    $old.originals.PSObject.Properties | ForEach-Object { $info.originals[$_.Name] = $_.Value }
} else {
    foreach ($f in $Proxy, "OptiScaler.ini") {
        $p = Join-Path $Game $f
        if (Test-Path $p) {
            Copy-Item $p $backup
            $info.originals[$f] = Hash $p
            if ((Hash (Join-Path $backup $f)) -ne $info.originals[$f]) { throw "the backup of $f does not match" }
        }
    }
    $info | ConvertTo-Json | Set-Content -Encoding ascii $record
}
$new = Join-Path $Game "OptiScaler\custom\Apex Neural Rendering FG"
$old = Join-Path $Game "OptiScaler\custom\nrfg"
if (Test-Path $old) { if (Test-Path $new) { Remove-Item -Recurse -Force $old } else { Move-Item $old $new } }
$ini = Join-Path $new "dlssg\nr_fg.ini"
$keep = (Test-Path $ini)
if ($keep) { Copy-Item $ini "$ini.keep" }
Get-ChildItem $src | Where-Object { $_.Name -ne "dxgi.dll" } | Copy-Item -Recurse -Force -Destination $Game
Copy-Item -Force (Join-Path $src "dxgi.dll") (Join-Path $Game $Proxy)
if ($keep) { Move-Item -Force "$ini.keep" $ini }
$info.installed = @{}
foreach ($f in $Proxy, "OptiScaler.ini") { $info.installed[$f] = Hash (Join-Path $Game $f) }
$info.installed_at = (Get-Date).ToUniversalTime().ToString("o")
$info | ConvertTo-Json | Set-Content -Encoding ascii $record
Write-Host "ANR FG (Apex Neural Rendering) installed in $Game, OptiScaler as $Proxy (kept nr_fg.ini: $keep)"
# OptiScaler's dxgi.dll links the Visual C++ runtime; without it the game starts without OptiScaler and our frames.
$crt = "MSVCP140.dll", "MSVCP140_ATOMIC_WAIT.dll", "VCRUNTIME140.dll", "VCRUNTIME140_1.dll"
$missing = @($crt | Where-Object { -not (Test-Path (Join-Path $env:SystemRoot "System32\$_")) })
if ($missing) { Write-Warning "OptiScaler needs the Microsoft Visual C++ 2015-2022 Redistributable (x64), which this PC lacks ($($missing -join ', ')): https://aka.ms/vs/17/release/vc_redist.x64.exe" }
