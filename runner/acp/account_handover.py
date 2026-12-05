"""Run the vendor sign-in on a private desktop inside a dedicated ACP Pod."""
import json
import os
from pathlib import Path
import re
from signal import SIGKILL, SIGTERM
import socket
import subprocess
import sys
import tempfile
import time

READY = Path('/tmp/acp-handover-ready')
LAUNCH = ['/usr/local/bin/aidash-acp', '/opt/aidash/adapters/node_modules/.bin', '/profile', '/work']
VNC_PORT = 5900
DISPLAY = ':99'


def start(argv, env):
    return subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL, start_new_session=True)


def stop(child):
    try:
        os.killpg(child.pid, SIGTERM)
        child.wait(timeout=2)
    except subprocess.TimeoutExpired:
        os.killpg(child.pid, SIGKILL)
        child.wait()
    except ProcessLookupError:
        child.wait()


def listening(port):
    try:
        with socket.create_connection(('127.0.0.1', port), timeout=.2):
            return True
    except OSError:
        return False


def ready(child, probe, seconds=15):
    deadline = time.monotonic() + seconds
    while child.poll() is None and time.monotonic() < deadline:
        if probe():
            return
        time.sleep(.05)
    raise RuntimeError('authentication display failed to start')


def claude_terminal(result):
    # Only the CLI receives the terminal. Preserve its exit status across xterm.
    command = [LAUNCH[0], 'claude-terminal-login', *LAUNCH[1:]]
    status = subprocess.run(command, check=False).returncode
    Path(result).write_text('ok' if status == 0 else 'failed', encoding='ascii')


def authenticate(job, token, port):
    if not re.fullmatch(r'[A-Za-z0-9_-]{43}', token) or not 1024 <= port <= 65535:
        raise ValueError('invalid authentication screen')
    if job['request'] != {'operation': 'authenticate'}:
        raise ValueError('authentication screen requires a sign-in job')
    timeout = job['timeout_seconds']
    deadline = time.monotonic() + timeout
    children = []
    os.umask(0o077)
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='acp-sign-in-') as directory:
        root = Path(directory)
        env = {**os.environ, 'DISPLAY': DISPLAY, 'HOME': directory, 'XDG_RUNTIME_DIR': directory}
        try:
            xvfb = start(['Xvfb', DISPLAY, '-screen', '0', '1280x800x24', '-nolisten', 'tcp'], env)
            children.append(xvfb)
            ready(xvfb, lambda: Path('/tmp/.X11-unix/X99').exists())
            proxy = env['AIDASH_ACP_HTTPS_PROXY']
            chromium = start([
                'chromium', '--no-sandbox', '--no-first-run', '--no-default-browser-check',
                '--disable-dev-shm-usage', '--disable-gpu', '--disable-breakpad', '--disable-sync',
                '--disable-component-update', '--disable-background-networking', '--password-store=basic',
                '--remote-debugging-address=127.0.0.1', '--remote-debugging-port=0',
                f'--user-data-dir={root / "chromium"}', f'--proxy-server={proxy}',
                '--window-size=1280,800', '--window-position=0,0', 'about:blank',
            ], env)
            children.append(chromium)
            devtools = root / 'chromium' / 'DevToolsActivePort'
            ready(chromium, devtools.exists, seconds=30)
            env['AIDASH_ACP_AUTH_BROWSER_PORT'] = devtools.read_text(encoding='ascii').splitlines()[0]
            vnc = start(['x11vnc', '-display', DISPLAY, '-rfbport', str(VNC_PORT), '-localhost',
                         '-nopw', '-forever', '-noxdamage', '-noipv6', '-quiet'], env)
            children.append(vnc)
            ready(vnc, lambda: listening(VNC_PORT))
            token_file = root / 'token'
            token_file.write_text(f'{token}: 127.0.0.1:{VNC_PORT}\n', encoding='ascii')
            websocket = start(['websockify', '--web', '/usr/share/novnc', '--token-plugin', 'TokenFile',
                               '--token-source', str(token_file), f'0.0.0.0:{port}'], env)
            children.append(websocket)
            ready(websocket, lambda: listening(port))
            READY.touch(exist_ok=False)
            remaining = max(.1, deadline - time.monotonic())
            if job['harness'] == 'claude_code':
                result = root / 'claude-exit'
                terminal = start(['xterm', '-geometry', '100x24+32+32', '-T', 'Claude Code sign-in',
                                  '-e', '/usr/bin/python3', __file__, '--claude-terminal', str(result)], env)
                children.append(terminal)
                terminal.wait(timeout=remaining)
                return 'authenticated' if result.exists() and result.read_text(encoding='ascii') == 'ok' else 'failed'
            response = subprocess.run(LAUNCH, input=json.dumps(job).encode(), stdout=subprocess.PIPE,
                                      stderr=subprocess.DEVNULL, env=env, check=True, timeout=remaining)
            return 'authenticated' if json.loads(response.stdout)['status'] == 'authenticated' else 'failed'
        finally:
            READY.unlink(missing_ok=True)
            for child in reversed(children):
                stop(child)


def main():
    if len(sys.argv) == 3 and sys.argv[1] == '--claude-terminal':
        claude_terminal(sys.argv[2])
        return
    try:
        request = json.load(sys.stdin)
        status = authenticate(request['job'], request['screen_token'], request['screen_port'])
        reason = 'sign_in_failed' if status == 'failed' else None
    except subprocess.TimeoutExpired:
        status, reason = 'failed', 'timed_out'
    except (KeyError, RuntimeError, ValueError, OSError, subprocess.CalledProcessError):
        status, reason = 'failed', 'authentication_screen_unavailable'
    # The Runner never receives terminal output, OAuth URLs or browser contents.
    print(json.dumps({'status': status, 'reason': reason, 'records': [], 'prompt_queued': False,
                      'history_truncated': False}))


if __name__ == '__main__':
    main()
