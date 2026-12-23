"""Run with AIDASH_TEST_POD_BASE set to the built --target pod-base tag."""
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import time

import pytest

IMAGE_BINARY = '/opt/aidash/aidash-pod-helper'
BINARY = '/.aidash-helpers/aidash-pod-helper'


def test_static_pod_base(tmp_path):
    image = os.getenv('AIDASH_TEST_POD_BASE')
    if not image:
        pytest.skip('set AIDASH_TEST_POD_BASE to the built image')

    def docker(*args):
        return subprocess.check_output(['docker', *args]).decode().strip()

    assert docker('run', '--rm', image, '--version').startswith('aidash-pod-helper ')
    manifest = docker('run', '--rm', image, 'manifest')
    assert docker('run', '--rm', image, '--capabilities') == manifest
    assert json.loads(manifest)['protocol_version'].startswith('2.')
    helpers = tmp_path / 'helpers'
    helpers.mkdir()
    cid = docker('create', '-v', f'{helpers}:/helpers', '--tmpfs', '/scratch-system', image, 'prepare')
    try:
        with tarfile.open(fileobj=io.BytesIO(subprocess.check_output(['docker', 'export', cid]))) as archive:
            files = [m.name for m in archive if not m.isdir()]
            print(files)
            assert set(files) - {'dev/console', 'etc/mtab', '.dockerenv', 'etc/hostname', 'etc/hosts', 'etc/resolv.conf'} == {IMAGE_BINARY[1:]}
        docker('start', cid)
        for _ in range(200):
            if (helpers / '.guard-waiting').exists():
                break
            time.sleep(.05)
        docker('exec', cid, IMAGE_BINARY, 'prepare', 'guard-waiting')
        docker('exec', cid, IMAGE_BINARY, 'prepare', 'guard-ready', '128')
        assert docker('wait', cid) == '0'
        assert json.loads((helpers / 'manifest.json').read_bytes()) == json.loads(manifest)
        assert docker('run', '--rm', '-v', f'{helpers}:/.aidash-helpers:ro',
                      '--entrypoint', BINARY, image, 'manifest') == manifest
        print('prepare exit 0, mounted manifest verified')
    finally:
        docker('rm', '-f', cid)

    guest = os.getenv('AIDASH_TEST_SANDBOX')
    if guest:
        script = Path(__file__).resolve().parent / 'fixtures/pod_base_browser.py'
        print(docker('run', '--rm', '--network', 'none', '--shm-size', '512m',
                     '--tmpfs', '/run/aidash:uid=10000,gid=10000', '-w', '/tmp',
                     '-e', 'HOME=/tmp', '-e', 'HTTPS_PROXY=http://aidash:test@127.0.0.1:9000',
                     '-v', f'{helpers}:/.aidash-helpers:ro',
                     '-v', f'{script}:/browser.py:ro', '--entrypoint', 'python3', guest, '/browser.py'))
