"""Deterministic Task placements for controller tests without a scheduler."""

from uuid import NAMESPACE_URL, uuid5
from task_layer import EMPTY_MANIFEST


def settings_for_task(settings):
    def identifier(kind):
        return str(uuid5(NAMESPACE_URL, kind + '/' + settings['scratch_space_id']))

    return dict(
        settings,
        placement={
            'scratch_space_id': identifier('space'),
            'task_id': identifier('task'),
            'pod_id': identifier('pod'),
            'layer_id': identifier('layer'),
            'pod_generation': 1,
            'task_generation': 1,
            'base_manifest': EMPTY_MANIFEST,
            'manifest_bytes': 2,
        },
    )


def execution_manifests(settings, config):
    from execution_pod import execution_manifests as build

    return build(settings_for_task(settings), dict(config, resolved_image_source='imageVolume'))


def task_route(path):
    task = settings_for_task({'scratch_space_id': 's'})['placement']['task_id']
    return '/v3/tasks/' + task + '/' + path


def task_body(body):
    import time
    binding = settings_for_task({'scratch_space_id': 's'})['placement']
    return dict(body, placement=binding, lease_expires_at=int(time.time()) + 30)


def runner_for_controller(controller):
    """Existing operation fixtures exercise the HTTP dispatcher with a preassigned controller."""
    from types import SimpleNamespace
    from task_pods import placement

    def request(task, path, body, dispatch):
        placement(body.pop('placement'), task)
        body.pop('lease_expires_at')
        return dispatch(controller, path, body)

    return SimpleNamespace(token='x' * 32, execution_pods=controller, task_pods=SimpleNamespace(request=request))


