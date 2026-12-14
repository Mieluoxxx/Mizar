#!/bin/bash
# Run on the Mac mini after copying these files to ~/Builds/mizar/bin.
set -euo pipefail
umask 077
root="$HOME/Builds/mizar"
label=com.mizar.release-arm64
plist="$HOME/Library/LaunchAgents/$label.plist"
domain="user/$(id -u)"
cd "$root"
[[ -x bin/build-macos.sh && -f bin/build.sb && -f bin/watch.py ]]
if [[ -e $plist ]] || launchctl print "$domain/$label" >/dev/null 2>&1; then
  echo "$label already installed. Check the existing service before replacing it." >&2
  exit 1
fi
mkdir -p logs "$HOME/Library/LaunchAgents"
/usr/bin/python3 -I - "$root" "$label" "$plist" <<'PY'
import plistlib, sys
root, label, plist = sys.argv[1:]
with open(plist, 'xb') as f:
    plistlib.dump(dict(Label=label, ProgramArguments=['/usr/bin/python3', '-I', root+'/bin/watch.py'],
        WorkingDirectory=root, LimitLoadToSessionType="Background", RunAtLoad=True, StartInterval=90, ProcessType='Background',
        StandardOutPath=root+'/logs/agent.log', StandardErrorPath=root+'/logs/agent.err'), f)
PY
plutil -lint "$plist"
launchctl bootstrap "$domain" "$plist"
echo "$domain/$label"
