#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 MoleSignal Authors
"""molesignal-node-agent in the MoleSignal release.

    node_agent.py pin [--github-output]
        Reads and checks .github/release/node-agent.toml. With --github-output it also
        appends `repository`, `ref` and `control_protocol` to $GITHUB_OUTPUT.
    node_agent.py contract <agent-source>
        Checks that a checkout of the agent carries what the release build relies on,
        before spending a build on it.
    node_agent.py collect --tag v26.5.0.0 --arch x86_64 --raw <dir> --out <dir>
        Checks what the agent Dockerfile's `artifact` stage wrote for one architecture
        and puts the archive and its SBOM into <out> under their release names.

The release passes the product version to the agent build as PRODUCT_VERSION; the agent
names its archive, BUILDINFO, SBOM and `version` output after it. .github/release/README.md
describes the whole contract.
"""

import argparse
import json
import os
import re
import shutil
import sys
import tarfile
import tomllib
from pathlib import Path

import assets

ROOT = Path(__file__).resolve().parents[2]
PIN = ROOT / ".github/release/node-agent.toml"
BINARY = "molesignal-node-agent"

# Files every Node Agent archive carries, relative to its top directory.
ARCHIVE_MEMBERS = (
    f"bin/{BINARY}",
    "BUILDINFO",
    "LICENSE",
    "THIRD_PARTY_NOTICES",
    "bpf-provenance.json",
    "sbom.cdx.json",
    "deploy/systemd/molesignal-node-agent.service",
    "deploy/kubernetes/node-agent.yaml",
)


def read_pin(path: Path = PIN) -> dict[str, str]:
    with path.open("rb") as f:
        pin = tomllib.load(f)

    problems = []
    if not re.fullmatch(r"[\w.-]+/[\w.-]+", str(pin.get("repository", ""))):
        problems.append("repository must be owner/name")
    if not re.fullmatch(r"[0-9a-f]{40}", str(pin.get("ref", ""))):
        problems.append("ref must be a full 40-character commit SHA")
    if not re.fullmatch(r"\d+\.\d+", str(pin.get("control_protocol", ""))):
        problems.append("control_protocol must be <major>.<minor>")
    if problems:
        raise SystemExit(f"{path}: " + "; ".join(problems))
    return {key: str(pin[key]) for key in ("repository", "ref", "control_protocol")}


def _read(source: Path, relative: str) -> str:
    path = source / relative
    return path.read_text(errors="replace") if path.is_file() else ""


def _version_in_rust(source: Path) -> bool:
    """Some workspace source reads PRODUCT_VERSION at compile time."""
    files = (f for top in ("bin", "crates") for f in (source / top).rglob("*.rs") if "target" not in f.parts)
    return any('option_env!("PRODUCT_VERSION")' in f.read_text(errors="replace") for f in files)


def contract(source: Path) -> list[tuple[str, bool]]:
    """Each requirement of the release build, and whether the checkout meets it."""
    dockerfile = _read(source, "deploy/docker/Dockerfile")
    build_release = _read(source, "scripts/release/build-release.sh")
    sbom = _read(source, "scripts/release/sbom.py")
    return [
        (
            "deploy/docker/Dockerfile has the `artifact` and `runtime` stages",
            bool(re.search(r"(?im)^FROM .* AS artifact\s*$", dockerfile))
            and bool(re.search(r"(?im)^FROM .* AS runtime\s*$", dockerfile)),
        ),
        (
            "deploy/docker/Dockerfile passes ARG PRODUCT_VERSION into the build stage",
            bool(re.search(r"(?m)^ARG PRODUCT_VERSION\b", dockerfile)),
        ),
        (
            "build-release.sh takes its version from PRODUCT_VERSION when set",
            "PRODUCT_VERSION" in build_release,
        ),
        (
            "build-release.sh names archives molesignal-node-agent-v<version>-<arch>-linux",
            bool(re.search(r"molesignal-node-agent-v\$\{?VERSION\}?-\$\{?ARCH\}?-linux", build_release)),
        ),
        (
            "build-release.sh writes `version:` into BUILDINFO",
            bool(re.search(r"echo \"version: ", build_release)),
        ),
        ("sbom.py versions the SBOM after PRODUCT_VERSION", "PRODUCT_VERSION" in sbom),
        ("the node-agent binary reports PRODUCT_VERSION", _version_in_rust(source)),
        ("LICENSE is present", (source / "LICENSE").is_file()),
    ]


