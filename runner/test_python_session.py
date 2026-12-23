import unittest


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
