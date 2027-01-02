# Third-party notices

Aidash contains material adapted from the projects below. That material keeps
its own license. Notices are kept verbatim under `third_party/` or alongside
the vendored files.
Dependencies that Cargo and npm resolve are not listed here; their notices
belong to the licensing work in [#124](https://github.com/kent8192/aidash/issues/124).

Each file list says how a file was found. **Lineage** means that the file's
lines descend from a file recorded as adapted. **Content** means that the file
was found by comparing it with the upstream source. **Copy** means that the
file is an upstream file itself, unchanged apart from compression.

## Anthropic Office Skills

- Source: <https://github.com/anthropics/skills>
- Revision: `6e83444ffacecd38b93d1be8381967de84a427f6`
- License: Apache-2.0, in [LICENSE.txt](third_party/anthropic-office-skills/LICENSE.txt)
- Upstream attributions: [THIRD_PARTY_NOTICES.md](third_party/anthropic-office-skills/THIRD_PARTY_NOTICES.md)

`runner/office/anthropic-skills.tar.gz` contains upstream `skills/docx`,
`skills/pptx`, and `skills/xlsx` verbatim, with their individual license files
and the upstream notices (copy).

## Hindsight

- Source: <https://github.com/vectorize-io/hindsight>
- Revision: `b89ce287464fe10790d67ba86bfabe29d8926253`
- License: MIT, in [third_party/hindsight/LICENSE](third_party/hindsight/LICENSE)

Native memory is a semantic translation of Hindsight's documented contracts and
engine, not a copy of its Python API.

Files that contain adapted material:

- `crates/aidash-domain/src/memory.rs`: memory unit, evidence and link contracts (lineage)
- `crates/aidash-domain/src/memory/extraction.rs`: batch-local link resolution (lineage)
- `crates/aidash-application/src/memory.rs`: retain, recall, consolidate, maintain and reflect (lineage)

### How the files were traced

The revision and the file mapping come from
`crates/aidash-domain/src/memory/UPSTREAM.md`. That file was added in
`c7aec0ed4` (#125) and removed in `8d9465051`. The original mapping was
verified at `68c27f135`. The legacy engine retirement in `c99b2df7f` (#1981)
deleted `crates/aidash-domain/src/memory/recall.rs` (four-arm fusion, graph and
temporal recall), `crates/aidash-domain/src/memory/graph.rs` (causal and
semantic link creation), and
`server/src/apps/knowledge/repositories/engine_jobs/consolidation.rs`
(observation regeneration). Workspace Memory ([ADR 0285](docs/adr/0285-sharing-and-spending-follow-the-workspace.md))
then deleted the other adapted files; Git finds no copy of their lines elsewhere
in the tree. The remaining tracked files retain their MIT attribution above. The notice at the pinned revision matches
`third_party/hindsight/LICENSE` byte for byte.

The content search looked for "Hindsight" across the tree and found no further
adapted material. The other matches name the `hindsight_rust` engine or label
it in the UI.

## Simple Icons

- Source: <https://github.com/simple-icons/simple-icons>, packaged as
  `simple-icons` on npm
- Revision: `16.38.1`
- License: CC0-1.0, in [third_party/simple-icons/LICENSE](third_party/simple-icons/LICENSE)

Files that contain upstream material:

- `web/src/vendor-logos.ts`: the SVG path data of the Anthropic, DeepSeek, Google, Meta, Mistral AI, Moonshot AI, NVIDIA, Perplexity and Qwen icons, which the model registration picker shows beside vendors (copy)

The `openai` and `openrouter` marks in the same file are geometric drawings
made for Aidash and contain no upstream material.

The path strings are copied unchanged from `icons/<slug>.svg` in the npm
package; the package itself is not a dependency, and the web app never fetches
a logo at runtime. Only icons that the package records without a `license`
entry, and so under CC0-1.0, are copied: MiniMax carries its own terms and,
like vendors without an icon, shows a one-letter mark. CC0 covers the drawings
only; the logos remain their owners' trademarks. The notice is the package's
`LICENSE.md` at the same version.

## Enterprise

These materials are shipped under `enterprise/` but are not part of the
Licensed Work. Each keeps its own terms, and the rest of `enterprise/` remains
under [enterprise/LICENSE](enterprise/LICENSE).

### IBM Plex fonts

- Source: [IBM Plex](https://github.com/IBM/plex), packaged as
  `@fontsource/ibm-plex-mono` and `@fontsource/ibm-plex-sans`
- Revision: `5.3.0`, from `web/package-lock.json`
- License: SIL Open Font License 1.1, in
  [enterprise/auth/static/assets/fonts/mono/LICENSE](enterprise/auth/static/assets/fonts/mono/LICENSE)
  and
  [enterprise/auth/static/assets/fonts/sans/LICENSE](enterprise/auth/static/assets/fonts/sans/LICENSE)

Files that contain upstream material:

- `enterprise/auth/static/assets/fonts/mono/` and `enterprise/marketplace/static/assets/fonts/mono/`: IBM Plex Mono web fonts and their `@font-face` styles (copy)
- `enterprise/auth/static/assets/fonts/sans/` and `enterprise/marketplace/static/assets/fonts/sans/`: IBM Plex Sans web fonts and their `@font-face` styles (copy)

The two copies of each family are identical. Each directory keeps the
`LICENSE` file that the font package ships.

### Firebase browser modules

- Source: [Firebase browser ESM](https://firebase.google.com/docs/web/alt-setup),
  from `https://www.gstatic.com/firebasejs/13.0.0/`
- Revision: `13.0.0`; `enterprise/auth/static/assets/vendor/provenance.json`
  records the upstream and vendored SHA-256 digests
- License: Apache-2.0, in
  [enterprise/auth/static/assets/vendor/LICENSE](enterprise/auth/static/assets/vendor/LICENSE)

Files that contain upstream material:

- `enterprise/auth/static/assets/vendor/firebase-app.js`: the Firebase 13.0.0 App browser module, with a relative App import in Auth, removed development source-map references and whitespace normalization (copy)
- `enterprise/auth/static/assets/vendor/firebase-auth.js`: the Firebase 13.0.0 Auth browser module, changed in the same way (copy)

The `README.md` and `provenance.json` in that directory describe the vendored
files and are Aidash material under `enterprise/LICENSE`.

## Bundled Image Inspector Tools

The optional bundled inspection image built from [runner/inspector.Dockerfile](runner/inspector.Dockerfile)
packages the unmodified upstream tools below alongside `aidash-inspector`.

### Syft

- Source: <https://github.com/anchore/syft>
- Revision: `v1.58.0` (release tarballs verified by SHA-256 in `runner/inspector.Dockerfile`)
- License: Apache-2.0, in [LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)

Invoked as an unmodified subprocess by `aidash-inspector` to generate SPDX/Syft
SBOM inventories for container images and package archives (copy).

### Grype

- Source: <https://github.com/anchore/grype>
- Revision: `v0.124.0` (release tarballs verified by SHA-256 in `runner/inspector.Dockerfile`)
- License: Apache-2.0, in [LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)

Invoked as an unmodified subprocess by `aidash-inspector` to match stored SBOMs
against mirrored vulnerability databases (copy).

### ClamAV

- Source: <https://github.com/Cisco-Talos/clamav>
- Revision: `1.5.5` (from `docker.io/clamav/clamav:1.5.5_base-debian13-slim@sha256:53d701019bb7f2da04fa01ec31b9752cb3a04b13d14ee43a342b4bc2da81d781`)
- License: GPL-2.0-only, in [LICENSES/GPL-2.0-only.txt](LICENSES/GPL-2.0-only.txt)

ClamAV (`clamd` and `freshclam`) runs unmodified as separate processes in the
inspector container image. `aidash-inspector` communicates exclusively over the
`clamd` Unix socket protocol and never links `libclamav` (copy).

**Written offer for corresponding source code (GPL-2.0 Section 3(b)):**
For at least three years following any distribution of the bundled inspector
container image, anyone who receives that image may obtain a complete
machine-readable copy of the corresponding source code for ClamAV `1.5.5` and
any other GPL-licensed components in the Debian 13 slim base image at no more
than the cost of physical distribution, or download it directly from the
upstream source repository at <https://github.com/Cisco-Talos/clamav/tree/clamav-1.5.5>
and the Debian source archive matching the pinned base image digest, or request
a copy via <https://github.com/kent8192/aidash/issues>.
