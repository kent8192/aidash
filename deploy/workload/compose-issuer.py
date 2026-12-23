"""Initialize Compose's retained file root before serving enrolment."""
import fcntl
import os
from pathlib import Path
import subprocess
from workload_enrol import publish

root = Path("/run/aidash/root")
trust = Path("/run/aidash/trust")
key = root / "root.key"
certificate = trust / "ca.pem"
with (root / "initialize.lock").open("a") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    if not key.exists():
        if certificate.exists():
            raise SystemExit("retained trust has lost its root key")
        publish(key, subprocess.check_output(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256"]))
    if not certificate.exists():
        publish(certificate, subprocess.check_output([
            "openssl", "req", "-new", "-x509", "-key", str(key), "-sha256", "-days", "3650",
            "-subj", "/CN=Aidash Deployment Root", "-addext", "basicConstraints=critical,CA:TRUE,pathlen:1",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign"]))
    certificate.chmod(0o644)
os.execvp("aidash", ["aidash", "server"])