class FakeKube:
    """In-memory Kubernetes objects behind a Runner stub, for the stateless Task Pod paths (#1731).

    It answers what TaskPods asks: get by name, list by label selector, merge
    patches with a UID precondition, annotate, create and delete (plain or
    with a UID precondition). Every call is recorded in `calls`.
    """

    KINDS = {'pod': 'pods', 'pods': 'pods', 'pvc': 'claims', 'persistentvolumeclaims': 'claims',
             'pv': 'volumes', 'persistentvolumes': 'volumes', 'node': 'nodes', 'nodes': 'nodes',
             'networkpolicy': 'networkpolicies', 'networkpolicies': 'networkpolicies'}

    def __init__(self, root, namespace='sandbox', *, config=None, auto_ready=False):
        from pathlib import Path
        from types import SimpleNamespace

        self.root = Path(root)
        self.objects = {'pods': {}, 'claims': {}, 'volumes': {}, 'nodes': {}, 'networkpolicies': {}}
        self.calls = []
        self.version = 0
        self.command = ['kubectl']
        self.environment = {}
        self.token = 'test-token'
        self.auto_ready = auto_ready
        self.terminated_guards = []
        self.command_results = {}
        self.delete_pvc_error = None
        self.config = dict(config or {})
        self.execution_pods = SimpleNamespace(config=dict({'namespace': namespace}, **(config or {})), admitted=True)

    @property
    def pods(self):
        return self.objects['pods']

    @property
    def claims(self):
        return self.objects['claims']

    def files(self):
        """Every regular file under the Runner root."""
        return sorted(str(path.relative_to(self.root)) for path in self.root.rglob('*') if path.is_file())

    # Objects -------------------------------------------------------------

    def put(self, store, item):
        import uuid

        meta = item.setdefault('metadata', {})
        meta.setdefault('uid', str(uuid.uuid4()))
        self.version += 1
        meta['resourceVersion'] = str(self.version)
        self.objects[store][meta['name']] = item
        return item

    def claim(self, binding, size=1 << 30, *, labels=None, bound=True, policy='Delete'):
        from task_pod_watch import layer_labels

        name = 'task-layer-' + binding['layer_id']
        claim = {
            'metadata': {'name': name, 'labels': dict(layer_labels(binding) if labels is None else labels)},
            'spec': {'resources': {'requests': {'storage': str(size)}}},
            'status': {'phase': 'Bound' if bound else 'Pending'},
        }
        self.put('claims', claim)
        if bound:
            volume = 'pv-' + binding['layer_id']
            claim['spec']['volumeName'] = volume
            claim['status']['capacity'] = {'storage': str(size)}
            self.put('volumes', {
                'metadata': {'name': volume},
                'spec': {'claimRef': {'name': name, 'uid': claim['metadata']['uid']},
                         'persistentVolumeReclaimPolicy': policy},
            })
        return claim

    def pod(self, binding, *, phase='Running', ready=True, node='node-a', labels=None):
        import json
        from control import scratch_resource_name
        from task_pod_watch import layer_labels
        from task_pods import allocation_key

        return self.put('pods', {
            'metadata': {
                'name': scratch_resource_name(allocation_key(binding)),
                'labels': dict(layer_labels(binding) if labels is None else labels),
                'annotations': {'aidash.run/task-placement': json.dumps(binding, sort_keys=True)},
            },
            'spec': {'nodeName': node, 'volumes': [
                {'name': 'scratch', 'persistentVolumeClaim': {'claimName': 'task-layer-' + binding['layer_id']}}]},
            'status': {
                'phase': phase,
                'conditions': [{'type': 'Ready', 'status': 'True' if ready else 'False'}],
                'containerStatuses': [{'name': 'execution', 'ready': ready, 'state': {'running': {}}}],
            },
        })

    def ensure_dispatch(self, sent=None):
        """A controller ensure stand-in: the claim and the Pod of the placement come to exist."""
        def dispatch(_controller, path, body):
            if sent is not None:
                sent.append((path, body))
            if path == '/v2/pods/ensure':
                placement = body['placement']
                if ('task-layer-' + placement['layer_id']) not in self.claims:
                    self.claim(placement, body.get('capacity_bytes') or 1 << 30)
                if not any(pod['metadata']['name'] == self.pod_name(placement) for pod in self.pods.values()):
                    self.pod(placement)
            return {}
        return dispatch

    @staticmethod
    def pod_name(binding):
        from control import scratch_resource_name
        from task_pods import allocation_key

        return scratch_resource_name(allocation_key(binding))

    def stopping_controller(self, stopped):
        """A controller stand-in whose stop deletes the named Pod, as the real one does."""
        from types import SimpleNamespace
        from control import scratch_resource_name

        def controller(binding):
            def stop(key, reason=None):
                stopped.append((key, reason))
                self.pods.pop(scratch_resource_name(key), None)
            return SimpleNamespace(backend=SimpleNamespace(root=self.root / 'controller'), stop=stop)
        return controller

    # Runner surface ------------------------------------------------------

    def prepare_helper_exec(self, arguments):
        return arguments, b''

    def guard_execution_pod(self, pod, settings, container_name, container_id, epoch,
                            *, action='v2_limits', **fields):
        if action == 'v2_limits':
            return {'host_tasks': 364, 'guest_processes': 100, 'swap_bytes': 0}
        if action == 'v2_network_start':
            return {'port': 18082}
        if action == 'v2_network_reach':
            return {'reachable': True}
        if action == 'v2_network_seen':
            return {'seen': False, 'control_seen': True}
        return {}

    def terminate_execution_pod(self, guard):
        self.terminated_guards.append(dict(guard))
        return {'termination_confirmed': True}

    def kube_json(self, arguments, data=None):
        import json

        return json.loads(self.kube(arguments, data).stdout)

    @staticmethod
    def _matches(selector, labels):
        for term in filter(None, selector.split(',')):
            key, equals, value = term.partition('=')
            if key not in labels or (equals and labels[key] != value):
                return False
        return True

    def _exec_answer(self, arguments, answer):
        from user_probe import FORK_PROBE_LIMIT

        pod_name = arguments[arguments.index('exec') + 1] if 'exec' in arguments else None
        pod = self.objects['pods'].get(pod_name)
        tail = arguments[arguments.index('--') + 1:] if '--' in arguments else arguments
        if 'fenced-exec' in tail:
            # Strip fenced-exec wrapper to inspect the inner helper command.
            idx = tail.index('fenced-exec')
            if idx + 3 < len(tail) and '/.aidash-helpers/loader' in tail[idx + 3:]:
                tail = tail[tail.index('/.aidash-helpers/loader', idx + 3):]
        if 'canary' in arguments:
            return answer({'peer': True, 'node': True, 'metadata': True, 'internet': True, 'gateway': True})
        if '/.aidash-helpers/sandbox_v2.py' in tail:
            args = tail[tail.index('/.aidash-helpers/sandbox_v2.py') + 1:]
        elif 'claim-task' in tail or 'image-status' in tail or 'checkpoint-layer' in tail:
            args = tail[tail.index('-c') + 2:] if '-c' in tail else tail
        else:
            args = tail
        action = args[0] if args else ''
        if action == 'claim-task':
            return answer()
        if action == 'image-status':
            return answer({'image_changed': False})
        if action == 'probe':
            kind = args[3]
            if kind in ('user', 'user-fork'):
                ceiling = FORK_PROBE_LIMIT if kind == 'user-fork' else 100
                return answer({
                    'uid': 0, 'kernel': 'gvisor', 'no_new_privs': 1,
                    'caps': {name: 0 for name in ('CapInh', 'CapPrm', 'CapEff', 'CapBnd', 'CapAmb')},
                    'process_limit': [ceiling, ceiling],
                    'process_limit_locked': True, 'process_limit_unraiseable': True,
                    'fork_denied': True, 'system_absent': True,
                    'user_namespace_blocked': True, 'proc_root_blocked': True,
                    'service_account_absent': True, 'raw_socket': False,
                    'root_writable': True, 'helpers_read_only': True,
                })
            if kind == 'network':
                return answer({'gateway': True, 'peer': False, 'node': False,
                               'metadata': False, 'internet': False})
            if kind == 'storage':
                return answer({'storage_bytes': 16 << 20, 'storage_verified': True, 'storage_error': None})
        if action == 'room':
            uid = (pod or {}).get('metadata', {}).get('uid', args[1])
            return answer({'pod_uid': uid, 'memory_bytes': 1024, 'memory_limit': 2 << 30,
                           'threads': 1, 'process_limit': 100})
        if action == 'result':
            op_id = args[1]
            stored = self.command_results.get(op_id)
            if stored is None:
                return answer(code=1, error='not finished')
            return answer(stored)
        if action == 'foldscope':
            return answer({'entries': []})
        if action == 'output':
            return answer({'data': '', 'next_offset': int(args[3]), 'eof': True})
        if action == 'forget':
            return answer()
        if action == 'files':
            return answer({'result': {'cleared': True}})
        raise AssertionError('unexpected exec call: %r' % (arguments,))

    def kube(self, arguments, data=None, timeout=45, check=True):
        import json
        import re
        from types import SimpleNamespace

        self.calls.append(list(arguments))

        def answer(item=None, *, code=0, error=''):
            if code and check:
                raise RuntimeError(error)
            stdout = b'' if item is None else json.dumps(item).encode()
            return SimpleNamespace(returncode=code, stdout=stdout, stderr=error.encode())

        verb = arguments[0]
        if verb == 'get' and arguments[1] == 'events':
            return answer({'items': []})
        if verb == 'get' and arguments[1] in self.KINDS:
            store = self.objects[self.KINDS[arguments[1]]]
            if len(arguments) > 2 and not arguments[2].startswith('-'):
                item = store.get(arguments[2])
                if item is None:
                    if '--ignore-not-found' in arguments:
                        return answer()
                    return answer(code=1, error='Error from server (NotFound): not found')
                return answer(item)
            selector = arguments[arguments.index('-l') + 1] if '-l' in arguments else ''
            items = [item for item in store.values()
                     if self._matches(selector, item['metadata'].get('labels') or {})]
            return answer({'items': items, 'metadata': {'resourceVersion': str(self.version)}})
        if verb == 'patch' and arguments[1] in self.KINDS:
            store = self.KINDS[arguments[1]]
            item = self.objects[store].get(arguments[2])
            if item is None:
                return answer(code=1, error='Error from server (NotFound): not found')
            patch = json.loads(arguments[arguments.index('-p') + 1])
            meta = patch.get('metadata') or {}
            if meta.get('uid') not in (None, item['metadata']['uid']) or meta.get('resourceVersion') not in (
                    None, item['metadata']['resourceVersion']):
                return answer(code=1, error='Error from server (Conflict): precondition failed')
            merge(item, patch)
            self.put(store, item)
            return answer(item)
        if verb == 'annotate' and arguments[1] in self.KINDS:
            store = self.KINDS[arguments[1]]
            item = self.objects[store].get(arguments[2])
            if item is None:
                return answer(code=1, error='Error from server (NotFound): not found')
            arg = arguments[3]
            if arg.endswith('-') and '=' not in arg:
                (item['metadata'].get('annotations') or {}).pop(arg[:-1], None)
            else:
                key, _, value = arg.partition('=')
                item['metadata'].setdefault('annotations', {})[key] = value
            self.put(store, item)
            return answer()
        if verb == 'create':
            item = json.loads(data)
            store = {'Pod': 'pods', 'PersistentVolumeClaim': 'claims',
                     'NetworkPolicy': 'networkpolicies'}[item['kind']]
            if item['metadata']['name'] in self.objects[store]:
                return answer(code=1, error='Error from server (AlreadyExists): exists')
            self.put(store, item)
            if self.auto_ready and item['kind'] == 'PersistentVolumeClaim':
                size = item['spec']['resources']['requests']['storage']
                pv_name = 'pv-' + item['metadata']['name']
                item['spec']['volumeName'] = pv_name
                item['status'] = {'phase': 'Bound', 'capacity': {'storage': size}}
                self.put('volumes', {
                    'metadata': {'name': pv_name, 'finalizers': ['kubernetes.io/pv-controller']},
                    'spec': {'claimRef': {'name': item['metadata']['name'], 'uid': item['metadata']['uid']},
                             'persistentVolumeReclaimPolicy': 'Delete'},
                })
            elif self.auto_ready and item['kind'] == 'Pod':
                spec = item.setdefault('spec', {})
                spec.setdefault('nodeName', 'node-a')
                is_canary = item['metadata']['name'].startswith('admission-')
                item['status'] = {
                    'phase': 'Running',
                    'podIP': '10.0.0.4' if is_canary else '10.0.0.2',
                    'hostIP': '10.0.0.3',
                    'conditions': [{'type': 'Ready', 'status': 'True'}],
                    'containerStatuses': [{
                        'name': 'canary' if is_canary else 'execution',
                        'ready': True,
                        'containerID': 'containerd://' + 'c' * 64,
                        'state': {'running': {}},
                    }],
                }
            return answer(item)
        if verb == 'wait':
            return answer()
        if verb == 'exec' and self.auto_ready:
            return self._exec_answer(arguments, answer)
        if verb == 'delete' and arguments[1] == '--raw':
            found = re.fullmatch(r'/api/v1/namespaces/[^/]+/(pods|persistentvolumeclaims)/([^/]+)', arguments[2])
            store = 'pods' if found[1] == 'pods' else 'claims'
            item = self.objects[store].get(found[2])
            expected = (json.loads(data or b'{}').get('preconditions') or {}).get('uid')
            if item is None:
                return answer(code=1, error='Error from server (NotFound): not found')
            if expected not in (None, item['metadata']['uid']):
                return answer(code=1, error='Error from server (Conflict): uid precondition failed')
            if store == 'claims' and self.delete_pvc_error is not None:
                return answer(code=1, error=self.delete_pvc_error)
            del self.objects[store][found[2]]
            if store == 'claims':
                vol = (item.get('spec') or {}).get('volumeName')
                if vol and (self.objects['volumes'].get(vol, {}).get('spec') or {}).get('persistentVolumeReclaimPolicy') == 'Delete':
                    self.objects['volumes'].pop(vol, None)
            return answer()
        if verb == 'delete' and arguments[1] in self.KINDS:
            store = self.KINDS[arguments[1]]
            if store == 'claims' and self.delete_pvc_error is not None:
                return answer(code=1, error=self.delete_pvc_error)
            item = self.objects[store].pop(arguments[2], None)
            if store == 'claims' and item is not None:
                vol = (item.get('spec') or {}).get('volumeName')
                if vol and (self.objects['volumes'].get(vol, {}).get('spec') or {}).get('persistentVolumeReclaimPolicy') == 'Delete':
                    self.objects['volumes'].pop(vol, None)
            return answer()
        raise AssertionError('unexpected kube call: %r' % (arguments,))


def merge(target, patch):
    """A JSON merge patch; metadata.uid and resourceVersion are preconditions, not values."""
    for key, value in patch.items():
        if key in ('uid', 'resourceVersion') and 'name' in target:
            continue
        if value is None:
            target.pop(key, None)
        elif isinstance(value, dict):
            if not isinstance(target.get(key), dict):
                target[key] = {}
            merge(target[key], value)
        else:
            target[key] = value
