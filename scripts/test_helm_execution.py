"""Chart contract tests for scheduling, privileges and retained single writers."""
import hashlib
import ipaddress
import json
import os
import re
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[1]
DIGEST = '@sha256:' + 'b' * 64
# The shipped PostgreSQL value is the locally built image's tag; it must be pinned.
POSTGRES = {'existingSecret': 'db', 'image': 'aidash-postgres' + DIGEST}
GVISOR = json.loads((ROOT / 'runner/gvisor.json').read_text())


def render(chart, values, release='fixture', kube_version='1.37.0', namespace='environment'):
    # The Runner requires 1.37; tests exercise the chart on its supported floor.
    command = ['helm', 'template', release, str(ROOT / chart), '--namespace', namespace, '-f', '-']
    if kube_version:
        command += ['--kube-version', kube_version]
    output = subprocess.check_output(command, input=json.dumps(values).encode())
    return [value for value in yaml.safe_load_all(output) if value]


def select(objects, kind, suffix):
    return next(value for value in objects if value['kind'] == kind and value['metadata']['name'].endswith(suffix))


class RetainedDatabaseTest(unittest.TestCase):
    def test_a_retained_cluster_starts_without_changing_its_roles(self):
        # Only initdb provisions roles (ADR 0284); `setup-roles` changes them on request.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'PG_VERSION').write_text('17')
            official = root / 'docker-entrypoint.sh'
            official.write_text("""#!/usr/bin/env bash
echo "serve $*" >> "$PGDATA/log"
""")
            official.chmod(0o755)
            entrypoint = (ROOT / 'deploy/postgres/entrypoint.sh').read_text().replace(
                '/usr/local/bin/docker-entrypoint.sh', str(official)
            )
            self.assertIn(str(official), entrypoint)
            psql = root / 'psql'
            psql.write_text("""#!/usr/bin/env bash
echo roles >> "$PGDATA/log"
""")
            psql.chmod(0o755)
            env = {**os.environ, 'PGDATA': tmp, 'POSTGRES_DB': 'aidash_workspace',
                   'POSTGRES_USER': 'aidash', 'PATH': f"{tmp}:{os.environ['PATH']}"}
            for _ in range(2):
                subprocess.run(['bash', '-c', entrypoint, 'entrypoint', 'postgres'], env=env, check=True)
            self.assertEqual((root / 'log').read_text().splitlines(),
                             ['serve postgres -c max_worker_processes=96'] * 2)
        dockerfile = (ROOT / 'deploy/postgres/Dockerfile').read_text()
        self.assertIn('deploy/postgres/init-roles.sh /docker-entrypoint-initdb.d/', dockerfile)


