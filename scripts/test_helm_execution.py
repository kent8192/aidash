"""Chart contract tests for scheduling, privileges and retained single writers."""
import hashlib
import importlib.util
import ipaddress
import json
import os
import re
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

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
    def test_roles_are_prepared_over_a_private_socket_before_first_retained_start(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'PG_VERSION').write_text('17')
            official = root / 'docker-entrypoint.sh'
            official.write_text("""#!/usr/bin/env bash
docker_temp_server_start() { echo private-start >> "$PGDATA/log"; }
docker_temp_server_stop() { echo private-stop >> "$PGDATA/log"; }
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then echo serve >> "$PGDATA/log"; fi
""")
            official.chmod(0o755)
            role_script = ROOT / 'deploy/postgres/init-roles.sh'
            entrypoint = (ROOT / 'deploy/postgres/entrypoint.sh').read_text().replace(
                '/usr/local/bin/docker-entrypoint.sh', str(official)
            ).replace('/docker-entrypoint-initdb.d/02-roles.sh', str(role_script))
            psql = root / 'psql'
            psql.write_text("""#!/usr/bin/env bash
case "$*" in
  *--set=application_db=*) echo aidash_a ;;
  *workload-roles.sql*) echo roles >> "$PGDATA/log" ;;
esac
""")
            psql.chmod(0o755)
            env = {**os.environ, 'PGDATA': tmp, 'POSTGRES_DB': 'aidash_a',
                   'POSTGRES_USER': 'aidash', 'PATH': f"{tmp}:{os.environ['PATH']}"}
            for _ in range(2):
                subprocess.run(['bash', '-c', entrypoint, 'entrypoint', 'postgres'], env=env, check=True)
            self.assertEqual((root / 'log').read_text().splitlines(),
                             ['private-start', 'roles', 'private-stop', 'serve', 'serve'])


