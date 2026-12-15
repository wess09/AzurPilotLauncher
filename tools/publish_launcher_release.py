"""Publish immutable, allowlisted launcher artifacts for one stable release lane."""
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

CORE = {
    "ubuntu-22.04": ("linux-x86_64", ("AzurPilot-Linux-x86_64.tar.xz",)),
    "windows-latest": ("windows-x86_64", ("AzurPilot-Windows-x86_64.tar.xz", "AzurPilot_Setup_{version}_x64.exe")),
    "windows-11-arm": ("windows-aarch64", ("AzurPilot-Windows-arm64.tar.xz", "AzurPilot_Setup_{version}_arm64.exe")),
}
MACOS = {"macos-15": ("darwin-aarch64", ("AP-macOS-arm64.tar.xz",))}
STABLE = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")


def parsed_version(tag):
    match = STABLE.fullmatch(tag.removeprefix("v"))
    return tuple(map(int, match.groups())) if match else None


def command(*args, capture=False):
    # Set GH_REPO explicitly; a checkout remote must not redirect this operation.
    env = dict(os.environ, GH_REPO=os.environ["GITHUB_REPOSITORY"])
    return subprocess.run(args, check=True, text=True, capture_output=capture, env=env).stdout


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def updater_architecture(file, platform):
    with file.open("rb") as stream:
        header = stream.read(64)
        if platform.startswith("windows-"):
            if len(header) != 64 or not header.startswith(b"MZ"):
                return False
            offset = int.from_bytes(header[60:64], "little")
            if not 64 <= offset <= 1 << 20:
                return False
            stream.seek(offset)
            pe = stream.read(6)
            machine = 0x8664 if platform == "windows-x86_64" else 0xAA64
            return pe == b"PE\x00\x00" + machine.to_bytes(2, "little")
        if platform == "linux-x86_64":
            return header.startswith(b"\x7fELF\x02\x01") and header[18:20] == b"\x3e\x00"
        return header.startswith(b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01")


def files_for(lane, tag, artifacts, output):
    platforms = CORE if lane == "core" else MACOS
    files = {}
    for job, (platform, names) in platforms.items():
        extension = ".exe" if platform.startswith("windows-") else ""
        updater = f"azurpilot-{platform}{extension}"
        items = [(f"package-{job}", n.format(version=tag), n.format(version=tag)) for n in names]
        items.append((f"launcher-updater-{job}", updater, f"azurpilot-{platform}-{tag}{extension}"))
        for directory, source, name in items:
            file = artifacts / directory / source
            if file.is_symlink() or not file.is_file() or file.stat().st_size == 0:
                raise ValueError(f"Missing, empty or non-regular artifact: {directory}/{source}")
            with file.open("rb") as stream:
                magic = stream.read(6)
            if name.endswith(".tar.xz"):
                valid = magic == b"\xfd7zXZ\x00"
            elif name.endswith(".exe"):
                valid = magic.startswith(b"MZ")
            elif platform.startswith("linux-"):
                valid = magic.startswith(b"\x7fELF")
            else:
                valid = magic[:4] in (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf")
            if not valid or (source == updater and not updater_architecture(file, platform)):
                raise ValueError(f"Unexpected artifact type or architecture: {directory}/{source}")
            files[name] = file
    output.mkdir(parents=True, exist_ok=False)
    return [Path(shutil.copyfile(src, output / name)) for name, src in files.items()]


def publish(lane, tag, files):
    releases = json.loads(command("gh", "api", f"repos/{os.environ['GITHUB_REPOSITORY']}/releases?per_page=100", capture=True))
    version = parsed_version(tag)
    newer = [x for release in releases if not release["draft"] and not release["prerelease"]
             if (x := parsed_version(release["tag_name"])) is not None and x > version]
    if newer:
        print("A newer stable release already exists; no upload or update was attempted.")
        return False
    release = next((r for r in releases if r["tag_name"] == tag), None)
    if release is None:
        if lane != "core":
            raise ValueError("Cannot publish macOS before the core release")
        # A failing upload leaves at most a draft, never an empty public release.
        command("gh", "release", "create", tag, "--verify-tag", "--draft", "--generate-notes")
        assets = {}
    else:
        if release["prerelease"] or (lane == "macos" and release["draft"]):
            raise ValueError("Expected a stable core release")
        assets = {a["name"]: a for a in release["assets"]}
    missing = []
    with tempfile.TemporaryDirectory() as scratch:
        for file in files:
            asset = assets.get(file.name)
            if asset is None:
                missing.append(file)
                continue
            actual = asset.get("digest")
            if not actual:
                command("gh", "release", "download", tag, "--pattern", file.name, "--dir", scratch)
                actual = "sha256:" + digest(Path(scratch, file.name))
            if actual != "sha256:" + digest(file):
                raise ValueError(f"Refusing to overwrite different release asset: {file.name}")
    if missing:
        command("gh", "release", "upload", tag, *map(str, missing))
    if lane == "core" and (release is None or release["draft"]):
        command("gh", "release", "edit", tag, "--draft=false")
    return True


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lane", choices=("core", "macos"))
    parser.add_argument("tag")
    parser.add_argument("artifacts", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if not STABLE.fullmatch(args.tag):
        parser.error("Expected an unprefixed stable SemVer tag, e.g. 3.1.2")
    packages = files_for(args.lane, args.tag, args.artifacts, args.output)
    published = publish(args.lane, args.tag, packages)
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        output.write(f"published={str(published).lower()}\n")
