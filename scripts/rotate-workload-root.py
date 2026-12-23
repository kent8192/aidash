#!/usr/bin/env python3
"""Stage, activate or retire a Workload Certificate root."""
import argparse
import base64
import json
import os
from pathlib import Path
import re
import ssl
import subprocess
import tempfile


def certificates(data):
    pattern = rb"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----"
    blocks = re.findall(pattern, data, flags=re.S)
    if not blocks or re.sub(pattern, b"", data, flags=re.S).strip():
        raise ValueError("expected only PEM certificates")
    return [ssl.DER_cert_to_PEM_cert(ssl.PEM_cert_to_DER_cert(block.decode())).encode() for block in blocks]


def plan(phase, current, previous, replacement):
    if previous == replacement:
        raise ValueError("the replacement must be a different root")
    stages = [[previous], [previous, replacement], [replacement, previous], [replacement]]
    index = ("stage", "activate", "finish").index(phase)
    if current not in stages[index:index + 2]:
        raise ValueError("current trust does not match the expected rotation phase")
    return b"".join(stages[index + 1])


def write(path, data, mode):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as handle:
        try:
            os.fchmod(handle.fileno(), mode)
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
            os.replace(handle.name, path)
        finally:
            Path(handle.name).unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=["stage", "activate", "finish"])
    parser.add_argument("--previous", required=True, type=Path)
    parser.add_argument("--replacement", required=True, type=Path)
    location = parser.add_mutually_exclusive_group(required=True)
    location.add_argument("--bundle", type=Path, help="writable file trust bundle")
    location.add_argument("--namespace", help="Kubernetes release namespace")
    parser.add_argument("--release")
    parser.add_argument("--kubeconfig")
    signer = parser.add_mutually_exclusive_group()
    signer.add_argument("--new-key", type=Path)
    signer.add_argument("--kms-version")
    parser.add_argument("--key-file", type=Path, help="active file signer path")
    parser.add_argument("--key-secret", help="active Kubernetes root key Secret")
    args = parser.parse_args()
    previous, = certificates(args.previous.read_bytes())
    replacement, = certificates(args.replacement.read_bytes())
    pub = subprocess.check_output(["openssl", "x509", "-in", args.replacement, "-noout", "-pubkey"])
    params = subprocess.check_output(["openssl", "pkey", "-pubin", "-text", "-noout"], input=pub)
    if b"prime256v1" not in params or b"CA:TRUE" not in subprocess.check_output(
            ["openssl", "x509", "-in", args.replacement, "-noout", "-ext", "basicConstraints"]):
        parser.error("replacement must be a P-256 CA certificate")
    subprocess.run(["openssl", "verify", "-check_ss_sig", "-CAfile", args.replacement, args.replacement], check=True)
    if args.phase == "activate":
        if args.new_key:
            if subprocess.check_output(["openssl", "pkey", "-in", args.new_key, "-pubout"]) != pub:
                parser.error("replacement certificate and key differ")
        elif not args.kms_version:
            parser.error("activation requires --new-key or --kms-version")
    if args.bundle:
        if args.kms_version or args.key_secret or (args.new_key and not args.key_file):
            parser.error("file rotation requires --key-file with --new-key")
        result = plan(args.phase, certificates(args.bundle.read_bytes()), previous, replacement)
        if args.phase == "activate":
            write(args.key_file, args.new_key.read_bytes(), 0o600)
        write(args.bundle, result, 0o644)
        return
    if not args.kubeconfig or not args.release:
        parser.error("Kubernetes rotation requires --kubeconfig and --release")
    kubectl = ["kubectl", "--kubeconfig", args.kubeconfig, "--namespace", args.namespace]

    def read(kind, name):
        return json.loads(subprocess.check_output([*kubectl, "get", kind, name, "-o", "json"]))

    def replace(obj):
        subprocess.run([*kubectl, "replace", "-f", "-"], input=json.dumps(obj).encode(), check=True)

    trust = read("configmap", args.release + "-workload-trust")
    result = plan(args.phase, certificates(trust["data"]["ca.pem"].encode()), previous, replacement)
    if args.phase == "activate":
        descriptor = read("configmap", args.release + "-workload-issuer")
        settings = json.loads(descriptor["data"]["issuer.json"])
        if args.kms_version:
            if "kms" not in settings["root_key"] or not re.fullmatch(
                    r"projects/[^/]+/locations/[^/]+/keyRings/[^/]+/cryptoKeys/[^/]+/cryptoKeyVersions/[1-9][0-9]*",
                    args.kms_version):
                parser.error("expected an immutable KMS version for this KMS-backed issuer")
            settings["root_key"]["kms"] = args.kms_version
            descriptor["data"]["issuer.json"] = json.dumps(settings)
            replace(descriptor)
        else:
            if not args.key_secret or "file" not in settings["root_key"]:
                parser.error("a file-backed issuer requires --key-secret")
            secret = read("secret", args.key_secret)
            secret["data"]["root.key"] = base64.b64encode(args.new_key.read_bytes()).decode()
            replace(secret)
    trust["data"]["ca.pem"] = result.decode()
    replace(trust)


if __name__ == "__main__":
    main()
