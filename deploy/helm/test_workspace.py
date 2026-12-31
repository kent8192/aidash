"""Exercise Worker scaling and its dependencies through the rendered chart."""

import subprocess
import unittest
from pathlib import Path

import yaml

CHART = Path(__file__).resolve().parent / 'aidash'
SERVER = 'sample-aidash-server'
WORKER = 'sample-aidash-worker'


def render(*args):
    manifest = subprocess.check_output(
        ['helm', 'template', 'sample', str(CHART), '--namespace', 'tasks', *args],
        text=True, stderr=subprocess.PIPE,
    )
    return {(o['kind'], o['metadata']['name']): o for o in yaml.safe_load_all(manifest) if o}


def env(obj):
    container = obj['spec']['template']['spec']['containers'][0]
    return {item['name']: item.get('value') for item in container['env']}


class WorkspaceChart(unittest.TestCase):
    def test_invalid_scaling_and_preview_settings(self):
        for extra, reason in [
            ('server.replicas=0', 'always-on server'),
            ('worker.autoscaling.minReplicaCount=17', 'maxReplicaCount'),
            ('worker.autoscaling.grpcPort=65536', 'grpcPort'),
            ('worker.autoscaling.grpcPort=8080', 'grpcPort'),
            ('preview.enabled=true,preview.domain=preview.example,preview.port=8082', 'grpcPort'),
            ('preview.enabled=true,preview.domain=preview.example,preview.port=8080', 'preview.port'),
        ]:
            with self.subTest(extra=extra):
                with self.assertRaises(subprocess.CalledProcessError) as failure:
                    render('--set', 'worker.autoscaling.enabled=true,' + extra)
                self.assertIn(reason, failure.exception.stderr)

    def test_default_and_local_database(self):
        for args in ((), ('-f', str(CHART.parents[1] / 'local-k8s/values.yaml'))):
            with self.subTest(args=args):
                objects = render(*args)
                self.assertEqual(objects['Deployment', WORKER]['spec']['replicas'], 1)
                self.assertEqual(env(objects['Deployment', SERVER])['AIDASH_WORKER_MAX_SLOTS'], '64')
                self.assertFalse(any(kind == 'ScaledObject' for kind, _ in objects))
                self.assertNotIn('AIDASH_SCALING_GRPC_LISTEN', env(objects['Deployment', SERVER]))
                self.assertNotIn(8082, [p['port'] for p in objects['Service', 'sample-backend']['spec']['ports']])
                postgres = objects['StatefulSet', 'sample-postgres']
                self.assertEqual(env(postgres)['POSTGRES_DB'], 'aidash_workspace')
                for name, role in [(SERVER, 'server'), (WORKER, 'worker'),
                                   ('sample-migrate-1', 'owner')]:
                    workload = objects['Job' if role == 'owner' else 'Deployment', name]
                    self.assertEqual(env(workload)['AIDASH_DEPLOYMENT_ID'], env(postgres)['AIDASH_DEPLOYMENT_ID'])
                    url = env(workload)['DATABASE_URL'].split('?')[0]
                    self.assertEqual(url, f'postgres://aidash_{role}@sample-postgres.tasks.svc:5432/aidash_workspace')

    def test_keda_uses_the_server_at_zero_and_budgets_for_peak_capacity(self):
        objects = render('--set', 'worker.autoscaling.enabled=true,worker.slotsPerPod=7,worker.replicas=42',
                         '--set', 'worker.autoscaling.maxReplicaCount=5,worker.autoscaling.pollingInterval=9',
                         '--set', 'worker.autoscaling.cooldownPeriod=45,worker.autoscaling.operatorNamespace=scalers',
                         '--set', 'worker.autoscaling.grpcPort=9092')
        worker = objects['Deployment', WORKER]
        self.assertNotIn('replicas', worker['spec'])
        pod = worker['spec']['template']['spec']
        self.assertGreaterEqual(pod['terminationGracePeriodSeconds'], 25)
        self.assertIn('SIGTERM', ' '.join(pod['containers'][0]['lifecycle']['preStop']['exec']['command']))
        self.assertEqual(env(worker)['AIDASH_WORKER_SLOTS'], '7')
        self.assertEqual(env(worker)['AIDASH_DATABASE_CONNECTION_REPLICAS'], '6')
        scaler, = [o for (kind, _), o in objects.items()
                   if kind in ('ScaledObject', 'HorizontalPodAutoscaler')
                   and o['spec']['scaleTargetRef']['name'] == WORKER]
        self.assertEqual((scaler['apiVersion'], scaler['kind']), ('keda.sh/v1alpha1', 'ScaledObject'))
        spec = scaler['spec']
        self.assertEqual((spec['minReplicaCount'], spec['maxReplicaCount']), (0, 5))
        self.assertEqual((spec['pollingInterval'], spec['cooldownPeriod']), (9, 45))
        # Missing demand must not cause a running pool to scale in.
        self.assertEqual(spec['fallback'], {
            'failureThreshold': 3, 'replicas': 1, 'behavior': 'currentReplicasIfHigher',
        })
        trigger, = spec['triggers']
        self.assertEqual(trigger['type'], 'external-push')
        self.assertEqual(trigger['metricType'], 'AverageValue')
        self.assertEqual(trigger['metadata'], {
            'scalerAddress': 'sample-backend.tasks.svc:9092',
            'targetSlotsPerWorker': '7',
        })
        server = objects['Deployment', SERVER]
        self.assertEqual(env(server)['AIDASH_WORKER_MAX_SLOTS'], '35')
        self.assertEqual(env(server)['AIDASH_SCALING_GRPC_LISTEN'], '0.0.0.0:9092')
        self.assertNotIn('AIDASH_SCALING_GRPC_LISTEN', env(worker))
        server = server['spec']
        self.assertGreater(server['replicas'], 0)
        backend = objects['Service', 'sample-backend']['spec']
        self.assertEqual(backend['selector'], server['selector']['matchLabels'])
        http, = [p for p in backend['ports'] if p['port'] == 8080]
        self.assertEqual(http['targetPort'], 'http')
        grpc, = [p for p in backend['ports'] if p['port'] == 9092]
        ports = server['template']['spec']['containers'][0]['ports']
        self.assertEqual([p['containerPort'] for p in ports if p['name'] == grpc['targetPort']], [9092])
        ingress = objects['NetworkPolicy', 'sample-backend']['spec']['ingress']
        operator = {
            'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'scalers'}},
            'podSelector': {'matchLabels': {'app.kubernetes.io/name': 'keda-operator'}},
        }
        self.assertIn(operator, next(rule['from'] for rule in ingress if rule['ports'][0]['port'] == 8080))
        self.assertEqual([rule['from'] for rule in ingress for p in rule['ports']
                          if p['port'] == 9092 and p['protocol'] == 'TCP'], [[operator]])

    def test_the_pool_grows_from_zero_to_1024_slots_within_the_database(self):
        objects = render('--set', 'worker.autoscaling.enabled=true')
        server, worker = env(objects['Deployment', SERVER]), env(objects['Deployment', WORKER])
        scaler = objects['ScaledObject', WORKER]['spec']
        trigger, = scaler['triggers']
        self.assertEqual(server['AIDASH_SCALING_GRPC_LISTEN'], '0.0.0.0:8082')
        self.assertEqual(trigger['metadata']['scalerAddress'], 'sample-backend.tasks.svc:8082')
        self.assertEqual(scaler['minReplicaCount'], 0)
        # KEDA asks for one Pod per target of demand. The most demand that the server reports
        # is what the most Pods can serve.
        self.assertEqual(scaler['maxReplicaCount'] * int(trigger['metadata']['targetSlotsPerWorker']), 1024)
        self.assertEqual(server['AIDASH_WORKER_MAX_SLOTS'], '1024')
        self.assertEqual(worker['AIDASH_WORKER_SLOTS'], trigger['metadata']['targetSlotsPerWorker'])
        # A process opens its budget of connections, not one per Slot. Each Deployment may run
        # one Pod more during a rollout, and PostgreSQL keeps 23 connections back.
        budget, = {int(process['AIDASH_DATABASE_CONNECTION_BUDGET']) for process in (server, worker)}
        processes = objects['Deployment', SERVER]['spec']['replicas'] + scaler['maxReplicaCount'] + 2
        postgres = objects['StatefulSet', 'sample-postgres']['spec']['template']['spec']['containers'][0]
        limit, = [int(arg.split('=')[1]) for arg in postgres['args'] if arg.startswith('max_connections=')]
        self.assertGreaterEqual(budget, 12)
        self.assertLessEqual(budget * processes, limit - 23)

    def test_live_previews_and_isolated_execution_with_scaling(self):
        digest = '@sha256:' + 'b' * 64
        args = ('--kube-version', '1.37.0', '--set', 'worker.autoscaling.enabled=true',
                '--set', 'workloadCertificates.cell=west,activation.namespace=integration',
                '--set', 'preview.enabled=true,preview.domain=preview.example,preview.inProcess=false',
                '--set', 'capabilities.storage.type=s3,capabilities.storage.bucket=artifacts',
                '--set', 'execution.egress.enabled=true,execution.egress.clusterIP=10.96.0.90',
                '--set', 'execution.guard.enabled=true,execution.runner.enabled=true',
                '--set', f'execution.guard.image=guard{digest},execution.runner.image=runner{digest}',
                '--set', f'execution.sandboxImage=sandbox{digest}')
        objects = render(*args)
        self.assertIn(('DaemonSet', 'sample-execution-guard'), objects)
        for name in ('sample-execution-runner', 'sample-egress', 'sample-preview'):
            self.assertIn(('Deployment', name), objects)
            self.assertIn(('Service', name), objects)
        self.assertIn(('NetworkPolicy', 'sample-preview-sandbox'), objects)
        broker = env(objects['Deployment', 'sample-nats'])
        for name in (SERVER, WORKER, 'sample-egress'):
            config = env(objects['Deployment', name])
            self.assertEqual(config['NATS_URL'], 'tls://sample-nats.tasks.svc:4222')
            for key in ('AIDASH_DEPLOYMENT_ID', 'AIDASH_ACTIVATION_NAMESPACE', 'AIDASH_CELL'):
                self.assertEqual(config[key], broker[key])
        self.assertEqual(objects['HorizontalPodAutoscaler', 'sample-egress']['spec']['scaleTargetRef']['name'],
                         'sample-egress')
        self.assertNotRegex(str(objects), r'AIDASH_APP_API|app[-_]pods?|/api/app\b')

        shared = render(*args, '--set', 'workloadCertificates.environmentRelease=env',
                        '--set', 'workloadCertificates.cell=default,activation.namespace=default')
        gateway = shared['Deployment', 'sample-egress']
        self.assertEqual(env(gateway)['NATS_URL'], 'tls://env-environment-nats.tasks.svc:4222')
        policy = shared['NetworkPolicy', 'sample-egress-nats']['spec']
        self.assertEqual(policy['podSelector']['matchLabels'], {
            'app.kubernetes.io/instance': 'env', 'aidash.run/dependency': 'nats',
        })
        rule, = policy['ingress']
        self.assertEqual(rule['ports'], [{'port': 4222, 'protocol': 'TCP'}])
        source, = rule['from']
        self.assertEqual(source['podSelector']['matchLabels'], {
            'app.kubernetes.io/instance': 'sample', 'app.kubernetes.io/component': 'egress',
        })
        labels = gateway['spec']['template']['metadata']['labels']
        self.assertLessEqual(source['podSelector']['matchLabels'].items(), labels.items())
