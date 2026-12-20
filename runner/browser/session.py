"""One Run's Agent Browser, supervised inside the Execution Pod.

Started by the Runner as the Run's `mcp_session` background command, so a Run stop, a Pod stop
or a Run cancel ends it like any other Run session. It owns, for one Run in slot `n`:

  Xvfb :(100+n) 1280x800      x11vnc 127.0.0.1:(5900+n)     this process's asyncio proxy
  Chromium (CDP 127.0.0.1:(9300+n))                         Playwright MCP over that CDP
  and, once per Pod, one websockify that serves noVNC on the handover port by token file.

All state lives under /tmp/aidash-browser/<run>/ (the Pod's memory-backed /tmp, mode 0700);
nothing is written to the Scratch Space. The storage state and the proxy credential are never
logged. The credential arrives in HTTPS_PROXY like for any command of a Run.
"""
import asyncio
import concurrent.futures
import glob
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
from urllib.parse import urlsplit

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import proxy as forward_proxy  # noqa: E402
import mcp_bridge  # noqa: E402
import tabs  # noqa: E402
import tokens  # noqa: E402

ROOT = tokens.ROOT
SLOTS = 8
VIEWPORT = '1280x800'
HANDOVER_PORT = 6080
PLAYWRIGHT_MCP = '/opt/playwright-mcp/node_modules/@playwright/mcp/cli.js'
NOVNC_WEB = '/usr/share/novnc'
STATE_SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'state.mjs')
PROXY_VARIABLES = ('HTTP_PROXY', 'HTTPS_PROXY', 'http_proxy', 'https_proxy', 'ALL_PROXY', 'all_proxy',
                   'NO_PROXY', 'no_proxy', 'NODE_USE_ENV_PROXY')
# One worker thread runs every blocking check, so the supervisor adds one thread to the Pod, not a pool.
BLOCKING = concurrent.futures.ThreadPoolExecutor(max_workers=1)


def run_dir(run_id):
    return os.path.join(ROOT, tokens.check_run_id(run_id))


def mcp_socket(run_id):
    return '/run/aidash/mcp-browser-%s.sock' % tokens.check_run_id(run_id)


def ports(slot):
    return {'display': ':%d' % (100 + slot), 'cdp': 9300 + slot, 'vnc': 5900 + slot}


def write_json(path, value):
    """Write a 0600 JSON file atomically."""
    temporary = path + '.new'
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w', encoding='utf-8') as file:
        json.dump(value, file)
    os.replace(temporary, path)


def pid_alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


