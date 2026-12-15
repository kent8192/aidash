"""Restart lease renewal and fencing tests for stateless Task Pods (#1731)."""

import json
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from pathlib import Path
from unittest import TestCase
from unittest.mock import patch
from uuid import uuid4

from execution_pod import ExecutionPodError, helper_command
from task_layer import EMPTY_MANIFEST
from task_pod_fixtures import FakeKube
from task_pod_watch import LABEL_POD_GENERATION, LABEL_TASK_GENERATION
from task_pods import LEASE_SECONDS, TaskPods


def binding(**changes):
    return dict(
        dict(
            pod_id=str(uuid4()),
            pod_generation=1,
            task_id=str(uuid4()),
            task_generation=1,
            layer_id=str(uuid4()),
            scratch_space_id=str(uuid4()),
            base_manifest=EMPTY_MANIFEST,
            manifest_bytes=2,
        ),
        **changes,
    )


def fenced_exec_deadline(backend, pod_name):
    """Run TaskBackend.prepare_helper_exec and return the fenced-exec deadline string."""
    args, _ = backend.prepare_helper_exec(['exec', pod_name, '-c', 'execution', '--', 'true'])
    index = args.index('fenced-exec')
    return int(args[index + 2])


def run_pod_fenced_exec(root, binding_row, deadline):
    """Run pod_base.py's fenced-exec entrypoint against an in-Pod placement file."""
    placement_file = root / 'task-placement.json'
    placement_file.write_text(json.dumps(binding_row, sort_keys=True))
    pod_base_path = Path(__file__).resolve().parent / 'pod_base.py'
    runner_code = (
        'import sys; '
        'from pathlib import Path; '
        'src = Path(sys.argv[1]).read_text().replace('
        '"TASK_BINDING = \'/scratch-system/operations/.task-placement\'", '
        'f"TASK_BINDING = {sys.argv[2]!r}"); '
        'sys.argv = [sys.argv[1], "fenced-exec", sys.argv[3], sys.argv[4], "true"]; '
        'exec(compile(src, sys.argv[1], "exec"), {"__name__": "__main__", "__file__": sys.argv[1]})'
    )
    return subprocess.run(
        [
            sys.executable,
            '-c',
            runner_code,
            str(pod_base_path),
            str(placement_file),
            json.dumps(binding_row, sort_keys=True),
            str(deadline),
        ],
        capture_output=True,
        text=True,
    )


