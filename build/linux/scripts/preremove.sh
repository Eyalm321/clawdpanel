#!/bin/sh
# preremove — runs as root before files are deleted.
# Removes the statusline configuration so the user's Claude CLI doesn't keep
# trying to invoke a node command they no longer expect.

set -u

# An upgrade runs this too ("upgrade" from dpkg, 1 from rpm), and rpm runs it
# after the new version's postinstall. Only a removal ("remove", 0) goes on.
case "${1:-remove}" in
    remove|0) ;;
    *) exit 0 ;;
esac

if [ -z "${SUDO_USER:-}" ] || [ "$SUDO_USER" = "root" ]; then
    exit 0
fi

TARGET_USER="$SUDO_USER"
USER_HOME=$(getent passwd "$TARGET_USER" | cut -d: -f6)
if [ -z "$USER_HOME" ] || [ ! -d "$USER_HOME" ]; then
    exit 0
fi

SETTINGS_PATH="$USER_HOME/.claude/settings.json"
PYTHON=$(command -v python3 || command -v python)
if [ -z "$PYTHON" ] || [ ! -f "$SETTINGS_PATH" ]; then
    exit 0
fi

sudo -u "$TARGET_USER" "$PYTHON" - "$SETTINGS_PATH" <<'PYEOF'
import json, os, sys, tempfile

# A linked file is changed where it is, so the link stays.
path = os.path.realpath(sys.argv[1])

# Only this exact command is ours. Keep it in sync with the install script.
STATUSLINE_CMD = (
    "node -e \"const fs=require('fs');const p=require('path');const os=require('os');"
    "const d=fs.readFileSync(0,'utf-8');if(d){const parsed=JSON.parse(d);"
    "fs.writeFileSync(p.join(os.homedir(),'.claude','rate_limits.json'),"
    "JSON.stringify({...parsed,captured_at:Date.now()}))}\""
)

if not os.path.exists(path):
    sys.exit(0)

try:
    with open(path, "r", encoding="utf-8") as f:
        data = f.read().strip()
        settings = json.loads(data) if data else {}
    if not isinstance(settings, dict):
        sys.exit(0)
except (UnicodeDecodeError, json.JSONDecodeError):
    sys.exit(0)

before = dict(settings)

status_line = settings.get("statusLine")
if isinstance(status_line, dict) and status_line.get("command") == STATUSLINE_CMD:
    del settings["statusLine"]
if settings.get("statuslineCommand") == STATUSLINE_CMD:
    del settings["statuslineCommand"]

if settings == before:
    sys.exit(0)

tmp_fd, tmp_path = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".settings.", suffix=".tmp")
try:
    with os.fdopen(tmp_fd, "w") as f:
        json.dump(settings, f, indent=2)
    os.replace(tmp_path, path)
    print(f"ClawdPanel: settings updated ({path})")
except Exception:
    try:
        os.unlink(tmp_path)
    except OSError:
        pass
    raise
PYEOF

exit 0
