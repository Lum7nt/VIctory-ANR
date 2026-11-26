#!/bin/sh
# Removes ANR FG (Apex Neural Rendering) from a game folder and restores what it backed up:
#   sh uninstall.sh "<folder of the game's .exe>"
set -eu
game=${1:-}
[ -n "$game" ] || { printf "The folder of the game's .exe: "; read -r game; }
opti="$game/OptiScaler"; record="$opti/nr_fg_install.json"
[ -e "$record" ] || { echo "no install of ours in $game"; exit 1; }
hash() { sha256sum "$1" | cut -d' ' -f1; }
proxy=$(sed -n 's/.*"proxy": "\([^"]*\)".*/\1/p' "$record"); [ -n "$proxy" ] || proxy=dxgi.dll
for f in "$proxy" OptiScaler.ini; do
    original=$(sed -n "s/.*\"$f\": \"\([0-9a-f]*\)\".*/\1/p" "$record")
    if [ -n "$original" ]; then
        [ "$(hash "$opti/nr_fg_backup/$f")" = "$original" ] || { echo "$opti/nr_fg_backup/$f does not match the original; nothing changed"; exit 1; }
        cp -f "$opti/nr_fg_backup/$f" "$game/$f"
    else
        rm -f "$game/$f"
    fi
done
rm -f "$game/OptiScaler.log"
rm -rf "$opti"
echo "ANR FG (Apex Neural Rendering) uninstalled from $game; remove WINEDLLOVERRIDES from the game's launch options"
