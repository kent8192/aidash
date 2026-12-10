"""Run vendor OAuth sign-in inside an isolated ACP Pod without VNC or Chromium."""
import http.client
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
from urllib.parse import parse_qsl, urlsplit

STATE_DIR = Path('/tmp/acp-sign-in')
CHALLENGE_FILE = STATE_DIR / 'challenge.json'
DELIVERED_MARKER = STATE_DIR / 'delivered'
LAUNCH = ['/usr/local/bin/aidash-acp', '/opt/aidash/adapters/node_modules/.bin', '/profile', '/work']
ALLOWED_HOSTS = {'localhost', '127.0.0.1'}
FORBIDDEN_QUERY_KEYS = {'access_token', 'refresh_token', 'id_token', 'token'}
REDIRECT_STATUSES = (301, 302, 303, 307, 308)
MAX_LOOPBACK_REDIRECTS = 3
CALLBACK_DEADLINE_SECONDS = 12.0


def has_control(value):
    return any(ord(ch) <= 0x1f or ord(ch) == 0x7f for ch in value)


def load_challenge():
    if not CHALLENGE_FILE.is_file():
        return None
    data = json.loads(CHALLENGE_FILE.read_text(encoding='utf-8'))
    if (not isinstance(data, dict)
            or data.get('flow') != 'loopback_redirect'
            or data.get('harness') not in ('codex', 'antigravity', 'claude_code')
            or not isinstance(data.get('authorization_url'), str)
            or data.get('callback_host') not in ALLOWED_HOSTS
            or type(data.get('callback_port')) is not int
            or not 1024 <= data['callback_port'] <= 65535
            or not isinstance(data.get('callback_path'), str)
            or not data['callback_path'].startswith('/')
            or not isinstance(data.get('state'), str)
            or not data['state']):
        return None
    return data


def public_challenge(challenge):
    return {
        'flow': challenge['flow'],
        'harness': challenge['harness'],
        'authorization_url': challenge['authorization_url'],
        'callback_host': challenge['callback_host'],
        'callback_port': challenge['callback_port'],
        'callback_path': challenge['callback_path'],
    }


def validate_callback(challenge, callback_url):
    if (not isinstance(callback_url, str)
            or not callback_url
            or len(callback_url) > 8192
            or has_control(callback_url)):
        raise ValueError('invalid callback URL')
    parsed = urlsplit(callback_url)
    if (parsed.scheme != 'http'
            or parsed.username is not None
            or parsed.password is not None
            or parsed.fragment
            or parsed.hostname != challenge['callback_host']
            or parsed.port != challenge['callback_port']
            or parsed.path != challenge['callback_path']
            or not parsed.query):
        raise ValueError('callback URL does not match active sign-in challenge')
    pairs = parse_qsl(parsed.query, keep_blank_values=True, strict_parsing=True)
    params = {}
    for key, value in pairs:
        if key in params or key.lower() in FORBIDDEN_QUERY_KEYS or has_control(key) or has_control(value):
            raise ValueError('invalid callback parameters')
        params[key] = value
    if params.get('state') != challenge['state']:
        raise ValueError('callback state mismatch')
    has_code = 'code' in params
    has_error = 'error' in params
    if has_code == has_error:
        raise ValueError('callback requires exactly one of code or error')
    if has_code and not (0 < len(params['code']) <= 4096):
        raise ValueError('invalid authorization code')
    if has_error and not (0 < len(params['error']) <= 256):
        raise ValueError('invalid authorization error')
    return parsed.path, parsed.query


def read_challenge_command():
    if DELIVERED_MARKER.exists():
        sys.exit(2)
    challenge = load_challenge()
    if challenge is None:
        sys.exit(1)
    print(json.dumps(public_challenge(challenge)))


