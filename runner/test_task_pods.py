import hashlib
import io
import json
from pathlib import Path
from uuid import uuid4

from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch


def sha(data):
    return hashlib.sha256(data).hexdigest()


def test_layer_manifest_pages_preserve_snapshot_ranges_and_whiteouts(tmp_path):
    import io
    import tarfile
    from layer_checkpoint import manifest_page

    data = tmp_path / 'checkpoint.tar'
    with tarfile.open(data, 'w', format=tarfile.PAX_FORMAT) as archive:
        for i in range(513):
            path = 'work/threads/t/' + 'a' * 100 + str(i)
            header = tarfile.TarInfo(path)
            header.size = 2
            archive.addfile(header, io.BytesIO(i.to_bytes(2, 'big')))
        header = tarfile.TarInfo('work/shared/removed')
        header.type = tarfile.CHRTYPE
        archive.addfile(header)
    page = manifest_page(data, 0)
    last = manifest_page(data, page['next'])
    assert len(page['entries']) == 512
    assert last['next'] is None
    assert last['entries'][1]['path'] == 'work/shared/removed'
    assert last['entries'][1]['kind'] == 'deleted'
    with data.open('rb') as source:
        for i, entry in enumerate(page['entries'] + last['entries'][:1]):
            source.seek(entry['offset'])
            assert int.from_bytes(source.read(entry['size']), 'big') == i


