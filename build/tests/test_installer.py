"""Runs the Windows installer silently, as the update button does, and checks the
folder it installs to.

    python build/tests/test_installer.py bin/clawdpanel-amd64-installer.exe

Only on CI: it installs for all users and sets the status line of the user.
"""

import os
import shutil
import subprocess
import sys
import tempfile
import unittest

INSTALLER = os.path.abspath(sys.argv.pop(1)) if len(sys.argv) > 1 else ""
PROGRAM = "clawdpanel.exe"
DEFAULT = os.path.join(os.environ.get("ProgramW6432", ""), "ClawdPanel")


def install(folder=None):
    # /D= comes last and takes no quotes, also around spaces.
    subprocess.run(f'"{INSTALLER}" /S' + (f" /D={folder}" if folder else ""), check=True, timeout=120)


def installed(folder):
    return os.path.exists(os.path.join(folder, PROGRAM))


@unittest.skipUnless(os.name == "nt" and os.environ.get("CI"), "installs a program: only on a Windows CI runner")
class InstallFolder(unittest.TestCase):
    def setUp(self):
        self.base = tempfile.mkdtemp(prefix="clawd panel ")
        self.addCleanup(shutil.rmtree, self.base)
        self.chosen = os.path.join(self.base, "My Apps", "ClawdPanel")
        self.assertFalse(installed(DEFAULT))
        self.addCleanup(self.uninstall)

    def uninstall(self):
        # With _?= the uninstaller runs in place, so the call waits for it.
        for folder in (DEFAULT, self.chosen, os.path.join(self.base, "other")):
            if installed(folder):
                subprocess.run(f'"{folder}\\uninstall.exe" /S _?={folder}', check=True, timeout=120)
                shutil.rmtree(folder, ignore_errors=True)

    def test_first_install_goes_to_the_default_folder(self):
        install()
        self.assertTrue(installed(DEFAULT))

    def test_update_goes_to_the_chosen_folder(self):
        install(self.chosen)
        program = os.path.join(self.chosen, PROGRAM)
        with open(program, "wb") as f:
            f.write(b"old version")
        install()
        self.assertGreater(os.path.getsize(program), 100, "the program was not replaced")
        self.assertFalse(installed(DEFAULT), "a second copy in the default folder")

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


if __name__ == "__main__":
    unittest.main(verbosity=2)
