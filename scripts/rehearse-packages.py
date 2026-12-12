#!/usr/bin/env python3
"""Build Quip's .crate archives, run their tests and install the CLI from an offline registry."""

import graphlib
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import tomllib


ROOT = Path(__file__).resolve().parents[1]
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
# Workspace-only test harnesses. They are never packaged, and a rehearsed crate
# may use them only as path-only development dependencies, which Cargo strips.
HARNESSES = {"quip-test-support", "quip-bench"}


def index_path(name):
    if len(name) < 3:
        return Path(str(len(name)), name)
    if len(name) == 3:
        return Path("3", name[0], name)
    return Path(name[:2], name[2:4], name)


def index_dependency(dep):
    item = {
        "name": dep["rename"] or dep["name"],
        "req": dep["req"],
        "features": dep["features"],
        "default_features": dep["uses_default_features"],
        "optional": dep["optional"],
        "target": dep["target"],
        "kind": dep["kind"] or "normal",
        "registry": dep["registry"],
    }
    if dep["rename"]:
        item["package"] = dep["name"]
    return item


def stage(registry, package, archive, checksum):
    name = package["name"]
    entry = {
        "name": name,
        "vers": package["version"],
        "cksum": checksum,
        "deps": [index_dependency(d) for d in package["dependencies"]],
        "features": {},
        "features2": package["features"],
        "v": 2,
        "yanked": False,
        "links": package["links"],
        "rust_version": package["rust_version"],
    }
    dest = registry / "index" / index_path(name)
    dest.parent.mkdir(parents=True, exist_ok=True)
    with dest.open("a", encoding="utf-8") as stream:
        print(json.dumps(entry), file=stream)
    shutil.copyfile(archive, registry / archive.name)


def digest(path):
    with path.open("rb") as archive:
        return hashlib.file_digest(archive, "sha256").hexdigest()


def check_lock(archive, checksums, package_name):
    with tarfile.open(archive, mode="r:gz") as bundle:
        lock = tomllib.loads(bundle.extractfile(f"{archive.stem}/Cargo.lock").read().decode())
    for dep in lock["package"]:
        if dep.get("source") is None and dep["name"] == package_name:
            continue
        key = (dep["name"], dep["version"])
        if dep.get("source") != CRATES_IO or dep.get("checksum") != checksums[key]:
            raise ValueError(f"{archive.name}: unexpected source or checksum for {key}")


def package_order_dependencies(name, package):
    """Local crates that must be staged before this one is packaged.

    Versioned development dependencies stay in the packaged manifest, so Cargo
    resolves them while packaging. A crate may use a test harness only as a
    path-only development dependency, which Cargo strips; harnesses are never
    packaged.
    """
    order = []
    for dep in package["dependencies"]:
        if not dep.get("path"):
            continue
        if dep["name"] in HARNESSES:
            kind = dep.get("kind") or "normal"
            if kind != "dev" or dep["req"] != "*":
                raise ValueError(
                    f"{name} may use the unpublished {dep['name']} only as a path-only "
                    f"development dependency, not {kind} {dep['req']}"
                )
            continue
        order.append(dep["name"])
    return order


def test_archive(archive, unpacked, cargo, env):
    """Runs the package's own tests from its archive, against the staged registry."""
    with tarfile.open(archive, mode="r:gz") as bundle:
        # The data filter exists from Python 3.12 and in later 3.11 releases.
        safe = {"filter": "data"} if hasattr(tarfile, "data_filter") else {}
        bundle.extractall(unpacked, **safe)
    manifest = unpacked / archive.name.removesuffix(".crate") / "Cargo.toml"
    subprocess.run(
        [*cargo, "test", "--manifest-path", str(manifest), "--locked", "--offline",
         "--all-features", "--no-fail-fast"],
        cwd=unpacked, env=env, check=True,
    )
    print(f"Tested {archive.name}", flush=True)


