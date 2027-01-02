#!/usr/bin/env python3
"""Refuse to start rig work unless its kind node's Scratch Space storage works now (#1832).

A Runner admits Execution Pods once at startup; the node can restart later and
lose its loop-backed volume group. Before submitting work, check that

1. a /v3/health reply fetched within 120 s shows admitted Execution Pods,
2. the node's boot unit verified the recorded backing files in this VM boot, and
3. a fresh 1 GiB claim binds, takes a 16 MiB write and is released.

Nothing is repaired. Exit status 0 means verified; 1 prints the reason.

  check-rig-scratch-storage.py --kubeconfig FILE --execution-pods FILE --runner-health FILE
"""
import argparse
import json
import subprocess
import sys
import time
import uuid
from pathlib import Path

NAMESPACE = 'aidash-rig-check'
STATUS = '/var/lib/aidash-scratch-volumes.status.json'
PROBE_BYTES = 16 << 20
CLAIM_BYTES = 1 << 30
BIND_SECONDS = 120
RELEASE_SECONDS = 120
HEALTH_MAX_AGE_SECONDS = 120
WRITE_PROBE = ('import hashlib,os\n'
               'data=os.urandom({0})\n'
               'with open("/check/probe","wb") as f:\n'
               '    f.write(data); f.flush(); os.fsync(f.fileno())\n'
               'with open("/check/probe","rb") as f:\n'
               '    same=hashlib.sha256(f.read()).digest()==hashlib.sha256(data).digest()\n'
               'os.unlink("/check/probe")\n'
               'print("verified" if same else "mismatch")\n').format(PROBE_BYTES)


class Refused(Exception):
    pass


