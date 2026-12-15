"""Run the real journal ENOSPC scenarios in a disposable macOS HFS+ image."""

import json
import os
from pathlib import Path
import plistlib
import re
import stat
import subprocess
import sys
import tempfile
import time


HDIUTIL = "/usr/bin/hdiutil"
SIZE = 16 * 1024 * 1024
TEST = "storage::full_volume_refuses_mutations_and_fail_stops_unpersistable_fences"


def build():
    # Finish compilation before mounting anything. Run exactly that executable.
    output = subprocess.check_output([
        "cargo", "test", "--locked", "-p", "quip-cli", "--all-features",
        "--test", "failure_matrix", "--no-run", "--message-format=json-render-diagnostics",
    ])
    artifacts = [
        row["executable"] for row in map(json.loads, output.splitlines())
        if row["reason"] == "compiler-artifact"
        and row["target"]["name"] == "failure_matrix"
        and row["target"]["kind"] == ["test"] and row["executable"]
    ]
    binary, = artifacts
    return Path(binary).resolve(strict=True)


def attached(image):
    data = subprocess.check_output([HDIUTIL, "info", "-plist"], timeout=45)
    return [
        (entity.get("dev-entry"), entity.get("mount-point"))
        for disk in plistlib.loads(data)["images"]
        if disk.get("image-path") == str(image)
        for entity in disk["system-entities"]
    ]


def change(operation, check, *args):
    # Never repeat a partially successful attach or target a recycled device.
    for attempt in range(5):
        check()
        result = subprocess.run(
            [HDIUTIL, operation, *args], stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, timeout=45,
        )
        if result.returncode == 0:
            return result.stdout
        if attempt == 4 or b"busy" not in result.stderr.lower():
            raise RuntimeError(f"hdiutil {operation} failed ({result.returncode})")
        time.sleep(0.5 * 2**attempt)


def test(binary, root, device):
    environment = dict(
        os.environ, QUIP_TEST_SMALL_VOLUME=str(root),
        QUIP_TEST_REQUIRE_SMALL_VOLUME="1", QUIP_TEST_VOLUME_DEVICE=device,
        QUIP_TEST_DENY_EGRESS="1",
    )
    result = subprocess.run(
        [binary, "--format", "pretty", "--color", "never", "--exact", TEST],
        env=environment, cwd="crates/quip-cli", text=True, stdout=subprocess.PIPE,
        timeout=180,
    )
    print(result.stdout, flush=True)
    result.check_returncode()
    if result.stdout.splitlines().count(f"test {TEST} ... ok") != 1:
        raise RuntimeError("expected one full-volume test to pass")


def main():
    if not __debug__ or sys.platform != "darwin" or not os.geteuid():
        sys.exit("requires an unprivileged macOS user and Python assertions")
    os.umask(0o077)
    binary = build()
    # No recursive temporary-directory cleanup. On uncertain device ownership
    # leave the directory and the image in place for inspection.
    base = Path(tempfile.mkdtemp(prefix="qv-", dir="/private/tmp"))
    print("Private image directory", base, flush=True)
    assert base.resolve() == base and base.stat().st_uid == os.geteuid()
    assert stat.S_IMODE(base.stat().st_mode) == 0o700
    name = "quip-" + base.name
    mount = base / "m"
    mount.mkdir()
    image = base / "private.sparseimage"
    subprocess.run([
        HDIUTIL, "create", "-type", "SPARSE", "-size", "16m", "-fs", "HFS+",
        "-layout", "NONE", "-volname", name, image,
    ], check=True, timeout=45)
    original = image.stat()

    def check_image():
        assert image.resolve() == image and image.is_file()
        assert image.stat().st_uid == os.geteuid()
        assert os.path.samestat(original, image.stat())
        assert mount.resolve() == mount

    def detached():
        check_image()
        assert not attached(image) and not os.path.ismount(mount)

    reply = change(
        "attach", detached, "-nobrowse", "-noverify", "-noautoopen",
        "-owners", "on", "-mountpoint", mount, "-plist", image,
    )
    entity, = plistlib.loads(reply)["system-entities"]
    device = entity["dev-entry"]
    assert re.fullmatch(r"/dev/disk[0-9]+", device)
    assert entity["mount-point"] == str(mount)
    print("Attached", device, flush=True)

    def owned():
        check_image()
        assert attached(image) == [(device, str(mount))]
        assert os.path.ismount(mount) and mount.stat().st_dev != base.stat().st_dev
        info = plistlib.loads(subprocess.check_output(
            ["/usr/sbin/diskutil", "info", "-plist", mount], timeout=45,
        ))
        assert info["DeviceNode"] == device and info["MountPoint"] == str(mount)
        assert info["VolumeName"] == name and info["FilesystemType"] == "hfs"
        assert info["TotalSize"] == SIZE

    try:
        owned()
        root = mount / "test"
        root.mkdir()
        assert root.stat().st_dev == mount.stat().st_dev
        before = os.statvfs(root)
        assert before.f_blocks * before.f_frsize == SIZE
        print("Bytes", SIZE, "HFS+ free blocks", before.f_bavail, flush=True)
        test(binary, root, device)
        owned()
        assert os.statvfs(root).f_bavail == before.f_bavail
        root.rmdir()
    finally:
        change("detach", owned, device)
        detached()
        if mount.exists():
            mount.rmdir()
        image.unlink()
        base.rmdir()
        print("Detached and removed private image", flush=True)


if __name__ == "__main__":
    main()
