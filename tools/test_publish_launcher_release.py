"""Offline tests for the same publish entry point used by the release jobs."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import publish_launcher_release as publisher


def updater(platform):
    data = bytearray(128)
    if platform.startswith("windows-"):
        data[:2] = b"MZ"
        data[60:64] = (64).to_bytes(4, "little")
        data[64:68] = b"PE\0\0"
        machine = 0xAA64 if platform == "windows-aarch64" else 0x8664
        data[68:70] = machine.to_bytes(2, "little")
    elif platform.startswith("linux-"):
        data[:6] = b"\x7fELF\x02\x01"
        data[18:20] = b"\x3e\0"
    else:
        data[:8] = b"\xcf\xfa\xed\xfe\x0c\0\0\x01"
    return data


class ReleaseTests(unittest.TestCase):
    tag = "3.1.7"

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.dir = Path(self.temp.name)
        self.artifacts = self.dir / "artifacts"
        self.output = self.dir / "out"
        self.writes = []
        self.releases = []
        self.addCleanup(patch.stopall)
        patch.dict(os.environ, GITHUB_REPOSITORY="wess09/AzurPilotLauncher").start()
        patch.object(publisher, "command", side_effect=self.fake_gh).start()

    def fake_gh(self, *args, capture=False):
        if args[:2] == ("gh", "api"):
            return json.dumps(self.releases)
        self.writes.append(args)
        if args[2] == "create":
            self.releases.insert(0, dict(tag_name=self.tag, prerelease=False, draft=True, assets=[]))
            self.assertIn("--verify-tag", args)
        if args[2] == "upload":
            self.assertNotIn("--clobber", args)
            release = next(r for r in self.releases if r["tag_name"] == args[3])
            for p in map(Path, args[4:]):
                self.assertNotIn(p.name, {a["name"] for a in release["assets"]})
                release["assets"].append(dict(name=p.name, digest="sha256:"+publisher.digest(p)))
        if args[2] == "edit":
            self.releases[0]["draft"] = False
        return ""

    def make_fixtures(self, platforms):
        for runner, (platform, names) in platforms.items():
            for name in names:
                file = self.artifacts / f"package-{runner}" / name.format(version=self.tag)
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(b"\xfd7zXZ\0bundle" if name.endswith(".tar.xz") else b"MZinstaller")
            ext = ".exe" if platform.startswith("windows-") else ""
            file = self.artifacts / f"launcher-updater-{runner}" / f"azurpilot-{platform}{ext}"
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(updater(platform))

    def test_core_publishes_with_no_mac_runner(self):
        self.make_fixtures(publisher.CORE)
        artifacts = publisher.files_for("core", self.tag, self.artifacts, self.output)
        self.assertTrue(publisher.publish("core", self.tag, artifacts))
        self.assertEqual([a[2] for a in self.writes], ["create", "upload", "edit"])
        self.assertNotIn("darwin", " ".join(str(f) for f in artifacts))
        self.assertEqual(len(self.releases[0]["assets"]), 8)
        self.assertFalse(self.releases[0]["draft"])
        self.writes.clear()
        self.assertTrue(publisher.publish("core", self.tag, artifacts))
        self.assertEqual(self.writes, [])

    def test_missing_windows_or_wrong_architecture_blocks_before_writes(self):
        self.make_fixtures(dict(list(publisher.CORE.items())[:2]))
        with self.assertRaisesRegex(ValueError, "Missing"):
            publisher.files_for("core", self.tag, self.artifacts, self.output)
        self.make_fixtures(publisher.CORE)
        bad = self.artifacts / "launcher-updater-windows-11-arm/azurpilot-windows-aarch64.exe"
        bad.write_bytes(updater("windows-x86_64"))
        with self.assertRaisesRegex(ValueError, "architecture"):
            publisher.files_for("core", self.tag, self.artifacts, self.output)
        self.assertEqual(self.writes, [])

    def test_no_empty_or_overwrite(self):
        self.make_fixtures(publisher.CORE)
        bad = self.artifacts / "launcher-updater-ubuntu-22.04/azurpilot-linux-x86_64"
        bad.write_bytes(b"")
        with self.assertRaisesRegex(ValueError, "empty"):
            publisher.files_for("core", self.tag, self.artifacts, self.output)
        bad.write_bytes(updater("linux-x86_64"))
        artifacts = publisher.files_for("core", self.tag, self.artifacts, self.output)
        self.releases.append(dict(tag_name=self.tag, prerelease=False, draft=False,
            assets=[dict(name=artifacts[0].name, digest="sha256:"+"0"*64)]))
        with self.assertRaisesRegex(ValueError, "Refusing to overwrite"):
            publisher.publish("core", self.tag, artifacts)
        self.assertEqual(self.writes, [])

    def test_late_mac_only_for_public_same_tag(self):
        self.make_fixtures(publisher.MACOS)
        artifacts = publisher.files_for("macos", self.tag, self.artifacts, self.output)
        with self.assertRaisesRegex(ValueError, "before the core"):
            publisher.publish("macos", self.tag, artifacts)
        self.releases.append(dict(tag_name=self.tag, prerelease=False, draft=False, assets=[]))
        self.assertTrue(publisher.publish("macos", self.tag, artifacts))
        self.assertEqual([a[2] for a in self.writes], ["upload"])
        self.assertEqual(len(self.releases[0]["assets"]), 2)
        self.writes.clear()
        self.releases.insert(0, dict(tag_name="3.1.8", prerelease=False, draft=False, assets=[]))
        self.assertFalse(publisher.publish("macos", self.tag, artifacts))
        self.assertEqual(self.writes, [])

    def test_failed_upload_does_not_publish_draft(self):
        self.make_fixtures(publisher.CORE)
        files = publisher.files_for("core", self.tag, self.artifacts, self.output)
        def fail_upload(*args, **kwargs):
            if args[:3] == ("gh", "release", "upload"):
                raise subprocess.CalledProcessError(1, args)
            return self.fake_gh(*args, **kwargs)
        with patch.object(publisher, "command", side_effect=fail_upload):
            with self.assertRaises(subprocess.CalledProcessError):
                publisher.publish("core", self.tag, files)
        self.assertTrue(self.releases[0]["draft"])
        self.assertNotIn("edit", [a[2] for a in self.writes])
