"""Runner logging: stdlib `logging`, logfmt request lines and W3C `traceparent` correlation."""

import contextvars
import logging
import os
import re
import sys

ROOT = 'aidash.runner'
MAX_VALUE = 256
TRACEPARENT = re.compile(r'00-([0-9a-f]{32})-([0-9a-f]{16})-[0-9a-f]{2}')
REQUEST_KEYS = ('method', 'path', 'status', 'ms', 'task', 'pod', 'pod_generation', 'task_generation',
                'code', 'trace_id')

# Successful calls on these routes are polling or bulk transfer: DEBUG, not INFO.
QUIET_ROUTES = frozenset((
    '/v1/health', '/v2/health', '/v3/health', '/v3/task-pods/leases', '/v3/task-pods/leases/confirm',
    '/v2/pods/health', '/v2/viewers/heartbeat', '/v2/capacity-metrics', '/v2/storage-capacity',
))
# Read-only POST endpoints (under /v2/ after the /v3/tasks/<id> prefix is removed) and chunk transfers.
QUIET_TASK_ROUTES = frozenset((
    '/v2/files/read', '/v2/files/search', '/v2/files/manifest', '/v2/files/usage', '/v2/files/clear-status',
    '/v2/background/list', '/v2/background/log', '/v2/commands/result', '/v2/changes',
    '/v2/browser/state', '/v2/browser/address', '/v2/layer/read', '/v2/base/has',
    '/v2/base/chunk', '/v2/layer/prune-chunk', '/v2/viewers/heartbeat',
))

_trace_id = contextvars.ContextVar('aidash_runner_trace_id', default=None)


def parse_traceparent(value):
    """Return the 32-hex trace id of a valid W3C traceparent, else None. Never raises."""
    if not isinstance(value, str):
        return None
    match = TRACEPARENT.fullmatch(value.strip().lower())
    if not match or set(match[1]) == {'0'} or set(match[2]) == {'0'}:
        return None
    return match[1]


def set_trace_id(trace_id):
    return _trace_id.set(trace_id)


def reset_trace_id(token):
    _trace_id.reset(token)


def current_trace_id():
    return _trace_id.get()


def logfmt_value(value):
    """Render one logfmt-safe value: single line, capped, quoted when it holds space, `"` or `=`."""
    text = str(value).replace('\r', ' ').replace('\n', ' ')
    if len(text) > MAX_VALUE:
        text = text[:MAX_VALUE]
    if text == '' or any(c in text for c in ' "=\t\\'):
        return '"' + text.replace('\\', '\\\\').replace('"', '\\"') + '"'
    return text


def logfmt(**pairs):
    """`key=value` pairs in insertion order; keys whose value is None are omitted."""
    return ' '.join(f'{key}={logfmt_value(value)}' for key, value in pairs.items() if value is not None)


def request_level(method, path, status, task_route=None):
    """INFO for refusals and mutating calls; DEBUG for reads and high-frequency polling."""
    if status >= 400:
        return logging.INFO
    if method in ('GET', 'HEAD') or path in QUIET_ROUTES or task_route in QUIET_TASK_ROUTES:
        return logging.DEBUG
    return logging.INFO


def request_line(method, path, status, ms, context=None, code=None, trace_id=None):
    context = context or {}
    return 'runner_request ' + logfmt(
        method=method, path=path, status=status, ms=ms, task=context.get('task'), pod=context.get('pod'),
        pod_generation=context.get('pod_generation'), task_generation=context.get('task_generation'),
        code=code, trace_id=trace_id)


def request_context(path, body=None):
    """Task, Pod and generations from the `placement` fence of a request body, falling back to the URL."""
    context = {}
    route = re.fullmatch(r'/v3/tasks/([0-9a-f-]{36})/.*', path or '')
    if route:
        context['task'] = route[1]
    if isinstance(body, dict):
        fence = body.get('placement')
        if not isinstance(fence, dict):
            fence = {'pod_id': body.get('pod_id'), 'pod_generation': body.get('generation')}
        for key, source in (('task', 'task_id'), ('pod', 'pod_id'), ('pod_generation', 'pod_generation'),
                            ('task_generation', 'task_generation')):
            if fence.get(source) is not None:
                context[key] = fence[source]
    return context


class _Formatter(logging.Formatter):
    def format(self, record):
        line = super().format(record)
        trace_id = current_trace_id()
        if trace_id and 'trace_id=' not in line:
            line += ' trace_id=' + trace_id
        return line


def configure(stream=None):
    """Attach one stderr handler to the Runner logger. Level comes from AIDASH_RUNNER_LOG_LEVEL."""
    root = logging.getLogger(ROOT)
    name = os.environ.get('AIDASH_RUNNER_LOG_LEVEL', 'INFO').strip().upper()
    level = logging.getLevelName(name)
    root.setLevel(level if isinstance(level, int) else logging.INFO)
    if not any(getattr(h, '_aidash_runner', False) for h in root.handlers):
        handler = logging.StreamHandler(stream or sys.stderr)
        handler._aidash_runner = True
        handler.setFormatter(_Formatter('%(asctime)s %(levelname)s %(name)s: %(message)s'))
        root.addHandler(handler)
        root.propagate = False
    return root


def get_logger(name=None):
    return logging.getLogger(ROOT + ('.' + name if name else ''))
