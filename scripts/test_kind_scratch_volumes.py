import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import kind_scratch_volumes as volumes


class FakeKernel:
    """Loop devices and LVM labels of a Docker VM shared by several kind nodes."""

    def __init__(self):
        self.loops = {}  # device -> {'path': str, 'owner': 'self' | other node}
        self.labels = {}  # (owner, path) -> (pv_uuid, vg_name, vg_uuid)
        self.calls = []
        self.fail = set()

    def restart(self):
        self.loops.clear()

    def foreign_loop(self, path, label):
        device = '/dev/loop{}'.format(len(self.loops))
        self.loops[device] = {'path': path, 'owner': 'other'}
        self.labels[('other', path)] = label

    def label(self, device):
        loop = self.loops.get(device)
        return self.labels.get((loop['owner'], loop['path'])) if loop else None

    def run(self, arguments):
        self.calls.append(arguments)
        if arguments[0] in self.fail:
            raise subprocess.CalledProcessError(5, arguments, stderr='simulated failure')
        command = arguments[0]
        if command == 'losetup':
            return self.losetup(arguments[1:])
        if command == 'pvs':
            return self.pvs(arguments)
        if command in ('vgcreate', 'vgextend'):
            group, device = arguments[1:]
            vg_uuid = next((label[2] for label in self.labels.values() if label[1] == group), 'vg-' + group)
            self.labels[('self', self.loops[device]['path'])] = ('pv-{}'.format(len(self.labels)), group, vg_uuid)
        return ''

    def losetup(self, arguments):
        if arguments == ['--find']:
            return '/dev/loop{}\n'.format(next(n for n in range(64) if '/dev/loop{}'.format(n) not in self.loops))
        if arguments[0] == '--associated':
            return ''.join('{}: [1]:2 ({})\n'.format(device, loop['path'])
                           for device, loop in sorted(self.loops.items()) if loop['path'] == arguments[1])
        if arguments[0] == '--json':
            # Like a kind node: the kernel names the file relative to its volume, not the node's path.
            return json.dumps({'loopdevices': [{'name': device, 'back-file': '/' + Path(loop['path']).name}
                                               for device, loop in self.loops.items()]})
        if arguments[0] == '--detach':
            del self.loops[arguments[1]]
            return ''
        device, path = arguments
        if device in self.loops:
            raise subprocess.CalledProcessError(1, arguments, stderr='busy')
        self.loops[device] = {'path': path, 'owner': 'self'}
        return ''

    def pvs(self, arguments):
        if arguments[-1].startswith('/dev/'):
            label = self.label(arguments[-1])
            if label is None:
                raise subprocess.CalledProcessError(5, arguments, stderr='no physical volume label')
            rows = [dict(zip(('pv_uuid', 'vg_name', 'vg_uuid'), label))]
        else:
            rows = [dict(pv_name=device, pv_uuid=label[0], vg_name=label[1], vg_uuid=label[2])
                    for device in self.loops if (label := self.label(device)) and self.loops[device]['owner'] == 'self']
        return json.dumps({'report': [{'pv': rows}]})


class KindScratchVolumesTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.kernel = FakeKernel()
        for name, value in (('RECORD', self.root / 'record.json'), ('STATUS', self.root / 'status.json'),
                            ('LVM_LOCAL', self.root / 'lvmlocal.conf')):
            patcher = patch.object(volumes, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        for target, replacement in (('run', self.kernel.run), ('ensure_loop_node', lambda _device: None),
                                    ('boot_id', lambda: 'boot-1')):
            patcher = patch.object(volumes, target, replacement)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.first = self.root / 'volumes.img'
        self.assertEqual(volumes.main(['create', 'scratch_group', str(self.first), str(1 << 20)]), 0)

    def status(self):
        return json.loads((self.root / 'status.json').read_text())

    def admitted_devices(self):
        return [part.split('|')[1].strip('^$') for part in
                (self.root / 'lvmlocal.conf').read_text().split('"') if part.startswith('a|')]

    def test_restore_after_a_restart_reattaches_the_recorded_file(self):
        self.kernel.restart()
        self.assertEqual(volumes.main(['restore']), 0)
        self.assertEqual(self.status()['state'], 'verified')
        self.assertEqual(self.status()['boot_id'], 'boot-1')
        self.assertEqual(self.admitted_devices(), ['/dev/loop0'])
        self.assertIn(['vgchange', '--activate', 'y', 'scratch_group'], self.kernel.calls)
        self.assertIn(['vgmknodes', 'scratch_group'], self.kernel.calls)

    def test_restore_never_adopts_another_nodes_device_with_the_same_path(self):
        self.kernel.restart()
        self.kernel.foreign_loop(str(self.first), ('pv-other', 'other_group', 'vg-other'))
        self.assertEqual(volumes.main(['restore']), 0)
        self.assertEqual(self.admitted_devices(), ['/dev/loop1'])
        self.assertEqual(self.kernel.loops['/dev/loop0']['owner'], 'other')

    def test_restore_is_idempotent_while_the_device_is_still_attached(self):
        self.assertEqual(volumes.main(['restore']), 0)
        self.assertEqual(sorted(self.kernel.loops), ['/dev/loop0'])

    def test_a_missing_backing_file_is_refused_without_creating_anything(self):
        self.kernel.restart()
        self.first.unlink()
        self.kernel.calls.clear()
        self.assertEqual(volumes.main(['restore']), 1)
        self.assertEqual(self.status()['state'], 'refused')
        self.assertIn('is missing', self.status()['reason'])
        self.assertEqual(self.admitted_devices(), [])
        self.assertFalse(any(call[0] in ('vgcreate', 'vgchange') or call[:2] == ['losetup', '--find']
                             for call in self.kernel.calls))

    def test_a_backing_file_with_another_label_is_refused(self):
        record = json.loads((self.root / 'record.json').read_text())
        record['files'][0]['pv_uuid'] = 'pv-replaced'
        (self.root / 'record.json').write_text(json.dumps(record))
        self.kernel.restart()
        self.assertEqual(volumes.main(['restore']), 1)
        self.assertIn('carries', self.status()['reason'])
        self.assertEqual(self.admitted_devices(), [])

    def test_a_resized_backing_file_is_refused(self):
        with open(self.first, 'r+b') as target:
            target.truncate(2 << 20)
        self.assertEqual(volumes.main(['restore']), 1)
        self.assertIn('recorded {}'.format(1 << 20), self.status()['reason'])

    def test_a_failed_activation_is_reported_as_refused(self):
        self.kernel.fail.add('vgchange')
        self.assertEqual(volumes.main(['restore']), 1)
        self.assertEqual(self.status()['state'], 'refused')
        self.assertIn('vgchange --activate failed: simulated failure', self.status()['reason'])

    def test_grow_records_the_new_file_and_restores_both(self):
        second = self.root / 'more.img'
        self.assertEqual(volumes.main(['grow', str(second), str(2 << 20)]), 0)
        record = json.loads((self.root / 'record.json').read_text())
        self.assertEqual([(entry['path'], entry['bytes']) for entry in record['files']],
                         [(str(self.first), 1 << 20), (str(second), 2 << 20)])
        self.assertIn(['vgextend', 'scratch_group', '/dev/loop1'], self.kernel.calls)
        self.kernel.restart()
        self.assertEqual(volumes.main(['restore']), 0)
        self.assertEqual(self.admitted_devices(), ['/dev/loop0', '/dev/loop1'])

    def test_grow_after_a_restart_records_the_node_paths(self):
        self.kernel.restart()
        self.assertEqual(volumes.main(['restore']), 0)
        second = self.root / 'more.img'
        self.assertEqual(volumes.main(['grow', str(second), str(2 << 20)]), 0)
        record = json.loads((self.root / 'record.json').read_text())
        self.assertEqual([entry['path'] for entry in record['files']], [str(self.first), str(second)])

    def test_record_adopts_a_live_group_from_named_files(self):
        (self.root / 'record.json').unlink()
        self.assertEqual(volumes.main(['record', 'scratch_group', str(self.first)]), 0)
        record = json.loads((self.root / 'record.json').read_text())
        self.assertEqual(record['files'][0]['path'], str(self.first))
        with self.assertRaisesRegex(SystemExit, 'is not attached to any of'):
            volumes.main(['record', 'scratch_group', str(self.root / 'other.img')])

    def test_create_refuses_a_node_that_already_has_a_record(self):
        with self.assertRaises(SystemExit):
            volumes.main(['create', 'another', str(self.root / 'another.img'), '1024'])

    def test_release_detaches_only_its_own_devices(self):
        self.kernel.foreign_loop(str(self.first), ('pv-other', 'other_group', 'vg-other'))
        self.assertEqual(volumes.main(['release']), 0)
        self.assertEqual([loop['owner'] for loop in self.kernel.loops.values()], ['other'])


if __name__ == '__main__':
    unittest.main()
