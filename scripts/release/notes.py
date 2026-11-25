#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 MoleSignal Authors
"""Renders the release-notes tail (.github/release/notes.md) for one release tag.

    notes.py --tag v26.5.0.0 --build-id ID --git-sha SHA --registry ghcr.io \
        --server-image OWNER/molesignal --probe-image OWNER/probe-agent \
        --node-agent-image OWNER/molesignal-node-agent >> CHANGELOG.md

A tag ending in -alpha is a prerelease: its images get no `latest` tag. The Node Agent
source and control protocol come from .github/release/node-agent.toml; the compatibility
rows follow the release train (the first two version components).
"""

import argparse
import string
import sys
from pathlib import Path

import assets
import node_agent

TEMPLATE = node_agent.ROOT / ".github/release/notes.md"


def render(args: argparse.Namespace, template: Path = TEMPLATE) -> str:
    match = assets.parse_tag(args.tag)
    version = assets.version_of(args.tag)
    prerelease = match.group(5) is not None
    major, minor = int(match.group(1)), int(match.group(2))
    pin = node_agent.read_pin()

    images = [
        ("Server", f"{args.registry}/{args.server_image}"),
        ("Probe Agent", f"{args.registry}/{args.probe_image}"),
        ("Node Agent", f"{args.registry}/{args.node_agent_image}"),
    ]
    tags = [version] if prerelease else [version, "latest"]
    rows = [f"| {label} | `{tag}` | `{image}:{tag}` |" for tag in tags for label, image in images]

    values = {
        "VERSION": version,
        "TRAIN": f"{major}.{minor}",
        "NEXT_TRAIN": f"{major}.{minor + 1}",
        "BUILD_ID": args.build_id,
        "GIT_SHA": args.git_sha,
        "SERVER_IMAGE": images[0][1],
        "PROBE_IMAGE": images[1][1],
        "NODE_AGENT_IMAGE": images[2][1],
        "NODE_AGENT_REPOSITORY": pin["repository"],
        "NODE_AGENT_REF": pin["ref"],
        "NODE_AGENT_SHORT_REF": pin["ref"][:12],
        "CONTROL_PROTOCOL": pin["control_protocol"],
        "PULL_COMMANDS": "\n".join(f"docker pull {image}:{version}" for _, image in images),
        "IMAGE_ROWS": "\n".join(rows),
    }
    for arch in assets.ARCHES:
        suffix = arch.upper()
        values[f"SERVER_{suffix}"] = assets.server_archive(args.tag, arch)
        values[f"PROBE_{suffix}"] = assets.probe_agent_archive(args.tag, arch)
        values[f"NODE_AGENT_{suffix}"] = assets.node_agent_archive(args.tag, arch)
        values[f"NODE_AGENT_SBOM_{suffix}"] = assets.node_agent_sbom(args.tag, arch)

    # substitute (not safe_substitute): a placeholder without a value is a template bug.
    return string.Template(template.read_text()).substitute(values)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ("tag", "build-id", "git-sha", "registry", "server-image", "probe-image", "node-agent-image"):
        parser.add_argument(f"--{name}", required=True)
    sys.stdout.write(render(parser.parse_args()))
    return 0


if __name__ == "__main__":
    sys.exit(main())
