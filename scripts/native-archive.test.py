"""Exercise unsigned build recording and verification with synthetic data only."""

import json
import os
import plistlib
import runpy
import struct
import tempfile
import unittest
from pathlib import Path
from zipfile import ZipFile

script_dir = Path(__file__).resolve().parent
gate = runpy.run_path(str(script_dir / "native-archive.py"))
entitlements = script_dir.parent / "crates/monocode-gpui/macos/Entitlements.plist"
version = "1.0.24"
stem = f"Monocode-Native-{version}-unsigned"
app_zip = Path(f"{stem}.zip")
outer = Path("artifact.zip")
snapshot_tree = "2" * 40
mirror = {"sha": "3" * 40, "tree": {"sha": snapshot_tree}, "parents": []}


def save(name, contents):
    Path(name).write_text(json.dumps(contents))


class UnsignedArchiveTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(tmp.name)
        repo = {"full_name": gate["MIRROR"]}
        save(
            "run.json",
            dict(
                id=42,
                repository=repo,
                head_repository=repo,
                head_sha=mirror["sha"],
                head_branch="main",
                path=".github/workflows/macos-native.yml",
                event="workflow_dispatch",
                status="completed",
                conclusion="success",
                run_number=4,
                run_attempt=1,
            ),
        )
        save("mirror.json", mirror)
        self.ent_sha = gate["inspect_entitlements_file"](entitlements)
        self.make_app()
        self.record = gate["build_unsigned_record"](
            app_zip, version, 42, 4, 1, mirror["sha"], self.ent_sha
        )

    def make_app(self, cpu=0x0100000C, data_mode="monocode-data"):
        root = "Monocode Native.app/Contents/"
        info = dict(
            CFBundleIdentifier="dev.usemono.gpui",
            CFBundleExecutable="monocode-gpui",
            CFBundleShortVersionString=version,
            MonocodeNativeVersion=version,
            MonocodeDataMode=data_mode,
        )
        with ZipFile(app_zip, "w") as app:
            app.writestr(root + "Info.plist", plistlib.dumps(info))
            app.writestr(
                root + "MacOS/monocode-gpui",
                struct.pack("<IIII", 0xFEEDFACF, cpu, 0, 2),
            )

    def package(self):
        sums = f"{self.record['zip_sha256']}  {app_zip.name}\n"
        with ZipFile(outer, "w") as package:
            package.write(app_zip)
            package.writestr("SHA256SUMS.txt", sums)
            package.writestr("unsigned-build.json", json.dumps(self.record))
        app_zip.unlink()
        artifact = dict(
            name=stem,
            expired=False,
            workflow_run=dict(id=42, head_sha=mirror["sha"]),
            digest="sha256:" + gate["digest"](outer),
        )
        save("artifacts.json", {"artifacts": [artifact]})

    def verify(self):
        return gate["verify_unsigned_download"](snapshot_tree, version, "42", entitlements)

    def test_valid_unsigned_artifact(self):
        self.package()
        verified = self.verify()
        self.assertEqual(verified["signed"], False)
        self.assertEqual(verified["mirror_repository"], "s5s58v8nrn-rgb/workbench-build")
        self.assertEqual(verified["zip_sha256"], gate["digest"](app_zip))
        self.assertEqual(
            Path("SHA256SUMS.txt").read_text(),
            f"{verified['zip_sha256']}  {app_zip.name}\n",
        )

    def test_wrong_tree(self):
        save("mirror.json", dict(mirror, tree={"sha": "4" * 40}))
        self.package()
        with self.assertRaisesRegex(ValueError, "Snapshot tree mismatch"):
            self.verify()

    def test_non_orphan_commit(self):
        save("mirror.json", dict(mirror, parents=[{"sha": "9" * 40}]))
        self.package()
        with self.assertRaisesRegex(ValueError, "Snapshot tree mismatch"):
            self.verify()

    def test_tampered_artifact(self):
        self.package()
        outer.write_bytes(b"tampered")
        with self.assertRaisesRegex(ValueError, "Artifact digest"):
            self.verify()

    def test_wrong_architecture(self):
        self.make_app(cpu=0x01000007)
        with self.assertRaisesRegex(ValueError, "arm64"):
            gate["inspect_zip"](app_zip, version)

    def test_wrong_data_mode(self):
        self.make_app(data_mode="dev-data")
        with self.assertRaisesRegex(ValueError, "MonocodeDataMode"):
            gate["inspect_zip"](app_zip, version)

    def test_wrong_zip_digest(self):
        self.record["zip_sha256"] = "0" * 64
        self.package()
        with self.assertRaisesRegex(ValueError, "metadata mismatch"):
            self.verify()

    def test_wrong_entitlements_hash(self):
        self.record["entitlements_sha256"] = "0" * 64
        self.package()
        with self.assertRaisesRegex(ValueError, "metadata mismatch"):
            self.verify()


if __name__ == "__main__":
    unittest.main()
