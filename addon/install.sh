#!/bin/sh
# Installs ANR FG (Apex Neural Rendering) with OptiScaler into a game folder for Proton (Linux, Steam Deck):
#   sh install.sh "/path/to/steamapps/common/<game>/<folder of the game's .exe>" [dxgi.dll | winmm.dll | version.dll]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
game=${1:-}
proxy=${2:-}
[ -n "$game" ] || { printf "The folder of the game's .exe: "; read -r game; }
ls "$game"/*.exe >/dev/null 2>&1 || { echo "no .exe in $game"; exit 1; }
for exe in "$game"/*.exe; do  # Proton runs the game with its .exe on the command line
    if pgrep -f -- "$(basename "$exe")" >/dev/null 2>&1; then echo "close the game first ($(basename "$exe") is running); nothing changed"; exit 1; fi
done
opti="$game/OptiScaler"; record="$opti/nr_fg_install.json"; backup="$opti/nr_fg_backup"
if [ -e "$opti" ] && [ ! -e "$record" ]; then echo "$opti exists and is not ours (for an OptiScaler you installed, use the add-on package); nothing changed"; exit 1; fi
hash() { sha256sum "$1" | cut -d' ' -f1; }
# The name OptiScaler loads as: an earlier install's, the second argument, else dxgi.dll, or winmm.dll in a Vulkan game
# that never loads DXGI (the folder's largest .exe names vulkan-1.dll and none of dxgi.dll, d3d12.dll, d3d11.dll; names
# in ASCII or UTF-16).
if [ -e "$record" ]; then
    proxy=$(sed -n 's/.*"proxy": "\([^"]*\)".*/\1/p' "$record"); [ -n "$proxy" ] || proxy=dxgi.dll
elif [ -z "$proxy" ]; then
    proxy=dxgi.dll
    exe=$(ls -S "$game"/*.exe | head -n 1)
    named=$(tr -d '\000' < "$exe" | grep -a -i -o -E 'vulkan-1\.dll|dxgi\.dll|d3d1[12]\.dll' | tr 'A-Z' 'a-z' | sort -u)
    if printf '%s\n' "$named" | grep -q '^vulkan-1\.dll$' && ! printf '%s\n' "$named" | grep -q -E '^(dxgi|d3d1[12])\.dll$'; then
        proxy=winmm.dll
    fi
fi
case "$proxy" in dxgi.dll|winmm.dll|version.dll) ;; *) echo "OptiScaler loads as dxgi.dll, winmm.dll or version.dll, not $proxy"; exit 1 ;; esac
mkdir -p "$backup"
if [ ! -e "$record" ]; then
    entries=""
    for f in "$proxy" OptiScaler.ini; do
        if [ -e "$game/$f" ]; then
            cp "$game/$f" "$backup/$f"
            [ "$(hash "$backup/$f")" = "$(hash "$game/$f")" ] || { echo "the backup of $f does not match"; exit 1; }
            entries="$entries${entries:+, }\"$f\": \"$(hash "$game/$f")\""
        fi
    done
    printf '{"originals": {%s}, "proxy": "%s"}\n' "$entries" "$proxy" > "$record"
fi
new="$opti/custom/Apex Neural Rendering FG"; old="$opti/custom/nrfg"
if [ -d "$old" ]; then if [ -e "$new" ]; then rm -rf "$old"; else mv "$old" "$new"; fi; fi
cfg="$new/dlssg/nr_fg.ini"
keep=0
if [ -e "$cfg" ]; then cp "$cfg" "$cfg.keep"; keep=1; fi
for item in "$here/game/"*; do
    if [ "$(basename "$item")" = dxgi.dll ]; then cp --remove-destination "$item" "$game/$proxy"
    else cp -R --remove-destination "$item" "$game/"; fi
done
if [ "$keep" = 1 ]; then mv -f "$cfg.keep" "$cfg"; fi
echo "ANR FG (Apex Neural Rendering) installed in $game, OptiScaler as $proxy (kept nr_fg.ini: $keep)"
echo "Steam: the game's Properties, Launch Options: WINEDLLOVERRIDES=\"${proxy%.dll}=n,b\" %command%"
