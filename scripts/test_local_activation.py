"""Fresh local stacks provision activation before starting their writers."""

import json
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[1]


def compose_config(directory):
    return json.loads(subprocess.check_output(
        ['docker', 'compose', '--profile', 'dev', 'config', '--format', 'json'], cwd=directory,
    ))


class LocalActivationTest(unittest.TestCase):
    def test_compose_waits_for_provisioning_before_backend_start(self):
        config = compose_config(ROOT)
        services = config['services']
        provision = services['migration']
        self.assertIn('aidash activation-provision', str(provision['command']))
        self.assertEqual(provision['environment']['NATS_URL'], services['backend']['environment']['NATS_URL'])
        self.assertEqual(provision['environment']['AIDASH_DEPLOYMENT_ID'], services['backend']['environment']['AIDASH_DEPLOYMENT_ID'])
        self.assertEqual(provision['depends_on']['nats']['condition'], 'service_healthy')
        self.assertNotIn('migration', services['backend']['depends_on'])
        self.assertIn('healthz?js-enabled-only=true', ' '.join(services['nats']['healthcheck']['test']))

    def test_compose_provisioner_and_backend_share_activation_overrides(self):
        settings = {
            'AIDASH_DEPLOYMENT_ID': 'aidash://activation-fixture',
            'AIDASH_ACTIVATION_NAMESPACE': 'local-activation-fixture',
            'AIDASH_ACTIVATION_REPLICAS': '3',
            'AIDASH_ACTIVATION_NATS_URL': 'tls://activation-fixture:4222',
        }
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory)
            (fixture / 'compose.yaml').write_bytes((ROOT / 'compose.yaml').read_bytes())
            (fixture / '.env').write_text(''.join(f'{key}={value}\n' for key, value in settings.items()))
            services = compose_config(fixture)['services']
        for key, value in settings.items():
            with self.subTest(setting=key):
                self.assertEqual(services['backend']['environment'][key], value)
                self.assertEqual(services['migration']['environment'][key], value)

    def test_kind_uses_product_migration_and_certified_dependency_images(self):
        tasks = tomllib.loads((ROOT / 'Makefile.toml').read_text())['tasks']
        for image in ('aidash-nats:2.12.15', 'aidash-postgres:17-pg-jsonschema-0.3.4'):
            self.assertIn(image, tasks['k8s-load']['args'])
        self.assertIn('k8s-helm', tasks['k8s-up']['dependencies'])


if __name__ == '__main__':
    unittest.main()
