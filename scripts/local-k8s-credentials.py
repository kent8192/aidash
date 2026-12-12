"""Initialize a local kind Secret Store without replacing existing keys."""

import argparse
import base64
import json
from pathlib import Path
import re
import secrets
import subprocess
import tempfile

KEYS = ("AIDASH_PROVIDER_FINGERPRINT_KEY", "AIDASH_PROVIDER_STORE_MASTER_KEY")


def initialize(kubectl):
    """Atomically add both keys to the app Secret, or validate the existing pair."""
    result = subprocess.run(
        [*kubectl, "get", "secret", "aidash-local-app", "-o", "json"],
        capture_output=True,
        check=False,
    )
    if result.returncode:
        raise RuntimeError("Cannot read the local app Secret; apply the local configuration first")
    secret = json.loads(result.stdout)
    data = secret.get("data", {})
    present = [key in data for key in KEYS]
    if any(present):
        if not all(present):
            raise RuntimeError("The local Secret Store key pair is incomplete; recover its original keys")
        for key in KEYS:
            try:
                value = base64.b64decode(data[key], validate=True).decode("utf-8").strip()
            except (ValueError, UnicodeError) as error:
                raise RuntimeError("The existing local Secret Store keys are invalid") from error
            if key == "AIDASH_PROVIDER_FINGERPRINT_KEY":
                valid = len(value.encode("utf-8")) >= 32
            else:
                valid = re.fullmatch(r"[0-9a-fA-F]{64}", value)
            if not valid:
                raise RuntimeError("The existing local Secret Store keys are invalid")
        return
    # The resource-version test prevents two initializers from replacing one
    # another's pair. A failed precondition is safe to retry from the beginning.
    patch = [{"op": "test", "path": "/metadata/resourceVersion", "value": secret["metadata"]["resourceVersion"]}]
    keys = {key: base64.b64encode(secrets.token_hex(32).encode()).decode() for key in KEYS}
    if "data" not in secret:
        patch.append({"op": "add", "path": "/data", "value": keys})
    else:
        patch.extend({"op": "add", "path": "/data/" + key, "value": value} for key, value in keys.items())
    # kubectl reads --patch-file as a path, not stdin. Keep keys out of argv
    # and remove the private file as soon as kubectl has finished reading it.
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8") as patch_file:
        json.dump(patch, patch_file)
        patch_file.flush()
        result = subprocess.run(
            [*kubectl, "patch", "secret", "aidash-local-app", "--type=json", "--patch-file", patch_file.name],
            capture_output=True,
            check=False,
        )
    if result.returncode:
        raise RuntimeError("Cannot initialize the local Secret Store keys; retry k8s-up")


def initialize_root(kubectl):
    public = subprocess.check_output([*kubectl, "get", "secret", "workload-root-key", "--ignore-not-found=true",
                                      "-o", r"jsonpath={.data.root\.crt}"])
    if not public:
        with tempfile.TemporaryDirectory() as private:
            key, cert = (Path(private) / name for name in ("root.key", "root.crt"))
            subprocess.run(["openssl", "req", "-x509", "-nodes", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                            "-subj", "/CN=Aidash local root", "-days", "3650", "-addext", "basicConstraints=critical,CA:TRUE,pathlen:1",
                            "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-keyout", key, "-out", cert], check=True, capture_output=True)
            subprocess.run([*kubectl, "create", "secret", "generic", "workload-root-key", f"--from-file={key}", f"--from-file={cert}"], check=True)
            public = base64.b64encode(cert.read_bytes())
    trust = {"apiVersion":"v1", "kind":"ConfigMap", "metadata":{"name":"aidash-workload-trust"},
             "data":{"ca.pem":base64.b64decode(public).decode()}}
    subprocess.run([*kubectl, "apply", "-f", "-"], check=True, input=json.dumps(trust).encode())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kubeconfig", required=True)
    args = parser.parse_args()
    kubectl = ["kubectl", "--kubeconfig", args.kubeconfig, "--namespace", "aidash-local"]
    initialize(kubectl)
    initialize_root(kubectl)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, ValueError, KeyError) as error:
        raise SystemExit(str(error)) from None
