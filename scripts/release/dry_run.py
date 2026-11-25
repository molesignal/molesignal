#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 MoleSignal Authors
"""Rehearses the release workflow locally: nothing is built, pushed, tagged or published.

    dry_run.py --tag v26.5.0.0 [--agent-source ../molesignal-node-agent]
               [--agent-dist DIR] [--work DIR]

1. Checks the wiring of .github/workflows/release.yml (lint_workflow.py, needs yq).
2. Reads the Node Agent pin and, given --agent-source, checks that checkout against the
   release contract (reported, not fatal: the stubs below follow the contract).
3. Stands in for the build jobs: Server and Probe Agent archives are placeholders with the
   workflow's names; the Node Agent `artifact` stage output is a placeholder too, unless
   --agent-dist holds real output (<dir>/x86_64 and <dir>/aarch64, each the archive plus
   SHA256SUMS, from `docker buildx build --target artifact --output type=local,...`).
4. Runs the real release steps on them: node_agent.py collect per architecture, the
   download merge, assets.py verify (SHA256SUMS), a `sha256sum -c` pass and notes.py.
5. Checks the guards: an agent archive under the old name or version, and a release with
   a file missing, must both be refused.

Prints the asset list, the image tags the docker job would push and where the rendered
release notes are. Exits non-zero when a release step or a guard fails.
"""

import argparse
import io
import json
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

import assets
import node_agent

HERE = Path(__file__).resolve().parent
ROOT = node_agent.ROOT
TARGETS = {"x86_64": "x86_64-unknown-linux-gnu", "aarch64": "aarch64-unknown-linux-gnu"}
IMAGES = {
    "Server": "molesignal/molesignal",
    "Probe Agent": "molesignal/probe-agent",
    "Node Agent": "molesignal/molesignal-node-agent",
}


def script(name: str, *args: str, quiet: bool = False) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(HERE / name), *args], capture_output=quiet, text=True)


def write_tar(path: Path, top: str, files: dict[str, tuple[bytes, int]]) -> None:
    """A gzip tarball of `top/<name>` entries, like `tar -czf path -C dir top`."""
    with tarfile.open(path, "w:gz") as tar:
        for name, (data, mode) in sorted(files.items()):
            info = tarfile.TarInfo(f"{top}/{name}")
            info.size, info.mode, info.mtime = len(data), mode, 0
            tar.addfile(info, io.BytesIO(data))


def stub_build_job(tag: str, arch: str, out: Path) -> None:
    """What the `build` job uploads as `<target>-<tag>`: the Server and Probe Agent archives."""
    out.mkdir(parents=True)
    server = assets.server_archive(tag, arch).removesuffix(".tar.gz")
    write_tar(out / f"{server}.tar.gz", server, {
        "bin/molesignal": (b"placeholder\n", 0o755),
        "conf/config.toml": (b"# placeholder\n", 0o644),
        "build-info.json": (b'{"build_id":"dry-run"}\n', 0o644),
    })
    probe = assets.probe_agent_archive(tag, arch).removesuffix(".tar.gz")
    write_tar(out / f"{probe}.tar.gz", probe, {"bin/probe-agent": (b"placeholder\n", 0o755)})


def stub_agent_artifact(tag: str, arch: str, raw: Path, version: str | None = None, stem: str | None = None) -> None:
    """What the agent Dockerfile's `artifact` stage exports when it meets the contract."""
    version = version or assets.version_of(tag)
    stem = stem or assets.node_agent_stem(tag, arch)
    sbom = {"bomFormat": "CycloneDX", "specVersion": "1.5", "metadata": {"component": {
        "type": "application", "name": node_agent.BINARY, "version": version}}, "components": []}
    files = {name: (b"placeholder\n", 0o644) for name in node_agent.ARCHIVE_MEMBERS}
    files[f"bin/{node_agent.BINARY}"] = (b"placeholder\n", 0o755)
    files["BUILDINFO"] = (f"name: {stem}\nversion: {version}\ncrate_version: 0.1.0\n".encode(), 0o644)
    files["sbom.cdx.json"] = (json.dumps(sbom, indent=2).encode(), 0o644)
    raw.mkdir(parents=True)
    write_tar(raw / f"{stem}.tar.gz", stem, files)
    (raw / assets.CHECKSUMS).write_text(f"{assets.sha256(raw / f'{stem}.tar.gz')}  {stem}.tar.gz\n")


def image_tags(tag: str) -> list[str]:
    """The tags docker/metadata-action derives in the docker job."""
    tags = ["build-<BUILD_ID>", "sha-<GIT_SHA>", assets.version_of(tag)]
    return tags if tag.endswith("-alpha") else tags + ["latest"]


