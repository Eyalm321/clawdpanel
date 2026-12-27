"""Runs the Windows installer silently, as the update button does, and checks the
folder it installs to and what it leaves there.

    python build/tests/test_installer.py bin/clawdpanel-amd64-installer.exe

Only on CI: it installs for all users.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import unittest.mock

INSTALLER = os.path.abspath(sys.argv.pop(1)) if len(sys.argv) > 1 else ""
PROGRAM = "clawdpanel.exe"
DEFAULT = os.path.join(os.environ.get("ProgramW6432", ""), "ClawdPanel")


def install(folder=None):
    # /D= comes last and takes no quotes, also around spaces.
    subprocess.run(f'"{INSTALLER}" /S' + (f" /D={folder}" if folder else ""), check=True, timeout=120)


def uninstall_in_place(folder):
    # With _?= the uninstaller runs in place, so the call waits for it. It cannot
    # delete itself then and stays behind.
    subprocess.run(f'"{folder}\\uninstall.exe" /S _?={folder}', check=True, timeout=120)


def hold(path):
    """Opens the file so that nobody can write it, as Windows does with a running
    program or a virus scanner with the file it reads. Returns what lets it go."""
    import _winapi

    share_read = 1
    handle = _winapi.CreateFile(path, _winapi.GENERIC_READ, share_read, 0, _winapi.OPEN_EXISTING, 0, 0)
    return lambda: _winapi.CloseHandle(handle)


def installed(folder):
    return os.path.exists(os.path.join(folder, PROGRAM))


@unittest.skipUnless(os.name == "nt" and os.environ.get("CI"), "installs a program: only on a Windows CI runner")
class InstallFolder(unittest.TestCase):
    def setUp(self):
        self.base = tempfile.mkdtemp(prefix="clawd panel ")
        self.addCleanup(shutil.rmtree, self.base)
        self.chosen = os.path.join(self.base, "My Apps", "ClawdPanel")
        self.assertFalse(installed(DEFAULT))
        # The status line step works on the settings file in this folder.
        home = os.path.join(self.base, "home")
        os.mkdir(home)
        self.settings = os.path.join(home, ".claude", "settings.json")
        profile = unittest.mock.patch.dict(os.environ, USERPROFILE=home)
        profile.start()
        self.addCleanup(profile.stop)
        self.addCleanup(self.uninstall)

    def uninstall(self):
        for folder in (DEFAULT, self.chosen, os.path.join(self.base, "other")):
            if installed(folder):
                uninstall_in_place(folder)
                shutil.rmtree(folder, ignore_errors=True)

    def test_first_install_goes_to_the_default_folder(self):
        install()
        self.assertTrue(installed(DEFAULT))

    def install_old_version(self):
        install(self.chosen)
        program = os.path.join(self.chosen, PROGRAM)
        with open(program, "wb") as f:
            f.write(b"old version")
        return program

    def test_update_goes_to_the_chosen_folder(self):
        program = self.install_old_version()
        install()
        self.assertFalse(installed(DEFAULT), "a second copy in the default folder")
        self.assertGreater(os.path.getsize(program), 100, "the program was not replaced")

    def test_update_waits_for_a_program_in_use(self):
        program = self.install_old_version()
        release = threading.Timer(3, hold(program))
        release.start()
        self.addCleanup(release.join)
        install()
        self.assertGreater(os.path.getsize(program), 100, "the program was not replaced")

    def test_update_fails_when_the_program_stays_in_use(self):
        program = self.install_old_version()
        release = hold(program)
        try:
            with self.assertRaises(subprocess.CalledProcessError):
                install()
        finally:
            release()
        self.assertEqual(os.path.getsize(program), len(b"old version"))

    def test_a_named_folder_wins(self):
        install(self.chosen)
        other = os.path.join(self.base, "other")
        install(other)
        self.assertTrue(installed(other))

    def test_a_folder_without_the_program_is_not_used(self):
        install(self.chosen)
        shutil.rmtree(self.chosen)
        install()
        self.assertTrue(installed(DEFAULT))
        self.assertFalse(os.path.exists(self.chosen))

    def test_only_the_program_and_the_uninstaller_are_in_the_folder(self):
        os.makedirs(self.chosen)
        # Older versions kept the status line script beside the program.
        with open(os.path.join(self.chosen, "configure-statusline.ps1"), "w"):
            pass
        install(self.chosen)
        self.assertEqual(set(os.listdir(self.chosen)), {PROGRAM, "uninstall.exe"})

    def test_sets_the_status_line_and_removes_it_again(self):
        def status_line():
            with open(self.settings, encoding="utf-8") as f:
                return json.load(f).get("statusLine")

        install(self.chosen)
        self.assertIn("rate_limits.json", status_line()["command"])
        uninstall_in_place(self.chosen)
        self.assertIsNone(status_line())

    def test_uninstall_leaves_files_it_did_not_install(self):
        install(self.chosen)
        os.mkdir(os.path.join(self.chosen, "photos"))
        for name in ("notes.txt", os.path.join("photos", "cat.jpg")):
            with open(os.path.join(self.chosen, name), "w"):
                pass
        uninstall_in_place(self.chosen)
        self.assertEqual(set(os.listdir(self.chosen)), {"notes.txt", "photos", "uninstall.exe"})
        self.assertEqual(os.listdir(os.path.join(self.chosen, "photos")), ["cat.jpg"])

    def test_uninstall_removes_its_own_folder(self):
        install(self.chosen)
        # As Windows starts it: from the folder itself, and the call returns early.
        subprocess.run(f'"{self.chosen}\\uninstall.exe" /S', cwd=self.chosen, check=True, timeout=120)
        end = time.monotonic() + 60
        while os.path.exists(self.chosen) and time.monotonic() < end:
            time.sleep(0.2)
        self.assertFalse(os.path.exists(self.chosen))


if __name__ == "__main__":
    unittest.main(verbosity=2)
