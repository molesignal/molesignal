#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 MoleSignal Authors
"""The files a MoleSignal release publishes, and the check that a release has exactly those.

    assets.py list --tag v26.5.0.0
        Prints the expected asset names, one per line.
    assets.py verify --tag v26.5.0.0 --dir artifacts
        Fails unless the directory holds every expected asset and nothing else, then
        writes SHA256SUMS over all of them (verify offline with `sha256sum -c SHA256SUMS`).

Every name the release workflow, the Node Agent collector and the release notes use comes
from here, so a rename happens in one place.
"""

import argparse
import hashlib
import re
import sys
from pathlib import Path

ARCHES = ("x86_64", "aarch64")
CHECKSUMS = "SHA256SUMS"
TAG_PATTERN = re.compile(r"^v(\d+)\.(\d+)\.(\d+)\.(\d+)(-alpha)?$")


def parse_tag(tag: str) -> re.Match:
    match = TAG_PATTERN.match(tag)
    if not match:
        raise SystemExit(f"release tag {tag!r} is not vX.Y.Z.N or vX.Y.Z.N-alpha")
    return match


def version_of(tag: str) -> str:
    """The product version without the leading "v", as image tags and BUILDINFO carry it."""
    parse_tag(tag)
    return tag[1:]


def server_archive(tag: str, arch: str) -> str:
    return f"molesignal-{tag}-{arch}-linux.tar.gz"


def probe_agent_archive(tag: str, arch: str) -> str:
    return f"probe-agent-{tag}-{arch}-linux.tar.gz"


def node_agent_stem(tag: str, arch: str) -> str:
    """Top directory inside the Node Agent archive and the base of its asset names."""
    return f"molesignal-node-agent-{tag}-{arch}-linux"


def node_agent_archive(tag: str, arch: str) -> str:
    return node_agent_stem(tag, arch) + ".tar.gz"


def node_agent_sbom(tag: str, arch: str) -> str:
    return node_agent_stem(tag, arch) + ".cdx.json"


def expected(tag: str) -> list[str]:
    parse_tag(tag)
    names = []
    for arch in ARCHES:
        names += [
            server_archive(tag, arch),
            probe_agent_archive(tag, arch),
            node_agent_archive(tag, arch),
            node_agent_sbom(tag, arch),
        ]
    return sorted(names)


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def read_sums(path: Path) -> dict[str, str]:
    """Parses `sha256sum` output: `<hex>  <name>` (binary mode `*name` accepted)."""
    sums = {}
    for line in path.read_text().splitlines():
        if not line.strip():
            continue
        digest, _, name = line.partition(" ")
        sums[name.strip().lstrip("*")] = digest
    return sums


def check_sums(directory: Path, sums_file: Path) -> list[str]:
    """Like `sha256sum -c`: the problems found, empty when every listed file matches."""
    problems = []
    for name, digest in read_sums(sums_file).items():
        path = directory / name
        if not path.is_file():
            problems.append(f"{name}: listed in {sums_file.name} but missing")
        elif sha256(path) != digest:
            problems.append(f"{name}: checksum does not match {sums_file.name}")
    return problems


def verify(tag: str, directory: Path) -> list[str]:
    want = set(expected(tag))
    present = {p.name for p in directory.iterdir() if p.name != CHECKSUMS}
    problems = [f"missing: {name}" for name in sorted(want - present)]
    problems += [f"unexpected: {name}" for name in sorted(present - want)]
    if problems:
        return problems

    lines = [f"{sha256(directory / name)}  {name}" for name in sorted(want)]
    (directory / CHECKSUMS).write_text("\n".join(lines) + "\n")
    return []


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    listing = sub.add_parser("list")
    listing.add_argument("--tag", required=True)
    checking = sub.add_parser("verify")
    checking.add_argument("--tag", required=True)
    checking.add_argument("--dir", required=True, type=Path)
    args = parser.parse_args()

    if args.command == "list":
        print("\n".join(expected(args.tag)))
        return 0

    problems = verify(args.tag, args.dir)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        return 1

    print(f"{CHECKSUMS} written for {len(expected(args.tag))} assets in {args.dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