class Rig:
    def __init__(self, kubectl, docker, node, storage_class, image,
                 run=subprocess.run, clock=time.monotonic, sleep=time.sleep):
        self.kubectl, self.docker, self.node = kubectl, docker, node
        self.storage_class, self.image = storage_class, image
        self.run, self.clock, self.sleep = run, clock, sleep

    def output(self, command, data=None):
        result = self.run(command, input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        if result.returncode:
            raise Refused('{} failed: {}'.format(' '.join(command[-3:]), result.stderr.strip()[-300:]))
        return result.stdout

    def kube(self, *arguments, data=None):
        return self.output(self.kubectl + list(arguments), data)

    def get(self, kind, name):
        result = self.run(self.kubectl + ['-n', NAMESPACE, 'get', kind, name, '-o', 'json'],
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        return json.loads(result.stdout) if result.returncode == 0 else None

    def wait(self, seconds, ready, failure):
        deadline = self.clock() + seconds
        while self.clock() < deadline:
            value = ready()
            if value:
                return value
            self.sleep(1)
        raise Refused(failure)


def node_status(rig, node=None):
    """The boot unit's verdict, valid only for the current VM boot."""
    target = node or rig.node
    if not target:
        raise Refused('the probe Pod did not report a scheduled node')
    exec_ = rig.docker + ['exec', target]
    try:
        status = json.loads(rig.output(exec_ + ['cat', STATUS]))
    except ValueError:
        raise Refused('the node storage status is unreadable') from None
    boot = rig.output(exec_ + ['cat', '/proc/sys/kernel/random/boot_id']).strip()
    if status.get('boot_id') != boot:
        raise Refused('the node storage status is from an earlier boot; the boot unit did not run')
    if status.get('state') != 'verified':
        raise Refused('the node refused its storage: {}'.format(status.get('reason') or status.get('state')))


def probe_storage(rig):
    name = 'scratch-check-' + uuid.uuid4().hex[:10]
    claim = {'apiVersion': 'v1', 'kind': 'PersistentVolumeClaim', 'metadata': {'name': name},
             'spec': {'accessModes': ['ReadWriteOnce'], 'storageClassName': rig.storage_class,
                      'resources': {'requests': {'storage': str(CLAIM_BYTES)}}}}
    pod_spec = {'restartPolicy': 'Never',
                'containers': [{'name': 'check', 'image': rig.image, 'imagePullPolicy': 'Never',
                                'command': ['python3', '-I', '-c', WRITE_PROBE],
                                'volumeMounts': [{'name': 'check', 'mountPath': '/check'}]}],
                'volumes': [{'name': 'check', 'persistentVolumeClaim': {'claimName': name}}]}
    if rig.node:
        pod_spec['nodeSelector'] = {'kubernetes.io/hostname': rig.node}
    pod = {'apiVersion': 'v1', 'kind': 'Pod', 'metadata': {'name': name}, 'spec': pod_spec}
    rig.kube('apply', '-f', '-', data=json.dumps({'apiVersion': 'v1', 'kind': 'Namespace',
                                                   'metadata': {'name': NAMESPACE}}))
    volume = None
    scheduled_node = rig.node
    try:
        rig.kube('-n', NAMESPACE, 'create', '-f', '-', data=json.dumps({'apiVersion': 'v1', 'kind': 'List',
                                                                        'items': [claim, pod]}))
        volume = rig.wait(BIND_SECONDS, lambda: (rig.get('pvc', name) or {}).get('spec', {}).get('volumeName'),
                          'the storage driver did not provide a volume within {} s'.format(BIND_SECONDS))

        def finished():
            obj = rig.get('pod', name) or {}
            phase = obj.get('status', {}).get('phase')
            return obj if phase in ('Succeeded', 'Failed') else None

        done_pod = rig.wait(BIND_SECONDS, finished, 'the write probe did not finish within {} s'.format(BIND_SECONDS))
        scheduled_node = done_pod.get('spec', {}).get('nodeName') or scheduled_node
        phase = done_pod.get('status', {}).get('phase')
        log = rig.kube('-n', NAMESPACE, 'logs', name).strip()
        if phase != 'Succeeded' or log != 'verified':
            raise Refused('the {} MiB write probe failed: {}'.format(PROBE_BYTES >> 20, log[-300:] or phase))
    finally:
        rig.run(rig.kubectl + ['-n', NAMESPACE, 'delete', 'pod,pvc', name, '--ignore-not-found', '--wait=false'],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    rig.wait(RELEASE_SECONDS, lambda: not rig.kube('get', 'pv', volume, '--ignore-not-found', '-o', 'name').strip(),
             'volume {} was not released within {} s'.format(volume, RELEASE_SECONDS))
    return scheduled_node


def runner_admitted(path, now=time.time):
    path = Path(path)
    if now() - path.stat().st_mtime > HEALTH_MAX_AGE_SECONDS:
        raise Refused('Runner health {} is older than {} s'.format(path, HEALTH_MAX_AGE_SECONDS))
    health = json.loads(path.read_text())
    if health.get('verified') is not True:
        raise Refused('the Runner has not admitted Execution Pods: {}'.format(health.get('error')))


def check(rig, health):
    # The reply's age counts from before the probes, which may take minutes.
    runner_admitted(health)
    if rig.node:
        node_status(rig)
        probe_storage(rig)
    else:
        scheduled_node = probe_storage(rig)
        node_status(rig, scheduled_node)


def main(arguments=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--kubeconfig', required=True)
    parser.add_argument('--kubectl', default='kubectl')
    parser.add_argument('--execution-pods', required=True, help="the Runner's execution-pods.json")
    parser.add_argument('--runner-health', required=True, help='a /v3/health reply fetched just before')
    parser.add_argument('--node', default=None, help='optional specific node to probe; defaults to Pod spec.nodeName')
    args = parser.parse_args(arguments)
    execution = json.loads(Path(args.execution_pods).read_text())
    # cache_command is the docker command with its options, then `exec -i NODE ...`.
    docker = (
        execution['cache_command'][:execution['cache_command'].index('exec')]
        if 'cache_command' in execution and 'exec' in execution['cache_command']
        else ['docker']
    )
    rig = Rig([args.kubectl, '--kubeconfig', args.kubeconfig], docker,
              args.node, execution['storage_class'], execution['helper_image'])
    try:
        check(rig, args.runner_health)
    except Refused as refusal:
        print('scratch storage refused: {}'.format(refusal), file=sys.stderr)
        return 1
    print('scratch storage verified')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