class slots_locked:
    """The Pod-wide lock every supervisor holds while it takes or frees a slot, so a slot
    another supervisor is still claiming is never seen as free."""

    def __init__(self, root):
        self.base = os.path.join(root, 'slots')

    def __enter__(self):
        import fcntl
        os.makedirs(self.base, mode=0o700, exist_ok=True)
        self.fd = os.open(os.path.join(self.base, '.lock'), os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
        fcntl.flock(self.fd, fcntl.LOCK_EX)
        return self.base

    def __exit__(self, *_):
        os.close(self.fd)  # closing releases the lock


def allocate_slot(root=ROOT, slots=SLOTS):
    """Take the lowest free slot of this Pod; a slot whose process is gone is reclaimed."""
    with slots_locked(root) as base:
        for slot in range(slots):
            path = os.path.join(base, str(slot))
            try:
                os.mkdir(path, 0o700)
            except FileExistsError:
                try:
                    with open(os.path.join(path, 'pid')) as file:
                        if pid_alive(int(file.read())):
                            continue
                except (OSError, ValueError):
                    pass
            write_text_atomic(os.path.join(path, 'pid'), str(os.getpid()))
            return slot
    raise RuntimeError('no free browser slot in this Pod')


def write_text_atomic(path, text):
    """Write a 0600 file atomically, so a reader never sees it half written."""
    temporary = path + '.new'
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w', encoding='utf-8') as file:
        file.write(text)
    os.replace(temporary, path)


def release_slot(slot, root=ROOT):
    with slots_locked(root) as base:
        shutil.rmtree(os.path.join(base, str(slot)), ignore_errors=True)


def gateway_from_environment(environ=os.environ):
    """`((host, port), credential)` from the proxy variable of this Run's command."""
    for key in ('HTTPS_PROXY', 'https_proxy', 'HTTP_PROXY', 'http_proxy'):
        value = environ.get(key)
        if value:
            parts = urlsplit(value)
            if parts.hostname and parts.port and parts.username == 'aidash' and parts.password:
                return (parts.hostname, parts.port), parts.password
    raise RuntimeError('the Run has no Egress proxy credential')


def chromium_binary():
    candidates = sorted(glob.glob(os.path.join(os.environ.get('PLAYWRIGHT_BROWSERS_PATH', '/opt/playwright-browsers'),
                                               'chromium-*', 'chrome-linux*', 'chrome')))
    if not candidates:
        raise RuntimeError('Chromium is not installed in this image')
    return candidates[-1]


def clean_environment(**extra):
    environment = {key: value for key, value in os.environ.items() if key not in PROXY_VARIABLES}
    environment.update(extra)
    return environment


def port_open(port, host='127.0.0.1'):
    with socket.socket() as probe:
        probe.settimeout(1)
        return probe.connect_ex((host, port)) == 0


class Browser:
    def __init__(self, run_id, slot, request, gateway, credential):
        self.run_id, self.slot = run_id, slot
        self.dir = run_dir(run_id)
        self.ports = ports(slot)
        self.token, self.handover_port = request['token'], request['handover_port']
        self.gateway, self.credential = gateway, credential
        self.children = {}
        self.proxy_server = None
        self.proxy_port = None

    def status(self, state, error=None):
        write_json(os.path.join(self.dir, 'status.json'), {
            'state': state, 'error': error, 'display': self.ports['display'], 'slot': self.slot,
            'cdp_port': self.ports['cdp'], 'vnc_port': self.ports['vnc'], 'handover_port': self.handover_port})

    def spawn(self, name, argv, env, **options):
        self.children[name] = subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                               stderr=subprocess.DEVNULL, **options)
        return self.children[name]

    async def wait_for(self, check, what, seconds=30):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            for name, child in self.children.items():
                if child.poll() is not None:
                    raise RuntimeError('%s exited while waiting for %s' % (name, what))
            if await asyncio.get_running_loop().run_in_executor(BLOCKING, check):
                return
            await asyncio.sleep(.25)
        raise RuntimeError('timed out waiting for %s' % what)

    def cdp_ready(self):
        try:
            with tabs.open_local('http://127.0.0.1:%d/json/version' % self.ports['cdp'], 2):
                return True
        except OSError:
            return False

    def ensure_websockify(self):
        """The Pod's single websockify: any Run's supervisor restarts it if it is gone."""
        if port_open(self.handover_port):
            return
        os.makedirs(tokens.TOKEN_DIR, mode=0o700, exist_ok=True)
        previous = self.children.get('websockify')
        if previous is not None:
            previous.poll()
        self.spawn('websockify', ['websockify', '--web', NOVNC_WEB, '--token-plugin', 'TokenFile',
                                  '--token-source', tokens.TOKEN_DIR, '0.0.0.0:%d' % self.handover_port],
                   clean_environment())

    async def start(self, storage_state):
        os.makedirs(os.path.join(self.dir, 'home'), mode=0o700, exist_ok=True)
        os.makedirs(os.path.join(self.dir, 'out'), mode=0o700, exist_ok=True)
        os.makedirs('/tmp/.X11-unix', mode=0o1777, exist_ok=True)
        self.proxy_server = await forward_proxy.start(self.gateway, self.credential)
        self.proxy_port = self.proxy_server.sockets[0].getsockname()[1]
        display = self.ports['display']
        env = clean_environment(DISPLAY=display, HOME=os.path.join(self.dir, 'home'))
        self.spawn('xvfb', ['Xvfb', display, '-screen', '0', VIEWPORT + 'x24', '-nolisten', 'tcp'], env)
        await self.wait_for(lambda: os.path.exists('/tmp/.X11-unix/X%d' % (100 + self.slot)), 'the display', 15)
        self.spawn('chromium', [
            chromium_binary(), '--no-sandbox', '--no-first-run', '--no-default-browser-check',
            '--disable-gpu', '--disable-breakpad', '--disable-component-update', '--disable-sync',
            '--password-store=basic', '--noerrdialogs', '--disable-background-networking',
            '--disable-domain-reliability', '--disable-default-apps',
            # Few processes and threads: the guest process limit is 128 (ADR 0163 / D10).
            '--renderer-process-limit=2', '--disable-features=IsolateOrigins,site-per-process,Translate,MediaRouter,OptimizationHints',
            '--remote-debugging-address=127.0.0.1', '--remote-debugging-port=%d' % self.ports['cdp'],
            '--user-data-dir=' + os.path.join(self.dir, 'profile'),
            '--proxy-server=http://127.0.0.1:%d' % self.proxy_port,
            '--window-size=%s' % VIEWPORT.replace('x', ','), '--window-position=0,0', 'about:blank'], env)
        await self.wait_for(self.cdp_ready, 'Chromium', 45)
        if storage_state:
            await self.import_state(storage_state)
        self.spawn('x11vnc', ['x11vnc', '-display', display, '-rfbport', str(self.ports['vnc']), '-localhost',
                              '-nopw', '-forever', '-shared', '-noxdamage', '-noipv6', '-quiet'], env)
        await self.wait_for(lambda: port_open(self.ports['vnc']), 'x11vnc', 15)
        tokens.write_token(self.run_id, self.token, self.ports['vnc'])
        self.ensure_websockify()
        await self.wait_for(lambda: port_open(self.handover_port), 'websockify', 15)
        await self.start_mcp()

    async def import_state(self, storage_state):
        process = await asyncio.create_subprocess_exec(
            'node', STATE_SCRIPT, 'import', str(self.ports['cdp']), stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL, env=clean_environment())
        await asyncio.wait_for(process.communicate(json.dumps(storage_state).encode()), 120)
        if process.returncode != 0:
            raise RuntimeError('could not load the saved sign-in into the browser')

    async def start_mcp(self):
        socket_path = mcp_socket(self.run_id)
        try:
            os.unlink(socket_path)
        except FileNotFoundError:
            pass
        command = ['node', PLAYWRIGHT_MCP, '--cdp-endpoint', 'http://127.0.0.1:%d' % self.ports['cdp'],
                   '--output-dir', os.path.join(self.dir, 'out')]
        # `.` is the working directory (/scratch), so serve creates nothing in the Scratch Space.
        config = {'install': '', 'command': command, 'env': {}, 'plugin_data': '.'}
        self.spawn('mcp', mcp_bridge.command() + ['serve', socket_path,
                                    json.dumps(config, separators=(',', ':'))], clean_environment())
        await self.wait_for(lambda: os.path.exists(socket_path), 'the Playwright MCP socket', 30)
        await asyncio.get_running_loop().run_in_executor(BLOCKING, self.initialize_mcp, socket_path)

    @staticmethod
    def initialize_mcp(socket_path):
        module = mcp_bridge.load_mcp_session()
        # bind publishes the socket before listen. Retry only the readiness
        # check, since initialize may have taken effect even if its reply is lost.
        deadline = time.monotonic() + 3
        while True:
            try:
                if module.ping(socket_path):
                    break
            except (FileNotFoundError, ConnectionRefusedError):
                pass
            if time.monotonic() >= deadline:
                raise RuntimeError('MCP bridge did not become ready')
            time.sleep(.02)
        module.call(socket_path, {'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {
            'protocolVersion': '2025-06-18', 'capabilities': {},
            'clientInfo': {'name': 'aidash-agent-browser', 'version': '1'}}}, 60)
        module.call(socket_path, {'jsonrpc': '2.0', 'method': 'notifications/initialized'}, 10)

    def dead_child(self):
        return next((name for name in ('xvfb', 'chromium', 'x11vnc', 'mcp')
                     if name in self.children and self.children[name].poll() is not None), None)

    def stop(self):
        # The Pod's websockify may be this supervisor's child: the Run's command supervisor reaps
        # every descendant anyway, so it ends here and another Run's supervisor restarts it on its
        # next tick; open handover screens reconnect (`reconnect=1` in their noVNC URL).
        tokens.remove_token(self.run_id)
        for name in ('mcp', 'x11vnc', 'chromium', 'xvfb', 'websockify'):
            child = self.children.get(name)
            if child is not None and child.poll() is None:
                child.terminate()
        deadline = time.monotonic() + 5
        for child in self.children.values():
            try:
                child.wait(max(0.1, deadline - time.monotonic()))
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
        try:
            os.unlink(mcp_socket(self.run_id))
        except FileNotFoundError:
            pass
        release_slot(self.slot)
        shutil.rmtree(self.dir, ignore_errors=True)