class ChartsTest(unittest.TestCase):
    aidash = 'deploy/helm/aidash'
    environment = 'enterprise/infra/gcp/helm/environment'
    # The Runner requires the application's capability object claim.
    base = {'deployment': {'id': 'aidash://fixture'}, 'existingSecret': 'fixture',
            'capabilities': {'storage': {'existingClaim': 'objects'}}}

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
        # 1 GiB with 25% headroom and 98 MiB shared buffers supports 67
        # connections. Jobs, superusers and one Preview replica reserve 31.
        database = {'postgresMemoryLimit': '1Gi', 'sharedBuffersMiB': 98}
        preview = {'enabled': True, 'inProcess': False, 'domain': 'preview.fixture.example'}
        values = dict(self.base, server={'replicas': 2}, database=database, preview=preview)
        self.assertEqual(self.database_budgets(values), [12, 12])
        self.assertEqual(self.database_budgets(dict(values, preview=dict(preview, inProcess=True))),
                         [14, 14])
        with self.assertRaises(subprocess.CalledProcessError):
            self.database_budgets(dict(values, database=dict(database, sharedBuffersMiB=108)))

    def test_database_budget_reserves_the_rolling_update_surge(self):
        # Without a shared claim both Deployments roll with maxSurge: 1, so two
        # server, one worker and one surge Pod each share the connections.
        values = {'deployment': {'id': 'aidash://fixture'}, 'existingSecret': 'fixture',
                  'server': {'replicas': 2}}
        rolling = self.database_budgets(values)
        recreated = self.database_budgets(dict(values, capabilities=self.base['capabilities']))
        # The default 565 available connections split five ways, then three ways.
        self.assertEqual((rolling, recreated), ([113, 113], [188, 188]))

    def test_database_sizing_agrees_across_application_and_environment_charts(self):
        values = {'postgres': POSTGRES,
                  'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
                  'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                               'collectorImage': 'collector' + DIGEST}}
        for memory, shared in ((None, None), ('5G', 128)):
            with self.subTest(memory=memory):
                environment = values
                application = dict(self.base, server={'replicas': 0})
                if memory is not None:
                    environment = dict(values, postgres=dict(POSTGRES, sharedBuffersMiB=shared,
                                                              resources={'limits': {'memory': memory}}))
                    application['database'] = {'postgresMemoryLimit': memory, 'sharedBuffersMiB': shared}
                objects = render(self.environment, environment)
                postgres = select(objects, 'StatefulSet', '-postgres')
                args = postgres['spec']['template']['spec']['containers'][0]['args']
                max_connections = int(next(arg.split('=')[1] for arg in args
                                           if arg.startswith('max_connections=')))
                # With only one worker and both gateways disabled, the rendered
                # budget plus the jobs and superuser reserves is max_connections.
                self.assertEqual(self.database_budgets(application)[1] + 23, max_connections)

    def test_protected_memory_schedules_backup_and_independent_prune(self):
        gcip = {'dashboard': {'gcip': {'project_id': 'fixture', 'web_api_key': 'public',
                                      'public_origin': 'https://fixture.aidash.run', 'tenant_bindings': {}}}}
        values = {**self.base, 'deployment': {'id': 'aidash://fixture', 'endpoint': 'https://fixture.aidash.run'},
                  'gcip': {'settings': gcip}, 'image': {'repository': 'aidash', 'digest': 'sha256:' + 'a' * 64},
                  'memoryRecovery': {'existingClaim': 'memory', 'directory': '/var/lib/aidash/memory-recovery/home',
                                     'subPath': 'home', 'protection': {
                                         'required': True, 'historyBucket': 'fixture-history',
                                         'archiveBucket': 'fixture-archives', 'existingSecret': 'maintenance',
                                         'backupServiceAccount': {'annotations': {'iam.gke.io/gcp-service-account': 'backup@fixture.iam.gserviceaccount.com'}},
                                         'pruneServiceAccount': {'annotations': {'iam.gke.io/gcp-service-account': 'prune@fixture.iam.gserviceaccount.com'}}}}}
        objects = render(self.aidash, values)
        jobs = {value['metadata']['name']: value for value in objects if value['kind'] == 'CronJob'}
        self.assertEqual(sorted(jobs), ['fixture-aidash-memory-backup', 'fixture-aidash-memory-prune'])
        for name, action, schedule in [('backup', 'backup-all', '0 */6 * * *'), ('prune', 'prune-remote', '*/15 * * * *')]:
            job = jobs['fixture-aidash-memory-' + name]
            self.assertEqual(job['spec']['schedule'], schedule)
            self.assertTrue(job['spec']['suspend'], 'initialization must finish before maintenance is scheduled')
            self.assertEqual(job['spec']['concurrencyPolicy'], 'Forbid')
            pod = job['spec']['jobTemplate']['spec']['template']['spec']
            container = pod['containers'][0]
            self.assertIn(action, container['args'])
            self.assertEqual(container['image'], 'aidash@sha256:' + 'a' * 64)
            self.assertNotIn('envFrom', container)
            self.assertIn('aidash_memory_recovery@', next(e['value'] for e in container['env'] if e['name'] == 'DATABASE_URL'))
            env = {item['name']: item.get('value') for item in container['env']}
            self.assertEqual(env['AIDASH_DEPLOYMENT_ID'], 'aidash://fixture')
            self.assertEqual(env['AIDASH_ENDPOINT'], 'https://fixture.aidash.run')
            self.assertEqual(env['AIDASH_GCIP_SETTINGS'], '/etc/aidash/gcip/settings.json')
            mount = next(item for item in container['volumeMounts'] if item['name'] == 'gcip')
            self.assertTrue(mount['readOnly'])
            self.assertEqual(next(item for item in pod['volumes'] if item['name'] == 'gcip')['configMap']['name'], 'fixture-aidash-gcip')
            self.assertEqual(pod['securityContext']['runAsUser'], 10001)
            self.assertTrue(container['securityContext']['readOnlyRootFilesystem'])
            mounted = [volume for volume in pod['volumes'] if 'persistentVolumeClaim' in volume]
            if name == 'backup':
                self.assertEqual(mounted, [{'name': 'memory-recovery', 'persistentVolumeClaim': {'claimName': 'memory'}}])
                self.assertIn('podAffinity', pod['affinity'])
            else:
                self.assertEqual(mounted, [], 'pruning must run after total ledger disk loss')
        for role in ('server', 'worker'):
            container = select(objects, 'Deployment', '-aidash-' + role)['spec']['template']['spec']['containers'][0]
            env = {item['name']: item.get('value') for item in container['env']}
            self.assertEqual(env['AIDASH_MEMORY_RECOVERY_REQUIRED'], 'true')
            self.assertEqual(env['AIDASH_MEMORY_RECOVERY_HISTORY_BUCKET'], 'fixture-history')

    def test_protected_memory_rejects_incomplete_storage_configuration(self):
        command = ['helm', 'template', 'fixture', str(ROOT / self.aidash), '-f', '-']
        values = {**self.base, 'memoryRecovery': {'protection': {'required': True}}}
        result = subprocess.run(command, input=json.dumps(values), text=True, capture_output=True)
        self.assertNotEqual(result.returncode, 0, 'a required protected Home cannot silently render a local-only profile')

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
            values['providerCredentials']['settings']['store'] = store
            with self.subTest(store=store), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, values)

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

    def test_shared_rwo_claims_co_locate_roles_and_avoid_update_surge(self):
        affinity = {'nodeAffinity': {'preferredDuringSchedulingIgnoredDuringExecution': []}}
        ledger = dict(self.base, capabilities={'storage': {'existingClaim': ''}}, memoryRecovery={'existingClaim': 'ledger'})
        objects_only = dict(self.base)
        for values, mounts in ((ledger, {'memory-recovery': ('ledger', '/var/lib/aidash/memory-recovery')}),
                               (objects_only, {'capabilities': ('objects', '/var/lib/aidash/capabilities')})):
            objects = render(self.aidash, dict(values, affinity=affinity))
            for role in ('server', 'worker'):
                deployment = select(objects, 'Deployment', '-aidash-' + role)
                self.assertEqual(deployment['spec']['strategy'], {'type': 'Recreate'})
                pod = deployment['spec']['template']
                term = pod['spec']['affinity']['podAffinity']['requiredDuringSchedulingIgnoredDuringExecution'][0]
                self.assertEqual(term['topologyKey'], 'kubernetes.io/hostname')
                for key, value in term['labelSelector']['matchLabels'].items():
                    self.assertEqual(pod['metadata']['labels'][key], value)
                self.assertIn('nodeAffinity', pod['spec']['affinity'])
                self.assertEqual(pod['spec']['securityContext']['fsGroup'], 10001)
                claims = {volume['name']: volume['persistentVolumeClaim']['claimName'] for volume in pod['spec']['volumes']
                          if 'persistentVolumeClaim' in volume}
                paths = {mount['name']: mount['mountPath'] for mount in pod['spec']['containers'][0]['volumeMounts']}
                self.assertEqual({name: (claims[name], paths[name]) for name in claims}, mounts)
        # Without a shared claim the roles roll independently.
        unshared = render(self.aidash, dict(self.base, capabilities={'storage': {'existingClaim': ''}}))
        self.assertEqual(select(unshared, 'Deployment', '-aidash-server')['spec']['strategy']['type'], 'RollingUpdate')

    @staticmethod
    def container_env(objects, suffix):
        container = select(objects, 'Deployment', suffix)['spec']['template']['spec']['containers'][0]
        return {item['name']: item.get('value') for item in container['env']}

    def test_no_metrics_listener_anywhere(self):
        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950}}
        scaled = dict(self.base, execution=execution, otelCollector={'enabled': True},
                      worker={'autoscaling': {'enabled': True}}, executionAlerts={'enabled': True})
        for values in (dict(self.base, execution=execution), scaled):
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
        values = dict(self.base, execution=execution, otelCollector={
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
        # Default render leaves the worker HPA disabled and the worker without a metrics listener.
        defaults = render(self.aidash, self.base, 'app')
        self.assertFalse(any(value['kind'] == 'HorizontalPodAutoscaler' for value in defaults))
        worker_default = select(defaults, 'Deployment', '-aidash-worker')
        self.assertEqual(worker_default['spec']['replicas'], 1)
        self.assertNotIn('OTEL_METRIC_EXPORT_INTERVAL', self.container_env(defaults, '-aidash-worker'))

        # Enabling worker.autoscaling needs a Prometheus path to the gauge: the Collector's exporter, or an acknowledged external pipeline.
        for refused in ({}, {'otelCollector': {'enabled': True, 'exporters': {'prometheus': {'enabled': False}}}}):
            with self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, worker={'autoscaling': {'enabled': True}}, **refused), 'app')
        external = render(self.aidash, dict(self.base, telemetry={'otlpEndpoint': 'http://otel:4318'}, worker={'autoscaling': {
            'enabled': True, 'metricsPipelineManagedExternally': True}}), 'app')
        self.assertEqual(self.container_env(external, '-aidash-worker')['OTEL_METRIC_EXPORT_INTERVAL'], '15000')

        # Enabling worker.autoscaling omits worker spec.replicas, reserves DB budget, and renders HPA.
        unshared_base = dict(self.base, capabilities={'storage': {'existingClaim': ''}})
        scaled = render(self.aidash, dict(unshared_base, otelCollector={'enabled': True}, worker={'autoscaling': {
            'enabled': True, 'minReplicas': 2, 'maxReplicas': 6, 'targetRunnableItemsPerPod': 5}}), 'app')
        worker_scaled = select(scaled, 'Deployment', '-aidash-worker')
        self.assertNotIn('replicas', worker_scaled['spec'])
        self.assertEqual(select(scaled, 'Deployment', '-aidash-server')['spec']['replicas'], 1)
        scaled_pod = worker_scaled['spec']['template']
        scaled_env = {item['name']: item.get('value') for item in scaled_pod['spec']['containers'][0]['env']}
        self.assertEqual(scaled_env['OTEL_METRIC_EXPORT_INTERVAL'], '15000')
        self.assertEqual(scaled_env['AIDASH_DATABASE_CONNECTION_REPLICAS'], '7')

        hpa = select(scaled, 'HorizontalPodAutoscaler', '-aidash-worker')
        self.assertEqual(hpa['apiVersion'], 'autoscaling/v2')
        self.assertEqual(hpa['spec']['scaleTargetRef'], {
            'apiVersion': 'apps/v1', 'kind': 'Deployment', 'name': 'app-aidash-worker'})
        self.assertEqual(hpa['spec']['minReplicas'], 2)
        self.assertEqual(hpa['spec']['maxReplicas'], 6)
        self.assertEqual(hpa['spec']['metrics'], [{
            'type': 'Pods',
            'pods': {
                'metric': {'name': 'aidash_work_queue_runnable_items'},
                'target': {'type': 'AverageValue', 'averageValue': '5'},
            },
        }])

        # With memoryRecovery.existingClaim, worker Pods stay co-located on one Node while autoscaling.
        colocated = render(self.aidash, dict(unshared_base, otelCollector={'enabled': True},
                                             memoryRecovery={'existingClaim': 'memory-recovery'},
                                             worker={'autoscaling': {'enabled': True}}), 'app')
        colocated_worker = select(colocated, 'Deployment', '-aidash-worker')
        self.assertNotIn('replicas', colocated_worker['spec'])
        self.assertEqual(colocated_worker['spec']['strategy'], {'type': 'Recreate'})
        self.assertEqual(colocated_worker['spec']['template']['spec']['affinity']['podAffinity']
                         ['requiredDuringSchedulingIgnoredDuringExecution'][0]['topologyKey'],
                         'kubernetes.io/hostname')

        for invalid in (
            {'worker': {'autoscaling': {'enabled': True, 'minReplicas': 4, 'maxReplicas': 2}}},
            {'worker': {'autoscaling': {'enabled': True, 'minReplicas': 0}}},
            {'worker': {'autoscaling': {'enabled': True, 'targetRunnableItemsPerPod': 0}}},
            {'worker': {'autoscaling': {'enabled': True, 'extra': True}}},
            {'worker': {'metrics': {'enabled': True, 'port': 9090}}},
        ):
            with self.subTest(invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, otelCollector={'enabled': True}, **invalid), 'app')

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
        # A Task Layer checkpoint of 1.81 GB does not fit the 64Mi /tmp (#2101).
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
        for kind, worker, path, size, budget, request, limit in (
            ('Deployment', {}, '/var/lib/aidash/spool', '2Gi', 2 * 1024**3, '5Gi', '5Gi'),
            ('Deployment', {'spool': {'sizeLimit': '768Mi'}}, '/var/lib/aidash/spool',
             '768Mi', 768 * 1024**2, '5Gi', '5Gi'),
            ('StatefulSet', custom, '/data/inference', '768Mi', 700000000, '1Gi', '1536Mi'),
        ):
            with self.subTest(kind=kind, worker=worker):
                objects = render(self.aidash, dict(self.base, workloadKind=kind, worker=worker))
                pod = select(objects, kind, '-aidash-worker')['spec']['template']['spec']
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
            {'spool': {'path': '/var/lib/aidash/capabilities/objects'}},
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
                         ['app-aidash-server', 'app-aidash-worker', 'app-backend', 'app-nats', 'app-postgres', 'app-workload-issuer'])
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

        values = {'postgres': POSTGRES,
                  'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
                  'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                               'collectorImage': 'collector' + DIGEST}}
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
        self.assertIn('aidash migrate && aidash activation-provision', jobs[0]['spec']['template']['spec']['containers'][0]['args'])
        for role in ('postgres', 'nats'):
            dependency = select(objects, 'StatefulSet', '-' + role)['spec']
            self.assertEqual(dependency['replicas'], 1)
            self.assertTrue(dependency['volumeClaimTemplates'])
            self.assertEqual(dependency['template']['spec']['serviceAccountName'], 'fixture-' + role)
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
        values = dict(self.base, execution=execution)
        objects = render(self.aidash, values, 'app', namespace='aidash-pr-1')
        runner_profile = json.loads(select(objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertEqual(runner_profile['runner']['uncertain_retention_seconds'], 23)
        runner_container = select(objects, 'Deployment', '-execution-runner')['spec']['template']['spec']['containers'][0]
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
            # Capability objects live in a child of the retained claim: the store
            # chmods its directory, which a root-owned volume root would refuse.
            mounts = {item['mountPath']: item['name'] for item in container['volumeMounts']}
            self.assertEqual(os.path.dirname(profile['storage']), '/var/lib/aidash/capabilities')
            self.assertEqual(mounts[os.path.dirname(profile['storage'])], 'capabilities')
        self.assertEqual(profiles[0], profiles[1])
        profile = profiles[0]
        # Exactly the Rust `Profile` fields (deny_unknown_fields): no Runner-only host_tasks.
        self.assertEqual(set(profile), {'admission', 'storage', 'cpu', 'memory_bytes', 'processes', 'working_bytes',
                                        'temporary_bytes', 'output_bytes', 'maximum_seconds', 'background_maximum_seconds',
                                        'idle_seconds', 'operation_seconds', 'runner'})
        self.assertIs(profile['admission'], True)
        for key in set(profile) & set(runner_profile) - {'runner'}:
            self.assertEqual(profile[key], runner_profile[key], key)
        self.assertEqual(profile['runner'], {
            'endpoint': 'https://runner.default.workload.aidash.internal:8949',
            'image': runner_profile['runner']['image'],
            'runtime_class': select(objects, 'RuntimeClass', '')['metadata']['name'],
            'namespace': select(objects, 'Namespace', '-sandbox')['metadata']['name']})
        # The operation limit never exceeds the maximum time limit.
        short = render(self.aidash, dict(values, execution=dict(execution, limits={'maximum_seconds': 30})))
        profile = json.loads(self.mounted(short, 'server', 'AIDASH_CAPABILITY_PROFILE'))
        self.assertEqual((profile['operation_seconds'], profile['maximum_seconds']), (30, 30))
        # Admission without a retained object store would write to a read-only root.
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(values, capabilities={'storage': {'existingClaim': ''}}))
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
        values = dict(self.base, execution=execution)
        objects = render(self.aidash, values, 'app', namespace='tenant-app')
        service = select(objects, 'Service', '-egress')['spec']
        self.assertEqual((service['type'], service['clusterIP']), ('ClusterIP', '10.96.0.90'))
        self.assertEqual(service['ports'], [{'name': 'egress', 'port': 8950, 'targetPort': 8950}])
        profiles = [json.loads(self.mounted(objects, role, 'AIDASH_CAPABILITY_PROFILE'))['egress']
                    for role in ('server', 'worker')]
        gateway = select(objects, 'Deployment', '-egress')['spec']
        self.assertEqual(gateway['selector']['matchLabels'], service['selector'])
        self.assertEqual(gateway['template']['spec']['containers'][0]['args'], ['aidash', 'egress-gateway'])
        # It signs App API tokens as the server does, and gets no other key of that Secret.
        self.assertIn({'name': 'AIDASH_APP_API_TOKEN_KEY', 'valueFrom': {'secretKeyRef': {
            'name': self.base['existingSecret'], 'key': 'AIDASH_APP_API_TOKEN_KEY', 'optional': True}}},
            gateway['template']['spec']['containers'][0]['env'])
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
        # Ten replicas in each of two groups reserve eighty connections apiece.
        work = select(custom, 'Deployment', '-aidash-worker')
        env = work['spec']['template']['spec']['containers'][0]['env']
        self.assertIn({'name': 'AIDASH_DATABASE_CONNECTION_BUDGET', 'value': '202'}, env)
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

    def test_app_pods_answer_only_the_preview_gateway_and_reach_only_the_egress_gateway(self):
        execution = {'sandboxImage': 'sandbox' + DIGEST, 'sandboxNamespace': 'fixture-sandbox',
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST,
                                'appPods': {'image': 'apps' + DIGEST}},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950},
                     'pods': {'enabled': True, 'helperImage': 'control' + DIGEST, 'storageClassName': 'bounded'}}
        def named(objects, name):
            return [value for value in objects if value['kind'] == 'NetworkPolicy'
                    and value['metadata']['name'] == name]
        token_key = {'name': 'AIDASH_APP_API_TOKEN_KEY', 'valueFrom': {'secretKeyRef': {
            'name': 'fixture', 'key': 'AIDASH_APP_API_TOKEN_KEY', 'optional': True}}}
        for in_process, component in ((False, 'preview'), (True, 'server')):
            with self.subTest(in_process=in_process):
                preview = {'enabled': True, 'domain': 'aidashusercontent.app', 'inProcess': in_process}
                objects = render(self.aidash, dict(self.base, execution=execution, preview=preview))
                data = select(objects, 'ConfigMap', '-execution-profile')['data']
                self.assertEqual(json.loads(data['profile.json'])['runner']['app_pods'], {'image': 'apps' + DIGEST})
                self.assertEqual(json.loads(data['execution-pods.json'])['proxy_endpoint'], 'http://10.96.0.90:8950')
                (policy,) = named(objects, 'fixture-app-pods')
                self.assertEqual(policy['metadata']['namespace'], 'fixture-sandbox')
                def peer(role):
                    return {
                        'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'environment'}},
                        'podSelector': {'matchLabels': {'app.kubernetes.io/instance': 'fixture',
                                                        'app.kubernetes.io/component': role}}}
                self.assertEqual(policy['spec'], {
                    'podSelector': {'matchLabels': {'aidash-app-pod': 'true'}},
                    'policyTypes': ['Ingress', 'Egress'],
                    'ingress': [{'from': [peer(component)], 'ports': [{'protocol': 'TCP', 'port': 8080}]}],
                    'egress': [{'to': [peer('egress')], 'ports': [{'protocol': 'TCP', 'port': 8950}]}]})
                # The policy of Live previews opens other ports, so it leaves App Pods out.
                (live,) = named(objects, 'fixture-preview-sandbox')
                self.assertIn({'key': 'aidash-app-pod', 'operator': 'DoesNotExist'},
                              live['spec']['podSelector']['matchExpressions'])
                (runner,) = named(objects, 'fixture-execution-runner')
                callers = runner['spec']['ingress'][0]['from'][0]['podSelector']['matchExpressions'][0]['values']
                self.assertEqual('preview' in callers, not in_process)
                # A gateway gets the key of App API tokens and no other entry of the Secret.
                for name in ['fixture-egress'] + ([] if in_process else ['fixture-preview']):
                    (gateway,) = [value for value in objects if value['kind'] == 'Deployment'
                                  and value['metadata']['name'] == name]
                    (container,) = gateway['spec']['template']['spec']['containers']
                    self.assertIn(token_key, container['env'], name)
                    self.assertNotIn('envFrom', container)
        plain = dict(execution, runner={key: value for key, value in execution['runner'].items() if key != 'appPods'})
        objects = render(self.aidash, dict(self.base, execution=plain))
        self.assertNotIn('app_pods', json.loads(select(objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])['runner'])
        self.assertEqual(named(objects, 'fixture-app-pods'), [])
        for bad in (dict(execution, runner=dict(execution['runner'], appPods={'image': 'apps:latest'})),
                    dict(execution, egress={'enabled': False})):
            with self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, execution=bad))

    def test_external_agent_jobs_wires_gateway_from_egress_or_explicit_overrides(self):
        acp = {'enabled': True, 'image': 'acp' + DIGEST, 'storageClassName': 'csi-rwop',
               'proxyIP': '192.0.2.20', 'proxyPort': 3128}
        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST,
                                'externalAgentJobs': acp},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90', 'port': 8950,
                                'ipGroups': {'dedicated': {'clusterIP': '10.96.0.91', 'tenants': ['acme']}}}}
        objects = render(self.aidash, dict(self.base, execution=execution), 'app', namespace='tenant-app')
        runner_profile = json.loads(select(objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertEqual(runner_profile['runner']['external_agent_jobs'], {
            'image': 'acp' + DIGEST,
            'storage_class': 'csi-rwop',
            'proxy_ip': '192.0.2.20',
            'proxy_port': 3128,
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

        explicit = dict(execution, egress={'enabled': False},
                        runner={**execution['runner'], 'externalAgentJobs': {
                            **acp, 'gatewayIP': '10.96.0.95', 'gatewayPort': 9000,
                            'gatewayOrigin': 'http://10.96.0.95:9000',
                        }})
        explicit_objects = render(self.aidash, dict(self.base, execution=explicit), 'app', namespace='tenant-app')
        explicit_profile = json.loads(select(explicit_objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertEqual(explicit_profile['runner']['external_agent_jobs']['gateway_ip'], '10.96.0.95')
        self.assertEqual(explicit_profile['runner']['external_agent_jobs']['gateway_port'], 9000)
        self.assertEqual(explicit_profile['runner']['external_agent_jobs']['gateway_origin'], 'http://10.96.0.95:9000')

        plain = dict(execution, egress={'enabled': False})
        plain_objects = render(self.aidash, dict(self.base, execution=plain), 'app', namespace='tenant-app')
        plain_profile = json.loads(select(plain_objects, 'ConfigMap', '-execution-profile')['data']['profile.json'])
        self.assertNotIn('gateway_ip', plain_profile['runner']['external_agent_jobs'])

    def test_external_agent_snapshots_are_opt_in_and_can_read_their_storage_class(self):
        acp = {'enabled': True, 'image': 'acp' + DIGEST, 'storageClassName': 'csi-rwop',
               'proxyIP': '192.0.2.20', 'proxyPort': 3128}

        def objects(settings):
            execution = {'sandboxImage': 'sandbox' + DIGEST,
                         'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST,
                                    'externalAgentJobs': settings},
                         'guard': {'enabled': True, 'image': 'control' + DIGEST}}
            return render(self.aidash, dict(self.base, execution=execution), 'app', namespace='tenant-app')

        def profile(rendered):
            return json.loads(select(rendered, 'ConfigMap', '-execution-profile')['data']['profile.json'])

        plain = objects(acp)
        self.assertNotIn('snapshot_strategy', profile(plain)['runner']['external_agent_jobs'])
        self.assertFalse([value for value in plain if value['kind'] == 'ClusterRole'
                          and value['metadata']['name'].endswith('-external-agent-storage')])

        clones = objects({**acp, 'snapshotStrategy': 'csi_clone'})
        settings = profile(clones)['runner']['external_agent_jobs']
        self.assertEqual(settings['snapshot_strategy'], 'csi_clone')
        self.assertEqual(settings['snapshot_harnesses'], [])
        self.assertEqual(settings['snapshot_wait_seconds'], 120)
        self.assertEqual(select(clones, 'ClusterRole', '-external-agent-storage')['rules'], [
            {'apiGroups': ['storage.k8s.io'], 'resources': ['storageclasses'],
             'resourceNames': ['csi-rwop'], 'verbs': ['get']}])
        for invalid in ({'snapshotStrategy': 'shared'}, {'snapshotHarnesses': ['gemini']},
                        {'snapshotWaitSeconds': 0}):
            with self.subTest(invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                objects({**acp, **invalid})

    def test_egress_refuses_an_unconfigured_address_runner_or_managed_store(self):
        execution = {'sandboxImage': 'sandbox' + DIGEST,
                     'runner': {'enabled': True, 'existingSecret': 'app-runner', 'image': 'control' + DIGEST},
                     'guard': {'enabled': True, 'image': 'control' + DIGEST},
                     'egress': {'enabled': True, 'clusterIP': '10.96.0.90'}}
        invalid = [dict(self.base, execution=dict(execution, egress={'enabled': True, 'clusterIP': ''})),
                   dict(self.base, execution=dict(execution, runner={'enabled': False})),
                   dict(self.base, execution=execution, providerCredentials={'settings': {
                       'fingerprint_key': {'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'},
                       'store': {'kind': 'secret_manager', 'byok_project_id': 'aidash-byok-1', 'environment_id': 'pr-1'},
                       'broker': None, 'tenant_secret_broker': None}})]
        for values in invalid:
            with self.subTest(values=values), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, values)

    def test_deployment_settings_reach_every_role_and_restart_on_change(self):
        descriptor = {'offering': 'dedicated', 'key': {'kms':
            'projects/fixture/locations/us-central1/keyRings/federation/cryptoKeys/deployment/cryptoKeyVersions/18446744073709551615'}}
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
            objects = render(self.aidash, dict(self.base, execution=execution, providerCredentials={'settings': descriptor}))
            spec = select(objects, 'Deployment', '-egress')['spec']['template']['spec']
            self.assertFalse(any(v['name'] == 'provider-credentials' for v in spec['volumes']))
            env = {e['name']: e for e in spec['containers'][0]['env']}
            for name in ('AIDASH_PROVIDER_STORE_MASTER_KEY', 'AIDASH_PROVIDER_CREDENTIAL_SETTINGS'):
                self.assertNotIn(name, env)
            self.assertTrue(env['AIDASH_SECRET_ATTACHER_HOST']['value'].endswith('-backend'))
            service = select(objects, 'Service', '-backend')['spec']
            self.assertEqual(service['selector']['app.kubernetes.io/component'], 'server')
            self.assertIn(8444, [p['port'] for p in service['ports']])
            # Script tools reach the App API through the gateway (#1657).
            self.assertEqual(env['AIDASH_APP_API_URL']['value'],
                             env['AIDASH_SECRET_ATTACHER_HOST']['value'].join(('http://', ':8080/')))
            self.assertIn(8080, [p['port'] for p in service['ports']])
        guarded = render(self.aidash, dict(self.base, execution=execution, providerCredentials={'settings': postgres},
                                           backendIngress={'podSelectors': [{'aidash.run/edge': 'env'}]}))
        gateway = select(guarded, 'Deployment', '-egress')['spec']['selector']['matchLabels']
        gateway = {key: value for key, value in gateway.items() if key != 'aidash.run/egress-ip-group'}
        admitted = select(guarded, 'NetworkPolicy', '-backend')['spec']['ingress'][0]
        self.assertIn({'podSelector': {'matchLabels': gateway}}, admitted['from'])
        self.assertEqual(admitted['ports'], [{'protocol': 'TCP', 'port': 8080}])
        store = {'kind': 'secret_manager', 'byok_project_id': 'aidash-byok-1', 'environment_id': 'pr-1'}
        tenant = {'endpoint': 'https://tenant-broker.run.app', 'issuer': 'aidash-server',
                  'audience': 'pr-1-tsec', 'kid': 'server-key-1'}
        cloud = {'fingerprint_key': {'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'}, 'store': store,
                 'broker': None, 'tenant_secret_broker': tenant}
        render(self.aidash, dict(self.base, execution=execution, providerCredentials={'settings': cloud}))
        for missing in (dict(cloud, tenant_secret_broker=None),
                        dict(cloud, tenant_secret_broker=dict(tenant, audience='pr-1')),
                        dict(cloud, tenant_secret_broker=dict(tenant, audience='develop-tsec'))):
            with self.subTest(descriptor=missing), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, execution=execution,
                                         providerCredentials={'settings': missing}))

    def test_managed_provider_and_gcip_settings_are_validated_and_mounted(self):
        store = {'kind': 'secret_manager', 'byok_project_id': 'aidash-byok-1', 'environment_id': 'pr-1'}
        broker = {'endpoint': 'https://broker.run.app/api/v1', 'issuer': 'aidash-worker', 'audience': 'pr-1', 'kid': 'k1'}
        tenant = {'endpoint': 'https://tenant-broker.run.app', 'issuer': 'aidash-server', 'audience': 'pr-1-tsec', 'kid': 's1'}
        descriptor = {'fingerprint_key': {'env': 'AIDASH_PROVIDER_FINGERPRINT_KEY'}, 'store': store,
                      'broker': broker, 'tenant_secret_broker': tenant}
        gcip = {'project_id': 'fixture', 'web_api_key': 'public', 'public_origin': 'https://pr-1.aidash.run',
                'tenant_bindings': {'Pool-X': 'acme'}, 'session_idle_seconds': 3600}
        values = dict(self.base, deployment={'id': 'aidash://fixture', 'endpoint': 'https://pr-1.aidash.run'},
                      providerCredentials={'settings': descriptor}, gcip={'settings': {'dashboard': {'gcip': gcip}}})
        objects = render(self.aidash, values)
        for role in ('server', 'worker'):
            self.assertEqual(json.loads(self.mounted(objects, role, 'AIDASH_PROVIDER_CREDENTIAL_SETTINGS')),
                             {'provider_credentials': descriptor})
            self.assertEqual(json.loads(self.mounted(objects, role, 'AIDASH_GCIP_SETTINGS')), {'dashboard': {'gcip': gcip}})
        # A descriptor change restarts the Pods that read it at startup.
        rotated = render(self.aidash, dict(values, providerCredentials={'settings': dict(descriptor, tenant_secret_broker=dict(tenant, kid='s2'))}))

        def checksum(rendered):
            return select(rendered, 'Deployment', '-aidash-server')['spec']['template']['metadata']['annotations']['checksum/settings']

        self.assertNotEqual(checksum(objects), checksum(rotated))
        # The all-null descriptor is rendered as an explicit "no managed Store".
        disabled = {'fingerprint_key': None, 'store': None, 'broker': None, 'tenant_secret_broker': None}
        rendered = render(self.aidash, dict(self.base, providerCredentials={'settings': disabled}))
        self.assertEqual(json.loads(self.mounted(rendered, 'server', 'AIDASH_PROVIDER_CREDENTIAL_SETTINGS')),
                         {'provider_credentials': disabled})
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
            dict(descriptor, store=dict(store, environment_id='production')),
            dict(descriptor, store=dict(store, byok_project_id='Bad_Project')),
            dict(descriptor, store=dict(store, master_key={'env': 'KEY'})),
            dict(descriptor, fingerprint_key={'file': '/key'}),
            dict(descriptor, broker=dict(broker, audience='develop')),
            dict(descriptor, broker=dict(broker, kid='')),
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

    def test_production_disk_holders_are_statefulsets_that_stateful_ha_fails_over(self):
        execution = {'createNamespaces': True, 'sandboxImage': 'sandbox@sha256:' + 'a' * 64,
                     'runtimeClass': {'create': True},
                     'runner': {'enabled': True, 'existingSecret': 'runner', 'image': 'trusted-runner' + DIGEST},
                     'guard': {'enabled': True, 'image': 'trusted-guard' + DIGEST},
                     'installer': {'enabled': True, 'image': 'trusted-installer' + DIGEST}}
        claims = {'memoryRecovery': {'existingClaim': 'memory-recovery', 'directory': '/var/lib/aidash/memory-recovery/home'},
                  'capabilities': {'storage': {'existingClaim': 'objects'}}}
        failover = {'workloadKind': 'StatefulSet', 'highAvailability': {'enabled': True}}
        values = dict(self.base, execution=execution, environment={'nodeSelector': {'pool': 'execution'}}, **claims)
        objects = render(self.aidash, dict(values, **failover))
        names = ['fixture-aidash-server', 'fixture-aidash-worker', 'fixture-execution-runner', 'fixture-nats', 'fixture-postgres']
        workloads = {value['metadata']['name']: value for value in objects if value['kind'] == 'StatefulSet'}
        self.assertEqual(sorted(workloads), names)
        self.assertFalse([value for value in objects if value['kind'] == 'Deployment' and value['metadata']['name'] in names])
        for name, workload in workloads.items():
            # One Pod at a time keeps a ReadWriteOnce claim on one Cluster Node.
            self.assertEqual(workload['spec']['replicas'], 1)
            self.assertEqual(workload['spec']['serviceName'], name)
            self.assertEqual(workload['spec']['updateStrategy'], {'type': 'RollingUpdate'})
            self.assertNotIn('strategy', workload['spec'])
        # Server and worker share their claims, so they still move together.
        for role in ('server', 'worker'):
            terms = workloads[f'fixture-aidash-{role}']['spec']['template']['spec']['affinity']['podAffinity']
            self.assertEqual(terms['requiredDuringSchedulingIgnoredDuringExecution'][0]['topologyKey'], 'kubernetes.io/hostname')
        ha = {value['metadata']['name']: value['spec'] for value in objects if value['kind'] == 'HighAvailabilityApplication'}
        self.assertEqual(sorted(ha), names)
        for spec in ha.values():
            self.assertEqual(spec['resourceSelection'], {'resourceKind': 'StatefulSet'})
            self.assertEqual(spec['policy']['storageSettings'], {'requireRegionalStorage': True})
            self.assertEqual(spec['policy']['failoverSettings'], {
                'forceDeleteStrategy': 'AfterNodeUnreachable', 'afterNodeUnreachable': {'afterNodeUnreachableSeconds': 20}})
        environment = {'postgres': POSTGRES,
                       'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
                       'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                                    'collectorImage': 'collector' + DIGEST}}
        objects = render(self.environment, dict(environment, **failover))
        edge = select(objects, 'StatefulSet', '-edge')
        self.assertEqual(edge['spec']['serviceName'], 'fixture-environment-edge')
        self.assertNotIn('strategy', edge['spec'])
        self.assertEqual(sorted(value['metadata']['name'] for value in objects if value['kind'] == 'HighAvailabilityApplication'),
                         ['fixture-environment-edge', 'fixture-environment-nats', 'fixture-environment-postgres'])
        # Outside production nothing changes: Deployments and no HA resources.
        for chart, plain in ((self.aidash, values), (self.environment, environment)):
            objects = render(chart, plain)
            self.assertFalse([value for value in objects if value['kind'] == 'HighAvailabilityApplication'])
        self.assertEqual(select(render(self.environment, environment), 'Deployment', '-edge')['spec']['strategy'], {'type': 'Recreate'})

    def test_high_availability_needs_statefulsets(self):
        for chart, values in ((self.aidash, self.base), (self.environment, {'postgres': POSTGRES,
                              'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
                              'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                                           'collectorImage': 'collector' + DIGEST}})):
            for invalid in ({'highAvailability': {'enabled': True}}, {'workloadKind': 'DaemonSet'}):
                with self.subTest(chart=chart, invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                    render(chart, dict(values, **invalid))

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
        objects = render(self.aidash, dict(self.base, execution=execution,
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
            rendered = render(self.aidash, dict(self.base, execution=dict(execution, pods=pods)))
            config = json.loads(select(rendered, 'ConfigMap', '-profile')['data']['execution-pods.json'])
            self.assertEqual((config['image_source'], config['warm_pool_size']), (source, 0))
        for invalid in ({'imageSource': 'guess'}, {'warmPoolSize': 17}):
            with self.subTest(invalid=invalid), self.assertRaises(subprocess.CalledProcessError):
                render(self.aidash, dict(self.base, execution=dict(execution, pods=dict(execution['pods'], **invalid))))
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
        objects = render(self.aidash, dict(self.base, execution=execution,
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
                render(self.aidash, dict(self.base, execution=dict(execution, installerNamespace=clash),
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
            render(self.aidash, dict(self.base, execution=unseen, environment={'nodeSelector': {'pool': 'execution'}}))
        # The pinned runtime splits the Sentry; without its path no kill could be verified.
        runsc_only = dict(execution, paths={'sentryBinaries': ['/usr/local/bin/runsc']})
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.base, execution=runsc_only, environment={'nodeSelector': {'pool': 'execution'}}))
        # The Runner's isolation probe goes through this release's guard.
        unguarded = dict(execution, guard={'enabled': False})
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.base, execution=unguarded, environment={'nodeSelector': {'pool': 'execution'}}))
        # Namespace and RuntimeClass overrides that YAML reads as other scalars stay strings.
        quoted = dict(execution, sandboxNamespace='true', trustedNamespace='null', installerNamespace='false',
                      runtimeClass={'create': True, 'name': 'true'})
        names = render(self.aidash, dict(self.base, execution=quoted, environment={'nodeSelector': {'pool': 'execution'}}))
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
        # Runner Secret selectors and the reused journal claim stay strings too.
        names = render(self.aidash, dict(self.base, environment={'nodeSelector': {'pool': 'execution'}},
                                         execution=dict(execution, runner=dict(execution['runner'], existingSecret='true',
                                                                               tokenKey='null', journal={'existingClaim': 'true'}))))
        runner_pod = select(names, 'Deployment', '-execution-runner')['spec']['template']['spec']
        self.assertIn('workload-enrolment', [v['name'] for v in runner_pod['volumes']])
        journal = next(volume for volume in runner_pod['volumes'] if volume['name'] == 'journal')
        self.assertEqual(journal['persistentVolumeClaim']['claimName'], 'true')
        # The installer writes the version to one label and `true` to the other; one key cannot hold both.
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(self.base, environment={'nodeSelector': {'pool': 'execution'}},
                                     execution=dict(execution, gvisor={'installedLabel': 'aidash.run/gvisor'})))
        runner = select(objects, 'Deployment', '-execution-runner')
        self.assertEqual(runner['spec']['replicas'], 1)
        self.assertEqual(runner['spec']['strategy']['type'], 'Recreate')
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
        collector = dict(execution, runner=dict(execution['runner'], ingress={'podSelectors': [{'aidash.run/activity': 'env'}]}))
        policy = select(render(self.aidash, dict(self.base, execution=collector, environment={'nodeSelector': {'pool': 'execution'}})),
                        'NetworkPolicy', '-execution-runner')['spec']
        self.assertEqual(policy['ingress'][0]['from'][1:], [{'podSelector': {'matchLabels': {'aidash.run/activity': 'env'}}}])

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
            values = dict(self.base, execution=execution, environment={'nodeSelector': {'pool': 'execution'}})
            with self.subTest(component=component):
                with self.assertRaises(subprocess.CalledProcessError):
                    render(self.aidash, values)
                execution[component]['image'] = 'trusted' + DIGEST
                render(self.aidash, values)
        # A disabled component is not rendered, so its default tag is not an error.
        render(self.aidash, self.base)

    def test_environment_trusted_images_must_be_pinned_by_digest(self):
        values = {'postgres': POSTGRES,
                  'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
                  'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                               'collectorImage': 'collector' + DIGEST}}
        objects = render(self.environment, values)
        # Shipped Caddy and NATS defaults are digest pinned too: one receives all public
        # traffic, the other runs with the retained JetStream volume.
        for kind, suffix, index in (('Deployment', '-edge', 0), ('StatefulSet', '-nats', 0)):
            container = select(objects, kind, suffix)['spec']['template']['spec']['containers'][index]
            self.assertRegex(container['image'], r'@sha256:[0-9a-f]{64}$')
        values = dict(values, nats={'image': 'nats' + DIGEST})
        render(self.environment, values)
        for section, key in (('edge', 'admissionImage'), ('edge', 'caddyImage'),
                             ('activity', 'observerImage'), ('activity', 'collectorImage'),
                             ('postgres', 'image'), ('nats', 'image')):
            with self.subTest(section=section, image=key):
                mutable = dict(values, **{section: dict(values[section], **{key: 'image:latest'})})
                with self.assertRaises(subprocess.CalledProcessError):
                    render(self.environment, mutable)

    def test_execution_limits_names_paths_and_time_are_consistent_with_the_guard(self):
        runner = {'enabled': True, 'existingSecret': 'runner', 'image': 'runner' + DIGEST}
        guard = {'enabled': True, 'image': 'guard' + DIGEST}
        base = {'sandboxImage': 'sandbox' + DIGEST, 'runner': runner, 'guard': guard}

        def accepted(release='fixture', **execution):
            render(self.aidash, dict(self.base, execution=dict(base, **execution)), release)

        accepted()
        # The Runner Service is `<release>-execution-runner`; a DNS label holds 63 characters.
        accepted(release='r' * 46)
        with self.assertRaises(subprocess.CalledProcessError):
            accepted(release='r' * 47)
        # Execution Pods resize pod-level requests in place, which needs Kubernetes 1.37.
        for version, ok in (('1.36.9', False), ('1.37.0', True), ('v1.37.1-gke.1000', True)):
            with self.subTest(kube_version=version):
                values = dict(self.base, execution=base)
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
        values = dict(self.base, environment={'nodeSelector': {'pool': 'execution'}})
        render(self.aidash, dict(values, execution=dict(base, installer=installer)))
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.aidash, dict(values, execution=dict(base, installer=installer, paths={'runsc': '/opt/bin/runsc'})))

    def test_gcp_persistence_local_lb_private_admission_and_activity(self):
        values = {'postgres': POSTGRES,
            'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
            'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                         'collectorImage': 'collector' + DIGEST}}
        objects = render(self.environment, values)
        # Releases share one cluster; StorageClass and the preview TLS PV are controller-owned.
        cluster_scoped = ('StorageClass', 'PersistentVolume', 'Namespace', 'ClusterRole', 'ClusterRoleBinding')
        self.assertEqual([value['kind'] for value in objects if value['kind'] in cluster_scoped], [])
        for role in ('postgres', 'nats'):
            state = select(objects, 'StatefulSet', '-' + role)['spec']
            self.assertEqual(state['replicas'], 1)
            self.assertEqual(state['persistentVolumeClaimRetentionPolicy'], {'whenDeleted': 'Retain', 'whenScaled': 'Retain'})
            self.assertEqual(state['volumeClaimTemplates'][0]['spec']['accessModes'], ['ReadWriteOnce'])
            self.assertEqual(state['volumeClaimTemplates'][0]['spec']['storageClassName'], 'aidash-retain')
        # The controller's migration Job reaches the dependencies alongside server and worker;
        # the activity observer reaches only PostgreSQL, never the unauthenticated NATS port.
        application, egress, observer, maintenance = select(objects, 'NetworkPolicy', '-dependencies')['spec']['ingress']
        self.assertEqual(application['from'], [{'podSelector': {'matchExpressions': [
            {'key': 'app.kubernetes.io/component', 'operator': 'In', 'values': ['server', 'worker', 'migration']}]}}])
        self.assertEqual(application['ports'], [{'protocol': 'TCP', 'port': 5432}, {'protocol': 'TCP', 'port': 4222}])
        self.assertEqual(egress['from'], [{'podSelector': {'matchLabels': {'app.kubernetes.io/component': 'egress'}}}])
        self.assertEqual(egress['ports'], [{'protocol': 'TCP', 'port': 5432}])
        postgres = select(objects, 'StatefulSet', '-postgres')['spec']['template']['spec']['containers'][0]
        self.assertEqual(postgres['args'], ['-c', 'shared_buffers=256MB', '-c', 'max_connections=588'])
        self.assertEqual(postgres['resources']['limits']['memory'], '8Gi')
        self.assertEqual(postgres['resources']['requests']['memory'], '256Mi')
        for memory, maximum in (('4097Mi', 281), ('8G', 546), ('8.589934592e9', 588)):
            with self.subTest(memory=memory):
                resized = render(self.environment, dict(values, postgres=dict(POSTGRES, resources={
                    'limits': {'memory': memory},
                })))
                postgres = select(resized, 'StatefulSet', '-postgres')['spec']['template']['spec']['containers'][0]
                self.assertEqual(postgres['args'], ['-c', 'shared_buffers=256MB', '-c', f'max_connections={maximum}'])
        self.assertEqual(observer['from'], [{'podSelector': {'matchLabels': {'aidash.run/activity': 'fixture'}}}])
        self.assertEqual(observer['ports'], [{'protocol': 'TCP', 'port': 5432}])
        self.assertEqual(maintenance['ports'], [{'protocol': 'TCP', 'port': 5432}])
        # A preview edge mounts the controller-bound shared TLS claim instead of its own.
        own = select(objects, 'PersistentVolumeClaim', '-tls')
        self.assertEqual(own['metadata']['annotations'], {'helm.sh/resource-policy': 'keep'})
        preview = render(self.environment, dict(values, edge=dict(values['edge'], existingTlsClaim='preview-tls')))
        self.assertFalse(any(value['kind'] == 'PersistentVolumeClaim' for value in preview))
        tls = next(volume for volume in select(preview, 'Deployment', '-edge')['spec']['template']['spec']['volumes']
                   if volume['name'] == 'tls')
        self.assertEqual(tls['persistentVolumeClaim']['claimName'], 'preview-tls')
        service = select(objects, 'Service', '-edge')
        self.assertEqual(service['spec']['externalTrafficPolicy'], 'Local')
        self.assertEqual([port['port'] for port in service['spec']['ports']], [80, 443])
        # Desired admission is controller-owned (kube.ADMISSION): mounted optionally and
        # read-only, never rendered, so neither install nor upgrade resets it.
        named = render(self.environment, values, 'env')
        self.assertFalse(any(value['kind'] == 'ConfigMap' and value['metadata']['name'].endswith('-admission')
                             for value in named))
        pod = select(named, 'Deployment', '-edge')['spec']['template']['spec']
        state = next(volume for volume in pod['volumes'] if volume['name'] == 'admission-state')
        self.assertEqual(state['configMap'], {'name': 'env-environment-admission', 'optional': True})
        admission = next(container for container in pod['containers'] if container['name'] == 'admission')
        self.assertIn({'name': 'admission-state', 'mountPath': '/etc/aidash-admission', 'readOnly': True},
                      admission['volumeMounts'])
        caddy = next(container for container in pod['containers'] if container['name'] == 'caddy')
        self.assertNotIn('admission-state', [mount['name'] for mount in caddy['volumeMounts']])
        # The last meaningful request survives an admission-container restart on a small
        # emptyDir that only the admission container (not Caddy) can write.
        persisted = next(volume for volume in pod['volumes'] if volume['name'] == 'activity-state')
        self.assertEqual(persisted['emptyDir'], {'sizeLimit': '1Mi'})
        self.assertIn({'name': 'activity-state', 'mountPath': '/var/lib/aidash-activity'}, admission['volumeMounts'])
        self.assertNotIn('activity-state', [mount['name'] for mount in caddy['volumeMounts']])
        conf = select(named, 'ConfigMap', '-edge')['data']['admission.conf']
        # One stamp file, restored at start and replaced only by the serialized fold.
        self.assertEqual(conf.count('/var/lib/aidash-activity/last_active'), 1)
        self.assertEqual(conf.count('require("aidash_activity").persist()'), 2)
        self.assertEqual(conf.count('os.rename('), 1)
        self.assertIn('io.open("/etc/aidash-admission/state", "r")', conf)
        self.assertIn('ngx.shared.aidash_activity:set("closed", not open)', conf)
        job = select(objects, 'CronJob', '-activity')['spec']
        self.assertEqual(job['schedule'], '* * * * *')
        self.assertEqual(job['concurrencyPolicy'], 'Forbid')
        for value in objects:
            if value['kind'] in ('Deployment', 'StatefulSet'):
                pod = value['spec']['template']['spec']
                self.assertFalse(pod['hostNetwork'])
                self.assertTrue(all(term.get('tolerationSeconds', 30) < 300 for term in pod['tolerations']))

    def test_edge_proxies_only_the_selected_firebase_sign_in_helper_ahead_of_admission(self):
        values = {'postgres': POSTGRES,
            'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
            'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                         'collectorImage': 'collector' + DIGEST}}

        def edge(**selected):
            objects = render(self.environment, dict(values, edge=dict(values['edge'], **selected)))
            annotations = select(objects, 'Deployment', '-edge')['spec']['template']['metadata']['annotations']
            return select(objects, 'ConfigMap', '-edge')['data']['Caddyfile'], annotations['checksum/config']

        plain, plain_checksum = edge()
        self.assertIn(
            'fixture.example {\n'
            '  header >Referrer-Policy no-referrer\n'
            '  header +Content-Security-Policy "frame-ancestors \'none\'"\n'
            '  header >X-Frame-Options DENY\n'
            '  reverse_proxy 127.0.0.1:8088\n'
            '}',
            plain,
        )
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
        self.assertNotIn('127.0.0.1:8088', helper)
        self.assertIn('reverse_proxy 127.0.0.1:8088', application)
        for invalid in ('Aidash-Fixture', 'aidash-fixture.evil.example {', 'x'):
            with self.subTest(project=invalid), self.assertRaises(subprocess.CalledProcessError):
                edge(firebaseProject=invalid)

    def test_environment_labels_stay_strings_and_edge_keeps_no_file_access_log(self):
        values = {'postgres': POSTGRES,
                  'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
                  'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                               'collectorImage': 'collector' + DIGEST}}
        # Valid release names that YAML would otherwise read as booleans or null.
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
                policy = select(objects, 'NetworkPolicy', '-dependencies')['spec']
                self.assertIn({'podSelector': {'matchLabels': {'aidash.run/activity': release}}},
                              policy['ingress'][2]['from'])
        # A release namespace that YAML would read as a boolean stays a string too.
        objects = render(self.environment, values, namespace='true')
        binding = select(objects, 'RoleBinding', '-activity')
        self.assertEqual([subject['namespace'] for subject in binding['subjects']], ['true'])
        # Configurable Secret and StorageClass names stay strings too.
        names = dict(values, postgres=dict(POSTGRES, existingSecret='true'),
                     activity=dict(values['activity'], existingSecret='null'),
                     storage={'className': 'true'})
        objects = render(self.environment, names)
        postgres = select(objects, 'StatefulSet', '-postgres')['spec']
        self.assertNotIn('envFrom', postgres['template']['spec']['containers'][0])
        self.assertEqual(postgres['volumeClaimTemplates'][0]['spec']['storageClassName'], 'true')
        self.assertEqual(select(objects, 'PersistentVolumeClaim', '-tls')['spec']['storageClassName'], 'true')
        collector = select(objects, 'CronJob', '-activity')['spec']['jobTemplate']['spec']['template']['spec']
        references = [variable['valueFrom']['secretKeyRef']['name']
                      for container in collector['initContainers'] + collector['containers']
                      for variable in container.get('env', []) if 'secretKeyRef' in variable.get('valueFrom', {})]
        self.assertEqual(references, [])
        admission = next(value['data']['admission.conf'] for value in render(self.environment, values)
                         if value['kind'] == 'ConfigMap' and 'admission.conf' in value.get('data', {}))
        logs = [line.strip() for line in admission.splitlines() if line.strip().startswith('access_log')]
        self.assertEqual(logs, ['access_log off;', 'access_log off;'])

    def test_environment_names_fit_kubernetes_limits(self):
        values = {'postgres': POSTGRES,
                  'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
                  'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                               'collectorImage': 'collector' + DIGEST}}
        objects = render(self.environment, values, 'r' * 31)
        for value in objects:
            name = value['metadata']['name']
            # StatefulSets and CronJobs append 11 controller-generated characters.
            limit = 52 if value['kind'] in ('StatefulSet', 'CronJob') else 63
            if value['kind'] in ('Service', 'StatefulSet', 'CronJob', 'Deployment', 'ConfigMap'):
                self.assertLessEqual(len(name), limit, (value['kind'], name))
        self.assertEqual(len(select(objects, 'Service', '-environment-postgres')['metadata']['name']), 52)
        with self.assertRaises(subprocess.CalledProcessError):
            render(self.environment, values, 'r' * 32)

    def test_only_the_activity_collector_receives_the_patch_token(self):
        values = {'postgres': POSTGRES,
                  'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + DIGEST},
                  'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + DIGEST,
                               'collectorImage': 'collector' + DIGEST}}
        job = select(render(self.environment, values), 'CronJob', '-activity')
        pod = job['spec']['jobTemplate']['spec']['template']['spec']
        self.assertIs(pod['automountServiceAccountToken'], False)
        api = next(volume for volume in pod['volumes'] if volume['name'] == 'api')
        sources = api['projected']['sources']
        self.assertEqual([next(iter(source)) for source in sources],
                         ['serviceAccountToken', 'configMap', 'downwardAPI'])
        account = '/var/run/secrets/kubernetes.io/serviceaccount'
        (enrol, observer), (collector,) = pod['initContainers'], pod['containers']
        self.assertEqual(enrol['command'][-1], 'prepare')
        self.assertIn('enrolment', [m['name'] for m in enrol['volumeMounts']])
        self.assertNotIn(api['name'], [mount['name'] for mount in observer['volumeMounts']])
        self.assertIn({'name': api['name'], 'mountPath': account, 'readOnly': True}, collector['volumeMounts'])
        # A failed observer must not fail the Pod: the collector still runs, finds no
        # database evidence and publishes its busy snapshot. Success is renamed whole.
        script = observer['command'][2]
        self.assertEqual(observer['command'][:2], ['sh', '-c'])
        for released, status, published in ((False, 0, False), (True, 1, False), (True, 0, True)):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / 'bin').mkdir()
                (root / 'snapshot').mkdir()
                if released:
                    (root / 'observe').touch()
                fake = root / 'bin/aidash-infra-observer'
                fake.write_text(f'#!/bin/sh\necho partial\nexit {status}\n')
                fake.chmod(0o755)
                result = subprocess.run(['sh', '-c', script.replace('/snapshot', str(root / 'snapshot')).replace('/run/aidash/workload', str(root))],
                                        env=dict(os.environ, PATH=f'{root / "bin"}:{os.environ["PATH"]}'))
                self.assertEqual(result.returncode, 0)
                self.assertEqual((root / 'snapshot/database.json').exists(), published)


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
        values = {**self.base,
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

class MetadataServerEgressTest(unittest.TestCase):
    """The GKE metadata server (169.254.169.254) is reachable only from server and worker."""
    # The metadata server and the address gke-metadata-server DNATs it to (169.254.169.252:988):
    # Dataplane V2 enforces policy before the DNAT, Calico after it, so both must be blocked.
    metadata = tuple(ipaddress.ip_address(address) for address in ('169.254.169.254', '169.254.169.252'))
    workloads = ('-aidash-server', '-aidash-worker', '-frontend', '-execution-runner', '-installer', '-guard',
                 '-environment-postgres', '-environment-nats', '-environment-edge', '-environment-activity')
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
        application = render(self.aidash, dict(ChartsTest.base, execution=execution,
                                               memoryRecovery={'existingClaim': 'ledger'},
                                               environment={'nodeSelector': {'pool': 'execution'}}))
        dependencies = render(self.environment, {
            'postgres': POSTGRES, 'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission' + digest},
            'activity': {'existingSecret': 'observer', 'observerImage': 'observer' + digest,
                         'collectorImage': 'collector' + digest}})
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
            'metadataServerEgress': {'enabled': False}, 'postgres': POSTGRES,
            'edge': {'hostname': 'fixture.example', 'admissionImage': 'admission@sha256:' + 'b' * 64},
            'activity': {'enabled': False}})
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


class ActivityTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location('activity', ROOT / 'enterprise/infra/gcp/helm/environment/files/activity.py')
        cls.activity = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.activity)

    def summary(self, receipts):
        # Stand-in for the observer: a fixed-size count and digest of the receipt IDs.
        return {'completed_transfers_count': len(receipts), 'completed_transfers_digest': self.activity.digest(receipts)}

    def combine(self, previous, counts=None, transfers=None, completion=0):
        return self.activity.combine(
            dict(self.summary(transfers or []), protocol='aidash-infra-activity/1', counts=counts or {},
                 last_work_completed=completion), {'inflight': 0, 'last_active': 0, 'closed': False},
            {'protocol': 'aidash-runner-activity/1', 'counts': {'runner': 0}}, previous, 10000)

    def test_seal_release_names_its_own_job_and_requires_five_minutes(self):
        job = 'seal-' + 'a' * 32
        for released, remaining, expect in ((True, 300, True), (True, 299, False), (False, 3600, False)):
            with self.subTest(released=released, remaining=remaining):
                recorded = []
                def request(_url, _token, recorded=recorded, released=released, **kwargs):
                    if kwargs.get('method') == 'PATCH':
                        recorded.append(json.loads(kwargs['data'])['data'])
                    return {'data': {'released.' + (job if released else 'seal-b'): 'true'}}
                with (patch.object(self.activity, 'configmap', return_value=('url', 'token', None)),
                      patch.object(self.activity, 'request', request),
                      patch.object(self.activity.time, 'monotonic', side_effect=[0, 1, 2, 481]),
                      patch.object(self.activity.time, 'sleep'),
                      patch.object(self.activity.time, 'time', return_value=100)):
                    self.assertEqual(self.activity.await_release(job, 100 + remaining), expect)
                self.assertEqual(recorded, [{'prepared.' + job: 'true'}])
        with patch.object(self.activity, 'configmap', side_effect=AssertionError('minute Job does not wait')):
            self.assertTrue(self.activity.await_release('env-environment-activity-123', self.activity.time.time() + 3600))

    def test_observation_gap_blocks_stop_and_renews_full_idle_interval(self):
        for previous in ({}, {'observed_at': 9700, 'last_active': 5000, 'busy': False}):
            result = self.combine(previous)
            self.assertTrue(result['busy'])
            self.assertTrue(result['observation_gap'])
            self.assertEqual(result['last_active'], 10000)

    def test_completion_transfers_and_busy_history_keep_idle_fencing(self):
        previous = {'observed_at': 9950, 'last_active': 5000, 'busy': False}
        self.assertEqual(self.combine(previous, completion=9990)['last_active'], 9990)
        self.assertEqual(self.combine(previous, transfers=['new'])['last_active'], 10000)
        self.assertFalse(self.combine(previous, counts={'database_work': 1})['busy'])
        self.assertTrue(self.combine(previous, counts={'leases': 1})['busy'])
        self.assertEqual(self.combine(dict(previous, busy=True))['last_active'], 10000)

    def test_missing_database_evidence_publishes_a_busy_snapshot(self):
        idle = {'protocol': 'aidash-infra-activity/1', 'busy': False, 'observed_at': 9990, 'last_active': 5000}
        patches = []

        def request(url, token=None, *, data=None, method=None, context=None):
            if method == 'PATCH':
                patches.append(json.loads(data))
                return {}
            if url.endswith('/configmaps/activity'):
                return {'metadata': {'resourceVersion': '7'}, 'data': {'snapshot.json': json.dumps(idle)}}
            return {'inflight': 0, 'last_active': 0, 'closed': False}

        environment = {'KUBERNETES_SERVICE_HOST': 'api', 'KUBERNETES_SERVICE_PORT': '443',
                       'ACTIVITY_CONFIGMAP': 'activity', 'EDGE_ACTIVITY_ENDPOINT': 'http://edge',
                       'RUNNER_SERVICE': 'runner', 'WORKLOAD_CELL': 'default'}
        # The observer init container exited without writing /snapshot/database.json.
        with (patch.dict(os.environ, environment),
              patch.object(Path, 'is_file', return_value=True),
              patch.object(self.activity, 'request', request),
              patch.object(self.activity.ssl, 'create_default_context'),
              patch.object(Path, 'read_text', return_value='value'),
              patch.object(Path, 'read_bytes', side_effect=FileNotFoundError('database.json'))):
            self.activity.main()
        (published,) = patches
        self.assertEqual(published['metadata'], {'resourceVersion': '7'})
        snapshot = json.loads(published['data']['snapshot.json'])
        self.assertTrue(snapshot['busy'])
        self.assertTrue(snapshot['observation_gap'])

    def test_concurrent_publication_recombines_against_the_winner(self):
        # The minute CronJob and the controller's seal Job race on one resourceVersion.
        database = dict(self.summary([]), protocol='aidash-infra-activity/1', counts={'runs': 0},
                        last_work_completed=0)
        snapshots = [('7', {'protocol': 'aidash-infra-activity/1', 'busy': True, 'observed_at': 9900}),
                     ('8', {'protocol': 'aidash-infra-activity/1', 'busy': False, 'observed_at': 9990,
                            'last_active': 5000, 'completed_transfers_digest': self.activity.digest([])})]
        environment = {'KUBERNETES_SERVICE_HOST': 'api', 'KUBERNETES_SERVICE_PORT': '443',
                       'ACTIVITY_CONFIGMAP': 'activity', 'EDGE_ACTIVITY_ENDPOINT': 'http://edge',
                       'RUNNER_SERVICE': 'runner', 'WORKLOAD_CELL': 'default'}
        for conflicts, code in ((1, 409), (3, 409), (1, 500)):
            with self.subTest(conflicts=conflicts, code=code):
                reads, patches = [], []

                # Bind this subTest's state as defaults; a closure would read the loop's latest values.
                def request(url, token=None, *, data=None, method=None, context=None,
                            reads=reads, patches=patches, conflicts=conflicts, code=code):
                    if method == 'PATCH':
                        patches.append(json.loads(data))
                        if len(patches) <= conflicts:
                            raise self.activity.urllib.error.HTTPError(url, code, 'conflict', {}, None)
                        return {}
                    if url.endswith('/configmaps/activity'):
                        version, snapshot = snapshots[min(len(reads), 1)]
                        reads.append(version)
                        return {'metadata': {'resourceVersion': version}, 'data': {'snapshot.json': json.dumps(snapshot)}}
                    if url.endswith('/v1/activity'):
                        return {'protocol': 'aidash-runner-activity/1', 'counts': {'runner': 0}}
                    return {'inflight': 0, 'last_active': 0, 'closed': True}

                with (patch.dict(os.environ, environment),
                      patch.object(Path, 'is_file', return_value=True),
              patch.object(self.activity, 'request', request),
                      patch.object(self.activity.ssl, 'create_default_context'),
                      patch.object(self.activity, 'runner_activity', side_effect=lambda: request('https://runner/v1/activity')),
                      patch.object(self.activity.time, 'time', return_value=10000),
                      patch.object(Path, 'read_text', return_value='value'),
                      patch.object(Path, 'read_bytes', return_value=json.dumps(database).encode())):
                    if conflicts == 1 and code == 409:
                        self.activity.main()
                    else:
                        with self.assertRaises(self.activity.urllib.error.HTTPError):
                            self.activity.main()
                if code != 409:
                    self.assertEqual(len(patches), 1)
                    continue
                if conflicts == 3:
                    self.assertEqual(len(patches), self.activity.PUBLISH_ATTEMPTS)
                    continue
                self.assertEqual([item['metadata']['resourceVersion'] for item in patches], ['7', '8'])
                published = json.loads(patches[-1]['data']['snapshot.json'])
                # Combined against the winner's idle snapshot, not the stale busy one.
                self.assertFalse(published['busy'])
                self.assertFalse(published['observation_gap'])
                self.assertEqual(published['last_active'], 5000)
                self.assertEqual(published['observed_at'], 10000)

    def test_persisted_snapshot_keeps_a_bounded_transfer_digest(self):
        previous = {'observed_at': 9950, 'last_active': 5000, 'busy': False}
        first = self.combine(previous, transfers=['a', 'b'])
        self.assertNotIn('completed_transfers', first)
        self.assertEqual(first['completed_transfers_count'], 2)
        settled = dict(first, last_active=5000, observed_at=9950)
        self.assertEqual(self.combine(settled, transfers=['b', 'a'])['last_active'], 5000)
        self.assertEqual(self.combine(settled, transfers=['a', 'b', 'c'])['last_active'], 10000)
        self.assertEqual(self.combine(settled, transfers=['a'])['last_active'], 10000)
        # The pair is the renewal key: an unchanged digest with another count renews.
        self.assertEqual(self.combine(dict(settled, completed_transfers_count=3), transfers=['a', 'b'])['last_active'], 10000)
        legacy = dict(previous, completed_transfers=['a', 'b'])
        self.assertEqual(self.combine(legacy, transfers=['b', 'a'])['last_active'], 5000)
        self.assertEqual(self.combine(legacy, transfers=['a', 'b', 'c'])['last_active'], 10000)

    def test_a_very_large_receipt_set_keeps_the_observation_and_snapshot_bounded(self):
        previous = {'observed_at': 9950, 'last_active': 5000, 'busy': False}
        receipts = [f'{n:036d}' for n in range(50000)]
        settled = dict(self.combine(previous, transfers=receipts), last_active=5000, observed_at=9950)
        self.assertLess(len(json.dumps(self.summary(receipts))), 512)
        self.assertLess(len(json.dumps(settled)), 2048)
        self.assertEqual(self.combine(settled, transfers=receipts)['last_active'], 5000)
        # One new receipt out of fifty thousand still renews the idle interval.
        renewed = self.combine(settled, transfers=receipts + ['f' * 36])
        self.assertEqual(renewed['last_active'], 10000)
        self.assertEqual(renewed['completed_transfers_count'], 50001)

    def test_an_observation_that_is_not_the_bounded_contract_is_unavailable(self):
        valid = dict(self.summary(['a']), protocol='aidash-infra-activity/1', counts={})
        edge, runner = {'inflight': 0, 'last_active': 0, 'closed': False}, {'protocol': 'aidash-runner-activity/1', 'counts': {}}
        previous = {'observed_at': 9950, 'last_active': 5000, 'busy': False}
        self.activity.combine(valid, edge, runner, previous, 10000)
        legacy = dict(valid, completed_transfers=['a'])
        for name, database in (
                ('receipt list beside a summary', legacy),
                ('receipt list without a summary', {key: value for key, value in legacy.items() if not key.startswith('completed_transfers_')}),
                ('missing digest', {key: value for key, value in valid.items() if key != 'completed_transfers_digest'}),
                ('missing count', {key: value for key, value in valid.items() if key != 'completed_transfers_count'}),
                ('negative count', dict(valid, completed_transfers_count=-1)),
                ('boolean count', dict(valid, completed_transfers_count=True)),
                ('short digest', dict(valid, completed_transfers_digest='abc')),
                ('uppercase digest', dict(valid, completed_transfers_digest='A' * 64))):
            with self.subTest(name), self.assertRaises((KeyError, ValueError)):
                self.activity.combine(database, edge, runner, previous, 10000)

    def test_an_oversized_observation_file_publishes_a_busy_snapshot(self):
        idle = {'protocol': 'aidash-infra-activity/1', 'busy': False, 'observed_at': 9990, 'last_active': 5000}
        patches = []

        def request(url, token=None, *, data=None, method=None, context=None):
            if method == 'PATCH':
                patches.append(json.loads(data))
                return {}
            if url.endswith('/configmaps/activity'):
                return {'metadata': {'resourceVersion': '7'}, 'data': {'snapshot.json': json.dumps(idle)}}
            return {'inflight': 0, 'last_active': 0, 'closed': False}

        environment = {'KUBERNETES_SERVICE_HOST': 'api', 'KUBERNETES_SERVICE_PORT': '443',
                       'ACTIVITY_CONFIGMAP': 'activity', 'EDGE_ACTIVITY_ENDPOINT': 'http://edge',
                       'RUNNER_SERVICE': 'runner', 'WORKLOAD_CELL': 'default'}
        database = dict(self.summary([]), protocol='aidash-infra-activity/1', counts={}, padding='x' * 70000)
        with (patch.dict(os.environ, environment),
              patch.object(Path, 'is_file', return_value=True),
              patch.object(self.activity, 'request', request),
              patch.object(self.activity.ssl, 'create_default_context'),
              patch.object(Path, 'read_text', return_value='value'),
              patch.object(Path, 'read_bytes', return_value=json.dumps(database).encode())):
            self.activity.main()
        snapshot = json.loads(patches[0]['data']['snapshot.json'])
        self.assertTrue(snapshot['busy'])
        self.assertTrue(snapshot['observation_gap'])

if __name__ == '__main__':
    unittest.main()
