"""Temporary: what keeps an update from replacing the program on the CI runner."""

import os
import shutil
import subprocess
import sys
import tempfile
import time
import winreg

import _winapi

INSTALLER = os.path.abspath(sys.argv[1])
DEFAULT = os.path.join(os.environ["ProgramW6432"], "ClawdPanel", "clawdpanel.exe")
KEY = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ClawdPanelClawd Panel"


def write_error(path):
    try:
        _winapi.CloseHandle(_winapi.CreateFile(path, _winapi.GENERIC_WRITE, 1, 0, _winapi.OPEN_EXISTING, 0, 0))
        return 0
    except OSError as e:
        return e.winerror


def icon():
    try:
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, KEY, 0, winreg.KEY_READ | winreg.KEY_WOW64_64KEY) as k:
            return winreg.QueryValueEx(k, "DisplayIcon")[0]
    except OSError as e:
        return f"none ({e.winerror})"


for i in range(8):
    look = i % 2 == 1
    base = tempfile.mkdtemp(prefix="clawd probe ")
    os.environ["USERPROFILE"] = base
    folder = os.path.join(base, "My Apps", "ClawdPanel")
    program = os.path.join(folder, "clawdpanel.exe")
    subprocess.run(f'"{INSTALLER}" /S /D={folder}', check=True, timeout=120)
    with open(program, "wb") as f:
        f.write(b"old version")
    seen = []
    if look:
        start = time.monotonic()
        while time.monotonic() - start < 3:
            error = write_error(program)
            if not seen or seen[-1][1] != error:
                seen.append((round(time.monotonic() - start, 3), error))
    registered = icon() == program
    code = subprocess.run(f'"{INSTALLER}" /S', timeout=120).returncode
    size = os.path.getsize(program)
    print(
        f"round {i}: replaced={size > 100} code={code} default={os.path.exists(DEFAULT)} "
        f"registered={registered} error_after={write_error(program)} looked={look} opens={seen}",
        flush=True,
    )
    for f in (os.path.dirname(DEFAULT), folder):
        if os.path.exists(os.path.join(f, "uninstall.exe")):
            subprocess.run(f'"{f}\\uninstall.exe" /S _?={f}', check=True, timeout=120)
            shutil.rmtree(f, ignore_errors=True)
    shutil.rmtree(base, ignore_errors=True)