def _buildinfo(text: str) -> dict[str, str]:
    pairs = (line.partition(":") for line in text.splitlines() if ":" in line)
    return {key.strip(): value.strip() for key, _, value in pairs}


def collect(tag: str, arch: str, raw: Path, out: Path) -> list[str]:
    version = assets.version_of(tag)
    stem = assets.node_agent_stem(tag, arch)
    archive_name = assets.node_agent_archive(tag, arch)
    found = sorted(p.name for p in raw.iterdir())
    if found != sorted([archive_name, assets.CHECKSUMS]):
        return [f"expected {archive_name} and {assets.CHECKSUMS} in {raw}, found: {', '.join(found) or 'nothing'}"]

    problems = assets.check_sums(raw, raw / assets.CHECKSUMS)
    if archive_name not in assets.read_sums(raw / assets.CHECKSUMS):
        problems.append(f"{assets.CHECKSUMS} does not list {archive_name}")

    with tarfile.open(raw / archive_name) as tar:
        members = {m.name: m for m in tar.getmembers()}
        outside = [name for name in members if name != stem and not name.startswith(stem + "/")]
        problems += [f"{name}: outside {stem}/" for name in outside]
        problems += [f"{stem}/{name}: missing" for name in ARCHIVE_MEMBERS if f"{stem}/{name}" not in members]
        if problems:
            return problems

        binary = members[f"{stem}/bin/{BINARY}"]
        if not binary.isfile() or not binary.mode & 0o111:
            problems.append(f"bin/{BINARY} is not an executable file")

        buildinfo = _buildinfo(tar.extractfile(f"{stem}/BUILDINFO").read().decode())
        if buildinfo.get("version") != version:
            problems.append(f"BUILDINFO version is {buildinfo.get('version')!r}, expected {version!r}")

        sbom_bytes = tar.extractfile(f"{stem}/sbom.cdx.json").read()

    try:
        sbom = json.loads(sbom_bytes)
    except json.JSONDecodeError as error:
        return problems + [f"sbom.cdx.json is not JSON: {error}"]
    if sbom.get("bomFormat") != "CycloneDX":
        problems.append("sbom.cdx.json is not a CycloneDX document")
    component_version = sbom.get("metadata", {}).get("component", {}).get("version")
    if component_version != version:
        problems.append(f"SBOM component version is {component_version!r}, expected {version!r}")
    if problems:
        return problems

    out.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(raw / archive_name, out / archive_name)
    (out / assets.node_agent_sbom(tag, arch)).write_bytes(sbom_bytes)
    return []


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    pin = sub.add_parser("pin")
    pin.add_argument("--github-output", action="store_true")
    check = sub.add_parser("contract")
    check.add_argument("source", type=Path)
    gather = sub.add_parser("collect")
    gather.add_argument("--tag", required=True)
    gather.add_argument("--arch", required=True, choices=assets.ARCHES)
    gather.add_argument("--raw", required=True, type=Path)
    gather.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()

    if args.command == "pin":
        values = read_pin()
        lines = [f"{key}={value}" for key, value in values.items()]
        print("\n".join(lines))
        if args.github_output:
            with open(os.environ["GITHUB_OUTPUT"], "a") as f:
                f.write("\n".join(lines) + "\n")
        return 0

    if args.command == "contract":
        results = contract(args.source)
        for requirement, met in results:
            print(f"{'ok     ' if met else 'MISSING'}  {requirement}")
        unmet = sum(not met for _, met in results)
        if unmet:
            print(f"error: {args.source} misses {unmet} of {len(results)} release requirements")
        return 1 if unmet else 0

    problems = collect(args.tag, args.arch, args.raw, args.out)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        return 1

    print(f"{assets.node_agent_archive(args.tag, args.arch)} and its SBOM collected into {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
