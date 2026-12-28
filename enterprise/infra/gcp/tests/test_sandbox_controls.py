# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Applied-output and generated-command contracts; no cloud acceptance claimed."""
import importlib
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

SANDBOX = Path(__file__).resolve().parents[1] / 'sandbox'
with mock.patch.object(sys, 'path', [str(SANDBOX), *sys.path]):
    controls = importlib.import_module('controls')
    recipes = importlib.import_module('recipes')


class ControlContracts(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        self.m = dict(schema=1, run_id='a' * 32, source_sha='b' * 40, broker_digest='sha256:' + 'c' * 64,
            billing_account='ABCDEF-ABCDEF-ABCDEF', parent='none', environment='test', status='created',
            projects={'app': {'id': 'aidash-sbx-app-one', 'number': '1000'}, 'byok': {'id': 'aidash-sbx-byok-one', 'number': '1001'}})
        self.app = self.m['projects']['app']['id']
        def sa(name):
            return name + '@' + self.app + '.iam.gserviceaccount.com'
        self.bootstrap = {'configuration': {'value': {'project_id': self.app, 'deploy_service_account': sa('aidash-deploy'), 'broker_service_accounts': {'test': sa('aidash-test-broker')}}}}
        self.environments = {'environments': {'value': {'test': {'server_service_account': sa('adactualhash-server'), 'worker_service_account': sa('adactualhash-worker'), 'egress_service_account': sa('adactualhash-egress'),
            'node_pool': 'aidash-test-123456789abc', 'byok_project_id': self.m['projects']['byok']['id'],
            'gcip': {'tenant_bindings': {'tenant-A': 'sandbox-own', 'tenant-B': 'sandbox-other'}}}}}}
        self.pool = {'config': {'serviceAccount': sa('actual-configured-node')}}
        self.service = {'status': {'url': 'https://aidash-test-credential-broker-abc-uc.a.run.app', 'latestReadyRevisionName': 'aidash-test-credential-broker-00001-abc'}}
        self.r = controls.select_resources(self.m, self.bootstrap, self.environments, self.pool, self.service)
        self.path = self.directory / 'manifest.json'
        self.path.write_text(json.dumps(self.m))
        (self.directory / 'resources.json').write_text(json.dumps(self.r))

    def instance(self):
        with mock.patch.object(controls, 'owned', return_value={'lifecycleState': 'ACTIVE'}):
            return controls.Controls(self.path)

    def test_wrong_project_outputs_fail_before_generating_commands(self):
        self.bootstrap['configuration']['value']['project_id'] = 'production-project'
        with self.assertRaises(controls.Refused):
            controls.select_resources(self.m, self.bootstrap, self.environments, self.pool, self.service)

    def test_restore_requires_observed_removal_of_temporary_grants(self):
        control = self.instance()
        policy = {'bindings': [{'role': 'roles/iam.serviceAccountUser', 'members': ['serviceAccount:' + self.r['deploy']]}], 'etag': 'old'}
        baseline = {identity: policy for identity in (self.r['broker'], self.r['control'], self.r['delegate_target'])}
        file = self.directory / 'deny-policies-baseline.json'
        file.write_text(json.dumps(baseline))
        (self.directory / 'deny-keys-baseline.json').write_text(json.dumps({self.r['broker']: [], self.r['control']: []}))
        def cloud(project, *words):
            if 'get-iam-policy' in words:
                return {'etag': 'fresh', 'bindings': policy['bindings'] + [{'role': 'roles/iam.serviceAccountTokenCreator', 'members': ['serviceAccount:' + self.r['deploy']]}]}
            return {}
        with mock.patch.object(controls, 'cloud', side_effect=cloud):
            with self.assertRaises(controls.Refused):
                control.restore_deny(None)
        self.assertTrue(file.exists())

    def test_restore_revokes_new_broker_and_control_keys_and_retries_interruption(self):
        control = self.instance()
        identities = (self.r['broker'], self.r['control'], self.r['delegate_target'])
        baseline = {identity: {'bindings': [], 'etag': 'old'} for identity in identities}
        file = self.directory / 'deny-policies-baseline.json'
        file.write_text(json.dumps(baseline))
        def keyname(identity, suffix):
            return 'projects/' + self.app + '/serviceAccounts/' + identity + '/keys/' + suffix
        original = {identity: [{'name': keyname(identity, 'original')}] for identity in identities[:2]}
        (self.directory / 'deny-keys-baseline.json').write_text(json.dumps(original))
        current = {identity: keys + [{'name': keyname(identity, 'unexpected')}] for identity, keys in original.items()}
        deletes = []
        interrupted = [True]
        def cloud(project, *words):
            self.assertEqual(project, self.app)
            if 'get-iam-policy' in words:
                return {'bindings': [], 'etag': 'fresh'}
            if 'set-iam-policy' in words:
                self.assertEqual(json.loads(Path(words[-1]).read_text())['etag'], 'fresh')
                return {}
            identity = next(word.split('=', 1)[1] for word in words if word.startswith('--iam-account='))
            if 'list' in words:
                return list(current[identity])
            self.assertIn('delete', words)
            deletes.append((identity, words[4]))
            if identity == self.r['control'] and interrupted[0]:
                interrupted[0] = False
                raise controls.Refused('interrupted')
            current[identity] = [key for key in current[identity] if key['name'].rsplit('/', 1)[1] != words[4]]
            return {}
        with mock.patch.object(controls, 'cloud', side_effect=cloud):
            with self.assertRaises(controls.Refused):
                control.restore_deny(None)
            self.assertTrue(file.exists())
            control.restore_deny(None)
        self.assertEqual(current, original)
        self.assertIn((self.r['broker'], 'unexpected'), deletes)
        self.assertIn((self.r['control'], 'unexpected'), deletes)
        self.assertTrue(all(key != 'original' for _, key in deletes))
        self.assertFalse(file.exists())

    def test_key_snapshot_failure_prevents_all_fixture_grants(self):
        control = self.instance()
        commands = []
        def cloud(project, *words):
            commands.append(words)
            if 'get-iam-policy' in words:
                return {'bindings': [], 'etag': 'old'}
            if '--iam-account=' + self.r['broker'] in words:
                raise controls.Refused('key inventory unavailable')
            return []
        with mock.patch.object(controls, 'cloud', side_effect=cloud):
            with self.assertRaises(controls.Refused):
                control.deny_fixtures(None)
        self.assertFalse(any('add-iam-policy-binding' in words for words in commands))
        self.assertFalse((self.directory / 'deny-policies-baseline.json').exists())

    def test_last_broker_undelete_recovers_identity_policy_and_tags_for_each_outcome(self):
        for outcome in ('deny', 'allow', 'tags_lost', 'interrupted'):
            with self.subTest(outcome=outcome):
                self.check_broker_undelete_outcome(outcome)

    def check_broker_undelete_outcome(self, outcome):
        control = self.instance()
        control.record('control-delete-undelete', self.r['control'], 'same_identity_restored', tag_count=0)
        journal = self.directory / 'broker-undelete-recovery.json'
        journal.unlink(missing_ok=True)
        uid = '12345'
        resource = 'projects/' + self.app + '/serviceAccounts/' + uid
        parent = '//iam.googleapis.com/' + resource
        original_policy = {'etag': 'old', 'bindings': [{'role': 'roles/iam.serviceAccountUser', 'members': ['serviceAccount:' + self.r['deploy']]}]}
        tag = {'name': 'tagBindings/fixture', 'tagValue': 'tagValues/123', 'parent': parent}
        state = {'deleted': False, 'tags': [tag], 'policy': original_policy, 'restore_fails': outcome == 'interrupted'}
        events = []
        def cloud(project, *words):
            self.assertEqual(project, self.app)
            if 'bindings' in words:
                if 'create' in words:
                    state['tags'] = [tag]
                    return tag
                return state['tags']
            if 'get-iam-policy' in words:
                return {**state['policy'], 'etag': 'fresh'}
            if 'set-iam-policy' in words:
                restored = json.loads(Path(words[-1]).read_text())
                self.assertEqual(restored['etag'], 'fresh')
                state['policy'] = restored
                return restored
            if 'delete' in words:
                durable = json.loads(journal.read_text())
                self.assertEqual(durable['stage'], 'delete_pending')
                self.assertEqual(durable['unique_id'], uid)
                self.assertEqual(durable['policy'], {**original_policy, 'etag': 'fresh'})
                self.assertEqual(durable['tags'], [tag])
                events.append('admin-delete')
                state['deleted'] = True
                if outcome == 'tags_lost':
                    state['tags'] = []
                if outcome == 'interrupted':
                    raise controls.Refused('lost delete response')
                return {}
            return {'uniqueId': uid, 'disabled': False}
        def request(spec, token, project):
            if spec['method'] == 'GET':
                return (404, {}) if state['deleted'] else (200, {'uniqueId': uid, 'disabled': False})
            self.assertEqual(spec['url'], 'https://iam.googleapis.com/v1/' + resource + ':undelete')
            if token == 'deploy':
                events.append('deploy-undelete')
                self.assertTrue(state['deleted'])
                if outcome == 'allow':
                    state['deleted'] = False
                    return 200, {}
                return 403, {'error': {'status': 'PERMISSION_DENIED', 'details': [{'@type': 'type.googleapis.com/google.rpc.ErrorInfo', 'domain': 'iam.googleapis.com', 'reason': 'IAM_PERMISSION_DENIED', 'metadata': {'permission': 'iam.serviceAccounts.undelete', 'resource': resource}}]}}
            events.append('admin-undelete')
            if state['restore_fails']:
                return 503, {}
            state['deleted'] = False
            state['policy'] = {'etag': 'after', 'bindings': []}
            return 200, {'uniqueId': uid}
        with mock.patch.object(controls, 'cloud', side_effect=cloud), mock.patch.object(controls, 'request', side_effect=request), mock.patch.object(control, 'token', side_effect=lambda identity=None: 'deploy' if identity else 'admin'):
            if outcome == 'deny':
                control.broker_undelete_last(None)
            else:
                with self.assertRaises(controls.Refused):
                    control.broker_undelete_last(None)
            if outcome == 'interrupted':
                self.assertEqual(json.loads(journal.read_text())['stage'], 'restore_pending')
                state['restore_fails'] = False
                control.recover_broker(None)
        self.assertFalse(state['deleted'])
        self.assertEqual(state['policy']['bindings'], original_policy['bindings'])
        self.assertEqual(state['tags'], [tag])
        self.assertEqual(json.loads(journal.read_text())['stage'], 'restored')
        if outcome != 'interrupted':
            rows = json.loads((self.directory / 'controls-evidence.json').read_text())
            result = [row for row in rows if row['case'] == 'broker-undelete'][-1]
            self.assertEqual(result['observed'], {'deny': 'passed', 'allow': 'failed', 'tags_lost': 'inconclusive_tag_state'}[outcome])
            self.assertEqual(events[:2], ['admin-delete', 'deploy-undelete'])



if __name__ == '__main__':
    unittest.main()