def rehearse(tmp):
    data = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--all-features", "--format-version", "1"], cwd=ROOT
    )
    packages = json.loads(data)["packages"]
    local = {
        p["name"]: p for p in packages if p["source"] is None and p["name"] not in HARNESSES
    }
    locked = tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]
    checksums = {(p["name"], p["version"]): p["checksum"] for p in locked if "checksum" in p}
    registry = tmp / "registry"
    registry.mkdir()
    for p in packages:
        if p["source"] is None:
            continue
        if p["source"] != CRATES_IO:
            raise ValueError(f"unsupported source for {p['name']}: {p['source']}")
        # Cargo's registry/cache/<registry>/<name>-<version>.crate sits beside registry/src.
        folder = Path(p["manifest_path"]).parent
        archive = folder.parents[2] / "cache" / folder.parent.name / f"{folder.name}.crate"
        checksum = checksums[(p["name"], p["version"])]
        if digest(archive) != checksum:
            raise ValueError(f"archive differs from Cargo.lock: {archive}")
        stage(registry, p, archive, checksum)

    env = {
        **os.environ,
        "CARGO_HOME": str(tmp / "cargo"),
        "CARGO_TARGET_DIR": str(tmp / "target"),
        "CARGO_INCREMENTAL": "0",
        "CARGO_PROFILE_DEV_DEBUG": "0",
    }
    cargo = [
        "cargo",
        "--config", 'source.crates-io.replace-with="rehearsal"',
        "--config", f"source.rehearsal.local-registry={json.dumps(str(registry))}",
    ]
    deps = {name: package_order_dependencies(name, p) for name, p in local.items()}
    order = list(graphlib.TopologicalSorter(deps).static_order())
    for name in order:
        p = local[name]
        subprocess.run(
            [*cargo, "package", "-p", name, "--locked", "--offline"],
            cwd=ROOT, env=env, check=True,
        )
        archive = tmp / "target" / "package" / f"{name}-{p['version']}.crate"
        check_lock(archive, checksums, name)
        checksum = digest(archive)
        stage(registry, p, archive, checksum)
        checksums[(name, p["version"])] = checksum
        print(f"Verified {archive.name} sha256 {checksum}", flush=True)

    # Test the published packages once every archive is staged, so that a
    # packaging failure shows up before the long test runs.
    unpacked = tmp / "unpacked"
    unpacked.mkdir()
    for name in order:
        if local[name]["publish"] == []:
            continue
        archive = tmp / "target" / "package" / f"{name}-{local[name]['version']}.crate"
        test_archive(archive, unpacked, cargo, env)

    cli = local["quip-cli"]
    subprocess.run(
        [*cargo, "install", "--offline", "--locked", "--debug", "--root",
         str(tmp / "installed"), "--version", "=" + cli["version"], cli["name"]],
        cwd=ROOT, env=env, check=True,
    )
    binary = tmp / "installed/bin/quip"
    version = subprocess.check_output([binary, "--version"], cwd=tmp, env=env, text=True).strip()
    # The version names the source commit. A crate from the registry has no
    # Git checkout, so it says `unknown` unless a packager names the commit
    # with QUIP_BUILD_COMMIT; a full commit ID is shortened to 12 characters.
    commit = env.get("QUIP_BUILD_COMMIT", "").strip() or "unknown"
    if len(commit) > 12 and all(c in "0123456789abcdefABCDEF" for c in commit):
        commit = commit[:12]
    if version != f"quip {cli['version']} ({commit})":
        raise ValueError(f"unexpected installed version: {version}")
    print(version, flush=True)
    state, config = tmp / "state", tmp / "config"
    paths = subprocess.check_output(
        [binary, "--state-dir", state, "--config-dir", config, "path"], cwd=tmp, env=env
    )
    if json.loads(paths) != {"state": str(state), "config": str(config)}:
        raise ValueError(f"unexpected runtime paths: {paths!r}")
    print("Verified installed CLI runtime paths", flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="quip-packages-") as directory:
        rehearse(Path(directory))