class TaskPodRestartLeaseTest(TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.cluster = FakeKube(self.root)

    def restarted_manager(self):
        manager = TaskPods(self.cluster)
        self.cluster.task_pods = manager
        return manager

    def test_command_on_live_labelled_pod_before_observations_poll_renews_lease(self):
        row = binding()
        self.cluster.claim(row)
        self.cluster.pod(row)
        pod_name = self.cluster.pod_name(row)
        manager = self.restarted_manager()
        observed = {}

        def dispatch(controller, path, body):
            observed['path'] = path
            observed['deadline'] = fenced_exec_deadline(controller.backend, pod_name)
            # Also confirm network probes via prepare_helper_exec are not refused as lease_expired.
            observed['probe_args'], _ = controller.backend.prepare_helper_exec(
                ['exec', pod_name, '-c', 'execution', '--'] + helper_command('probe', 'normal', '/root', 'user')
            )
            return {'status': 'completed', 'exit_code': 0}

        now = time.time()
        with patch('task_pods.time.time', return_value=now):
            reply = manager.request(row['task_id'], '/v2/commands/submit', {'placement': row}, dispatch)

        self.assertEqual(reply['status'], 'completed')
        self.assertEqual(observed['path'], '/v2/commands/submit')
        self.assertEqual(observed['deadline'], int(now) + LEASE_SECONDS)
        self.assertEqual(manager.deadlines[(row['pod_id'], row['pod_generation'])], int(now) + LEASE_SECONDS)
        check = run_pod_fenced_exec(self.root, row, observed['deadline'])
        self.assertEqual(check.returncode, 0, check.stderr)
        self.assertNotIn('stale Task Pod generation', check.stderr)

    def test_stale_pre_restart_lease_expires_at_is_extended_when_live_pod_matches(self):
        row = binding()
        self.cluster.claim(row)
        self.cluster.pod(row)
        pod_name = self.cluster.pod_name(row)
        manager = self.restarted_manager()
        observed = {}

        def dispatch(controller, _path, _body):
            observed['deadline'] = fenced_exec_deadline(controller.backend, pod_name)
            return {'status': 'completed'}

        now = 1_800_000_000.0
        short_deadline = int(now) + 2
        with patch('task_pods.time.time', return_value=now):
            manager.request(
                row['task_id'],
                '/v2/commands/submit',
                {'placement': row, 'lease_expires_at': short_deadline},
                dispatch,
            )
            self.assertEqual(observed['deadline'], short_deadline)
            self.assertEqual(manager.deadlines[(row['pod_id'], row['pod_generation'])], short_deadline)
            self.assertLess(observed['deadline'], int(now) + LEASE_SECONDS)

            # A call without lease_expires_at renews to now + LEASE_SECONDS.
            manager.request(
                row['task_id'],
                '/v2/commands/submit',
                {'placement': row},
                dispatch,
            )
            self.assertEqual(observed['deadline'], int(now) + LEASE_SECONDS)
            self.assertEqual(
                manager.deadlines[(row['pod_id'], row['pod_generation'])], int(now) + LEASE_SECONDS
            )

            # A subsequent call with a shorter explicit server deadline keeps max(existing, value).
            manager.request(
                row['task_id'],
                '/v2/commands/submit',
                {'placement': row, 'lease_expires_at': short_deadline},
                dispatch,
            )
            self.assertEqual(observed['deadline'], int(now) + LEASE_SECONDS)
            self.assertEqual(
                manager.deadlines[(row['pod_id'], row['pod_generation'])], int(now) + LEASE_SECONDS
            )

    def test_does_not_renew_when_pod_labels_do_not_carry_generation(self):
        row = binding(pod_generation=1, task_generation=1)
        self.cluster.claim(row)
        pod = self.cluster.pod(row)
        pod_name = self.cluster.pod_name(row)

        # Case 1: Pod label carries a different pod_generation.
        pod['metadata']['labels'][LABEL_POD_GENERATION] = '2'
        manager = self.restarted_manager()
        seen_deadline = manager.request(
            row['task_id'],
            '/v2/commands/submit',
            {'placement': row, 'lease_expires_at': int(time.time()) + 25},
            lambda c, *_: fenced_exec_deadline(c.backend, pod_name),
        )
        self.assertEqual(seen_deadline, 0)
        self.assertEqual(manager.deadlines, {})

        # Case 2: Pod label carries a different task_generation.
        pod['metadata']['labels'][LABEL_POD_GENERATION] = '1'
        pod['metadata']['labels'][LABEL_TASK_GENERATION] = '2'
        manager = self.restarted_manager()
        seen_deadline = manager.request(
            row['task_id'],
            '/v2/commands/submit',
            {'placement': row},
            lambda c, *_: fenced_exec_deadline(c.backend, pod_name),
        )
        self.assertEqual(seen_deadline, 0)
        self.assertEqual(manager.deadlines, {})

        # Case 3: Placement itself disagrees with the live Pod (stale_generation raised before renewal).
        pod['metadata']['labels'][LABEL_TASK_GENERATION] = '1'
        manager = self.restarted_manager()
        with self.assertRaises(ExecutionPodError) as stale:
            manager.request(
                row['task_id'],
                '/v2/commands/submit',
                {'placement': dict(row, pod_generation=2, task_generation=2), 'lease_expires_at': int(time.time()) + 25},
                lambda *_: {'status': 'completed'},
            )
        self.assertEqual(stale.exception.code, 'stale_generation')
        self.assertEqual(manager.deadlines, {})

        # Case 4: Pod is absent (no live Pod carries the generation).
        self.cluster.pods.clear()
        manager = self.restarted_manager()
        manager.request(
            row['task_id'],
            '/v2/files/usage',
            {'placement': row, 'lease_expires_at': int(time.time()) + 25},
            lambda *_a: {'bytes': 0},
        )
        self.assertEqual(manager.deadlines, {})

    def test_does_not_renew_for_ended_key(self):
        row = binding()
        self.cluster.claim(row)
        self.cluster.pod(row)
        manager = self.restarted_manager()
        key = (row['pod_id'], row['pod_generation'])
        manager.watch.ended.add(key)

        with self.assertRaises(ExecutionPodError) as refused:
            manager.request(
                row['task_id'],
                '/v2/commands/submit',
                {'placement': row, 'lease_expires_at': int(time.time()) + 25},
                lambda *_: {'status': 'completed'},
            )
        self.assertEqual(refused.exception.code, 'stale_generation')
        self.assertEqual(refused.exception.detail['reason'], 'pod_ended')
        self.assertEqual(manager.deadlines, {})

        # Direct renew (e.g. from observations) never revives an ended key either.
        manager.renew([{'pod_id': row['pod_id'], 'pod_generation': row['pod_generation']}], time.time())
        self.assertEqual(manager.deadlines, {})

    def test_ensure_and_checkpoint_renew_only_after_checks_pass(self):
        row = binding()
        self.cluster.claim(row)
        pod = self.cluster.pod(row)
        pod_name = self.cluster.pod_name(row)
        manager = self.restarted_manager()

        # Mismatched generation on live Pod prevents renewal on ensure.
        pod['metadata']['labels'][LABEL_POD_GENERATION] = '2'
        with self.assertRaises(ExecutionPodError):
            manager.request(row['task_id'], '/v2/pods/ensure', {'placement': row}, lambda *_: {})
        self.assertEqual(manager.deadlines, {})

        # Malformed pod-generation label on live Pod also prevents renewal on ensure.
        pod['metadata']['labels'][LABEL_POD_GENERATION] = '0'
        manager.request(row['task_id'], '/v2/pods/ensure', {'placement': row}, lambda *_: {})
        self.assertEqual(manager.deadlines, {})

        # Matching labels allow ensure to renew before running probes.
        pod['metadata']['labels'][LABEL_POD_GENERATION] = '1'
        seen = {}
        manager.request(
            row['task_id'],
            '/v2/pods/ensure',
            {'placement': row},
            lambda c, *_: seen.setdefault('deadline', fenced_exec_deadline(c.backend, pod_name)),
        )
        self.assertGreater(seen['deadline'], int(time.time()))
        self.assertIn((row['pod_id'], row['pod_generation']), manager.deadlines)

        # Fresh restarted Runner: checkpoint on live Pod renews before streaming.
        manager = self.restarted_manager()
        with patch('layer_checkpoint.stream_archive', return_value={'streamed': True}) as stream:
            result = manager.request(
                row['task_id'],
                '/v2/layer/checkpoint',
                {'placement': row, 'checkpoint': {'of': 'stint', 'id': str(uuid4())}},
                None,
            )
        self.assertEqual(result, {'streamed': True})
        stream.assert_called_once()
        self.assertIn((row['pod_id'], row['pod_generation']), manager.deadlines)

    def test_pod_whose_deadline_has_passed_without_poll_or_call_remains_fenced(self):
        row = binding()
        self.cluster.claim(row)
        self.cluster.pod(row)
        pod_name = self.cluster.pod_name(row)
        manager = self.restarted_manager()
        controller = manager.controller(row)

        # Lease was issued earlier and has now expired with no subsequent poll or server call.
        expired = int(time.time()) - 5
        manager.deadlines[(row['pod_id'], row['pod_generation'])] = expired

        deadline = fenced_exec_deadline(controller.backend, pod_name)
        self.assertEqual(deadline, expired)
        check = run_pod_fenced_exec(self.root, row, deadline)
        self.assertNotEqual(check.returncode, 0)
        self.assertIn('stale Task Pod generation', check.stderr)

        with self.assertRaises(ExecutionPodError) as probe_err:
            controller.backend.prepare_helper_exec(
                ['exec', pod_name, '-c', 'execution', '--'] + helper_command('probe', 'normal', '/root', 'user')
            )
        self.assertEqual(probe_err.exception.code, 'stale_generation')
        self.assertEqual(probe_err.exception.detail['reason'], 'lease_expired')
