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
    def image(self, arch, data=b'archive', modules=None):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        archive = root / 'opt/aidash/gvisor/1' / arch / 'gvisor.tar.bz2'
        archive.parent.mkdir(parents=True)
        archive.write_bytes(data)
        for name, source in (modules or {'control': 'import json\n'}).items():
            (root / 'opt/aidash' / (name + '.py')).write_text(source)
        return root

    def check(self, target, root):
        return check_control_image.check(target, root, PIN)

    def test_an_image_with_its_own_pinned_archive_passes(self):
        self.assertEqual(self.check('arm64', self.image('aarch64')), [])

    def test_the_other_architecture_or_a_changed_archive_fails(self):
        self.assertIn('expected only x86_64/gvisor.tar.bz2', self.check('amd64', self.image('aarch64'))[0])
        self.assertIn('differs from the pin', self.check('amd64', self.image('x86_64', b'other'))[0])

    def test_a_lazy_import_of_an_unshipped_runner_module_fails(self):
        source = 'def start():\n    from helper_transport import send\n'
        errors = self.check('amd64', self.image('x86_64', modules={'helper_launcher': source}))
        self.assertEqual(errors, ["amd64: /opt/aidash/helper_launcher.py imports unshipped ['helper_transport']"])


if __name__ == '__main__':
    unittest.main()
