"""Use the product Workload Certificate chart in disposable cluster fixtures."""
from pathlib import Path
import json
import subprocess
import tempfile

import yaml

CHART = Path(__file__).resolve().parents[1] / "deploy/helm/aidash"


def provision_root(apply, release):
    """Provision this fresh Deployment's file signer and independent public trust."""
    with tempfile.TemporaryDirectory() as directory:
        key, cert = (Path(directory) / name for name in ("root.key", "ca.pem"))
        subprocess.run(["openssl", "req", "-x509", "-nodes", "-newkey", "ec", "-pkeyopt",
                        "ec_paramgen_curve:P-256", "-subj", f"/CN={release}", "-days", "3",
                        "-addext", "basicConstraints=critical,CA:TRUE,pathlen:1",
                        "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-keyout", key,
                        "-out", cert], capture_output=True, check=True)
        apply({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": release + "-root"},
               "stringData": {"root.key": key.read_text()}})
        apply({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": release + "-workload-trust"},
               "data": {"ca.pem": cert.read_text()}})


def render(release, namespace, namespace_uid, image, postgres_image, database, values, *, kube_version=None):
    repo, tag = image.rsplit(":", 1)
    config = {**values, "image": {"repository": repo, "tag": tag},
              "workloadCertificates": {"rootKeySecret": release + "-root", "databaseName": database,
                                       "postgresImage": postgres_image}}
    command = ["helm", "template", release, str(CHART), "--namespace", namespace]
    if kube_version:
        command.extend(["--kube-version", kube_version])
    command.extend(["--values", "-"])
    manifest = subprocess.check_output(command, input=json.dumps(config), text=True)
    objects = [obj for obj in yaml.safe_load_all(manifest) if obj]
    for obj in objects:
        if obj["kind"] in ("ClusterRole", "ClusterRoleBinding"):
            # Namespace deletion also cleans up the cluster-scoped TokenReview grant.
            obj["metadata"]["ownerReferences"] = [{"apiVersion": "v1", "kind": "Namespace",
                                                   "name": namespace, "uid": namespace_uid}]
    return objects
