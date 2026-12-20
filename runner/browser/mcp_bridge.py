"""Resolve the same MCP bridge for the Browser supervisor and control client."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess

from helper_protocol import BINARY, MANIFEST, validate_manifest

LOADER = ['/.aidash-helpers/loader', '--library-path', '/.aidash-helpers/lib:/.aidash-helpers/python/lib',
          '/.aidash-helpers/python/bin/python3', '-I']


def command():
    if Path(BINARY).is_file():
        validate_manifest(json.loads(Path(MANIFEST).read_bytes()), ['mcp_session'])
        return [BINARY, 'mcp']
    path = Path(os.environ.get('AIDASH_MCP_SESSION_MODULE', '/.aidash-helpers/mcp_session.py'))
    if not path.is_file():
        # Streamed bases only mount the interpreter and launcher.
        path = Path(__file__).resolve().parent.parent / 'mcp_session.py'
    return [*LOADER, str(path)]


class StaticSession:
    @staticmethod
    def ping(path):
        result = subprocess.run([BINARY, 'mcp', 'ping', path], capture_output=True, timeout=3)
        return result.returncode == 0 and json.loads(result.stdout).get('ready') is True

    @staticmethod
    def call(path, message, timeout):
        result = subprocess.run([BINARY, 'mcp', 'call', path, str(timeout)],
                                input=json.dumps(message, ensure_ascii=False, separators=(',', ':')).encode() + b'\n',
                                capture_output=True, timeout=timeout + 2)
        if result.returncode:
            raise RuntimeError('MCP call failed')
        return json.loads(result.stdout)['message']


def load_mcp_session():
    argv = command()
    if argv[0] == BINARY:
        return StaticSession
    spec = importlib.util.spec_from_file_location('aidash_mcp_session', argv[-1])
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module
