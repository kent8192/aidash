"""Shell tool commands run under Bash when the image has it (#1851)."""
import ast
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import sandbox_v2
from sandbox_v2 import SHELL_SELECTOR, shell_command

OPERATION = 'e6ded09d-f783-4ce8-98e9-dbfca68884f1'


def run(argv):
    return subprocess.run(argv, capture_output=True, text=True, timeout=10, check=False)


class ShellSelectionTest(unittest.TestCase):
    @unittest.skipUnless(os.access('/bin/bash', os.X_OK), 'needs /bin/bash')
    def test_brace_expansion_names_both_files(self):
        result = run(shell_command('echo {ocr.md,log.json}'))
        self.assertEqual((result.returncode, result.stdout), (0, 'ocr.md log.json\n'))

    def test_without_bash_the_command_still_runs_under_sh(self):
        missing = SHELL_SELECTOR.replace('/bin/bash', '/nonexistent/bash')
        result = run(['/bin/sh', '-c', missing, 'aidash-shell', 'echo fallback; exit 7'])
        self.assertEqual((result.returncode, result.stdout), (7, 'fallback\n'))

    def test_the_command_is_one_argument_whatever_it_quotes(self):
        code = """printf '%s|' "a b" '$1' "$#"; echo"""
        self.assertEqual(run(shell_command(code)).stdout, 'a b|$1|0|\n')

    def test_supervised_commands_launch_through_the_selector(self):
        def launch(argv, *_args, **_kwargs):
            result = run(argv)
            return {'status': 'completed', 'exit_code': result.returncode, 'stdout': result.stdout}

        def passthrough(_mode, _root, _cwd, *argv):
            return list(argv)

        with tempfile.TemporaryDirectory() as directory, \
             patch.object(sandbox_v2, 'OPERATION_DIRECTORY', directory), \
             patch.dict('os.environ', {'AIDASH_POD_UID': 'uid'}), \
             patch.object(sandbox_v2, 'process_start_time', return_value=42), \
             patch('signal.signal'), \
             patch('execution_pod.chroot_helper_command', side_effect=passthrough), \
             patch.object(sandbox_v2, 'run_supervised', side_effect=launch):
            result = sandbox_v2.supervise_command(OPERATION, 'run', '.', 'echo {a,b}', 5, False,
                                                  expected_pod_uid='uid', record_changes=False)
        self.assertEqual(result['status'], 'completed')
        if os.access('/bin/bash', os.X_OK):
            self.assertEqual(result['stdout'], 'a b\n')

    def test_the_execution_image_uses_the_same_selector(self):
        # sandbox.py serves a request at import time, so read its constant statically.
        tree = ast.parse(Path(__file__).with_name('sandbox.py').read_text(encoding='utf-8'))
        values = [node.value.value for node in ast.walk(tree)
                  if isinstance(node, ast.Assign)
                  and any(isinstance(t, ast.Name) and t.id == 'SHELL_SELECTOR' for t in node.targets)]
        self.assertEqual(values, [SHELL_SELECTOR])


if __name__ == '__main__':
    unittest.main()
