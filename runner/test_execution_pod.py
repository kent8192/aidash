import unittest


class ScratchMountTest(unittest.TestCase):
    @unittest.skipUnless(__import__('os').environ.get('AIDASH_EXECUTION_MOUNTS_TEST') == '1',
                         'requires a disposable Linux container with mount capabilities')
    def test_first_command_shares_work_and_scratch(self):
        import os
        from pathlib import Path
        import shutil
        import subprocess
        import sys

        from pod_base import mount_rootfs, save_image_environment

        scratch = Path('/scratch-system/scratch')
        scratch.mkdir(parents=True)
        root = scratch.parent / 'image-root' / 'rootfs'
        (root / 'work').mkdir(parents=True)
        for name in ('bin', 'lib', 'usr'):
            source = Path('/') / name
            if source.is_symlink():
                (root / name).symlink_to(source.readlink())
            else:
                shutil.copytree(source, root / name, symlinks=True)
        Path('/.aidash-helpers').mkdir()
        save_image_environment(root.parent, {'PATH': '/bin:/usr/bin'})
        mount_rootfs(False)
        subprocess.run(
            [sys.executable, '-c',
             'import sys; from pod_base import chroot_command; '
             'chroot_command(sys.argv[1], ".", sys.argv[2:], False)',
             str(root), '/bin/sh', '-ec',
             'mkdir /work/nested; printf absolute > /work/nested/absolute.txt; printf relative > relative.txt'],
            cwd=Path(__file__).parent, env=dict(os.environ, AIDASH_PROCESS_LIMIT='128'), check=True,
        )
        self.assertEqual((root / 'work/nested/absolute.txt').read_bytes(), b'absolute')
        self.assertEqual((root / 'work/relative.txt').read_bytes(), b'relative')


