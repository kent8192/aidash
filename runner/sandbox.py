"""Untrusted execution container. Its stdout never carries control-plane state."""
import json
import os
from pathlib import Path
import subprocess
import time
import resource
import re
import socket
import sys
sys.path.insert(0, "/opt/aidash")

request_path = Path("/request/request.json")
while not request_path.exists():
    time.sleep(0.1)
request = json.loads(request_path.read_bytes())
os.chdir("/work")
output = socket.create_connection(("127.0.0.1", 7071), timeout=5)
if output.recv(1) != b"R":
    raise RuntimeError("output collector did not register the stream")
output.settimeout(None)
os.dup2(output.fileno(), 1)
os.dup2(output.fileno(), 2)
output.close()
resource.setrlimit(resource.RLIMIT_NPROC, (request["processes"], request["processes"]))
environment = {key: value for key, value in os.environ.items() if key in {
    "PATH", "HOME", "LANG", "PYTHONUNBUFFERED", "PYTHONDONTWRITEBYTECODE",
    "MPLCONFIGDIR", "OPENBLAS_NUM_THREADS", "OMP_NUM_THREADS",
    "UV_PYTHON_DOWNLOADS", "UV_PYTHON", "NODE_PATH"
}}
if request["kind"] in ("python", "journal"):
    if request["kind"] == "journal":
        environment["AIDASH_JOURNAL"] = "1"
    os.execve("/usr/local/bin/python", ["python", "-I", "/opt/aidash/kernel.py"], environment)
# Keep the admitted Runner/1 command and its durable identity stable across images.
tools = "/opt/aidash/aidash-sandbox-tools"
code = request["code"]
argv = ["/bin/sh", "-c", code]
if re.fullmatch(r"python -I /opt/aidash/render\.py [1-9][0-9]*( [A-Za-z0-9_-]{1,2048})?", code) and os.access(tools, os.X_OK):
    argv = [tools, "render", *code.split()[3:]]
process = subprocess.Popen(argv, start_new_session=True, env=environment)
result = process.wait()
# PID 1 adopts orphaned descendants. Background jobs retain the operation's
# identity and deadline until they exit, are cancelled, or the container dies.
while True:
    try:
        child, _ = os.waitpid(-1, os.WNOHANG)
        if child == 0:
            time.sleep(0.1)
    except ChildProcessError:
        break
raise SystemExit(result if result >= 0 else 128 - result)
