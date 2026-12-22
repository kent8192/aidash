import ast
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from helper_transport import MODULES, ROOT, prepare_helper_exec


ADMISSION_PROBE_COPY = "runner/[ap]*robe.py"
ADMISSION_PROBE_SOURCES = {"probe.py", "admission_probe.py"}


def image_copy_sources(repository, source):
    if source == ADMISSION_PROBE_COPY:
        return sorted(repository.glob(source))
    return [repository / source]


def local_imports(module):
    """Local imports at startup and inside functions that run in the Pod."""
    tree = ast.parse((ROOT / (module + '.py')).read_text(encoding='utf-8'))
    names = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            names.update(alias.name.split('.')[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module and node.level == 0:
            names.add(node.module.split('.')[0])
    return {name for name in names if (ROOT / (name + '.py')).is_file()}


def helper_command(*args):
    return ['python3', '-I', '-B', '-u', '-S', '/.aidash-helpers/network_probe.py', *args]


class HelperBundleTest(unittest.TestCase):
    def test_import_every_streamed_module_in_isolation(self):
        _, frame = prepare_helper_exec(['exec', 'pod', '--', *helper_command('protocol')])
        # Load the shipped finder without invoking the Linux-only prctl entry point.
        program = (ROOT / 'helper_launcher.py').read_text(encoding='utf-8')
        probe = """
import importlib
header = sys.stdin.buffer.readline()
data = sys.stdin.buffer.read()
assert header == b'AIDASH-HELPER/1 %d\\n' % len(data)
loader = Bundle(json.loads(zlib.decompress(data)))
sys.meta_path.insert(0, loader)
for name in sys.argv[1:]:
    assert importlib.import_module(name).__loader__ is loader, name
"""
        with tempfile.TemporaryDirectory() as empty:
            result = subprocess.run(
                [sys.executable, '-I', '-S', '-c',
                 f"__name__ = 'probe'\n{program}\n{probe}", *MODULES],
                cwd=empty, input=frame, capture_output=True, timeout=10,
            )
        self.assertEqual(result.returncode, 0, result.stderr.decode())

    @unittest.skipUnless(sys.platform == 'linux', 'requires Linux prctl')
    def test_stream_launches_helper_without_a_mounted_program(self):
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

        targets = {key: {'address': '127.0.0.1', 'port': 1}
                   for key in ('gateway', 'peer', 'node', 'metadata', 'internet')}
        report = run('normal', json.dumps(targets))
        self.assertEqual(set(report), {*targets, 'raw_sent'})
        self.assertFalse(report['raw_sent'])

    def test_the_bundle_contains_every_local_module_it_imports(self):
        # A missing module fails only inside the Execution Pod, where the
        # helper runs from this bundle alone (#1480).
        for module in MODULES:
            missing = local_imports(module) - set(MODULES)
            self.assertFalse(missing, f'{module} imports unbundled {sorted(missing)}')

    def test_bundled_modules_exist(self):
        for module in MODULES:
            self.assertTrue((ROOT / (module + '.py')).is_file(), module)

    def test_image_sources_are_explicit_runner_files_from_repo_root(self):
        for name in ('Dockerfile', 'control.Dockerfile'):
            for line in (ROOT / name).read_text().replace('\\\n', ' ').splitlines():
                if line.startswith('COPY --from='):
                    self.assertIn(line, (
                        'COPY --from=helper-builder /aidash-pod-helper /opt/aidash/aidash-pod-helper',
                        'COPY --from=control-build /build/runner/target/release/aidash-node-guard /opt/aidash/aidash-node-guard',
                        'COPY --from=control-build /build/runner/target/release/aidash-runner /opt/aidash/aidash-runner',
                        'COPY --from=tools /build/runner/target/release/aidash-sandbox-tools /opt/aidash/aidash-sandbox-tools',
                    ))
                elif line.startswith('COPY '):
                    for source in line.split()[1:-1]:
                        if source in ('crates/aidash-runner-protocol/', 'crates/aidash-runner-proof/', 'runner/crates/', 'runner/'):
                            self.assertTrue((ROOT.parent / source).resolve().exists(), source)
                            continue
                        matches = image_copy_sources(ROOT.parent, source)
                        self.assertTrue(matches, source)
                        for match in matches:
                            path = match.resolve()
                            self.assertTrue(path.is_relative_to(ROOT) and path.is_file(), str(match))
                        if source == ADMISSION_PROBE_COPY:
                            self.assertLessEqual({match.name for match in matches}, ADMISSION_PROBE_SOURCES)

    def test_probe_copy_accepts_either_source_layout(self):
        with tempfile.TemporaryDirectory() as temporary:
            repository = Path(temporary)
            sources = repository / "runner"
            sources.mkdir()
            for name in sorted(ADMISSION_PROBE_SOURCES):
                with self.subTest(name=name):
                    probe = sources / name
                    probe.touch()
                    self.assertEqual(image_copy_sources(repository, ADMISSION_PROBE_COPY), [probe])
                    self.assertEqual(image_copy_sources(repository, "runner/no*.py"), [sources / "no*.py"])
                    probe.unlink()

    def test_control_image_keeps_only_enrolment_python(self):
        dockerfile = (ROOT / 'control.Dockerfile').read_text(encoding='utf-8')
        stages = {}
        bases = {}
        for line in dockerfile.replace('\\\n', ' ').splitlines():
            match line.split():
                case ['FROM', base, 'AS', stage]:
                    bases[stage] = base
                    stages[stage] = set()
                case ['COPY', *sources, _]:
                    if stage == 'helper-builder':
                        self.assertNotIn('runner/control.py', sources)
                    stages[stage].update(source.removeprefix('runner/') for source in sources)

        self.assertRegex(bases['control'], r'^python:.*@sha256:[0-9a-f]{64}$')
        self.assertRegex(bases['helper-builder'], r'^rust:.*@sha256:[0-9a-f]{64}$')
        self.assertRegex(bases['control-build'], r'^rust:.*@sha256:[0-9a-f]{64}$')
        self.assertEqual(bases['pod-base'], 'scratch')
        self.assertEqual(stages['pod-base'], {'--from=helper-builder', '/aidash-pod-helper'})
        self.assertEqual(
            {item for item in stages['control'] if not item.startswith('--from=') and not item.startswith('/build/')},
            {'gvisor.json', 'workload_enrol.py'},
        )
        for name in ('aidash-node-guard', 'aidash-runner'):
            self.assertIn(f'COPY --from=control-build /build/runner/target/release/{name} /opt/aidash/{name}', dockerfile)
        self.assertIn('ENTRYPOINT ["/opt/aidash/aidash-runner"]', dockerfile)
        self.assertIn('RUN /opt/aidash/aidash-node-guard gvisor-installer bundle "${TARGETARCH}"', dockerfile)


if __name__ == '__main__':
    unittest.main()
