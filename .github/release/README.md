# Releasing MoleSignal

One `vX.Y.Z.N` tag on `main` (or `vX.Y.Z.N-alpha` for a prerelease) publishes every
product at that version: the Server with the Web UI embedded, the Probe Agent and
`molesignal-node-agent`. `.github/workflows/release.yml` does it all. Nothing is
published by hand, and no product has a separate release.

## What one tag produces

| Product | Archives (x86_64, aarch64) | Image (linux/amd64, linux/arm64) | Also |
|---------|----------------------------|-----------------------------------|------|
| Server + Web UI | `molesignal-<tag>-<arch>-linux.tar.gz` | `ghcr.io/molesignal/molesignal` | Web UI built once, embedded in both binaries |
| Probe Agent | `probe-agent-<tag>-<arch>-linux.tar.gz` | `ghcr.io/molesignal/probe-agent` | |
| Node Agent | `molesignal-node-agent-<tag>-<arch>-linux.tar.gz` | `ghcr.io/molesignal/molesignal-node-agent` | `…-<arch>-linux.cdx.json` SBOM; image SBOM and provenance attestations |

Plus one `SHA256SUMS` over every file. Images get `<version>`, `build-<id>`, `sha-<commit>`
and, unless the tag is `-alpha`, `latest`. `scripts/release/assets.py list --tag <tag>`
prints the exact file list; the release job refuses to publish anything else.

## Versions

- The tag is the product version for everything: the Server's `/healthz`, the archives and
  image tags of all three products, and the Node Agent's `version` output, OTLP
  `service.version`, BUILDINFO and SBOM.
- The Node Agent crate keeps its own SemVer (`0.1.0`) for development builds; BUILDINFO
  records it as `crate_version`. Only the product version is ever published.
- Compatibility follows the release train (`X.Y`). A Node Agent works with a Server of the
  same train and of the next one, so upgrade Servers before agents; an older Server is not
  supported. Every release's notes carry this matrix, rendered from
  [`notes.md`](notes.md), with the agent's control protocol version.

## The Node Agent source

The agent lives in the private `molesignal/molesignal-node-agent` repository.
[`node-agent.toml`](node-agent.toml) pins the commit a release builds:

1. Land the agent change on the agent's `main` and wait for its CI.
2. In this repository, open a pull request that sets `ref` to that full commit SHA (and
   `control_protocol` if it changed). It merges like any change; the next tag ships it.
3. The `node-agent` job refuses a commit that is not on the agent's `main`.

The job reads the repository with the `NODE_AGENT_REPO_TOKEN` secret: a fine-grained token
or GitHub App installation token with read access to the agent repository's contents.

### What the release expects from the agent

`scripts/release/node_agent.py contract <checkout>` checks it before the build:

- `deploy/docker/Dockerfile` with an `artifact` stage (the archive and its `SHA256SUMS`
  line, nothing else) and a `runtime` stage (the image), built natively per platform.
- The build takes `PRODUCT_VERSION` (build argument → environment): `build-release.sh`
  names the archive `molesignal-node-agent-v<version>-<arch>-linux`, writes `version:` into
  BUILDINFO, `sbom.py` versions the SBOM after it, and the binary reports it.
- The archive carries `bin/molesignal-node-agent`, `BUILDINFO`, `LICENSE`,
  `THIRD_PARTY_NOTICES`, `bpf-provenance.json`, `sbom.cdx.json`, the systemd unit and the
  Kubernetes manifest.

`node_agent.py collect` then checks the built archive itself (name, checksum, members,
BUILDINFO and SBOM versions) before the image is pushed.

## The workflow

Jobs run in this order; the two agent architectures build alongside the Server's quality
gate and builds.

- `release-version` checks the tag and reads the Node Agent pin.
- `web-assets` builds the Web UI once and `geoip-db` fetches the GeoIP database;
  `quality-gate` runs fmt, clippy and unit tests on the Server workspace.
- `build` compiles the Server (Web UI embedded) and Probe Agent on native runners.
- `node-agent` checks out the pinned agent, checks the contract, builds the archive with the
  agent's Dockerfile, collects it with its SBOM, then pushes the runtime image **by digest
  only**: no tag points at it yet.
- `docker` pushes the Server and Probe Agent images and tags the two Node Agent digests as
  one multi-arch image, only after every build has passed.
- `release` checks the file set, writes `SHA256SUMS`, renders the notes and creates the
  GitHub Release.

## Rehearsing locally

Nothing here builds, pushes, tags or publishes:

```bash
scripts/release/dry_run.py --tag v26.5.0.0 --agent-source ../molesignal-node-agent
```

It checks the workflow's wiring (needs `yq`), reads the pin, checks the agent checkout
against the contract, runs the real collect, verify, checksum and notes steps on placeholder
build outputs, checks that the guards refuse a wrong agent archive or a missing file, and
prints the asset list, the image tags and the rendered notes. With `--agent-dist <dir>` it
uses real agent output instead of placeholders: `<dir>/x86_64` and `<dir>/aarch64`, each
written by `docker buildx build --target artifact --build-arg PRODUCT_VERSION=<version>
--output type=local,dest=<dir>/<arch>` in the agent checkout.