class TaskLayerFoldTests(TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)

    def test_uninitialized_checkpoint_is_empty_but_missing_existing_upper_is_an_error(self):
        import tarfile
        from layer_checkpoint import archive

        (self.root / 'lost+found').mkdir()
        (self.root / '.space-reserve').touch()
        upper = self.root / 'upper'
        data = io.BytesIO()
        archive(upper, data, allow_uninitialized=True)
        data.seek(0)
        with tarfile.open(fileobj=data) as tar:
            self.assertEqual(tar.getmembers(), [])
        (self.root / 'work').mkdir()
        with self.assertRaises(FileNotFoundError):
            archive(upper, io.BytesIO(), allow_uninitialized=True)

    def test_checkpoint_accepts_only_empty_startup_directories_before_upper(self):
        import tarfile
        from layer_checkpoint import archive

        upper = self.root / 'upper'
        (self.root / 'lost+found').mkdir()
        (self.root / '.space-reserve').touch()
        for name in ('operation-output', 'operations', 'image-root', 'scratch'):
            (self.root / name).mkdir()
        with self.assertRaises(FileNotFoundError):
            archive(upper, io.BytesIO())

        data = io.BytesIO()
        archive(upper, data, allow_uninitialized=True)
        data.seek(0)
        with tarfile.open(fileobj=data) as tar:
            self.assertEqual(tar.getmembers(), [])

        scratch = self.root / 'scratch'
        (scratch / 'data').touch()
        with self.assertRaises(FileNotFoundError):
            archive(upper, io.BytesIO(), allow_uninitialized=True)
        (scratch / 'data').unlink()
        scratch.rmdir()
        scratch.symlink_to('operations')
        with self.assertRaises(OSError):
            archive(upper, io.BytesIO(), allow_uninitialized=True)
        scratch.unlink()
        reserve = self.root / '.space-reserve'
        reserve.unlink()
        reserve.symlink_to('operations')
        with self.assertRaises(FileNotFoundError):
            archive(upper, io.BytesIO(), allow_uninitialized=True)

    def test_delta_preserves_file_modes_links_and_extended_attributes(self):
        import os
        import tarfile
        from layer_checkpoint import archive

        content = self.root / 'file'
        content.write_bytes(b'delta')
        content.chmod(0o640)
        os.link(content, self.root / 'hard-link')
        (self.root / 'link').symlink_to('file')
        data = io.BytesIO()
        with (
            patch.object(os, 'listxattr', create=True, return_value=['user.demo']),
            patch.object(os, 'getxattr', create=True, return_value=b'value'),
        ):
            archive(self.root, data)
        data.seek(0)
        with tarfile.open(fileobj=data) as tar:
            self.assertEqual(tar.extractfile('./file').read(), b'delta')
            self.assertEqual(tar.getmember('./file').mode, 0o640)
            self.assertTrue(tar.getmember('./hard-link').islnk())
            self.assertEqual(tar.getmember('./link').linkname, 'file')
            self.assertEqual(
                tar.getmember('./file').pax_headers['AIDASH.xattr.user.demo'], 'dmFsdWU='
            )

    def test_checkpoint_serializes_whiteout_device_identity_without_opening_it(self):
        import os
        import tarfile
        from layer_checkpoint import archive

        whiteout = self.root / 'removed'
        whiteout.touch()
        from types import SimpleNamespace
        import stat
        original = os.stat

        def info(path, *args, **kwargs):
            entry = original(path, *args, **kwargs)
            if path == 'removed' and 'dir_fd' in kwargs:
                return SimpleNamespace(st_mode=stat.S_IFCHR, st_uid=entry.st_uid, st_gid=entry.st_gid,
                                       st_mtime=entry.st_mtime, st_ctime_ns=entry.st_ctime_ns,
                                       st_dev=entry.st_dev, st_ino=entry.st_ino, st_size=0, st_rdev=0)
            return entry

        output = io.BytesIO()
        with (
            patch.object(os, 'stat', side_effect=info),
            patch.object(os, 'listxattr', create=True, return_value=[]) as attrs,
        ):
            archive(self.root, output)
        output.seek(0)
        with tarfile.open(fileobj=output) as tar:
            self.assertEqual(attrs.call_count, 1)  # Only the upper directory was opened.
            deletion = tar.getmember('./removed')
            self.assertTrue(deletion.ischr())
            self.assertEqual((deletion.devmajor, deletion.devminor), (0, 0))

    def test_prune_before_first_start_is_a_noop_only_for_an_empty_receipt_and_layer(self):
        from layer_checkpoint import prune_layer

        (self.root / 'lost+found').mkdir()
        prune_layer(self.root, io.BytesIO(b'{}'))
        (self.root / 'scratch').mkdir()
        prune_layer(self.root, io.BytesIO(b'{}'))
        self.assertEqual({p.name for p in self.root.iterdir()}, {'lost+found', 'scratch'})
        with self.assertRaises(FileNotFoundError):
            prune_layer(self.root, io.BytesIO(b'{"shared/file":"digest"}'))

        (self.root / 'scratch/data').write_bytes(b'keep')
        with self.assertRaises(FileNotFoundError):
            prune_layer(self.root, io.BytesIO(b'{}'))
        self.assertEqual((self.root / 'scratch/data').read_bytes(), b'keep')
        (self.root / 'scratch/data').unlink()
        (self.root / 'inherited').mkdir()
        with self.assertRaises(FileNotFoundError):
            prune_layer(self.root, io.BytesIO(b'{}'))
        self.assertTrue((self.root / 'inherited').is_dir())

    def test_prune_uses_completion_content_and_keeps_private_and_system_data(self):
        from layer_checkpoint import prune_layer
        files = {
            'work/shared/accepted': b'published', 'work/shared/edited': b'later',
            'work/shared/touched': b'published', 'work/shared/conflict': b'mine', 'work/threads/t/ignored': b'private',
            'work/threads/t/build/object': b'regenerable', 'etc/tool': b'installed',
            'home/agent/.cache/entry': b'regenerable',
        }
        for name, data in files.items():
            path = self.root / 'upper' / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        receipt = {'shared/accepted': {'digest': sha(b'published'),
                                       'ctime_ns': (self.root / 'upper/work/shared/accepted').stat().st_ctime_ns},
                   'shared/touched': {'digest': sha(b'published'), 'ctime_ns': 1},
                   'shared/edited': sha(b'earlier')}
        for _ in range(2):
            prune_layer(self.root, io.BytesIO(json.dumps(receipt).encode()))
        for name, data in files.items():
            path = self.root / 'upper' / name
            if name in ('work/shared/accepted', 'work/threads/t/build/object', 'home/agent/.cache/entry'):
                self.assertFalse(path.exists())
            else:
                self.assertEqual(path.read_bytes(), data)

    def test_parent_patch_replay_preserves_later_edits(self):
        from task_layer import apply_patch
        cache, volume, work = [self.root / path for path in ('cache', 'volume', 'merged')]
        volume.mkdir()
        work.mkdir()
        (work / 'removed').touch()
        existing = work / 'executable'
        existing.touch(mode=0o750)
        data = b'child result'
        content = sha(data)
        version = {'id': str(uuid4()), 'digest': sha(b'patch')}
        source = cache / version['digest'] / 'work'
        (source / 'files').mkdir(parents=True)
        (source / 'files' / content).write_bytes(data)
        (source / 'paths.json').write_text(json.dumps({'threads/t/new': content, 'executable': content, 'removed': None}))
        apply_patch(volume, work, cache, version)
        output = work / 'threads/t/new'
        self.assertEqual(output.read_bytes(), data)
        self.assertFalse((work / 'removed').exists())
        self.assertEqual(existing.stat().st_mode & 0o777, 0o750)
        output.write_bytes(b'parent edit')
        apply_patch(volume, work, cache, version)
        self.assertEqual(output.read_bytes(), b'parent edit')

    def test_child_keeps_frozen_system_files_and_uses_its_pinned_work_manifest(self):
        import os
        from task_layer import inherited_lower
        cache, volume = self.root / 'cache', self.root / 'volume'
        volume.mkdir()
        base, inherited = sha(b'base'), sha(b'parent snapshot')
        source = cache / inherited / 'work'
        (source / 'files').mkdir(parents=True)
        (cache / base / 'work').mkdir(parents=True)
        data = b'frozen system'
        content = sha(data)
        (source / 'files' / content).write_bytes(data)
        (cache / base / 'work' / 'readme').write_bytes(b'current work')
        meta = dict(mode=0o640, uid=os.getuid(), gid=os.getgid(), mtime=12, xattrs={})
        layout = {
            'etc/setting': dict(meta, kind='file', digest=content),
            'work': dict(meta, kind='opaque', mode=0o750),
            'work/readme': dict(meta, kind='file', digest=content),
        }
        (source / 'layout.json').write_text(json.dumps(layout))
        (cache / base / 'work/new').write_bytes(b'rebased')
        image = self.root / 'image'
        (image / 'work').mkdir(parents=True)
        (image / 'work/image-only').touch()
        with patch('task_layer.os.mknod', create=True) as whiteout:
            result = inherited_lower(volume, cache, {'digest': inherited}, base, image, 'pinned-image')
        self.assertEqual(whiteout.call_count, 1)
        self.assertEqual(whiteout.call_args.args[0].name, 'image-only')
        self.assertEqual((result / 'work/new').read_bytes(), b'rebased')
        self.assertEqual((result / 'etc/setting').read_bytes(), data)
        self.assertEqual((result / 'work/readme').read_bytes(), b'current work')
        self.assertEqual((result / 'etc/setting').stat().st_mode & 0o777, 0o640)