async def wait_for_request(path, seconds=120):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            with open(path, encoding='utf-8') as file:
                request = json.load(file)
            os.unlink(path)
            return request
        except FileNotFoundError:
            await asyncio.sleep(.2)
    raise RuntimeError('the Runner did not send the browser request')


def validate_request(request):
    if (not isinstance(request, dict) or not isinstance(request.get('token'), str)
            or not tokens.TOKEN_PATTERN.fullmatch(request['token'])
            or type(request.get('handover_port')) is not int or not 1024 <= request['handover_port'] <= 65535):
        raise ValueError('invalid browser request')
    state = request.get('storage_state')
    if state is not None and (not isinstance(state, dict) or not isinstance(state.get('cookies', []), list)
                              or not isinstance(state.get('origins', []), list)):
        raise ValueError('invalid storage state')
    return request


async def main(run_id):
    os.makedirs(ROOT, mode=0o700, exist_ok=True)
    directory = run_dir(run_id)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    os.chmod(directory, 0o700)
    stopping = asyncio.Event()
    loop = asyncio.get_running_loop()
    for number in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(number, stopping.set)
    slot = allocate_slot()
    browser = None
    failure = None
    try:
        request = validate_request(await wait_for_request(os.path.join(directory, 'request.json')))
        gateway, credential = gateway_from_environment()
        browser = Browser(run_id, slot, request, gateway, credential)
        browser.status('starting')
        await browser.start(request.get('storage_state'))
        request = None
        browser.status('ready')
        while not stopping.is_set():
            dead = browser.dead_child()
            if dead:
                failure = dead + ' exited'
                return 1
            await loop.run_in_executor(BLOCKING, browser.ensure_websockify)
            try:
                await asyncio.wait_for(stopping.wait(), 2)
            except asyncio.TimeoutError:
                pass
        return 0
    except Exception as error:  # the reason is a short message; no state or credential is in it
        failure = str(error)[:200]
        print('browser start failed: %s' % failure, file=sys.stderr)
        return 1
    finally:
        if browser is not None:
            browser.stop()
        else:
            release_slot(slot)
        if failure is not None:
            # The Runner reads the reason once and then runs `cleanup`.
            os.makedirs(directory, mode=0o700, exist_ok=True)
            write_json(os.path.join(directory, 'status.json'), {'state': 'failed', 'error': failure})


if __name__ == '__main__':
    if len(sys.argv) != 2:
        raise SystemExit('usage: session.py <run_id>')
    raise SystemExit(asyncio.run(main(sys.argv[1])))
