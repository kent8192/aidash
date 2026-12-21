#!/usr/bin/env python3
"""Smoke test the Rust commands and local mTLS launcher without a Kubernetes cluster."""
import argparse
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
from threading import Thread
import time
import urllib.error

from workload_fixture import certificates, client

ROOT = Path(__file__).resolve().parents[1]


def smoke(binaries, directory):
    for name, required in [('aidash-runner', 'activity'), ('aidash-node-guard', 'gvisor-installer')]:
        version = subprocess.check_output([binaries / name, '--version'], text=True)
        manifest = json.loads(subprocess.check_output([binaries / name, '--capabilities']))
        assert version.startswith(name + ' ') and required in manifest['capabilities']
        print(version.strip(), manifest['protocol_version'])

    certificates(directory)
    shutil.copy2(binaries / 'aidash-runner', directory / 'aidash-runner')
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        port = listener.getsockname()[1]
    # Refuse Kubernetes requests immediately, without using a real cluster.
    # Admission must close while health and activity stay available over mTLS.
    class Unavailable(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_error(403)

        def log_message(self, *args):
            pass

    with HTTPServer(('127.0.0.1', 0), Unavailable) as unavailable:
        Thread(target=unavailable.serve_forever, daemon=True).start()
        endpoint = f'http://127.0.0.1:{unavailable.server_port}'
        kube = directory / 'kubeconfig'
        kube.write_text(json.dumps({
            'apiVersion': 'v1', 'kind': 'Config', 'current-context': 'local',
            'contexts': [{'name': 'local', 'context': {'cluster': 'local', 'user': 'test'}}],
            'clusters': [{'name': 'local', 'cluster': {'server': endpoint}}],
            'users': [{'name': 'test', 'user': {}}],
        }))
        journal = directory / 'journal'
        profile = {'image': 'fixture', 'namespace': 'test', 'listen_host': '127.0.0.1',
                   'listen_port': port, 'journal': str(journal), 'kubeconfig': str(kube)}
        (directory / 'runner-profile.json').write_text(json.dumps({'runner': profile}))
        caller = client(directory / 'server')

        def get(path):
            url = f'https://runner.default.workload.aidash.internal:{port}/v1/{path}'
            with caller.open(url, timeout=5) as response:
                return json.load(response)

        with subprocess.Popen([sys.executable, ROOT / 'scripts/start-capability-runner.py', directory]) as runner:
            try:
                deadline = time.monotonic() + 30
                while True:
                    try:
                        health = get('health')
                        break
                    except urllib.error.URLError as error:
                        if (not isinstance(error.reason, ConnectionRefusedError)
                                or runner.poll() is not None or time.monotonic() >= deadline):
                            raise
                        time.sleep(0.1)
                assert health['verified'] is False
                assert health['instance'] == json.loads((journal / 'instance').read_text())
                assert get('activity')['protocol'] == 'aidash-runner-activity/1'
            finally:
                runner.terminate()
                unavailable.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', type=Path)
    args = parser.parse_args()
    if not args.bin_dir:
        manifest = ROOT / 'runner/Cargo.toml'
        subprocess.run(['cargo', 'test', '--manifest-path', manifest, '--locked'], check=True)
        metadata = subprocess.check_output(['cargo', 'metadata', '--no-deps', '--format-version', '1',
                                            '--manifest-path', manifest])
        args.bin_dir = Path(json.loads(metadata)['target_directory']) / 'debug'
    with tempfile.TemporaryDirectory() as tmp:
        smoke(args.bin_dir.resolve(), Path(tmp).resolve())
