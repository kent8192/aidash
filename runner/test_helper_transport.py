import ast
import json
import subprocess
import sys
import tempfile
import unittest

from helper_transport import MODULES, ROOT, prepare_helper_exec


def module_level(nodes):
    """Statements that run on import: the module body and its if/try blocks,
    not function or class bodies, whose imports run only on the host."""
    for node in nodes:
        yield node
        if isinstance(node, (ast.If, ast.Try)):
            for block in (node.body, node.orelse, getattr(node, 'finalbody', []),
                          *(handler.body for handler in getattr(node, 'handlers', []))):
                yield from module_level(block)


def local_imports(module):
    """Runner modules that importing `module` loads."""
    tree = ast.parse((ROOT / (module + '.py')).read_text(encoding='utf-8'))
    names = set()
    for node in module_level(tree.body):
        if isinstance(node, ast.Import):
            names.update(alias.name.split('.')[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module and node.level == 0:
            names.add(node.module.split('.')[0])
    return {name for name in names if (ROOT / (name + '.py')).is_file()}


class HelperBundleTest(unittest.TestCase):
    @unittest.skipUnless(sys.platform == 'linux', 'requires Linux prctl')
    def test_stream_launches_helper_without_a_mounted_program(self):
        from execution_pod import helper_command
        from helper_protocol import HELPER_PROTOCOL

        def run(*args):
            command, bundle = prepare_helper_exec(
                ['exec', 'pod', '-c', 'execution', '--', *helper_command(*args)]
            )
            launch = command[command.index('-I'):]
            with tempfile.TemporaryDirectory() as empty:
                reply = subprocess.run(
                    [sys.executable, '-S', *launch], cwd=empty, input=bundle,
                    capture_output=True, timeout=5,
                )
            self.assertEqual(reply.returncode, 0, reply.stderr.decode())
            return json.loads(reply.stdout)

        self.assertEqual(run('protocol')['version'], HELPER_PROTOCOL)
        status = run('image-status', 'image@sha256:' + 'a' * 64)
        self.assertIsInstance(status['image_changed'], bool)

    def test_the_bundle_contains_every_local_module_it_imports(self):
        # A missing module fails only inside the Execution Pod, where the
        # helper runs from this bundle alone (#1480).
        for module in MODULES:
            missing = local_imports(module) - set(MODULES)
            self.assertFalse(missing, f'{module} imports unbundled {sorted(missing)}')

    def test_bundled_modules_exist(self):
        for module in MODULES:
            self.assertTrue((ROOT / (module + '.py')).is_file(), module)


if __name__ == '__main__':
    unittest.main()
