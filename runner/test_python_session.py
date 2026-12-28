import os
import subprocess
import sys
import tempfile
import time
import unittest
import uuid
from contextlib import contextmanager
from pathlib import Path

from python_session import send_cell


@contextmanager
def session(*, use_temp_cwd=False):
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        runner = Path(__file__).resolve().parent
        cwd = root if use_temp_cwd else runner
        socket_path = os.path.relpath(root / 'session.sock')
        server_path = os.path.relpath(root / 'session.sock', cwd)
        server = subprocess.Popen(
            [sys.executable, '-I', str(runner / 'python_session.py'), 'serve', server_path],
            cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )
        try:
            deadline = time.monotonic() + 3
            while not os.path.exists(socket_path) and time.monotonic() < deadline:
                time.sleep(.01)
            yield root, socket_path
        finally:
            server.terminate()
            server.wait(timeout=3)
            server.stderr.close()


class PythonSessionTest(unittest.TestCase):

    def test_first_cell_in_a_new_thread_creates_its_task_folder(self):
        with session(use_temp_cwd=True) as (root, socket_path):
            thread = str(uuid.uuid4())
            (root / 'outside').mkdir()
            (root / 'threads').mkdir()
            result = send_cell(socket_path, "open('first', 'w').write('ok')", 2, 1024, cwd=f'threads/{thread}')
            self.assertEqual(result['status'], 'completed', result)
            self.assertEqual((root / 'threads' / thread / 'first').read_text(), 'ok')
            # A Thread folder replaced by a link is refused, not followed.
            linked = str(uuid.uuid4())
            os.symlink(root / 'outside', root / 'threads' / linked, target_is_directory=True)
            refused = send_cell(socket_path, "open('escaped', 'w').write('no')", 2, 1024, cwd=f'threads/{linked}')
            self.assertEqual(refused['status'], 'failed')
            self.assertFalse((root / 'outside' / 'escaped').exists())

    def test_cell_captures_file_descriptors_and_subprocess_output(self):
        with session() as (_, socket_path):
            result = send_cell(socket_path, "import os, subprocess; os.write(1, b'fd!'); subprocess.run(['/bin/echo', 'child'])", 2, 128)
            self.assertIn('fd!', result['stdout'])
            self.assertIn('child', result['stdout'])
            limited = send_cell(socket_path, "__import__('os').write(2, b'x' * 1000)", 2, 10)
            self.assertEqual(len(limited['stdout']), 10)
            self.assertTrue(limited['truncated'])

