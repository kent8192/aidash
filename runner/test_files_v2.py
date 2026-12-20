import base64
import errno
import os
import uuid

import pytest

from files_v2 import FileService, InvalidPath


def test_read_search_and_manifest_never_follow_symlinks(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'a.txt').write_text('alpha\nbeta\n')
    (tmp_path / 'outside').mkdir()
    (tmp_path / 'outside' / 'secret.txt').write_text('alpha secret')
    (scratch / 'link').symlink_to(tmp_path / 'outside', target_is_directory=True)
    service = FileService(scratch, tmp_path / 'state')
    result = service.read({'path': 'a.txt', 'offset': 1, 'limit': 3})
    assert base64.b64decode(result['data']) == b'lph'
    assert (result['size'], result['next_offset'], result['eof']) == (11, 4, False)
    with pytest.raises(InvalidPath):
        service.read({'path': 'link/secret.txt', 'limit': 10})
    with pytest.raises(InvalidPath):
        service.read({'path': '../outside/secret.txt', 'limit': 10})
    result = service.search({'pattern': 'alpha', 'regex': False, 'max_results': 10})
    assert result == {'matches': [{'path': 'a.txt', 'line': 1, 'text': 'alpha'}], 'truncated': False}
    assert service.search({'path': 'a.txt', 'pattern': 'beta', 'regex': False, 'max_results': 10}) == {
        'matches': [{'path': 'a.txt', 'line': 2, 'text': 'beta'}], 'truncated': False}
    manifest = service.manifest({'root': '.', 'ignore_files': [], 'exclude': [], 'include': [], 'max_files': 10})
    assert [entry['path'] for entry in manifest['files']] == ['a.txt']
    assert manifest['skipped_symlinks'] == ['link']


def test_write_chunks_publish_only_on_final_and_refuse_wrong_offset(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'x').write_bytes(b'old')
    service = FileService(scratch, tmp_path / 'state')
    req = {'run_id': 'r', 'path': 'x', 'data': base64.b64encode(b'new').decode(), 'offset': 0, 'final': False}
    assert service.write(req) == {'size': 3}
    assert (scratch / 'x').read_bytes() == b'old'
    with pytest.raises(ValueError):
        service.write(dict(req, offset=2, final=True))
    assert service.write(dict(req, data=base64.b64encode(b'!').decode(), offset=3, final=True)) == {'size': 4}
    assert (scratch / 'x').read_bytes() == b'new!'


def test_manifest_ignore_precedence_and_nested_ignore_files(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / '.gitignore').write_text('*.log\n!keep.log\nbuild/\n')
    (scratch / 'omit.log').write_text('omit')
    (scratch / 'keep.log').write_text('keep')
    (scratch / 'force.log').write_text('force')
    (scratch / 'build').mkdir()
    (scratch / 'build' / 'out').write_text('build')
    (scratch / 'nested').mkdir()
    (scratch / 'nested' / '.gitignore').write_text('*.txt\n')
    (scratch / 'nested' / 'omit.txt').write_text('omit')
    service = FileService(scratch, tmp_path / 'state')
    result = service.manifest({'root': '.', 'ignore_files': ['.gitignore'],
                               'exclude': ['keep.log'], 'include': ['force.log'], 'max_files': 100})
    assert {item['path'] for item in result['files']} == {'.gitignore', 'nested/.gitignore', 'force.log'}


