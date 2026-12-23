#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Build without cloud credentials; publish archives in a separate trusted job."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess

from cloud import trusted_revision
from policy import IMAGE_KINDS

ROOT = Path(__file__).resolve().parents[4]
KINDS = IMAGE_KINDS
# Rust Runner admission check of this trusted checkout.
SANDBOX_PROBE_PROTOCOL = "aidash-admission-probe/2"
# The trusted runner/Dockerfile copies this crate from the selected source. An
# older source has another workspace layout, and the image build must not
# generate a manifest for it (ADR 0236).
SANDBOX_SHARED_CRATE = "crates/aidash-runner-proof/Cargo.toml"
# Reviewed linux/amd64 manifests; auxiliary services follow the same archive
# publication path as source builds and never pull mutable tags on a host.
AUXILIARY_IMAGES = {
    "caddy": "caddy:2.10.2@sha256:c3d7ee5d2b11f9dc54f947f68a734c84e9c9666c92c88a7f30b9cba5da182adb",
}
# Dockerfiles always come from this trusted checkout. Source kinds build the
# deployed source context; privileged kinds build only trusted contexts.
SOURCE_BUILDS = {
    # Aidash's Environments run the Enterprise build (ADR 0032).
    "app": ("enterprise/Dockerfile", ".", ["--target", "runtime"]),
    "postgres": ("deploy/postgres/Dockerfile", ".", []),
    "sandbox": ("runner/Dockerfile", ".", []),
}
TRUSTED_BUILDS = {
    "nats": ("deploy/nats/Dockerfile", ".", []),
    "observer": ("enterprise/infra/gcp/observer/Dockerfile", "enterprise/infra/gcp/observer", []),
    "control": ("runner/control.Dockerfile", ".", []),
    "edge": ("enterprise/infra/gcp/helm/environment/edge.Dockerfile", "enterprise/infra/gcp/helm/environment", []),
}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=["build", "publish"])
    parser.add_argument("--kind", choices=KINDS)
    parser.add_argument("--source", type=Path)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--directory", type=Path, required=True)
    args = parser.parse_args()
    if not re.fullmatch(r"[a-f0-9]{40}", args.sha):
        parser.error("full source SHA required")
    args.directory.mkdir(parents=True, exist_ok=True)
    if args.action == "build":
        current = subprocess.check_output(
            ["git", "-C", str(args.source), "rev-parse", "HEAD"], text=True
        ).strip()
        if current != args.sha:
            raise SystemExit("build checkout does not match the authorized SHA")
        if args.kind == "app" and not (args.source / "enterprise/Cargo.toml").is_file():
            raise SystemExit("Selected source does not contain the Enterprise workspace")
        if (
            args.kind == "app"
            and "GOOGLE_OIDC_ISSUER" not in (args.source / "server/src/config.rs").read_text()
        ):
            raise SystemExit(
                "Selected source does not contain the required Google login integration"
            )
        if (
            args.kind == "app"
            and "AIDASH_AUTH_TRUSTED_PROXY_IPS"
            not in (args.source / "server/src/http.rs").read_text()
        ):
            raise SystemExit(
                "Selected source does not support trusted-proxy authentication rate limits"
            )
        # The sandbox image runs the source's admission probe for the trusted
        # Runner, which accepts only this evidence contract.
        probe = args.source / "runner/admission_probe.py"
        if not probe.exists():
            probe = args.source / "runner/probe.py"
        if args.kind == "sandbox" and (
            not probe.is_file()
            or not re.search(
                rf"""^PROTOCOL[ \t]*=[ \t]*(['"]){re.escape(SANDBOX_PROBE_PROTOCOL)}\1[ \t]*$""",
                probe.read_text(), re.MULTILINE,
            )
        ):
            raise SystemExit(
                f"Selected source's sandbox admission probe does not speak {SANDBOX_PROBE_PROTOCOL}"
            )
        if args.kind == "sandbox" and not (args.source / SANDBOX_SHARED_CRATE).is_file():
            raise SystemExit(
                f"Selected source predates the Runner workspace layout: no {SANDBOX_SHARED_CRATE}"
            )
        tag = f"aidash-{args.kind}:{args.sha}"
        if args.kind in AUXILIARY_IMAGES:
            source = AUXILIARY_IMAGES[args.kind]
            subprocess.run(
                ["docker", "pull", "--platform", "linux/amd64", source], check=True
            )
            subprocess.run(["docker", "tag", source, tag], check=True)
        else:
            if args.kind in TRUSTED_BUILDS:
                file, context, target = TRUSTED_BUILDS[args.kind]
                context = ROOT / context
            else:
                file, context, target = SOURCE_BUILDS[args.kind]
                context = args.source / context
            subprocess.run(
                [
                    "docker",
                    "build",
                    "--platform",
                    "linux/amd64",
                    "--file",
                    str(ROOT / file),
                    "--tag",
                    tag,
                    *target,
                    str(context),
                ],
                check=True,
            )
        subprocess.run(
            [
                "docker",
                "save",
                "--output",
                str(args.directory / f"{args.kind}.tar"),
                tag,
            ],
            check=True,
        )
    else:
        config = json.loads(os.environ["AIDASH_GCP_CONFIG"])
        registry = "us-central1-docker.pkg.dev/" + config["project_id"] + "/aidash"
        # The privileged images were built from this trusted commit; the
        # controller reuses the release only while it reconciles from the same.
        release = {"source_sha": args.sha, "trusted_sha": trusted_revision(), "images": {}}
        for kind in KINDS:
            target = f"{registry}/{kind}:{args.sha}-{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}"
            digest_file = args.directory / f"{kind}.digest"
            subprocess.run(
                [
                    "skopeo",
                    "copy",
                    "--digestfile",
                    str(digest_file),
                    "docker-archive:" + str(args.directory / f"{kind}.tar"),
                    "docker://" + target,
                ],
                check=True,
            )
            digest = digest_file.read_text().strip()
            if not re.fullmatch(r"sha256:[a-f0-9]{64}", digest):
                raise SystemExit("publisher returned an invalid digest")
            release["images"][kind] = f"{registry}/{kind}@{digest}"
        (args.directory / "release.json").write_text(
            json.dumps(release, indent=2) + "\n"
        )


if __name__ == "__main__":
    main()