class FullDiskRegressionTest(unittest.TestCase):
    def test_full_disk_releases_reserve_and_retries_recording(self):
        import errno
        import json
        import os
        import tempfile
        from pathlib import Path
        from unittest.mock import patch
        from system_changes import log
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            reserve = state / '.space-reserve'
            reserve.write_bytes(b'space')
            original = os.open
            def open_log(*args):
                if reserve.exists():
                    raise OSError(errno.ENOSPC, 'full')
                return original(*args)
            with patch('system_changes.os.open', side_effect=open_log):
                log(state, gap='overflow')
            self.assertEqual(json.loads((state / 'changes.jsonl').read_text())['gap'], 'overflow')
            self.assertFalse(reserve.exists())

    def test_gap_lines_are_rate_limited(self):
        import json
        import tempfile
        from pathlib import Path
        import system_changes
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            system_changes._last_gap.clear()
            system_changes.log(state, gap='repeated')
            system_changes.log(state, gap='repeated')
            lines = (state / 'changes.jsonl').read_text().splitlines()
            self.assertEqual([json.loads(line)['gap'] for line in lines], ['repeated'])

    def test_usage_sample_reports_the_guest_ceiling_not_the_samplers_own_limit(self):
        # #1383: PID 1 ran under RLIMIT_NPROC 64 while commands had the guard-verified
        # 320, so a Pod with ~52 threads refused every new command.
        import json
        import tempfile
        from pathlib import Path
        from unittest.mock import patch
        import system_changes
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            proc = root / 'proc'
            (proc / '1').mkdir(parents=True)
            (proc / 'meminfo').write_text('MemTotal: 1000 kB\nMemAvailable: 750 kB\n')
            (proc / '1' / 'status').write_text('Name:\tnode\nThreads:\t60\n')
            state = root / 'state'
            state.mkdir()

            def fake_path(value, *rest):
                text = str(value)
                return Path(str(proc) + text[len('/proc'):], *rest) if text.startswith('/proc') else Path(value, *rest)

            with patch.object(system_changes, 'Path', side_effect=fake_path), \
                    patch.dict('os.environ', {'AIDASH_POD_UID': 'pod'}), \
                    patch('resource.getrlimit', return_value=(64, 64)):
                system_changes.publish_usage(state, 320)
            sample = json.loads((state / 'pod-usage.json').read_text())
        self.assertEqual((sample['threads'], sample['process_limit']), (60, 320))
        self.assertLess(100 * sample['threads'] // sample['process_limit'], 80)


class ImageEnvironmentRegressionTest(unittest.TestCase):
    def test_image_environment_is_applied_only_to_guest_commands(self):
        import tempfile
        from pathlib import Path
        from unittest.mock import patch
        from pod_base import chroot_command, save_image_environment
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / 'rootfs'
            root.mkdir()
            save_image_environment(root.parent, {'PATH': '/opt/rust/bin:/usr/bin', 'CARGO_HOME': '/cargo',
                                                 'AIDASH_PROCESS_LIMIT': 'evil', 'HTTPS_PROXY': 'http://image-proxy',
                                                 'NO_PROXY': 'image-value'})
            proxy_env = {key: 'http://aidash:token@proxy' for key in
                         ('HTTP_PROXY', 'HTTPS_PROXY', 'http_proxy', 'https_proxy')}
            proxy_env.update({'NO_PROXY': 'localhost,127.0.0.1,::1,proxy',
                              'no_proxy': 'localhost,127.0.0.1,::1,proxy'})
            with patch('pod_base.enter_user_root'), patch('os.execvpe') as execute, \
                 patch.dict('os.environ', dict(proxy_env, AIDASH_PROCESS_LIMIT='128'), clear=True):
                chroot_command(str(root), '.', ['/bin/sh'], False)
            env = execute.call_args.args[2]
            self.assertEqual(env['PATH'], '/opt/rust/bin:/usr/bin')
            self.assertEqual(env['CARGO_HOME'], '/cargo')
            for key, value in proxy_env.items():
                self.assertEqual(env[key], value)
            self.assertNotIn('AIDASH_PROCESS_LIMIT', env)


class StartupStorageRegressionTest(unittest.TestCase):
    def test_reopening_a_completed_system_reset_preserves_later_edits(self):
        import tempfile
        from pathlib import Path
        from pod_base import initialize_system_root
        with tempfile.TemporaryDirectory() as directory:
            image, store = Path(directory) / 'image', Path(directory) / 'store'
            image.mkdir()
            self.assertTrue(initialize_system_root(image, store, reset=True, image_identity='digest', reset_request='failed-uid'))
            edit = store / 'rootfs' / 'edit'
            edit.write_text('after reset')
            self.assertFalse(initialize_system_root(image, store, reset=True, image_identity='digest', reset_request='failed-uid'))
            self.assertEqual(edit.read_text(), 'after reset')

    def test_apt_config_replaces_guest_link_on_reuse(self):
        import tempfile
        from pathlib import Path
        from pod_base import initialize_system_root
        with tempfile.TemporaryDirectory() as directory:
            store = Path(directory)
            apt = store / 'rootfs/etc/apt/apt.conf.d'
            apt.mkdir(parents=True)
            outside = store / 'outside'
            outside.write_text('untouched')
            (apt / '99-aidash-sandbox').symlink_to(outside)
            self.assertFalse(initialize_system_root('/', store))
            self.assertEqual(outside.read_text(), 'untouched')
            self.assertEqual((apt / '99-aidash-sandbox').read_text(), 'APT::Sandbox::User "root";\n')


class PythonSessionTest(unittest.TestCase):
    def test_cells_share_state_within_one_run(self):
        import os
        import subprocess
        import sys
        import tempfile
        import time
        from pathlib import Path
        from python_session import send_cell
        with tempfile.TemporaryDirectory() as directory:
            socket_path = os.path.relpath(Path(directory) / 'session.sock')
            server_path = os.path.relpath(Path(directory) / 'session.sock', Path(__file__).parent)
            server = subprocess.Popen([sys.executable, '-I', 'python_session.py', 'serve', server_path],
                                      cwd=Path(__file__).parent, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                deadline = time.monotonic() + 3
                while not os.path.exists(socket_path) and time.monotonic() < deadline:
                    time.sleep(.01)
                first = send_cell(socket_path, 'value = 41', 2, 1024)
                second = send_cell(socket_path, 'value + 1', 2, 1024)
                self.assertEqual(first['status'], 'completed')
                self.assertEqual(second['stdout'], '42\n')
            finally:
                server.terminate()
                server.wait(timeout=3)
                server.stderr.close()

    def test_each_cell_uses_its_requested_working_directory(self):
        import os
        import subprocess
        import sys
        import tempfile
        import time
        from pathlib import Path
        from python_session import send_cell
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'child').mkdir()
            socket_path = os.path.relpath(root / 'session.sock')
            server = subprocess.Popen([sys.executable, '-I', str(Path(__file__).resolve().parent / 'python_session.py'),
                                       'serve', 'session.sock'], cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                deadline = time.monotonic() + 3
                while not os.path.exists(socket_path) and time.monotonic() < deadline:
                    time.sleep(.01)
                result = send_cell(socket_path, "open('relative', 'w').write('ok')", 2, 1024, cwd='child')
                self.assertEqual(result['status'], 'completed')
                self.assertEqual((root / 'child' / 'relative').read_text(), 'ok')
                self.assertEqual(send_cell(socket_path, "__import__('os').getcwd()", 2, 1024)['stdout'], repr(str(root.resolve())) + '\n')
            finally:
                server.terminate()
                server.wait(timeout=3)
                server.stderr.close()

    def test_first_cell_in_a_new_thread_creates_its_task_folder(self):
        import os
        import subprocess
        import sys
        import tempfile
        import time
        import uuid
        from pathlib import Path
        from python_session import send_cell
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            thread = str(uuid.uuid4())
            (root / 'outside').mkdir()
            (root / 'threads').mkdir()
            socket_path = os.path.relpath(root / 'session.sock')
            server = subprocess.Popen([sys.executable, '-I', str(Path(__file__).resolve().parent / 'python_session.py'),
                                       'serve', 'session.sock'], cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                deadline = time.monotonic() + 3
                while not os.path.exists(socket_path) and time.monotonic() < deadline:
                    time.sleep(.01)
                result = send_cell(socket_path, "open('first', 'w').write('ok')", 2, 1024, cwd=f'threads/{thread}')
                self.assertEqual(result['status'], 'completed', result)
                self.assertEqual((root / 'threads' / thread / 'first').read_text(), 'ok')
                # A Thread folder replaced by a link is refused, not followed.
                linked = str(uuid.uuid4())
                os.symlink(root / 'outside', root / 'threads' / linked, target_is_directory=True)
                refused = send_cell(socket_path, "open('escaped', 'w').write('no')", 2, 1024, cwd=f'threads/{linked}')
                self.assertEqual(refused['status'], 'failed')
                self.assertFalse((root / 'outside' / 'escaped').exists())
            finally:
                server.terminate()
                server.wait(timeout=3)
                server.stderr.close()

    def test_cell_captures_file_descriptors_and_subprocess_output(self):
        import os
        import subprocess
        import sys
        import tempfile
        import time
        from pathlib import Path
        from python_session import send_cell
        with tempfile.TemporaryDirectory() as directory:
            socket_path = os.path.relpath(Path(directory) / 'session.sock')
            server_path = os.path.relpath(Path(directory) / 'session.sock', Path(__file__).parent)
            server = subprocess.Popen([sys.executable, '-I', 'python_session.py', 'serve', server_path],
                                      cwd=Path(__file__).parent, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                deadline = time.monotonic() + 3
                while not os.path.exists(socket_path) and time.monotonic() < deadline:
                    time.sleep(.01)
                result = send_cell(socket_path, "import os, subprocess; os.write(1, b'fd!'); subprocess.run(['/bin/echo', 'child'])", 2, 128)
                self.assertIn('fd!', result['stdout'])
                self.assertIn('child', result['stdout'])
                limited = send_cell(socket_path, "__import__('os').write(2, b'x' * 1000)", 2, 10)
                self.assertEqual(len(limited['stdout']), 10)
                self.assertTrue(limited['truncated'])
            finally:
                server.terminate()
                server.wait(timeout=3)
                server.stderr.close()

    def test_cell_output_is_bounded(self):
        import os
        import subprocess
        import sys
        import tempfile
        import time
        from pathlib import Path
        from python_session import send_cell
        with tempfile.TemporaryDirectory() as directory:
            socket_path = os.path.relpath(Path(directory) / 'session.sock')
            server_path = os.path.relpath(Path(directory) / 'session.sock', Path(__file__).parent)
            server = subprocess.Popen([sys.executable, '-I', 'python_session.py', 'serve', server_path],
                                      cwd=Path(__file__).parent, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                deadline = time.monotonic() + 3
                while not os.path.exists(socket_path) and time.monotonic() < deadline:
                    time.sleep(.01)
                result = send_cell(socket_path, 'print("x" * 100)', 2, 10)
                self.assertEqual(result['stdout'], 'x' * 10)
                self.assertTrue(result['truncated'])
            finally:
                server.terminate()
                server.wait(timeout=3)
                server.stderr.close()

    def test_cell_waits_for_interpreter_startup(self):
        import os
        import subprocess
        import sys
        import tempfile
        from pathlib import Path
        from python_session import send_cell
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.relpath(Path(directory) / 'delayed.sock')
            script = ('import time,sys; time.sleep(.2); '
                      'sys.path.insert(0,sys.argv[1]); from python_session import serve; serve(sys.argv[2])')
            server = subprocess.Popen([sys.executable, '-I', '-c', script, str(Path(__file__).parent), path],
                                      stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                result = send_cell(path, '2 + 3', 2, 1024)
                self.assertEqual(result['stdout'], '5\n')
            finally:
                server.terminate()
                server.wait(timeout=3)
                server.stderr.close()


class BootstrapReadinessRegressionTest(unittest.TestCase):
    def test_bootstrap_reports_ready_only_after_mounts_and_initialization(self):
        import tempfile
        from pathlib import Path
        from unittest.mock import patch
        import pod_base
        with tempfile.TemporaryDirectory() as directory:
            marker = str(Path(directory) / 'ready')
            tracker = str(Path(directory) / 'tracker')
            Path(tracker).write_text('stale')
            output = Path(directory) / 'output'
            output.mkdir()
            (output / 'old.stdout').write_text('old')
            def mount(_docker):
                self.assertFalse(pod_base.bootstrap_ready())
                self.assertTrue(Path(tracker).exists())
            with patch.object(pod_base, 'BOOTSTRAP_READY_PATH', marker, create=True), \
                 patch.object(pod_base, 'BOOTSTRAP_TRACKER_PATH', tracker, create=True), \
                 patch.object(pod_base, 'OUTPUT_DIRECTORY', str(Path(directory) / 'output')), \
                 patch.dict('os.environ', {'AIDASH_POD_UID': 'pod-uid', 'AIDASH_PROCESS_LIMIT': '128'}), \
                 patch('os.getpid', return_value=2), \
                 patch('resource.setrlimit'), patch.object(pod_base, 'mount_rootfs', side_effect=mount), \
                 patch('signal.pause', side_effect=InterruptedError):
                with self.assertRaises(InterruptedError):
                    pod_base.bootstrap()
                self.assertTrue(pod_base.bootstrap_ready())
                self.assertFalse(Path(tracker).exists())
                self.assertEqual(list(output.iterdir()), [])
                with patch.dict('os.environ', {'AIDASH_POD_UID': 'other'}):
                    self.assertFalse(pod_base.bootstrap_ready())

    def test_bootstrap_continues_when_output_directory_cannot_be_created(self):
        import errno
        import tempfile
        from pathlib import Path
        from unittest.mock import patch
        import pod_base
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / 'output'
            original_mkdir = Path.mkdir
            def mkdir(path, *args, **kwargs):
                if path == output:
                    raise OSError(errno.ENOSPC, 'full')
                return original_mkdir(path, *args, **kwargs)
            with patch.object(pod_base, 'BOOTSTRAP_READY_PATH', str(Path(directory) / 'ready')), \
                 patch.object(pod_base, 'BOOTSTRAP_TRACKER_PATH', str(Path(directory) / 'tracker')), \
                 patch.object(pod_base, 'OUTPUT_DIRECTORY', str(output)), \
                 patch.dict('os.environ', {'AIDASH_POD_UID': 'uid', 'AIDASH_PROCESS_LIMIT': '128'}), \
                 patch('os.getpid', return_value=2), \
                 patch('resource.setrlimit'), patch.object(pod_base, 'mount_rootfs'), \
                 patch.object(Path, 'mkdir', mkdir), patch('signal.pause', side_effect=InterruptedError):
                with self.assertRaises(InterruptedError):
                    pod_base.bootstrap()
                self.assertTrue(pod_base.bootstrap_ready())


class InitGateTest(unittest.TestCase):
    def test_image_initialization_waits_for_guard_receipt(self):
        import tempfile
        import threading
        from pathlib import Path
        from prepare_helpers import wait_for_guard
        with tempfile.TemporaryDirectory() as directory:
            receipt = Path(directory) / 'guard-ready'
            with self.assertRaises(TimeoutError):
                wait_for_guard(receipt, timeout=.05)
            timer = threading.Timer(.05, receipt.touch)
            timer.start()
            try:
                wait_for_guard(receipt, timeout=1)
            finally:
                timer.join()


class TrustedProbeRegressionTest(unittest.TestCase):
    def test_probe_enforces_the_lower_process_ceiling(self):
        import resource
        from unittest.mock import patch
        from pod_base import enter_user_root

        for probe, hard, expected in ((None, 16, 16), (8, 16, 8), (None, resource.RLIM_INFINITY, 128)):
            with self.subTest(probe=probe, hard=hard), \
                    patch('pod_base.guest_process_limit', return_value=128), \
                    patch('pod_base.validate_system_root'), patch('os.chroot'), \
                    patch('pod_base.enter_working_directory'), patch('pod_base.drop_user_capabilities'), \
                    patch('pod_base.lock_process_limit') as lock, \
                    patch('resource.getrlimit', return_value=(hard, hard)), patch('resource.setrlimit') as set_limit:
                enter_user_root('/rootfs', '.', False, probe_ceiling=probe)
                set_limit.assert_called_once_with(resource.RLIMIT_NPROC, (expected, expected))
                lock.assert_called_once_with()

    def test_rejects_symlinked_system_root(self):
        import tempfile
        from pathlib import Path
        from pod_base import validate_system_root
        with tempfile.TemporaryDirectory() as directory:
            image = Path(directory) / 'image-root'
            image.mkdir()
            (image / 'rootfs').symlink_to('/')
            with self.assertRaises(ValueError):
                validate_system_root(str(image / 'rootfs'))


class ExecProcessLimitTest(unittest.TestCase):
    @unittest.skipUnless(__import__('sys').platform == 'linux', 'requires Linux seccomp')
    def test_chroot_exec_applies_limit_to_new_process(self):
        import os
        import subprocess
        import sys
        code = r"""
import os, resource
from unittest.mock import patch
from pod_base import chroot_command
os.environ['AIDASH_PROCESS_LIMIT'] = '128'
def execute(*args):
    print(*resource.getrlimit(resource.RLIMIT_NPROC))
with patch('os.chroot'), patch('pod_base.enter_working_directory'), patch('pod_base.validate_system_root'), patch('pod_base.image_environment', return_value={}), patch('pod_base.drop_user_capabilities'), patch('os.execvpe', execute):
    chroot_command('/rootfs', '.', ['/bin/true'], False)
"""
        result = subprocess.run([sys.executable, '-c', code], cwd=os.path.dirname(__file__),
                                capture_output=True, text=True, check=True)
        self.assertEqual(result.stdout.strip(), '128 128')


class AdmissionGateOrderTest(unittest.TestCase):
    def test_spoof_probe_contains_requested_source_and_nonce(self):
        import socket
        import struct
        from network_probe import spoof_packet
        packet = spoof_packet('192.0.2.1', '198.51.100.2', 18081, b'nonce')
        self.assertEqual(socket.inet_ntoa(packet[12:16]), '192.0.2.1')
        self.assertEqual(socket.inet_ntoa(packet[16:20]), '198.51.100.2')
        self.assertEqual(struct.unpack('!H', packet[22:24])[0], 18081)
        self.assertTrue(packet.endswith(b'nonce'))


class ReviewRegressionTest(unittest.TestCase):
    @unittest.skipUnless(__import__('sys').platform == 'linux', 'requires inotify')
    def test_changes_preserve_candidates_and_rescan_created_directories(self):
        import os
        import tempfile
        from pathlib import Path
        from system_changes import Tree
        import json
        with tempfile.TemporaryDirectory() as d:
            root, state = Path(d) / 'root', Path(d)
            root.mkdir()
            tree = Tree(root)
            try:
                (root / 'first').write_text('a')
                tree.drain(state, {1: ('one', 'run-one')})
                (root / 'new').mkdir()
                (root / 'new/second').write_text('b')
                tree.drain(state, {1: ('one', 'run-one'), 2: ('two', 'run-two')})
                records = [json.loads(line) for line in (state / 'changes.jsonl').read_text().splitlines()]
                self.assertEqual(records[0]['run_id'], 'run-one')
                found = next(r for r in records if 'new/second' in r['changes']['added'])
                self.assertEqual(found['run_ids'], ['run-one', 'run-two'])
                self.assertEqual(found['attribution'], 'ambiguous')
            finally:
                os.close(tree.fd)

    @unittest.skipUnless(__import__('sys').platform == 'linux', 'requires inotify')
    def test_moving_a_tree_outside_the_root_releases_its_kernel_watches(self):
        import os
        import tempfile
        from pathlib import Path
        from system_changes import Tree

        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            root = state / 'root'
            root.mkdir()
            tree = Tree(root)
            try:
                for i in range(5):
                    branch = root / f'tree-{i}'
                    (branch / 'child').mkdir(parents=True)
                    tree.drain(state, {})
                    branch.rename(state / branch.name)
                    tree.drain(state, {})
                    fdinfo = Path(f'/proc/self/fdinfo/{tree.fd}').read_text()
                    self.assertEqual(list(tree.directories.values()), [''])
                    self.assertEqual(fdinfo.count('inotify wd:'), 1)
            finally:
                os.close(tree.fd)

    def test_system_change_offset_survives_rotation_and_retention(self):
        import base64
        import json
        import tempfile
        from pathlib import Path
        from unittest.mock import patch
        from system_changes import log, read_chunk

        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            with patch('system_changes.CHANGE_LOG_BYTES', 1):
                log(state, changes={'added': ['first']})
                first = read_chunk(state, 0, 1024)
                log(state, changes={'added': ['second']})
                second = read_chunk(state, first['next_offset'], 1024)
                log(state, changes={'added': ['third']})
                log(state, changes={'added': ['fourth']})
                log(state, changes={'added': ['fifth']})
                earliest = read_chunk(state, 0, 1024)
            self.assertEqual(json.loads(base64.b64decode(second['data']))['changes']['added'], ['second'])
            self.assertEqual(json.loads(base64.b64decode(earliest['data']))['changes']['added'], ['second'])
            self.assertEqual(earliest['next_offset'], second['next_offset'])
            self.assertFalse(earliest['eof'])

    def test_large_system_change_leaves_a_readable_gap(self):
        import base64
        import json
        import tempfile
        from pathlib import Path
        from system_changes import CHANGE_RECORD_BYTES, log, read_chunk

        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            log(state, changes={'added': ['a' * 300] * 1000})
            log(state, changes={'added': ['later']})
            result = read_chunk(state, 0, CHANGE_RECORD_BYTES)
            rows = [json.loads(line) for line in base64.b64decode(result['data']).splitlines()]
            self.assertIn('gap', rows[0])
            self.assertEqual(rows[1]['changes']['added'], ['later'])

    def test_an_oversized_legacy_change_does_not_hide_the_rest_of_the_log(self):
        import base64
        import json
        import tempfile
        from pathlib import Path
        from system_changes import CHANGE_RECORD_BYTES, log, read_chunk

        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            old_record = json.dumps({'changes': {'added': ['old'] * CHANGE_RECORD_BYTES}}) + '\n'
            (state / 'changes.jsonl').write_text(old_record)
            log(state, changes={'added': ['later']})
            gap = read_chunk(state, 0, CHANGE_RECORD_BYTES)
            self.assertEqual(gap['data'], '')
            self.assertEqual(gap['next_offset'], len(old_record))
            self.assertFalse(gap['eof'])
            later = read_chunk(state, gap['next_offset'], CHANGE_RECORD_BYTES)
            self.assertEqual(json.loads(base64.b64decode(later['data']))['changes']['added'], ['later'])

    def test_image_subpath_cannot_point_at_bookkeeping(self):
        import tempfile
        from pathlib import Path
        from prepare_helpers import prepare_image_subpath
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'operations').mkdir()
            (root / 'image-root').symlink_to('operations')
            with self.assertRaisesRegex(ValueError, 'symlink'):
                prepare_image_subpath(root / 'image-root')
