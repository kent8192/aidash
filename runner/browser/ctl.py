"""Runner-side control of a Run's Agent Browser, run inside the Execution Pod.

    ctl.py prepare <run>           stdin {token, handover_port, storage_state}; hands session.py its request
    ctl.py status <run>            prints the non-secret status of the browser
    ctl.py call <run> <seconds>    stdin {tool, arguments}; one Playwright MCP tool call, then the tab cap
    ctl.py state <run>             prints the storage state (secret) of the browser
    ctl.py cleanup <run>           removes the Run's token and directory

Each action prints one JSON document to stdout and never echoes the storage state or the token
anywhere else. Errors are short messages on stderr with exit status 1.
"""
import json
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcp_bridge import load_mcp_session  # noqa: E402
import tabs  # noqa: E402
import tokens  # noqa: E402

LIMIT = 4 * 1048576
STATE_SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'state.mjs')


def run_dir(run_id):
    return os.path.join(tokens.ROOT, tokens.check_run_id(run_id))


def read_json(path):
    with open(path, encoding='utf-8') as file:
        return json.load(file)


def prepare(run_id, request):
    if (not isinstance(request, dict) or not isinstance(request.get('token'), str)
            or not tokens.TOKEN_PATTERN.fullmatch(request['token'])
            or type(request.get('handover_port')) is not int or not 1024 <= request['handover_port'] <= 65535):
        raise ValueError('invalid browser request')
    os.makedirs(tokens.ROOT, mode=0o700, exist_ok=True)
    directory = run_dir(run_id)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    path = os.path.join(directory, 'request.json')
    temporary = path + '.new'
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w', encoding='utf-8') as file:
        json.dump({'token': request['token'], 'handover_port': request['handover_port'],
                   'storage_state': request.get('storage_state')}, file)
    os.replace(temporary, path)
    return {'prepared': True}


def status(run_id):
    try:
        return read_json(os.path.join(run_dir(run_id), 'status.json'))
    except FileNotFoundError:
        return {'state': 'absent'}


def cdp_port(run_id):
    return status(run_id)['cdp_port']


def tool_result(message):
    """`{content, is_error}` of a `tools/call` response message."""
    if 'error' in message:
        text = str(message['error'].get('message', 'tool call failed'))[:2000]
        return {'content': [{'type': 'text', 'text': text}], 'is_error': True}
    result = message.get('result') or {}
    content = result.get('content')
    return {'content': content if isinstance(content, list) else [], 'is_error': bool(result.get('isError'))}


def apply_tab_cap(run_id, result):
    """Close the newest tabs above the cap and tell the Agent (best effort: a tab check that
    fails must not turn a finished tool call into an error)."""
    directory = run_dir(run_id)
    order_path = os.path.join(directory, 'tabs.json')
    try:
        port = cdp_port(run_id)
        try:
            known = read_json(order_path)
        except (FileNotFoundError, ValueError):
            known = []
        order, close = tabs.cap_tabs(known, tabs.page_ids(port))
        for target in close:
            tabs.close_page(port, target)
        with open(order_path, 'w', encoding='utf-8') as file:
            json.dump(order, file)
        if close:
            result['content'].append({'type': 'text', 'text': tabs.notice(len(close))})
    except (OSError, ValueError, KeyError):
        pass
    return result


def call(run_id, seconds, request):
    if (not isinstance(request, dict) or not isinstance(request.get('tool'), str)
            or not isinstance(request.get('arguments', {}), dict)):
        raise ValueError('invalid tool call')
    module = load_mcp_session()
    message = {'jsonrpc': '2.0', 'id': 2, 'method': 'tools/call',
               'params': {'name': request['tool'], 'arguments': request.get('arguments', {})}}
    # A RuntimeError here means the MCP bridge lost the answer (a timeout or a broken stream) after
    # the call may have run: it propagates and ctl exits non-zero, so the outcome is reported
    # unknown and the call is reconciled instead of being retried as an ordinary tool error.
    response = module.call('/run/aidash/mcp-browser-%s.sock' % tokens.check_run_id(run_id), message, seconds)
    return apply_tab_cap(run_id, tool_result(response))


def export_state(run_id):
    result = subprocess.run(['node', STATE_SCRIPT, 'export', str(cdp_port(run_id))], capture_output=True, timeout=60)
    if result.returncode != 0:
        raise RuntimeError('could not read the browser state')
    state = json.loads(result.stdout)
    return {'storage_state': state}


def cleanup(run_id):
    import shutil
    tokens.remove_token(run_id)
    shutil.rmtree(run_dir(run_id), ignore_errors=True)
    return {'cleaned': True}


def main(argv):
    action, run_id = argv[1], tokens.check_run_id(argv[2])
    if action == 'prepare' and len(argv) == 3:
        output = prepare(run_id, json.loads(sys.stdin.buffer.read(LIMIT)))
    elif action == 'status' and len(argv) == 3:
        output = status(run_id)
    elif action == 'call' and len(argv) == 4:
        output = call(run_id, int(argv[3]), json.loads(sys.stdin.buffer.read(LIMIT)))
    elif action == 'state' and len(argv) == 3:
        output = export_state(run_id)
    elif action == 'cleanup' and len(argv) == 3:
        output = cleanup(run_id)
    else:
        raise SystemExit('invalid browser control request')
    sys.stdout.write(json.dumps(output, separators=(',', ':'), ensure_ascii=False))


if __name__ == '__main__':
    if len(sys.argv) < 3:
        raise SystemExit('invalid browser control request')
    try:
        main(sys.argv)
    except (OSError, ValueError, RuntimeError, KeyError, subprocess.SubprocessError) as error:
        print(type(error).__name__ + ': ' + str(error)[:200] if not isinstance(error, ValueError) else 'invalid request',
              file=sys.stderr)
        raise SystemExit(1) from None
