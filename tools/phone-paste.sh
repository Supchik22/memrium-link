#!/usr/bin/env bash
# Prototype of dropping a picture into a phone program: the picture goes to the phone, onto its clipboard, and "Paste"
# is pressed in the program (in its live window or on the phone's screen). Tap the text field first.
#
#   link/tools/phone-paste.sh <picture> [package]        (default package: org.telegram.messenger)
#
# Nothing is sent to anyone: a messenger shows its usual "send?" preview.
set -euo pipefail
adb="${ADB:-$HOME/Android/Sdk/platform-tools/adb}"
file="${1:?usage: phone-paste.sh <picture> [package]}"
package="${2:-org.telegram.messenger}"
ext="${file##*.}"
dir=/storage/emulated/0/Pictures/MemriumDrop
# a name of our own: the file's name never reaches the phone's shell
remote="$dir/drop-$(date +%s%N).${ext//[^a-zA-Z0-9]/}"

"$adb" shell mkdir -p "$dir"
"$adb" push "$file" "$remote" >/dev/null
answer="$("$adb" shell am broadcast -n ua.memrium.mobile/.PasteReceiver --es path "$remote")"
case "$answer" in
    *result=1*) ;;
    *) echo "the phone did not take it: $answer" >&2; exit 1 ;;
esac

# the screen the program is on: its virtual one when it runs in a window
display="$("$adb" shell dumpsys activity activities | awk -v p="$package/" '
    /^Display #/ { d = $2; sub("#", "", d) }
    /topResumedActivity=/ && index($0, " " p) { print d; exit }')"
if [ -z "$display" ]; then
    echo "on the clipboard; $package is not in front anywhere, paste by hand" >&2
    exit 0
fi
"$adb" shell input -d "$display" keyevent KEYCODE_PASTE
echo "pasted into $package on screen $display"
