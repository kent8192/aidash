#!/usr/bin/env python3
"""Create an isolated, disposable kind/gVisor acceptance environment.

Never reuses an existing cluster or changes the user's default kubeconfig. The
generated profile enables admission only in this explicit test installation.
Production Deployments must separately provision equivalent isolation and storage.
"""
import argparse
import bz2
import hashlib
import json
import os
from pathlib import Path
import re
from workload_fixture import certificates
import shlex
import shutil
import subprocess
import sys
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
# The pinned kindest/node image ships ctr here, not at node_guard's /usr/bin/ctr
# default. Pass it explicitly, as the Helm chart does with paths.ctr (#680).
NODE = "kindest/node@sha256:a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5"
# The same pin the Runner image bundles; local setups still download it.
PIN = json.loads((ROOT / "runner/gvisor.json").read_text())
GVISOR = PIN["version"]
CILIUM = "1.20.2"
HASHES = PIN["sha256"]


def run(args, *, data=None, capture=False):
    result = subprocess.run([str(v) for v in args], input=data, check=True,
                            stdout=subprocess.PIPE if capture else None)
    return result.stdout if capture else b""


def write_private(path, value):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as file:
        file.write(value)
        file.flush()
        os.fsync(file.fileno())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--name", required=True, help="New, disposable kind cluster name")
    parser.add_argument("--directory", type=Path, required=True, help="New private state directory")
    parser.add_argument("--port", type=int, default=18949, help="Loopback runner port")
    parser.add_argument("--idle-seconds", type=int, default=1800,
                        help="Real interpreter idle timeout (1..1800; default unchanged)")
    parser.add_argument("--observe-allocations", action="store_true",
                        help="Capture allowlisted provider evidence before the controller observes it")
    parser.add_argument('--execution-pods', action='store_true', help='Enable protocol 2 admission')
    parser.add_argument('--prepare-execution-pod-cache', action='store_true',
                        help='Install and describe the node cache before the CI Pod dependencies exist')
    parser.add_argument('--helper-image', help='Digest-pinned Execution Pod base image built with --target pod-base')
    parser.add_argument('--helper-base-abi', choices=('rust', 'python'), default='rust',
                        help='Execution Pod base helper ABI paired with --helper-image (default: rust)')
    parser.add_argument('--base-apply-immediately', action='store_true',
                        help='Apply Execution Pod base changes immediately')
    parser.add_argument('--storage-class', help='Quota-enforcing CSI storage class with Delete reclaim policy')
    parser.add_argument('--proxy-endpoint', help='Internal Egress gateway IP origin')
    parser.add_argument('--proxy-namespace', help='Egress gateway namespace')
    parser.add_argument('--proxy-selector', action='append', default=[], help='Egress gateway label key=value')
    parser.add_argument('--metadata-server-absent', action='store_true',
                        help='Declare this cluster has no metadata server')
    parser.add_argument('--allow-docker', action='store_true', help='Allow Tenant-dedicated Docker Pods')
    args = parser.parse_args()
    if not re.fullmatch(r"aidash-[a-z0-9][a-z0-9-]{0,35}", args.name):
        parser.error("name must begin with aidash- and contain lowercase letters/digits/hyphens")
    if not 1024 <= args.port <= 65535:
        parser.error("port must be between 1024 and 65535")
    if not 1 <= args.idle_seconds <= 1800:
        parser.error("idle-seconds must be between 1 and 1800")
    if args.allow_docker and not args.execution_pods:
        parser.error('--allow-docker requires --execution-pods')
    if args.execution_pods:
        if not args.helper_image or not re.search(r'@sha256:[0-9a-f]{64}$', args.helper_image):
            parser.error('--execution-pods requires a digest-pinned --helper-image')
        if not all((args.storage_class, args.proxy_endpoint, args.proxy_namespace, args.proxy_selector)):
            parser.error('--execution-pods requires storage class, proxy endpoint, namespace and selector')
        selector = {}
        for entry in args.proxy_selector:
            key, separator, value = entry.partition('=')
            if not separator or not key or not value or key in selector:
                parser.error('--proxy-selector requires unique key=value labels')
            selector[key] = value
    executables = {name: shutil.which(name) for name in ("docker", "kind", "kubectl", "helm")}
    if not all(executables.values()):
        parser.error("docker, kind, kubectl and helm must be installed")
    if args.name in run([executables["kind"], "get", "clusters"], capture=True).decode().split():
        parser.error("cluster already exists; refusing to alter it")
    directory = args.directory.expanduser().resolve()
    directory.mkdir(parents=True, mode=0o700, exist_ok=False)
    # Pin the local executable to this installation for restart and PID checks.
    manifest = ROOT / "runner/Cargo.toml"
    run(["cargo", "build", "--locked", "--manifest-path", manifest, "-p", "aidash-runner"])
    metadata = run(["cargo", "metadata", "--no-deps", "--format-version", "1",
                    "--manifest-path", manifest], capture=True)
    target = Path(json.loads(metadata)["target_directory"])
    shutil.copy2(target / "debug/aidash-runner", directory / "aidash-runner")
    kubectl = executables["kubectl"]
    if args.observe_allocations:
        evidence = directory / "allocation-evidence"
        evidence.mkdir(mode=0o700)
        observer = directory / "observe-kubectl"
        # The controller intentionally passes a minimal environment. Bind both
        # executable and capture path in this private wrapper, never via env.
        command = [sys.executable, str(ROOT / "scripts/observe-capability-kubectl.py"),
                   kubectl, str(evidence)]
        write_private(observer, "#!/bin/sh\nexec " +
                      " ".join(shlex.quote(value) for value in command) + ' "$@"\n')
        observer.chmod(0o700)
        kubectl = str(observer)
    write_private(directory / "owner.json", json.dumps({"cluster": args.name, "purpose": "Aidash capability acceptance", "source": str(ROOT)}))
    kubeconfig = directory / "kubeconfig"
    kind_config = directory / "kind.yaml"
    write_private(kind_config, f"""kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
networking:
  disableDefaultCNI: true
  podSubnet: 10.201.0.0/16
nodes:
- role: control-plane
  image: {NODE}
  kubeadmConfigPatches:
  - |
    kind: KubeletConfiguration
    containerLogMaxSize: 10Mi
    containerLogMaxFiles: 2
""")
    run([executables["kind"], "create", "cluster", "--name", args.name,
         "--config", kind_config, "--kubeconfig", kubeconfig])
    kubeconfig.chmod(0o600)
    node = args.name + "-control-plane"
    docker = [executables["docker"], "exec", "-i", node]
    ctr = run(docker + ["sh", "-c", "command -v ctr"], capture=True).decode().strip()
    if not re.fullmatch(r"/[A-Za-z0-9_./+-]+", ctr):
        raise SystemExit("invalid node ctr executable path")
    run(docker + ["test", "-x", ctr])
    ctr_version = run(docker + [ctr, "--version"], capture=True).decode().strip()
    if not ctr_version:
        raise SystemExit("node ctr executable returned no version")
    print(json.dumps({"node_ctr": ctr, "node_ctr_version": ctr_version}), flush=True)
    kube = [executables["kubectl"], "--kubeconfig", kubeconfig]
    chart = run([executables["helm"], "template", "cilium", "cilium", "--repo", "https://helm.cilium.io/",
                 "--version", CILIUM, "--namespace", "kube-system", "--set", "operator.replicas=1",
                 "--set", "ipam.mode=kubernetes", "--set", "kubeProxyReplacement=false",
                 "--set", "securityContext.privileged=true"], capture=True)
    # The chart contains generated certificates. Send it straight to Kubernetes;
    # never persist or print it as an evidence artifact.
    run(kube + ["apply", "-f", "-"], data=chart)
    run(kube + ["-n", "kube-system", "rollout", "status", "daemonset/cilium", "--timeout=240s"])
    run(kube + ["wait", "--for=condition=Ready", "node/" + node, "--timeout=180s"])
    arch = run(docker + ["uname", "-m"], capture=True).decode().strip()
    if arch not in HASHES:
        raise SystemExit("unsupported node architecture")
    archive = directory / "gvisor.tar.bz2"
    url = f"https://storage.googleapis.com/gvisor/releases/release/{GVISOR}/{arch}/gvisor.tar.bz2"
    with urllib.request.urlopen(url, timeout=120) as response:
        archive.write_bytes(response.read())
    if hashlib.sha256(archive.read_bytes()).hexdigest() != HASHES[arch]:
        raise SystemExit("gVisor archive integrity mismatch")
    # Stream directly: Docker cp can write beneath a kind tmpfs mount on some
    # desktop engines. The verified archive already has runsc at its root.
    run(docker + ["tar", "-xf", "-", "-C", "/usr/local/bin"], data=bz2.decompress(archive.read_bytes()))
    run(docker + ["apt-get", "update", "-qq"])
    run(docker + ["apt-get", "install", "-y", "--no-install-recommends", "python3"])
    configuration = b'''from pathlib import Path
Path('/etc/containerd/runsc.toml').write_text('[runsc_config]\\n  platform = "systrap"\\n')
Path('/etc/containerd/runsc-docker.toml').write_text('[runsc_config]\\n  platform = "systrap"\\n  net-raw = "true"\\n')
with Path('/etc/containerd/config.toml').open('a') as f:
 f.write('\\n[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.runsc]\\n runtime_type = "io.containerd.runsc.v1"\\n [plugins."io.containerd.grpc.v1.cri".containerd.runtimes.runsc.options]\\n  TypeUrl = "io.containerd.runsc.v1.options"\\n  ConfigPath = "/etc/containerd/runsc.toml"\\n')
 f.write('\\n[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.runsc-docker]\\n runtime_type = "io.containerd.runsc.v1"\\n [plugins."io.containerd.grpc.v1.cri".containerd.runtimes.runsc-docker.options]\\n  TypeUrl = "io.containerd.runsc.v1.options"\\n  ConfigPath = "/etc/containerd/runsc-docker.toml"\\n')
Path('/opt/aidash').mkdir(exist_ok=True)
'''
    run(docker + ["python3", "-"], data=configuration)
    run(docker + ["systemctl", "restart", "containerd"])
    run(docker + ["test", "-x", ctr])
    # kube-rs locates the guard by Pod selector and uses pods/exec. Install the
    # chart's actual privileged DaemonSet in its own namespace on this kind node.
    guard_tag = "docker.io/library/aidash-guard:" + args.name
    guard_meta = directory / "guard-metadata.json"
    run([executables["docker"], "buildx", "build", "--load", "--provenance=false",
         "--metadata-file", guard_meta, "--target", "control", "--tag", guard_tag,
         "--file", ROOT / "runner/control.Dockerfile", ROOT])
    guard_image = "docker.io/library/aidash-guard@" + json.loads(guard_meta.read_text())["containerimage.digest"]
    run([executables["kind"], "load", "docker-image", "--name", args.name, guard_tag])
    run(docker + [ctr, "-n", "k8s.io", "images", "tag", guard_tag, guard_image])
    run(kube + ["create", "namespace", "aidash-guard"])
    run(kube + ["label", "node", node, "aidash.run/gvisor-installed=true"])
    values = {"deployment": {"id": "aidash://local"}, "existingSecret": "runtime",
              "execution": {"sandboxNamespace": "aidash-sandbox", "paths": {"ctr": ctr},
                            "guard": {"enabled": True, "image": guard_image}}}
    guard = run([executables["helm"], "template", "aidash", ROOT / "deploy/helm/aidash",
                 "--show-only", "templates/execution.yaml", "--kube-version", "1.37.0", "-f", "-"],
                data=json.dumps(values).encode(), capture=True)
    run(kube + ["apply", "-f", "-"], data=guard)
    run(kube + ["-n", "aidash-guard", "rollout", "status", "daemonset/aidash-execution-guard", "--timeout=240s"])
    resources = {"apiVersion": "v1", "kind": "List", "items": [
        {"apiVersion": "node.k8s.io/v1", "kind": "RuntimeClass", "metadata": {"name": "aidash-gvisor"}, "handler": "runsc"},
        {"apiVersion": "node.k8s.io/v1", "kind": "RuntimeClass", "metadata": {"name": "aidash-gvisor-docker"}, "handler": "runsc-docker"},
        {"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": "aidash-sandbox", "labels": {
            "pod-security.kubernetes.io/enforce": "privileged" if args.execution_pods else "restricted",
            "pod-security.kubernetes.io/enforce-version": "v1.34"}}},
    ]}
    run(kube + ["apply", "-f", "-"], data=json.dumps(resources).encode())
    tag = "docker.io/library/aidash-sandbox:" + args.name
    metadata = directory / "image-metadata.json"
    run([executables["docker"], "buildx", "build", "--load", "--provenance=false", "--metadata-file", metadata,
         "--tag", tag, "--file", ROOT / "runner/Dockerfile", ROOT])
    digest = json.loads(metadata.read_text())["containerimage.digest"]
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise SystemExit("invalid built image digest")
    run([executables["kind"], "load", "docker-image", "--name", args.name, tag])
    image = "docker.io/library/aidash-sandbox@" + digest
    run(docker + [ctr, "-n", "k8s.io", "images", "tag", tag, image])
    # Shared with the Rust capability runtime, whose Profile denies unknown fields:
    # Runner-only settings such as host_tasks stay out (the Runner defaults to 512).
    profile = {
        "admission": True, "storage": str(directory / "objects"), "outbound_origins": [],
        "working_bytes": 1073741824, "temporary_bytes": 268435456,
        # A CI kind node cannot place a 2 CPU Pod beside its system Pods; keep
        # the test installation at one CPU so the admission and runtime Pods
        # fit. Production profiles are separate and keep their own sizes.
        "cpu": 1, "memory_bytes": 2147483648, "processes": 128,
        "operation_seconds": 120, "maximum_seconds": 600,
        "idle_seconds": args.idle_seconds, "recovery_seconds": 604800, "grant_seconds": 3600,
        "approval_seconds": 86400, "output_bytes": 8388608, "staging_seconds": 86400,
        "runner": {
            "endpoint": f"https://runner.default.workload.aidash.internal:{args.port}", "image": image,
            "runtime_class": "aidash-gvisor", "namespace": "aidash-sandbox", "journal": str(directory / "journal"),
            "kubectl": kubectl, "kubeconfig": str(kubeconfig), "listen_host": "127.0.0.1", "listen_port": args.port,
            "node_guard": {"namespace": "aidash-guard", "selector": "aidash.run/guard=aidash",
                           "container": "guard", "command": ["/opt/aidash/aidash-node-guard"]},

        },
    }
    # The server accepts command arrays only. Keep Kubernetes discovery in
    # the Runner-only profile, as the chart does for its ConfigMap.
    write_private(directory / "runner-profile.json", json.dumps(profile, indent=2) + "\n")
    del profile["runner"]["node_guard"]
    write_private(directory / "profile.json", json.dumps(profile, indent=2) + "\n")
    cache = {"cache_node": node, "node_cache": "/var/lib/aidash-node-cache/default-aidash"}
    if args.prepare_execution_pod_cache:
        write_private(directory / 'execution-pod-cache.json', json.dumps(cache, indent=2) + '\n')
    if args.execution_pods:
        execution_pods = {'enabled': True, **cache,
                          'helper_image': args.helper_image, 'helper_base_abi': args.helper_base_abi,
                          'storage_class': args.storage_class,
                          'base_apply_immediately': args.base_apply_immediately,
                          'proxy_endpoint': args.proxy_endpoint, 'proxy_namespace': args.proxy_namespace,
                          'proxy_selector': selector, 'docker_runtime_class': 'aidash-gvisor-docker',
                          'allow_docker': args.allow_docker, 'metadata_server_absent': args.metadata_server_absent}
        write_private(directory / 'execution-pods.json', json.dumps(execution_pods, indent=2) + '\n')
    certificates(directory)
    print(json.dumps({"cluster": args.name, "profile": str(directory / "profile.json"), "image": image,
                      "next": f"python3 {ROOT / 'scripts/start-capability-runner.py'} {directory}"}, indent=2))


if __name__ == "__main__":
    main()
