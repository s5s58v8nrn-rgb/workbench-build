"""Validate unsigned and signed Monocode Native ZIPs without executing binaries."""

import hashlib
import json
import plistlib
import re
import shutil
import struct
import sys
from pathlib import Path
from zipfile import ZipFile

MIRROR = "s5s58v8nrn-rgb/workbench-build"
DEFAULT_SHA1 = "054c112262e5abd0f2584ded24ed169e336d6d5f"
DEFAULT_SHA256 = "6552AD125961257C014ABF89B386F5F1C5BC1013A83F23C2C52317BB0CC07047"
BUNDLE = "dev.usemono.gpui"
DATA_MODE = "monocode-data"
AUDITED_ENTITLEMENTS = {
    "com.apple.security.cs.allow-jit": True,
    "com.apple.security.cs.allow-unsigned-executable-memory": True,
    "com.apple.security.automation.apple-events": True,
    "com.apple.security.device.audio-input": True,
    "com.apple.security.device.camera": True,
    "com.apple.security.cs.disable-library-validation": True,
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def digest(path):
    return sha256_bytes(Path(path).read_bytes())


def inspect_entitlements_file(path):
    raw = Path(path).read_bytes()
    parsed = plistlib.loads(raw)
    require(parsed == AUDITED_ENTITLEMENTS, "Entitlements policy differs from audited set")
    return sha256_bytes(raw)


def inspect_zip(path, version):
    root = "Monocode Native.app/Contents/"
    with ZipFile(path) as app:
        names = app.namelist()
        require(len(names) == len(set(names)) and not app.testzip(), "Invalid app ZIP")
        info_bytes = app.read(root + "Info.plist")
        info = plistlib.loads(info_bytes)
        require(info.get("CFBundleIdentifier") == BUNDLE, "Unexpected bundle ID")
        require(
            info.get("CFBundleShortVersionString") == version == info.get("MonocodeNativeVersion"),
            "Unexpected version",
        )
        require(info.get("CFBundleExecutable") == "monocode-gpui", "Unexpected executable")
        require(info.get("MonocodeDataMode") == DATA_MODE, "Unexpected MonocodeDataMode")
        with app.open(root + "MacOS/monocode-gpui") as binary:
            header = binary.read(16)
            require(len(header) == 16, "Truncated Mach-O binary")
            # Thin 64-bit little-endian Mach-O, CPU_TYPE_ARM64, MH_EXECUTE.
            magic, cpu, _, kind = struct.unpack("<IIII", header)
            require((magic, cpu, kind) == (0xFEEDFACF, 0x0100000C, 2), "Expected arm64")
            hasher = hashlib.sha256(header)
            while True:
                chunk = binary.read(1024 * 1024)
                if not chunk:
                    break
                hasher.update(chunk)
        return {
            "binary_sha256": hasher.hexdigest(),
            "info_plist_sha256": sha256_bytes(info_bytes),
        }


def build_unsigned_record(path, version, run_id, number, attempt, commit, entitlements_sha256):
    require(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version), "Invalid version")
    require(re.fullmatch(r"[0-9a-f]{40}", commit), "Invalid commit SHA")
    inspected = inspect_zip(path, version)
    return dict(
        schema="monocode-native-unsigned-v1",
        signed=False,
        signing_status="unsigned-not-for-direct-install",
        version=version,
        mirror_repository=MIRROR,
        mirror_run_id=int(run_id),
        run_number=int(number),
        run_attempt=int(attempt),
        mirror_sha=commit,
        zip=Path(path).name,
        zip_sha256=digest(path),
        binary_sha256=inspected["binary_sha256"],
        info_plist_sha256=inspected["info_plist_sha256"],
        entitlements_sha256=entitlements_sha256,
        bundle_id=BUNDLE,
        data_mode=DATA_MODE,
        architecture="arm64",
    )


def build_signed_record(
    path,
    version,
    run_id,
    number,
    attempt,
    commit,
    cert_sha1=DEFAULT_SHA1,
    cert_sha256=DEFAULT_SHA256,
):
    require(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version), "Invalid version")
    require(re.fullmatch(r"[0-9a-f]{40}", cert_sha1), "Invalid certificate SHA-1")
    require(re.fullmatch(r"[0-9A-F]{64}", cert_sha256), "Invalid certificate SHA-256")
    inspected = inspect_zip(path, version)
    return dict(
        schema="monocode-native-signed-v1",
        signed=True,
        version=version,
        mirror_repository=MIRROR,
        mirror_run_id=int(run_id),
        run_number=int(number),
        run_attempt=int(attempt),
        mirror_sha=commit,
        zip=Path(path).name,
        zip_sha256=digest(path),
        binary_sha256=inspected["binary_sha256"],
        info_plist_sha256=inspected["info_plist_sha256"],
        certificate_sha1=cert_sha1,
        certificate_sha256=cert_sha256,
        bundle_id=BUNDLE,
        data_mode=DATA_MODE,
        architecture="arm64",
    )