class ChartsTest(unittest.TestCase):
    aidash = 'deploy/helm/aidash'
    environment = 'enterprise/infra/gcp/helm/environment'
    base = {'deployment': {'id': 'aidash://fixture'}, 'existingSecret': 'fixture'}
    # The Runner requires Object Storage for capability objects (ADR 0276).
    with_runner_storage = {**base, 'capabilities': {'storage': {'type': 's3', 'bucket': 'fixture-objects'}}}
    env_base = {'edge': {'hostname': 'fixture.example', 'tlsSecret': 'fixture-edge-tls'}}

    def test_enrolment_uses_projected_pod_tokens_and_only_the_server_can_review(self):
        objects = render(self.aidash, self.base)
        for role in ('server', 'worker'):
            pod = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']
            projection = next(v for v in pod['volumes'] if v['name'] == 'workload-enrolment')
            self.assertEqual(projection['projected']['sources'], [{'serviceAccountToken': {
                'audience': 'aidash-workload-issuer:environment:fixture', 'expirationSeconds': 600, 'path': 'token'}}])
            self.assertEqual(pod['serviceAccountName'], 'fixture-aidash-' + role)
        self.assertEqual(select(objects, 'ClusterRole', '-workload-reviewer')['rules'], [
            {'apiGroups': ['authentication.k8s.io'], 'resources': ['tokenreviews'], 'verbs': ['create']}])
        self.assertEqual(select(objects, 'ClusterRoleBinding', '-workload-reviewer')['subjects'], [
            {'kind': 'ServiceAccount', 'namespace': 'environment', 'name': 'fixture-aidash-server'}])

    def database_budgets(self, values):
        objects = render(self.aidash, values)
        budgets = []
        for role in ('server', 'worker'):
            workload = select(objects, 'Deployment', '-aidash-' + role)
            environment = workload['spec']['template']['spec']['containers'][0]['env']
            budgets.append(int(next(item['value'] for item in environment
                                    if item['name'] == 'AIDASH_DATABASE_CONNECTION_BUDGET')))
        return budgets

    def test_database_budget_accepts_twelve_per_process_and_refuses_eleven(self):
        # At peak capacity each Deployment may add one Pod during a rollout.
        env = self.container_env(render(self.aidash, self.base), '-aidash-worker')
        processes = int(env['AIDASH_DATABASE_CONNECTION_REPLICAS']) + 2
        # Reserve 31 connections for jobs, superusers, and Preview. Each connection
        # takes 10 MiB after reserving 25% headroom and 110 MiB for shared buffers.
        memory = (110 + 10 * (31 + 12 * processes)) * 4 // 3
        database = {'postgresMemoryLimit': f'{memory}Mi', 'sharedBuffersMiB': 110}
        preview = {'enabled': True, 'inProcess': False, 'domain': 'preview.fixture.example'}
        values = dict(self.base, database=database, preview=preview)
        self.assertEqual(self.database_budgets(values), [12, 12])
        self.assertEqual(self.database_budgets(dict(values, preview=dict(preview, inProcess=True))),
                         [12 + 8 // processes] * 2)
        with self.assertRaises(subprocess.CalledProcessError):
            self.database_budgets(dict(values, database=dict(database, sharedBuffersMiB=120)))

    def test_database_budget_always_reserves_the_rolling_update_surge(self):
        objects = render(self.aidash, self.base)
        env = self.container_env(objects, '-aidash-worker')
        workers = int(env['AIDASH_DATABASE_CONNECTION_REPLICAS']) - select(objects, 'Deployment', '-server')['spec']['replicas']
        for servers in (2, 0):
            with self.subTest(servers=servers):
                processes = workers + 1 + servers + int(servers > 0)
                values = dict(self.base, server={'replicas': servers})
                self.assertEqual(self.database_budgets(values), [565 // processes] * 2)

    def test_database_roles_and_signing_key_are_separate(self):
        objects = render(self.aidash, self.base)
        for kind, suffix, login in (('Job', '-migrate-1', 'owner'), ('Deployment', '-server', 'server'),
                                    ('Deployment', '-worker', 'worker')):
            with self.subTest(login=login):
                pod = select(objects, kind, suffix)['spec']['template']['spec']
                app = pod['containers'][0]
                env = {item['name']: item.get('value') for item in app['env']}
                self.assertEqual(env['AIDASH_DATABASE_AUTH_MODE'], 'workload_certificate')
                self.assertEqual(env['AIDASH_EXPECTED_DATABASE_ROLE'], 'aidash_' + login)
                self.assertTrue(env['DATABASE_URL'].startswith(
                    f'postgres://aidash_{login}@fixture-postgres.environment.svc:5432/'))
                self.assertIn('sslmode=verify-full', env['DATABASE_URL'])
                self.assertEqual(env['NATS_URL'], 'tls://fixture-nats.environment.svc:4222')
                secrets = [volume['secret']['secretName'] for volume in pod['volumes'] if 'secret' in volume]
                self.assertEqual('workload-root-key' in secrets, login != 'worker')
                if login == 'owner':
                    self.assertEqual(app['args'], ['aidash migrate'])
        for kind, role in (('StatefulSet', 'postgres'), ('Deployment', 'nats')):
            pod = select(objects, kind, '-' + role)['spec']['template']['spec']
            self.assertEqual(pod['serviceAccountName'], 'fixture-' + role)

    def test_database_auth_modes_render_explicit_policy_and_skip_local_postgres_for_cloud_sql(self):
        # Default workload_certificate mode renders self-hosted Postgres StatefulSet + verify-full URL.
        default_objects = render(self.aidash, self.base)
        self.assertTrue(any(o['kind'] == 'StatefulSet' and o['metadata']['name'].endswith('-postgres') for o in default_objects))
        server_env = self.container_env(default_objects, '-aidash-server')
        self.assertIn('/aidash_workspace?', server_env['DATABASE_URL'])

        # Cloud SQL IAM mode omits in-cluster Postgres, uses passwordless IAM principal with sslmode=require.
        cloud_sql = dict(self.base, database={
            'authMode': 'cloud_sql_iam',
            'host': '10.40.0.10',
            'port': 5432,
            'iamUsers': {
                'owner': 'owner@proj.iam',
                'server': 'server@proj.iam',
                'worker': 'worker@proj.iam',
                'egress': 'egress@proj.iam',
                'preview': 'preview@proj.iam',
                'runner': 'runner@proj.iam',
            },
        })
        iam_objects = render(self.aidash, cloud_sql)
        self.assertFalse(any(o['metadata']['name'].endswith('-postgres') for o in iam_objects))
        iam_env = self.container_env(iam_objects, '-aidash-server')
        self.assertEqual(iam_env['AIDASH_DATABASE_AUTH_MODE'], 'cloud_sql_iam')
        self.assertEqual(iam_env['AIDASH_EXPECTED_DATABASE_ROLE'], 'aidash_server')
        self.assertEqual(iam_env['DATABASE_URL'], 'postgres://server%40proj.iam@10.40.0.10:5432/aidash_workspace?sslmode=require')
        # Missing host or IAM user fails closed at template time.
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.base, database={'authMode': 'cloud_sql_iam'}))

    def test_common_auth_mounts_the_managed_profile_and_tls_on_both_product_workers(self):
        objects = render(self.aidash, dict(self.base, commonAuth={'existingSecret': 'cloud-auth'}))
        for role in ('server', 'worker'):
            pod = select(objects, 'Deployment', '-' + role)['spec']['template']['spec']
            container = pod['containers'][0]
            environment = {entry['name']: entry.get('value') for entry in container['env']}
            self.assertEqual(environment['REINHARDT_ENV'], 'managed-common-auth')
            self.assertNotIn('AIDASH_GCIP_SETTINGS', environment)
            mount = next(mount for mount in container['volumeMounts'] if mount.get('subPath') == 'settings.toml')
            self.assertEqual(mount['mountPath'], '/app/server/settings/managed-common-auth.toml')
            self.assertTrue(mount['readOnly'])
            self.assertIn({'name': 'common-auth', 'mountPath': '/run/auth-tls', 'readOnly': True}, container['volumeMounts'])
            volume = next(volume for volume in pod['volumes'] if volume['name'] == mount['name'])
            self.assertEqual(volume['secret']['secretName'], 'cloud-auth')
        gcip = {'dashboard': {'gcip': {'project_id': 'project', 'web_api_key': 'public',
                                     'tenant_bindings': {}, 'public_origin': 'https://cloud.example.test'}}}
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.base, deployment={'id': 'aidash://fixture', 'endpoint': 'https://cloud.example.test'},
                                    commonAuth={'existingSecret': 'cloud-auth'}, gcip={'settings': gcip}))

    def test_local_postgres_secret_store_is_mounted_without_key_material(self):
        values = yaml.safe_load((ROOT / 'deploy/local-k8s/values.yaml').read_text())
        values.update(self.base)
        objects = render(self.aidash, values)
        expected = {
            'provider_credentials': {
                'fingerprint_key': {'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'},
                'store': {'kind': 'postgres', 'master_key': {'env': 'AIDASH_PROVIDER_STORE_MASTER_KEY'}},
                'broker': None,
                'tenant_secret_broker': None,
            }
        }
        for rendered in (objects, render(self.aidash, self.base)):
            for role in ('server', 'worker'):
                self.assertEqual(json.loads(self.mounted(rendered, role, 'AIDASH_PROVIDER_CREDENTIAL_SETTINGS')), expected)
        with self.assertRaises(subprocess.CalledProcessError) as refusal:
            render(self.aidash, dict(self.base, existingSecret='', server={'existingSecret': 'server-only'}))
        self.assertNotEqual(refusal.exception.returncode, 0)
        for store in ({'kind': 'postgres', 'master_key': {'value': 'plaintext'}},
                      {'kind': 'postgres', 'master_key': {'env': 'OTHER_KEY'}}):
            with self.subTest(store=store), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(values, providerCredentials={'settings': {'store': store}}))

    def test_chart_installs_the_release_the_runner_image_bundles(self):
        # The installer reads only the archive bundled in its image (#394), so a
        # chart pin that differs from runner/gvisor.json can never install.
        values = yaml.safe_load((ROOT / self.aidash / 'values.yaml').read_text())['execution']['gvisor']
        self.assertEqual(values['version'], GVISOR['version'])

    def test_execution_is_opt_in(self):
        objects = render(self.aidash, self.base)
        self.assertFalse(any(value['kind'] in ('DaemonSet', 'RuntimeClass', 'Namespace', 'PersistentVolumeClaim') for value in objects))
        # Without the Runner the application keeps its admission-disabled default profile.
        self.assertFalse(any(value['kind'] == 'ConfigMap' and 'profile.json' in value.get('data', {}) for value in objects))
        for role in ('server', 'worker'):
            env = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']['containers'][0]['env']
            self.assertNotIn('AIDASH_CAPABILITY_PROFILE', [variable['name'] for variable in env])

    def test_standing_workloads_use_object_storage_and_rolling_updates_without_pvcs(self):
        affinity = {'nodeAffinity': {'preferredDuringSchedulingIgnoredDuringExecution': []}}
        values = {
            **self.with_runner_storage,
            'memoryRecovery': {'backend': 's3', 'bucket': 'fixture-memory'},
            'affinity': affinity,
        }
        objects = render(self.aidash, values)
        for role in ('server', 'worker'):
            deployment = select(objects, 'Deployment', '-aidash-' + role)
            self.assertEqual(deployment['spec']['strategy']['type'], 'RollingUpdate')
            pod = deployment['spec']['template']
            self.assertEqual(pod['spec']['affinity'], affinity)
            self.assertNotIn('aidash.run/co-located', pod['metadata']['labels'])
            self.assertEqual([v for v in pod['spec']['volumes'] if 'persistentVolumeClaim' in v], [])
            env = {item['name']: item.get('value') for item in pod['spec']['containers'][0]['env']}
            self.assertEqual(env['AIDASH_MEMORY_RECOVERY_S3_BUCKET'], 'fixture-memory')
            profile = json.loads(self.mounted(objects, role, 'AIDASH_CAPABILITY_PROFILE'))
            self.assertEqual(profile, {'admission': False, 'blob_storage': {'type': 's3', 'bucket': 'fixture-objects'}})
        # Removed PVC and Stateful HA values are rejected by schema validation.
        for retired in (
            {'capabilities': {'storage': {'existingClaim': 'objects'}}},
            {'memoryRecovery': {'existingClaim': 'ledger'}},
            {'memoryRecovery': {'protection': {'required': True}}},
            {'workloadKind': 'StatefulSet'},
            {'highAvailability': {'enabled': True}},
        ):
            with self.subTest(retired=retired), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, **retired))

    def test_a_pod_keeps_answering_until_its_service_stops_choosing_it(self):
        # Closing the listener at once answers 502 to whoever is still sent to the stopping Pod.
        values = dict(self.with_runner_storage, image={'repository': 'aidash', 'digest': 'sha256:' + 'a' * 64},
                      execution={'sandboxImage': 'sandbox' + DIGEST,
                                 'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                                 'guard': {'enabled': True, 'image': 'control' + DIGEST},
                                 'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950}},
                      preview={'enabled': True, 'domain': 'preview.fixture.example', 'inProcess': False},
                      otelCollector={'enabled': True})
        objects = render(self.aidash, values)
        selectors = [value['spec']['selector'] for value in objects if value['kind'] == 'Service']
        waiting, closing = set(), set()
        for deployment in (value for value in objects if value['kind'] == 'Deployment'):
            template = deployment['spec']['template']
            labels = template['metadata']['labels']
            if 'aidash.run/runner-role' in labels:
                labels = {**labels, 'aidash.run/runner-role': 'leader'}  # The Runner sets it when it takes the lease.
            if not any(selector.items() <= labels.items() for selector in selectors):
                continue
            sleeps = [container.get('lifecycle', {}).get('preStop', {}).get('sleep') for container in template['spec']['containers']]
            name = deployment['metadata']['name'].removeprefix('fixture-').removeprefix('aidash-')
            (waiting if {'seconds': 5} in sleeps else closing).add(name)
        self.assertEqual(waiting, {'server', 'frontend', 'preview', 'egress'})
        # Clients of NATS and the Collector connect again by themselves. The next Runner answers only
        # once the lease of the last one has ended (ADR 0278), so waiting here would gain nothing.
        self.assertEqual(closing, {'nats', 'otel-collector', 'execution-runner'})

    @staticmethod
    def container_env(objects, suffix):
        container = select(objects, 'Deployment', suffix)['spec']['template']['spec']['containers'][0]
        return {item['name']: item.get('value') for item in container['env']}

    def test_no_metrics_listener_anywhere(self):
        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950}}
        monitored = dict(self.with_runner_storage, execution=execution, otelCollector={'enabled': True},
                         executionAlerts={'enabled': True})
        for values in (dict(self.with_runner_storage, execution=execution), monitored):
            objects = render(self.aidash, values, 'app')
            self.assertNotIn('AIDASH_METRICS_LISTEN', json.dumps(objects))
            for deployment in (value for value in objects if value['kind'] == 'Deployment'):
                template = deployment['spec']['template']
                if deployment['metadata']['name'].endswith('otel-collector'):
                    continue
                self.assertNotIn('prometheus.io/scrape', template['metadata'].get('annotations', {}))
                for container in template['spec']['containers']:
                    self.assertNotIn('metrics', [port['name'] for port in container.get('ports', [])])
            # The Egress gateway has no scrape annotations and no metrics port policy.
            for policy in (value for value in objects if value['kind'] == 'NetworkPolicy'
                           and value['metadata']['name'].endswith('egress-internal')):
                self.assertEqual([port['port'] for rule in policy['spec']['ingress'] for port in rule['ports']], [8950])

        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.base, worker={'metrics': {'enabled': True, 'port': 9090}}))

    def test_telemetry_is_off_by_default_and_wired_to_the_collector(self):
        defaults = render(self.aidash, self.base, 'app')
        self.assertFalse(any('otel-collector' in value['metadata']['name'] for value in defaults))
        for role in ('server', 'worker'):
            env = self.container_env(defaults, '-aidash-' + role)
            self.assertEqual(env['OTEL_SERVICE_NAME'], 'aidash-' + role)
            self.assertNotIn('OTEL_EXPORTER_OTLP_ENDPOINT', env)
            self.assertIn('k8s.pod.name=$(AIDASH_POD_NAME)', env['OTEL_RESOURCE_ATTRIBUTES'])

        # An external endpoint needs no Collector.
        external = render(self.aidash, dict(self.base, telemetry={
            'otlpEndpoint': 'http://otel.observability:4318', 'traceSampleRatio': 0.25, 'metricExportIntervalMs': 30000}), 'app')
        env = self.container_env(external, '-aidash-server')
        self.assertEqual(env['OTEL_EXPORTER_OTLP_ENDPOINT'], 'http://otel.observability:4318')
        self.assertEqual(env['OTEL_TRACES_SAMPLER_ARG'], '0.25')
        self.assertEqual(env['OTEL_METRIC_EXPORT_INTERVAL'], '30000')
        self.assertFalse(any('otel-collector' in value['metadata']['name'] for value in external))

        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950}}
        values = dict(self.with_runner_storage, execution=execution, otelCollector={
            'enabled': True, 'exporters': {'googlecloud': {'enabled': True, 'project': 'staging'}}})
        objects = render(self.aidash, values, 'app', namespace='tenant-app')
        endpoint = 'http://app-otel-collector.tenant-app.svc:4318'
        for suffix, service in (('-aidash-server', 'aidash-server'), ('-aidash-worker', 'aidash-worker'),
                                ('-egress', 'aidash-egress')):
            env = self.container_env(objects, suffix)
            self.assertEqual(env['OTEL_EXPORTER_OTLP_ENDPOINT'], endpoint)
            self.assertEqual(env['OTEL_SERVICE_NAME'], service)
        collector = select(objects, 'Deployment', '-otel-collector')
        container = collector['spec']['template']['spec']['containers'][0]
        self.assertRegex(container['image'], r'^otel/opentelemetry-collector-contrib:[0-9.]+@sha256:[0-9a-f]{64}$')
        self.assertEqual({port['name'] for port in container['ports']}, {'otlp-grpc', 'otlp-http', 'prometheus', 'health'})
        service = select(objects, 'Service', '-otel-collector')
        self.assertEqual([port['port'] for port in service['spec']['ports']], [4317, 4318, 8889])
        config = yaml.safe_load(select(objects, 'ConfigMap', '-otel-collector')['data']['config.yaml'])
        self.assertEqual(config['receivers']['otlp']['protocols'],
                         {'grpc': {'endpoint': '0.0.0.0:4317'}, 'http': {'endpoint': '0.0.0.0:4318'}})
        pipelines = config['service']['pipelines']
        self.assertEqual(pipelines['traces']['exporters'], ['googlecloud'])
        self.assertEqual(pipelines['logs']['exporters'], ['googlecloud'])
        self.assertEqual(pipelines['metrics']['exporters'], ['googlecloud', 'prometheus'])
        self.assertEqual(config['exporters']['googlecloud']['project'], 'staging')
        self.assertEqual(config['exporters']['prometheus']['endpoint'], '0.0.0.0:8889')
        self.assertTrue(config['exporters']['prometheus']['resource_to_telemetry_conversion']['enabled'])
        self.assertEqual(config['service']['pipelines']['metrics']['processors'][0], 'memory_limiter')

        # Without an exporter besides Prometheus, traces and logs fall back to the debug exporter.
        bare = render(self.aidash, dict(self.base, otelCollector={'enabled': True}), 'app')
        pipelines = yaml.safe_load(select(bare, 'ConfigMap', '-otel-collector')['data']['config.yaml'])['service']['pipelines']
        self.assertEqual(pipelines['traces']['exporters'], ['debug'])
        self.assertEqual(pipelines['metrics']['exporters'], ['prometheus'])

        for invalid in (
            {'otelCollector': {'enabled': True}, 'telemetry': {'otlpEndpoint': 'http://other:4318'}},
            {'otelCollector': {'enabled': True, 'exporters': {'otlphttp': {'enabled': True}}}},
            {'telemetry': {'otlpEndpoint': 'otel:4318'}},
            {'telemetry': {'traceSampleRatio': 2}},
            {'otelCollector': {'enabled': True, 'image': {'digest': 'latest'}}},
        ):
            with self.subTest(invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, **invalid), 'app')

    def test_worker_autoscaling(self):
        objects = render(self.aidash, dict(self.base, worker={'autoscaling': {'enabled': True}}))
        worker = select(objects, 'Deployment', '-aidash-worker')
        server = select(objects, 'Deployment', '-aidash-server')
        self.assertGreater(server['spec']['replicas'], 0)
        self.assertNotIn('replicas', worker['spec'].keys())
        self.assertEqual(worker['spec']['strategy']['type'], 'RollingUpdate')
        self.assertNotIn('affinity', worker['spec']['template']['spec'])
        scalers = [obj for obj in objects if obj['kind'] in ('HorizontalPodAutoscaler', 'ScaledObject')
                   and obj['spec']['scaleTargetRef']['name'] == worker['metadata']['name']]
        self.assertEqual([obj['kind'] for obj in scalers], ['ScaledObject'])
        self.assertTrue(scalers[0]['apiVersion'].startswith('keda.sh/'))
        scale = scalers[0]['spec']
        self.assertEqual(scale['scaleTargetRef'].get('kind', 'Deployment'), 'Deployment')
        self.assertEqual(scale['minReplicaCount'], 0)
        self.assertGreater(scale['maxReplicaCount'], 0)
        replicas = server['spec']['replicas'] + scale['maxReplicaCount']
        for role in ('server', 'worker'):
            env = self.container_env(objects, '-aidash-' + role)
            self.assertEqual(int(env['AIDASH_DATABASE_CONNECTION_REPLICAS']), replicas)

        triggers = [trigger for trigger in scale['triggers'] if trigger['type'] == 'external-push']
        self.assertEqual(len(triggers), 1)
        self.assertEqual(triggers[0]['metricType'], 'AverageValue')
        trigger = triggers[0]['metadata']
        worker_env = self.container_env(objects, '-aidash-worker')
        server_env = self.container_env(objects, '-aidash-server')
        self.assertEqual(trigger['targetSlotsPerWorker'], worker_env['AIDASH_WORKER_SLOTS'])
        host, port = trigger['scalerAddress'].rsplit(':', 1)
        self.assertEqual(server_env['AIDASH_SCALING_GRPC_LISTEN'], f'0.0.0.0:{port}')
        services = {obj['metadata']['name']: obj['spec'] for obj in objects if obj['kind'] == 'Service'}
        service = services[host.split('.')[0]]
        self.assertEqual(service['selector']['app.kubernetes.io/component'], 'server')
        self.assertIn(int(port), [p['port'] for p in service['ports']])

    def test_read_only_roles_have_a_writable_temp_directory(self):
        # Several migration roots are staged under the temp directory, and the
        # migration Job copies the server template.
        objects = render(self.aidash, self.base)
        for role in ('server', 'worker'):
            pod = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']
            container = pod['containers'][0]
            self.assertTrue(container['securityContext']['readOnlyRootFilesystem'])
            self.assertIn({'name': 'tmp', 'mountPath': '/tmp'}, container['volumeMounts'])
            self.assertIn({'name': 'tmp', 'emptyDir': {'sizeLimit': '64Mi'}}, pod['volumes'])

    def test_archive_spool_volume_and_process_budget_come_from_one_size(self):
        # A Scratch checkpoint of 1.81 GB does not fit the 64Mi /tmp (#2101).
        path = '/var/lib/aidash/archive-spool'
        for size, budget in ((None, 2 * 1024**3), ('768Mi', 768 * 1024**2), ('3Ti', 3 * 1024**4)):
            values = {'archiveSpool': {'sizeLimit': size}} if size else {}
            if size == '3Ti':
                values['resources'] = {key: {'ephemeral-storage': '4Ti'} for key in ('requests', 'limits')}
            objects = render(self.aidash, dict(self.base, server=values, worker=values))
            for role in ('server', 'worker'):
                with self.subTest(role=role, size=size):
                    pod = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']
                    container = pod['containers'][0]
                    env = {item['name']: item.get('value') for item in container['env']}
                    self.assertEqual(env['AIDASH_ARCHIVE_SPOOL_DIR'], path)
                    self.assertEqual(env['AIDASH_ARCHIVE_SPOOL_BYTES'], str(budget))
                    self.assertIn({'name': 'archive-spool', 'mountPath': path}, container['volumeMounts'])
                    self.assertIn({'name': 'archive-spool', 'emptyDir': {'sizeLimit': size or '2Gi'}}, pod['volumes'])
                    default = '4Gi' if role == 'server' else '5Gi'
                    self.assertEqual(container['resources']['limits']['ephemeral-storage'],
                                     '4Ti' if size == '3Ti' else default)
        # Beside the 2Gi worker spool and /tmp, 3008Mi leaves nothing of 5Gi for logs.
        for invalid in ('0Gi', '2G', '1.5Gi', '', None, '3008Mi'):
            with self.subTest(invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, worker={'archiveSpool': {'sizeLimit': invalid}}))

    def test_worker_spool_is_private_disk_with_room_for_tmp_and_logs(self):
        custom = {
            'spool': {'path': '/data/inference', 'sizeLimit': '768Mi', 'maxBytes': 700000000},
            'archiveSpool': {'sizeLimit': '256Mi'},
            'resources': {'requests': {'ephemeral-storage': '1Gi'}, 'limits': {'ephemeral-storage': '1536Mi'}},
        }
        for worker, path, size, budget, request, limit in (
            ({}, '/var/lib/aidash/spool', '2Gi', 2 * 1024**3, '5Gi', '5Gi'),
            ({'spool': {'sizeLimit': '768Mi'}}, '/var/lib/aidash/spool',
             '768Mi', 768 * 1024**2, '5Gi', '5Gi'),
            (custom, '/data/inference', '768Mi', 700000000, '1Gi', '1536Mi'),
        ):
            with self.subTest(worker=worker):
                objects = render(self.aidash, dict(self.base, worker=worker))
                pod = select(objects, 'Deployment', '-aidash-worker')['spec']['template']['spec']
                container = pod['containers'][0]
                env = {item['name']: item.get('value') for item in container['env']}
                self.assertEqual(env['AIDASH_WORKER_SPOOL_DIR'], path)
                self.assertEqual(env['AIDASH_WORKER_SPOOL_MAX_BYTES'], str(budget))
                mount = next(m for m in container['volumeMounts'] if m['mountPath'] == path)
                self.assertFalse(mount.get('readOnly', False))
                volume = next(v for v in pod['volumes'] if v['name'] == mount['name'])
                self.assertEqual(volume['emptyDir'], {'sizeLimit': size})
                resources = container['resources']
                self.assertEqual(resources['requests']['ephemeral-storage'], request)
                self.assertEqual(resources['limits']['ephemeral-storage'], limit)
                self.assertEqual(resources['limits']['memory'], '1Gi')
                self.assertEqual(env['AIDASH_WORKER_SLOTS'], '64')
                self.assertTrue(container['securityContext']['readOnlyRootFilesystem'])

    def test_server_spools_wav_renditions_on_its_own_disk(self):
        # Admitting a Run message renders WAV for uncached compressed audio on the
        # server, so it gets its own private disk spool (ADR 0246).
        objects = render(self.aidash, self.base)
        pod = select(objects, 'Deployment', '-aidash-server')['spec']['template']['spec']
        container = pod['containers'][0]
        env = {item['name']: item.get('value') for item in container['env']}
        self.assertEqual(env['AIDASH_WORKER_SPOOL_DIR'], '/var/lib/aidash/spool')
        self.assertEqual(env['AIDASH_WORKER_SPOOL_MAX_BYTES'], str(1024**3))
        mount = next(m for m in container['volumeMounts'] if m['mountPath'] == '/var/lib/aidash/spool')
        volume = next(v for v in pod['volumes'] if v['name'] == mount['name'])
        self.assertEqual(volume['emptyDir'], {'sizeLimit': '1Gi'})
        self.assertEqual(container['resources']['requests']['ephemeral-storage'], '4Gi')
        self.assertEqual(container['resources']['limits']['ephemeral-storage'], '4Gi')
        disabled = render(self.aidash, dict(self.base, server={'spool': {'enabled': False}}))
        self.assertFalse(any(name.startswith('AIDASH_WORKER_SPOOL_')
                             for name in self.container_env(disabled, '-aidash-server')))
        for server in (
            {'spool': {'path': '/tmp'}},
            {'spool': {'sizeLimit': '1984Mi'}},  # 4Gi minus the archive spool and /tmp leaves no room for logs.
            {'resources': {'limits': {'ephemeral-storage': None}}},
        ):
            with self.subTest(server=server), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, server=server))

    def test_disabled_worker_spool_omits_mount_volume_and_environment(self):
        objects = render(self.aidash, dict(self.base, worker={'spool': {'enabled': False}}))
        pod = select(objects, 'Deployment', '-aidash-worker')['spec']['template']['spec']
        self.assertNotIn('worker-spool', [v['name'] for v in pod['volumes']])
        self.assertNotIn('/var/lib/aidash/spool', [m['mountPath'] for m in pod['containers'][0]['volumeMounts']])
        self.assertFalse(any(name.startswith('AIDASH_WORKER_SPOOL_') for name in self.container_env(objects, '-aidash-worker')))

    def test_worker_spool_rejects_unsafe_storage(self):
        for worker in (
            {'spool': {'medium': 'Memory'}},
            {'spool': {'path': 'relative'}},
            {'spool': {'path': '/tmp'}},
            {'spool': {'path': '/var/lib/aidash/archive-spool/sub'}},
            {'spool': {'sizeLimit': '0Mi'}},
            {'spool': {'maxBytes': 0}},
            {'spool': {'sizeLimit': '1Gi', 'maxBytes': 1024**3 + 1}},
            {'spool': {'sizeLimit': '3008Mi'}},  # 5Gi minus the archive spool and /tmp leaves no room for logs.
            {'resources': {'requests': {'ephemeral-storage': '0'}}},
            {'resources': {'requests': {'ephemeral-storage': '6Gi'}}},
            {'resources': {'limits': {'ephemeral-storage': None}}},
        ):
            with self.subTest(worker=worker), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, worker=worker))

    def test_server_worker_google_identities_are_separate(self):
        objects = render(self.aidash, dict(self.base,
            server={'serviceAccount': {'annotations': {'iam.gke.io/gcp-service-account': 'server@example'}}},
            worker={'serviceAccount': {'annotations': {'iam.gke.io/gcp-service-account': 'worker@example'}}}))
        for role in ('server', 'worker'):
            account = select(objects, 'ServiceAccount', '-aidash-' + role)
            self.assertEqual(account['metadata']['annotations']['iam.gke.io/gcp-service-account'], role + '@example')
            pod = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']
            self.assertEqual(pod['serviceAccountName'], account['metadata']['name'])

    def test_gke_release_image_annotation_frontend_and_backend_ingress(self):
        sha = '0123456789abcdef' * 2 + '01234567'
        values = dict(self.base, image={'repository': 'registry/app', 'digest': 'sha256:' + 'c' * 64},
                      release={'sourceSha': sha}, frontend={'enabled': False},
                      trustedProxy={'cidrs': ['10.4.0.0/14', '127.0.0.1']},
                      keylessEndpoints={'permittedPrivateOrigins': ['http://ollama.lan:11434', 'https://models.lan']},
                      backendIngress={'podSelectors': [{'aidash.run/edge': 'env'}]})
        objects = render(self.aidash, values, 'app')
        for role in ('server', 'worker'):
            deployment = select(objects, 'Deployment', '-aidash-' + role)
            self.assertEqual(deployment['metadata']['annotations'], {'aidash.run/source-sha': sha})
            container = deployment['spec']['template']['spec']['containers'][0]
            # The digest wins over the default tag.
            self.assertEqual(container['image'], 'registry/app@sha256:' + 'c' * 64)
            proxies = [variable.get('value') for variable in container['env'] if variable['name'] == 'AIDASH_AUTH_TRUSTED_PROXY_IPS']
            self.assertEqual(proxies, ['10.4.0.0/14,127.0.0.1'] if role == 'server' else [])
            # Workers make Keyless calls too, so both roles carry the permitted origins.
            origins = [variable.get('value') for variable in container['env'] if variable['name'] == 'AIDASH_KEYLESS_PRIVATE_ORIGINS']
            self.assertEqual(origins, ['http://ollama.lan:11434,https://models.lan'])
        # The runtime image serves the web bundle; nothing selects frontend Pods.
        self.assertEqual(sorted(value['metadata']['name'] for value in objects if value['kind'] in ('Deployment', 'Service')),
                         ['app-aidash-server', 'app-aidash-worker', 'app-backend', 'app-nats', 'app-nats', 'app-postgres', 'app-workload-issuer'])
        policy = select(objects, 'NetworkPolicy', '-backend')['spec']
        backend = select(objects, 'Service', '-backend')['spec']['selector']
        self.assertEqual(policy['podSelector']['matchLabels'], backend)
        self.assertEqual(policy['ingress'], [{'from': [{'podSelector': {'matchLabels': {'aidash.run/edge': 'env'}}}],
                                              'ports': [{'protocol': 'TCP', 'port': 8080}]}])
        # An enabled frontend proxies to the backend, so it stays admitted.
        policy = select(render(self.aidash, dict(values, frontend={'enabled': True}), 'app'), 'NetworkPolicy', '-backend')['spec']
        self.assertIn({'podSelector': {'matchLabels': {'app.kubernetes.io/instance': 'app', 'app.kubernetes.io/component': 'frontend'}}},
                      policy['ingress'][0]['from'])
        defaults = render(self.aidash, self.base, 'app')
        # Only the metadata-server egress policy is on by default; backend ingress is opt-in.
        self.assertEqual([value['metadata']['name'] for value in defaults if value['kind'] == 'NetworkPolicy'],
                         ['app-aidash-metadata-egress'])
        self.assertEqual(select(defaults, 'Deployment', '-aidash-server')['spec']['template']['spec']['containers'][0]['image'], 'aidash:0.1.0')
        self.assertNotIn('annotations', select(defaults, 'Deployment', '-aidash-server')['metadata'])
        # No private origin is permitted unless a Deployment Administrator lists one.
        self.assertNotIn('AIDASH_KEYLESS_PRIVATE_ORIGINS', [variable['name'] for variable in
                         select(defaults, 'Deployment', '-aidash-worker')['spec']['template']['spec']['containers'][0]['env']])
        self.assertEqual(select(defaults, 'Deployment', '-frontend')['spec']['replicas'], 1)
        for invalid in ({'release': {'sourceSha': sha[:39]}}, {'release': {'sourceSha': sha.upper()}},
                        {'image': {'repository': 'registry/app', 'digest': 'sha256:short'}},
                        {'keylessEndpoints': {'permittedPrivateOrigins': ['http://ollama.lan/v1']}},
                        {'keylessEndpoints': {'permittedPrivateOrigins': ['ollama.lan:11434']}}):
            with self.subTest(values=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, **invalid))

    def test_browser_frontends_reject_framing_at_each_public_serving_layer(self):
        objects = render(self.aidash, dict(self.base, frontend={'enabled': True}), 'app')
        nginx = select(objects, 'ConfigMap', '-frontend-conf')['data']['default.conf']
        self.assertIn('add_header Content-Security-Policy "frame-ancestors \'none\'" always;', nginx)
        self.assertIn('add_header X-Frame-Options "DENY" always;', nginx)

        values = self.env_base
        rendered_edge = render(self.environment, values)
        caddy = select(rendered_edge, 'ConfigMap', '-edge')['data']['Caddyfile']
        self.assertEqual(caddy.count('header +Content-Security-Policy "frame-ancestors \'none\'"'), 1)
        self.assertEqual(caddy.count('header >X-Frame-Options DENY'), 1)
        edge = select(rendered_edge, 'Deployment', '-edge')
        annotations = edge['spec']['template']['metadata']['annotations']
        self.assertEqual(
            annotations['checksum/caddy-security-policy'],
            hashlib.sha256(b"frame-ancestors 'none'|DENY").hexdigest(),
        )

        proxied_values = dict(values, edge=dict(values['edge'], firebaseProject='aidash-fixture'))
        proxied = select(render(self.environment, proxied_values), 'ConfigMap', '-edge')['data']['Caddyfile']
        helper, application = proxied.split('  handle {\n', 1)
        self.assertNotIn('Content-Security-Policy', helper)
        self.assertNotIn('X-Frame-Options', helper)
        self.assertIn('header +Content-Security-Policy "frame-ancestors \'none\'"', application)
        self.assertIn('header >X-Frame-Options DENY', application)

    def test_trusted_proxies_are_rendered_only_when_the_server_accepts_them(self):
        # As server/src/http.rs ProxyNetwork parses AIDASH_AUTH_TRUSTED_PROXY_IPS at startup.
        accepted = ['10.4.0.0/14', '127.0.0.1', '0.0.0.0/0', '::1', '::/0', 'fe80::/10', '2001:DB8::/32',
                    '::ffff:1.2.3.0/120', '1:2:3:4:5::1.2.3.4', '1:2:3:4:5:6:7:8/128', 'ffff:fffe::/31']
        objects = render(self.aidash, dict(self.base, trustedProxy={'cidrs': accepted}))
        container = select(objects, 'Deployment', '-aidash-server')['spec']['template']['spec']['containers'][0]
        proxies = next(variable['value'] for variable in container['env'] if variable['name'] == 'AIDASH_AUTH_TRUSTED_PROXY_IPS')
        self.assertEqual(proxies, ','.join(accepted))
        for invalid in ('10.0.0.1/24', '10.0.0.1/33', '999.0.0.1', '010.0.0.1', '10.0.0.0/', 'fe80::1/10',
                        '1:2:3:4:5:6:7::8', '1::2::3', '1.2.3.4::', '::ffff:1.2.3.4/120', '1::/15', '1:2:3:4:5:6:7:8/129'):
            with self.subTest(proxy=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, trustedProxy={'cidrs': [invalid]}))

    @staticmethod
    def mounted(objects, role, variable):
        """Content of the file an env variable names, through the Pod's mounts."""
        pod = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']
        path = Path(next(item['value'] for item in pod['containers'][0]['env'] if item['name'] == variable))
        mount = next(item for item in pod['containers'][0]['volumeMounts'] if Path(item['mountPath']) == path.parent)
        volume = next(item for item in pod['volumes'] if item['name'] == mount['name'])
        assert mount.get('readOnly'), mount
        return select(objects, 'ConfigMap', volume['configMap']['name'])['data'][path.name]

    def test_fresh_and_retained_cold_start_keep_enrolment_reachable(self):
        objects = render(self.aidash, self.base)
        server = select(objects, 'Deployment', '-aidash-server')['spec']['template']
        self.assertEqual(server['spec']['containers'][0]['startupProbe']['tcpSocket']['port'], 8443)
        issuer = select(objects, 'Service', '-workload-issuer')['spec']
        self.assertTrue(issuer['publishNotReadyAddresses'])
        self.assertTrue(issuer['selector'].items() <= server['metadata']['labels'].items())
        jobs = [o for o in objects if o['kind'] == 'Job']
        self.assertEqual(len(jobs), 1)
        self.assertEqual(jobs[0]['spec']['template']['spec']['containers'][0]['args'], ['aidash migrate'])
        postgres = select(objects, 'StatefulSet', '-postgres')['spec']
        self.assertEqual(postgres['replicas'], 1)
        self.assertTrue(postgres['volumeClaimTemplates'])
        self.assertEqual(postgres['template']['spec']['serviceAccountName'], 'fixture-postgres')
        # NATS runs as a stateless Memory JetStream Deployment with zero PVCs (ADR 0276).
        nats = select(objects, 'Deployment', '-nats')['spec']
        self.assertEqual(nats['replicas'], 1)
        self.assertFalse([v for v in nats['template']['spec']['volumes'] if 'persistentVolumeClaim' in v])
        self.assertEqual(nats['template']['spec']['serviceAccountName'], 'fixture-nats')
        # Production runs a 3-Pod NATS Raft cluster without persistent disks.
        clustered = render(self.aidash, dict(self.base, workloadCertificates={'natsReplicas': 3}, activation={'replicas': 3}))
        # The Job that provisions the streams asks for the same copies as the servers.
        provisioning = next(o for o in clustered if o['kind'] == 'Job')
        for workload in (provisioning, select(clustered, 'Deployment', '-aidash-server')):
            env = {e['name']: e.get('value') for e in workload['spec']['template']['spec']['containers'][0]['env']}
            self.assertEqual(env['AIDASH_ACTIVATION_REPLICAS'], '3')
        for servers, copies in ((3, 1), (1, 3)):
            with self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, workloadCertificates={'natsReplicas': servers}, activation={'replicas': copies}))
        nats_cluster = select(clustered, 'Deployment', '-nats')['spec']
        self.assertEqual(nats_cluster['replicas'], 3)
        nats_env = {e['name']: e.get('value') for e in nats_cluster['template']['spec']['containers'][0]['env']}
        self.assertEqual(nats_env['AIDASH_NATS_CLUSTER_ROUTES'], 'nats://fixture-nats.environment.svc:6222')
        compose = yaml.safe_load((ROOT / 'compose.yaml').read_text())['services']
        self.assertFalse(set(compose['backend']['depends_on']) & {'postgres', 'nats', 'migration'})
        self.assertEqual(set(compose['migration']['depends_on']), {'postgres', 'nats'})
        for role in ('postgres', 'nats'):
            self.assertEqual(compose[role]['environment']['AIDASH_ISSUER_HOST'], 'backend')
            self.assertNotIn('workload-root', str(compose[role]['volumes']))

    def test_application_capability_profile_matches_the_runner_it_names(self):
        execution = {'createNamespaces': True, 'sandboxImage': 'sandbox' + DIGEST,
                     'sandboxNamespace': 'aidash-pr-1-sandbox', 'trustedNamespace': 'aidash-pr-1-trusted',
                     'installerNamespace': 'aidash-pr-1-installer',
                     'runtimeClass': {'create': True, 'name': 'aidash-gvisor-pr-1'},
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST,
                                'uncertainRetentionSeconds': 23},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST}}
        values = dict(self.with_runner_storage, execution=execution)
        objects = render(self.aidash, values, 'app', namespace='aidash-pr-1')
        runner_profile = json.loads(select(objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertEqual(runner_profile['runner']['uncertain_retention_seconds'], 23)
        self.assertNotIn('journal', runner_profile['runner'])
        runner_pod = select(objects, 'Deployment', '-execution-runner')['spec']['template']['spec']
        self.assertEqual([v for v in runner_pod['volumes'] if 'persistentVolumeClaim' in v], [])
        runner_container = runner_pod['containers'][0]
        runner_env = {e['name']: e.get('value') for e in runner_container['env']}
        self.assertIn('aidash_runner@', runner_env['DATABASE_URL'])
        self.assertEqual(json.loads(runner_env['AIDASH_RUNNER_BLOB_STORAGE']), {'type': 's3', 'bucket': 'fixture-objects'})
        self.assertIn('runner', runner_container['command'])
        self.assertIn('/opt/aidash/workload_enrol.py', runner_container['command'])
        self.assertEqual(runner_container['command'][-1], '--')
        self.assertEqual(runner_container['args'], ['/opt/aidash/aidash-runner'])
        self.assertEqual(runner_profile['runner']['node_guard']['command'], ['/opt/aidash/aidash-node-guard'])
        self.assertIn('/run/aidash/workload', [m['mountPath'] for m in runner_container['volumeMounts']])
        service = select(objects, 'Service', '-execution-runner')
        profiles = []
        for role in ('server', 'worker'):
            profile = json.loads(self.mounted(objects, role, 'AIDASH_CAPABILITY_PROFILE'))
            profiles.append(profile)
            container = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']['containers'][0]
            self.assertNotIn('token_env', profile['runner'])
            route = next(e['value'] for e in container['env'] if e['name'] == 'AIDASH_RUNNER_CONNECT_HOST')
            self.assertEqual(route, service['metadata']['name'])
            self.assertEqual(profile['blob_storage'], {'type': 's3', 'bucket': 'fixture-objects'})
            self.assertNotIn('storage', profile)
        self.assertEqual(profiles[0], profiles[1])
        profile = profiles[0]
        # Exactly the Rust `Profile` fields (deny_unknown_fields): no Runner-only host_tasks.
        self.assertEqual(set(profile), {'admission', 'blob_storage', 'cpu', 'memory_bytes', 'processes', 'working_bytes',
                                        'temporary_bytes', 'output_bytes', 'maximum_seconds', 'background_maximum_seconds',
                                        'idle_seconds', 'operation_seconds', 'runner'})
        self.assertIs(profile['admission'], True)
        for key in set(profile) & set(runner_profile) - {'runner'}:
            self.assertEqual(profile[key], runner_profile[key], key)
        self.assertEqual(profile['runner'], {
            'endpoint': 'https://runner.default.workload.aidash.internal:8949',
            'image': runner_profile['runner']['image'],
            'runtime_class': select(objects, 'RuntimeClass', '')['metadata']['name'],
            'namespace': select(objects, 'Namespace', '-sandbox')['metadata']['name'],
            'runtime': 'gvisor',
            'accelerators': []})
        self.assertEqual(runner_profile['runner']['default_runtime'], 'gvisor')
        for role in ('server', 'worker'):
            env = self.container_env(objects, '-aidash-' + role)
            self.assertEqual(env['AIDASH_EXECUTION_POD_IDLE_SECONDS'], '300')
            self.assertEqual(env['AIDASH_CHECKPOINT_INTERVAL_SECONDS'], '60')
            self.assertEqual(env['AIDASH_CHECKPOINT_RETRY_SECONDS'], '300')
            self.assertEqual(env['AIDASH_CHECKPOINT_QUOTA_BYTES'], '1073741824')
            self.assertEqual(env['AIDASH_PACKAGE_CACHE_BYTES_PER_TENANT'], '10737418240')
            self.assertEqual(env['AIDASH_PACKAGE_CACHE_IDLE_DAYS'], '30')
        # Zero idle grace, micro_vm runtime, accelerators, checkpoint, and package cache settings pass through cleanly.
        tuned_execution = dict(
            execution,
            runtime='micro_vm',
            accelerators=[{'resource': 'nvidia.com/gpu', 'count': 1}],
            pods={'idleSeconds': 0},
            checkpoints={'intervalSeconds': 120, 'retrySeconds': 600, 'quotaBytes': 2147483648},
            egress={'packageCache': {'bytesPerTenant': 0, 'idleDays': 14}},
        )
        tuned = render(self.aidash, dict(values, execution=tuned_execution))
        tuned_profile = json.loads(self.mounted(tuned, 'server', 'AIDASH_CAPABILITY_PROFILE'))
        self.assertEqual(tuned_profile['runner']['runtime'], 'micro_vm')
        self.assertEqual(tuned_profile['runner']['accelerators'], [{'resource': 'nvidia.com/gpu', 'count': 1}])
        tuned_runner_profile = json.loads(select(tuned, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertEqual(tuned_runner_profile['runner']['default_runtime'], 'micro_vm')
        for role in ('server', 'worker'):
            env = self.container_env(tuned, '-aidash-' + role)
            self.assertEqual(env['AIDASH_EXECUTION_POD_IDLE_SECONDS'], '0')
            self.assertEqual(env['AIDASH_CHECKPOINT_INTERVAL_SECONDS'], '120')
            self.assertEqual(env['AIDASH_CHECKPOINT_RETRY_SECONDS'], '600')
            self.assertEqual(env['AIDASH_CHECKPOINT_QUOTA_BYTES'], '2147483648')
            self.assertEqual(env['AIDASH_PACKAGE_CACHE_BYTES_PER_TENANT'], '0')
            self.assertEqual(env['AIDASH_PACKAGE_CACHE_IDLE_DAYS'], '14')
        for invalid_execution in (
            dict(execution, pods={'idleSeconds': -1}),
            dict(execution, pods={'idleSeconds': 86401}),
            dict(execution, checkpoints={'intervalSeconds': 9}),
            dict(execution, checkpoints={'intervalSeconds': 3601}),
            dict(execution, checkpoints={'retrySeconds': 1801}),
            dict(execution, checkpoints={'quotaBytes': 1024}),
            dict(execution, egress={'packageCache': {'bytesPerTenant': -1}}),
            dict(execution, egress={'packageCache': {'idleDays': 0}}),
            dict(execution, egress={'packageCache': {'idleDays': 3651}}),
            dict(execution, runtime='kata'),
            dict(execution, accelerators=[{'resource': 'gpu', 'count': 1}]),
        ):
            with self.subTest(invalid_execution=invalid_execution), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(values, execution=invalid_execution))
        # The operation limit never exceeds the maximum time limit.
        short = render(self.aidash, dict(values, execution=dict(execution, limits={'maximum_seconds': 30})))
        profile = json.loads(self.mounted(short, 'server', 'AIDASH_CAPABILITY_PROFILE'))
        self.assertEqual((profile['operation_seconds'], profile['maximum_seconds']), (30, 30))
        # Admission without Object Storage fails closed.
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(values, capabilities={'storage': {'type': '', 'bucket': ''}}))
        # Cluster-scoped objects of same-named releases in other Environments stay distinct.
        other = dict(execution, sandboxNamespace='aidash-test-sandbox', trustedNamespace='aidash-test-trusted',
                     installerNamespace='aidash-test-installer',
                     runtimeClass={'create': True, 'name': 'aidash-gvisor-test'}, installer={'enabled': True, 'image': 'control' + DIGEST})
        names = []
        for namespace, environment in (('aidash-pr-1', dict(execution, installer=other['installer'])), ('aidash-test', other)):
            rendered = render(self.aidash, dict(values, execution=environment, environment={'nodeSelector': {'pool': namespace}}),
                              'app', namespace=namespace)
            names.append({(value['kind'], value['metadata']['name']) for value in rendered
                          if value['kind'] in ('ClusterRole', 'ClusterRoleBinding', 'RuntimeClass', 'Namespace')})
        # Three ClusterRoles, three bindings, the RuntimeClass and three Namespaces.
        self.assertEqual(len(names[0]), 10)
        self.assertEqual(names[0] & names[1], set())

    def test_egress_services_select_only_their_gateway_deployments(self):
        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950}}
        values = dict(self.with_runner_storage, execution=execution)
        objects = render(self.aidash, values, 'app', namespace='tenant-app')
        service = select(objects, 'Service', '-egress')['spec']
        self.assertEqual((service['type'], service['clusterIP']), ('ClusterIP', '10.96.0.90'))
        self.assertEqual(service['ports'], [{'name': 'egress', 'port': 8950, 'targetPort': 8950}])
        profiles = [json.loads(self.mounted(objects, role, 'AIDASH_CAPABILITY_PROFILE'))['egress']
                    for role in ('server', 'worker')]
        gateway = select(objects, 'Deployment', '-egress')['spec']
        self.assertEqual(gateway['selector']['matchLabels'], service['selector'])
        self.assertEqual(gateway['template']['spec']['containers'][0]['args'], ['aidash', 'egress-gateway'])

        def allows(deployment):
            environment = deployment['spec']['template']['spec']['containers'][0]['env']
            return [entry['value'] for entry in environment if entry['name'] == 'AIDASH_EGRESS_ALLOW_ALL']

        self.assertEqual(allows(select(objects, 'Deployment', '-egress')), ['true'])
        listed = dict(execution, egress=dict(execution['egress'], allowAllHosts=False))
        listed = render(self.aidash, dict(values, execution=listed), 'app', namespace='tenant-app')
        self.assertEqual(allows(select(listed, 'Deployment', '-egress')), ['false'])
        self.assertNotIn('envFrom', gateway['template']['spec']['containers'][0])
        resources = gateway['template']['spec']['containers'][0]['resources']
        self.assertEqual((resources['requests']['memory'], resources['limits']['memory']), ('2Gi', '2Gi'))
        hpa = select(objects, 'HorizontalPodAutoscaler', '-egress')['spec']
        self.assertEqual((hpa['minReplicas'], hpa['maxReplicas']), (1, 10))
        self.assertEqual(hpa['metrics'][0]['resource']['target']['averageUtilization'], 70)
        self.assertEqual(profiles, [profiles[0], profiles[0]])
        self.assertFalse(profiles[0]['in_process'])
        self.assertEqual(profiles[0]['endpoint'], 'http://10.96.0.90:8950')
        self.assertEqual(profiles[0]['tenant_endpoints'], {})
        self.assertEqual(profiles[0]['limits'], {'sent_bytes': 1 << 30, 'received_bytes': 1 << 30, 'requests': 1000})
        custom_egress = dict(execution['egress'], ipGroups={
            'dedicated': {'clusterIP': '10.96.0.91', 'tenants': ['acme']},
        })
        pods = {'enabled': True, 'helperImage': 'control' + DIGEST, 'storageClassName': 'bounded'}
        custom = render(self.aidash, dict(values, execution=dict(execution, egress=custom_egress, pods=pods)), 'app', namespace='tenant-app')
        runner = json.loads(select(custom, 'ConfigMap', '-execution-profile')['data']['execution-pods.json'])
        self.assertEqual(runner['proxy_endpoint'], 'http://10.96.0.90:8950')
        self.assertEqual(runner['tenant_proxy_endpoints'], {'acme': 'http://10.96.0.91:8950'})
        self.assertEqual(runner['proxy_selector']['app.kubernetes.io/component'], 'egress')
        groups = [obj for obj in custom if obj['kind'] == 'Service' and
                  obj['spec'].get('clusterIP') == '10.96.0.91']
        self.assertEqual(len(groups), 1)
        dedicated = select(custom, 'Deployment', groups[0]['metadata']['name'])['spec']
        self.assertEqual(dedicated['selector']['matchLabels'], groups[0]['spec']['selector'])
        self.assertNotEqual(dedicated['selector']['matchLabels'], service['selector'])
        self.assertEqual(dedicated['template']['spec']['nodeSelector'], {'aidash.run/egress-ip-group': 'dedicated'})
        for role in ('server', 'worker'):
            settings = json.loads(self.mounted(custom, role, 'AIDASH_CAPABILITY_PROFILE'))['egress']
            self.assertEqual(settings['tenant_groups'], {'acme': 'dedicated'})
            self.assertEqual(settings['endpoint'], 'http://10.96.0.90:8950')
            self.assertEqual(settings['tenant_endpoints'], {'acme': 'http://10.96.0.91:8950'})
        # Each of the two groups reserves eight connections per gateway at peak.
        env = self.container_env(custom, '-aidash-worker')
        processes = int(env['AIDASH_DATABASE_CONNECTION_REPLICAS']) + 2
        self.assertEqual(int(env['AIDASH_DATABASE_CONNECTION_BUDGET']), (565 - 2 * 10 * 8) // processes)
        policy = select(objects, 'NetworkPolicy', '-egress-internal')['spec']
        self.assertEqual(policy['podSelector']['matchLabels']['app.kubernetes.io/component'], 'egress')
        ingress = policy['ingress'][0]
        self.assertEqual(ingress['ports'], [{'protocol': 'TCP', 'port': 8950}])
        self.assertEqual(ingress['from'][0], {
            'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'app-sandbox'}},
            'podSelector': {'matchLabels': {'aidash-sandbox': 'true'}},
        })
        self.assertNotIn({
            'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'app-sandbox'}},
            'podSelector': {'matchLabels': {'aidash-external-agent': 'true'}},
        }, ingress['from'])

    def test_external_agent_jobs_wires_gateway_and_control_endpoint_without_pvcs(self):
        acp = {'enabled': True, 'image': 'acp' + DIGEST,
               'proxyIP': '192.0.2.20', 'proxyPort': 3128}
        pods = {'enabled': True, 'helperImage': 'helper' + DIGEST}
        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'pods': pods,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST,
                                'externalAgentJobs': acp},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950,
                                'ipGroups': {'dedicated': {'clusterIP': '10.96.0.91', 'tenants': ['acme']}}}}
        objects = render(self.aidash, dict(self.with_runner_storage, execution=execution), 'app', namespace='tenant-app')
        runner_profile = json.loads(select(objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertEqual(runner_profile['runner']['external_agent_jobs'], {
            'image': 'acp' + DIGEST,
            'proxy_ip': '192.0.2.20',
            'proxy_port': 3128,
            'control_endpoint': 'http://app-backend.tenant-app.svc:8080',
            'control_namespace': 'tenant-app',
            'control_selector': {
                'app.kubernetes.io/instance': 'app',
                'app.kubernetes.io/component': 'server',
            },
            'gateway_ip': '10.96.0.90',
            'gateway_port': 8950,
            'gateway_origin': 'http://10.96.0.90:8950',
            'extra_gateways': [{
                'ip': '10.96.0.91',
                'port': 8950,
                'origin': 'http://10.96.0.91:8950',
            }],
        })
        egress_policy = select(objects, 'NetworkPolicy', '-egress-internal')['spec']
        self.assertIn({
            'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'app-sandbox'}},
            'podSelector': {'matchLabels': {'aidash-external-agent': 'true'}},
        }, egress_policy['ingress'][0]['from'])
        # Trusted ACP auth Pods and shared Execution Pods running ACP turns may reach the
        # release backend Service for direct HTTP control (ADR 0279, ADR 0295).
        backend_policy = select(objects, 'NetworkPolicy', '-backend')['spec']
        self.assertIn({
            'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'app-sandbox'}},
            'podSelector': {'matchLabels': {'aidash-external-agent': 'true'}},
        }, backend_policy['ingress'][0]['from'])
        self.assertIn({
            'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'app-sandbox'}},
            'podSelector': {'matchLabels': {'aidash-sandbox': 'true'}},
        }, backend_policy['ingress'][0]['from'])

        explicit = dict(execution, egress={'enabled': False},
                        pods={**pods, 'proxy': {'endpoint': 'http://10.96.0.95:9000',
                                                'namespace': 'tenant-app',
                                                'podSelector': {'app': 'egress'}}},
                        runner={**execution['runner'], 'externalAgentJobs': {
                            **acp, 'gatewayIP': '10.96.0.95', 'gatewayPort': 9000,
                            'gatewayOrigin': 'http://10.96.0.95:9000',
                        }})
        explicit_objects = render(self.aidash, dict(self.with_runner_storage, execution=explicit), 'app', namespace='tenant-app')
        explicit_profile = json.loads(select(explicit_objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertEqual(explicit_profile['runner']['external_agent_jobs']['gateway_ip'], '10.96.0.95')
        self.assertEqual(explicit_profile['runner']['external_agent_jobs']['gateway_port'], 9000)
        self.assertEqual(explicit_profile['runner']['external_agent_jobs']['gateway_origin'], 'http://10.96.0.95:9000')
        # Server/worker capability profile also receives the resolved external gateway endpoint (M2).
        for role in ('server', 'worker'):
            cap_profile = json.loads(self.mounted(explicit_objects, role, 'AIDASH_CAPABILITY_PROFILE'))
            self.assertEqual(cap_profile['egress']['endpoint'], 'http://10.96.0.95:9000')

        # External Agents require an Egress gateway for credential isolation (ADR 0295 OA6).
        plain = dict(execution, egress={'enabled': False})
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.with_runner_storage, execution=plain), 'app', namespace='tenant-app')

        # External Agents require Execution Pods (ADR 0295 M3).
        no_pods = dict(execution, pods={'enabled': False})
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.with_runner_storage, execution=no_pods), 'app', namespace='tenant-app')

        # Built-in egress + conflicting explicit externalAgentJobs.gateway* overrides must fail
        # so Server and Runner never disagree on the gateway endpoint (ADR 0295 M-R2-05).
        for override in (
            {'gatewayOrigin': 'http://10.96.0.95:9000'},
            {'gatewayIP': '10.96.0.95'},
            {'gatewayPort': 9000},
        ):
            conflicting = dict(execution, runner={
                **execution['runner'],
                'externalAgentJobs': {**acp, **override},
            })
            with self.subTest(override=override), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.with_runner_storage, execution=conflicting), 'app', namespace='tenant-app')

    def test_external_agent_jobs_reject_retired_fields_and_snapshot_harnesses(self):
        acp = {'enabled': True, 'image': 'acp' + DIGEST, 'proxyIP': '192.0.2.20', 'proxyPort': 3128}

        def objects(settings):
            execution = {'sandboxImage': 'sandbox' + DIGEST,
                         'pods': {'enabled': True, 'helperImage': 'helper' + DIGEST},
                         'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST,
                                    'externalAgentJobs': settings},
                         'guard': {'enabled': True, 'image': 'control' + DIGEST},
                         'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950}}
            return render(self.aidash, dict(self.with_runner_storage, execution=execution), 'app', namespace='tenant-app')

        def profile(rendered):
            return json.loads(select(rendered, 'ConfigMap', '-execution-profile')['data']['profile.json'])

        plain = objects(acp)
        self.assertNotIn('storage_class', profile(plain)['runner']['external_agent_jobs'])
        self.assertNotIn('snapshot_harnesses', profile(plain)['runner']['external_agent_jobs'])
        self.assertFalse([value for value in plain if value['kind'] == 'ClusterRole'
                          and value['metadata']['name'].endswith('-external-agent-storage')])

        for invalid in ({'storageClassName': 'csi-rwop'}, {'snapshotStrategy': 'csi_clone'},
                        {'snapshotHarnesses': ['claude_code']}, {'snapshotHarnesses': ['gemini']},
                        {'snapshotWaitSeconds': 60}):
            with self.subTest(invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                objects({**acp, **invalid})

    def test_egress_refuses_an_unconfigured_address_runner_or_managed_store(self):
        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90'}}
        invalid = [dict(self.with_runner_storage, execution=dict(execution, egress={'enabled': True, 'clusterIP': ''})),
                   dict(self.with_runner_storage, execution=dict(execution, runner={'enabled': False})),
                   dict(self.with_runner_storage, execution=execution, providerCredentials={'settings': {
                       'fingerprint_key': {'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'},
                       'store': {'kind': 'secret_manager', 'byok_project_id': 'aidash-byok-1', 'environment_id': 'pr-1'},
                       'broker': None, 'tenant_secret_broker': None}})]
        for values in invalid:
            with self.subTest(values=values), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, values)

    def test_deployment_settings_reach_every_role_and_restart_on_change(self):
        descriptor = {'offering': 'dedicated', 'key': {'kms':
            'projects/fixture/locations/us-central1/keyRings/workspace/cryptoKeys/deployment/cryptoKeyVersions/18446744073709551615'}}
        values = dict(self.base, deployment=dict(self.base['deployment'], settings=descriptor))
        objects = render(self.aidash, values)
        for role in ('server', 'worker'):
            self.assertEqual(json.loads(self.mounted(objects, role, 'AIDASH_DEPLOYMENT_SETTINGS')),
                             {'deployment': descriptor})
        # Adding the first key changes the startup checksum; later key replacement
        # belongs to deployment-key rollover, not a chart upgrade.
        without_key = render(self.aidash, dict(values, deployment=dict(values['deployment'],
            settings={'offering': 'dedicated'})))
        def checksum(rendered, role):
            return select(rendered, 'Deployment', '-aidash-' + role)['spec']['template']['metadata']['annotations']['checksum/settings']

        for role in ('server', 'worker'):
            self.assertNotEqual(checksum(objects, role), checksum(without_key, role))
        for invalid in ({'offering': 'enterprise'}, {'offering': 'dedicated', 'extra': True},
                        {'offering': 'self-hosted', 'key': descriptor['key']},
                        {'offering': 'cloud', 'key': {'kms': 'projects/p/cryptoKeyVersions/latest'}},
                        {'offering': 'cloud', 'key': {'file': '/private/key'}},
                        {'offering': 'dedicated', 'key': {'kms': descriptor['key']['kms'].rsplit('/', 1)[0] + '/18446744073709551616'}},
                        {'offering': 'dedicated', 'key': {'kms': descriptor['key']['kms'].rsplit('/', 1)[0] + '/100000000000000000000'}},
                        {'key': descriptor['key']}):
            with self.subTest(invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, deployment=dict(self.base['deployment'], settings=invalid)))
        default = render(self.aidash, self.base)
        env = select(default, 'Deployment', '-aidash-server')['spec']['template']['spec']['containers'][0]['env']
        self.assertNotIn('AIDASH_DEPLOYMENT_SETTINGS', [item['name'] for item in env])
    def test_egress_requires_a_tenant_secret_broker_only_for_a_managed_cloud_store(self):
        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90'}}
        postgres = {'fingerprint_key': {'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'},
                    'store': {'kind': 'postgres', 'master_key': {'env': 'AIDASH_PROVIDER_STORE_MASTER_KEY'}},
                    'broker': None, 'tenant_secret_broker': None}
        for descriptor in (postgres, 'postgres'):
            objects = render(self.aidash, dict(self.with_runner_storage, execution=execution, providerCredentials={'settings': descriptor}))
            spec = select(objects, 'Deployment', '-egress')['spec']['template']['spec']
            self.assertFalse(any(v['name'] == 'provider-credentials' for v in spec['volumes']))
            env = {e['name']: e for e in spec['containers'][0]['env']}
            for name in ('AIDASH_PROVIDER_STORE_MASTER_KEY', 'AIDASH_PROVIDER_CREDENTIAL_SETTINGS'):
                self.assertNotIn(name, env)
            # Standalone Egress receives only the fingerprint key (never the master key or envFrom)
            # so it can prove service requests and open ephemeral OAuth transit envelopes (H1).
            self.assertEqual(env['AIDASH_PROVIDER_FINGERPRINT_KEY'], {
                'name': 'AIDASH_PROVIDER_FINGERPRINT_KEY',
                'valueFrom': {'secretKeyRef': {'name': 'fixture', 'key': 'AIDASH_PROVIDER_FINGERPRINT_KEY'}},
            })
            self.assertTrue(env['AIDASH_SECRET_ATTACHER_HOST']['value'].endswith('-backend'))
            service = select(objects, 'Service', '-backend')['spec']
            self.assertEqual(service['selector']['app.kubernetes.io/component'], 'server')
            self.assertIn(8444, [p['port'] for p in service['ports']])
            self.assertIn(8080, [p['port'] for p in service['ports']])
        guarded = render(self.aidash, dict(self.with_runner_storage, execution=execution, providerCredentials={'settings': postgres},
                                           backendIngress={'podSelectors': [{'aidash.run/edge': 'env'}]}))
        gateway = select(guarded, 'Deployment', '-egress')['spec']['selector']['matchLabels']
        gateway = {key: value for key, value in gateway.items() if key != 'aidash.run/egress-ip-group'}
        admitted = select(guarded, 'NetworkPolicy', '-backend')['spec']['ingress'][0]
        self.assertIn({'podSelector': {'matchLabels': gateway}}, admitted['from'])
        self.assertEqual(admitted['ports'], [{'protocol': 'TCP', 'port': 8080}])
        store = {'kind': 'secret_manager', 'byok_project_id': 'aidash-byok-1', 'environment_id': 'pr-1'}
        tenant = {'endpoint': 'https://tenant-broker.run.app', 'issuer': 'aidash-server',
                  'audience': 'pr-1-tsec', 'kid': 'server-key-1', 'service_account': 'tsec@fixture'}
        cloud = {'fingerprint_key': {'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'}, 'store': store,
                 'broker': None, 'tenant_secret_broker': tenant}
        render(self.aidash, dict(self.with_runner_storage, execution=execution, providerCredentials={'settings': cloud}))
        for missing in (dict(cloud, tenant_secret_broker=None),
                        dict(cloud, tenant_secret_broker=dict(tenant, audience='pr-1')),
                        dict(cloud, tenant_secret_broker=dict(tenant, audience='develop-tsec'))):
            with self.subTest(descriptor=missing), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.with_runner_storage, execution=execution,
                                         providerCredentials={'settings': missing}))

    def test_managed_provider_and_gcip_settings_are_validated_and_mounted(self):
        store = {'kind': 'secret_manager', 'byok_project_id': 'aidash-byok-1', 'environment_id': 'pr-1'}
        broker = {'endpoint': 'https://broker.run.app/api/v1', 'issuer': 'aidash-worker', 'audience': 'pr-1', 'kid': 'k1',
                  'service_account': 'broker@fixture'}
        tenant = {'endpoint': 'https://tenant-broker.run.app', 'issuer': 'aidash-server', 'audience': 'pr-1-tsec', 'kid': 's1',
                  'service_account': 'tsec@fixture'}
        descriptor = {'fingerprint_key': {'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'}, 'store': store,
                      'broker': broker, 'tenant_secret_broker': tenant}

        def of(environment):
            return dict(descriptor, store=dict(store, environment_id=environment), broker=dict(broker, audience=environment),
                        tenant_secret_broker=dict(tenant, audience=environment + '-tsec'))

        gcip = {'project_id': 'fixture', 'web_api_key': 'public', 'public_origin': 'https://pr-1.aidash.run',
                'tenant_bindings': {'Pool-X': 'acme'}, 'session_idle_seconds': 3600}
        values = dict(self.base, deployment={'id': 'aidash://fixture', 'endpoint': 'https://pr-1.aidash.run'},
                      providerCredentials={'settings': descriptor}, gcip={'settings': {'dashboard': {'gcip': gcip}}})
        objects = render(self.aidash, values)
        for role in ('server', 'worker'):
            self.assertEqual(json.loads(self.mounted(objects, role, 'AIDASH_PROVIDER_CREDENTIAL_SETTINGS')),
                             {'provider_credentials': descriptor})
            self.assertEqual(json.loads(self.mounted(objects, role, 'AIDASH_GCIP_SETTINGS')), {'dashboard': {'gcip': gcip}})
        # Every Environment that the controller accepts, and no other (below).
        for environment in ('develop', 'test', 'production'):
            render(self.aidash, dict(values, providerCredentials={'settings': of(environment)}))
        # A descriptor change restarts the Pods that read it at startup.
        rotated = render(self.aidash, dict(values, providerCredentials={'settings': dict(descriptor, tenant_secret_broker=dict(tenant, kid='s2'))}))

        def checksum(rendered):
            return select(rendered, 'Deployment', '-aidash-server')['spec']['template']['metadata']['annotations']['checksum/settings']

        self.assertNotEqual(checksum(objects), checksum(rotated))
        # The all-null descriptor is rendered as an explicit "no managed Store", and Egress
        # MUST NOT inject a mandatory AIDASH_PROVIDER_FINGERPRINT_KEY secretKeyRef (M-R2-09).
        disabled = {'fingerprint_key': None, 'store': None, 'broker': None, 'tenant_secret_broker': None}
        rendered = render(self.aidash, dict(self.base, providerCredentials={'settings': disabled}))
        self.assertEqual(json.loads(self.mounted(rendered, 'server', 'AIDASH_PROVIDER_CREDENTIAL_SETTINGS')),
                         {'provider_credentials': disabled})
        egress_exec = {'sandboxImage': 'sandbox' + DIGEST,
                       'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                       'guard': {'enabled': True, 'image': 'control' + DIGEST},
                       'egress': {'enabled': True, 'clusterIP': '10.96.0.90'}}
        disabled_egress = render(self.aidash, dict(self.with_runner_storage, execution=egress_exec,
                                                   providerCredentials={'settings': disabled}))
        egress_env = {e['name'] for e in select(disabled_egress, 'Deployment', '-egress')['spec']['template']['spec']['containers'][0]['env']}
        self.assertNotIn('AIDASH_PROVIDER_FINGERPRINT_KEY', egress_env)
        # A Secret Manager Store may stay store-only when no broker and no egress.
        store_only = dict(descriptor, broker=None, tenant_secret_broker=None)
        render(self.aidash, dict(self.base, providerCredentials={'settings': store_only}))
        # The default PostgreSQL Store is mounted alongside optional GCIP settings.
        names = [item['name'] for item in select(render(self.aidash, self.base), 'Deployment', '-aidash-server')
                 ['spec']['template']['spec']['containers'][0]['env']]
        self.assertIn('AIDASH_PROVIDER_CREDENTIAL_SETTINGS', names)
        self.assertNotIn('AIDASH_GCIP_SETTINGS', names)
        for helper in ('firebase', 'public_origin'):
            selected = {'dashboard': {'gcip': dict(gcip, auth_helper=helper)}}
            rendered = render(self.aidash, dict(values, gcip={'settings': selected}))
            self.assertEqual(json.loads(self.mounted(rendered, 'server', 'AIDASH_GCIP_SETTINGS')), selected)
        invalid_descriptors = [
            dict(descriptor, extra=None),
            dict(descriptor, store=dict(store, kind='postgres')),
            of('staging'), of('pr-0'), of('productions'),
            dict(descriptor, store=dict(store, byok_project_id='Bad_Project')),
            dict(descriptor, store=dict(store, master_key={'env': 'KEY'})),
            dict(descriptor, fingerprint_key={'file': '/key'}),
            dict(descriptor, broker=dict(broker, audience='develop')),
            dict(descriptor, broker=dict(broker, kid='')),
            dict(descriptor, broker=dict(broker, service_account='')),
            dict(descriptor, broker={key: value for key, value in broker.items() if key != 'service_account'}),
            dict(descriptor, tenant_secret_broker={key: value for key, value in tenant.items() if key != 'service_account'}),
            dict(descriptor, tenant_secret_broker=None),
            dict(descriptor, tenant_secret_broker=dict(tenant, audience='pr-1')),
            dict(descriptor, tenant_secret_broker=dict(tenant, audience='develop-tsec')),
            dict(descriptor, tenant_secret_broker=dict(tenant, kid='')),
            dict(descriptor, tenant_secret_broker=dict(tenant, extra=None)),
            dict(disabled, broker=broker),
            dict(disabled, tenant_secret_broker=tenant),
            dict(disabled, fingerprint_key={'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'}),
        ]
        for invalid in invalid_descriptors:
            with self.subTest(descriptor=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(values, providerCredentials={'settings': invalid}))
        invalid_gcip = [
            {'dashboard': {'gcip': dict(gcip, public_origin='https://other.aidash.run')}},
            {'dashboard': {'gcip': dict(gcip, arbitrary='value')}},
            {'dashboard': {'gcip': dict(gcip, auth_helper='auth.example.test')}},
            {'dashboard': {'gcip': dict(gcip, web_api_key=' ')}},
            {'dashboard': {'gcip': gcip, 'oidc': {}}},
            {'dashboard': {'gcip': gcip}, 'deployment': {'endpoint': 'override'}},
        ]
        for invalid in invalid_gcip:
            with self.subTest(gcip=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(values, gcip={'settings': invalid}))
        # The public origin is the Deployment's own endpoint, so an unset endpoint is refused.
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(values, deployment={'id': 'aidash://fixture'}))

    def test_all_standing_workloads_render_as_stateless_deployments_with_zero_pvcs(self):
        execution = {'createNamespaces': True, 'sandboxImage': 'sandbox@sha256:' + 'a' * 64,
                     'runtimeClass': {'create': True},
                     'runner': {'enabled': True, 'replicas': 2, 'existingSecret': 'runner', 'image': 'trusted-runner' + DIGEST},
                     'guard': {'enabled': True, 'image': 'trusted-guard' + DIGEST},
                     'installer': {'enabled': True, 'image': 'trusted-installer' + DIGEST}}
        values = dict(self.with_runner_storage, execution=execution,
                      memoryRecovery={'backend': 'gcs', 'bucket': 'fixture-ledger'},
                      database={'authMode': 'cloud_sql_iam', 'host': '10.40.0.10',
                                'iamUsers': {k: f'{k}@proj.iam' for k in ('owner', 'server', 'worker', 'egress', 'preview', 'runner')}},
                      workloadCertificates={'natsReplicas': 3}, activation={'replicas': 3},
                      environment={'nodeSelector': {'pool': 'execution'}})
        objects = render(self.aidash, values)
        self.assertFalse([value for value in objects if value['kind'] in ('StatefulSet', 'HighAvailabilityApplication', 'PersistentVolumeClaim')])
        deployments = {value['metadata']['name']: value for value in objects if value['kind'] == 'Deployment'}
        self.assertEqual(deployments['fixture-execution-runner']['spec']['replicas'], 2)
        self.assertEqual(deployments['fixture-execution-runner']['spec']['strategy']['type'], 'RollingUpdate')
        self.assertEqual(deployments['fixture-nats']['spec']['replicas'], 3)
        for name in ('fixture-aidash-server', 'fixture-aidash-worker', 'fixture-execution-runner', 'fixture-nats'):
            pod = deployments[name]['spec']['template']['spec']
            self.assertEqual([v for v in pod['volumes'] if 'persistentVolumeClaim' in v], [], name)

        env_objects = render(self.environment, {'nats': {'replicas': 3}, 'edge': {'hostname': 'fixture.example', 'tlsSecret': 'fixture-tls', 'replicas': 2}})
        self.assertFalse([value for value in env_objects if value['kind'] in ('StatefulSet', 'HighAvailabilityApplication', 'PersistentVolumeClaim', 'CronJob')])
        self.assertEqual(select(env_objects, 'Deployment', '-edge')['spec']['replicas'], 2)
        self.assertEqual(select(env_objects, 'Deployment', '-edge')['spec']['strategy']['type'], 'RollingUpdate')
        self.assertEqual(select(env_objects, 'Deployment', '-nats')['spec']['replicas'], 3)

    def test_shared_task_pod_switch_defaults_off_on_server_and_worker(self):
        for enabled in (False, True):
            values = dict(self.base)
            if enabled:
                values['execution'] = {'pods': {'allowSharedTaskPods': True}}
            objects = render(self.aidash, values)
            for role in ('server', 'worker'):
                env = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']['containers'][0]['env']
                with self.subTest(role=role, enabled=enabled):
                    self.assertEqual(next(v['value'] for v in env if v['name'] == 'AIDASH_SHARED_TASK_PODS_ALLOWED'),
                                     str(enabled).lower())

    def test_execution_pod_v2_configures_separate_docker_runtime_and_claim_permissions(self):
        execution = {'createNamespaces': True, 'sandboxImage': 'sandbox' + DIGEST,
                     'runtimeClass': {'create': True},
                     'runner': {'enabled': True, 'existingSecret': 'runner', 'image': 'trusted-runner' + DIGEST},
                     'guard': {'enabled': True, 'image': 'trusted-guard' + DIGEST},
                     'pods': {'enabled': True, 'helperImage': 'trusted-runner' + DIGEST,
                              'storageClassName': 'bounded', 'allowDocker': True,
                              'proxy': {'endpoint': 'http://10.96.0.90:8950', 'namespace': 'gateway',
                                        'podSelector': {'app': 'proxy'}}}}
        objects = render(self.aidash, dict(self.with_runner_storage, execution=execution,
                                           environment={'nodeSelector': {'pool': 'execution'}}))
        self.assertEqual(select(objects, 'RuntimeClass', '-runsc-docker')['handler'], 'runsc-docker')
        self.assertEqual(select(objects, 'Namespace', '-sandbox')['metadata']['labels']['pod-security.kubernetes.io/enforce'], 'privileged')
        profile = select(objects, 'ConfigMap', '-profile')
        settings = json.loads(profile['data']['execution-pods.json'])
        self.assertEqual(settings['storage_class'], 'bounded')
        self.assertEqual((settings['image_source'], settings['storage_profile'], settings['warm_pool_size']),
                         ('auto', 'auto', 2))
        guard = select(objects, 'DaemonSet', '-guard')['spec']['template']['spec']
        env = {item['name']: item['value'] for item in guard['containers'][0]['env']}
        self.assertEqual(int(env['AIDASH_NODE_CACHE_BYTES']), 200 << 30)
        cache = next(v['hostPath']['path'] for v in guard['volumes'] if v['name'] == 'node-cache')
        self.assertEqual(cache, settings['node_cache'])
        self.assertEqual(cache, env['AIDASH_NODE_CACHE'])
        for source in ('imageVolume', 'nodeCache'):
            pods = dict(execution['pods'], imageSource=source, warmPoolSize=0)
            rendered = render(self.aidash, dict(self.with_runner_storage, execution=dict(execution, pods=pods)))
            config = json.loads(select(rendered, 'ConfigMap', '-profile')['data']['execution-pods.json'])
            self.assertEqual((config['image_source'], config['warm_pool_size']), (source, 0))
        for invalid in ({'imageSource': 'guess'}, {'warmPoolSize': 17}):
            with self.subTest(invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.with_runner_storage, execution=dict(execution, pods=dict(execution['pods'], **invalid))))
        self.assertEqual(settings['proxy_selector'], {'app': 'proxy'})
        self.assertTrue(settings['allow_docker'])
        rules = select(objects, 'Role', '-sandbox')['rules']
        # The Runner watches labelled Task Pods and claims for its observations (#1731).
        for resource in ('pods', 'persistentvolumeclaims'):
            self.assertTrue(any(resource in rule.get('resources', []) and
                                {'get', 'list', 'watch', 'create', 'delete', 'patch'} <= set(rule['verbs'])
                                for rule in rules), resource)
        # The reservation controller resizes a running Task Pod in place (#1503).
        self.assertIn({'apiGroups': [''], 'resources': ['pods/resize'], 'verbs': ['patch']}, rules)
        runtime_rules = select(objects, 'ClusterRole', '-runtime')['rules']
        # Listing Nodes provides the same-node CPU and memory pairs the autoscaler refusal reports;
        # watching them reports a deleted or rebooted node (#1731).
        self.assertIn({'apiGroups': [''], 'resources': ['nodes'], 'verbs': ['get', 'list', 'watch']}, runtime_rules)

    def test_execution_privileges_scheduling_and_independent_trusted_images(self):
        execution = {'createNamespaces': True, 'sandboxImage': 'sandbox@sha256:' + 'a' * 64,
                     'runtimeClass': {'create': True},
                     'runner': {'enabled': True, 'existingSecret': 'runner', 'image': 'trusted-runner' + DIGEST},
                     'guard': {'enabled': True, 'image': 'trusted-guard' + DIGEST},
                     'installer': {'enabled': True, 'image': 'trusted-installer' + DIGEST}}
        objects = render(self.aidash, dict(self.with_runner_storage, execution=execution,
                                           environment={'nodeSelector': {'pool': 'execution'}}))
        binary = '/opt/aidash/aidash-node-guard'
        for role, args in [('-guard', ['watch']), ('-installer', ['gvisor-installer', 'install'])]:
            container = select(objects, 'DaemonSet', role)['spec']['template']['spec']['containers'][0]
            self.assertEqual(container['command'], [binary, *args])
            if role == '-guard':
                self.assertEqual(container['readinessProbe']['exec']['command'], [binary, 'ready'])
        runtime = select(objects, 'RuntimeClass', '-runsc')
        self.assertEqual(runtime['handler'], 'runsc')
        self.assertEqual(runtime['scheduling']['nodeSelector'], {'aidash.run/gvisor': GVISOR['version']})
        self.assertEqual(select(objects, 'Namespace', '-sandbox')['metadata']['labels']['pod-security.kubernetes.io/enforce'], 'restricted')
        rule = select(objects, 'ClusterRole', '-installer')['rules']
        self.assertEqual(rule, [{'apiGroups': [''], 'resources': ['nodes'], 'verbs': ['get', 'patch']}])
        for suffix in ('-sandbox', '-guard'):
            rules = select(objects, 'Role', suffix)['rules']
            self.assertIn({'apiGroups': [''], 'resources': ['pods/exec'], 'verbs': ['get', 'create']}, rules)
        for role in ('installer', 'guard'):
            pod = select(objects, 'DaemonSet', '-' + role)['spec']['template']['spec']
            self.assertTrue(pod['hostPID'])
            self.assertFalse(pod['hostNetwork'])
            self.assertEqual(pod['containers'][0]['image'], 'trusted-' + role + DIGEST)
        installer = select(objects, 'DaemonSet', '-installer')['spec']['template']['spec']['containers'][0]
        self.assertNotIn('AIDASH_GVISOR_SHA', {entry['name'] for entry in installer['env']})
        # The Runner may exec into every Pod of the guard namespace. The privileged
        # installer, which mounts the host root, must live where it has no rights.
        installer_namespace = 'fixture-installer'
        self.assertEqual(select(objects, 'DaemonSet', '-installer')['metadata']['namespace'], installer_namespace)
        self.assertEqual(select(objects, 'ServiceAccount', '-installer')['metadata']['namespace'], installer_namespace)
        self.assertEqual(select(objects, 'ClusterRoleBinding', '-installer')['subjects'][0]['namespace'], installer_namespace)
        self.assertEqual(select(objects, 'Namespace', '-installer')['metadata']['labels']['pod-security.kubernetes.io/enforce'], 'privileged')
        self.assertEqual(select(objects, 'DaemonSet', '-guard')['metadata']['namespace'], 'fixture-guard')
        # Unqualified Roles belong to the release namespace ('environment').
        bound = {value['metadata'].get('namespace', 'environment') for value in objects if value['kind'] in ('Role', 'RoleBinding')}
        self.assertNotIn(installer_namespace, bound)
        self.assertEqual({value['metadata']['namespace'] for value in objects
                          if value['kind'] == 'RoleBinding' and value['metadata']['name'].endswith('-runner')},
                         {'fixture-sandbox', 'fixture-guard'})
        for clash in ('fixture-guard', 'fixture-sandbox', 'environment'):
            with self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.with_runner_storage, execution=dict(execution, installerNamespace=clash),
                                         environment={'nodeSelector': {'pool': 'execution'}}))
        guard = select(objects, 'DaemonSet', '-guard')['spec']['template']['spec']
        # The guard follows the installed label, which is never withdrawn during a
        # runtime replacement; only the RuntimeClass depends on the admission label.
        self.assertEqual(guard['nodeSelector'], {'pool': 'execution', 'aidash.run/gvisor-installed': 'true'})
        env = {value['name']: value.get('value') for value in select(objects, 'DaemonSet', '-installer')['spec']['template']['spec']['containers'][0]['env']}
        self.assertEqual((env['AIDASH_GVISOR_LABEL'], env['AIDASH_GVISOR_INSTALLED_LABEL']), ('aidash.run/gvisor', 'aidash.run/gvisor-installed'))
        mounts = {mount['name']: mount for mount in guard['containers'][0]['volumeMounts']}
        self.assertEqual(mounts['kubelet-pods']['mountPropagation'], 'HostToContainer')
        volumes = {value['name']: value for value in guard['volumes']}
        for name in ('gvisor-bin', 'ctr'):
            self.assertEqual(mounts[name]['mountPath'], volumes[name]['hostPath']['path'])
        # The installer replaces runtime files atomically; only a directory mount
        # shows the guard the new inode, so no runtime file is bind mounted by itself.
        self.assertEqual(volumes['runsc-dir']['hostPath'], {'path': '/usr/local/bin', 'type': 'Directory'})
        self.assertEqual(volumes['gvisor-bin']['hostPath']['type'], 'Directory')
        self.assertEqual(mounts['runsc-dir'], {'name': 'runsc-dir', 'mountPath': '/run/aidash-host-runtime', 'readOnly': True})
        guard_env = {value['name']: value['value'] for value in guard['containers'][0]['env']}
        self.assertEqual(guard_env['AIDASH_RUNSC_BINARY'], '/run/aidash-host-runtime/runsc')
        self.assertEqual(json.loads(guard_env['AIDASH_SENTRY_BINARIES']),
                         ['/run/aidash-host-runtime/runsc', '/usr/local/bin/gvisor-bin/gvisor_sentry'])
        # A Sentry path the guard cannot see would silently disable its identity check.
        unseen = dict(execution, paths={'sentryBinaries': ['/opt/elsewhere/runsc']})
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.with_runner_storage, execution=unseen, environment={'nodeSelector': {'pool': 'execution'}}))
        # The pinned runtime splits the Sentry; without its path no kill could be verified.
        runsc_only = dict(execution, paths={'sentryBinaries': ['/usr/local/bin/runsc']})
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.with_runner_storage, execution=runsc_only, environment={'nodeSelector': {'pool': 'execution'}}))
        # The Runner's isolation probe goes through this release's guard.
        unguarded = dict(execution, guard={'enabled': False})
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.with_runner_storage, execution=unguarded, environment={'nodeSelector': {'pool': 'execution'}}))
        # Namespace and RuntimeClass overrides that YAML reads as other scalars stay strings.
        quoted = dict(execution, sandboxNamespace='true', trustedNamespace='null', installerNamespace='false',
                      runtimeClass={'create': True, 'name': 'true'})
        names = render(self.aidash, dict(self.with_runner_storage, execution=quoted, environment={'nodeSelector': {'pool': 'execution'}}))
        self.assertEqual(sorted(value['metadata']['name'] for value in names if value['kind'] == 'Namespace'), ['false', 'null', 'true'])
        self.assertEqual([value['metadata']['name'] for value in names if value['kind'] == 'RuntimeClass'], ['true'])
        runtime_rule = next(rule for rule in select(names, 'ClusterRole', '-runtime')['rules']
                            if rule['resources'] == ['runtimeclasses'])
        self.assertEqual(runtime_rule['resourceNames'], ['true'])
        for value in names:
            if 'namespace' in value['metadata']:
                self.assertIsInstance(value['metadata']['namespace'], str, value['kind'])
            for subject in value.get('subjects', []):
                self.assertIsInstance(subject['namespace'], str, value['kind'])
        # Runner rejects retired journal PVC configuration (ADR 0278).
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.with_runner_storage, environment={'nodeSelector': {'pool': 'execution'}},
                                     execution=dict(execution, runner=dict(execution['runner'], journal={'existingClaim': 'true'}))))
        # The installer writes the version to one label and `true` to the other; one key cannot hold both.
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.with_runner_storage, environment={'nodeSelector': {'pool': 'execution'}},
                                     execution=dict(execution, gvisor={'installedLabel': 'aidash.run/gvisor'})))
        runner = select(objects, 'Deployment', '-execution-runner')
        self.assertEqual(runner['spec']['replicas'], 1)
        self.assertEqual(runner['spec']['strategy']['type'], 'RollingUpdate')
        self.assertEqual(runner['spec']['template']['spec']['containers'][0]['image'], 'trusted-runner' + DIGEST)
        profile = json.loads(select(objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertEqual(profile['processes'], 128)
        self.assertNotIn('host_tasks', profile)
        self.assertNotIn('kubeconfig', profile['runner'])
        # Only this release's application reaches the Runner; other Environments
        # in a shared cluster cannot hold its unauthenticated connections.
        policy = select(objects, 'NetworkPolicy', '-execution-runner')['spec']
        self.assertEqual(policy['podSelector'], runner['spec']['selector'])
        (rule,) = policy['ingress']
        self.assertEqual(rule, {'from': [{'podSelector': {
            'matchLabels': {'app.kubernetes.io/instance': 'fixture'},
            'matchExpressions': [{'key': 'app.kubernetes.io/component', 'operator': 'In',
                                  'values': ['server', 'worker', 'migration']}]}}],
            'ports': [{'protocol': 'TCP', 'port': 8949}]})
        collector = dict(execution, runner=dict(execution['runner'], ingress={'podSelectors': [{'aidash.run/peer': 'env'}]}))
        policy = select(render(self.aidash, dict(self.with_runner_storage, execution=collector, environment={'nodeSelector': {'pool': 'execution'}})),
                        'NetworkPolicy', '-execution-runner')['spec']
        self.assertEqual(policy['ingress'][0]['from'][1:], [{'podSelector': {'matchLabels': {'aidash.run/peer': 'env'}}}])

    def test_installer_needs_a_selector_guard_state_is_per_release_and_process_floor(self):
        execution = {'createNamespaces': True, 'sandboxImage': 'sandbox@sha256:' + 'a' * 64,
                     'guard': {'enabled': True, 'image': 'g' + DIGEST}, 'installer': {'enabled': True, 'image': 'i' + DIGEST}}
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.base, execution=execution))
        values = dict(self.base, execution=execution, environment={'nodeSelector': {'pool': 'execution'}})
        installer = select(render(self.aidash, values), 'DaemonSet', '-installer')
        self.assertEqual(installer['spec']['template']['spec']['nodeSelector'], {'pool': 'execution'})
        states, caches = [], []
        for namespace, release in (('environment', 'alpha'), ('environment', 'beta'), ('other', 'alpha'),
                                   # Joined with `-`, these two would share one directory.
                                   ('team-blue', 'worker'), ('team', 'blue-worker')):
            guard = select(render(self.aidash, values, release, namespace=namespace), 'DaemonSet', '-guard')['spec']['template']['spec']
            container = guard['containers'][0]
            path = next(volume['hostPath']['path'] for volume in guard['volumes'] if volume['name'] == 'state')
            self.assertEqual(path, f'/var/lib/aidash-node-guard/{namespace}/{release}')
            # The guard mounts no state directory that another release can also mount.
            self.assertEqual([volume['hostPath']['path'] for volume in guard['volumes']
                              if volume['hostPath']['path'].startswith('/var/lib/aidash-node-guard')], [path])
            self.assertIn({'name': 'AIDASH_GUARD_STATE', 'value': path}, container['env'])
            self.assertNotIn('AIDASH_GUARD_LEGACY_STATE', {entry['name'] for entry in container['env']})
            self.assertIn({'name': 'state', 'mountPath': path}, container['volumeMounts'])
            self.assertNotIn('legacy-state', {mount['name'] for mount in container['volumeMounts']})
            self.assertNotIn('legacy-state', {volume['name'] for volume in guard['volumes']})
            self.assertEqual(container['readinessProbe']['exec']['command'], ['/opt/aidash/aidash-node-guard', 'ready'])
            states.append(path)
            caches.append(next(volume['hostPath']['path'] for volume in guard['volumes'] if volume['name'] == 'node-cache'))
        self.assertEqual(len(set(states)), 5)
        self.assertEqual(len(set(caches)), 5)
        custom = dict(values, execution=dict(execution, paths={'guardState': '/srv/guard'}))
        guard = select(render(self.aidash, custom), 'DaemonSet', '-guard')['spec']['template']['spec']
        self.assertIn({'name': 'state', 'hostPath': {'path': '/srv/guard', 'type': 'DirectoryOrCreate'}}, guard['volumes'])
        # The application capability profile accepts 16..=4096 guest processes.
        for processes, accepted in ((15, False), (16, True), (4096, True), (4097, False)):
            limits = dict(self.base, execution={'limits': {'processes': processes}})
            if accepted:
                render(self.aidash, limits)
            else:
                with self.assertRaises(subprocess.CalledProcessError):
                    render(self.aidash, limits)

    def test_enabled_trusted_images_must_be_pinned_by_digest(self):
        for component in ('installer', 'guard', 'runner'):
            execution = {'createNamespaces': True, 'sandboxImage': 'sandbox' + DIGEST,
                         'runner': {'existingSecret': 'runner'}}
            if component == 'runner':
                # The Runner always requires its release's guard.
                execution['guard'] = {'enabled': True, 'image': 'guard' + DIGEST}
            execution.setdefault(component, {}).update(enabled=True, image='trusted:latest')
            values = dict(self.with_runner_storage, execution=execution, environment={'nodeSelector': {'pool': 'execution'}})
            with self.subTest(component=component):
                with self.assertRaises(subprocess.CalledProcessError):
                    render(self.aidash, values)
                execution[component]['image'] = 'trusted' + DIGEST
                render(self.aidash, values)
        # A disabled component is not rendered, so its default tag is not an error.
        render(self.aidash, self.base)

    def test_environment_trusted_images_must_be_pinned_by_digest(self):
        values = {'edge': {'hostname': 'fixture.example', 'tlsSecret': 'fixture-tls'}}
        objects = render(self.environment, values)
        # Shipped Caddy and NATS defaults are digest pinned.
        for suffix in ('-edge', '-nats'):
            container = select(objects, 'Deployment', suffix)['spec']['template']['spec']['containers'][0]
            self.assertRegex(container['image'], r'@sha256:[0-9a-f]{64}$')
        values = dict(values, nats={'image': 'nats' + DIGEST})
        render(self.environment, values)
        for section, key in (('edge', 'caddyImage'), ('nats', 'image')):
            with self.subTest(section=section, image=key):
                mutable = dict(values, **{section: dict(values[section], **{key: 'image:latest'})})
                with self.assertRaises(subprocess.CalledProcessError):
                    render(self.environment, mutable)

    def test_execution_limits_names_paths_and_time_are_consistent_with_the_guard(self):
        runner = {'enabled': True, 'existingSecret': 'runner', 'image': 'runner' + DIGEST}
        guard = {'enabled': True, 'image': 'guard' + DIGEST}
        base = {'sandboxImage': 'sandbox' + DIGEST, 'runner': runner, 'guard': guard}

        def accepted(release='fixture', **execution):
            render(self.aidash, dict(self.with_runner_storage, execution=dict(base, **execution)), release)

        accepted()
        # The Runner Service is `<release>-execution-runner`; a DNS label holds 63 characters.
        accepted(release='r' * 46)
        with self.assertRaises(subprocess.CalledProcessError):
            accepted(release='r' * 47)
        # Execution Pods resize pod-level requests in place, which needs Kubernetes 1.37.
        for version, ok in (('1.36.9', False), ('1.37.0', True), ('v1.37.1-gke.1000', True)):
            with self.subTest(kube_version=version):
                values = dict(self.with_runner_storage, execution=base)
                if ok:
                    render(self.aidash, values, kube_version=version)
                else:
                    with self.assertRaises(subprocess.CalledProcessError):
                        render(self.aidash, values, kube_version=version)
        # Execution stays opt-in, so the parent chart still renders on older clusters.
        render(self.aidash, self.base, kube_version='1.30.0')
        # Any RFC 1123 label is a valid sandbox namespace, including one character.
        accepted(sandboxNamespace='a')
        # The admission probe requests 30 seconds; the guard rejects cells above 600
        # seconds, frozen sessions beyond 1800, and result files above 24 MiB.
        for limit, value, ok in (('maximum_seconds', 29, False), ('maximum_seconds', 30, True),
                                 ('maximum_seconds', 600, True), ('maximum_seconds', 601, False),
                                 ('idle_seconds', 1800, True), ('idle_seconds', 1801, False),
                                 ('output_bytes', 8 << 20, True), ('output_bytes', (8 << 20) + 1, False),
                                 ('working_bytes', 1 << 30, True), ('working_bytes', (1 << 30) + 1, False),
                                 # The application capability runtime accepts only 1..=64 CPUs and 64 MiB or more.
                                 ('cpu', 64, True), ('cpu', 65, False),
                                 ('memory_bytes', 64 << 20, True), ('memory_bytes', (64 << 20) - 1, False)):
            with self.subTest(limit=limit, value=value):
                if ok:
                    accepted(limits={limit: value})
                else:
                    with self.assertRaises(subprocess.CalledProcessError):
                        accepted(limits={limit: value})
        # The installer only writes the runtime under /usr/local/bin.
        installer = {'enabled': True, 'image': 'installer' + DIGEST}
        values = dict(self.with_runner_storage, environment={'nodeSelector': {'pool': 'execution'}})
        render(self.aidash, dict(values, execution=dict(base, installer=installer)))
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(values, execution=dict(base, installer=installer, paths={'runsc': '/opt/bin/runsc'})))

    def test_gcp_environment_renders_stateless_nats_and_caddy_edge_with_zero_pvcs(self):
        values = {'edge': {'hostname': 'fixture.example', 'tlsSecret': 'fixture-edge-tls'}}
        objects = render(self.environment, values)
        cluster_scoped = ('StorageClass', 'PersistentVolume', 'Namespace', 'ClusterRole', 'ClusterRoleBinding')
        self.assertEqual([value['kind'] for value in objects if value['kind'] in cluster_scoped], [])
        self.assertFalse(any(value['kind'] in ('StatefulSet', 'PersistentVolumeClaim', 'CronJob', 'HighAvailabilityApplication') for value in objects))

        nats = select(objects, 'Deployment', '-nats')['spec']
        self.assertEqual(nats['replicas'], 1)
        self.assertEqual([v for v in nats['template']['spec']['volumes'] if 'persistentVolumeClaim' in v], [])
        # NATS accepts only same-namespace server, worker, and migration traffic on 4222.
        (application,) = select(objects, 'NetworkPolicy', '-dependencies')['spec']['ingress']
        self.assertEqual(application['from'], [{'podSelector': {'matchExpressions': [
            {'key': 'app.kubernetes.io/component', 'operator': 'In', 'values': ['server', 'worker', 'migration']}]}}])
        self.assertEqual(application['ports'], [{'protocol': 'TCP', 'port': 4222}])

        # Production 3-Pod NATS cluster adds Raft peer ingress on 6222 and cluster routes.
        prod_objects = render(self.environment, {**values, 'nats': {'replicas': 3}})
        prod_nats = select(prod_objects, 'Deployment', '-nats')['spec']
        self.assertEqual(prod_nats['replicas'], 3)
        prod_env = {e['name']: e.get('value') for e in prod_nats['template']['spec']['containers'][0]['env']}
        self.assertEqual(prod_env['AIDASH_NATS_CLUSTER_ROUTES'], 'nats://fixture-environment-nats.environment.svc:6222')
        self.assertEqual(len(select(prod_objects, 'NetworkPolicy', '-dependencies')['spec']['ingress']), 2)

        # Edge terminates TLS from a required read-only Secret and runs only Caddy (no admission/activity).
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.environment, {'edge': {'hostname': 'fixture.example'}})
        service = select(objects, 'Service', '-edge')
        self.assertEqual(service['spec']['externalTrafficPolicy'], 'Local')
        self.assertEqual([port['port'] for port in service['spec']['ports']], [80, 443])
        pod = select(objects, 'Deployment', '-edge')['spec']['template']['spec']
        self.assertEqual([c['name'] for c in pod['containers']], ['caddy'])
        tls = next(volume for volume in pod['volumes'] if volume['name'] == 'edge-tls')
        self.assertEqual(tls['secret'], {'secretName': 'fixture-edge-tls', 'defaultMode': 256})
        for value in objects:
            if value['kind'] == 'Deployment':
                pod = value['spec']['template']['spec']
                self.assertFalse(pod['hostNetwork'])
                self.assertTrue(all(term.get('tolerationSeconds', 30) < 300 for term in pod['tolerations']))

    def test_edge_proxies_only_the_selected_firebase_sign_in_helper_directly_to_backend(self):
        values = self.env_base

        def edge(**selected):
            objects = render(self.environment, dict(values, edge=dict(values['edge'], **selected)))
            annotations = select(objects, 'Deployment', '-edge')['spec']['template']['metadata']['annotations']
            return select(objects, 'ConfigMap', '-edge')['data']['Caddyfile'], annotations['checksum/config']

        plain, plain_checksum = edge()
        self.assertIn('tls /etc/aidash-edge-tls/tls.crt /etc/aidash-edge-tls/tls.key', plain)
        self.assertIn('reverse_proxy http://aidash-backend:8080 {', plain)
        self.assertIn('@origin host fixture.example', plain)
        self.assertIn('respond 404', plain)
        self.assertEqual(edge(firebaseProject=''), (plain, plain_checksum))
        proxied, proxied_checksum = edge(firebaseProject='aidash-fixture')
        # Switching the helper restarts the edge so Caddy reads the new routes.
        self.assertNotEqual(proxied_checksum, plain_checksum)
        helper, application = proxied.split('  handle {\n')
        self.assertIn('@firebase_helper path /__/auth/* /__/firebase/init.json', helper)
        self.assertIn('handle @firebase_helper {', helper)
        self.assertIn('reverse_proxy https://aidash-fixture.firebaseapp.com {', helper)
        for directive in ('header_up Host {upstream_hostport}', 'header_up -Cookie',
                          'header_up -Authorization', 'header_down -Set-Cookie'):
            self.assertIn(directive, helper)
        self.assertNotIn('aidash-backend:8080', helper)
        self.assertIn('reverse_proxy http://aidash-backend:8080 {', application)
        for invalid in ('Aidash-Fixture', 'aidash-fixture.evil.example {', 'x'):
            with self.subTest(project=invalid), self.assertRaises(subprocess.CalledProcessError):
                edge(firebaseProject=invalid)

    def test_environment_labels_stay_strings(self):
        values = self.env_base
        for release in ('true', 'null'):
            with self.subTest(release=release):
                objects = render(self.environment, values, release)
                for value in objects:
                    for labels in (value['metadata'].get('labels', {}),
                                   value.get('spec', {}).get('selector', {}),
                                   value.get('spec', {}).get('selector', {}).get('matchLabels', {}),
                                   value.get('spec', {}).get('template', {}).get('metadata', {}).get('labels', {})):
                        if isinstance(labels, dict):
                            self.assertTrue(all(isinstance(label, str) for label in labels.values()
                                                if not isinstance(label, dict)), (value['kind'], labels))

    def test_environment_names_fit_kubernetes_limits(self):
        values = self.env_base
        objects = render(self.environment, values, 'r' * 31)
        for value in objects:
            name = value['metadata']['name']
            if value['kind'] in ('Service', 'Deployment', 'ConfigMap'):
                self.assertLessEqual(len(name), 63, (value['kind'], name))
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.environment, values, 'r' * 32)


    def test_preview_gateway_renders_apart_with_a_wildcard_ingress_and_sandbox_policy(self):
        values = {**self.base,
                  'preview': {'enabled': True, 'domain': 'aidashusercontent.app', 'inProcess': False,
                              'port': 8960, 'publicPort': 443, 'podPort': 3000,
                              'ingress': {'enabled': True, 'className': 'nginx', 'tlsSecret': 'preview-tls'}},
                  'image': {'repository': 'aidash', 'digest': 'sha256:' + 'a' * 64},
                  'execution': {'sandboxNamespace': 'fixture-sandbox'}}
        objects = render(self.aidash, values)
        service = select(objects, 'Service', '-preview')
        self.assertEqual(service['spec']['selector']['app.kubernetes.io/component'], 'preview')
        self.assertEqual(service['spec']['ports'], [{'name': 'preview', 'port': 8960, 'targetPort': 8960}])
        deployment = select(objects, 'Deployment', '-preview')
        container = deployment['spec']['template']['spec']['containers'][0]
        self.assertEqual(container['args'], ['aidash', 'preview-gateway'])
        self.assertNotIn('envFrom', container)
        env = {item['name']: item.get('value') for item in container['env']}
        self.assertEqual(env['AIDASH_PREVIEW_DOMAIN'], 'aidashusercontent.app')
        self.assertEqual(env['AIDASH_PREVIEW_LISTEN'], '0.0.0.0:8960')
        self.assertEqual(env['AIDASH_PREVIEW_IN_PROCESS'], 'false')
        self.assertEqual(env['AIDASH_PREVIEW_PUBLIC_PORT'], '443')
        self.assertEqual(env['AIDASH_PREVIEW_POD_PORT'], '3000')
        self.assertEqual(env['AIDASH_PREVIEW_HANDOVER_PORT'], '6080')
        self.assertTrue(container['securityContext']['readOnlyRootFilesystem'])
        ingress = select(objects, 'Ingress', '-preview')
        self.assertEqual(ingress['spec']['rules'][0]['host'], '*.aidashusercontent.app')
        self.assertEqual(ingress['spec']['tls'][0]['secretName'], 'preview-tls')
        self.assertEqual(ingress['spec']['ingressClassName'], 'nginx')
        policy = next(value for value in objects if value['kind'] == 'NetworkPolicy'
                      and value['metadata']['name'] == 'fixture-preview-sandbox')
        self.assertEqual(policy['metadata']['namespace'], 'fixture-sandbox')
        self.assertEqual(policy['spec']['podSelector']['matchLabels'], {'aidash-sandbox': 'true'})
        # The Live preview port and the Agent Browser handover screen.
        self.assertEqual(policy['spec']['ingress'][0]['ports'],
                         [{'protocol': 'TCP', 'port': 3000}, {'protocol': 'TCP', 'port': 6080}])
        self.assertEqual(policy['spec']['ingress'][0]['from'][0]['podSelector']['matchLabels'],
                         {'app.kubernetes.io/instance': 'fixture',
                          'app.kubernetes.io/component': 'preview'})

    def test_a_live_preview_profile_names_its_pod_port_and_absolute_limit(self):
        execution = {'createNamespaces': True, 'sandboxImage': 'sandbox' + DIGEST,
                     'sandboxNamespace': 'fixture-sandbox', 'trustedNamespace': 'fixture-trusted',
                     'installerNamespace': 'fixture-installer',
                     'runtimeClass': {'create': True, 'name': 'fixture-runsc'},
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST}}
        values = {**self.with_runner_storage,
                  'preview': {'enabled': True, 'domain': 'aidashusercontent.app', 'inProcess': False,
                              'podPort': 3000, 'limits': {'idle_seconds': 600, 'absolute_seconds': 3600}},
                  'execution': execution}
        objects = render(self.aidash, values)
        profile = json.loads(self.mounted(objects, 'server', 'AIDASH_CAPABILITY_PROFILE'))
        self.assertEqual(profile['preview_port'], 3000)
        self.assertEqual(profile['preview_maximum_seconds'], 3600)
        # The gateway and the Pod exchange the same admitted port.
        env = {item['name']: item.get('value')
               for item in select(objects, 'Deployment', '-preview')['spec']['template']['spec']['containers'][0]['env']}
        self.assertEqual(env['AIDASH_PREVIEW_POD_PORT'], '3000')

    def test_in_process_preview_gateway_reaches_no_separate_workload(self):
        values = {**self.base, 'preview': {'enabled': True, 'domain': 'localhost', 'inProcess': True}}
        objects = render(self.aidash, values)
        service = select(objects, 'Service', '-preview')
        self.assertEqual(service['spec']['selector']['app.kubernetes.io/component'], 'server')
        self.assertFalse([value for value in objects if value['kind'] == 'Deployment'
                          and value['metadata']['name'] == 'fixture-preview'])
        server = select(objects, 'Deployment', '-server')
        env = {item['name']: item.get('value')
               for item in server['spec']['template']['spec']['containers'][0]['env']}
        self.assertEqual(env['AIDASH_PREVIEW_IN_PROCESS'], 'true')
        policy = next(value for value in objects if value['kind'] == 'NetworkPolicy'
                      and value['metadata']['name'] == 'fixture-preview-sandbox')
        self.assertEqual(policy['spec']['ingress'][0]['from'][0]['podSelector']['matchLabels']
                         ['app.kubernetes.io/component'], 'server')

    def test_bundled_inspection_isolates_inspector_egress_and_enrols_workload(self):
        values = dict(self.with_runner_storage, execution={
            'sandboxImage': 'sandbox' + DIGEST,
            'runner': {'enabled': True, 'existingSecret': 'runner', 'image': 'control' + DIGEST},
            'guard': {'enabled': True, 'image': 'control' + DIGEST},
            'inspection': {
                'enabled': True,
                'provider': 'bundled',
                'image': 'inspector' + DIGEST,
                'slots': 3,
                'reservedSlots': 1,
                'workspaceSize': '64Gi',
                'feeds': {'clamavMirror': 'http://mirror.internal/clamav'},
            },
        })
        objects = render(self.aidash, values)

        # 2 Deployments, 2 Services, 3 inspection NetworkPolicies, enrolment ServiceAccounts.
        inspector = select(objects, 'Deployment', '-inspector')
        feeds = select(objects, 'Deployment', '-inspection-feeds')
        inspector_svc = select(objects, 'Service', '-inspector')
        feeds_svc = select(objects, 'Service', '-inspection-feeds')
        self.assertEqual(inspector_svc['spec']['ports'][0]['port'], 8951)
        self.assertEqual(feeds_svc['spec']['ports'][0]['port'], 8952)

        # Inspector Pod carries aidash.run/metadata-server so the additive namespace
        # metadata-egress policy does NOT select it and widen its egress.
        insp_template = inspector['spec']['template']
        insp_labels = insp_template['metadata']['labels']
        self.assertIn('aidash.run/metadata-server', insp_labels)
        metadata_policy = select(objects, 'NetworkPolicy', '-metadata-egress')['spec']
        self.assertFalse(MetadataServerEgressTest.selects(metadata_policy['podSelector'], insp_labels))

        # Inspector runs under the Aidash gVisor RuntimeClass, non-root, read-only rootfs,
        # no service account token, 64Gi /work emptyDir, and enrols as workload `inspector`.
        insp_spec = insp_template['spec']
        self.assertEqual(insp_spec['runtimeClassName'], 'fixture-runsc')
        self.assertIs(insp_spec['hostNetwork'], False)
        self.assertIs(insp_spec['automountServiceAccountToken'], False)
        self.assertEqual(insp_spec['serviceAccountName'], 'fixture-inspector')
        insp_container = insp_spec['containers'][0]
        self.assertTrue(insp_container['securityContext']['readOnlyRootFilesystem'])
        self.assertFalse(insp_container['securityContext']['allowPrivilegeEscalation'])
        self.assertEqual(insp_container['args'], ['/opt/aidash/aidash-inspector', 'serve'])
        self.assertIn('--workload', insp_container['command'])
        self.assertIn('inspector', insp_container['command'])
        insp_env = {item['name']: item.get('value') for item in insp_container['env']}
        self.assertEqual(insp_env['AIDASH_FEEDS_URL'], 'http://fixture-inspection-feeds:8952')
        self.assertEqual(insp_env['GRYPE_DB_AUTO_UPDATE'], 'false')
        work_vol = next(v for v in insp_spec['volumes'] if v['name'] == 'work')
        self.assertEqual(work_vol['emptyDir']['sizeLimit'], '64Gi')

        # Inspector NetworkPolicies: ingress only from server on 8951; egress only to
        # feeds:8952, workload-issuer:8443, and DNS 53 (no ipBlock / metadata / internet).
        insp_in = select(objects, 'NetworkPolicy', '-inspector-ingress')['spec']
        self.assertEqual(insp_in['policyTypes'], ['Ingress'])
        self.assertEqual(insp_in['ingress'], [{
            'from': [{'podSelector': {'matchLabels': {
                'app.kubernetes.io/instance': 'fixture',
                'app.kubernetes.io/component': 'server',
            }}}],
            'ports': [{'protocol': 'TCP', 'port': 8951}],
        }])
        insp_out = select(objects, 'NetworkPolicy', '-inspector-egress')['spec']
        self.assertEqual(insp_out['policyTypes'], ['Egress'])
        for rule in insp_out['egress']:
            for peer in rule['to']:
                self.assertNotIn('ipBlock', peer)
        egress_ports = {p['port'] for r in insp_out['egress'] for p in r['ports']}
        self.assertEqual(egress_ports, {53, 8443, 8952})

        # Feeds Pod is covered by metadata-egress (blocks 169.254.169.254/252) and accepts
        # ingress on 8952 only from inspector Pods.
        feeds_labels = feeds['spec']['template']['metadata']['labels']
        self.assertNotIn('aidash.run/metadata-server', feeds_labels)
        self.assertTrue(MetadataServerEgressTest.selects(metadata_policy['podSelector'], feeds_labels))
        feeds_in = select(objects, 'NetworkPolicy', '-inspection-feeds-ingress')['spec']
        self.assertEqual(feeds_in['ingress'], [{
            'from': [{'podSelector': {'matchLabels': {'aidash.run/inspector': 'fixture'}}}],
            'ports': [{'protocol': 'TCP', 'port': 8952}],
        }])
        feeds_env = {item['name']: item.get('value')
                     for item in feeds['spec']['template']['spec']['containers'][0]['env']}
        self.assertEqual(feeds_env['AIDASH_CLAMAV_MIRROR'], 'http://mirror.internal/clamav')

        # Workload issuer enrols the inspector ServiceAccount as workload `inspector`.
        issuer = json.loads(select(objects, 'ConfigMap', '-workload-issuer')['data']['issuer.json'])
        self.assertEqual(
            issuer['authentication']['accounts']['system:serviceaccount:environment:fixture-inspector'],
            {'workload': 'inspector', 'cell': 'default'},
        )

        # Capability profile exposes inspection settings and server receives connect host.
        profile = json.loads(self.mounted(objects, 'server', 'AIDASH_CAPABILITY_PROFILE'))
        self.assertEqual(profile['inspection'], {
            'provider': 'bundled',
            'endpoint': 'https://inspector.default.workload.aidash.internal:8951',
            'reserved_slots': 1,
            'recheck_hours': 20,
            'dormant_days': 30,
            'retirement_grace_days': 7,
            'limits': {
                'registrations_per_month': 20,
                'bytes_per_month': 214748364800,
                'concurrent': 2,
            },
        })
        server_env = self.container_env(objects, '-aidash-server')
        self.assertEqual(server_env['AIDASH_INSPECTOR_CONNECT_HOST'], 'fixture-inspector')

    def test_http_inspection_provider_and_validation_guards(self):
        http_values = dict(self.with_runner_storage, execution={
            'inspection': {
                'enabled': True,
                'provider': 'http',
                'endpoint': 'https://scanner.example.com',
                'tokenSecret': 'scanner-token',
                'slots': 4,
                'reservedSlots': 1,
            },
        })
        objects = render(self.aidash, http_values)
        self.assertFalse(any(o['kind'] == 'Deployment' and o['metadata']['name'].endswith('-inspector') for o in objects))
        self.assertFalse(any(o['kind'] == 'Deployment' and o['metadata']['name'].endswith('-inspection-feeds') for o in objects))
        profile = json.loads(self.mounted(objects, 'server', 'AIDASH_CAPABILITY_PROFILE'))
        self.assertEqual(profile['inspection']['provider'], 'http')
        self.assertEqual(profile['inspection']['endpoint'], 'https://scanner.example.com')
        server_env_list = select(objects, 'Deployment', '-aidash-server')['spec']['template']['spec']['containers'][0]['env']
        token_env = next(e for e in server_env_list if e['name'] == 'AIDASH_INSPECTION_TOKEN')
        self.assertEqual(token_env['valueFrom']['secretKeyRef'], {
            'name': 'scanner-token',
            'key': 'AIDASH_INSPECTION_TOKEN',
        })

        # Unpinned bundled image, reservedSlots >= slots, and non-https HTTP endpoint are refused.
        for bad in (
            {'enabled': True, 'provider': 'bundled', 'image': 'aidash-inspector:latest'},
            {'enabled': True, 'provider': 'bundled', 'image': 'inspector' + DIGEST, 'slots': 2, 'reservedSlots': 2},
            {'enabled': True, 'provider': 'http', 'endpoint': 'http://insecure.example.com'},
        ):
            with self.subTest(bad=bad), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.with_runner_storage, execution={'inspection': bad}))

