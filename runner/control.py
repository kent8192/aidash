"""Single-writer, durable Kubernetes runner control service.

The journal is a persistent volume owned by whoever runs the Deployment. An exclusive process lock
prevents two controllers from claiming it. Kubernetes object names are derived
from operation UUIDs; recovery observes those objects and never recreates a
missing object after acceptance. No shell command runs on the controller host.
"""
import base64
from contextlib import contextmanager
from datetime import datetime
import fcntl
import hashlib
from http.server import BaseHTTPRequestHandler
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
import time
from urllib.parse import urlsplit, parse_qs
import uuid

# -I excludes the script directory. Only this trusted controller installation
# supplies its journal helpers; sandbox paths and environment imports stay excluded.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from allocation_usage import AllocationJournal, FINALIZER
from runner_journal import Rejected, identity, save, sync_directory
import isolated_profiles as profiles
import runner_log
import workload_tls
from runner_log import get_logger
from execution_pod import (ExecutionPodController, ExecutionPodError, PodStartupWait, preview_ingress_from_legacy,
                           v2_network_policy, v2_preview_ingress, quantity_bytes)

log = get_logger('control')

TERMINAL = {"completed", "cancelled", "failed", "uncertain"}
# A document operation's time follows its work (#1168 decision 6): this start-up
# allowance plus PAGE_SECONDS per page, slide or sheet it declares. The
# allowance covers opening the document and reading its outline, after the
# sandbox has started (START_LIMIT_SECONDS bounds that separately). The server
# computes the same value from the counted pages; see aidash-domain's
# capabilities::extraction.
DOCUMENT_START_SECONDS = 120
PAGE_SECONDS = 30
DOCUMENT_COMMAND = re.compile(r"python -I /opt/aidash/(extract\.py( --count| [1-9][0-9]*)?|render\.py [1-9][0-9]*( [A-Za-z0-9_-]{1,2048})?)")
# Staged originals live on the Runner's state volume and in a disk-backed
# sandbox volume, never in memory; a stage that would pass this share of that
# volume is refused by name, like an Execution Pod command (runner_disk_full).
RUNNER_DISK_LIMIT_PERCENT = 90
# Execution Pod admission re-probes after a failure (#1477).
ADMISSION_RETRY_SECONDS = 10
ADMISSION_RETRY_MAX_SECONDS = 300
# A declared output is one file directly under /work.
OUTPUT_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
# The collector returns at most this much of a file per read.
OUTPUT_PART = 4194304
# Both image generations implement the same evidence contract. A successful
# local TCP connection is the positive control for the image's denied connects.
PROBE_BOOTSTRAP = """
import resource, runpy, socket, sys
from pathlib import Path

limit = int(sys.argv.pop())
resource.setrlimit(resource.RLIMIT_NPROC, (limit, limit))
with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    listener.listen(1)
    with socket.create_connection(listener.getsockname(), timeout=2):
        listener.accept()[0].close()
probe = Path('/opt/aidash/admission_probe.py')
runpy.run_path(str(probe if probe.exists() else probe.with_name('probe.py')), run_name='__main__')
"""
PROBE_PROTOCOL = "aidash-admission-probe/2"
# Disposable admission Pods carry this label with the Runner instance. A durable
# `<pod name>.admission` record names each one from before its creation until
# Kubernetes confirms its deletion, so startup can retire one a restart orphaned.
ADMISSION_LABEL = "aidash-admission-probe"
ALLOCATION_OBSERVATION_ATTEMPTS = 5
STOP_WATCH_SECONDS = 1800
# Bounds retries of a failing start. Execution Pod readiness has its own
# 1800 s wait for scheduling and image pull in execution_pod.py. Uploading
# files before dispatch does not count against the retry window (#709).
START_LIMIT_SECONDS = 120
# The longest command one argv string carries: half of Linux MAX_ARG_STRLEN
# (128 KiB), as the server's COMMAND_BYTES (#1168 decision 11).
COMMAND_BYTES = 65536
DEFAULT_UNCERTAIN_RETENTION_SECONDS = 86400


class SandboxGone(Rejected):
    """A successful Kubernetes observation found the original Pod absent."""

    def __init__(self):
        super().__init__(409, 'original sandbox is absent or replaced')


class StartupIdentityMismatch(Exception):
    """A different sandbox or input was observed before dispatch."""


def scratch_resource_name(scratch_space_id):
    """Derive a stable Kubernetes DNS label without exposing the opaque ID."""
    if not isinstance(scratch_space_id, str) or not scratch_space_id:
        raise ValueError("scratch_space_id must be a nonempty string")
    return "scratch-" + hashlib.sha256(scratch_space_id.encode("utf-8")).hexdigest()[:48]


def termination_time(terminated, started_at, observed):
    """When a command stopped, for charging a Check's runtime. The controller
    polls, so `observed` can trail the stop, for example after a restart.
    Kubernetes records `finishedAt` in whole seconds, so the stop came before
    `finishedAt` + 1: cap the observation there. A missing or unparseable
    `finishedAt`, or one the clocks put before the start, leaves `observed`.
    This is an upper bound for charging only; whether the Check timed out is
    the collector's `deadline_expired`."""
    try:
        finished = datetime.fromisoformat(terminated["finishedAt"].replace("Z", "+00:00")).timestamp()
    except (KeyError, TypeError, ValueError, AttributeError):
        return observed
    if started_at is not None and finished + 1 < started_at:
        return observed
    return min(observed, finished + 1)


def cell_termination_time(terminated, started_at, observed):
    """Return a bound only when Kubernetes supplied a usable termination time."""
    try:
        finished = datetime.fromisoformat(terminated['finishedAt'].replace('Z', '+00:00')).timestamp()
    except (KeyError, TypeError, ValueError, AttributeError):
        return None
    if started_at is not None and finished + 1 < started_at:
        return None
    # A whole-second Kubernetes timestamp is a lower bound on the stop.
    # Only that bound can prove the cell reached its deadline.
    return min(observed, finished)


def cell_timed_out(record):
    """Use stop evidence; a late observation alone cannot establish a timeout."""
    if isinstance(record.get('cell_deadline_expired'), bool):
        return record['cell_deadline_expired']
    stopped_at, running_at = record.get('cell_stopped_at'), record.get('running_at')
    return stopped_at is not None and running_at is not None and stopped_at >= running_at + record['request']['seconds']


def settled(record):
    """No writer can still be running: terminal, with termination proven or frozen."""
    return record['status'] in TERMINAL and bool(record.get('termination_confirmed') or record.get('writer_frozen'))


class ActivityAggregate:
    """Aggregate of the operation journal for /v1/activity.

    The journal keeps every operation file for the life of the volume (an
    acknowledgement clears the payload, never the file), so deriving activity from
    the files costs more with each operation ever run. This keeps only the IDs of
    unsettled operations and the latest completion time, updated whenever a record
    is saved, so a read is independent of how many operations are retained.
    Callers serialize updates with the Runner's lock."""

    def __init__(self):
        self.unsettled = set()
        self.last_completed = 0

    def track(self, operation, record):
        if settled(record):
            self.unsettled.discard(operation)
        else:
            self.unsettled.add(operation)
        self.last_completed = max(self.last_completed, record.get('finished_at', 0))


