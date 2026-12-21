"""Runner observations of Task Pods, Task Layer volumes and nodes (#1731, ADR 0217).

The Runner keeps no Pod or Layer state. It watches labelled Kubernetes objects,
holds the latest copy of each in memory, and reports what it saw: a snapshot of
every object and the events since the server's cursor. The server decides every
transition. A restart loses only the events; the next complete snapshot
replaces them.

The wire format is `crates/aidash-domain/src/scratch/lifecycle/observation.rs`.
"""

from collections import deque
from contextlib import contextmanager
from datetime import datetime, timezone
import json
import subprocess
import threading
import time
from urllib.parse import quote
from uuid import UUID, uuid4

from runner_log import get_logger

log = get_logger('task_pod_watch')

LABEL_LAYER = 'aidash.run/task-layer'
LABEL_SPACE = 'aidash.run/scratch-space'
LABEL_POD = 'aidash.run/pod'
LABEL_POD_GENERATION = 'aidash.run/pod-generation'
LABEL_TASK_GENERATION = 'aidash.run/task-generation'
# The disposable startup admission probe is no Execution Pod row.
LABEL_ADMISSION = 'aidash.run/admission'
# A Warm Pod is ready once its node cache and guard were verified.
POOL_READY = 'aidash.run/pool-ready'

RESYNC_SECONDS = 300
# The server polls every 10 s. Events older than this many entries are
# dropped; the next complete snapshot carries what they reported.
EVENT_LIMIT = 10000
KINDS = ('pods', 'volumes', 'nodes')
LEASE_SECONDS = 30


def layer_labels(binding):
    """The labels a Task Pod and its claim carry for this placement."""
    labels = {
        LABEL_LAYER: binding['layer_id'],
        LABEL_SPACE: binding['scratch_space_id'],
        LABEL_POD: binding['pod_id'],
        LABEL_POD_GENERATION: str(binding['pod_generation']),
    }
    if binding.get('task_generation') is not None:
        labels[LABEL_TASK_GENERATION] = str(binding['task_generation'])
    return labels


def generation(value):
    """A generation label, or None when it is absent or malformed."""
    if not isinstance(value, str) or not value.isascii() or not value.isdecimal():
        return None
    number = int(value)
    return number if 1 <= number <= (1 << 63) - 1 else None


def uuid_label(value):
    try:
        return value if isinstance(value, str) and str(UUID(value)) == value else None
    except ValueError:
        return None


def pod_labels(pod):
    """(pod_id, pod_generation, task_layer_id, task_generation) from a Pod's labels.

    A Warm Pod has no Task generation; it reports no Task Layer. Returns None
    when the labels cannot name an Execution Pod row.
    """
    labels = (pod.get('metadata') or {}).get('labels') or {}
    pod_id = uuid_label(labels.get(LABEL_POD))
    pod_generation = generation(labels.get(LABEL_POD_GENERATION))
    layer = uuid_label(labels.get(LABEL_LAYER))
    if pod_id is None or pod_generation is None or layer is None:
        return None
    task_generation = None
    if LABEL_TASK_GENERATION in labels:
        task_generation = generation(labels[LABEL_TASK_GENERATION])
        if task_generation is None:
            return None
    return pod_id, pod_generation, layer if task_generation is not None else None, task_generation