def test_patch_validates_all_hunks_before_changing_any_file(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'one').write_text('old\n')
    (scratch / 'two').write_text('other\n')
    service = FileService(scratch, tmp_path / 'state')
    patch = ('*** Begin Patch\n*** Update File: one\n@@\n-old\n+new\n'
             '*** Update File: two\n@@\n-missing\n+wrong\n*** End Patch\n')
    with pytest.raises(ValueError):
        service.patch({'run_id': 'r', 'patch': patch, 'claim_id': str(uuid.uuid4()), 'apply': True})
    assert (scratch / 'one').read_text() == 'old\n'
    assert (scratch / 'two').read_text() == 'other\n'
    patch = ('*** Begin Patch\n*** Update File: one\n@@\n-old\n+new\n'
             '*** Delete File: two\n*** Add File: three\n+created\n*** End Patch\n')
    assert service.patch({'run_id': 'r', 'patch': patch, 'claim_id': str(uuid.uuid4()), 'apply': True}) == {'changed': ['one', 'two', 'three']}
    assert (scratch / 'one').read_text() == 'new\n'
    assert not (scratch / 'two').exists()
    assert (scratch / 'three').read_text() == 'created\n'



def test_patch_receipt_replays_without_applying_an_insertion_again(tmp_path):
    from concurrent.futures import ThreadPoolExecutor

    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    path = scratch / 'notes'
    path.write_text('anchor\n')
    state = tmp_path / 'state'
    request = {
        'run_id': 'r', 'claim_id': str(uuid.uuid4()), 'apply': True,
        'patch': '*** Begin Patch\n*** Update File: notes\n@@ anchor\n+once\n*** End Patch',
    }

    def apply():
        return FileService(scratch, state).patch(request)

    with ThreadPoolExecutor(max_workers=2) as pool:
        first, second = pool.submit(apply), pool.submit(apply)
        assert first.result() == second.result() == {'changed': ['notes']}
    assert path.read_text() == 'anchor\nonce\n'

    restarted = FileService(scratch, state)
    assert restarted.patch(dict(request, apply=False)) == {'changed': ['notes']}
    with pytest.raises(ValueError, match='conflict'):
        restarted.patch(dict(request, patch=request['patch'].replace('+once', '+twice')))
    assert path.read_text() == 'anchor\nonce\n'