class Runner(AllocationJournal):
    # Set once the startup isolation proof passes. Without it the Runner takes
    # no new work. Dispatched commands retain their watchers and stop paths.
    proven = False
    _pending_admission_probe = None

    def __init__(self, config):
        self.config = config
        retention = config.get('uncertain_retention_seconds', DEFAULT_UNCERTAIN_RETENTION_SECONDS)
        if type(retention) is not int or retention < 1:
            raise ValueError('uncertain output retention must be a positive integer')
        self.root = Path(config["journal"])
        self.root.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.owner = (self.root / "owner.lock").open("a")
        fcntl.flock(self.owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.lock = threading.RLock()
        self.active = set()
        execution_config = {'namespace': config['namespace'], 'runtime_class': config['runtime_class'],
                            'processes': config.get('processes', 128), 'host_tasks': config.get('host_tasks', 512),
                            'output_bytes': config.get('output_bytes', 8388608),
                            'node_selector': config.get('node_selector', {}),
                            'tolerations': config.get('tolerations', [])}
        execution_config_path = os.environ.get('AIDASH_EXECUTION_POD_CONFIG')
        if execution_config_path:
            supplied = json.loads(Path(execution_config_path).read_bytes())
            if not isinstance(supplied, dict) or {'namespace', 'runtime_class', 'processes', 'host_tasks', 'node_selector', 'tolerations'} & supplied.keys():
                raise ValueError('invalid Execution Pod configuration overrides')
            execution_config.update(supplied)
        execution_config['node_guard_enabled'] = bool(config.get('node_guard'))
        self.execution_pods = ExecutionPodController(self, execution_config)
        # Seeded by recover() before requests are served.
        self.aggregate = ActivityAggregate()

        identity_path = self.root / "instance"
        fresh_instance = not identity_path.exists()
        if fresh_instance:
            save(identity_path, str(uuid.uuid4()))
        self.instance = json.loads(identity_path.read_bytes())
        self.initialize_allocations(fresh_instance=fresh_instance)
        # A Kubernetes namespace is an RFC 1123 label, which may be one character.
        if not re.fullmatch(r"[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?", config["namespace"]):
            raise ValueError("invalid dedicated namespace")
        if not re.search(r"@sha256:[0-9a-f]{64}$", config["image"]):
            raise ValueError("runner image must be digest pinned")
        self.command = [config["kubectl"]]
        if config.get('kubeconfig'):
            self.command += ['--kubeconfig', config['kubeconfig']]
        self.command += ['--namespace', config['namespace']]
        self.environment = {"PATH": os.defpath, "HOME": str(self.root)}
        # kubectl's in-cluster authentication needs these coordinates and the
        # mounted ServiceAccount token. Never inherit unrelated credentials.
        for key in ('KUBERNETES_SERVICE_HOST', 'KUBERNETES_SERVICE_PORT'):
            if key in os.environ:
                self.environment[key] = os.environ[key]
        try:
            self.retire_admission_pods()
        except Exception as failure:
            log.warning(f"Admission Pod retirement failed: {failure}")
        self.verify_admission()
        try:
            self.retire_admission_probes()
        except Exception as failure:
            log.warning(f"Admission probe retirement failed: {failure}")
        self.recover(resume=self.proven)
        self.external_agent_jobs = None
        if config.get('external_agent_jobs'):
            from external_agent_jobs import ExternalAgentJobs
            self.external_agent_jobs = ExternalAgentJobs(self, config['external_agent_jobs'])
        from task_pods import TaskPods
        self.task_pods = TaskPods(self)
        self.task_admission_waiting = False
        if self.proven:
            self.activate_execution_pods()
            if self.execution_pods.config.get('enabled') and not self.execution_pods.admitted:
                threading.Thread(target=self.retry_task_admission, daemon=True).start()
        self.task_pods.start_monitor()
        threading.Thread(target=self.allocation_loop, daemon=True).start()
        threading.Thread(target=self.uncertain_output_loop, daemon=True).start()
        threading.Thread(target=self.reader_sweep_loop, daemon=True).start()

    def verify_admission(self):
        """Revoke both profiles before checking the shared isolation boundary."""
        self.execution_pods.admitted = False
        self.proven = self.verified = self.python_verified = False
        self.probe = None
        try:
            runtime = self.kube_json(["get", "runtimeclass", self.config["runtime_class"], "-o", "json"])
            if runtime["handler"] != "runsc":
                raise ValueError("verified runsc runtime class required")
            self.ensure_network_policy()
            self.ensure_v2_network_policy()
            report = self.verify_isolation()
            self.verify_freeze()
            self.probe = report
            self.proven = self.verified = self.python_verified = True
        except Exception as failure:
            detail = str(failure) or type(failure).__name__
            self.execution_pods.admission_error = 'Runner isolation proof failed: ' + detail
            log.warning(f"Deployment Administrator: isolation proof failed, so new work is refused: {detail}")

    def operation_files(self):
        for path in self.root.glob("*.json"):
            if not path.name.startswith(("area-", "session-")):
                yield path

    def recover(self, resume=True):
        """Seed the activity aggregate and resume interrupted work in one journal
        scan at startup, never per request. Each record is tracked before its work
        restarts, so no later update of it can be overwritten by this read. Without
        a proof, supervise dispatched writers but never publish a new command."""
        for path in self.operation_files():
            record = json.loads(path.read_bytes())
            with self.lock:
                self.aggregate.track(path.stem, record)
            if record.get('output_harvested') and record['status'] in TERMINAL:
                self.allocation_harvested(record, idle=record['status'] != 'uncertain' and record.get('writer_frozen') is True)
            if (resume or record.get("executed")) and record["status"] not in TERMINAL and record["status"] != "awaiting_files":
                self.start(record["operation_id"])

    def reader_sweep_loop(self):
        """Remove finished checkpoint readers now and every five minutes (#1411)."""
        while True:
            if self.execution_pods.config.get('enabled'):
                try:
                    self.execution_pods.sweep_finished_readers()
                except Exception as failure:
                    print('Checkpoint reader sweep failed: ' + (str(failure) or type(failure).__name__),
                          file=sys.stderr, flush=True)
            time.sleep(300)

    def uncertain_output_loop(self):
        while True:
            self.sweep_uncertain_output()
            time.sleep(30)

    def sweep_uncertain_output(self):
        for path in self.operation_files():
            try:
                record = json.loads(path.read_bytes())
                if self.release_collected(record):
                    continue
                if record.get('startup_cleanup_pending'):
                    self.cleanup_failed_start(record)
                    continue
                if (record.get('status') != 'uncertain' or not record.get('termination_confirmed')
                        or record.get('output_harvested') or record.get('acknowledged')
                        or record.get('request', {}).get('kind') not in ('shell', 'python', 'journal', profiles.DOCUMENT)):
                    continue
                operation = record['operation_id']
                with self.lock:
                    if operation in self.active:
                        continue
                    record = self.get(operation)
                    if (record.get('status') != 'uncertain' or not record.get('termination_confirmed')
                            or record.get('output_harvested') or record.get('acknowledged')):
                        continue
                    self.active.add(operation)
                try:
                    since = record.get('uncertain_at')
                    if since is None:
                        since = time.time()
                        record = self.update(operation, uncertain_at=since)
                    if time.time() < since + self.config.get('uncertain_retention_seconds', DEFAULT_UNCERTAIN_RETENTION_SECONDS):
                        try:
                            self.harvest_stopped_output(record)
                        except Exception:
                            try:
                                pod = self.pod(record.get('pod_operation', operation))
                            except SandboxGone:
                                pod = None
                            if pod is not None:
                                raise
                            self.update(operation, output_harvested=True, output_discarded=True, files=[],
                                        error={'code':'SANDBOX_LOST', 'message':"Sandbox is gone and command output may be incomplete."})
                    else:
                        self.allocation_harvested(record)
                        self.close_allocation(record)
                        try:
                            pod = self.pod(record.get('pod_operation', operation))
                        except SandboxGone:
                            pod = None
                        if pod is None or pod.get('metadata', {}).get('uid') != record.get('pod_uid'):
                            record = self.update(operation, output_discarded=True, output_harvested=True,
                                                 files=[], displays=[], truncated=True)
                            proof = self.output_digest(record)
                            if record.get('profile') == profiles.DOCUMENT:
                                continue  # Only the caller may acknowledge a document.
                            self.update(operation, acknowledged=True, acknowledged_output_digest=proof)
                            log.warning(f"Deployment Administrator: discarded unreadable output for {operation}")
                finally:
                    with self.lock:
                        self.active.discard(operation)
            except Exception as error:
                log.warning(f"Uncertain output recovery {path.stem}: {error}")

    @contextmanager
    def admission_pod(self, command, *, writer=False):
        # node_guard binds execution containers by the operation- name prefix,
        # pinned image, Pod UID and container ID. No operation journal is created.
        name = self.pod_name(str(uuid.uuid4()))
        area = str(uuid.uuid4())
        owner = self.admission_owner(name)
        ownership = dict(name=name, area_id=area, instance=self.instance, pod_uid=None)
        profile = self.config
        limits = {"cpu": str(profile["cpu"]), "memory": str(profile["memory_bytes"])}
        volumes = [("work", "/work", profile["working_bytes"]), ("temp", "/tmp", profile["temporary_bytes"])]
        worker = {
            "name": "execution", "image": profile["image"], "command": command,
            "securityContext": {"runAsNonRoot": True, "runAsUser": 10000, "runAsGroup": 10000,
                                "allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                                "capabilities": {"drop": ["ALL"]}, "seccompProfile": {"type": "RuntimeDefault"}},
            "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}, "limits": limits},
            "volumeMounts": [{"name": key, "mountPath": path} for key, path, _ in volumes]}
        if writer:
            worker["readinessProbe"] = {"exec": {"command": ["test", "-s", "/work/tick"]}, "periodSeconds": 1}
        manifest = {
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": name, "labels": {"aidash-sandbox": "true", "aidash-area": area,
                                                  ADMISSION_LABEL: self.instance}},
            "spec": {"runtimeClassName": profile["runtime_class"], "restartPolicy": "Never",
                     "activeDeadlineSeconds": 150, "terminationGracePeriodSeconds": 1,
                     "automountServiceAccountToken": False, "enableServiceLinks": False,
                     "hostNetwork": False, "hostPID": False, "hostIPC": False,
                     "dnsPolicy": "None", "dnsConfig": {"nameservers": ["127.0.0.1"]},
                     "nodeSelector": profile.get("node_selector", {}), "tolerations": profile.get("tolerations", []),
                     "securityContext": {"fsGroup": 10000}, "resources": {"limits": limits},
                     "containers": [worker], "volumes": [
                         {"name": key, "emptyDir": {"medium": "Memory", "sizeLimit": str(size)}}
                         for key, _, size in volumes]}}
        # Record ownership before the Pod can exist: a crash after create must
        # still leave startup a record naming it.
        save(owner, ownership)
        uid = None
        try:
            created = self.kube_json(["create", "-f", "-", "-o", "json"], json.dumps(manifest).encode())
            uid = created["metadata"]["uid"]
            save(owner, dict(ownership, pod_uid=uid))
            self.kube(["wait", "--for=condition=Ready", "pod/" + name, "--timeout=60s"], timeout=70)
            pod = self.kube_json(["get", "pod", name, "-o", "json"])
            if (pod["metadata"]["uid"] != created["metadata"]["uid"]
                    or pod["spec"]["runtimeClassName"] != profile["runtime_class"]
                    or [c["image"] for c in pod["spec"]["containers"]] != [profile["image"]]):
                raise RuntimeError("admission Pod identity changed")
            status = next(s for s in pod["status"]["containerStatuses"] if s["name"] == "execution")
            binding = dict(area_id=area, epoch=1, pod_uid=pod["metadata"]["uid"],
                           container_id=status["containerID"].split("://", 1)[1],
                           cluster_node=pod["spec"]["nodeName"], image=profile["image"])
            try:
                yield name, binding
            finally:
                if self.guard(binding, "terminate").get("termination_confirmed") is not True:
                    raise RuntimeError("admission Pod termination unconfirmed")
        finally:
            # A failure keeps the record, so the next startup retries.
            self.delete_admission_pod(name, uid, area)
            owner.unlink(missing_ok=True)
            sync_directory(self.root)

    def admission_owner(self, name):
        return self.root / (name + ".admission")

    def live_admission_pod(self, name):
        found = self.kube(["get", "pod", name, "-o", "json", "--ignore-not-found"]).stdout
        return json.loads(found) if found.strip() else None

    def delete_admission_pod(self, name, uid, area):
        """Delete one admission Pod incarnation and wait until it is gone.

        Kubernetes checks the UID precondition atomically, so a replacement that
        took the name after our Pod disappeared is never deleted. Without a
        recorded UID (create did not return), only a live Pod with this Runner's
        label and area is ours, and its UID becomes the precondition."""
        if uid is None:
            pod = self.live_admission_pod(name)
            labels = pod.get("metadata", {}).get("labels", {}) if pod else {}
            if not (pod and labels.get(ADMISSION_LABEL) == self.instance and labels.get("aidash-area") == area):
                return
            uid = pod["metadata"]["uid"]
        path = "/api/v1/namespaces/" + self.config["namespace"] + "/pods/" + name
        try:
            self.kube(["delete", "--raw", path, "-f", "-"], json.dumps({"preconditions": {"uid": uid}}).encode(),
                      check=True)
        except Exception:
            current = self.live_admission_pod(name)
            if current and current["metadata"]["uid"] == uid:
                raise
            return  # Already gone, or the name now belongs to another Pod.
        # The object stays until the kubelet stopped every container.
        deadline = time.monotonic() + 60
        while (current := self.live_admission_pod(name)) and current["metadata"]["uid"] == uid:
            if time.monotonic() > deadline:
                raise RuntimeError("admission Pod deletion unconfirmed")
            time.sleep(1)

    def retire_admission_pods(self):
        """Delete disposable admission Pods a crash or restart left behind. They
        have no operation journal and no finalizer, so only their ownership
        record names them. Delete only the exact Pod the record names: same
        name, this Runner's label and area, and the recorded UID once known,
        with that UID as the deletion precondition.
        Operation Pods are never selected. A record stays until a waited
        deletion confirms the Pod is gone, and a failure is retried at the next
        startup."""
        for owner in sorted(self.root.glob("operation-*.admission")):
            record = json.loads(owner.read_bytes())
            name = record["name"]
            if owner != self.admission_owner(name) or record.get("instance") != self.instance:
                log.warning(f"Deployment Administrator: ignoring unexpected admission record {owner.name}")
                continue
            pod = self.live_admission_pod(name)
            labels = pod.get("metadata", {}).get("labels", {}) if pod else {}
            if (pod and labels.get(ADMISSION_LABEL) == self.instance and labels.get("aidash-area") == record["area_id"]
                    and record.get("pod_uid") in (None, pod["metadata"]["uid"])):
                # The verified UID, so a replacement created meanwhile survives.
                self.delete_admission_pod(name, pod["metadata"]["uid"], record["area_id"])
            # Absent, or another object under the name: the recorded Pod is gone.
            owner.unlink()
            sync_directory(self.root)

    def verify_isolation(self):
        from node_guard import filesystem_capacity

        profile = self.config
        limits = {key: profile[key] for key in ("cpu", "memory_bytes", "processes", "working_bytes", "temporary_bytes")}
        limits["host_tasks"] = profile.get("host_tasks", 512)
        with self.admission_pod(["python", "-I", "-c", "import time; time.sleep(150)"]) as (name, binding):
            resources = self.guard(binding, "limits", **limits)
            # Start the fork burst only after the guard has installed pids.max.
            result = self.kube(["exec", name, "-c", "execution", "--", "python", "-I", "-c", PROBE_BOOTSTRAP,
                                str(limits["working_bytes"]), str(limits["temporary_bytes"]), str(limits["processes"])])
            report = json.loads(result.stdout)
            if report.get("protocol") != PROBE_PROTOCOL:
                raise RuntimeError(f"sandbox image admission probe is not {PROBE_PROTOCOL}; rebuild it from a compatible source")
            page = report.get("physical_page_size")
            expected = dict(limits, swap_bytes=0)
            for key in ("working_bytes", "temporary_bytes"):
                expected[key] = filesystem_capacity(limits[key], page)
            if ("gvisor" not in report["kernel"].lower() or report["uid"] != 10000
                    or page & (page - 1)
                    or any(value is not True for value in report["egress_denied"].values())
                    or report["process_limit"] != limits["processes"]
                    or report.get("guest_capacity_verified") != max(1, limits["processes"] - 16)
                    or any(resources.get(key) != value for key, value in expected.items())
                    or any(report.get(key) is not True for key in (
                        "fork_denied", "service_account_absent", "host_sockets_absent", "root_read_only"))
                    or any(report["disk_enforced"].get(key) is not True for key in ("/work", "/tmp"))
                    or any(report["egress_denied"].get(key) is not True for key in ("1.1.1.1", "169.254.169.254"))):
                raise RuntimeError("isolation evidence does not match the execution profile")
        return dict(report, resources=resources)

    def retire_admission_probes(self):
        """A startup probe that failed before termination was confirmed stays
        terminal `uncertain`, and activity would count it as busy forever. It runs
        only the Runner's own probe in a private area, so once Kubernetes confirms
        its Pod is gone (graceful deletion completes only after the kubelet stops
        every container) no writer remains. A Pod that cannot be removed keeps the
        record busy: activity stays fail-closed."""
        for path in self.operation_files():
            record = json.loads(path.read_bytes())
            if (not record.get("admission_probe") or record["status"] not in TERMINAL
                    or record.get("termination_confirmed") or record.get("writer_frozen")):
                continue
            operation = record["operation_id"]
            self.kube(["delete", "pod", self.pod_name(operation), "--ignore-not-found", "--wait=true", "--timeout=60s"],
                      timeout=70, check=False)
            if self.pod(operation) is None:
                self.update(operation, termination_confirmed=True)

    def verify_freeze(self):
        writer = """
import os, time
while True:
    with open('/work/next', 'w') as tick:
        tick.write(str(time.monotonic_ns()))
    os.replace('/work/next', '/work/tick')
    time.sleep(.01)
"""
        with self.admission_pod(["python", "-I", "-c", writer], writer=True) as (_, binding):
            if self.guard(binding, "freeze", idle_seconds=30).get("writer_frozen") is not True:
                raise RuntimeError("writer freeze unconfirmed")
            first = self.guard(binding, "read", path="tick", offset=0)["data"]
            time.sleep(.3)
            second = self.guard(binding, "read", path="tick", offset=0)["data"]
            if not base64.b64decode(first, validate=True).isdigit() or first != second:
                raise RuntimeError("gVisor freeze did not stop the writer")

    def prepare_helper_exec(self, arguments):
        from helper_transport import dispatch
        return dispatch(arguments, self.kube_json)

    def kube(self, arguments, data=None, timeout=45, check=True):
        arguments, bundle = self.prepare_helper_exec(arguments)
        if bundle:
            data = bundle + (data or b'')
        result = subprocess.run(self.command + arguments, input=data, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, env=self.environment, timeout=timeout)
        if check and result.returncode:
            raise RuntimeError(result.stderr.decode(errors="replace")[-2000:])
        return result

    def kube_file(self, arguments, source=None, destination=None, timeout=45):
        """Attach a bounded file stream to the fixed ACP helper."""
        return subprocess.run(self.command + arguments, stdin=source or subprocess.DEVNULL, stdout=destination or subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, env=self.environment, timeout=timeout, check=True)

    def kube_stream(self, arguments, request, destination, relay, timeout=45):
        """Run the fixed ACP helper with stdin kept open after the job line.

        Every stdout line goes to `destination` except permission requests,
        which go to `relay.request(frame)`. `relay.opened(send)` hands over the
        function that writes one answer line to the helper's stdin, and
        `relay.closed()` is called when the helper ends.
        """
        proc = subprocess.Popen(self.command + arguments, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, env=self.environment)
        stdin_lock = threading.Lock()

        def send(line):
            with stdin_lock:
                proc.stdin.write(line + b'\n')
                proc.stdin.flush()

        watchdog = threading.Timer(timeout, proc.kill)
        watchdog.daemon = True
        watchdog.start()
        try:
            relay.opened(send)
            send(request)
            for line in iter(lambda: proc.stdout.readline(8 * 1048576 + 1), b''):
                frame = relay.frame(line)
                if frame is None:
                    destination.write(line)
                else:
                    relay.request(frame)
            proc.wait()
        finally:
            watchdog.cancel()
            relay.closed()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            for stream in (proc.stdin, proc.stdout):
                try:
                    stream.close()
                except OSError:
                    pass
        if proc.returncode:
            raise subprocess.CalledProcessError(proc.returncode, arguments)

    def kube_json(self, arguments, data=None):
        return json.loads(self.kube(arguments, data).stdout)

    def ensure_network_policy(self):
        journal = {"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
                   "metadata": {"name": "aidash-journal-deny", "namespace": self.config["namespace"]},
                   "spec": {"podSelector": {"matchLabels": {"aidash-sandbox": "true", "aidash-journal": "true"}},
                            "policyTypes": ["Ingress", "Egress"], "ingress": [], "egress": []}}
        self.kube(["apply", "-f", "-"], json.dumps(journal).encode())
        policy = {"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
                  "metadata": {"name": "aidash-deny", "namespace": self.config["namespace"]},
                  "spec": {"podSelector": {"matchLabels": {"aidash-sandbox": "true"},
                                           "matchExpressions": [{"key": "aidash-v2", "operator": "DoesNotExist"},
                                                                {"key": "aidash-journal", "operator": "DoesNotExist"}]},
                           "policyTypes": ["Ingress", "Egress"], "ingress": [], "egress": []}}
        self.kube(["apply", "-f", "-"], json.dumps(policy).encode())

    def ensure_v2_network_policy(self):
        with self.lock:
            config = dict(self.execution_pods.config)
            for key in ('preview_port', 'preview_namespace', 'preview_selector', 'handover_port'):
                config.pop(key, None)
            observed = self.kube(['get', 'networkpolicies', '-o', 'json'])
            preview = preview_ingress_from_legacy(json.loads(observed.stdout)['items'])
            if preview:
                config.update(preview)
            if config.get('proxy_endpoint'):
                policy = v2_network_policy(config)
            else:
                policy = {'apiVersion': 'networking.k8s.io/v1', 'kind': 'NetworkPolicy',
                          'metadata': {'name': 'aidash-v2-egress', 'namespace': self.config['namespace']},
                          'spec': {'podSelector': {'matchLabels': {'aidash-sandbox': 'true', 'aidash-v2': 'true'}},
                                   'policyTypes': ['Ingress', 'Egress'], 'ingress': v2_preview_ingress(config), 'egress': []}}
            self.kube(['apply', '-f', '-'], json.dumps(policy).encode())
            for key in ('preview_port', 'preview_namespace', 'preview_selector', 'handover_port'):
                self.execution_pods.config.pop(key, None)
                if key in config:
                    self.execution_pods.config[key] = config[key]

    def retry_task_admission(self):
        """Probe again until admission passes (#1477). A failure at startup may be
        a dependency that is not ready yet, such as the egress gateway, so every
        failure is retried; nothing is accepted until a probe passes. A full node
        cache keeps the short pace; other failures back off to five minutes."""
        delay = ADMISSION_RETRY_SECONDS
        while self.execution_pods.config.get('enabled') and not self.execution_pods.admitted:
            time.sleep(delay)
            if not self.proven:
                return
            self.activate_execution_pods()
            delay = (ADMISSION_RETRY_SECONDS if self.task_admission_waiting
                     else min(delay * 2, ADMISSION_RETRY_MAX_SECONDS))

    def _cleanup_admission_probe(self):
        from task_pods import allocation_key

        if self._pending_admission_probe is None:
            return
        controller, binding = self._pending_admission_probe
        try:
            controller.delete(allocation_key(binding))
            self.task_pods.forget(binding)
        except Exception as failure:
            detail = str(failure) or type(failure).__name__
            raise RuntimeError('admission cleanup failed: ' + detail) from failure
        self._pending_admission_probe = None

    def activate_execution_pods(self):
        """Enable Task Pods after a disposable placement passes admission."""
        config = self.execution_pods.config
        if not config.get('enabled'):
            self.execution_pods.admission_error = 'Execution Pods are disabled'
            return
        self.execution_pods.admitted = False
        if not self.proven:
            return
        from helper_protocol import release
        from task_layer import EMPTY_MANIFEST
        from task_pods import allocation_key, select_image_source
        try:
            # Finish retiring the previous probe before allocating any new resources.
            self._cleanup_admission_probe()
            release(config)
            config['resolved_image_source'] = select_image_source(self, config)
            self.execution_pods.sweep_canaries()
            if config.get('allow_docker'):
                runtime = self.kube_json(['get', 'runtimeclass', config['docker_runtime_class'], '-o', 'json'])
                if runtime.get('handler') != 'runsc-docker':
                    raise ValueError('Docker RuntimeClass does not use the verified raw-socket handler')
        except Exception as failure:
            self.task_admission_waiting = False
            self.execution_pods.admitted = False
            self.execution_pods.admission_error = str(failure) or type(failure).__name__
            log.warning('Execution Pod admission failed: ' + self.execution_pods.admission_error)
            return
        for attempt in range(3):
            allocation = str(uuid.uuid4())
            binding = dict(pod_id=allocation, layer_id=allocation, task_id=str(uuid.uuid4()),
                           pod_generation=1, task_generation=1, scratch_space_id=str(uuid.uuid4()),
                           base_manifest=EMPTY_MANIFEST, manifest_bytes=2)
            scratch_id = allocation_key(binding)
            error = None
            cache_full = False
            # Missing storage does not come back within the quick retries (#1832).
            storage_down = False
            try:
                settings = {'scratch_space_id': scratch_id, 'image': self.config['image'],
                            'cpu': min(self.config.get('cpu', 2), 2),
                            'memory_bytes': min(self.config.get('memory_bytes', 2 << 30), 2 << 30),
                            'capacity_bytes': config.get('admission_capacity_bytes', 5 << 30),
                            'docker_enabled': False}
                # The disposable startup admission precedes the server's lease loop.
                controller = self.task_pods.controller(binding)
                self._pending_admission_probe = controller, binding
                self.task_pods.deadlines[(allocation, 1)] = int(time.time()) + 1900
                controller.admitted = True  # Only the disposable probe may run before admission.
                deadline = time.monotonic() + 300
                while True:
                    try:
                        controller.ensure(dict(settings, placement=binding, _admission=True))
                        break
                    except PodStartupWait as wait:
                        if wait.code != 'startup_timeout' or time.monotonic() >= deadline:
                            raise
                        # Retain a healthy probe's Pod while the image-root copy finishes.
                        time.sleep(1)
            except Exception as failure:
                error = str(failure) or type(failure).__name__
                code = failure.code if isinstance(failure, ExecutionPodError) else None
                cache_full = code == 'node_cache_full'
                storage_down = code == 'volume_unprovisionable'
            try:
                self._cleanup_admission_probe()
            except RuntimeError as failure:
                cache_full = False
                error = (error + '; ' if error else '') + str(failure)
                break
            if not error or cache_full or storage_down:
                break
            if attempt < 2:
                time.sleep(10)
        self.task_admission_waiting = cache_full
        self.execution_pods.admitted = self.proven and error is None
        self.execution_pods.admission_error = error
        if error:
            log.warning('Execution Pod admission failed: ' + error)

    def path(self, operation):
        return self.root / f"{identity(operation)}.json"

    def get(self, operation):
        with self.lock:
            try:
                return json.loads(self.path(operation).read_bytes())
            except FileNotFoundError:
                raise Rejected(404, "operation unavailable") from None

    def update(self, operation, **changes):
        with self.lock:
            record = self.get(operation)
            record.update(changes)
            if (record.get('profile') and record['status'] in TERMINAL and not record.get('acknowledged')
                    and ('status' in changes or changes.get('output_harvested'))):
                record['result_digest'] = profiles.result_digest(record)
            save(self.path(operation), record)
            self.aggregate.track(operation, record)
            return record

    def public(self, record):
        public = {k: v for k, v in record.items() if k not in ("request", "pod_uid")}
        if record.get('status') not in TERMINAL and isinstance(record.get('stdout'), str):
            try:
                data = base64.b64decode(record['stdout'], validate=True)
                if len(data) > 16384:
                    data = data[:16384]
                    public.update(stdout=base64.b64encode(data).decode(), truncated=True)
            except ValueError:
                pass
        if record.get('status') == 'uncertain' and record.get('output_harvested') is True and not record.get('acknowledged'):
            public['output_digest'] = self.output_digest(record)
        return public

    def output_digest(self, record):
        snapshot = {key: record.get(key) for key in ('operation_id', 'digest', 'stdout', 'files', 'displays', 'truncated')}
        snapshot['runner_instance'] = self.instance
        return hashlib.sha256(json.dumps(snapshot, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode()).hexdigest()

    def accept(self, request, *, isolated=None):
        if not self.proven:
            raise Rejected(503, "runner isolation is not proven; new work is refused")
        kind = request.get("kind")
        optional = ({"session_id", "usage_tenant"} | ({"runner_instance"} if kind == "journal" else set())
                    | ({"outputs", "work_units", "release_on_ack"} if kind in ("shell", profiles.DOCUMENT) else set()))
        if set(request) - optional != {"operation_id", "area_id", "epoch", "digest", "kind", "code", "seconds", "files"}:
            raise Rejected(400, "invalid runner contract")
        if (not isinstance(request.get("usage_tenant"), str) or not request["usage_tenant"] or len(request["usage_tenant"].encode()) > 255):
            raise Rejected(400, "native allocation usage context required")
        operation, area = identity(request["operation_id"]), identity(request["area_id"])
        if kind == "journal" and request.get("runner_instance") != self.instance:
            raise Rejected(409, "Journal Query runner instance changed")
        # Agent commands, Python cells and Live previews run in Execution Pods
        # through /v2 (#745). "shell" stays for Reference extraction.
        allowed = ("shell", "journal") if isolated is None else ("journal", profiles.DOCUMENT)
        if kind not in allowed or not isinstance(request["code"], str):
            raise Rejected(400, "invalid command kind")
        # Half of Linux MAX_ARG_STRLEN (128 KiB), as the server's COMMAND_BYTES (#1168).
        if len(request["code"].encode()) > COMMAND_BYTES:
            raise Rejected(400, "command byte limit")
        # A shell operation may name files it writes under /work for the caller
        # to fetch in parts after it ends: extracted text and page images (#1168).
        outputs = request.get("outputs", [])
        if (not isinstance(outputs, list) or len(outputs) > 4 or len(set(outputs)) != len(outputs)
                or not all(isinstance(name, str) and OUTPUT_NAME.fullmatch(name) for name in outputs)):
            raise Rejected(400, "invalid output names")
        if not isinstance(request["epoch"], int) or request["epoch"] < 1:
            raise Rejected(400, "invalid epoch")
        maximum = self.config["maximum_seconds"]
        # Fixed document programs retain the page budget from the server.
        if kind == profiles.DOCUMENT:
            action = isolated['document']
            mode = action.get('mode')
            if action['kind'] == 'extract' and type(mode) is int:
                maximum = max(maximum, mode + PAGE_SECONDS)
            elif action['kind'] in ('extract', 'render'):
                maximum = max(maximum, DOCUMENT_START_SECONDS + PAGE_SECONDS)
        units = request.get("work_units")
        if units is not None:
            # Only the fixed extractor and renderer over one staged document may
            # ask for time by their pages; any other command keeps the maximum.
            if (type(units) is not int or units < 0 or not DOCUMENT_COMMAND.fullmatch(request["code"])
                    or [f.get("scope") for f in request["files"]] != ["references"]):
                raise Rejected(400, "invalid work units")
            # A document operation is allowed the time its declared work needs.
            maximum = max(maximum, DOCUMENT_START_SECONDS + units * PAGE_SECONDS)
        if not isinstance(request["seconds"], int) or not 1 <= request["seconds"] <= maximum:
            raise Rejected(400, "operation time limit")
        if request.get("release_on_ack", False) is not True and "release_on_ack" in request:
            raise Rejected(400, "invalid release flag")
        session = None
        if request["kind"] == "journal":
            if not self.config.get("node_guard"):
                raise Rejected(409, "PYTHON_RUNTIME_UNAVAILABLE")
            sid = identity(request.get("session_id"))
            session_path = self.root / ("session-" + sid + ".json")
            if profiles.binding_path(self, sid).exists() != bool(isolated):
                raise Rejected(409, "Journal session profile mismatch")
            if session_path.exists():
                session = json.loads(session_path.read_bytes())
                fixed_files = [file for file in request["files"] if file.get("scope") != "journal"]
                if (session["area_id"] != area or session["status"] != "frozen"
                        or session.get("kind", "python") != kind
                        or session["manifest"] != self.file_identity(fixed_files)):
                    raise Rejected(409, "SESSION_RESET: incompatible live environment")
        if kind == "journal" and (len(request["files"]) != 1 or request["files"][0].get("scope") != "journal" or request["files"][0].get("path") != "journal.jsonl"):
            raise Rejected(400, "Journal Query requires one journal input")
        size = 0
        mounted = 0
        staged = 0
        identities = set()
        for file in request["files"]:
            if set(file) != {"file_id", "path", "scope", "size", "digest"}:
                raise Rejected(400, "invalid file contract")
            identity(file["file_id"])
            if (file["file_id"] in identities or file["scope"] not in (("journal",) if kind == "journal" else ("working", "references", "received"))
                    or not isinstance(file["size"], int) or file["size"] < 0
                    or not re.fullmatch(r"[0-9a-f]{64}", file["digest"])):
                raise Rejected(400, "invalid input manifest")
            identities.add(file["file_id"])
            if file["scope"] == "references":
                # A document is staged on disk, not in the memory-backed area.
                staged += file["size"]
                continue
            size += file["size"]
            if file["scope"] != "working":
                mounted += file["size"]
        if size > self.config["working_bytes"]:
            raise Rejected(413, "working quota")
        if staged:
            self.require_disk(staged)
        if self.config["working_bytes"] - mounted <= 0:
            raise Rejected(413, "working quota has no writable space")
        # The transport digest binds the complete request independently of the
        # opaque caller digest (which binds its authenticated public request).
        wire_digest = hashlib.sha256(json.dumps(request, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
        with self.lock:
            if self.path(operation).exists():
                old = self.get(operation)
                # A refusal (`refuse_undelivered`) was never sent a request, so it has no
                # transport digest. A send of the same intent is answered with the refusal:
                # a caller whose cancel reply was lost sends again, and only this record
                # lets it settle. Nothing starts. Another intent is a conflict.
                same = (old["digest"] == request["digest"] if old["wire_digest"] is None
                        else old["wire_digest"] == wire_digest)
                if not same or old.get('profile') != (isolated or {}).get('profile'):
                    raise Rejected(409, "IDEMPOTENCY_CONFLICT")
                return self.public(old)
            pods = self.kube_json(["get", "pods", "-l", "aidash-area=" + area, "-o", "json"])["items"]
            for pod in pods:
                if session and pod["metadata"]["uid"] == session["pod_uid"]:
                    continue
                execution = next((s.get("state", {}) for s in pod.get("status", {}).get("containerStatuses", [])
                                  if s["name"] == "execution"), {})
                if "terminated" not in execution or pod["metadata"]["name"] == self.pod_name(operation):
                    raise Rejected(409, "AREA_BUSY: unaccounted sandbox requires reconciliation")
            area_path = self.root / f"area-{area}.json"
            previous = json.loads(area_path.read_bytes()) if area_path.exists() else None
            if previous:
                if request["epoch"] < previous["epoch"]:
                    raise Rejected(409, "STALE_EPOCH")
                old = self.get(previous["operation_id"])
                if old["status"] not in TERMINAL or not (old.get("termination_confirmed", False) or old.get("writer_frozen", False)):
                    raise Rejected(409, "AREA_BUSY: previous writer has not been confirmed stopped")
            record = {"operation_id": operation, "area_id": area, "epoch": request["epoch"],
                      "image": self.config['image'],
                      "digest": request["digest"], "wire_digest": wire_digest, "status": "awaiting_files" if request["files"] and (not session or kind == "journal") else "accepted",
                      "request": request, "created_at": time.time(), "cancel_requested": False,
                      "termination_confirmed": False, "stdout": "", "truncated": False,
                      "files": [], "error": None, "executed": False,
                      "release_on_ack": request.get("release_on_ack") is True}
            if request["kind"] == "journal":
                record["session_id"] = sid
                if session:
                    record["pod_operation"] = session["pod_operation"]
                    record["pod_uid"] = session["pod_uid"]
                    record["container_id"] = session["container_id"]
            if isolated:
                record.update(isolated)
            save(self.path(operation), record)
            if session:
                self.begin_allocation_work(record)
            self.aggregate.track(operation, record)
            save(area_path, {"epoch": request["epoch"], "operation_id": operation})
            if not request["files"] or (session and kind != "journal"):
                self.start(operation)
            return self.public(record)

    def require_disk(self, incoming):
        """Refuse staging that would pass RUNNER_DISK_LIMIT_PERCENT of the volume
        holding the Runner's state, naming the volume and its usage."""
        disk = shutil.disk_usage(self.root)
        if (disk.used + incoming) * 100 > RUNNER_DISK_LIMIT_PERCENT * disk.total:
            percent = (disk.used + incoming) * 100 / disk.total
            raise Rejected(507, f"runner_disk_full: the Runner state volume {self.root} would be "
                                f"{percent:.2f}% used (limit {RUNNER_DISK_LIMIT_PERCENT}%)")

    def input_chunk(self, operation, file_id, offset, data):
        file_id = identity(file_id)
        with self.lock:
            record = self.get(operation)
            if record["status"] != "awaiting_files":
                raise Rejected(409, "input staging is closed")
            file = next((f for f in record["request"]["files"] if f["file_id"] == file_id), None)
            if file is None:
                raise Rejected(404, "input unavailable")
            if offset < 0 or len(data) > 4194304 or offset + len(data) > file["size"]:
                raise Rejected(400, "invalid chunk range")
            directory = self.root / (operation + ".inputs")
            directory.mkdir(exist_ok=True, mode=0o700)
            path = directory / file_id
            if not path.exists():
                path.touch(mode=0o600)
            with path.open("r+b") as f:
                length = os.fstat(f.fileno()).st_size
                if offset < length:
                    f.seek(offset)
                    if f.read(len(data)) != data:
                        raise Rejected(409, "chunk digest conflict")
                elif offset == length:
                    # `accept` checks the declared total once; concurrent uploads
                    # are bounded here, so staging never passes the disk limit.
                    self.require_disk(len(data))
                    f.seek(offset)
                    f.write(data)
                    f.flush()
                    os.fsync(f.fileno())
                else:
                    raise Rejected(409, "missing preceding chunk")
            return {"received": offset + len(data)}

    def commit_inputs(self, operation):
        if not self.proven:
            raise Rejected(503, "runner isolation is not proven; new work is refused")
        with self.lock:
            record = self.get(operation)
            if record["status"] != "awaiting_files":
                return self.public(record)
            for file in record["request"]["files"]:
                path = self.root / (operation + ".inputs") / file["file_id"]
                if not path.exists() or path.stat().st_size != file["size"]:
                    raise Rejected(409, "incomplete input")
                with path.open("rb") as f:
                    if hashlib.file_digest(f, "sha256").hexdigest() != file["digest"]:
                        raise Rejected(409, "input digest mismatch")
            record = self.update(operation, status="accepted")
            self.start(operation)
            return self.public(record)

    def output_chunk(self, operation, object_id, offset):
        record = self.get(operation)
        file = next((f for f in record["files"] if f["object_id"] == object_id), None)
        if file is None or record["status"] not in TERMINAL or not re.fullmatch(r"[0-9a-f]{64}", object_id):
            raise Rejected(404, "output unavailable")
        if not 0 <= offset <= file["size"]:
            raise Rejected(400, "invalid output offset")
        with (self.root / (operation + ".files") / object_id).open("rb") as f:
            f.seek(offset)
            data = f.read(4194304)
        return {"data": base64.b64encode(data).decode(), "offset": offset, "size": file["size"], "digest": file["digest"]}

    def acknowledge(self, operation, digest, output_digest=None):
        with self.lock:
            record = self.get(operation)
            uncertain = record['status'] == 'uncertain'
            if record['digest'] != digest or (record['status'] not in ('completed', 'cancelled', 'failed') and
                                               not (uncertain and record.get('termination_confirmed') is True)):
                raise Rejected(409, 'outcome is not ready to acknowledge')
            if operation in self.active:
                raise Rejected(409, 'output collection remains active')
            if record.get('startup_cleanup_pending'):
                raise Rejected(409, 'startup cleanup remains pending')
            if record.get('acknowledged'):
                if uncertain and output_digest != record.get('acknowledged_output_digest'):
                    raise Rejected(409, 'saved output acknowledgement proof changed')
            harvest = uncertain and not record.get('acknowledged') and record.get('output_harvested') is not True
            if harvest:
                self.active.add(operation)
        if harvest:
            try:
                self.harvest_stopped_output(record)
            finally:
                with self.lock:
                    self.active.discard(operation)
            # The caller has not yet adopted the newly recovered bytes.
            raise Rejected(409, 'harvested output must be persisted before acknowledgement')
        with self.lock:
            record = self.get(operation)
            if uncertain and not record.get('acknowledged'):
                if output_digest != self.output_digest(record):
                    raise Rejected(409, 'output snapshot has not been adopted')
                self.update(operation, acknowledged_output_digest=output_digest)
            record = self.update(operation, acknowledged=True, request={}, stdout='', files=[], displays=[])
            for suffix in ('.inputs', '.files'):
                directory = self.root / (operation + suffix)
                if directory.exists():
                    for path in directory.iterdir():
                        path.unlink()
                    directory.rmdir()
            public = self.public(record)
            self.release_collected(record)
            sync_directory(self.root)
            return public

    def drop_inputs(self, operation):
        directory = self.root / (operation + ".inputs")
        if directory.exists():
            for path in directory.iterdir():
                path.unlink()
            directory.rmdir()

    def release_collected(self, record):
        """Remove a one-shot operation's record and area files once its result
        was collected and its sandbox's allocation is closed. Until then the
        allocation journal may still read the record; the periodic sweep
        retries."""
        if not (record.get('release_on_ack') and record.get('acknowledged')):
            return False
        uid = record.get('pod_uid')
        allocation = self.allocations / (identity(uid) + '.json') if uid else None
        # The allocation journal reads the record until its usage receipt was
        # acknowledged; allocation files themselves are kept.
        if allocation and allocation.exists() and not json.loads(allocation.read_bytes()).get('acknowledged'):
            return False
        operation = record['operation_id']
        with self.lock:
            area_path = self.root / f"area-{record['area_id']}.json"
            if area_path.exists() and json.loads(area_path.read_bytes()).get('operation_id') == operation:
                area_path.unlink()
            self.path(operation).unlink(missing_ok=True)
            self.aggregate.unsettled.discard(operation)
        return True

    def start(self, operation):
        with self.lock:
            if operation not in self.active:
                record = self.get(operation)
                if record['request']['kind'] in ('python', 'journal') and record.get('pod_uid'):
                    self.begin_allocation_work(record)
                self.active.add(operation)
                kind = record["request"]["kind"]
                target = {"python": self.reconcile_python, "journal": self.reconcile_python}.get(kind, self.reconcile)
                threading.Thread(target=target, args=(operation,), daemon=True).start()

    def pod_name(self, operation):
        return "operation-" + operation

    def writable_bytes(self, record):
        # References sit on a disk-backed volume; only received files share the
        # memory-backed working allowance.
        mounted = sum(file["size"] for file in record["request"]["files"] if file["scope"] == "received")
        remaining = record.get("disk_bytes", self.config["working_bytes"]) - mounted
        if remaining <= 0:
            raise Rejected(413, "working quota has no writable space")
        return remaining

    def execution_limits(self, record):
        limits = {k: self.config[k] for k in ('cpu', 'memory_bytes', 'processes', 'temporary_bytes')}
        limits['host_tasks'] = self.config.get('host_tasks', 512)
        # Keep the logical size requested by the Pod manifest. The trusted
        # node adapter rounds to its own physical pages; a remote controller
        # can have a different page size from the Linux execution node.
        limits['working_bytes'] = self.writable_bytes(record)
        return limits

    def manifest(self, record):
        profile = self.config
        security = {"allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                    "runAsNonRoot": True, "runAsUser": 10000, "runAsGroup": 10000,
                    "capabilities": {"drop": ["ALL"]}, "seccompProfile": {"type": "RuntimeDefault"}}
        def container(name, command, cpu, memory, mounts):
            return {"name": name, "image": profile["image"], "imagePullPolicy": "IfNotPresent",
                    "command": command, "securityContext": security,
                    "env": [{"name": k, "value": v} for k, v in {
                        "PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/tmp/home",
                        "PYTHONUNBUFFERED": "1", "PYTHONDONTWRITEBYTECODE": "1",
                        "LANG": "C.UTF-8", "MPLCONFIGDIR": "/tmp/matplotlib",
                        "OPENBLAS_NUM_THREADS": str(profile["cpu"]), "OMP_NUM_THREADS": str(profile["cpu"])
                    }.items()], "resources": {"requests": {"cpu": "100m", "memory": "64Mi"},
                                              "limits": {"cpu": str(cpu), "memory": str(memory)}},
                    "volumeMounts": mounts}
        worker_mounts = [{"name": name, "mountPath": path, "readOnly": name in ("references", "received", "request") or (name == "work" and record["request"]["kind"] == "journal")}
                         for name, path in (("work", "/work"), ("references", "/references"),
                                            ("received", "/received"), ("request", "/request"), ("temp", "/tmp"))]
        if record["request"]["kind"] == "journal":
            worker_mounts.append({"name": "journal", "mountPath": "/journal", "readOnly": True})
        collector_mounts = [{"name": m["name"], "mountPath": m["mountPath"]} for m in worker_mounts if m["name"] != "temp"]
        collector_mounts.append({"name": "control-temp", "mountPath": "/tmp"})
        worker = container("execution", ["python", "-I", "/opt/aidash/sandbox.py"], profile["cpu"], profile["memory_bytes"], worker_mounts)
        worker["livenessProbe"] = {"httpGet": {"path": "/health", "port": 7070}, "periodSeconds": 1,
                                   "timeoutSeconds": 1, "failureThreshold": 1, "terminationGracePeriodSeconds": 1}
        worker["startupProbe"] = {"httpGet": {"path": "/health", "port": 7070}, "periodSeconds": 1,
                                  "timeoutSeconds": 1, "failureThreshold": 120}
        if record["request"]["kind"] in ("python", "journal"):
            worker.pop("livenessProbe")
            worker.pop("startupProbe")
        collector = container("collector", ["python", "-I", "/opt/aidash/collector.py", "serve"], "250m", "256Mi", collector_mounts)
        collector["env"].append({"name": "AIDASH_OUTPUT_BYTES", "value": str(profile["output_bytes"])})
        volumes = [{"name": name, "emptyDir": {"medium": "Memory", "sizeLimit": str(size)}} for name, size in (
            ("work", self.writable_bytes(record)),
            ("received", profile["working_bytes"]), ("request", 1048576),
            ("temp", profile["temporary_bytes"]), ("control-temp", profile["output_bytes"] * 4 + 1048576))]
        # A staged document is read from node disk, so a book never counts
        # against the sandbox's memory (#1168).
        references = sum(file["size"] for file in record["request"]["files"] if file["scope"] == "references")
        # Filesystem blocks round a file up; 1/64 and 1 MiB of slack keep the
        # staged copy from tripping its own limit.
        volumes.insert(1, {"name": "references", "emptyDir": {"sizeLimit": str(references + references // 64 + 1048576)}})
        if record["request"]["kind"] == "journal":
            volumes.append({"name": "journal", "emptyDir": {"medium": "Memory", "sizeLimit": str(2 * profile["working_bytes"])}})
        labels = {"aidash-sandbox": "true", "aidash-area": record["area_id"]}
        if record["request"]["kind"] == "journal":
            labels["aidash-journal"] = "true"
        manifest = {"apiVersion": "v1", "kind": "Pod", "metadata": {"name": self.pod_name(record["operation_id"]),
                "finalizers": [] if record.get("admission_probe") else [FINALIZER],
                "labels": labels, "annotations": {"aidash/digest": record["wire_digest"],
                "aidash/epoch": str(record["epoch"]), "aidash/area": record["area_id"]}},
                "spec": {"runtimeClassName": profile["runtime_class"], "restartPolicy": "Never",
                         "resources": {"limits": {"cpu":str(profile['cpu']), "memory":str(profile['memory_bytes'])}},
                         "automountServiceAccountToken": False, "enableServiceLinks": False,
                         "shareProcessNamespace": False, "hostNetwork": False, "hostPID": False, "hostIPC": False,
                         "dnsPolicy": "None", "dnsConfig": {"nameservers": ["127.0.0.1"]},
                         "securityContext": {"fsGroup": 10000, "fsGroupChangePolicy": "OnRootMismatch"},
                         "nodeSelector": profile.get('node_selector', {}),
                         "tolerations": profile.get('tolerations', []),
                         "terminationGracePeriodSeconds": 1, "containers": [worker, collector], "volumes": volumes}}

        if record.get('profile'):
            return profiles.configure_pod(manifest, record)
        return manifest

    def pod(self, operation):
        for _ in range(ALLOCATION_OBSERVATION_ATTEMPTS):
            # Retry if another observer committed while the provider read was in flight.
            with self.lock:
                record = self.get(operation) if self.path(operation).exists() else None
                uid = record.get('pod_uid') if record else None
                path = self.allocations / (identity(uid) + '.json') if uid else None
                seen = json.loads(path.read_bytes()) if path and path.exists() else None
                seen = tuple(seen.get(k) for k in ('resource_version', 'receipt', 'quarantined', 'released')) if seen else None
            result = self.kube(["get", "pod", self.pod_name(operation), "-o", "json", "--ignore-not-found"])
            pod = json.loads(result.stdout) if result.stdout.strip() else None
            with self.lock:
                if pod and self.path(operation).exists():
                    record = self.get(operation)
                    if record.get('pod_uid') and pod.get('metadata', {}).get('uid') != record['pod_uid']:
                        if not record.get('admission_probe'):
                            try:
                                self.observe_allocation(record, pod)
                            except Rejected:
                                pass
                        raise SandboxGone()
                    if not record.get("admission_probe"):
                        path = path or self.allocations / (identity(pod['metadata']['uid']) + '.json')
                        current = json.loads(path.read_bytes()) if path.exists() else None
                        current = tuple(current.get(k) for k in ('resource_version', 'receipt', 'quarantined', 'released')) if current else None
                        if current != seen:
                            continue
                        self.observe_allocation(record, pod)
                return pod
        # Leave evidence unchanged; the next poll can try the provider again.
        return pod

    def exec_collector(self, operation, action, data=None, timeout=45, check=True):
        return self.kube(["exec", "-i", self.pod_name(operation), "-c", "collector", "--",
                          "python", "-I", "/opt/aidash/collector.py", *action], data=data, timeout=timeout, check=check)

    @staticmethod
    def file_identity(files):
        selected = sorted(({k: f[k] for k in ("path", "scope", "size", "digest")} for f in files), key=lambda f: (f["scope"], f["path"]))
        return hashlib.sha256(json.dumps(selected, sort_keys=True, separators=(",", ":")).encode()).hexdigest()

    def guard(self, record, action, **fields):
        arguments = self.config.get("node_guard")
        if not arguments:
            raise RuntimeError("Execution requires a verified node lifecycle adapter")
        image = record.get('image')
        cluster_node = record.get('cluster_node')
        remote = isinstance(arguments, dict)
        if image is None or (remote and cluster_node is None):
            # Upgrade old journals without trusting caller-controlled image
            # names. A live API object must match the already observed Pod UID.
            pod = self.pod(record.get('pod_operation',record['operation_id']))
            if not pod or pod['metadata']['uid'] != record['pod_uid']:
                raise RuntimeError('old journal image binding unavailable')
            image = next(c['image'] for c in pod['spec']['containers'] if c['name']=='execution')
            cluster_node = pod['spec']['nodeName']
            # Persist bindings for pre-cluster journals before using them.
            if self.path(record['operation_id']).exists():
                self.update(record['operation_id'], image=image, cluster_node=cluster_node)
        if remote:
            guards = self.kube_json(['--namespace', arguments['namespace'], 'get', 'pods',
                                    '-l', arguments['selector'], '--field-selector',
                                    'spec.nodeName=' + cluster_node, '-o', 'json'])['items']
            ready = [pod for pod in guards if not pod['metadata'].get('deletionTimestamp')
                     and pod['spec']['nodeName'] == cluster_node
                     and any(c['type'] == 'Ready' and c['status'] == 'True'
                             for c in pod.get('status', {}).get('conditions', []))]
            if len(ready) != 1:
                raise RuntimeError('exact Cluster Node guard unavailable; termination remains unconfirmed')
            arguments = self.command + ['--namespace', arguments['namespace'], 'exec', '-i',
                         ready[0]['metadata']['name'], '-c', arguments.get('container', 'guard'),
                         '--', *arguments['command']]
        request = dict(container_id=record["container_id"], pod_uid=record["pod_uid"],
                       area_id=record["area_id"], epoch=record["epoch"], image=image,
                       action=action, **fields)
        result = subprocess.run(arguments, input=json.dumps(request).encode(), stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, timeout=45, check=False,
                                **({'env': self.environment} if remote else {}))
        value = json.loads(result.stdout)
        if result.returncode:
            raise RuntimeError("node lifecycle adapter: " + str(value.get("error", "failed")))
        return value

    def _execution_pod_guard_record(self, pod, container_name, container_id, epoch):
        name = pod['metadata']['name']
        if not re.fullmatch(r'scratch-[0-9a-f]{48}', name):
            raise ValueError('invalid Scratch Space Pod name')
        area = str(uuid.UUID(hex=name[8:40]))
        entries = pod['spec']['initContainers'] if container_name == 'helpers' else pod['spec']['containers']
        image = next(item['image'] for item in entries if item['name'] == container_name)
        if container_name == 'helpers' and not any(
                c['name'] == 'execution' and c['image'] == image for c in pod['spec']['containers']):
            raise ValueError('Execution Pod init and execution images differ')
        if image != self.execution_pods.config['helper_image']:
            # Only a durable guard for this exact incarnation can authorize
            # a previously configured digest. Never trust Pod annotations alone.
            from task_pods import allocation_key
            binding, marker = self.task_pods._bound_pod(pod)
            if not binding:
                raise ValueError('Execution Pod has no recorded placement')
            path = marker.parent / allocation_key(binding) / 'execution-v2-spaces' / (name + '.json')
            guard = json.loads(path.read_bytes()).get('guard') or {}
            if (guard.get('terminated') or guard.get('pod_uid') != pod['metadata']['uid']
                    or guard.get('image') != image or guard.get('epoch') != epoch
                    or guard.get('cluster_node') != pod['spec']['nodeName']):
                raise ValueError('Execution Pod helper image differs from the verified image')
        record = {'operation_id': area, 'area_id': area, 'pod_uid': pod['metadata']['uid'],
                  'container_id': container_id, 'epoch': epoch, 'image': image,
                  'cluster_node': pod['spec']['nodeName']}
        return name, record

    def guard_execution_pod(self, pod, settings, container_name, container_id, epoch, *, action='v2_limits', **fields):
        name, record = self._execution_pod_guard_record(pod, container_name, container_id, epoch)
        if action == 'v2_limits':
            from execution_pod import pod_cpu_millis
            fields['cpu_millis'] = pod_cpu_millis(settings)
            node = self.kube_json(['get', 'node', record['cluster_node'], '-o', 'json'])
            fields['node_allocatable_bytes'] = int(quantity_bytes(node['status']['allocatable']['memory']))
        return self.guard(record, action, protocol='aidash-runner/2', pod_name=name,
                          container_name=container_name, cpu=settings['cpu'],
                          memory_bytes=settings['memory_bytes'], capacity_bytes=settings['capacity_bytes'],
                          **fields)

    def guard_pod_usage(self, pod, container_name, container_id, epoch):
        """Read the Pod cgroup counters through the node guard (D3).

        The reservation controller calls this every 10 s for a live Task Pod, so
        it carries no profile fields: ``v2_usage`` only proves the Sentry binding
        and reads the host cgroup.
        """
        name, record = self._execution_pod_guard_record(pod, container_name, container_id, epoch)
        return self.guard(record, 'v2_usage', protocol='aidash-runner/2', pod_name=name,
                          container_name=container_name)

    def guard_storage_usage(self, pod, container_name, container_id, epoch, volume_name):
        """Read host statvfs counters for a verified mounted claim through the node guard."""
        name, record = self._execution_pod_guard_record(pod, container_name, container_id, epoch)
        return self.guard(record, 'v2_storage_usage', protocol='aidash-runner/2', pod_name=name,
                          container_name=container_name, volume_name=volume_name)

    def terminate_execution_pod(self, guard):
        name = guard['pod_name']
        if not re.fullmatch(r'scratch-[0-9a-f]{48}', name):
            raise ValueError('invalid Scratch Space Pod name')
        area = str(uuid.UUID(hex=name[8:40]))
        record = {'operation_id': area, 'area_id': area, 'pod_uid': guard['pod_uid'],
                  'container_id': guard['container_id'], 'epoch': guard['epoch'],
                  'image': guard['image'], 'cluster_node': guard['cluster_node']}
        return self.guard(record, 'terminate', protocol='aidash-runner/2', pod_name=name,
                          container_name=guard['container_name'])

    def session(self, sid):
        path = self.root / ("session-" + identity(sid) + ".json")
        if not path.exists():
            return {"status": "absent", "session_id": sid}
        session = json.loads(path.read_bytes())
        pod = self.pod(session["pod_operation"])
        states = {s["name"]: s.get("state", {}) for s in pod.get("status", {}).get("containerStatuses", [])} if pod else {}
        live = bool(pod and pod["metadata"]["uid"] == session["pod_uid"] and "running" in states.get("execution", {}) and "running" in states.get("collector", {}))
        if live:
            live = self.guard(self.get(session["operation_id"]), "status")["status"] == "paused"
        return {"status": session["status"] if live else "reset", "session_id": sid, "live": live,
                "reason": None if live else "interpreter_lost_or_idle", "last_used": session.get("last_used")}

    def stop_session(self, sid, expected_instance=None):
        if expected_instance is not None and expected_instance != self.instance:
            raise Rejected(409, "Python session runner instance changed")
        path = self.root / ("session-" + identity(sid) + ".json")
        if not path.exists():
            return {"status": "absent", "termination_confirmed": True}
        session = json.loads(path.read_bytes())
        record = self.get(session["operation_id"])
        if session.get("termination_confirmed") is True:
            self.close_allocation(record)
            return {"status": "stopped", "termination_confirmed": True}
        if self.guard(record, "terminate").get("termination_confirmed") is not True:
            raise RuntimeError("Python termination not confirmed")
        session["status"] = "stopped"
        session["termination_confirmed"] = True
        save(path, session)
        # Physical stop proof is distinct from provider timestamps. Keep the API
        # object until allocation housekeeping has durably captured those timestamps.
        self.close_allocation(record)
        return {"status": "stopped", "termination_confirmed": True}

    def reconcile_python(self, operation):
        last_warning = 0
        try:
            while True:
                try:
                    record = self.get(operation)
                    if not record.get('executed') and record.get('startup_at') is None:
                        record = self.update(operation, startup_at=time.time())
                    if not record.get('executed') and time.time() >= record['startup_at'] + START_LIMIT_SECONDS:
                        self.fail_start(operation, 'Python startup timed out before dispatch')
                        return
                    self._reconcile_python_once(operation)
                    return
                except SandboxGone:
                    if not profiles.lost_writer_stopped(self, self.get(operation)):
                        time.sleep(1)
                        continue
                    if not self.get(operation).get('executed'):
                        self.fail_start(operation, 'Python sandbox identity changed before dispatch')
                    else:
                        self.update(operation, status='uncertain', termination_confirmed=True, writer_frozen=False,
                                    output_harvested=True, output_discarded=True, files=[], finished_at=time.time(),
                                    uncertain_at=time.time(), error={'code':'SANDBOX_LOST',
                                    'message':"Sandbox is gone and command output may be incomplete."})
                    return
                except Exception as error:
                    record = self.get(operation)
                    if not record.get('executed'):
                        if isinstance(error, StartupIdentityMismatch):
                            self.fail_start(operation, str(error))
                            return
                        if time.time() >= record['startup_at'] + START_LIMIT_SECONDS:
                            self.fail_start(operation, 'Python startup timed out: ' + str(error))
                            return
                        time.sleep(1)
                        continue
                    now = time.time()
                    stopped_at = record.get('stop_confirmed_at')
                    if stopped_at is not None:
                        if now >= stopped_at + STOP_WATCH_SECONDS:
                            self.update(operation, status='uncertain', uncertain_at=now, finished_at=now,
                                        error={'code':'OUTPUT_LOST', 'message':"Command output could not be recovered."})
                            return
                        try:
                            captured = self.collect_stopped_output(record)
                            saved = self.update(operation, status=record.get('pending_status', 'failed'), termination_confirmed=True,
                                                writer_frozen=False, output_harvested=True, finished_at=now, files=[],
                                                stdout=captured['stdout'], truncated=True, exit_code=record.get('exit_code', 137),
                                                deadline_expired=cell_timed_out(record),
                                                error=record.get('pending_error') or {'code':'SESSION_LOST', 'message':'Interpreter stopped during the cell.'})
                            self.allocation_harvested(saved)
                            self.close_allocation(saved)
                            return
                        except Exception:
                            pass
                    started = record.get('running_at') or now
                    if not record.get('running_at'):
                        record = self.update(operation, running_at=started)
                    deadline = started + record['request']['seconds'] + 30
                    if not record.get('termination_confirmed') and now >= deadline:
                        record = self.update(operation, status='cancelling', limit_stop_requested=True)
                        if now >= started + record['request']['seconds'] + STOP_WATCH_SECONDS and now - last_warning >= 60:
                            try:
                                self.allocation_harvested(record)
                                self.close_allocation(record)
                            except Exception as cleanup_error:
                                error = cleanup_error
                            log.warning(f"Deployment Administrator: awaiting Python Pod deletion for {operation}: {error}")
                            last_warning = now
                    time.sleep(1)
        finally:
            with self.lock:
                self.active.discard(operation)

    def refresh_journal(self, record, pod_operation):
        if self.guard(record, "status").get("status") != "paused":
            raise RuntimeError("Journal kernel is not frozen")
        operation = record["operation_id"]
        file = record["request"]["files"][0]
        with (self.root / (operation + ".inputs") / file["file_id"]).open("rb") as source:
            offset = 0
            while True:
                data = source.read(4194304)
                if not data and offset:
                    break
                self.exec_collector(pod_operation, ["journal-stage", operation, str(offset)], data)
                offset += len(data)
                if not data:
                    break
        self.exec_collector(pod_operation, ["journal-commit", operation, str(file["size"]), file["digest"]])

    def _reconcile_python_once(self, operation):
        record = self.get(operation)
        pod_operation = record.get("pod_operation", operation)
        pod = self.pod(pod_operation)
        cold = pod_operation == operation
        if pod is None and record.get('executed'):
            raise SandboxGone()
        if pod and record.get('pod_uid') and pod.get('metadata', {}).get('uid') != record['pod_uid']:
            raise SandboxGone()
        if cold and pod and not record.get('executed') and pod.get('metadata', {}).get('annotations', {}).get('aidash/digest') != record['wire_digest']:
            raise StartupIdentityMismatch('Python sandbox identity mismatch')
        if cold and pod is None:
            if record["status"] not in ("accepted", "starting"):
                raise SandboxGone()
            self.update(operation, status="starting")
            self.kube(["create", "-f", "-"], json.dumps(self.manifest(record)).encode(), check=False)
        if record.get('executed') and record.get('cancel_requested'):
            stopped = self.guard(record, 'terminate', operation_id=operation)
            if stopped.get('termination_confirmed') is not True:
                raise RuntimeError('Python termination not confirmed')
            if isinstance(stopped.get('deadline_expired'), bool):
                self.update(operation, cell_deadline_expired=stopped['deadline_expired'])
            self.update(operation, status='finishing', termination_confirmed=True, writer_frozen=False,
                        stop_confirmed_at=record.get('stop_confirmed_at') or time.time(),
                        pending_status='cancelled', pending_error={'code':'CANCELLED', 'message':'Python stopped; session reset.'}, exit_code=137)
            raise RuntimeError('Python stopped; collecting its output')
        while True:
            pod = self.pod(pod_operation)
            if pod is None and record.get('executed'):
                raise SandboxGone()
            if pod is None and cold:
                self.update(operation, pod_uid=None)
                raise RuntimeError('Python sandbox absent before dispatch')
            if pod:
                if cold and not record.get('executed') and pod.get('metadata', {}).get('annotations', {}).get('aidash/digest') != record['wire_digest']:
                    raise StartupIdentityMismatch('Python sandbox identity mismatch')
                statuses = {s["name"]: s for s in pod.get("status", {}).get("containerStatuses", [])}
                execution = statuses.get('execution', {}).get('state', {})
                if record.get('executed') and 'terminated' in execution:
                    observed = time.time()
                    try:
                        stop_evidence = self.guard(record, 'cell_status', operation_id=operation)
                    except Exception:
                        stop_evidence = {}
                    if record.get('profile') and stop_evidence.get('termination_confirmed') is not True:
                        raise RuntimeError('Journal termination unconfirmed')
                    self.update(operation, status='finishing', termination_confirmed=True, writer_frozen=False,
                                cell_deadline_expired=stop_evidence.get('deadline_expired', record.get('cell_deadline_expired')),
                                cell_stopped_at=cell_termination_time(execution['terminated'], record.get('running_at'), observed),
                                stop_confirmed_at=record.get('stop_confirmed_at') or observed,
                                pending_status='failed', pending_error={'code':'SESSION_LOST', 'message':'Interpreter stopped during the cell; code was not replayed.'}, exit_code=137)
                    raise RuntimeError('Python stopped; collecting its output')
                if record.get('executed') and 'running' in execution:
                    break
                if all("running" in statuses.get(n, {}).get("state", {}) for n in ("execution", "collector")):
                    break
                if any("terminated" in s.get("state", {}) for s in statuses.values()):
                    raise RuntimeError("Python environment stopped before dispatch; no replay")
            if not record.get('executed') and time.time() >= record['startup_at'] + START_LIMIT_SECONDS:
                raise RuntimeError("Python environment not ready")
            time.sleep(.25)
        if (record.get("pod_uid") or pod["metadata"]["uid"]) != pod["metadata"]["uid"]:
            raise SandboxGone()
        cid = statuses["execution"]["containerID"].split("://", 1)[1]
        record = self.update(operation, pod_operation=pod_operation, pod_uid=pod["metadata"]["uid"], container_id=cid,
                             cluster_node=pod['spec']['nodeName'], image=pod['spec']['containers'][0]['image'])
        for attempt in range(ALLOCATION_OBSERVATION_ATTEMPTS):
            with self.lock:
                allocation = self.allocations / (identity(record['pod_uid']) + '.json')
                current = json.loads(allocation.read_bytes()) if allocation.exists() else None
                if not current:
                    raise RuntimeError('allocation journal unavailable')
                if current.get('receipt'):
                    break
                if current.get('resource_version') == pod['metadata'].get('resourceVersion'):
                    self.observe_allocation(record, pod)
                    break
            if attempt + 1 == ALLOCATION_OBSERVATION_ATTEMPTS:
                raise RuntimeError('allocation observation did not stabilize')
            pod = self.pod(pod_operation)
            if not pod or pod['metadata']['uid'] != record['pod_uid']:
                raise RuntimeError('Python environment identity changed')
        if not record.get('executed'):
            limits = self.guard(record, 'limits', **self.execution_limits(record))
            self.update(operation, resource_evidence=limits)
        if self.proven and pod_operation == operation and not record.get("hydrated"):
            prepared = json.loads(self.exec_collector(pod_operation, ["prepared"]).stdout)
            if prepared["digest"] is None:
                for file in record["request"]["files"]:
                    with (self.root / (operation + ".inputs") / file["file_id"]).open("rb") as source:
                        offset = 0
                        while True:
                            data = source.read(4194304)
                            if not data and offset:
                                break
                            self.exec_collector(pod_operation, ["write", file["scope"], file["path"], str(offset)], data)
                            offset += len(data)
                            if not data:
                                break
                payload = dict({k:v for k,v in record["request"].items() if k != "usage_tenant"}, working_bytes=self.config["working_bytes"], processes=self.config["processes"])
                self.exec_collector(pod_operation, ["hydrate"], json.dumps(payload).encode())
            elif prepared["digest"] != record["request"]["digest"]:
                raise StartupIdentityMismatch("Python input identity changed")
            record = self.update(operation, hydrated=True)
        elif self.proven and not cold and record["request"]["kind"] == "journal" and not record.get("journal_refreshed"):
            # Only the dedicated Journal mount may change while this heap is frozen.
            # A cold session hydrated its export at startup, and its kernel runs.
            self.refresh_journal(record, pod_operation)
            record = self.update(operation, journal_refreshed=True)
        record = self.update(operation, executed=True, status=record.get('status') if record.get('status') == 'cancelling' else 'running',
                             running_at=record.get('running_at') or time.time())
        # An executed marker can precede the first cell RPC. Without admission
        # only observe its result or deliver a stop, never create the cell.
        if self.proven and not record.get('cancel_requested'):
            self.guard(record, "cell", operation_id=operation, code=record["request"]["code"],
                       digest=record["digest"], seconds=record["request"]["seconds"])
        memory_live = True
        reply_lost = False
        while True:
            current = self.get(operation)
            if current["cancel_requested"]:
                stopped = self.guard(record, "terminate", operation_id=operation)
                if stopped.get('termination_confirmed') is not True:
                    raise RuntimeError('Python termination not confirmed')
                if isinstance(stopped.get('deadline_expired'), bool):
                    self.update(operation, cell_deadline_expired=stopped['deadline_expired'])
                memory_live = False
                result = dict(status="cancelled", exit_code=137, stdout=current.get("stdout", ""),
                              truncated=True, error={"code":"CANCELLED", "message":"Python stopped; session reset."})
                break
            result = self.guard(record, "cell_status", operation_id=operation)
            if result["status"] == "stopped" and result.get("termination_confirmed"):
                if isinstance(result.get('deadline_expired'), bool):
                    self.update(operation, cell_deadline_expired=result['deadline_expired'])
                else:
                    pod = self.pod(pod_operation)
                    if not pod or pod.get('metadata', {}).get('uid') != record['pod_uid']:
                        raise SandboxGone()
                    execution = next((s.get('state', {}).get('terminated') for s in pod.get('status', {}).get('containerStatuses', []) if s.get('name') == 'execution'), None)
                    if execution is not None:
                        self.update(operation, cell_stopped_at=cell_termination_time(execution, record.get('running_at'), time.time()))
                memory_live = False
                result = dict(status="failed", exit_code=137, stdout=current.get("stdout", ""),
                              truncated=True, error={"code":"SESSION_LOST", "message":"Interpreter stopped during the cell; code was not replayed."})
                break
            if result["status"] in ("completed", "failed"):
                break
            if result["status"] == "uncertain":
                # The interpreter's reply was lost, so the cell may have finished. Its code is never replayed.
                # Watch it like any running cell: the stop below ends it at its limit, and only then does its
                # outcome stay uncertain. Until then the Working Area stays busy, not unavailable (#709).
                reply_lost = True
            elif 'stdout' in result:
                self.update(operation, stdout=result['stdout'], stdout_offset=result.get('stdout_offset', 0),
                            truncated=result.get('truncated', False), output_fetched_at=time.time())
            pod = self.pod(pod_operation)
            if not pod or pod.get('metadata', {}).get('uid') != record['pod_uid']:
                raise SandboxGone()
            if any("terminated" in s.get("state", {}) for s in pod.get("status", {}).get("containerStatuses", [])):
                execution = next((s.get('state', {}).get('terminated') for s in pod.get('status', {}).get('containerStatuses', []) if s.get('name') == 'execution'), None)
                if execution is not None:
                    self.update(operation, cell_stopped_at=cell_termination_time(execution, record.get('running_at'), time.time()))
                stopped = self.guard(record, "terminate", operation_id=operation)
                if stopped.get('termination_confirmed') is not True:
                    raise RuntimeError('Python termination not confirmed')
                if isinstance(stopped.get('deadline_expired'), bool):
                    self.update(operation, cell_deadline_expired=stopped['deadline_expired'])
                memory_live = False
                result = dict(status="failed", exit_code=137, stdout=result.get("stdout", ""),
                              truncated=True, error={"code":"SESSION_LOST", "message":"Interpreter stopped during the cell; code was not replayed."})
                break
            if current.get('limit_stop_requested') or time.time() > record['running_at'] + record['request']['seconds'] + 30:
                # The cell is seen unfinished past its limit: the Runner's watchdog stops it. Nobody cancelled, so
                # it never reads as cancelled; a cell that finished during an outage was settled above instead.
                self.update(operation, status='cancelling', limit_stop_requested=True)
                stopped = self.guard(record, "terminate", operation_id=operation)
                if stopped.get('termination_confirmed') is not True:
                    raise RuntimeError('Python termination not confirmed')
                if isinstance(stopped.get('deadline_expired'), bool):
                    self.update(operation, cell_deadline_expired=stopped['deadline_expired'])
                elif result['status'] == 'running' and time.time() >= record['running_at'] + record['request']['seconds']:
                    self.update(operation, cell_deadline_expired=True)
                memory_live = False
                if reply_lost:
                    result = dict(status="uncertain", exit_code=None, stdout=current.get("stdout", ""), truncated=True,
                                  error={"code":"EXECUTION_UNVERIFIED", "message":"The Python reply was lost, so the cell's outcome is unknown. It was stopped, its code was not replayed, and the session was reset."})
                else:
                    result = dict(status="failed", exit_code=137, stdout=current.get("stdout", ""), truncated=True,
                                  error={"code":"SESSION_LOST", "message":"Interpreter stopped during the cell; code was not replayed."})
                break
            time.sleep(.2)
        if memory_live:
            frozen = self.guard(record, "freeze", idle_seconds=self.config["idle_seconds"])
            if record.get('profile') == profiles.JOURNAL:
                profiles.verify_frozen(self, record, frozen, result)
            if not frozen["writer_frozen"]:
                raise RuntimeError("Python memory no longer live")
        finishing = self.update(operation, status="finishing", writer_frozen=memory_live, termination_confirmed=not memory_live,
                                stop_confirmed_at=None if memory_live else (self.get(operation).get('stop_confirmed_at') or time.time()),
                                pending_status=result['status'], pending_error=result.get('error'), exit_code=result['exit_code'],
                                output_fetched_at=time.time() if memory_live and 'stdout' in result else self.get(operation).get('output_fetched_at'),
                                stdout=result.get('stdout', ''), displays=result.get('displays', []), truncated=result.get('truncated', False))
        deadline_expired = cell_timed_out(finishing)
        manifest = [f for f in record["request"]["files"] if f["scope"] != "journal"]
        session = dict(session_id=record["session_id"], area_id=record["area_id"], operation_id=operation, kind=record["request"]["kind"],
                       pod_operation=pod_operation, pod_uid=record["pod_uid"], container_id=cid,
                       status="frozen" if memory_live else "stopped", last_used=time.time(), manifest=self.file_identity(manifest))
        save(self.root / ("session-" + record["session_id"] + ".json"), session)
        self.update(operation, status=result["status"], writer_frozen=memory_live, termination_confirmed=not memory_live,
                    output_harvested=True, finished_at=time.time(), stdout=result.get("stdout", ""), truncated=result.get("truncated", False),
                    displays=result.get("displays", []), files=[], error=result.get("error"), exit_code=result["exit_code"],
                    deadline_expired=deadline_expired)
        if record.get('profile') == profiles.JOURNAL:
            self.drop_inputs(operation)
        self.allocation_harvested(self.get(operation), idle=memory_live)
        if not memory_live:
            self.close_allocation(record)

    def harvest_outputs(self, record):
        """Copy the files a shell operation declared from its stopped sandbox,
        in parts, before Kubernetes resources are collected. A file the command
        did not write is left out; the caller reads its own summary to tell."""
        operation = record["operation_id"]
        names = record["request"].get("outputs", [])
        if not names:
            return []
        directory = self.root / (operation + ".files")
        directory.mkdir(exist_ok=True, mode=0o700)
        harvested = []
        remaining = record.get('output_bytes')
        for name in names:
            partial = directory / (name + ".partial")
            digest = hashlib.sha256()
            size = 0
            with partial.open("wb") as output:
                while True:
                    result = self.exec_collector(operation, ["read", name, str(size)], timeout=120, check=False)
                    if result.returncode:
                        break
                    data = result.stdout
                    if remaining is not None:
                        if len(data) > remaining:
                            raise Rejected(413, 'document output exceeds limit')
                        remaining -= len(data)
                    output.write(data)
                    digest.update(data)
                    size += len(data)
                    if len(data) < OUTPUT_PART:
                        break
                output.flush()
                os.fsync(output.fileno())
            if result.returncode and size == 0:
                partial.unlink()
                continue
            if result.returncode:
                raise RuntimeError("declared output changed while it was read")
            object_id = digest.hexdigest()
            partial.replace(directory / object_id)
            harvested.append({"path": name, "size": size, "object_id": object_id, "digest": object_id})
        sync_directory(directory)
        return harvested

    def recover_stopped_shell(self, record):
        # Collector RPCs can fail before the Sentry's death becomes observable.
        # Wait for exact-bound physical stop evidence; never replay the command
        # while a writer may still be alive.
        deadline = time.monotonic() + 10
        while True:
            try:
                if self.guard(record, 'status').get('termination_confirmed') is not True:
                    raise RuntimeError('physical termination proof unavailable')
                break
            except Exception:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(.25)
        captured = self.collect_stopped_output(record)
        operation = record['operation_id']
        self.update(operation, status='failed', exit_code=137, termination_confirmed=True,
                    output_harvested=True, stdout=captured['stdout'], truncated=True, files=[],
                    finished_at=time.time(), error={'code':'SANDBOX_LOST', 'message':'Sandbox stopped and command output may be incomplete.'})
        self.allocation_harvested(self.get(operation))
        self.close_allocation(record)

    def collect_stopped_output(self, record):
        if record['request']['kind'] in ('python', 'journal'):
            return {'stdout': record.get('stdout', '')}
        return self.guard(record, 'logs')

    def collector_holds_output(self, record):
        # A finished execution container leaves no runsc state for the guard to
        # read, while its collector still serves /work, so reading stays possible.
        if record['request']['kind'] in ('python', 'journal'):
            return False
        try:
            pod = self.pod(record['operation_id'])
        except Exception:
            return False
        if not pod or pod['metadata']['uid'] != record.get('pod_uid'):
            return False
        states = {s['name']: s.get('state', {}) for s in pod.get('status', {}).get('containerStatuses', [])}
        return 'terminated' in states.get('execution', {}) and 'running' in states.get('collector', {})

    def collect_through_collector(self, record):
        operation, kind = record['operation_id'], record['request']['kind']
        return json.loads(self.exec_collector(
            operation, ["logs", str(self.config["output_bytes"]), "final",
                        *(["tail"] if kind == "verify" else [])],
        ).stdout)

    def harvest_stopped_output(self, record):
        # Never re-run code, reinterpret the semantic outcome, or substitute
        # shell output.bin for Python's saved stdout/displays.
        if record.get('termination_confirmed') is not True:
            raise Rejected(409, 'physical termination proof unavailable')
        collected = None
        if self.collector_holds_output(record):
            try:
                collected = self.collect_through_collector(record)
            except Exception as error:
                log.warning(f"Collector harvest {record['operation_id']}: {error}")
        if collected is None:
            if self.guard(record, 'status').get('termination_confirmed') is not True:
                raise Rejected(409, 'physical termination proof unavailable')
            collected = self.collect_stopped_output(record)
        captured = collected
        self.update(record['operation_id'], output_harvested=True, stdout=captured['stdout'],
                    files=[], displays=record.get('displays', []), truncated=True)
        self.allocation_harvested(self.get(record['operation_id']), idle=False)
        self.close_allocation(record)

    def cleanup_failed_start(self, record):
        operation = record['operation_id']
        try:
            if not record.get('pod_uid'):
                pod = self.pod(record.get('pod_operation', operation))
                if pod:
                    if pod.get('metadata', {}).get('annotations', {}).get('aidash/digest') != record['wire_digest']:
                        self.update(operation, startup_cleanup_pending=False)
                        return
                    record = self.update(operation, pod_uid=pod['metadata']['uid'])
            self.allocation_harvested(record)
            self.close_allocation(record)
            self.update(operation, startup_cleanup_pending=False)
        except Exception as error:
            log.warning(f"Deployment Administrator: startup cleanup pending for {operation}: {error}")

    def fail_start(self, operation, message):
        record = self.update(operation, status='failed', executed=False, termination_confirmed=True,
                             output_harvested=True, startup_cleanup_pending=True, finished_at=time.time(),
                             error={'code':'STARTUP_FAILED', 'message':message[-2000:]})
        self.cleanup_failed_start(record)

    def reconcile(self, operation):
        last_warning = 0
        try:
            while True:
                try:
                    record = self.get(operation)
                    if not record.get('executed') and record.get('startup_at') is None:
                        record = self.update(operation, startup_at=time.time())
                    if not record.get('executed') and time.time() >= record['startup_at'] + START_LIMIT_SECONDS:
                        self.fail_start(operation, 'Sandbox startup timed out before dispatch')
                        return
                    if record.get('identity_stop_pending'):
                        pod = self.pod(operation)
                        if (pod and pod.get('metadata', {}).get('uid') == record.get('pod_uid')
                                and pod.get('status', {}).get('phase') not in ('Failed', 'Succeeded')):
                            self.allocation_harvested(record)
                            self.close_allocation(record)
                            time.sleep(2)
                            continue
                        if not profiles.lost_writer_stopped(self, record):
                            time.sleep(1)
                            continue
                        self.update(operation, status='uncertain', identity_stop_pending=False,
                                    termination_confirmed=True, uncertain_at=time.time(), finished_at=time.time())
                        return
                    self._reconcile_shell_once(operation)
                    return
                except SandboxGone:
                    record = self.get(operation)
                    if not profiles.lost_writer_stopped(self, record):
                        time.sleep(1)
                        continue
                    if not record.get('executed'):
                        self.fail_start(operation, 'Sandbox identity changed before dispatch')
                    else:
                        self.update(operation, status='uncertain', termination_confirmed=True,
                                    output_harvested=True, output_discarded=True, files=[], finished_at=time.time(),
                                    uncertain_at=time.time(), error={'code':'SANDBOX_LOST',
                                    'message':"Sandbox is gone and command output may be incomplete."})
                    return
                except StartupIdentityMismatch as error:
                    if self.get(operation).get('executed'):
                        self.update(operation, status='cancelling', identity_stop_pending=True,
                                    output_discarded=True, output_harvested=True, truncated=True, files=[],
                                    error={'code': 'SANDBOX_LOST', 'message': str(error)[-2000:]})
                        continue
                    else:
                        self.fail_start(operation, str(error))
                    return
                except Exception as error:
                    record = self.get(operation)
                    if not record.get('executed'):
                        if time.time() >= record['startup_at'] + START_LIMIT_SECONDS:
                            self.fail_start(operation, 'Sandbox startup timed out: ' + str(error))
                            return
                        time.sleep(1)
                        continue
                    now = time.time()
                    stopped_at = record.get('stop_confirmed_at')
                    if stopped_at is not None and now >= stopped_at + STOP_WATCH_SECONDS:
                        self.update(operation, status='uncertain', uncertain_at=now, finished_at=now,
                                    error={'code':'OUTPUT_LOST', 'message':"Command output could not be recovered."})
                        return
                    started = record.get('running_at') or record.get('started_at') or record.get('dispatch_at') or now
                    deadline = started + record['request']['seconds'] + 30
                    if not record.get('termination_confirmed') and now >= deadline:
                        record = self.update(operation, status='cancelling', limit_stop_requested=True)
                        if now >= started + record['request']['seconds'] + STOP_WATCH_SECONDS and now - last_warning >= 60:
                            # A normal completed Pod deletion means kubelet stopped every container.
                            try:
                                self.allocation_harvested(record)
                                self.close_allocation(record)
                            except Exception as cleanup_error:
                                error = cleanup_error
                            log.warning(f"Deployment Administrator: awaiting Pod deletion for {operation}: {error}")
                            last_warning = now
                    time.sleep(1)
        finally:
            with self.lock:
                self.active.discard(operation)

    def _reconcile_shell_once(self, operation):
        record = self.get(operation)
        pod = self.pod(operation)
        if pod is None:
            if record.get('executed') or record["status"] not in ("accepted", "starting"):
                raise SandboxGone()
            # Persist the attempt before talking to Kubernetes. A lost reply
            # may be recovered by observing the named object, never by replay.
            record = self.update(operation, status="starting")
            result = self.kube(["create", "-f", "-"], json.dumps(self.manifest(record)).encode(), check=False)
            pod = self.pod(operation)
            if pod is None:
                raise RuntimeError("sandbox creation outcome unknown: " + result.stderr.decode(errors="replace")[-500:])
        if pod["metadata"]["annotations"].get("aidash/digest") != record["wire_digest"]:
            if record.get('executed'):
                raise SandboxGone()
            raise StartupIdentityMismatch("sandbox identity mismatch")
        uid = pod["metadata"]["uid"]
        if (record.get("pod_uid") or uid) != uid:
            raise SandboxGone()
        self.update(operation, pod_uid=uid)
        # A lost hydrate response must not authorize a first dispatch after
        # failed startup. Observe the existing Pod and its output only.
        hydrated = record["status"] in ("running", "finishing", "cancelling") or (
            record.get("executed") and not self.proven)
        preview_at = 0
        while True:
            pod = self.pod(operation)
            if pod is None and not self.get(operation).get('executed'):
                self.update(operation, pod_uid=None)
                raise RuntimeError('sandbox absent before dispatch')
            if pod is None or pod["metadata"]["uid"] != uid:
                raise SandboxGone()
            statuses = {s["name"]: s for s in pod.get("status", {}).get("containerStatuses", [])}
            execution = statuses.get("execution", {}).get("state", {})
            collector = statuses.get("collector", {}).get("state", {})
            if "running" in execution and "running" in collector and not hydrated:
                record = self.update(operation, pod_uid=uid, container_id=statuses['execution']['containerID'].split('://',1)[1],
                                     cluster_node=pod['spec']['nodeName'], image=pod['spec']['containers'][0]['image'])
                limits = self.guard(record, 'limits', **self.execution_limits(record))
                self.update(operation, resource_evidence=limits)
                payload = dict({k:v for k,v in record["request"].items() if k != "usage_tenant"}, working_bytes=self.config["working_bytes"], processes=self.config["processes"])
                prepared = json.loads(self.exec_collector(operation, ["prepared"]).stdout)
                if prepared["digest"] is None:
                    for file in record["request"]["files"]:
                        with (self.root / (operation + ".inputs") / file["file_id"]).open("rb") as source:
                            offset = 0
                            while True:
                                data = source.read(4194304)
                                if not data and offset:
                                    break
                                self.exec_collector(operation, ["write", file["scope"], file["path"], str(offset)], data)
                                offset += len(data)
                                if not data:
                                    break
                elif prepared["digest"] != record["request"]["digest"]:
                    raise StartupIdentityMismatch("running input identity changed")
                self.update(operation, executed=True, dispatch_at=record.get('dispatch_at') or time.time())
                # The collector stamps the start when it sets the deadline
                # and publishes the command, after verifying the inputs,
                # and returns the same stamp when hydrate is repeated after
                # a restart: a Check is charged from its command's start,
                # never for input checks or controller downtime. The
                # watchdog below counts from when hydrate returned.
                hydrated_reply = json.loads(self.exec_collector(
                    operation, ["hydrate"], json.dumps(payload).encode(), timeout=120).stdout)
                now = time.time()
                self.update(operation, status="running", running_at=now,
                            started_at=hydrated_reply.get("started_at") or now)
                hydrated = True
            current = self.get(operation)
            # A watchdog stop is delivered like a cancel, but it only settles the command as cancelled when
            # someone cancelled: a command that finished meanwhile settles from how it ended.
            if (current["cancel_requested"] or current.get("limit_stop_requested")) and "terminated" not in execution:
                try:
                    if "running" not in collector:
                        raise RuntimeError('collector unavailable for cancellation')
                    self.exec_collector(operation, ["cancel"])
                except Exception:
                    started = current.get('running_at') or current.get('started_at') or current.get('dispatch_at') or time.time()
                    if time.time() <= started + current['request']['seconds'] + 30:
                        raise
                    if self.guard(current, 'terminate').get('termination_confirmed') is not True:
                        raise RuntimeError('sandbox termination not confirmed') from None
                    current = self.update(operation, status='finishing', termination_confirmed=True,
                                          stop_confirmed_at=current.get('stop_confirmed_at') or time.time())
                    self.recover_stopped_shell(current)
                    break
            if "terminated" in execution:
                if current.get('profile') == profiles.DOCUMENT:
                    profiles.confirm_stop(self, current)
                terminal = execution["terminated"]
                current = self.update(operation, status="finishing", termination_confirmed=True,
                                      exit_code=terminal["exitCode"],
                                      stop_confirmed_at=current.get('stop_confirmed_at') or time.time(),
                                      terminated_at=current.get("terminated_at")
                                      or termination_time(terminal, current.get("started_at"), time.time()))
                if current.get("started_at") is None and "running" in collector:
                    # The controller stopped after hydrate published the
                    # command but before it journaled the start, and the
                    # command ended meanwhile: the collector kept the stamp.
                    stamp = json.loads(self.exec_collector(operation, ["prepared"]).stdout).get("started_at")
                    if stamp is not None:
                        current = self.update(operation, started_at=stamp)
                if "running" not in collector:
                    self.recover_stopped_shell(self.get(operation))
                    break
                captured = json.loads(self.exec_collector(operation, ["logs", str(self.config["output_bytes"]), "final"]).stdout)
                self.update(operation, stdout=captured['stdout'], truncated=captured['truncated'], output_fetched_at=time.time())
                diagnostic = None
                try:
                    outputs = self.harvest_outputs(self.get(operation))
                except Rejected as error:
                    if current.get('profile') != profiles.DOCUMENT or error.code != 413:
                        raise
                    outputs = []
                    diagnostic = {'code': 'OUTPUT_LIMIT', 'message': error.message}
                if terminal["exitCode"] != 0 and not captured["stdout"]:
                    log = self.kube(["logs", self.pod_name(operation), "-c", "execution", "--limit-bytes=16384"]).stdout.decode(errors="replace")
                    # An empty log says nothing: the exit code stands alone.
                    if log.strip():
                        diagnostic = {"code": "COMMAND_FAILED", "message": log}
                self.update(operation, status="cancelled" if current["cancel_requested"] else
                            ("completed" if terminal["exitCode"] == 0 and not diagnostic else "failed"),
                            output_harvested=True, finished_at=time.time(), stdout=captured["stdout"],
                            truncated=captured["truncated"], files=outputs, error=diagnostic,
                            deadline_expired=captured.get("deadline_expired"))
                # The staged inputs are no longer needed once the command ended;
                # removing them now frees the state volume while outputs wait.
                self.drop_inputs(operation)
                self.allocation_harvested(self.get(operation))
                # Retain the terminal journal and files before collecting Kubernetes resources.
                self.close_allocation(self.get(operation))
                break
            if hydrated and time.monotonic() - preview_at > 1:
                captured = json.loads(self.exec_collector(operation, ["logs", "16384", "window"]).stdout)
                self.update(operation, stdout=captured["stdout"], stdout_offset=captured["offset"],
                            truncated=captured["truncated"], output_fetched_at=time.time())
                preview_at = time.monotonic()
            if not hydrated and time.time() >= record['startup_at'] + START_LIMIT_SECONDS:
                raise RuntimeError("sandbox startup not confirmed")
            latest = self.get(operation)
            running_at = latest.get('running_at') or latest.get('started_at') or latest.get('dispatch_at') or time.time()
            if hydrated and time.time() > running_at + record["request"]["seconds"] + 30:
                raise RuntimeError("sandbox termination not confirmed after deadline")
            time.sleep(0.25)

    def refuse_undelivered(self, operation, refusal):
        """Record that an operation the caller has not seen delivered will never run.

        The caller cannot tell an unsent operation from a send it gave up on: `accept`
        may still be waiting for this lock, or listing Pods under it, long after the
        caller's timeout. This takes the same lock, so either `accept` recorded the
        operation first and this is an ordinary cancel, or this record stands and
        `accept` starts nothing and answers the send with this record. Another instance
        has another journal, whose silence proves nothing about the operation, so its
        cancel stays absent."""
        if (set(refusal) != {"digest", "instance"} or not isinstance(refusal["instance"], str)
                or not isinstance(refusal["digest"], str) or not refusal["digest"]):
            raise Rejected(400, "invalid cancel refusal")
        with self.lock:
            if refusal["instance"] != self.instance or self.path(operation).exists():
                return
            record = {"operation_id": operation, "digest": refusal["digest"], "wire_digest": None,
                      "status": "cancelled", "request": {}, "created_at": time.time(), "cancel_requested": True,
                      "termination_confirmed": True, "stdout": "", "truncated": False,
                      "files": [], "error": None, "executed": False}
            save(self.path(operation), record)
            self.aggregate.track(operation, record)

    def cancel(self, operation, refusal=None):
        # One decision under one lock. `commit_inputs` starts the command under this
        # lock, so a cancel that read `awaiting_files` and let go before writing
        # `cancelled` could be overtaken by that start, and its reply would say
        # "never ran" about a command that did.
        with self.lock:
            if refusal is not None:
                self.refuse_undelivered(operation, refusal)
            record = self.get(operation)
            if record["status"] == "awaiting_files":
                record = self.update(operation, status="cancelled", cancel_requested=True, termination_confirmed=True)
            elif record["status"] == "uncertain" and not record["termination_confirmed"]:
                record = self.update(operation, status="cancelling", cancel_requested=True)
                self.start(operation)
            elif record["status"] not in TERMINAL:
                record = self.update(operation, cancel_requested=True)
            return self.public(record)

    def activity(self):
        """Read-only activity; an unproven writer always prevents idle stop. It reads
        the aggregate only: no journal file is opened and the lock is held for two reads."""
        with self.lock:
            busy, completed = len(self.aggregate.unsettled), self.aggregate.last_completed
        jobs = getattr(self, 'external_agent_jobs', None)
        if jobs:
            active, last = jobs.activity()
            busy += active
            completed = max(completed, last)
        return {'protocol': 'aidash-runner-activity/1', 'counts': {'runner': busy},
                'busy': busy > 0, 'last_work_completed': completed}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def authorize(self):
        workload_tls.authorize(self.connection, self.command, self.path)

    def handle_request(self):
        runner = self.server.runner
        self.authorize()
        path = urlsplit(self.path).path
        if path.startswith(('/v2/journal-eval/', profiles.JOBS)):
            return profiles.dispatch(self, path)
        if path == '/v3/external-agent-jobs' or path.startswith('/v3/external-agent-jobs/'):
            return self.external_agent_job(runner, path)
        if self.command == 'GET' and path == '/v2/capacity-metrics':
            return runner.task_pods.capacity_metrics()
        if self.command == 'GET' and path == '/v2/storage-capacity':
            return runner.execution_pods.storage_capacity()
        if self.command == 'GET' and path == '/v2/allocations':
            return runner.task_pods.allocation_list()
        if self.command == 'POST' and path == '/v3/legacy-spaces/purge':
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 512:
                raise Rejected(413, 'legacy cleanup request limit')
            space = identity(json.loads(self.rfile.read(size))['scratch_space_id'])
            return runner.execution_pods.delete(space)
        if self.command == 'POST' and path in ('/v2/pods/health', '/v2/pods/request-system-reset'):
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 512:
                raise Rejected(413, 'allocation inspection request limit')
            request = json.loads(self.rfile.read(size))
            space = identity(request['scratch_space_id'])
            if path == '/v2/pods/request-system-reset':
                raise ExecutionPodError('settings_mismatch', 'Reset the affected Task Layer from the Scratch Space')
            rows = runner.task_pods.allocation_list(space)
            if len(rows) == 1:
                return rows[0]
            return dict(scratch_space_id=space, pod_uid=None, cause=None, asked=None, detail=None)
        if self.command == 'GET' and path in ('/v3/health', '/v2/health'):
            from helper_protocol import health
            observations = [dict(row['base'], generation=row['pod_generation'], pod_id=row['pod_id'])
                            for row in runner.task_pods.watch.snapshot()['pods']
                            if 'base' in row]
            info = health(runner.execution_pods.config)
            release_error = info.get('helper_release_error')
            error = getattr(runner.execution_pods, 'admission_error', None) or release_error
            verified = bool(runner.execution_pods.admitted) and not release_error
            return {'protocol': 'aidash-runner/3', 'verified': verified,
                    **({'pod_bases': observations} if observations else {}),
                    'error': error, **info}
        if self.command == 'GET' and path == '/v3/task-pods/observations':
            # The server's poll of the Runner observations (#1731). `boot` is
            # the Runner start it last saw; `after` its cursor in that start.
            query = parse_qs(urlsplit(self.path).query)
            boot = query.get('boot', [''])[0]
            after = query.get('after', ['0'])[0]
            if not after.isascii() or not after.isdecimal():
                raise ValueError('invalid observation cursor')
            return runner.task_pods.observations(boot, int(after))
        if self.command == 'POST' and path == '/v3/task-pool/reconcile':
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 8192:
                raise Rejected(413, 'pool request limit')
            request = json.loads(self.rfile.read(size))
            self.request_context = runner_log.request_context(path, request)
            return runner.task_pods.pool(request)
        if self.command == 'POST' and path == '/v3/task-pods/expand':
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 8192:
                raise Rejected(413, 'Task Pod expansion request limit')
            request = json.loads(self.rfile.read(size))
            if not isinstance(request, dict):
                raise ValueError('object required')
            self.request_context = runner_log.request_context(path, request)
            return runner.task_pods.expand(request)
        task_route = re.fullmatch(r'/v3/tasks/([0-9a-f-]{36})/(.+)', path)
        if task_route:
            path = '/v2/' + task_route[2]
        if self.command == 'POST' and task_route and (path in ('/v2/layer/checkpoint', '/v2/layer/quiesce', '/v2/layer/prune', '/v2/layer/prune-chunk', '/v2/layer/release') or path in (
                '/v2/pods/ensure', '/v2/pods/stop', '/v2/pods/delete',
                '/v2/commands/submit', '/v2/commands/result', '/v2/commands/refuse', '/v2/commands/stop',
                '/v2/runs/cancel', '/v2/runs/stop', '/v2/runs/stop_sessions',
                '/v2/background/ended', '/v2/background/list', '/v2/background/stop', '/v2/background/log', '/v2/changes', '/v2/viewers/heartbeat',
                '/v2/files/read', '/v2/files/search', '/v2/files/write', '/v2/files/manifest', '/v2/files/patch', '/v2/files/clear-thread', '/v2/files/clear-status', '/v2/files/usage',
                '/v2/previews/start', '/v2/previews/stop',
                '/v2/mcp/start', '/v2/mcp/call', '/v2/mcp/stop', '/v2/mcp/stop_run',
                '/v2/browser/start', '/v2/browser/call', '/v2/browser/state', '/v2/browser/stop', '/v2/browser/address',
                '/v2/python/start', '/v2/python/cell', '/v2/python/stop')):
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= (6 if path in ('/v2/mcp/call', '/v2/browser/call') else 2) * 1048576:
                raise Rejected(413, 'runner request limit')
            request = json.loads(self.rfile.read(size))
            if not isinstance(request, dict):
                raise ValueError('object required')
            self.request_context = runner_log.request_context(urlsplit(self.path).path, request)
            return runner.task_pods.request(task_route[1], path, request, self.dispatch_pod)
        if self.command == "POST" and path == "/v1/operations":
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 8 * 1048576:
                raise Rejected(413, "runner request limit")
            return runner.accept(json.loads(self.rfile.read(size)))
        if self.command == "GET" and path == "/v1/allocations/receipts":
            query = parse_qs(urlsplit(self.path).query)
            return runner.allocation_receipts(query.get('after', [''])[0], int(query.get('limit', ['16'])[0]))
        allocation_match = re.fullmatch(r"/v1/allocations/([0-9a-f-]+)/ack", path)
        if self.command == "POST" and allocation_match:
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 256:
                raise Rejected(400, 'invalid allocation acknowledgement')
            receipt = json.loads(self.rfile.read(size))
            return runner.acknowledge_allocation(allocation_match[1], receipt['instance'], receipt['digest'])
        parts = path.split("/")
        if len(parts) in (4, 5, 6) and parts[1:3] == ["v1", "operations"]:
            operation = identity(parts[3])
            # Only an undelivered cancellation may address an absent ID.
            # Never let a concurrent isolated admission fill an absent read.
            if parts[4:] != ['cancel'] and runner.get(operation).get('profile'):
                raise Rejected(404, 'operation unavailable')
        if len(parts) == 6 and parts[1:3] == ["v1", "operations"]:
            operation = identity(parts[3])
            offset = int(parse_qs(urlsplit(self.path).query).get("offset", ["0"])[0])
            if self.command == "POST" and parts[4] == "inputs":
                size = int(self.headers.get("Content-Length", "0"))
                if not 0 < size <= 6 * 1048576:
                    raise Rejected(413, "chunk request limit")
                data = base64.b64decode(json.loads(self.rfile.read(size))["data"], validate=True)
                return runner.input_chunk(operation, parts[5], offset, data)
            if self.command == "GET" and parts[4] == "files":
                return runner.output_chunk(operation, parts[5], offset)
        if len(parts) in (4, 5) and parts[1:3] == ["v1", "operations"]:
            operation = identity(parts[3])
            if self.command == "GET" and len(parts) == 4:
                return runner.public(runner.get(operation))
            if self.command == "POST" and parts[4:] == ["cancel"]:
                size = int(self.headers.get("Content-Length", "0"))
                if size > 256:
                    raise Rejected(413, "cancel request limit")
                refusal = json.loads(self.rfile.read(size)) if size else None
                with runner.lock:
                    if runner.path(operation).exists() and runner.get(operation).get('profile'):
                        raise Rejected(404, 'operation unavailable')
                    return runner.cancel(operation, refusal)
            if self.command == "POST" and parts[4:] == ["start"]:
                return runner.commit_inputs(operation)
            if self.command == "POST" and parts[4:] == ["ack"]:
                size = int(self.headers.get("Content-Length", "0"))
                if not 0 < size <= 256:
                    raise Rejected(400, "invalid receipt")
                body = json.loads(self.rfile.read(size))
                return runner.acknowledge(operation, body["digest"], body.get("output_digest"))
        session_match = re.fullmatch(r"/v1/sessions/([0-9a-f-]+)(/stop)?", path)
        if session_match:
            if profiles.binding_path(runner, session_match[1]).exists():
                raise Rejected(404, 'session unavailable')
            if self.command == "GET" and not session_match[2]:
                return runner.session(session_match[1])
            if self.command == "POST" and session_match[2]:
                size = int(self.headers.get("Content-Length", "0"))
                if not 0 <= size <= 256:
                    raise Rejected(413, "session stop request limit")
                body = json.loads(self.rfile.read(size)) if size else None
                if body is not None and (not isinstance(body, dict) or set(body) not in (set(), {"instance"}) or ("instance" in body and not isinstance(body["instance"], str))):
                    raise Rejected(400, "invalid session stop request")
                return runner.stop_session(session_match[1], body.get("instance") if body else None)
        if self.command == "GET" and path == "/v1/health":
            return {"protocol": "aidash-runner/1", "runtime_class": runner.config["runtime_class"],
                    "image": runner.config["image"], "maximum_seconds": runner.config["maximum_seconds"],
                    "instance": runner.instance, "verified": runner.verified, "probe": runner.probe, "python_verified": runner.python_verified}
        if self.command == 'GET' and path == '/v1/activity':
            return runner.activity()
        raise Rejected(404, "runner route unavailable")

    def external_agent_job(self, runner, path):
        jobs = getattr(runner, 'external_agent_jobs', None)
        if jobs is None:
            raise Rejected(404, 'External Agent jobs unavailable')
        if self.command == 'GET' and path == '/v3/external-agent-jobs':
            return {'protocol': 'aidash-external-agent-jobs/1', 'verified': runner.proven, 'sign_in': True}
        if self.command == 'POST' and path == '/v3/external-agent-jobs':
            from external_agent_jobs import MAX_REQUEST
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 2 * MAX_REQUEST + 1024:
                raise Rejected(413, 'External Agent job request limit')
            return jobs.accept(json.loads(self.rfile.read(size)))
        transfer = re.fullmatch(r'/v3/external-agent-jobs/([0-9a-f-]{36})/(inputs|artifacts)/([0-9a-f-]{36})', path)
        if transfer:
            offset = int(parse_qs(urlsplit(self.path).query).get('offset', ['0'])[0])
            operation, transfer_kind, file_id = transfer.groups()
            if self.command == 'POST' and transfer_kind == 'inputs':
                size = int(self.headers.get('Content-Length', '0'))
                if not 0 < size <= 6 * 1048576:
                    raise Rejected(413, 'External Agent chunk request limit')
                data = base64.b64decode(json.loads(self.rfile.read(size))['data'], validate=True)
                return jobs.input_chunk(operation, file_id, offset, data)
            if self.command == 'GET' and transfer_kind == 'artifacts':
                return jobs.output_chunk(operation, file_id, offset)
        match = re.fullmatch(r'/v3/external-agent-jobs/([0-9a-f-]{36})(/cancel|/ack|/auth|/auth/callback|/start|/permissions/[0-9A-Za-z_-]{1,64})?', path)
        if match:
            if self.command == 'GET' and match[2] is None:
                return jobs.status(match[1])
            if self.command == 'GET' and match[2] == '/auth':
                return jobs.auth_challenge(match[1])
            if self.command == 'POST' and match[2] == '/auth/callback':
                size = int(self.headers.get('Content-Length', '0'))
                if not 0 < size <= 16384:
                    raise Rejected(413, 'External Agent callback request limit')
                payload = json.loads(self.rfile.read(size))
                return jobs.deliver_auth_callback(match[1], payload.get('callback_url'))
            if self.command == 'POST' and match[2] and match[2].startswith('/permissions/'):
                size = int(self.headers.get('Content-Length', '0'))
                if not 0 < size <= 4096:
                    raise Rejected(413, 'External Agent permission answer limit')
                payload = json.loads(self.rfile.read(size))
                return jobs.answer_permission(match[1], match[2][len('/permissions/'):], payload.get('answer'))
            if self.command == 'POST' and match[2] == '/start':
                return jobs.commit_inputs(match[1])
            if self.command == 'POST' and match[2] == '/cancel':
                return jobs.cancel(match[1])
            if self.command == 'POST' and match[2] == '/ack':
                return jobs.acknowledge(match[1])
        raise Rejected(404, 'External Agent job route unavailable')

    @staticmethod
    def dispatch_pod(controller, path, request):
        if path.startswith('/v2/layer/'):
            from layer_checkpoint import checkpoint
            return checkpoint(controller, path, request)
        if path == '/v2/pods/ensure':
            return controller.ensure(request)
        if path == '/v2/pods/stop':
            return controller.stop(request['scratch_space_id'])
        if path == '/v2/pods/delete':
            # Only the server's Task Layer cleanup retries a pending purge.
            # Admission and local maintenance call delete directly and wait.
            return controller.delete(
                request['scratch_space_id'], defer_storage='claim_name' in controller.config
            )
        if path == '/v2/commands/submit':
            return controller.submit_command(request)
        if path == '/v2/commands/result':
            return controller.command_result(request['operation_id'])
        if path == '/v2/commands/refuse':
            return controller.refuse_command(request['operation_id'], request['scratch_space_id'], request['run_id'])
        if path == '/v2/commands/stop':
            return controller.stop_command(request['operation_id'])
        if path == '/v2/runs/cancel':
            return controller.cancel_run(request['scratch_space_id'], request['run_id'])
        if path == '/v2/runs/stop':
            return controller.stop_run(request['scratch_space_id'], request['run_id'],
                                                  reason=request.get('reason', 'stopped'))
        if path == '/v2/runs/stop_sessions':
            return controller.stop_sessions(request['scratch_space_id'], request['run_id'])
        if path == '/v2/background/ended':
            return controller.background_ended(
                request['scratch_space_id'], request['run_id'], request['operation_id'],
                request.get('pod_uid'))
        if path == '/v2/background/list':
            return controller.background_processes(request['scratch_space_id'])
        if path == '/v2/background/stop':
            return controller.stop_background(request['operation_id'])
        if path == '/v2/background/log':
            return controller.background_log(request)
        if path == '/v2/files/clear-thread':
            return controller.clear_thread(request)
        if path.startswith('/v2/files/'):
            return controller.file_operation(path.rsplit('/', 1)[-1], request)
        if path == '/v2/previews/start':
            return controller.start_preview(request)
        if path == '/v2/previews/stop':
            return controller.stop_preview(request['operation_id'])
        if path == '/v2/mcp/start':
            return controller.start_mcp(request)
        if path == '/v2/mcp/call':
            return controller.call_mcp(request)
        if path == '/v2/mcp/stop':
            return controller.stop_mcp(request['operation_id'])
        if path == '/v2/mcp/stop_run':
            return controller.stop_mcp_run(request['scratch_space_id'], request['run_id'])
        if path == '/v2/browser/start':
            return controller.start_browser(request)
        if path == '/v2/browser/call':
            return controller.call_browser(request)
        if path == '/v2/browser/state':
            return controller.browser_state(request['run_id'])
        if path == '/v2/browser/address':
            return controller.browser_address(request['scratch_space_id'], request['run_id'])
        if path == '/v2/browser/stop':
            return controller.stop_browser(request['run_id'])
        if path == '/v2/viewers/heartbeat':
            return controller.viewer_heartbeat(request['scratch_space_id'], request['viewer_id'])
        if path == '/v2/python/start':
            return controller.start_python(request['scratch_space_id'], request['run_id'], request.get('proxy_credential'))
        if path == '/v2/python/cell':
            return controller.python_cell(request)
        if path == '/v2/python/stop':
            return controller.stop_python(request['scratch_space_id'], request['run_id'])
        return controller.change_log(request['scratch_space_id'], request.get('offset', 0),
                                                request.get('limit', 65536))

    def respond(self):
        started = time.monotonic()
        token = runner_log.set_trace_id(runner_log.parse_traceparent(self.headers.get('traceparent')))
        path = urlsplit(self.path).path
        self.request_context = runner_log.request_context(path)
        try:
            self.respond_inner(path, started)
        finally:
            runner_log.reset_trace_id(token)

    def respond_inner(self, path, started):
        from layer_checkpoint import ArchiveStream

        try:
            data, status = self.handle_request(), 200
            if isinstance(data, ArchiveStream):
                return self.send_stream(path, data, started)
        except ExecutionPodError as error:
            status = (404 if error.code in ('command_not_found', 'browser_unavailable', 'browser_not_started') else
                      503 if error.code in ('queue_full', 'startup_timeout', 'volume_attach_failed', 'volume_mount_failed',
                                            'image_missing', 'image_unauthorized', 'image_pull', 'crash_loop',
                                            'unschedulable', 'node_lost', 'admission_unverified', 'startup_failed', 'pod_unavailable', 'pod_updating', 'node_cache_full',
                                            'change_log_unavailable') else 409)
            data = {'code': error.code, 'message': error.message}
            if error.detail:
                data['detail'] = error.detail
        except Rejected as error:
            data, status = ({'code': 'request_rejected', 'message': error.message}
                            if urlsplit(self.path).path.startswith(('/v2/', '/v3/')) else {'error': error.message}), error.code
        except (ValueError, KeyError, TypeError) as error:
            data, status = ({'code': 'invalid_request', 'message': str(error) or 'invalid request'}
                            if urlsplit(self.path).path.startswith(('/v2/', '/v3/')) else {'error': str(error)}), 400
        except Exception:
            log.exception('request failed unexpectedly')
            data, status = ({'code': 'runner_unavailable', 'message': 'runner control unavailable'}
                            if urlsplit(self.path).path.startswith(('/v2/', '/v3/')) else {'error': 'runner control unavailable'}), 503
        encoded = json.dumps(data, separators=(",", ":")).encode()
        # Logged before the write so the line exists once the client has its answer.
        self.log_request_line(path, status, data, started)
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(encoded)

    def send_stream(self, path, stream, started):
        """Send a body the Runner reads as it goes (a Task Layer archive), never staging it.

        A failure after the headers ends the connection without the last
        chunk, so the reader sees a cut stream instead of a short archive.
        """
        sent = 0
        try:
            self.send_response(200)
            self.send_header('Content-Type', stream.content_type)
            self.send_header('Transfer-Encoding', 'chunked')
            self.send_header('Cache-Control', 'no-store')
            self.end_headers()
            for chunk in stream.chunks:
                if chunk:
                    self.wfile.write(b'%x\r\n' % len(chunk) + chunk + b'\r\n')
                    sent += len(chunk)
            self.wfile.write(b'0\r\n\r\n')
            status = 200
        except Exception as error:
            self.close_connection = True
            status = 503
            log.warning('Task Layer archive stream ended after %d bytes: %s' % (sent, error))
        finally:
            stream.close()
        self.log_request_line(path, status, {'code': 'runner_unavailable'} if status != 200 else {}, started)

    def tus_respond(self):
        """tus 1.0 receiver for Space Base blobs. Bodies are raw bytes, never JSON."""
        from base_transfer import MAX_PATCH_BYTES, TransferError, blob_state, receive_blob
        from node_cache import digest

        headers = {'Tus-Resumable': '1.0.0', 'Cache-Control': 'no-store'}
        # A response sent before the body is read must close the connection, or the
        # unread bytes are parsed as the next request (or reset the peer).
        unread = self.command == 'PATCH'
        try:
            self.authorize()
            match = re.fullmatch(r'/v3/spaces/([0-9A-Fa-f-]{36})/base/blobs/([0-9a-f]{64})', urlsplit(self.path).path)
            if match is None:
                raise Rejected(404, 'runner route unavailable')
            space, checksum = identity(match[1]), digest(match[2])
            folder = self.server.runner.task_pods.space_staging(space)
            if self.command == 'OPTIONS':
                headers.update({'Tus-Version': '1.0.0', 'Tus-Extension': 'creation-defer-length'})
                return self.tus_send(204, headers)
            if self.headers.get('Tus-Resumable') != '1.0.0':
                headers['Tus-Version'] = '1.0.0'
                raise Rejected(412, 'Tus-Resumable 1.0.0 required')
            if self.command == 'HEAD':
                offset, length = blob_state(folder, checksum)
                headers['Upload-Offset'] = str(offset)
                if length is None:
                    headers['Upload-Defer-Length'] = '1'
                else:
                    headers['Upload-Length'] = str(length)
                return self.tus_send(200, headers)
            try:
                size = int(self.headers['Content-Length'])
            except (KeyError, ValueError):
                raise Rejected(400, 'Content-Length required') from None
            if not 0 <= size <= MAX_PATCH_BYTES:
                raise Rejected(413, 'Space Base segment limit')
            body = self.rfile.read(size)
            unread = False
            if len(body) != size:
                self.close_connection = True
                return
            if self.headers.get('Content-Type') != 'application/offset+octet-stream':
                raise Rejected(415, 'application/offset+octet-stream required')
            try:
                offset = int(self.headers['Upload-Offset'])
                declared = self.headers.get('Upload-Length')
                length = None if declared is None else int(declared)
            except (KeyError, ValueError):
                raise Rejected(400, 'Upload-Offset and Upload-Length must be integers') from None
            if offset < 0 or (length is not None and length < 0):
                raise Rejected(400, 'negative Upload-Offset or Upload-Length')
            headers['Upload-Offset'] = str(receive_blob(folder, checksum, offset, length, body))
            return self.tus_send(204, headers)
        except TransferError as error:
            status, code, message = error.status, error.code, error.message
        except Rejected as error:
            status, code, message = error.code, 'request_rejected', error.message
        except (ValueError, KeyError, TypeError) as error:
            status, code, message = 400, 'invalid_request', str(error) or 'invalid request'
        except Exception:
            status, code, message = 503, 'runner_unavailable', 'runner control unavailable'
        if unread:
            self.close_connection = True
            headers['Connection'] = 'close'
        encoded = json.dumps({'code': code, 'message': message}, separators=(',', ':')).encode()
        headers['Content-Type'] = 'application/json'
        self.tus_send(status, headers, b'' if self.command == 'HEAD' else encoded, len(encoded))

    def tus_send(self, status, headers, body=b'', length=None):
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name, value)
        if status != 204:
            self.send_header('Content-Length', str(len(body) if length is None else length))
        self.end_headers()
        if body:
            self.wfile.write(body)

    def log_request_line(self, path, status, data, started):
        # One logfmt line per request, after the status is known. Logging never fails the request.
        try:
            task_route = re.fullmatch(r'/v3/tasks/[0-9a-f-]{36}/(.+)', path)
            level = runner_log.request_level(self.command, path, status, task_route and '/v2/' + task_route[1])
            if log.isEnabledFor(level):
                code = data.get('code') if status >= 400 and isinstance(data, dict) else None
                log.log(level, runner_log.request_line(
                    self.command, path, status, int((time.monotonic() - started) * 1000),
                    self.request_context, code, runner_log.current_trace_id()))
        except Exception:
            pass

    do_POST = respond
    do_GET = respond
    do_HEAD = tus_respond
    do_PATCH = tus_respond
    do_OPTIONS = tus_respond

    def log_message(self, *_):
        pass


def main():
    runner_log.configure()
    try:
        profile = json.loads(Path(os.environ["AIDASH_CAPABILITY_PROFILE"]).read_bytes())
        config = dict(profile, **profile["runner"])
        runner = Runner(config)
        server = workload_tls.WorkloadServer((config["listen_host"], config["listen_port"]), Handler,
                                            os.environ.get("AIDASH_WORKLOAD_DIR", "/run/aidash/workload"))
        server.runner = runner
        server.serve_forever()
    except BaseException:
        # Recovered commands are watched on non-daemon threads. An exception
        # that ends startup after they began would otherwise leave this process
        # alive and serving nothing, so leave explicitly and let it restart.
        log.critical('Runner control failed to start', exc_info=True)
        for handler in log.handlers + log.parent.handlers:
            handler.flush()
        os._exit(1)


if __name__ == "__main__":
    main()