def verify_unsigned_download(expected_snapshot_tree, version, run_id, entitlements_path):
    require(re.fullmatch(r"[0-9a-f]{40}", expected_snapshot_tree), "Invalid snapshot tree SHA")
    require(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version), "Invalid version")
    require(re.fullmatch(r"[1-9][0-9]*", str(run_id)), "Invalid run ID")
    entitlements_sha256 = inspect_entitlements_file(entitlements_path)

    run = json.loads(Path("run.json").read_text())
    require(
        run["id"] == int(run_id)
        and run["repository"]["full_name"] == MIRROR
        and run["head_repository"]["full_name"] == MIRROR
        and run["path"] == ".github/workflows/macos-native.yml"
        and run["event"] == "workflow_dispatch"
        and run["head_branch"] == "main"
        and run["status"] == "completed"
        and run["conclusion"] == "success",
        "Unexpected mirror run",
    )
    mirror = json.loads(Path("mirror.json").read_text())
    require(
        mirror["sha"] == run["head_sha"]
        and not mirror["parents"]
        and mirror["tree"]["sha"] == expected_snapshot_tree,
        "Snapshot tree mismatch",
    )

    stem = f"Monocode-Native-{version}-unsigned"
    artifacts = json.loads(Path("artifacts.json").read_text())["artifacts"]
    matched = [a for a in artifacts if a["name"] == stem and not a["expired"]]
    require(len(matched) == 1, "Expected exactly one active unsigned artifact")
    artifact = matched[0]
    require(
        artifact["workflow_run"]["id"] == run["id"]
        and artifact["workflow_run"]["head_sha"] == mirror["sha"],
        "Wrong artifact workflow run",
    )

    outer = Path("artifact.zip")
    if artifact.get("digest"):
        require(artifact["digest"] == "sha256:" + digest(outer), "Artifact digest mismatch")

    zip_name = f"{stem}.zip"
    zip_path = Path(zip_name)
    with ZipFile(outer) as package:
        require(
            sorted(package.namelist()) == sorted([zip_name, "SHA256SUMS.txt", "unsigned-build.json"]),
            "Unexpected artifact contents",
        )
        with package.open(zip_name) as src, zip_path.open("xb") as dst:
            shutil.copyfileobj(src, dst)
        sums_text = package.read("SHA256SUMS.txt").decode("utf-8")
        unsigned_meta = json.loads(package.read("unsigned-build.json").decode("utf-8"))

    recomputed = build_unsigned_record(
        zip_path,
        version,
        run_id,
        run["run_number"],
        run["run_attempt"],
        mirror["sha"],
        entitlements_sha256,
    )
    require(recomputed == unsigned_meta, "Unsigned ZIP or build metadata mismatch")
    expected_sums = f"{recomputed['zip_sha256']}  {zip_name}\n"
    require(sums_text == expected_sums, "SHA256SUMS.txt mismatch")
    Path("SHA256SUMS.txt").write_text(expected_sums)
    Path("unsigned-build.json").write_text(json.dumps(recomputed, indent=2) + "\n")
    return recomputed


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("Expected record-unsigned or verify-unsigned")
    cmd = sys.argv[1]
    if cmd == "record-unsigned":
        zip_arg, ver, run_id, number, attempt, commit, ent_path = sys.argv[2:9]
        ent_sha = inspect_entitlements_file(ent_path)
        record = build_unsigned_record(Path(zip_arg), ver, run_id, number, attempt, commit, ent_sha)
        Path("unsigned-build.json").write_text(json.dumps(record, indent=2) + "\n")
        Path("SHA256SUMS.txt").write_text(f"{record['zip_sha256']}  {record['zip']}\n")
        print(record["zip_sha256"])
    elif cmd == "verify-unsigned":
        expected_tree, ver, run_id, ent_path = sys.argv[2:6]
        record = verify_unsigned_download(expected_tree, ver, run_id, ent_path)
        print(record["zip_sha256"])
    else:
        sys.exit(f"Unsupported command: {cmd}")
