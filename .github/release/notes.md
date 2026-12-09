
---

### What ships

| Component | Delivered as |
|-----------|--------------|
| Server | Linux archives and the `${SERVER_IMAGE}` image |
| Web UI | Built once from this commit and embedded in every Server archive and image; the Server serves it on port 5080 |
| Probe Agent | Linux archives and the `${PROBE_IMAGE}` image |
| Node Agent | Linux archives, the `${NODE_AGENT_IMAGE}` image and a CycloneDX SBOM per architecture |

### Artifact identity

| Field | Value |
|-------|-------|
| Build ID | `${BUILD_ID}` |
| Git SHA | `${GIT_SHA}` |
| Node Agent source | [`${NODE_AGENT_REPOSITORY}@${NODE_AGENT_SHORT_REF}`](https://github.com/${NODE_AGENT_REPOSITORY}/commit/${NODE_AGENT_REF}) |

### Linux downloads

| File | Requirement |
|------|-------------|
| `${SERVER_X86_64}` | x86-64-v3 or newer |
| `${SERVER_AARCH64}` | ARM64 with AES, SHA2, CRC and LSE |
| `${PROBE_X86_64}` | x86-64-v3 or newer |
| `${PROBE_AARCH64}` | ARM64 with AES, SHA2, CRC and LSE |
| `${NODE_AGENT_X86_64}` | x86-64, glibc 2.28 or newer, kernel with BTF |
| `${NODE_AGENT_AARCH64}` | ARM64, glibc 2.28 or newer, kernel with BTF |
| `${NODE_AGENT_SBOM_X86_64}` | SBOM of the x86_64 Node Agent (CycloneDX 1.5) |
| `${NODE_AGENT_SBOM_AARCH64}` | SBOM of the aarch64 Node Agent (CycloneDX 1.5) |
| `SHA256SUMS` | Checksums of every file above |

Verify downloads offline with `sha256sum -c --ignore-missing SHA256SUMS`. Each Node Agent
archive also carries its SBOM, `THIRD_PARTY_NOTICES`, `bpf-provenance.json` and `BUILDINFO`.

### Docker

Every image is multi-arch (linux/amd64, linux/arm64).

```bash
${PULL_COMMANDS}
```

| Artifact | Tag | Image |
|----------|-----|-------|
${IMAGE_ROWS}

The Node Agent image carries SBOM and provenance attestations; read them with
`docker buildx imagetools inspect ${NODE_AGENT_IMAGE}:${VERSION} --format '{{ json .SBOM }}'`.

### Node Agent compatibility

| Node Agent | MoleSignal Server | Status |
|------------|-------------------|--------|
| `${VERSION}` | `${TRAIN}.*`, this release train | Supported; released together |
| `${VERSION}` | `${NEXT_TRAIN}.*` | Supported; upgrade the Server before the agents |
| `${VERSION}` | older than `${TRAIN}` | Not supported |

The agent sends data through the Server's OTLP intake (HTTP or gRPC) and profile intake,
and speaks control protocol `${CONTROL_PROTOCOL}` when enrolled.
