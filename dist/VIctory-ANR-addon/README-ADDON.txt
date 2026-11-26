VIctory-ANR addon (diagnostic build)

1. Edit victory.toml. Set paths.game_dir to your game dump and paths.anr_fg_dll to your ANR nvngx_dlssg.dll. Optional cache_dir and data_dir can also be set. Keep these paths outside this addon folder.
2. Supply your own game executable and ANR DLL. Neither is included.
3. From this folder, run:
   .\scripts\play.ps1 -Exe "C:\path\to\your\game.exe" -More @{ VICTORY_ANR_FG = '1' }

VICTORY_ANR_FG_DLL overrides paths.anr_fg_dll when set. Set VICTORY_ANR_FG_SHOW=0 in -More to measure frame-generation GPU cost without presenting the generated frame.
This is an experimental compatibility integration. The TOML path setting only locates the user-supplied DLL; it does not include or install NVIDIA/ANR components.

Scored KLBF Lab benchmark (BM-v1): from this folder run:
   .\scripts\bench.ps1 -Exe "C:\path\to\your\game.exe"
The benchmark uses the fixed slot-1 save and records for 5:00 with no input. It saves PNG, JSON, and TXT files under Documents\victoryexta\bench-results.