def loopback_redirect_target(location, callback_port):
    """Return path+query if Location targets the same loopback listener, else None."""
    if (not isinstance(location, str)
            or not location
            or len(location) > 8192
            or has_control(location)):
        return None
    if location.startswith('/'):
        if location.startswith('//'):
            return None
        parsed = urlsplit(location)
        if parsed.scheme or parsed.netloc or not parsed.path.startswith('/'):
            return None
        return f'{parsed.path}?{parsed.query}' if parsed.query else parsed.path
    parsed = urlsplit(location)
    if (parsed.scheme != 'http'
            or parsed.username is not None
            or parsed.password is not None
            or parsed.hostname not in ALLOWED_HOSTS
            or parsed.port != callback_port
            or not parsed.path.startswith('/')):
        return None
    return f'{parsed.path}?{parsed.query}' if parsed.query else parsed.path


def deliver_callback_command():
    challenge = load_challenge()
    if challenge is None:
        sys.exit(1)
    try:
        payload = json.load(sys.stdin)
        path, query = validate_callback(challenge, payload.get('callback_url'))
    except (ValueError, TypeError, AttributeError):
        sys.exit(3)
    try:
        fd = os.open(DELIVERED_MARKER, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        os.close(fd)
    except FileExistsError:
        sys.exit(2)
    port = challenge['callback_port']
    host = f"{challenge['callback_host']}:{port}"
    target = f'{path}?{query}'
    deadline = time.monotonic() + CALLBACK_DEADLINE_SECONDS
    for hop in range(MAX_LOOPBACK_REDIRECTS + 1):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            sys.exit(4)
        conn = http.client.HTTPConnection('127.0.0.1', port, timeout=remaining)
        try:
            conn.request('GET', target, headers={'Host': host, 'Connection': 'close'})
            resp = conn.getresponse()
            status = resp.status
            location = resp.getheader('Location')
            resp.read(4096)
        except (OSError, http.client.HTTPException, ValueError):
            sys.exit(4)
        finally:
            conn.close()
        if status not in REDIRECT_STATUSES or not location or hop == MAX_LOOPBACK_REDIRECTS:
            break
        next_target = loopback_redirect_target(location, port)
        if next_target is None:
            break
        target = next_target
    print(json.dumps({'delivered': True}))


def authenticate(job):
    if job.get('request') != {'operation': 'authenticate'}:
        raise ValueError('sign-in worker requires an authenticate job')
    timeout = job['timeout_seconds']
    os.umask(0o077)
    shutil.rmtree(STATE_DIR, ignore_errors=True)
    STATE_DIR.mkdir(mode=0o700, exist_ok=False)
    env = {
        **os.environ,
        'AIDASH_ACP_AUTH_CHALLENGE_FILE': str(CHALLENGE_FILE),
    }
    try:
        response = subprocess.run(
            LAUNCH,
            input=json.dumps(job).encode('utf-8'),
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=env,
            check=True,
            timeout=timeout,
        )
        return 'authenticated' if json.loads(response.stdout)['status'] == 'authenticated' else 'failed'
    finally:
        shutil.rmtree(STATE_DIR, ignore_errors=True)


def main():
    if len(sys.argv) == 2 and sys.argv[1] == '--read-challenge':
        read_challenge_command()
        return
    if len(sys.argv) == 2 and sys.argv[1] == '--deliver-callback':
        deliver_callback_command()
        return
    try:
        request = json.load(sys.stdin)
        status = authenticate(request['job'])
        reason = 'sign_in_failed' if status == 'failed' else None
    except subprocess.TimeoutExpired:
        status, reason = 'failed', 'timed_out'
    except (KeyError, RuntimeError, ValueError, OSError, subprocess.CalledProcessError):
        status, reason = 'failed', 'authentication_unavailable'
    # The Runner never receives terminal output, tokens, or browser contents.
    print(json.dumps({
        'status': status,
        'reason': reason,
        'records': [],
        'prompt_queued': False,
        'history_truncated': False,
    }))


if __name__ == '__main__':
    main()