def guards(tag: str, artifacts: Path, work: Path) -> list[str]:
    failures = []
    old = work / "guard-old-name"
    stub_agent_artifact(tag, "x86_64", old, version="0.1.0", stem="molesignal-node-agent-0.1.0-x86_64")
    if not node_agent.collect(tag, "x86_64", old, work / "guard-old-name-out"):
        failures.append("collect accepted an archive named after the crate version")

    wrong = work / "guard-wrong-version"
    stub_agent_artifact(tag, "x86_64", wrong, version="0.1.0")
    if not node_agent.collect(tag, "x86_64", wrong, work / "guard-wrong-version-out"):
        failures.append("collect accepted BUILDINFO and SBOM of another version")

    partial = work / "guard-partial"
    shutil.copytree(artifacts, partial)
    (partial / assets.node_agent_sbom(tag, "aarch64")).unlink()
    if not assets.verify(tag, partial):
        failures.append("verify accepted a release without the aarch64 Node Agent SBOM")
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--tag", required=True, help="release tag to rehearse, e.g. v26.5.0.0")
    parser.add_argument("--agent-source", type=Path, help="a checkout of molesignal-node-agent to check")
    parser.add_argument("--agent-dist", type=Path, help="real `artifact` stage output per architecture")
    parser.add_argument("--work", type=Path, help="empty directory for the rehearsal (default: a new temp dir)")
    args = parser.parse_args()
    sys.stdout.reconfigure(line_buffering=True)
    assets.parse_tag(args.tag)
    work = args.work or Path(tempfile.mkdtemp(prefix="molesignal-release-dry-run-"))
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        raise SystemExit(f"{work} is not empty")

    print("== workflow wiring")
    if script("lint_workflow.py", str(ROOT / ".github/workflows/release.yml")).returncode:
        return 1

    print("\n== Node Agent pin")
    if script("node_agent.py", "pin").returncode:
        return 1
    if args.agent_source:
        print(f"\n== release contract of {args.agent_source}")
        if script("node_agent.py", "contract", str(args.agent_source)).returncode:
            print("   (not fatal here: the release would stop at this step until the agent meets it)")

    print("\n== build jobs (placeholders)" if not args.agent_dist else "\n== build jobs")
    jobs = work / "jobs"
    for arch, target in TARGETS.items():
        stub_build_job(args.tag, arch, jobs / f"{target}-{args.tag}")
        raw = work / "agent-raw" / arch
        if args.agent_dist:
            shutil.copytree(args.agent_dist / arch, raw)
        else:
            stub_agent_artifact(args.tag, arch, raw)
        collected = script("node_agent.py", "collect", "--tag", args.tag, "--arch", arch,
                           "--raw", str(raw), "--out", str(jobs / f"node-agent-{arch}-{args.tag}"))
        if collected.returncode:
            return 1

    print("\n== release job")
    artifacts = work / "artifacts"
    artifacts.mkdir()
    for job in sorted(jobs.glob(f"*-{args.tag}")):
        for path in job.iterdir():
            shutil.copy2(path, artifacts / path.name)
    if script("assets.py", "verify", "--tag", args.tag, "--dir", str(artifacts)).returncode:
        return 1
    problems = assets.check_sums(artifacts, artifacts / assets.CHECKSUMS)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        return 1
    print("sha256sum -c SHA256SUMS: OK")

    notes = script("notes.py", "--tag", args.tag, "--build-id", "dry-run", "--git-sha", "<GIT_SHA>",
                   "--registry", "ghcr.io", "--server-image", IMAGES["Server"],
                   "--probe-image", IMAGES["Probe Agent"], "--node-agent-image", IMAGES["Node Agent"], quiet=True)
    if notes.returncode:
        print(notes.stderr, file=sys.stderr)
        return 1
    (work / "CHANGELOG.md").write_text("### Features\n\n- (git-cliff output)\n" + notes.stdout)

    print("\n== guards")
    failures = guards(args.tag, artifacts, work / "guards")
    for failure in failures:
        print(f"error: {failure}", file=sys.stderr)
    if failures:
        return 1
    print("old agent name, wrong agent version and a missing asset are all refused")

    print(f"\n== release {args.tag} would publish")
    for path in sorted(artifacts.iterdir()):
        print(f"  {path.name:<58} {path.stat().st_size:>8} B")
    for label, image in IMAGES.items():
        print(f"  image ghcr.io/{image} (linux/amd64, linux/arm64): {', '.join(image_tags(args.tag))}")
    print(f"\nrelease notes: {work / 'CHANGELOG.md'}\nwork directory: {work}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
