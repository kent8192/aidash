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
             'pv': 'volumes', 'persistentvolumes': 'volumes', 'node': 'nodes', 'nodes': 'nodes'}

    def __init__(self, root, namespace='sandbox'):
        from pathlib import Path
        from types import SimpleNamespace

        self.root = Path(root)
        self.objects = {'pods': {}, 'claims': {}, 'volumes': {}, 'nodes': {}}
        self.calls = []
        self.version = 0
        self.command = ['kubectl']
        self.environment = {}
        self.token = 'test-token'
        self.execution_pods = SimpleNamespace(config={'namespace': namespace}, admitted=True)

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
            key, _, value = arguments[3].partition('=')
            item['metadata'].setdefault('annotations', {})[key] = value
            self.put(store, item)
            return answer()
        if verb == 'create':
            item = json.loads(data)
            store = {'Pod': 'pods', 'PersistentVolumeClaim': 'claims'}[item['kind']]
            if item['metadata']['name'] in self.objects[store]:
                return answer(code=1, error='Error from server (AlreadyExists): exists')
            self.put(store, item)
            return answer(item)
        if verb == 'delete' and arguments[1] == '--raw':
            found = re.fullmatch(r'/api/v1/namespaces/[^/]+/(pods|persistentvolumeclaims)/([^/]+)', arguments[2])
            store = 'pods' if found[1] == 'pods' else 'claims'
            item = self.objects[store].get(found[2])
            expected = (json.loads(data or b'{}').get('preconditions') or {}).get('uid')
            if item is None:
                return answer(code=1, error='Error from server (NotFound): not found')
            if expected not in (None, item['metadata']['uid']):
                return answer(code=1, error='Error from server (Conflict): uid precondition failed')
            del self.objects[store][found[2]]
            return answer()
        if verb == 'delete' and arguments[1] in self.KINDS:
            self.objects[self.KINDS[arguments[1]]].pop(arguments[2], None)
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
