"""Fold Scope warnings appended to foreground command output (#1448)."""
import base64
import json
import os
import stat
from pathlib import Path
from types import SimpleNamespace

import pytest

import fold_scope
from execution_pod import ExecutionPodController

import itertools

OPS = itertools.count(1)
THREAD = '11111111-1111-4111-8111-111111111111'
OTHER = '22222222-2222-4222-8222-222222222222'
DUTY = '33333333-3333-4333-8333-333333333333'


def listing(root=(), threads=(), duties=()):
    def pairs(names):
        return [[name.rstrip('/'), name.endswith('/')] for name in names]
    return {'root': pairs(root), 'threads': pairs(threads), 'duties': pairs(duties)}


def run(tmp_path, results, cwd='threads/' + THREAD, kube=None, controller=None, stdout=b'hello\n'):
    """Finish one foreground shell command; `results` are the helper listings, in order.

    Returns the stored stdout, the controller and the `foldscope` helper calls.
    """
    op = '00000000-0000-4000-8000-%012d' % next(OPS)
    calls = []
    queue = list(results)

    def default_kube(args, **kwargs):
        if not any('foldscope' in arg for arg in args):
            return SimpleNamespace(returncode=0, stdout=b'')
        calls.append((args, kwargs))
        item = queue.pop(0)
        if isinstance(item, Exception):
            raise item
        return SimpleNamespace(returncode=0, stdout=json.dumps(item).encode())

    if controller is None:
        controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    controller.backend.kube = kube or default_kube
    record = {'operation_id': op, 'scratch_space_id': 's', 'run_id': 'r', 'pod': 'pod', 'pod_uid': 'uid',
              'status': 'running', 'kind': 'shell', 'background': False, 'cwd': cwd}
    controller._command_path(op).write_text(json.dumps(record))
    out = {'stdout': base64.b64encode(stdout).decode(), 'stderr': '', 'truncated': False}
    controller._finish_command(record, {'status': 'completed', 'exit_code': 0}, out)
    stored = base64.b64decode(controller._read_command(op)['stdout']).decode()
    return stored, controller, calls


def test_new_root_file_is_warned(tmp_path):
    stored, _, calls = run(tmp_path, [listing(root=['ocr_manifest.json'])])
    assert stored == (
        'hello\nNot in the Fold Scope, so it will not survive this Task: /work/ocr_manifest.json. '
        f'Move it into threads/{THREAD}/ or /work/shared.\n')
    assert any('foldscope' in arg for arg in calls[0][0])
    assert calls[0][1]['timeout'] == 2


def test_in_scope_and_regenerable_names_are_not_warned(tmp_path):
    found = listing(root=['threads/', 'duties/', 'shared/', '.aidash/', 'node_modules/', 'target/', 'dist/'],
                    threads=[THREAD + '/', '.cache/'], duties=['build/'])
    stored, _, _ = run(tmp_path, [found])
    assert stored == 'hello\n'


def test_other_thread_folder_is_warned_with_trailing_slash(tmp_path):
    stored, _, _ = run(tmp_path, [listing(threads=[THREAD + '/', OTHER + '/', 'loose.txt'])])
    assert f'Fold Scope, so it will not survive this Task: /work/threads/{OTHER}/. ' in stored
    assert '/work/threads/loose.txt. ' in stored
    assert THREAD + '/.' not in stored


def test_duty_task_keeps_own_duty_and_names_it_in_the_hint(tmp_path):
    other_duty = '44444444-4444-4444-8444-444444444444'
    stored, _, _ = run(tmp_path, [listing(root=['x.txt'], threads=[OTHER + '/'], duties=[DUTY + '/', other_duty + '/'])],
                       cwd='duties/' + DUTY)
    assert f'/work/duties/{other_duty}/. ' in stored
    assert f'/work/duties/{DUTY}/.' not in stored
    assert f'Move it into duties/{DUTY}/ or /work/shared.' in stored
    # A Duty Task also folds its Thread, which the Runner cannot name, so other Threads are not judged.
    assert '/work/threads/' not in stored


def test_unknown_own_directory_skips_the_helper(tmp_path):
    stored, _, calls = run(tmp_path, [], cwd='.')
    assert stored == 'hello\n' and calls == []


def test_each_path_is_warned_once_per_task(tmp_path):
    first, controller, _ = run(tmp_path, [listing(root=['a.txt'])])
    assert 'a.txt' in first
    second, controller, _ = run(tmp_path, [listing(root=['a.txt', 'b.txt'])], controller=controller)
    assert 'b.txt' in second and 'a.txt' not in second