def timestamp(now):
    return datetime.fromtimestamp(int(now), timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


def _observation(kind, now, *, pod_id=None, task_layer_id=None, pod_generation=None,
                 task_generation=None, **fields):
    return dict(pod_id=pod_id, task_layer_id=task_layer_id, pod_generation=pod_generation,
                task_generation=task_generation, observed_at=timestamp(now), kind=kind, **fields)


def pod_gone(now, ids, uid, reason):
    if reason not in ('stopped', 'lost', 'oom', 'evicted'):
        raise ValueError('unknown Pod end reason')
    return _observation('pod_gone', now, **ids, uid=uid, reason=reason)


def termination_confirmed(now, ids, uid):
    return _observation('termination_confirmed', now, **ids, uid=uid)


def volume_resized(now, task_layer_id, task_generation, size):
    return _observation('volume_resized', now, task_layer_id=task_layer_id,
                        task_generation=task_generation, bytes=size)


def node_gone(now, node, uid=None, boot_id=None):
    """A lost Node incarnation: ``uid`` alone ends every boot of that Node
    object, ``boot_id`` too ends only that boot. The server never applies
    either to a later boot."""
    return _observation('node_gone', now, node=node, uid=uid, boot_id=boot_id)


def orphan_observed(now, orphan, name):
    if orphan not in ('pod', 'volume'):
        raise ValueError('unknown orphan kind')
    return _observation('orphan_observed', now, orphan=orphan, name=name)


# Every kind the Runner emits itself. The server derives pod_started,
# volume_gone and snapshot_uploaded from snapshots and call answers.
EMITTED = {
    'pod_gone': pod_gone,
    'termination_confirmed': termination_confirmed,
    'volume_resized': volume_resized,
    'node_gone': node_gone,
    'orphan_observed': orphan_observed,
}


def pod_ids(identity):
    pod_id, pod_generation, layer, task_generation = identity
    return dict(pod_id=pod_id, pod_generation=pod_generation, task_layer_id=layer,
                task_generation=task_generation)


def ended(pod):
    """Whether no sandbox of this Pod object can run any more."""
    status = pod.get('status') or {}
    if status.get('phase') in ('Failed', 'Succeeded'):
        return True
    return any(item.get('name') == 'execution' and 'terminated' in (item.get('state') or {})
               for item in status.get('containerStatuses') or [])


def end_reason(pod):
    """What the kubelet says ended a Pod: oom, evicted or lost."""
    status = pod.get('status') or {}
    evicted = status.get('reason') == 'Evicted'
    for key in ('initContainerStatuses', 'containerStatuses'):
        for container in status.get(key) or []:
            reason = ((container.get('state') or {}).get('terminated') or {}).get('reason')
            if reason == 'OOMKilled' and container.get('name') == 'execution':
                return 'oom'
            if reason in ('OOMKilled', 'Evicted'):
                evicted = True
    return 'evicted' if evicted else 'lost'


def stop_reason(reason):
    """Map a stop the Runner carried out to the reason it reports."""
    if reason == 'pod_oom':
        return 'oom'
    if reason == 'pod_evicted':
        return 'evicted'
    if reason in ('pod_lost', 'startup_failed'):
        return 'lost'
    return 'stopped'


def quantity(value):
    from execution_pod import quantity_bytes

    try:
        return int(quantity_bytes(value))
    except (KeyError, TypeError, ValueError):
        return None


def claim_bytes(claim):
    return quantity(((claim.get('status') or {}).get('capacity') or {}).get('storage'))


def claim_name_of(pod):
    for volume in (pod.get('spec') or {}).get('volumes') or []:
        if volume.get('name') == 'scratch':
            return (volume.get('persistentVolumeClaim') or {}).get('claimName')
    return None


def node_identity(node):
    meta = node.get('metadata') or {}
    return meta.get('uid'), ((node.get('status') or {}).get('nodeInfo') or {}).get('bootID')


def _row_order(row):
    # A snapshot lists rows in one order, whatever order Kubernetes sent them in.
    return tuple(str(value) for value in row.values())


class TaskPodWatch:
    """In-memory copy of labelled Pods, claims and nodes, and the events seen since start."""

    def __init__(self, runner):
        self.runner = runner
        self.boot = str(uuid4())
        self.lock = threading.RLock()
        self.objects = {kind: {} for kind in KINDS}
        # One list/watch loop per kind. Calls may refresh objects during the list.
        self.listing = {}
        self.listed_at = {}
        self.live = {kind: False for kind in KINDS}
        self.events = deque(maxlen=EVENT_LIMIT)
        self.sequence = 0
        # (pod_id, pod_generation) pairs seen ending in this Runner life. A late
        # retry never starts one again; the server's generations fence the rest.
        self.ended = set()
        # How each Pod ended, by uid: its end is reported once per Runner life
        # (a restart reports a Pod object still there again, once), and a
        # command that lost its stream reads why.
        self.end_reasons = {}
        self.orphans = set()
        # Pod name -> reason, for stops the Runner itself carried out.
        self.stopping = {}
        self.inflight = {}

    # Events -------------------------------------------------------------

    def emit(self, observation):
        with self.lock:
            self.sequence += 1
            self.events.append((self.sequence, observation))
            if observation['kind'] == 'pod_gone':
                self.end_reasons[observation['uid']] = observation['reason']
                while len(self.end_reasons) > EVENT_LIMIT:
                    self.end_reasons.pop(next(iter(self.end_reasons)))

    def requested(self, name, reason):
        """A stop the Runner is about to carry out: its end is reported with this reason."""
        with self.lock:
            self.stopping.pop(name, None)
            self.stopping[name] = stop_reason(reason)
            while len(self.stopping) > EVENT_LIMIT:
                self.stopping.pop(next(iter(self.stopping)))

    def termination_confirmed(self, binding, uid, now=None):
        """The node guard proved that this incarnation's sandbox stopped."""
        ids = dict(pod_id=binding['pod_id'], pod_generation=binding['pod_generation'],
                   task_layer_id=binding['layer_id'] if binding.get('task_id') else None,
                   task_generation=binding.get('task_generation') if binding.get('task_id') else None)
        self.emit(termination_confirmed(time.time() if now is None else now, ids, uid))

    @contextmanager
    def request(self):
        """Mark a call that may create a Pod. Until it returns, settled_at stays before it."""
        token = object()
        with self.lock:
            self.inflight[token] = time.time()
        try:
            yield
        finally:
            with self.lock:
                del self.inflight[token]

    # Cache --------------------------------------------------------------

    def replace(self, kind, items, now=None, *, list_version=None):
        """A complete list of one kind: what disappeared since the last copy is gone."""
        now = time.time() if now is None else now
        with self.lock:
            current = {self._key(kind, item): item for item in items
                       if isinstance(item, dict) and self._key(kind, item)}
            # Compare a concurrent refresh to the listed object, or to the
            # list itself when absent. For opaque versions keep the refresh.
            boundary = {'metadata': {'resourceVersion': list_version}}
            for key in self.listing.get(kind, ()):
                known = self.objects[kind].get(key)
                if known is None:
                    current.pop(key, None)
                elif self._newer(known, current.get(key, boundary)):
                    current[key] = known
            for key in set(self.objects[kind]) - set(current):
                self._removed(kind, self.objects[kind][key], now)
            for item in current.values():
                self._updated(kind, item, now)
            self.objects[kind] = current
            self.listed_at[kind] = now

    def apply(self, kind, event, item, now=None):
        """One watch event (ADDED, MODIFIED or DELETED)."""
        now = time.time() if now is None else now
        key = self._key(kind, item)
        if not key:
            return
        with self.lock:
            known = self.objects[kind].get(key)
            if event != 'DELETED' and known is not None and not self._newer(item, known):
                return
            if kind in self.listing:
                self.listing[kind].add(key)
            if event == 'DELETED':
                if known is not None:
                    self.objects[kind].pop(key)
                # The event carries the object's last state, which says how it ended.
                last = item if known is None or self._newer(item, known) else known
                self._removed(kind, last, now)
                return
            self._updated(kind, item, now)
            self.objects[kind][key] = item

    @staticmethod
    def _key(kind, item):
        meta = item.get('metadata') or {}
        if kind == 'nodes':
            return meta.get('name')
        return meta.get('uid')

    @staticmethod
    def _newer(item, known):
        new = (item.get('metadata') or {}).get('resourceVersion')
        old = (known.get('metadata') or {}).get('resourceVersion')
        if isinstance(new, str) and isinstance(old, str) and new.isdecimal() and old.isdecimal():
            return int(new) >= int(old)
        return True

    def _excluded(self, item):
        labels = (item.get('metadata') or {}).get('labels') or {}
        return labels.get(LABEL_ADMISSION) == 'true'

    def _updated(self, kind, item, now):
        if kind == 'pods':
            self._pod_updated(item, now)
        elif kind == 'volumes':
            self._volume_updated(item, now)
        else:
            self._node_updated(item, now)

    def _removed(self, kind, item, now):
        if kind == 'pods':
            self._pod_removed(item, now)
        elif kind == 'nodes':
            # A deleted Node object never returns, so all its boots ended.
            uid, _ = node_identity(item)
            self.emit(node_gone(now, (item.get('metadata') or {}).get('name'), uid))

    def _pod_updated(self, pod, now):
        if self._excluded(pod):
            return
        meta = pod.get('metadata') or {}
        uid = meta.get('uid')
        identity = pod_labels(pod)
        if identity is None:
            if uid not in self.orphans:
                self.orphans.add(uid)
                self.emit(orphan_observed(now, 'pod', meta.get('name')))
            return
        if ended(pod) and uid not in self.end_reasons:
            reason = end_reason(pod)
            if reason == 'lost':
                reason = self.stopping.get(meta.get('name'), 'lost')
            self.ended.add(identity[:2])
            self.emit(pod_gone(now, pod_ids(identity), uid, reason))

    def _pod_removed(self, pod, now):
        meta = pod.get('metadata') or {}
        uid, name = meta.get('uid'), meta.get('name')
        requested = self.stopping.pop(name, None)
        self.orphans.discard(uid)
        if self._excluded(pod) or uid in self.end_reasons:
            return
        identity = pod_labels(pod)
        if identity is None:
            return
        reason = end_reason(pod) if ended(pod) else 'lost'
        if reason == 'lost' and requested:
            reason = requested
        self.ended.add(identity[:2])
        self.emit(pod_gone(now, pod_ids(identity), uid, reason))

    def _volume_updated(self, claim, now):
        if self._excluded(claim):
            return
        known = self.objects['volumes'].get((claim.get('metadata') or {}).get('uid'))
        if known is None:
            return
        before, after = claim_bytes(known), claim_bytes(claim)
        if before is not None and after is not None and after > before:
            labels = (claim.get('metadata') or {}).get('labels') or {}
            self.emit(volume_resized(now, uuid_label(labels.get(LABEL_LAYER)),
                                     generation(labels.get(LABEL_TASK_GENERATION)), after))

    def _node_updated(self, node, now):
        name = (node.get('metadata') or {}).get('name')
        known = self.objects['nodes'].get(name)
        if known is None:
            return
        old_uid, old_boot = node_identity(known)
        uid, boot = node_identity(node)
        # Same name, another machine or a reboot: every sandbox it ran is gone.
        # Name what ended: the whole old object, or only its old boot.
        if old_uid != uid:
            self.emit(node_gone(now, name, old_uid))
        elif old_boot and boot and old_boot != boot:
            self.emit(node_gone(now, name, old_uid, old_boot))

    # Report -------------------------------------------------------------

    def complete(self):
        with self.lock:
            return all(kind in self.listed_at for kind in KINDS)

    def observed_at(self, now):
        """When the snapshot was true: now while the watch is live, else the oldest full list.

        A Pod the snapshot lists was there at this time, so the server renews
        its lease from it. A call in flight does not hold it back: a Pod
        creation that takes longer than a lease must not starve the leases.
        """
        with self.lock:
            if not self.complete():
                at = now
            elif all(self.live.values()):
                at = now
            else:
                at = min(self.listed_at.values())
        return int(at)

    def settled_at(self, now):
        """Before this time every call that may create a Pod had returned.

        The server reports a Pod gone by absence only when it asked for it
        before this time: a Pod still being created may not be listed yet.
        """
        with self.lock:
            at = self.observed_at(now)
            if self.inflight:
                at = min(at, int(min(self.inflight.values()) - 1))
        return at

    def snapshot(self):
        with self.lock:
            claims = {(item.get('metadata') or {}).get('name'): item
                      for item in self.objects['volumes'].values()}
            task_pods = getattr(self.runner, 'task_pods', None)
            if task_pods is not None and hasattr(task_pods, '_prune_helper_verifications'):
                present = {(pod.get('metadata') or {}).get('name'): (pod.get('metadata') or {}).get('uid')
                           for pod in self.objects['pods'].values()}
                task_pods._prune_helper_verifications(present)
            pods = []
            for pod in self.objects['pods'].values():
                row = self._pod_row(pod, claims)
                if row is not None:
                    pods.append(row)
            volumes = []
            for claim in self.objects['volumes'].values():
                meta = claim.get('metadata') or {}
                layer = uuid_label((meta.get('labels') or {}).get(LABEL_LAYER))
                if self._excluded(claim) or layer is None:
                    continue
                volumes.append({'task_layer_id': layer, 'claim_uid': meta.get('uid'),
                                'bytes': claim_bytes(claim)})
            nodes = []
            for name, node in self.objects['nodes'].items():
                uid, boot = node_identity(node)
                nodes.append({'name': name, 'uid': uid, 'boot_id': boot})
        return {'pods': sorted(pods, key=_row_order), 'volumes': sorted(volumes, key=_row_order),
                'nodes': sorted(nodes, key=_row_order)}

    def _pod_row(self, pod, claims):
        from helper_protocol import LEGACY_HELPER_PROTOCOL, protocol_supported
        from task_pods import TaskPods

        if self._excluded(pod) or ended(pod):
            return None
        identity = pod_labels(pod)
        if identity is None:
            return None
        meta = pod.get('metadata') or {}
        status = pod.get('status') or {}
        pod_id, pod_generation, layer, task_generation = identity
        if task_generation is None:
            ready = (meta.get('annotations') or {}).get(POOL_READY) == meta.get('uid')
        else:
            ready = any(c.get('type') == 'Ready' and c.get('status') == 'True'
                        for c in status.get('conditions') or [])
        ready = ready and not meta.get('deletionTimestamp')
        checked = ready
        if ready and not protocol_supported((meta.get('annotations') or {}).get(
                'aidash.run/helper-protocol', LEGACY_HELPER_PROTOCOL)):
            ready = False
        task_pods = getattr(self.runner, 'task_pods', None)
        execution_pods = getattr(self.runner, 'execution_pods', None)
        if ready and task_pods is not None and execution_pods is not None and hasattr(task_pods, 'helper_verification_status'):
            verification, _ = task_pods.helper_verification_status(pod, execution_pods.config)
            if verification != 'verified':
                # Pending/transport failures block admission but prove no incompatibility.
                checked = verification == 'refused'
                ready = False
        base = None
        if checked and task_pods is not None and hasattr(task_pods, 'base_observation'):
            base = task_pods.base_observation(pod, ready)
            if base is not None:
                ready = ready and base['compatible']
        claim = claims.get(claim_name_of(pod))
        row = {
            'pod_id': pod_id,
            'task_layer_id': layer,
            'pod_generation': pod_generation,
            'task_generation': task_generation,
            'uid': meta.get('uid'),
            'node': (pod.get('spec') or {}).get('nodeName'),
            'ready': ready,
            'claim_uid': ((claim or {}).get('metadata') or {}).get('uid'),
            'reservation': TaskPods._reservation_reading(pod),
            'capacity': TaskPods._capacity_reading(pod),
        }
        if base is not None:
            row['base'] = base
        return row

    def warm_pool_size(self):
        """Warm Pod count per active Scratch Space from config (u8, default 2)."""
        pods = getattr(self.runner, 'execution_pods', None)
        config = getattr(pods, 'config', None)
        size = 2 if config is None else config.get('warm_pool_size', 2)
        if type(size) is not int or not 0 <= size <= 255:
            raise ValueError('warm_pool_size must be an integer between 0 and 255')
        return size

    def report(self, boot, after, now=None):
        """The answer to GET /v3/task-pods/observations."""
        now = time.time() if now is None else now
        warm_pool_size = self.warm_pool_size()
        with self.lock:
            snapshot = self.snapshot()
            complete = self.complete()
            observed_at = self.observed_at(now)
            settled_at = self.settled_at(now)
            if boot != self.boot:
                after = 0
            events = [observation for sequence, observation in self.events if sequence > after]
            following = self.sequence
        return {
            'boot': self.boot,
            'next': following,
            'observed_at': observed_at,
            'settled_at': settled_at,
            'complete': complete,
            'snapshot': snapshot,
            'observations': events,
            'warm_pool_size': warm_pool_size,
        }

    def pod_named(self, name):
        """The cached Pod of this name that may still run, if the cache holds one."""
        with self.lock:
            return next((pod for pod in self.objects['pods'].values()
                         if (pod.get('metadata') or {}).get('name') == name and not ended(pod)), None)

    def claim_named(self, name):
        with self.lock:
            return next((claim for claim in self.objects['volumes'].values()
                         if (claim.get('metadata') or {}).get('name') == name), None)

    def live_pods(self):
        """The labelled Pod objects that may still run a sandbox."""
        with self.lock:
            return [pod for pod in self.objects['pods'].values()
                    if not self._excluded(pod) and not ended(pod)]

    # Kubernetes ---------------------------------------------------------

    def _list_arguments(self, kind):
        if kind == 'pods':
            return ['get', 'pods', '-l', LABEL_LAYER, '-o', 'json']
        if kind == 'volumes':
            return ['get', 'pvc', '-l', LABEL_LAYER, '-o', 'json']
        return ['get', 'nodes', '-o', 'json']

    def _watch_path(self, kind, version, seconds):
        namespace = self.runner.execution_pods.config['namespace']
        query = 'watch=1&allowWatchBookmarks=true&timeoutSeconds=%d&resourceVersion=%s' % (
            seconds, quote(version or '', safe=''))
        if kind == 'nodes':
            return '/api/v1/nodes?' + query
        resource = 'pods' if kind == 'pods' else 'persistentvolumeclaims'
        return '/api/v1/namespaces/%s/%s?labelSelector=%s&%s' % (
            quote(namespace, safe=''), resource, quote(LABEL_LAYER, safe=''), query)

    def sync(self, kind):
        """List one kind completely and return its resourceVersion."""
        with self.lock:
            self.listing[kind] = set()
        try:
            listing = self.runner.kube_json(self._list_arguments(kind))
            meta = listing.get('metadata') or {}
            if meta.get('continue') or meta.get('remainingItemCount'):
                raise RuntimeError('incomplete %s list' % kind)
            self.replace(kind, listing.get('items') or [], list_version=meta.get('resourceVersion'))
            return meta.get('resourceVersion')
        finally:
            with self.lock:
                del self.listing[kind]

    def follow(self, kind, version, seconds):
        """Apply watch events until the stream ends or ``seconds`` pass."""
        process = subprocess.Popen(
            self.runner.command + ['get', '--raw', self._watch_path(kind, version, seconds)],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=self.runner.environment)
        deadline = threading.Timer(seconds + 15, process.kill)
        deadline.daemon = True
        deadline.start()
        try:
            self.live[kind] = True
            for line in iter(process.stdout.readline, b''):
                event = json.loads(line)
                kind_of_event = event.get('type')
                if kind_of_event == 'ERROR':
                    raise RuntimeError('watch ended: ' + str((event.get('object') or {}).get('message')))
                if kind_of_event in ('ADDED', 'MODIFIED', 'DELETED'):
                    self.apply(kind, kind_of_event, event.get('object') or {})
        finally:
            self.live[kind] = False
            deadline.cancel()
            process.kill()
            process.wait()

    def run(self, kind):
        """List at start and every five minutes; watch in between."""
        while True:
            started = time.monotonic()
            try:
                version = self.sync(kind)
                self.follow(kind, version, RESYNC_SECONDS)
            except Exception as error:
                log.warning('Task Pod %s watch failed: %s' % (kind, error))
            time.sleep(max(1.0, min(10.0, RESYNC_SECONDS - (time.monotonic() - started))))

    def start(self):
        for kind in KINDS:
            threading.Thread(target=self.run, args=(kind,), name='task-pod-watch-' + kind,
                             daemon=True).start()
