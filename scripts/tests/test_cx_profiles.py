import json
import os
import pty
import select
import stat
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

BASE = '''# keep this comment
model = "vendor/one" # and this one
model_provider = "gateway"

[model_providers.gateway]
name = "Gateway"
base_url = "https://gateway.invalid/v1"
http_headers = { "x-api-key" = "hunter2" }
'''


@unittest.skipUnless(os.environ.get("CX_TEST_BINARY"), "set CX_TEST_BINARY to a cx executable")
class ProfilesTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.env = dict(os.environ, CODEX_HOME=temp.name)
        for key in ("VISUAL", "EDITOR"):
            self.env.pop(key, None)
        self.path("base").write_text(BASE)

    def path(self, name):
        return self.home / f"{name}.config.toml"

    def cx(self, *args, success=True, stderr=None, env=None):
        proc = subprocess.run([self.env["CX_TEST_BINARY"], "profiles", *args], stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, cwd=self.home, timeout=60,
                              env={**self.env, **(env or {})})
        self.assertEqual(proc.returncode == 0, success, proc.stdout + proc.stderr)
        if stderr is not None:
            self.assertIn(stderr, proc.stderr)
        return proc.stdout

    def terminal(self, *args, answers):
        """Answer each prompt in turn and return the transcript and exit code."""
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(self.home)
            os.execve(self.env["CX_TEST_BINARY"], ["cx", "profiles", *args], self.env)
        output, answers, deadline = "", list(answers), time.monotonic() + 60
        seen = 0
        while time.monotonic() < deadline:
            if select.select([fd], [], [], 0.2)[0]:
                try:
                    data = os.read(fd, 65536)
                except OSError:
                    break
                if not data:
                    break
                output += data.decode(errors="replace")
            if answers and output[seen:].endswith(": "):
                seen = len(output)
                os.write(fd, answers.pop(0).encode() + b"\n")
        else:
            os.kill(pid, 9)
        code = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
        self.assertEqual(answers, [], output)
        return output, code

    def test_scripted_lifecycle(self):
        self.cx("create", "fast", "--from", "base", "--model", "vendor/two", "--effort", "low",
                "--context-window", "1000", stderr="")
        text = self.path("fast").read_text()
        self.assertIn('# keep this comment\nmodel = "vendor/two" # and this one\n', text)
        self.assertEqual(stat.S_IMODE(self.path("fast").stat().st_mode), 0o600)
        rows = {row["name"]: row for row in json.loads(self.cx("list", "--json"))}
        self.assertEqual(sorted(rows), ["base", "fast"])
        self.assertEqual(rows["fast"]["model"], "vendor/two")
        self.assertEqual(rows["fast"]["model_reasoning_effort"], "low")

        self.cx("edit", "fast", "--set", "model_providers.gateway.stream_idle_timeout_ms=5",
                "--unset", "model_context_window", "--rename", "faster")
        self.assertFalse(self.path("fast").exists())
        config = json.loads(self.cx("show", "faster", "--json"))["config"]
        self.assertEqual(config["model_providers"]["gateway"]["stream_idle_timeout_ms"], 5)
        self.assertNotIn("model_context_window", config)
        for args in (("show", "faster"), ("show", "faster", "--json")):
            self.assertNotIn("hunter2", self.cx(*args))
        self.assertIn("hunter2", self.path("faster").read_text())

        self.cx("delete", "faster", success=False, stderr="--yes")
        self.cx("delete", "faster", "missing", "--yes", success=False, stderr="Nothing was deleted")
        self.assertTrue(self.path("faster").exists())
        self.cx("delete", "faster", "--yes")
        self.assertEqual(self.cx().split()[0], "base")

    def test_rejected_changes_leave_files_alone(self):
        self.path("other").write_text('model = "x"\n')
        for args in (
            ("create", "base", "--model", "x"),
            ("create", "new"),
            ("create", "--model", "x"),
            ("create", "../escape", "--model", "x"),
            ("create", "new", "--from", "missing"),
            ("create", "new", "--set", "model_context_window=lots"),
            ("edit", "base"),
            ("edit", "missing", "--model", "x"),
            ("edit", "base", "--unset", "model_verbosity"),
            ("edit", "base", "--set", "profile=legacy"),
            ("edit", "base", "--model", "x", "--rename", "other"),
            ("show", "missing"),
        ):
            with self.subTest(args=args):
                self.cx(*args, success=False)
                self.assertEqual(self.path("base").read_text(), BASE)
                self.assertEqual(sorted(p.name for p in self.home.glob("*.toml")),
                                 ["base.config.toml", "other.config.toml"])

    def test_broken_profile_is_listed_and_its_contents_stay_out_of_errors(self):
        self.path("broken").write_text('model = "x"\napi_key = hunter2 oops\n')
        rows = {row["name"]: row for row in json.loads(self.cx("list", "--json"))}
        self.assertIn("line 2", rows["broken"]["error"])
        self.assertNotIn("hunter2", self.cx("list"))
        self.cx("edit", "broken", "--model", "y", success=False, stderr="--editor")
        self.cx("delete", "broken", "--yes")

    def test_warnings(self):
        self.cx("create", "lost", "--model", "m", "--provider", "nowhere", stderr="nowhere is not defined")
        catalog = self.home / "models.json"
        catalog.write_text(json.dumps({"models": [{"slug": "known"}]}))
        self.cx("create", "a", "--model", "known", "--catalog", "models.json", stderr="")
        self.assertEqual(json.loads(self.cx("show", "a", "--json"))["config"]["model_catalog_json"], str(catalog))
        self.cx("edit", "a", "--model", "new", stderr="new has no entry")

    @unittest.skipIf(os.name == "nt", "uses symlinks and shell scripts")
    def test_symlinks_and_permissions_survive_edits(self):
        target = self.home / "dotfiles.toml"
        target.write_text(BASE)
        target.chmod(0o640)
        self.path("linked").symlink_to(target)
        self.cx("edit", "linked", "--model", "vendor/two")
        self.assertTrue(self.path("linked").is_symlink())
        self.assertIn("vendor/two", target.read_text())
        self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o640)

    @unittest.skipIf(os.name == "nt", "uses symlinks and shell scripts")
    def test_editor(self):
        editor = self.home / "editor.sh"
        editor.write_text('#!/bin/sh\nprintf "%s\\n" "$NEW_TEXT" > "$2"\n')
        editor.chmod(0o755)
        env = {"EDITOR": f"{editor} --wait"}
        self.cx("edit", "base", "--editor", success=False, env={**env, "NEW_TEXT": "model = ["})
        self.assertEqual(self.path("base").read_text(), BASE)
        self.cx("edit", "base", "--editor", env={**env, "NEW_TEXT": 'model = "edited"'})
        self.assertEqual(self.path("base").read_text(), 'model = "edited"\n')
        self.assertEqual(list(self.home.glob(".cx-profile-*")), [])
        self.cx("edit", "base", "--editor", success=False, stderr="EDITOR")

    @unittest.skipIf(os.name == "nt", "needs a pseudo-terminal")
    def test_interactive_menu(self):
        form = lambda *values: [*values, *[""] * (6 - len(values))]
        output, code = self.terminal(answers=[
            "show 1",
            "bogus 1",
            "edit 9",
            "copy 1", "copied", *form("vendor/copy", "", "high"),
            "edit copied", *form("", "", "-"),
            "rename copied", "renamed",
            "new", "base",
            "new", "fresh", *form("m", "openai"),
            "delete fresh", "n",
            "delete fresh", "y",
            "",
        ])
        self.assertEqual(code, 0, output)
        for expected in ("Unknown action bogus", "Unknown profile 9", "Profile base already exists",
                         "Kept profile fresh", "Deleted profile fresh"):
            self.assertIn(expected, output)
        self.assertNotIn("hunter2", output)
        self.assertEqual(self.path("base").read_text(), BASE)
        text = self.path("renamed").read_text()
        self.assertIn('model = "vendor/copy" # and this one', text)
        self.assertNotIn("model_reasoning_effort", text)
        self.assertFalse(self.path("fresh").exists())

    @unittest.skipIf(os.name == "nt", "needs a pseudo-terminal")
    def test_prompts_fill_in_missing_arguments(self):
        output, code = self.terminal("create", answers=["asked", "base", "vendor/asked", "", "", "0"])
        self.assertNotEqual(code, 0, output)
        self.assertFalse(self.path("asked").exists())
        output, code = self.terminal("create", answers=[
            "asked", "base", "vendor/asked", "", "", "2000", "", "model_verbosity=low", ""])
        self.assertEqual(code, 0, output)
        config = json.loads(self.cx("show", "asked", "--json"))["config"]
        self.assertEqual((config["model"], config["model_context_window"], config["model_verbosity"]),
                         ("vendor/asked", 2000, "low"))
        output, code = self.terminal("delete", "asked", answers=["y"])
        self.assertEqual(code, 0, output)
        self.assertFalse(self.path("asked").exists())


if __name__ == "__main__":
    unittest.main()
