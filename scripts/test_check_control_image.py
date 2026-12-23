import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest

SCRIPT = Path(__file__).with_name('check-control-image.py')
spec = importlib.util.spec_from_file_location('check_control_image', SCRIPT)
check_control_image = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_control_image)
DIGEST = hashlib.sha256(b'archive').hexdigest()
PIN = {'version': '1', 'sha256': {'x86_64': DIGEST, 'aarch64': DIGEST}}


class ControlImageTest(unittest.TestCase):
    def image(self, arch, data=b'archive', module='import json\n'):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        archive = root / 'opt/aidash/gvisor/1' / arch / 'gvisor.tar.bz2'
        archive.parent.mkdir(parents=True)
        archive.write_bytes(data)
        machine = {'x86_64': 0x3E, 'aarch64': 0xB7}[arch]
        for name in ('aidash-node-guard', 'aidash-runner'):
            header = b'\x7fELF\x02\x01\x01' + bytes(9) + (3).to_bytes(2, 'little') + machine.to_bytes(2, 'little')
            (root / 'opt/aidash' / name).write_bytes(header)
        (root / 'opt/aidash/workload_enrol.py').write_text(module)
        return root

    def check(self, target, root):
        return check_control_image.check(target, root, PIN)

    def test_an_image_with_its_own_pinned_archive_passes(self):
        self.assertEqual(self.check('arm64', self.image('aarch64')), [])

    def test_the_other_architecture_or_a_changed_archive_fails(self):
        self.assertIn('expected only x86_64/gvisor.tar.bz2', self.check('amd64', self.image('aarch64'))[0])
        self.assertIn('differs from the pin', self.check('amd64', self.image('x86_64', b'other'))[0])

    def test_a_missing_or_foreign_binary_fails(self):
        root = self.image('x86_64')
        (root / 'opt/aidash/aidash-runner').write_text('#!/bin/sh\n')
        (root / 'opt/aidash/aidash-node-guard').unlink()
        self.assertEqual(self.check('amd64', root), [
            'amd64: /opt/aidash/aidash-node-guard is not a x86_64 ELF binary',
            'amd64: /opt/aidash/aidash-runner is not a x86_64 ELF binary',
        ])
        self.assertEqual(len([e for e in self.check('arm64', self.image('x86_64')) if 'aarch64 ELF' in e]), 2)

    def test_another_python_module_fails(self):
        root = self.image('x86_64')
        (root / 'opt/aidash/control.py').write_text('import json\n')
        self.assertEqual(self.check('amd64', root), [
            "amd64: expected only the Python modules ['workload_enrol'], found ['control', 'workload_enrol']"])

    def test_a_lazy_import_of_an_unshipped_runner_module_fails(self):
        source = 'def start():\n    from journal_client import send\n'
        self.assertEqual(self.check('amd64', self.image('x86_64', module=source)),
                         ["amd64: /opt/aidash/workload_enrol.py imports unshipped ['journal_client']"])


if __name__ == '__main__':
    unittest.main()
