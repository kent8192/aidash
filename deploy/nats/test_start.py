"""The broker accepts only the Core NATS routes each certificate needs."""
from pathlib import Path
import unittest

from deploy.nats.start import configuration


# Shared UTF-8 scope vector with the Rust publisher (namespace byte length = 6).
DIGEST = '6bf46a5858d1fcfef483be4eda15a4ef9baed0e8e4a1c1833f5e7423cd40b111'
WAKE = f'aidash.wake.v1.{DIGEST}.west'


class BrokerPermissions(unittest.TestCase):
    def setUp(self):
        config = configuration('west', 'aidash://eu', '作業', Path('/workload'))
        self.assertTrue(config['tls']['verify_and_map'])
        self.users = {entry['user']: entry['permissions'] for entry in config['authorization']['users']}

    def test_access_by_certificate_and_queue(self):
        routes = {f'{WAKE}.{topic}' for topic in ('run.*', 'work', 'demand', 'enforce')}
        for role, publish, subscribe in [
            ('server', routes, {f'{WAKE}.demand'}),
            ('worker.west', routes, {f'{WAKE}.run.*', f'{WAKE}.work workers', f'{WAKE}.enforce'}),
            ('migration', set(), set()),
            *[(role, set(), {f'{WAKE}.enforce'}) for role in ('egress', 'egress.west', 'egress-gateway.west')],
        ]:
            with self.subTest(role=role):
                name = f'{role}.workload.aidash.internal'
                permissions = self.users[name]
                self.assertIn('$SYS.REQ.USER.INFO', permissions['publish'])
                self.assertIn(f'_INBOX.{name}.>', permissions['subscribe'])
                for action, expected in [('publish', publish), ('subscribe', subscribe)]:
                    topics = permissions[action]
                    self.assertEqual({t for t in topics if t.startswith('aidash.wake.')}, expected)
                    self.assertTrue({'>', '*', 'aidash.>'}.isdisjoint(topics))
        self.assertNotIn('worker.east.workload.aidash.internal', self.users)
        self.assertNotIn('egress-gateway.east.workload.aidash.internal', self.users)

    def test_existing_stream_users_keep_access(self):
        activation = f'aidash.activation.v1.{DIGEST}'
        server = self.users['server.workload.aidash.internal']
        self.assertIn('aidash.eu.events', server['subscribe'])
        self.assertIn(activation, server['publish'])
        worker = self.users['worker.west.workload.aidash.internal']
        self.assertIn(f'$JS.API.CONSUMER.MSG.NEXT.AIDASH_ACT_V1_{DIGEST}.workers-v1', worker['publish'])

    def test_scope_tokens_cannot_expand_permissions(self):
        for cell, deployment in [('a.*', 'aidash://eu'), ('west', 'aidash://eu.>')]:
            with self.assertRaises(ValueError):
                configuration(cell, deployment, 'default', Path('/workload'))
        config = configuration('east', 'aidash://eu', '*.>', Path('/workload'))
        for entry in config['authorization']['users']:
            for topics in entry['permissions'].values():
                for topic in topics:
                    if topic.startswith('aidash.wake.'):
                        self.assertRegex(topic, r'^aidash\.wake\.v1\.[a-f0-9]{64}\.east\.')
                        self.assertNotIn(DIGEST, topic)