def test_cap_is_ten_lines_then_a_count_and_the_rest_warn_later(tmp_path):
    names = [f'f{index:02}.txt' for index in range(13)]
    stored, controller, _ = run(tmp_path, [listing(root=names)])
    lines = stored.splitlines()[1:]
    assert len(lines) == 11 and lines[-1] == 'and 3 more paths are not in the Fold Scope.'
    assert '/work/f09.txt.' in lines[9] and 'f10' not in stored
    later, _, _ = run(tmp_path, [listing(root=names)], controller=controller)
    assert [line.split('Task: ')[1].split('. ')[0] for line in later.splitlines()[1:]] == [
        '/work/f10.txt', '/work/f11.txt', '/work/f12.txt']


def test_helper_failure_leaves_output_unchanged(tmp_path):
    from subprocess import TimeoutExpired
    for failure in (TimeoutExpired('kubectl', 2), RuntimeError('gone'), 'not json'):
        if failure == 'not json':
            def kube(args, **kwargs):
                return SimpleNamespace(returncode=0, stdout=b'oops')
        else:
            def kube(args, _failure=failure, **kwargs):
                if 'forget' in args:
                    return SimpleNamespace(returncode=0, stdout=b'')
                raise _failure
        stored, _, _ = run(tmp_path, [], kube=kube)
        assert stored == 'hello\n'
    def failing(args, **kwargs):
        return SimpleNamespace(returncode=1, stdout=b'')
    assert run(tmp_path, [], kube=failing)[0] == 'hello\n'


def test_background_and_non_shell_commands_are_not_checked(tmp_path):
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=lambda *a, **k: 1 / 0), {}, admitted=True)
    OP = '00000000-0000-4000-8000-%012d' % next(OPS)
    for extra in ({'background': True}, {'kind': 'python_cell'}):
        record = {'operation_id': OP, 'scratch_space_id': 's', 'run_id': 'r', 'pod': 'pod', 'status': 'running',
                  'kind': 'shell', 'background': False, 'cwd': 'threads/' + THREAD, **extra}
        record['operation_id'] = OP
        controller._command_path(OP).write_text(json.dumps(record))
        controller._finish_command(record, {'status': 'completed', 'exit_code': 0},
                                   {'stdout': '', 'stderr': '', 'truncated': False})


def test_pod_listing_reads_names_only_and_skips_whiteouts(tmp_path):
    work = tmp_path / 'work'
    (work / 'threads' / OTHER).mkdir(parents=True)
    (work / 'duties').mkdir()
    (work / 'a.txt').write_text('x')
    (work / 'dir').mkdir()
    (work / 'dir' / 'deep').write_text('x')
    try:
        os.mknod(work / 'deleted', stat.S_IFCHR, os.makedev(0, 0))
    except PermissionError:
        pass  # whiteouts need CAP_MKNOD; the listing code path is covered when it is available
    found = fold_scope.listing(str(tmp_path))
    assert found['root'] == [['a.txt', False], ['dir', True], ['duties', True], ['threads', True]]
    assert found['threads'] == [[OTHER, True]] and found['duties'] == []
    assert fold_scope.listing(str(tmp_path / 'missing')) == {'root': [], 'threads': [], 'duties': []}


@pytest.mark.parametrize('name', ['threads', 'duties'])
def test_pod_listing_skips_symlinked_directory_but_keeps_siblings(tmp_path, name):
    outside = tmp_path / 'outside'
    outside.mkdir()
    (outside / 'private').touch()
    work = tmp_path / 'upper' / 'work'
    work.mkdir(parents=True)
    (work / name).symlink_to(outside)
    (work / 'visible').touch()
    found = fold_scope.listing(tmp_path / 'upper')
    assert found[name] == []
    assert ['visible', False] in found['root']


def test_pod_listing_never_descends_through_symlinked_work(tmp_path):
    outside = tmp_path / 'outside'
    (outside / 'duties' / 'private').mkdir(parents=True)
    upper = tmp_path / 'upper'
    upper.mkdir()
    (upper / 'work').symlink_to(outside)
    assert fold_scope.listing(upper) == listing()


def test_helper_is_streamed_and_dispatched():
    from helper_transport import MODULES
    assert 'fold_scope' in MODULES
    assert "sys.argv[1] == 'foldscope'" in (Path(__file__).parent / 'sandbox_v2.py').read_text()
