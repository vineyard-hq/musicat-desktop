"""Checks the Nix settings merge without Nix. Run it with a Python that has tomlkit:

    python3 packaging/nix/test-settings.py
"""

import importlib.util
import io
import json
import os
import re
import stat
import sys
import tempfile
import unittest
from contextlib import contextmanager, redirect_stderr
from unittest.mock import patch

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))

spec = importlib.util.spec_from_file_location("apply_settings", os.path.join(HERE, "apply-settings.py"))
apply_settings = importlib.util.module_from_spec(spec)
spec.loader.exec_module(apply_settings)

# What the app writes: its header, a commented table and a setting the configuration leaves out.
APP_FILE = """\
# Musicat keeps only the settings that differ from their defaults here.
# Delete a line to put that setting back to its default.

# How tracks play
[playback]
gapless = false # off for live albums
stream_quality = "high"

# Where lyrics come from and how they show
[lyrics]
# my favourite
karaoke = true
"""


class Merge(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.root = self.temporary.name
        self.folder = os.path.join(self.root, "config", "musicat")
        self.path = os.path.join(self.folder, "settings.toml")

    def tearDown(self):
        self.temporary.cleanup()

    def run_apply(self, generated):
        source = os.path.join(self.root, "generated.toml")
        with open(source, "w", encoding="utf-8") as file:
            file.write(generated)
        errors = io.StringIO()
        with redirect_stderr(errors):
            apply_settings.apply(source, self.folder)
        return errors.getvalue()

    def write(self, path, text):
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8", newline="") as file:
            file.write(text)

    def read(self, path):
        with open(path, encoding="utf-8", newline="") as file:
            return file.read()

    def test_a_new_file_holds_the_declared_settings(self):
        self.run_apply('[playback]\ngapless = true\n')
        self.assertEqual(self.read(self.path), "[playback]\ngapless = true\n")
        if os.name == "posix":
            self.assertEqual(stat.S_IMODE(os.stat(self.path).st_mode), 0o600)

    def test_comments_and_other_settings_stay(self):
        self.write(self.path, APP_FILE)
        self.run_apply('[playback]\ngapless = true\n\n[appearance]\ntheme = "dark"\n')
        text = self.read(self.path)
        self.assertTrue(text.startswith(APP_FILE.split("[playback]")[0]), text)
        self.assertIn("gapless = true # off for live albums\n", text)
        self.assertIn('stream_quality = "high"\n', text)
        self.assertIn("# my favourite\nkaraoke = true\n", text)
        self.assertIn('[appearance]\ntheme = "dark"\n', text)
        self.assertEqual(self.read(os.path.join(self.folder, "settings.backup.toml")), APP_FILE)

    def test_settings_already_in_place_leave_the_file_alone(self):
        self.write(self.path, APP_FILE)
        before = os.stat(self.path).st_mtime_ns
        self.run_apply('[playback]\ngapless = false\n\n[lyrics]\nkaraoke = true\n')
        self.assertEqual(self.read(self.path), APP_FILE)
        self.assertEqual(os.stat(self.path).st_mtime_ns, before)
        self.assertFalse(os.path.exists(os.path.join(self.folder, "settings.backup.toml")))

    def test_lists_and_open_tables_are_replaced_or_merged(self):
        self.write(self.path, '[keybinds]\nplay-pause = ["space"]\nnext = ["n"]\n\n[library]\nfolders = ["/a", "/b"]\n')
        self.run_apply('[keybinds]\nplay-pause = []\n\n[library]\nfolders = ["/c"]\n')
        text = self.read(self.path)
        self.assertIn("play-pause = []\n", text)
        self.assertIn('next = ["n"]\n', text)
        self.assertIn('folders = ["/c"]\n', text)

    def test_a_value_of_another_type_is_replaced(self):
        self.write(self.path, "[playback]\ngapless = 1 # mine\n\n[appearance]\nfont_size = 14\n")
        self.run_apply("[playback]\ngapless = true\n\n[appearance]\nfont_size = 14\n")
        text = self.read(self.path)
        self.assertIn("gapless = true # mine\n", text)
        self.assertIn("font_size = 14\n", text)

    def test_a_save_musicat_makes_during_the_merge_is_kept(self):
        self.write(self.path, APP_FILE)
        saved = APP_FILE.replace("karaoke = true", "karaoke = false")
        merge = apply_settings.merge
        calls = []

        def save_meanwhile(document, wanted):
            # Musicat saves after the helper has read the file and before it writes
            if not calls:
                self.write(self.path, saved)
            calls.append(None)
            merge(document, wanted)

        apply_settings.merge = save_meanwhile
        try:
            self.run_apply("[appearance]\ntheme = \"dark\"\n")
        finally:
            apply_settings.merge = merge
        text = self.read(self.path)
        self.assertEqual(len(calls), 2)
        self.assertIn("# my favourite\nkaraoke = false\n", text)
        self.assertIn('[appearance]\ntheme = "dark"\n', text)
        self.assertEqual(self.read(os.path.join(self.folder, "settings.backup.toml")), saved)

    def test_a_file_musicat_writes_before_the_first_merge_is_kept(self):
        snapshot = apply_settings.snapshot
        calls = []

        def missing_at_first(path):
            # the file did not exist when the helper looked, and Musicat wrote it right after
            if not calls:
                calls.append(None)
                self.write(self.path, APP_FILE)
                return None
            return snapshot(path)

        apply_settings.snapshot = missing_at_first
        try:
            self.run_apply("[appearance]\ntheme = \"dark\"\n")
        finally:
            apply_settings.snapshot = snapshot
        text = self.read(self.path)
        self.assertIn("gapless = false # off for live albums\n", text)
        self.assertIn('[appearance]\ntheme = "dark"\n', text)

    def test_a_table_added_inside_an_inline_table_stays_inline(self):
        self.write(self.path, 'appearance = { theme = "dark" } # mine\n')
        self.run_apply('[appearance.theme_overrides]\nbackground = "#000000"\n\n[appearance]\nicons = ["a", "b"]\n')
        text = self.read(self.path)
        self.assertEqual(
            apply_settings.tomllib.loads(text),
            {"appearance": {"theme": "dark", "theme_overrides": {"background": "#000000"}, "icons": ["a", "b"]}},
        )
        self.assertIn("# mine", text)
        self.assertNotIn("[appearance", text)

    def test_a_named_instance_leaves_the_own_settings_alone(self):
        self.write(self.path, APP_FILE)
        source = os.path.join(self.root, "generated.toml")
        self.write(source, '[playback]\ngapless = true\n')
        errors = io.StringIO()
        environment = dict(os.environ)
        try:
            os.environ["XDG_CONFIG_HOME"] = os.path.join(self.root, "config")
            os.environ["MUSICAT_INSTANCE"] = "review"
            sys.argv = ["musicat-apply-settings", source]
            with redirect_stderr(errors):
                apply_settings.main()
            self.assertEqual(self.read(self.path), APP_FILE)
            self.assertIn("review", errors.getvalue())
            os.environ["MUSICAT_INSTANCE"] = "default"
            with redirect_stderr(errors):
                apply_settings.main()
            self.assertIn("gapless = true", self.read(self.path))
        finally:
            os.environ.clear()
            os.environ.update(environment)

    def test_a_table_set_empty_on_purpose_is_written(self):
        self.write(self.path, APP_FILE)
        self.run_apply("[panels]\n")
        self.assertIn("[panels]", self.read(self.path))

    def link(self, target, path):
        try:
            os.symlink(target, path)
        except (NotImplementedError, PermissionError):
            self.skipTest("needs symlinks")

    def test_a_dangling_legacy_link_does_not_suppress_import(self):
        os.makedirs(self.folder)
        self.link("missing", os.path.join(self.folder, "settings.json"))
        self.run_apply('[playback]\ngapless = true\n')
        self.assertFalse(os.path.exists(self.path))

    def test_a_redirected_profile_does_not_receive_another_profiles_settings(self):
        original = os.path.join(self.root, "original")
        other = os.path.join(self.root, "other")
        self.write(original, APP_FILE)
        self.write(other, '[playback]\ngapless = false # other\n')
        os.makedirs(self.folder)
        self.link(original, self.path)
        replace = os.replace

        def redirect_before_write(source, target):
            if target == original:
                os.unlink(self.path)
                self.link(other, self.path)
            replace(source, target)

        with patch.object(os, "replace", redirect_before_write):
            self.run_apply('[playback]\ngapless = true\n')
        self.assertEqual(self.read(other), '[playback]\ngapless = false # other\n')
        self.assertEqual(self.read(os.path.join(self.folder, apply_settings.BACKUP)), APP_FILE)

    def test_a_redirect_during_staging_leaves_the_recovery_copy_alone(self):
        original = os.path.join(self.root, "original")
        other = os.path.join(self.root, "other")
        backup = os.path.join(self.folder, apply_settings.BACKUP)
        self.write(backup, "# previous backup\n")
        self.write(original, APP_FILE)
        self.write(other, '[playback]\ngapless = true\n')
        self.link(original, self.path)
        staged = apply_settings.staged

        @contextmanager
        def redirect(target, text):
            with staged(target, text) as temporary:
                if target == backup:
                    os.unlink(self.path)
                    self.link(other, self.path)
                yield temporary

        with patch.object(apply_settings, "staged", redirect):
            self.run_apply('[playback]\ngapless = true\n')
        self.assertEqual(self.read(backup), "# previous backup\n")
        self.assertEqual(self.read(original), APP_FILE)
        self.assertEqual(self.read(other), '[playback]\ngapless = true\n')

    def test_a_hard_linked_backup_keeps_the_old_bytes(self):
        self.write(self.path, APP_FILE)
        backup = os.path.join(self.folder, apply_settings.BACKUP)
        os.link(self.path, backup)
        self.run_apply('[playback]\ngapless = true\n')
        self.assertEqual(self.read(backup), APP_FILE)
        self.assertIn("gapless = true", self.read(self.path))
        self.assertFalse(os.path.samefile(self.path, backup))

    @unittest.skipUnless(os.name == "posix", "needs flock")
    def test_the_merge_holds_the_directory_lock_through_both_replacements(self):
        import fcntl

        self.write(self.path, APP_FILE)
        replace = os.replace
        writes = []
        descriptor = os.open(self.folder, os.O_RDONLY | os.O_DIRECTORY)

        def check_lock(source, target):
            with self.assertRaises(BlockingIOError):
                fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
            writes.append(target)
            replace(source, target)

        try:
            with patch.object(os, "replace", check_lock):
                self.run_apply('[playback]\ngapless = true\n')
            self.assertEqual(len(writes), 2)
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
        finally:
            os.close(descriptor)

    def test_a_backup_linked_to_the_live_profile_refuses_the_merge(self):
        self.write(self.path, APP_FILE)
        self.link(self.path, os.path.join(self.folder, apply_settings.BACKUP))
        with self.assertRaisesRegex(ValueError, "same file"):
            self.run_apply('[playback]\ngapless = true\n')
        self.assertEqual(self.read(self.path), APP_FILE)

    def test_a_legacy_json_is_left_for_the_app_to_move(self):
        legacy = os.path.join(self.folder, "settings.json")
        self.write(legacy, '{"gapless": false}')
        errors = self.run_apply('[playback]\ngapless = true\n')
        self.assertFalse(os.path.exists(self.path))
        self.assertEqual(self.read(legacy), '{"gapless": false}')
        self.assertIn("has not moved over", errors)

    def test_a_legacy_json_beside_a_toml_is_ignored(self):
        self.write(self.path, APP_FILE)
        self.write(os.path.join(self.folder, "settings.json"), '{"gapless": false}')
        self.run_apply('[playback]\ngapless = true\n')
        self.assertIn("gapless = true", self.read(self.path))

    def test_invalid_toml_is_left_alone(self):
        broken = "[playback\ngapless = \n"
        self.write(self.path, broken)
        errors = self.run_apply('[playback]\ngapless = true\n')
        self.assertEqual(self.read(self.path), broken)
        self.assertIn("is not valid TOML", errors)

    def test_crlf_and_a_byte_order_mark_survive_an_unchanged_merge(self):
        text = "\ufeff[playback]\r\ngapless = true\r\n"
        self.write(self.path, text)
        self.run_apply('[playback]\ngapless = true\n')
        self.assertEqual(self.read(self.path), text)

    @unittest.skipUnless(hasattr(os, "symlink") and os.name == "posix", "needs symlinks")
    def test_a_linked_file_is_merged_where_it_points(self):
        target = os.path.join(self.root, "dotfiles", "settings.toml")
        self.write(target, APP_FILE)
        os.makedirs(self.folder)
        os.symlink(target, self.path)
        self.run_apply('[playback]\ngapless = true\n')
        self.assertTrue(os.path.islink(self.path))
        self.assertIn("gapless = true # off for live albums", self.read(target))

    @unittest.skipUnless(os.name == "posix" and os.geteuid() != 0, "needs a non-root unix user")
    def test_a_read_only_file_is_kept(self):
        self.write(self.path, APP_FILE)
        os.chmod(self.path, 0o400)
        errors = io.StringIO()
        source = os.path.join(self.root, "generated.toml")
        self.write(source, '[playback]\ngapless = true\n')
        environment = {"MUSICAT_INSTANCE": "default", "XDG_CONFIG_HOME": os.path.join(self.root, "config")}
        with patch.dict(os.environ, environment), patch.object(sys, "argv", ["musicat-apply-settings", source]):
            with redirect_stderr(errors):
                apply_settings.main()
        self.assertEqual(self.read(self.path), APP_FILE)
        self.assertIn("could not be merged", errors.getvalue())


class Keys(unittest.TestCase):
    def test_the_key_map_matches_the_app(self):
        with open(os.path.join(ROOT, "crates", "state", "src", "settings", "file.rs"), encoding="utf-8") as file:
            source = file.read()
        body = source.split("const PLACES: &[(&str, &str)] = &[", 1)[1].split("\n];", 1)[0]
        places = dict(re.findall(r'\(\s*"([^"]+)",\s*"([^"]+)",?\s*\)', body))
        with open(os.path.join(HERE, "legacy-keys.json"), encoding="utf-8") as file:
            moved = json.load(file)
        self.assertEqual(moved, places)
        self.assertEqual(len(places), len(re.findall(r'\(\s*"', body)))


if __name__ == "__main__":
    unittest.main()