class MetadataServerEgressTest(unittest.TestCase):
    """The GKE metadata server (169.254.169.254) is reachable only from server and worker."""
    # The metadata server and the address gke-metadata-server DNATs it to (169.254.169.252:988):
    # Dataplane V2 enforces policy before the DNAT, Calico after it, so both must be blocked.
    metadata = tuple(ipaddress.ip_address(address) for address in ('169.254.169.254', '169.254.169.252'))
    workloads = ('-aidash-server', '-aidash-worker', '-frontend', '-execution-runner', '-installer', '-guard',
                 '-environment-nats', '-environment-edge')
    allowlist = frozenset({'server', 'worker'})
    label = 'aidash.run/metadata-server'
    aidash = ChartsTest.aidash
    environment = ChartsTest.environment

    @staticmethod
    def pod_templates(objects, namespace='environment'):
        """Yields (kind, name, namespace, pod template) for every workload that creates Pods."""
        for value in objects:
            spec = value.get('spec', {})
            if value['kind'] in ('Deployment', 'StatefulSet', 'DaemonSet', 'Job', 'ReplicaSet'):
                template = spec['template']
            elif value['kind'] == 'CronJob':
                template = spec['jobTemplate']['spec']['template']
            elif value['kind'] == 'Pod':
                template = value
            else:
                continue
            yield value['kind'], value['metadata']['name'], value['metadata'].get('namespace', namespace), template

    @staticmethod
    def selects(selector, labels):
        """Kubernetes label selector semantics, including that NotIn/DoesNotExist match absent keys."""
        if any(labels.get(key) != value for key, value in selector.get('matchLabels', {}).items()):
            return False
        for expression in selector.get('matchExpressions', []):
            key, operator, values = expression['key'], expression['operator'], expression.get('values', [])
            present = key in labels
            if not {'In': present and labels[key] in values, 'NotIn': not present or labels[key] not in values,
                    'Exists': present, 'DoesNotExist': not present}[operator]:
                return False
        return True

    def everything(self):
        digest = '@sha256:' + 'b' * 64
        execution = {'createNamespaces': True, 'sandboxImage': 'sandbox' + digest, 'runtimeClass': {'create': True},
                     'runner': {'enabled': True, 'existingSecret': 'runner', 'image': 'runner' + digest},
                     'guard': {'enabled': True, 'image': 'guard' + digest},
                     'installer': {'enabled': True, 'image': 'installer' + digest}}
        application = render(self.aidash, dict(ChartsTest.with_runner_storage, execution=execution,
                                               memoryRecovery={'backend': 's3', 'bucket': 'fixture-ledger'},
                                               environment={'nodeSelector': {'pool': 'execution'}}))
        dependencies = render(self.environment, ChartsTest.env_base)
        return application, dependencies

    def test_policy_selects_every_workload_except_server_and_worker(self):
        application, dependencies = self.everything()
        objects = application + dependencies
        policies = [(value['metadata'].get('namespace', 'environment'), value['spec'])
                    for value in objects if value['kind'] == 'NetworkPolicy' and 'metadata-egress' in value['metadata']['name']]
        # One in the release namespace per chart, plus the guard and installer namespaces.
        self.assertEqual(sorted(namespace for namespace, _ in policies),
                         ['environment', 'environment', 'fixture-guard', 'fixture-installer'])
        seen = set()
        for kind, name, namespace, template in self.pod_templates(objects):
            labels = template['metadata'].get('labels', {})
            covered = any(policy_namespace == namespace and self.selects(spec['podSelector'], labels)
                          for policy_namespace, spec in policies)
            # The allowlist is named by workload, not read back from the labels under test.
            allowed = kind == 'Deployment' and re.search(r'-aidash-(server|worker)$', name) is not None
            allowed |= kind == "Job" and "-migrate-" in name
            with self.subTest(workload=f'{kind}/{name}'):
                self.assertEqual(covered, not allowed)
            seen.add((kind, name))
        # Every Pod kind of both charts took part: the check cannot pass vacuously.
        for expected in self.workloads:
            self.assertTrue(any(name.endswith(expected) for _, name in seen), expected)
        self.assertEqual({name.rsplit('-aidash-', 1)[1] for _, name in seen if name.endswith(('-aidash-server', '-aidash-worker'))},
                         self.allowlist)

    def test_policy_denies_only_the_metadata_server_and_nothing_else_grants_egress(self):
        application, dependencies = self.everything()
        for value in application + dependencies:
            if value['kind'] != 'NetworkPolicy':
                continue
            spec = value['spec']
            if 'metadata-egress' not in value['metadata']['name']:
                # Egress rules are additive: any other policy allowing egress would re-open the address.
                self.assertNotIn('Egress', spec['policyTypes'], value['metadata']['name'])
                continue
            self.assertEqual(spec['policyTypes'], ['Egress'])
            reachable = set()
            for rule in spec['egress']:
                self.assertTrue(rule.get('to'), 'a rule without "to" allows every destination')
                for peer in rule['to']:
                    if 'ipBlock' not in peer:
                        # Pod selectors only name in-cluster Pods, never the metadata server.
                        self.assertEqual(peer, {'namespaceSelector': {}})
                        continue
                    block = peer['ipBlock']
                    excepted = [ipaddress.ip_network(cidr) for cidr in block.get('except', [])]
                    reachable |= {str(address) for address in self.metadata
                                  if address in ipaddress.ip_network(block['cidr']) and not any(address in n for n in excepted)}
            self.assertEqual(reachable, set(), value['metadata']['name'])

    def test_both_charts_render_the_same_policy_spec(self):
        application, dependencies = self.everything()
        specs = [next(value['spec'] for value in objects if value['kind'] == 'NetworkPolicy'
                      and value['metadata']['name'].endswith('-metadata-egress') and 'namespace' not in value['metadata'])
                 for objects in (application, dependencies)]
        # The two charts keep separate copies of the template so each installs on its own.
        self.assertEqual(specs[0], specs[1])

    def test_server_and_worker_keep_the_allowlist_label_without_the_policy(self):
        objects = render(self.aidash, dict(ChartsTest.base, metadataServerEgress={'enabled': False}))
        self.assertEqual([value for value in objects if value['kind'] == 'NetworkPolicy'], [])
        for role in ('server', 'worker'):
            labels = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['metadata']['labels']
            self.assertEqual(labels[self.label], 'allowed')
        environment = render(self.environment, {
            'metadataServerEgress': {'enabled': False}, **ChartsTest.env_base})
        self.assertFalse(any('metadata-egress' in value['metadata']['name'] for value in environment))

    def test_no_aidash_pod_uses_the_host_network(self):
        application, dependencies = self.everything()
        seen = []
        for kind, name, _, template in self.pod_templates(application + dependencies):
            with self.subTest(workload=f'{kind}/{name}'):
                # Explicit false: a Pod on the node's network namespace bypasses every NetworkPolicy
                # and the Workload Identity metadata server, receiving the node's identity.
                self.assertIs(template['spec'].get('hostNetwork'), False)
            seen.append(name)
        # Every workload of both charts was checked: the loop cannot pass vacuously.
        for expected in self.workloads:
            self.assertTrue(any(name.endswith(expected) for name in seen), expected)

    def test_selector_semantics_match_kubernetes(self):
        selector = {'matchExpressions': [{'key': self.label, 'operator': 'DoesNotExist'}]}
        self.assertTrue(self.selects(selector, {}))
        self.assertTrue(self.selects(selector, {'app.kubernetes.io/component': 'edge'}))
        self.assertFalse(self.selects(selector, {self.label: 'allowed'}))
        self.assertFalse(self.selects(selector, {self.label: ''}))



class ClusterAcceptanceTests(unittest.TestCase):
    def test_the_chart_still_has_what_the_run_on_kubernetes_changes_and_waits_for(self):
        """The run itself is manual (scripts/test-cluster.sh)."""
        import cluster_acceptance
        import cluster_workload_certificates

        manifests = cluster_workload_certificates.render(
            cluster_acceptance.RELEASE, 'acceptance', 'uid', 'aidash:test', 'postgres:test', cluster_acceptance.DATABASE,
            cluster_acceptance.values('aidash-frontend:test'))
        names = {f"{obj['kind']}/{obj['metadata']['name']}".lower() for obj in manifests}
        self.assertLessEqual({cluster_acceptance.SERVER, cluster_acceptance.WORKER, 'job/ops-migrate-1', 'statefulset/ops-postgres',
                              'deployment/ops-frontend', 'service/ops-aidash', 'scaledobject/ops-aidash-worker'}, names)
        shared = [obj['metadata']['name'] for obj in manifests
                  if 'blobs' in json.dumps(cluster_acceptance.with_fixtures(obj, 4100))]
        self.assertEqual(sorted(shared), ['ops-aidash-server', 'ops-aidash-worker'])


if __name__ == '__main__':
    unittest.main()