def test_reconciling_a_patch_without_a_receipt_never_edits_files(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    service = FileService(scratch, tmp_path / 'state')
    request = {
        'run_id': 'r', 'claim_id': str(uuid.uuid4()), 'apply': False,
        'patch': '*** Begin Patch\n*** Add File: notes\n+content\n*** End Patch',
    }
    with pytest.raises(ValueError, match='receipt unavailable'):
        service.patch(request)
    assert not (scratch / 'notes').exists()


def test_search_reads_large_text_files_in_bounded_chunks_and_skips_binary(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'large').write_bytes(b'x\n' * 600000 + b'target\n')
    (scratch / 'binary').write_bytes(b'target\n\x00binary')
    service = FileService(scratch, tmp_path / 'state')
    result = service.search({'pattern': 'target', 'regex': False, 'max_results': 10})
    assert result == {'matches': [{'path': 'large', 'line': 600001, 'text': 'target'}], 'truncated': False}


def test_search_marks_a_shortened_line_even_when_all_matches_fit(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    snippet = 'é' * 2000
    (scratch / 'long.txt').write_text(snippet + ' target\n', encoding='utf-8')
    service = FileService(scratch, tmp_path / 'state')

    result = service.search({'pattern': 'target', 'regex': False, 'max_results': 10})

    assert result == {
        'matches': [{'path': 'long.txt', 'line': 1, 'text': snippet, 'truncated': True}],
        'truncated': False,
    }


def test_gitignore_parent_negation_and_character_classes(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / '.gitignore').write_text('blocked/\n!blocked/keep.txt\n[a-c].txt\n\\#literal\n')
    (scratch / 'blocked').mkdir()
    (scratch / 'blocked' / 'keep.txt').write_text('hidden')
    (scratch / 'a.txt').write_text('hidden')
    (scratch / 'd.txt').write_text('visible')
    (scratch / '#literal').write_text('hidden')
    service = FileService(scratch, tmp_path / 'state')
    result = service.manifest({'root': '.', 'ignore_files': ['.gitignore'], 'include': [],
                               'exclude': [], 'max_files': 20})
    assert {item['path'] for item in result['files']} == {'.gitignore', 'd.txt'}


def test_manifest_subdirectory_honors_ancestor_ignore_file(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / '.gitignore').write_text('*.log\n')
    (scratch / 'nested').mkdir()
    (scratch / 'nested' / 'hidden.log').write_text('hidden')
    (scratch / 'nested' / 'shown.txt').write_text('shown')
    service = FileService(scratch, tmp_path / 'state')
    result = service.manifest({'root': 'nested', 'ignore_files': ['.gitignore'],
                               'include': [], 'exclude': [], 'max_files': 20})
    assert [item['path'] for item in result['files']] == ['nested/shown.txt']


def test_patch_changes_only_the_lines_it_names(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'crlf').write_bytes(b'one\r\ntwo\r\nthree\r\n')
    (scratch / 'feed').write_bytes(b'a\x0cb\nold\nlast')
    service = FileService(scratch, tmp_path / 'state')
    patch = ('*** Begin Patch\n*** Update File: crlf\n@@\n-two\n+TWO\n+added\n'
             '*** Update File: feed\n@@\n-old\n+new\n*** End Patch\n')
    assert service.patch({'run_id': 'r', 'patch': patch, 'claim_id': str(uuid.uuid4()), 'apply': True}) == {'changed': ['crlf', 'feed']}
    assert (scratch / 'crlf').read_bytes() == b'one\r\nTWO\r\nadded\r\nthree\r\n'
    assert (scratch / 'feed').read_bytes() == b'a\x0cb\nnew\nlast'
    patch = '*** Begin Patch\n*** Update File: feed\n@@\n-last\n+final\n*** End of File\n*** End Patch\n'
    service.patch({'run_id': 'r', 'patch': patch, 'claim_id': str(uuid.uuid4()), 'apply': True})
    assert (scratch / 'feed').read_bytes() == b'a\x0cb\nnew\nfinal'
    patch = '*** Begin Patch\n*** Update File: feed\n@@ final\n+appended\n*** End Patch\n'
    service.patch({'run_id': 'r', 'patch': patch, 'claim_id': str(uuid.uuid4()), 'apply': True})
    assert (scratch / 'feed').read_bytes() == b'a\x0cb\nnew\nfinal\nappended'


def test_a_fifo_is_refused_at_once_and_writes_keep_a_readable_mode(tmp_path):
    import stat
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    os.mkfifo(scratch / 'pipe')
    (scratch / 'kept').write_bytes(b'old')
    os.chmod(scratch / 'kept', 0o755)
    service = FileService(scratch, tmp_path / 'state')
    with pytest.raises(InvalidPath):
        service.read({'path': 'pipe', 'limit': 10})
    assert service.search({'pattern': 'x', 'regex': False, 'max_results': 10})['matches'] == []
    chunk = {'run_id': 'r', 'data': base64.b64encode(b'new').decode(), 'offset': 0, 'final': True}
    service.write(dict(chunk, path='fresh'))
    service.write(dict(chunk, path='kept'))
    assert stat.S_IMODE(os.stat(scratch / 'fresh').st_mode) == 0o644
    assert stat.S_IMODE(os.stat(scratch / 'kept').st_mode) == 0o755


def test_a_pathological_search_pattern_stops_at_the_time_budget(tmp_path):
    import time
    from files_v2 import run_bounded
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'a').write_text('a' * 64 + 'b\n')
    service = FileService(scratch, tmp_path / 'state')
    started = time.monotonic()
    with pytest.raises(ValueError, match='time budget'):
        run_bounded(service, 'search', {'pattern': '(a+)+$', 'regex': True, 'max_results': 1}, seconds=1)
    assert time.monotonic() - started < 5


def test_new_files_get_their_missing_parent_directories(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (tmp_path / 'outside').mkdir()
    (scratch / 'link').symlink_to(tmp_path / 'outside', target_is_directory=True)
    service = FileService(scratch, tmp_path / 'state')
    patch = '*** Begin Patch\n*** Add File: src/pkg/main.py\n+print(1)\n*** End Patch\n'
    assert service.patch({'run_id': 'r', 'patch': patch, 'claim_id': str(uuid.uuid4()), 'apply': True}) == {'changed': ['src/pkg/main.py']}
    assert (scratch / 'src' / 'pkg' / 'main.py').read_text() == 'print(1)\n'
    chunk = {'run_id': 'r', 'data': base64.b64encode(b'x').decode(), 'offset': 0, 'final': True}
    service.write(dict(chunk, path='copies/deep/x'))
    assert (scratch / 'copies' / 'deep' / 'x').read_bytes() == b'x'
    with pytest.raises(InvalidPath):
        service.write(dict(chunk, path='link/new/x'))
    assert list((tmp_path / 'outside').iterdir()) == []


def test_a_sync_manifest_of_a_deleted_path_lists_nothing(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    service = FileService(scratch, tmp_path / 'state')
    request = {'root': 'gone/dir', 'ignore_files': [], 'exclude': [], 'include': [], 'max_files': 10}
    with pytest.raises(FileNotFoundError):
        service.manifest(request)
    assert service.manifest(dict(request, missing_ok=True)) == {
        'files': [], 'skipped_symlinks': [], 'truncated': False}


def test_manifest_resume_keeps_nested_files_when_the_cursor_file_is_removed(tmp_path):
    service = FileService(tmp_path, tmp_path / 'receipts')
    (tmp_path / 'a').mkdir()
    (tmp_path / 'b').mkdir()
    (tmp_path / 'root.txt').write_bytes(b'root')
    (tmp_path / 'a' / 'nested.txt').write_bytes(b'nested')
    (tmp_path / 'b' / 'nested.txt').write_bytes(b'last')
    request = {'root': '.', 'ignore_files': [], 'exclude': [], 'include': [],
               'max_files': 1, 'after': ''}
    first = service.manifest(request)
    assert first['truncated']
    assert [file['path'] for file in first['files']] == ['root.txt']

    (tmp_path / 'root.txt').unlink()
    second = service.manifest({**request, 'max_files': 10, 'after': 'root.txt'})
    assert not second['truncated']
    assert [file['path'] for file in second['files']] == ['a/nested.txt', 'b/nested.txt']


def test_clear_thread_removes_only_the_requested_directory(tmp_path):
    scratch = tmp_path / 'scratch'
    thread = str(uuid.uuid4())
    sibling = scratch / 'threads' / str(uuid.uuid4())
    folder = scratch / 'threads' / thread
    sibling.mkdir(parents=True)
    folder.mkdir()
    (sibling / 'keep.txt').write_text('keep')
    (folder / 'remove.txt').write_text('discard')
    (folder / 'sibling-link').symlink_to(sibling, target_is_directory=True)

    service = FileService(scratch, tmp_path / 'state')
    assert service.clear_thread({'thread_id': thread}) == {'cleared': True}
    assert not folder.exists()
    assert (sibling / 'keep.txt').read_text() == 'keep'
    assert service.clear_thread({'thread_id': thread}) == {'cleared': True}


def test_manifest_save_discovers_more_than_the_previous_file_count_cap(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    for index in range(4097):
        (scratch / str(index)).touch()
    service = FileService(scratch, tmp_path / 'state')
    request = {'root': '.', 'ignore_files': [], 'exclude': [], 'include': []}

    manifest = service.manifest(request)

    assert len(manifest['files']) == 4097
    assert not manifest['truncated']
    assert service.manifest({**request, 'max_files': 4})['truncated']


def test_a_search_slice_answers_with_where_the_next_slice_continues(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'a.txt').write_text('hit 1\nmiss\nhit 2\n')
    (scratch / 'sub').mkdir()
    (scratch / 'sub' / 'b.txt').write_text('hit 3\n')
    (scratch / 'z.txt').write_text('hit 4\n')
    service = FileService(scratch, tmp_path / 'state')
    request = {'pattern': 'hit', 'regex': False, 'max_results': 2, 'seconds': 5}

    first = service.search(request)
    assert [m['line'] for m in first['matches']] == [1, 3]
    assert first['truncated'] is True
    assert first['next'] == {'path': 'sub/b.txt', 'line': 0}
    second = service.search(dict(request, after=first['next']))
    # The last page reaches the end, so it says where to continue no more.
    assert second == {'matches': [{'path': 'sub/b.txt', 'line': 1, 'text': 'hit 3'},
                                  {'path': 'z.txt', 'line': 1, 'text': 'hit 4'}], 'truncated': False}
    resumed = service.search(dict(request, after={'path': 'a.txt', 'line': 1}))
    assert [(m['path'], m['line']) for m in resumed['matches']] == [('a.txt', 3), ('sub/b.txt', 1)]


def test_a_search_slice_continues_when_its_file_was_removed(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'b.txt').write_text('hit\n')
    service = FileService(scratch, tmp_path / 'state')
    result = service.search({'pattern': 'hit', 'regex': False, 'max_results': 5, 'seconds': 5,
                             'after': {'path': 'a.txt', 'line': 7}})
    assert result == {'matches': [{'path': 'b.txt', 'line': 1, 'text': 'hit'}], 'truncated': False}


def test_an_ended_search_slice_returns_its_matches_instead_of_refusing(tmp_path, monkeypatch):
    import time
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    for name in ('a.txt', 'b.txt'):
        (scratch / name).write_text('hit\n')
    service = FileService(scratch, tmp_path / 'state')
    import itertools
    clock = itertools.chain([0.0], itertools.repeat(10.0))
    monkeypatch.setattr(time, 'monotonic', lambda: next(clock))
    result = service.search({'pattern': 'hit', 'regex': False, 'max_results': 5, 'seconds': 1})
    assert result == {'matches': [{'path': 'a.txt', 'line': 1, 'text': 'hit'}], 'truncated': True,
                      'next': {'path': 'b.txt', 'line': 0}}


def test_a_patch_over_one_mebibyte_applies(tmp_path):
    # The model's output limit bounds a patch, not a size of its own (#1168 decision 11).
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    service = FileService(scratch, tmp_path / 'state')
    line = 'x' * 1023
    body = ''.join('+' + line + '\n' for _ in range(1100))
    patch = '*** Begin Patch\n*** Add File: big.txt\n' + body + '*** End Patch\n'
    assert len(patch.encode()) > 1 << 20
    result = service.patch({'run_id': 'r', 'patch': patch, 'claim_id': str(uuid.uuid4()), 'apply': True})
    assert result == {'changed': ['big.txt']}
    assert (scratch / 'big.txt').stat().st_size == 1100 * 1024


def test_search_order_is_path_component_order_and_pages_reach_every_file(tmp_path):
    scratch = tmp_path / 'scratch'
    (scratch / 'a').mkdir(parents=True)
    (scratch / 'b').mkdir()
    (scratch / 'a' / 'x').write_text('hit\n')
    (scratch / 'a.txt').write_text('hit\n')
    (scratch / 'b' / 'y').write_text('hit\n')
    service = FileService(scratch, tmp_path / 'state')
    request = {'pattern': 'hit', 'regex': False, 'max_results': 1, 'seconds': 5}
    seen, after = [], None
    while True:
        page = service.search(dict(request, after=after) if after else request)
        seen += [m['path'] for m in page['matches']]
        after = page.get('next')
        if after is None:
            break
    assert seen == ['a/x', 'a.txt', 'b/y']
    # A path naming one file searches that file alone.
    only = service.search({'path': 'a.txt', 'pattern': 'hit', 'regex': False, 'max_results': 5, 'seconds': 5})
    assert [m['path'] for m in only['matches']] == ['a.txt']


def test_manifest_stops_within_the_runner_response_bound(tmp_path, monkeypatch):
    import files_v2
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    for index in range(10):
        (scratch / str(index)).touch()
    service = FileService(scratch, tmp_path / 'state')
    request = {'root': '.', 'ignore_files': [], 'exclude': [], 'include': []}
    # Each entry serializes to about 90 bytes, so 300 bytes holds three.
    monkeypatch.setattr(files_v2, 'MANIFEST_RESPONSE_BYTES', 300)

    manifest = service.manifest(request)

    assert manifest['truncated']
    assert 1 <= len(manifest['files']) < 10


@pytest.mark.parametrize('error,code', [
    (FileNotFoundError(), 'file_not_found'),
    (OSError(28, 'full'), 'scratch_disk_full'),
    (OSError(5, 'I/O'), 'file_io_unavailable'),
    (KeyError('limit'), 'file_protocol_mismatch'),
    (ValueError('invalid patch'), 'invalid_file_request'),
])
def test_file_error_preserves_the_cause(error, code):
    from files_v2 import file_error
    assert file_error(error)['code'] == code


def test_file_errors_split_caller_mistakes_from_real_io_and_runner_bugs():
    from files_v2 import file_error, parts
    assert file_error(OSError(errno.EACCES, 'denied'))['code'] == 'invalid_path'
    assert file_error(OSError(errno.EISDIR, 'a directory'))['code'] == 'invalid_path'
    assert file_error(OSError(errno.ELOOP, 'a symlink'))['code'] == 'invalid_path'
    assert file_error(OSError(errno.EIO, 'io'))['code'] == 'file_io_unavailable'
    assert file_error(RuntimeError('bug'))['code'] == 'runner_internal_error'
    with pytest.raises(InvalidPath):
        parts('a' * 256)


@pytest.fixture
def cross_device_service(tmp_path, monkeypatch):
    # In a Task Pod the staging directory and the Scratch Space are separate
    # mounts, so renaming across them fails with EXDEV.
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    original = os.replace

    def cross_device(src, dst, *, src_dir_fd=None, dst_dir_fd=None):
        if src_dir_fd is not None and dst_dir_fd is not None and src_dir_fd != dst_dir_fd:
            raise OSError(errno.EXDEV, 'Invalid cross-device link')
        return original(src, dst, src_dir_fd=src_dir_fd, dst_dir_fd=dst_dir_fd)

    monkeypatch.setattr(os, 'replace', cross_device)
    return FileService(scratch, tmp_path / 'state')


def test_final_write_publishes_after_short_cross_device_writes(tmp_path, monkeypatch, cross_device_service):
    scratch = tmp_path / 'scratch'
    write = os.write
    monkeypatch.setattr(os, 'write', lambda fd, data: write(fd, data[:3]))
    req = {'run_id': 'r', 'path': 'dir/book.pdf', 'data': base64.b64encode(b'pdf-bytes').decode(),
           'offset': 0, 'final': True}
    assert cross_device_service.write(req) == {'size': 9}
    assert (scratch / 'dir' / 'book.pdf').read_bytes() == b'pdf-bytes'
    assert [p.name for p in (scratch / 'dir').iterdir()] == ['book.pdf']
    assert not list((tmp_path / 'state').glob('*.tmp'))


@pytest.mark.parametrize('error', [errno.EIO, errno.ENOSPC], ids=['zero-progress', 'disk-full'])
def test_failed_cross_device_copy_keeps_original_and_staged_data(tmp_path, monkeypatch, cross_device_service, error):
    target = tmp_path / 'scratch' / 'book.pdf'
    target.write_bytes(b'old')
    first = b'x' * (1 << 20)
    req = {'run_id': 'r', 'path': 'book.pdf', 'data': base64.b64encode(first).decode(),
           'offset': 0, 'final': False}
    cross_device_service.write(req)
    write = os.write

    def fail_after_first_chunk(fd, data):
        if data == b'end':
            if error == errno.EIO:
                return 0
            raise OSError(error, 'No space left on device')
        return write(fd, data)

    monkeypatch.setattr(os, 'write', fail_after_first_chunk)
    with pytest.raises(OSError) as failure:
        cross_device_service.write(dict(req, offset=len(first), data=base64.b64encode(b'end').decode(), final=True))
    assert failure.value.errno == error
    assert target.read_bytes() == b'old'
    assert list(target.parent.iterdir()) == [target]
    staged, = (tmp_path / 'state').glob('*.tmp')
    assert staged.read_bytes() == first + b'end'


def test_patch_deletes_large_file_without_allocating_scratch_space(tmp_path, monkeypatch):
    import files_v2

    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    large = scratch / 'oversized.bin'
    # Sparse 20 MiB file exceeds the 16 MiB update/read patch cap.
    with open(large, 'wb') as handle:
        handle.truncate((20 << 20) + 128)
    (scratch / 'small.txt').write_text('keep')

    service = FileService(scratch, tmp_path / 'state')
    real_rename = files_v2.os.rename

    def enospc_rename(*_args, **_kwargs):
        raise OSError(errno.ENOSPC, 'No space left on device')

    monkeypatch.setattr(files_v2.os, 'rename', enospc_rename)
    result = service.patch({
        'run_id': 'run-1',
        'claim_id': str(uuid.uuid4()),
        'apply': True,
        'patch': '*** Begin Patch\n*** Delete File: oversized.bin\n*** End Patch',
    })
    assert result == {'changed': ['oversized.bin']}
    assert not large.exists()
    assert (scratch / 'small.txt').read_text() == 'keep'
    monkeypatch.setattr(files_v2.os, 'rename', real_rename)


def test_patch_delete_only_flag_rejects_adds_and_updates(tmp_path):
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    (scratch / 'a.txt').write_text('hello\n')
    service = FileService(scratch, tmp_path / 'state')

    with pytest.raises(ValueError, match='delete_only'):
        service.patch({
            'run_id': 'run-1',
            'claim_id': str(uuid.uuid4()),
            'apply': True,
            'delete_only': True,
            'patch': '*** Begin Patch\n*** Delete File: a.txt\n*** Add File: b.txt\n+x\n*** End Patch',
        })
    assert (scratch / 'a.txt').read_text() == 'hello\n'


@pytest.mark.skipif(not any(os.getenv(f'AIDASH_TEST_EXDEV_{key}_DIR') for key in ('STAGING', 'TARGET')),
                    reason='requires separate tmpfs mounts with a 1 MiB target')
def test_real_cross_mount_publish():
    from pathlib import Path
    from tempfile import TemporaryDirectory

    with (TemporaryDirectory(dir=os.environ['AIDASH_TEST_EXDEV_STAGING_DIR']) as staging,
          TemporaryDirectory(dir=os.environ['AIDASH_TEST_EXDEV_TARGET_DIR']) as scratch):
        state, root = Path(staging), Path(scratch)
        assert state.stat().st_dev != root.stat().st_dev
        target = root / 'book'
        target.write_bytes(b'old')
        probe = state / 'probe'
        probe.touch()
        with pytest.raises(OSError) as error:
            probe.replace(root / 'probe')
        assert error.value.errno == errno.EXDEV

        service = FileService(root, state)
        data = b'x' * (512 << 10)
        request = dict(run_id='r', path='book', data=base64.b64encode(data).decode(),
                       offset=0, final=True)
        filler = root / 'filler'
        filler.write_bytes(b'y' * (768 << 10))
        with pytest.raises(OSError) as error:
            service.write(request)
        assert error.value.errno == errno.ENOSPC
        filler.unlink()
        assert target.read_bytes() == b'old'
        assert list(root.iterdir()) == [target]
        staged, = state.glob('*.tmp')
        assert staged.read_bytes() == data

        with target.open('rb') as previous:
            assert service.write(request) == {'size': len(data)}
            assert previous.read() == b'old'
        assert target.read_bytes() == data
        assert list(root.iterdir()) == [target]
        assert not list(state.glob('*.tmp'))
