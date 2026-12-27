"""Runs the Windows installer silently, as the update button does, and checks the
folder it installs to and what it leaves there.

    python build/tests/test_installer.py bin/clawdpanel-amd64-installer.exe

Only on CI: it installs for all users.
"""

import json
import os
import shutil
import stat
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


def install(folder=None, switch=""):
    # /D= comes last and takes no quotes, also around spaces.
    subprocess.run(f'"{INSTALLER}" /S {switch}' + (f" /D={folder}" if folder else ""), check=True, timeout=120)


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


def app_list(access=0):
    """The program's entry in the list of installed apps."""
    import winreg

    key = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ClawdPanelClawd Panel"
    return winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, key, 0, winreg.KEY_READ | winreg.KEY_WOW64_64KEY | access)


def listed_version():
    import winreg

    with app_list() as key:
        return winreg.QueryValueEx(key, "DisplayVersion")[0]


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
        import winreg

        install(self.chosen)
        with app_list(winreg.KEY_WRITE) as key:
            winreg.SetValueEx(key, "DisplayVersion", 0, winreg.REG_SZ, "0.0.1")
        return self.old_program(self.chosen)

    def old_program(self, folder):
        program = os.path.join(folder, PROGRAM)
        with open(program, "wb") as f:
            f.write(b"old version")
        return program

    def test_update_goes_to_the_chosen_folder(self):
        program = self.install_old_version()
        install()
        self.assertFalse(installed(DEFAULT), "a second copy in the default folder")
        self.assertGreater(os.path.getsize(program), 100, "the program was not replaced")
        self.assertNotEqual(listed_version(), "0.0.1")

    def test_update_replaces_a_read_only_program(self):
        program = self.install_old_version()
        os.chmod(program, stat.S_IREAD)
        self.addCleanup(lambda: installed(self.chosen) and os.chmod(program, stat.S_IWRITE))
        install()
        self.assertGreater(os.path.getsize(program), 100, "the program was not replaced")

    def test_update_of_the_copy_in_the_default_folder(self):
        # Two copies, and the list of installed apps names the other one.
        other = self.install_old_version()
        os.mkdir(DEFAULT)
        self.addCleanup(shutil.rmtree, DEFAULT, ignore_errors=True)
        program = self.old_program(DEFAULT)
        install(DEFAULT, "/THISFOLDER")
        self.assertGreater(os.path.getsize(program), 100, "the program was not replaced")
        self.assertEqual(os.path.getsize(other), len(b"old version"), "the other copy was updated")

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
            with self.assertRaises(subprocess.CalledProcessError) as failed:
                install()
        finally:
            release()
        self.assertEqual(failed.exception.returncode, 2)
        self.assertEqual(os.path.getsize(program), len(b"old version"))
        self.assertEqual(listed_version(), "0.0.1", "the list of installed apps names a version that is not there")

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

    def test_uninstall_ends_the_program(self):
        install(self.chosen)
        program = os.path.join(self.chosen, PROGRAM)
        # A program that waits for as long as its input stays open.
        shutil.copyfile(os.path.join(os.environ["SystemRoot"], "System32", "cmd.exe"), program)
        with subprocess.Popen([program], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL) as running:
            try:
                uninstall_in_place(self.chosen)
                self.assertIsNotNone(running.poll(), "the program still runs")
            finally:
                running.kill()
        self.assertFalse(installed(self.chosen), "the program was not deleted")

    def test_uninstall_that_cannot_delete_the_program_leaves_all_in_place(self):
        install(self.chosen)
        release = hold(os.path.join(self.chosen, PROGRAM))
        try:
            with self.assertRaises(subprocess.CalledProcessError) as failed:
                uninstall_in_place(self.chosen)
        finally:
            release()
        self.assertEqual(failed.exception.returncode, 2)
        self.assertTrue(installed(self.chosen))
        self.assertTrue(listed_version())
        with open(self.settings, encoding="utf-8") as f:
            self.assertIn("statusLine", json.load(f))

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
