ANR FG Beta, FG V.B20 (Apex Neural Rendering): frame generation for D3D12 games, with OptiScaler (33c0207), shown as Apex OptiScaler.

Windows: close the game, run install.cmd and give it the folder of the game's .exe. OptiScaler goes in as
dxgi.dll, or as winmm.dll in Vulkan games that do not load dxgi.dll (the installer says which; a second argument,
dxgi.dll, winmm.dll or version.dll, chooses it). It backs up a file of that name and OptiScaler.ini already there.
OptiScaler needs the Microsoft Visual C++ 2015-2022 Redistributable (x64); install.cmd warns if it is missing.
Proton (Linux, Steam Deck): sh install.sh "<folder of the game's .exe>", then set the game's Steam launch options to
the line it prints: WINEDLLOVERRIDES="dxgi=n,b" %command% (winmm=n,b for winmm.dll).
In the game, turn on DLSS frame generation: ANR FG takes its place.
Logs to send back: the newest nr_fg-*.log in OptiScaler's custom\Apex Neural Rendering FG\dlssg folder, and
OptiScaler.log if present.
Nothing of ANR FG is drawn and it adds no keys: OptiScaler's own overlay, menu and keys are as usual.
Uninstall: close the game, then uninstall.cmd (or sh uninstall.sh) with the same folder.
OptiScaler: GPL-3.0 (LICENSES/OptiScaler-GPL-3.0.txt), by its developers.
