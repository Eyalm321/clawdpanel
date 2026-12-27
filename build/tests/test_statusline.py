"""Runs the status line step of every installer on settings files in a temporary folder.

    python3 build/tests/test_statusline.py

The Linux and macOS steps are Python inside a shell script and are taken out of
it here, so nothing runs as root. The Windows step runs with Windows PowerShell,
as the installer does, or with pwsh on other systems; without either it is
skipped.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

BUILD = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WINDOWS_SCRIPT = os.path.join(BUILD, "windows", "installer", "configure-statusline.ps1")
POWERSHELL = shutil.which("powershell") or shutil.which("pwsh")

OTHER_KEYS = {
    "model": "opus",
    "note": "caf\u00e9 \u05e9\u05dc\u05d5\u05dd",
    "permissions": {"allow": ["Bash(ls:*)"], "deny": []},
}
FOREIGN = {"type": "command", "command": "my-status-line --short"}
# A status line of the user's own may well write the same file as ours.
FOREIGN_CAPTURE = {"type": "command", "command": "my-status-line --save rate_limits.json"}


def embedded_python(*script):
    with open(os.path.join(BUILD, *script), encoding="utf-8") as f:
        text = f.read()
    return text.split("<<'PYEOF'\n", 1)[1].split("\nPYEOF\n", 1)[0]


def embedded(install, uninstall):
    def command(settings, mode):
        code = embedded_python(*(install if mode == "install" else uninstall))
        return [sys.executable, "-", settings], code
    return command


def windows(settings, mode):
    return [POWERSHELL, "-NoProfile", "-ExecutionPolicy", "Bypass",
            "-File", WINDOWS_SCRIPT, mode], None


class Steps:
    """The cases; one class per system below runs them."""

    command = None

    def step(self, mode, before):
        """Runs one step on a file holding `before` (None: no file); returns (bytes after, output)."""
        with tempfile.TemporaryDirectory() as home:
            folder = os.path.join(home, ".claude")
            settings = os.path.join(folder, "settings.json")
            if before is not None:
                os.mkdir(folder)
                with open(settings, "wb") as f:
                    f.write(before)
            command, stdin = type(self).command(settings, mode)
            env = dict(os.environ, USERPROFILE=home)
            done = subprocess.run(command, input=stdin, env=env, text=True, encoding="utf-8",
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60)
            self.assertEqual(done.returncode, 0, done.stdout)
            left = os.listdir(folder) if os.path.isdir(folder) else []
            self.assertLessEqual(set(left), {"settings.json"}, "a temporary file stayed behind")
            if not os.path.exists(settings):
                return None, done.stdout
            with open(settings, "rb") as f:
                return f.read(), done.stdout

    def ours(self):
        """The status line an install sets; worked out once per system."""
        cls = type(self)
        if "own_line" not in cls.__dict__:
            after, _ = self.step("install", None)
            cls.own_line = json.loads(after)["statusLine"]
        return cls.own_line

    def old(self):
        """The one that 2.2.13 and older set."""
        ours = self.ours()
        command = ours["command"].replace(
            "process.env.CLAUDE_CONFIG_DIR||p.join(os.homedir(),'.claude')", "os.homedir(),'.claude'")
        self.assertNotEqual(command, ours["command"])
        return {**ours, "command": command}

    def assert_unchanged(self, mode, settings):
        before = settings if isinstance(settings, bytes) else json.dumps(settings).encode()
        after, output = self.step(mode, before)
        self.assertEqual(after, before)
        return output

    def test_the_command_is_the_same_on_every_system(self):
        source = embedded_python("linux", "scripts", "postinstall.sh")
        with tempfile.TemporaryDirectory() as home:
            settings = os.path.join(home, ".claude", "settings.json")
            subprocess.run([sys.executable, "-", settings], input=source, text=True, encoding="utf-8",
                           check=True, stdout=subprocess.DEVNULL)
            with open(settings, encoding="utf-8") as f:
                self.assertEqual(self.ours(), json.load(f)["statusLine"])
        with open(os.path.join(os.path.dirname(BUILD), "README.md"), encoding="utf-8") as f:
            self.assertIn(json.dumps(self.ours()["command"]), f.read())

    def test_install_adds_ours_where_there_is_none(self):
        ours = self.ours()
        self.assertEqual(ours["type"], "command")
        for before in (b"", json.dumps(OTHER_KEYS, ensure_ascii=False).encode()):
            after, _ = self.step("install", before)
            self.assertFalse(after.startswith(b"\xef\xbb\xbf"), "a byte order mark was added")
            self.assertEqual(json.loads(after), {**json.loads(before or b"{}"), "statusLine": ours})

    def test_install_leaves_the_users_own(self):
        for own in (FOREIGN, FOREIGN_CAPTURE):
            output = self.assert_unchanged("install", {**OTHER_KEYS, "statusLine": own})
            self.assertIn("status line of your own", output)

    def test_install_again_changes_nothing(self):
        for ours in (self.ours(), self.old()):
            output = self.assert_unchanged("install", {**OTHER_KEYS, "statusLine": ours})
            self.assertNotIn("your own", output)

    def test_uninstall_removes_ours(self):
        for ours in (self.ours(), self.old()):
            before = json.dumps({**OTHER_KEYS, "statusLine": ours}, ensure_ascii=False).encode()
            after, _ = self.step("uninstall", before)
            self.assertEqual(json.loads(after), OTHER_KEYS)

    def test_uninstall_leaves_the_users_own(self):
        for own in (FOREIGN, FOREIGN_CAPTURE):
            self.assert_unchanged("uninstall", {**OTHER_KEYS, "statusLine": own})

    def test_uninstall_creates_no_file(self):
        after, _ = self.step("uninstall", None)
        self.assertIsNone(after)

    def test_the_old_key_goes_only_when_it_is_ours(self):
        ours = self.ours()
        old = json.dumps({**OTHER_KEYS, "statuslineCommand": self.old()["command"]}).encode()
        after, _ = self.step("install", old)
        self.assertEqual(json.loads(after), {**OTHER_KEYS, "statusLine": ours})
        after, _ = self.step("uninstall", old)
        self.assertEqual(json.loads(after), OTHER_KEYS)
        self.assert_unchanged("uninstall", {**OTHER_KEYS, "statuslineCommand": "mine"})
        self.assert_unchanged("install", {**OTHER_KEYS, "statusLine": ours, "statuslineCommand": "mine"})

    def test_a_file_that_is_no_json_object_is_left(self):
        # The last one is Latin-1, not UTF-8.
        for text in (b"{ not json", b"[1, 2]", b'{"note": "caf\xe9"}'):
            for mode in ("install", "uninstall"):
                output = self.assert_unchanged(mode, text)
                self.assertNotIn("Traceback", output)


class Linux(Steps, unittest.TestCase):
    command = staticmethod(embedded(("linux", "scripts", "postinstall.sh"), ("linux", "scripts", "preremove.sh")))


@unittest.skipIf(os.name == "nt", "a shell script")
class LinuxUpgrade(unittest.TestCase):
    """Runs the whole remove script, with stand-ins for sudo and getent."""

    def test_only_a_removal_takes_the_status_line_away(self):
        ours = Linux().ours()
        for argument, stays in (("0", False), ("remove", False), ("1", True), ("upgrade", True)):
            with self.subTest(argument=argument), tempfile.TemporaryDirectory() as home:
                tools = os.path.join(home, "tools")
                os.mkdir(tools)
                for name, line in (("sudo", 'shift 2; exec "$@"'),
                                   ("getent", f"echo 'someone:x:1:1::{home}:/bin/sh'")):
                    with open(os.path.join(tools, name), "w") as f:
                        f.write(f"#!/bin/sh\n{line}\n")
                    os.chmod(f.name, 0o755)
                os.mkdir(os.path.join(home, ".claude"))
                settings = os.path.join(home, ".claude", "settings.json")
                with open(settings, "w") as f:
                    json.dump({**OTHER_KEYS, "statusLine": ours}, f)
                script = os.path.join(BUILD, "linux", "scripts", "preremove.sh")
                env = dict(os.environ, SUDO_USER="someone", PATH=tools + os.pathsep + os.environ["PATH"])
                subprocess.run(["sh", script, argument], env=env, check=True, stdout=subprocess.DEVNULL)
                with open(settings) as f:
                    self.assertEqual("statusLine" in json.load(f), stays)


class MacOS(Steps, unittest.TestCase):
    command = staticmethod(embedded(("darwin", "scripts", "postinstall"), ("darwin", "scripts", "preuninstall")))


@unittest.skipIf(os.name == "nt", "the shell installers")
class LinkedSettings(unittest.TestCase):
    """settings.json as a symbolic link, as people have it who keep it in a repository."""

    def test_the_link_stays_and_its_file_is_changed(self):
        for system in (Linux, MacOS):
            with self.subTest(system=system.__name__), tempfile.TemporaryDirectory() as home:
                for folder in (".claude", "dotfiles"):
                    os.mkdir(os.path.join(home, folder))
                target = os.path.join(home, "dotfiles", "claude.json")
                with open(target, "w", encoding="utf-8") as f:
                    json.dump(OTHER_KEYS, f)
                settings = os.path.join(home, ".claude", "settings.json")
                link = os.path.join("..", "dotfiles", "claude.json")
                os.symlink(link, settings)
                for mode, expected in (("install", {**OTHER_KEYS, "statusLine": Linux().ours()}),
                                       ("uninstall", OTHER_KEYS)):
                    command, code = system.command(settings, mode)
                    subprocess.run(command, input=code, text=True, encoding="utf-8",
                                   check=True, stdout=subprocess.DEVNULL)
                    self.assertEqual(os.readlink(settings), link)
                    with open(target, encoding="utf-8") as f:
                        self.assertEqual(json.load(f), expected)
                    self.assertEqual(os.listdir(os.path.dirname(target)), ["claude.json"])


@unittest.skipUnless(shutil.which("node"), "no node here")
class Command(unittest.TestCase):
    """Runs the command itself, as Claude Code does through a shell."""

    def test_it_saves_to_the_folder_of_the_session(self):
        for other in (False, True):
            with self.subTest(other=other), tempfile.TemporaryDirectory() as home:
                default, work = os.path.join(home, ".claude"), os.path.join(home, "work folder")
                os.mkdir(default)
                os.mkdir(work)
                env = {k: v for k, v in os.environ.items() if k != "CLAUDE_CONFIG_DIR"}
                env.update(HOME=home, USERPROFILE=home)
                if other:
                    env["CLAUDE_CONFIG_DIR"] = work
                subprocess.run(Linux().ours()["command"], shell=True, env=env, check=True,
                               input='{"model": {"id": "x"}}', text=True)
                used, unused = (work, default) if other else (default, work)
                self.assertEqual((os.listdir(used), os.listdir(unused)), (["rate_limits.json"], []))
                with open(os.path.join(used, "rate_limits.json")) as f:
                    saved = json.load(f)
                self.assertEqual(saved["model"], {"id": "x"})
                self.assertGreater(saved["captured_at"], 0)


@unittest.skipUnless(POWERSHELL, "no PowerShell here")
class Windows(Steps, unittest.TestCase):
    command = staticmethod(windows)


if __name__ == "__main__":
    unittest.main()
