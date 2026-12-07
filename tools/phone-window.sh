#!/usr/bin/env bash
# Runs memrium_phone from this checkout where the system does not have it installed: it needs the libraries of the dev
# shell, found once (delete link/tools/.libpath after a change of the shell).
#   MEMRIUM_PHONE_CMD=$PWD/link/tools/phone-window.sh link/target/release/memrium_link --usb
root="$(cd "$(dirname "$(readlink -f "$0")")/../.." && pwd)"
cache="$root/link/tools/.libpath"
if [ ! -s "$cache" ]; then
    nix --extra-experimental-features 'nix-command flakes' develop --impure "$HOME/.local/share/memrium-devshell" \
        --command bash -c 'printf %s "$LD_LIBRARY_PATH"' 2>/dev/null >"$cache"
fi
export LD_LIBRARY_PATH="$(cat "$cache")${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$root/target/release/memrium_phone" "$@"
