#!/bin/sh
# postinstall — runs as root after dpkg/rpm places files.
# Configures the Claude statusline for the invoking user via $SUDO_USER.

set -u

if [ -z "${SUDO_USER:-}" ] || [ "$SUDO_USER" = "root" ]; then
    echo "ClawdPanel postinstall: SUDO_USER not set; skipping statusline configuration."
    echo "  To set it by hand, see 'How live usage capture works' in the README."
    exit 0
fi

TARGET_USER="$SUDO_USER"
USER_HOME=$(getent passwd "$TARGET_USER" | cut -d: -f6)
if [ -z "$USER_HOME" ] || [ ! -d "$USER_HOME" ]; then
    echo "ClawdPanel postinstall: could not resolve home dir for $TARGET_USER; skipping."
    exit 0
fi

SETTINGS_PATH="$USER_HOME/.claude/settings.json"
PYTHON=$(command -v python3 || command -v python)
if [ -z "$PYTHON" ]; then
    echo "ClawdPanel postinstall: python not found; skipping statusline configuration."
    exit 0
fi

sudo -u "$TARGET_USER" "$PYTHON" - "$SETTINGS_PATH" <<'PYEOF'
import json, os, sys, tempfile

# A linked file is changed where it is, so the link stays.
path = os.path.realpath(sys.argv[1])

STATUSLINE_CMD = (
    "node -e \"const fs=require('fs');const p=require('path');const os=require('os');"
    "const d=fs.readFileSync(0,'utf-8');if(d){const parsed=JSON.parse(d);"
    "fs.writeFileSync(p.join(process.env.CLAUDE_CONFIG_DIR||p.join(os.homedir(),'.claude'),'rate_limits.json'),"
    "JSON.stringify({...parsed,captured_at:Date.now()}))}\""
)
# The command up to 2.2.13, which always saves to the default folder.
OLD_CMD = STATUSLINE_CMD.replace(
    "process.env.CLAUDE_CONFIG_DIR||p.join(os.homedir(),'.claude')", "os.homedir(),'.claude'")
OURS = (STATUSLINE_CMD, OLD_CMD)

os.makedirs(os.path.dirname(path), exist_ok=True)

settings = {}
if os.path.exists(path):
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = f.read().strip()
            settings = json.loads(data) if data else {}
        if not isinstance(settings, dict):
            print(f"ClawdPanel: {path} is not a JSON object; skipping.", file=sys.stderr)
            sys.exit(0)
    except (UnicodeDecodeError, json.JSONDecodeError) as e:
        print(f"ClawdPanel: {path} is not valid JSON ({e}); skipping.", file=sys.stderr)
        sys.exit(0)

before = dict(settings)

status_line = settings.get("statusLine")
if status_line is None:
    settings["statusLine"] = {"type": "command", "command": STATUSLINE_CMD}
elif not (isinstance(status_line, dict) and status_line.get("command") in OURS):
    print(f"ClawdPanel: {path} has a status line of your own; it is left as it is.")
    print("  To capture usage with it, see 'How live usage capture works' in the README.")

# Old versions wrote the command under this key, which Claude Code never read.
if settings.get("statuslineCommand") in OURS:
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
