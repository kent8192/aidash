"""Run the debug CLI against the same file layout as the sandbox image."""
import base64
import json
import os
from pathlib import Path
import subprocess
import tempfile


def sandbox_binary():
    default = Path(__file__).resolve().parent / 'target'
    return (Path(os.environ.get('CARGO_TARGET_DIR', default)) / 'debug/aidash-sandbox-tools').resolve(strict=True)


def render(original, page, output, visual=None, text_only=False):
    options = json.dumps({'visual': visual, 'text_only': text_only}).encode()
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        (root / 'references').mkdir()
        (root / 'references/original').symlink_to(original.resolve())
        (root / 'work').symlink_to(output.parent.resolve())
        (root / 'opt').mkdir()
        (root / 'opt/aidash').symlink_to(Path(__file__).resolve().parent)
        reply = subprocess.check_output(
            [sandbox_binary(), 'render', str(page), base64.urlsafe_b64encode(options).decode().rstrip('=')],
            env={**os.environ, 'AIDASH_TEST_SANDBOX_ROOT': directory}, timeout=150)
        return json.loads(reply)
