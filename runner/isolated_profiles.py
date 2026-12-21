"""ADR 0237. Profile admission and projection over the durable Pod journal.

POST the same manifest with consecutive base64 chunks (including one empty
chunk for empty input). The final chunk commits the verified input. Repeating
the query with no chunk polls its receipt without re-executing the cell.
"""
import base64
import hashlib
import json
import re
import time
import uuid
from urllib.parse import parse_qs, urlsplit

from runner_journal import SIDECAR, Rejected, identity, save

JOURNAL = 'journal_eval'
DOCUMENT = 'document'
SESSIONS = '/v2/journal-eval/sessions'
JOBS = '/v2/document-jobs'
SANDBOX_TOOLS = '/opt/aidash/aidash-sandbox-tools'


def require(condition, message='invalid isolated profile request'):
    if not condition:
        raise Rejected(400, message)


def fields(body, *names):
    require(isinstance(body, dict) and set(body) == set(names))


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(',', ':'),
                                     allow_nan=False).encode()).hexdigest()


def positive(value):
    return type(value) is int and 0 < value <= 0xffffffff


def document_command(operation):
    """Only image programs and positional arguments. No command text."""
    require(isinstance(operation, dict))
    kind = operation.get('kind')
    python = ['/usr/local/bin/python', '-I']
    if kind == 'extract':
        fields(operation, 'kind', 'mode')
        mode = operation['mode']
        require(mode in ('count', 'all') or positive(mode))
        args = [] if mode == 'all' else ['--count' if mode == 'count' else str(mode)]
        return python + ['/opt/aidash/extract.py', *args], ['extracted.txt', 'outline.json']
    if kind in ('render', 'render_office'):
        fields(operation, 'kind', 'page', 'options', *(['format'] if kind == 'render_office' else []))
        require(positive(operation['page']) and isinstance(operation['options'], dict))
        page = str(operation['page'])
        options = json.dumps(operation['options'], allow_nan=False)
        require(len(options) <= 8192)
        if kind == 'render':
            encoded = base64.urlsafe_b64encode(options.encode()).decode().rstrip('=')
            return [SANDBOX_TOOLS, 'render', page, encoded], ['page.png']
        fmt = operation['format']
        require(fmt in ('docx', 'xlsx', 'pptx'))
        return ['/usr/bin/python3', '-I', '/opt/aidash/render_office.py', '/references/original',
                '/work/document.pdf', fmt, page, options], ['document.pdf']
    require(kind == 'documents')
    fields(operation, 'kind', 'action', 'output')
    action, output = operation['action'], operation['output']
    require(action in ('read', 'create') and isinstance(output, str)
            and re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]{0,63}', output))
    require(output.endswith('.txt' if action == 'read' else ('.docx', '.xlsx', '.pptx', '.pdf')))
    return python + ['/opt/aidash/documents.py', action, '/references/original', output], [output]


def worker_command(record):
    profile = record['profile']
    require(profile in (DOCUMENT, JOURNAL))
    argv = ['python', '-I', '/opt/aidash/isolated_worker.py', profile]
    if profile == DOCUMENT:
        argv.extend(document_command(record['document'])[0])
    return argv


def configure_pod(manifest, record):
    profile = record['profile']
    # Both selectors are required by aidash-journal-deny. The journal
    # label also excludes these Pods from preview and gateway allow rules.
    manifest['metadata']['labels'].update({'aidash-journal': 'true', 'aidash-profile': profile})
    worker, collector = manifest['spec']['containers']
    if profile == DOCUMENT:
        for env in collector['env']:
            if env['name'] == 'AIDASH_OUTPUT_BYTES':
                env['value'] = str(record['output_bytes'])
    else:
        for mount in worker['volumeMounts']:
            mount['readOnly'] = True
    return manifest


def verify_frozen(runner, record, proof, result):
    if (proof.get('writer_frozen') is not True or proof.get('pod_uid') != record['pod_uid']
            or proof.get('container_id') != record['container_id']):
        raise RuntimeError('Journal writer freeze unconfirmed')
    verified = runner.guard(record, 'cell_status', operation_id=record['operation_id'])
    if (verified.get('digest') != record['digest'] or verified != result
            or verified.get('status') not in ('completed', 'failed')
            or len(base64.b64decode(verified['stdout'], validate=True)) > runner.config['output_bytes']):
        raise RuntimeError('Journal result verification failed')


def result_digest(record):
    return digest({key: record.get(key) for key in (
        'operation_id', 'digest', 'status', 'stdout', 'error', 'files', 'truncated',
        'writer_frozen', 'termination_confirmed')})


def receipt(record):
    journal = record['profile'] == JOURNAL
    frozen = record.get('writer_frozen') is True
    stopped = record.get('termination_confirmed') is True
    reply = dict(profile=record['profile'], operation_id=record['operation_id'],
                 status=record['status'], writer_frozen=frozen, termination_confirmed=stopped,
                 acknowledged=record.get('acknowledged', False), error=None)
    if record.get('result_digest') and not reply['acknowledged']:
        if result_digest(record) != record['result_digest']:
            raise Rejected(409, 'isolated result changed')
        reply['result_digest'] = record['result_digest']
        # A frozen Journal writer or any confirmed stop cannot change the
        # result further, so a stopped evaluation still reports its diagnostic
        # and partial output. Only a frozen live kernel's result is accepted.
        if stopped or (journal and frozen):
            reply.update(stdout=record['stdout'], truncated=record['truncated'],
                         error=record.get('error'), files=record['files'])
    return reply


def binding_path(runner, sid):
    return runner.root / ('journal-' + identity(sid) + '.binding')


def session(runner, sid, body, stop):
    # Decide under the Runner lock: a query and a stop of one session must not
    # interleave between the closed check and admission.
    with runner.lock:
        path = binding_path(runner, sid)
        if not path.exists():
            raise Rejected(404, 'unknown Journal session')
        binding = json.loads(path.read_bytes())
        if (body['run_id'] != binding['run_id'] or body['instance'] != runner.instance
                or binding['instance'] != runner.instance):
            raise Rejected(409, 'Journal session identity changed')
        if binding.get('closed') and not stop:
            raise Rejected(409, 'Journal session invalidated')
        if not stop:
            return submit(runner, body, sid)
        fields(body, 'run_id', 'instance')
        # Persist the stop intent first. A closed binding admits no further
        # query, so the session cannot gain a writer once the lock is released.
        save(path, dict(binding, closed=True))
        area = runner.root / ('area-' + binding['run_id'] + '.json')
        if area.exists():
            last = runner.get(json.loads(area.read_bytes())['operation_id'])
            if last.get('session_id') == sid:
                if last['status'] == 'awaiting_files':
                    runner.cancel(last['operation_id'])
                    runner.drop_inputs(last['operation_id'])
                elif last['operation_id'] in runner.active or not (
                        last.get('writer_frozen') or last.get('termination_confirmed')):
                    runner.cancel(last['operation_id'])
                    return {'termination_confirmed': False}
    # The node-guard terminate RPC may take tens of seconds. Run it without the
    # Runner lock so activity, unrelated stops and other journal updates
    # continue. An unconfirmed stop raises, and the caller retries it.
    stopped = runner.stop_session(sid, body['instance'])
    # A discarded cell will never be adopted by the caller. Release its
    # payload only after stop proof, including on a retried stop.
    if stopped.get('termination_confirmed') and area.exists():
        with runner.lock:
            last = runner.get(json.loads(area.read_bytes())['operation_id'])
        if last.get('session_id') == sid and not last.get('acknowledged'):
            runner.acknowledge(last['operation_id'], last['digest'], runner.output_digest(last))
    return stopped


def submit(runner, body, sid=None):
    body = body.copy()
    chunk = body.pop('chunk', None)
    common = ('profile', 'operation_id', 'usage_tenant', 'seconds', 'input')
    require(isinstance(body['operation_id'], str))
    op = identity(body['operation_id'])
    require(positive(body['seconds']))
    source = body['input']
    fields(source, 'path', 'size', 'digest')
    require(type(source['size']) is int and source['size'] >= 0 and isinstance(source['digest'], str)
            and re.fullmatch('[0-9a-f]{64}', source['digest']))
    request = dict(operation_id=op, usage_tenant=body['usage_tenant'], seconds=body['seconds'],
                   digest=digest(body))
    metadata = dict(profile=body['profile'])
    if sid:
        fields(body, *common, 'run_id', 'instance', 'epoch', 'code')
        require(body['profile'] == JOURNAL and source['path'] == 'journal.jsonl'
                and positive(body['epoch']) and body['seconds'] <= 600)
        request.update(area_id=body['run_id'], epoch=body['epoch'], kind='journal',
                       runner_instance=body['instance'], session_id=sid, code=body['code'])
    else:
        once = ('release_on_ack',) if 'release_on_ack' in body else ()
        fields(body, *common, 'operation', 'output_bytes', 'disk_bytes', *once)
        require(body['profile'] == DOCUMENT and source['path'] == 'original'
                and body.get('release_on_ack', True) is True)
        output, disk = body['output_bytes'], body['disk_bytes']
        # The original is staged on node disk (checked by `accept`), not in the
        # memory-backed working quota, so its size is not capped by `disk`.
        require(positive(output) and positive(disk) and output <= runner.config['output_bytes']
                and disk <= runner.config['working_bytes'])
        _, outputs = document_command(body['operation'])
        metadata.update(document=body['operation'], output_bytes=output, disk_bytes=disk)
        request.update(area_id=op, epoch=1, kind=DOCUMENT, code='', outputs=outputs)
        if once:
            # A one-shot job's record and files go once its result is acknowledged.
            request['release_on_ack'] = True
    request['files'] = [dict(source, file_id=op, scope='journal' if sid else 'references')]
    if chunk is not None:
        fields(chunk, 'data', 'offset')
        data = base64.b64decode(chunk['data'], validate=True)
        offset = chunk['offset']
        require(type(offset) is int and 0 <= offset <= source['size'] and len(data) <= 4194304
                and offset + len(data) <= source['size'])
    if runner.path(op).exists():
        record = runner.get(op)
        if record.get('refused_intent') is not None:
            # Cancelled before it arrived: answer the refusal, never start.
            if sid or record['refused_intent'] != intent_digest(body):
                raise Rejected(409, 'isolated operation conflict')
            return receipt(record)
        if (record.get('profile') != body['profile'] or record.get('session_id') != sid
                or record['digest'] != request['digest']):
            raise Rejected(409, 'isolated operation conflict')
    else:
        if not runner.config.get('node_guard'):
            raise Rejected(503, 'node guard required')
        require(chunk is not None and offset == 0, 'initial chunk required')
        runner.accept(request, isolated=metadata)
        record = runner.get(op)
    if chunk is not None and record['status'] == 'awaiting_files':
        if not runner.proven:
            raise Rejected(503, 'isolation unavailable')
        runner.input_chunk(op, op, offset, data)
        if offset + len(data) == source['size']:
            try:
                runner.commit_inputs(op)
            except Rejected as error:
                if error.code == 409:
                    # A conflicting manifest cannot be completed. Settle
                    # the never-dispatched admission so it cannot pin activity.
                    runner.cancel(op)
                    runner.drop_inputs(op)
                raise
            record = runner.get(op)
    return receipt(record)


def intent_digest(job):
    """The immutable document intent. The chunk is transport framing and the
    transport supplies the billing tenant on each send."""
    return digest({key: value for key, value in job.items() if key not in ('chunk', 'usage_tenant')})


def refuse_document(runner, op, body):
    """Settle the cancellation of a document job the Runner never received.

    The server commits the intent before sending it, so a lost or delayed
    submission may still arrive. Under the Runner lock, record a cancelled
    outcome bound to the exact intent, so that submission is answered with
    this outcome and never starts. Another Runner instance has another
    journal, whose silence proves nothing, so its cancellation stays absent.
    Called with the Runner lock held and the operation absent."""
    fields(body, 'instance', 'job')
    job = body['job']
    require(isinstance(job, dict) and job.get('profile') == DOCUMENT and job.get('operation_id') == op)
    if body['instance'] != runner.instance:
        raise Rejected(404, 'operation unavailable')
    refused = intent_digest(job)
    record = dict(operation_id=op, profile=DOCUMENT, digest=refused, refused_intent=refused,
                  wire_digest=None, status='cancelled', request={}, created_at=time.time(),
                  cancel_requested=True, termination_confirmed=True, writer_frozen=False,
                  stdout='', truncated=False, files=[], error=None, executed=False, sidecar=SIDECAR)
    record['result_digest'] = result_digest(record)
    save(runner.path(op), record)
    runner.aggregate.track(op, record)
    return receipt(record)


DRAIN_FIRST = 'Drain work from before the isolated-profile cutover on the previous Runner first'


def dispatch(handler, path):
    runner = handler.server.runner
    # A pre-cutover session or job binds the same names but an old Pod sidecar.
    # Until the previous Runner drains it, every route here could stop, harvest
    # or acknowledge it through the wrong protocol (ADR 0237).
    if runner.cutover_pending:
        raise Rejected(503, DRAIN_FIRST)
    post = handler.command == 'POST'
    if post:
        size = int(handler.headers.get('Content-Length', '0'))
        if not 0 < size <= 6 << 20:
            raise Rejected(413, 'isolated request limit')
        body = json.loads(handler.rfile.read(size))
        require(isinstance(body, dict))
    # Hold the Runner lock only for journal decisions, never across node-guard
    # or Kubernetes I/O: `/v1/activity`, stops and other operations' updates
    # take the same lock (the legacy routes made the same split).
    if post and path == SESSIONS:
        fields(body, 'profile', 'run_id')
        require(body['profile'] == JOURNAL and isinstance(body['run_id'], str))
        if not runner.proven or not runner.config.get('node_guard'):
            raise Rejected(503, 'Journal isolation unavailable')
        sid = str(uuid.uuid4())
        binding = dict(session_id=sid, run_id=identity(body['run_id']), instance=runner.instance)
        save(binding_path(runner, sid), binding)
        return binding
    match = re.fullmatch(SESSIONS + r'/([0-9a-f-]+)/(query|stop)', path)
    if post and match:
        return session(runner, match[1], body, match[2] == 'stop')
    match = re.fullmatch(SESSIONS + r'/([0-9a-f-]+)(/ack)?', path)
    if match and binding_path(runner, match[1]).exists():
        sid = match[1]
        if handler.command == 'GET' and not match[2]:
            # Reads the Pod and asks the node guard.
            return runner.session(sid)
        if post and match[2]:
            fields(body, 'operation_id', 'result_digest')
            op = identity(body['operation_id'])
            with runner.lock:
                record = runner.get(op)
                if (record.get('profile') != JOURNAL or record.get('session_id') != sid
                        or not record.get('writer_frozen') or not record.get('result_digest')
                        or body['result_digest'] != record['result_digest']):
                    raise Rejected(409, 'Journal receipt mismatch')
                receipt(record)
            runner.acknowledge(op, record['digest'])
            return {'acknowledged': True}
    if handler.command == 'GET' and path == JOBS + '/limits':
        return dict(output_bytes=min(runner.config['output_bytes'], 0xffffffff),
                    disk_bytes=min(runner.config['working_bytes'], 0xffffffff))
    if post and path == JOBS:
        with runner.lock:
            return submit(runner, body)
    match = re.fullmatch(JOBS + r'/([0-9a-f-]+)(/ack|/cancel|/files/([^/]+))?', path)
    if match:
        op = identity(match[1])
        with runner.lock:
            if post and match[2] == '/cancel' and body and not runner.path(op).exists():
                return refuse_document(runner, op, body)
            record = runner.get(op)
            if record.get('profile') != DOCUMENT:
                # A drained pre-cutover operation answers like one never
                # received, so the server settles its Reference row; anything
                # else under this ID is not a Document job.
                raise Rejected(404, 'operation unavailable' if runner.drained_legacy(record)
                               else 'unknown document job')
            if post and match[2] == '/cancel':
                # A received job follows its own record; the intent body only
                # matters when the operation is absent. An upload the caller
                # abandoned settles here: it never ran, so its staged input
                # goes and activity becomes idle. A running job is stopped by
                # its reconciler.
                fields(body, *(('instance', 'job') if body else ()))
                waiting = record['status'] == 'awaiting_files'
                runner.cancel(op)
                if waiting:
                    runner.drop_inputs(op)
                return receipt(runner.get(op))
            result = receipt(record)
        if handler.command == 'GET' and not match[2]:
            return result
        if not result['termination_confirmed'] or not record.get('result_digest'):
            raise Rejected(409, 'document termination unconfirmed')
        if post and match[2] == '/ack':
            fields(body, 'result_digest')
            if body['result_digest'] != record['result_digest']:
                raise Rejected(409, 'document receipt mismatch')
            # The first acknowledgement clears the saved output, so a retry
            # proves the output it acknowledged, not what is left now.
            proof = (record.get('acknowledged_output_digest') if record.get('acknowledged')
                     else runner.output_digest(record))
            # `acknowledge` takes the lock itself and releases it around harvest I/O.
            runner.acknowledge(op, record['digest'], proof)
            return {'acknowledged': True}
        if handler.command == 'GET' and match[3]:
            for file in result.get('files', []):
                if file['path'] == match[3]:
                    offset = parse_qs(urlsplit(handler.path).query).get('offset', ['0'])[0]
                    return runner.output_chunk(op, file['object_id'], int(offset))
    raise Rejected(404, 'unknown isolated route')


def confirm_stop(runner, record):
    if runner.guard(record, 'terminate').get('termination_confirmed') is not True:
        raise RuntimeError('document writer termination unconfirmed')


def lost_writer_stopped(runner, record):
    # Kubernetes object disappearance is insufficient evidence. Retry
    # supervision with the durable identity while the node is unreachable.
    if not record.get('profile') or not record.get('executed'):
        return True
    try:
        return runner.guard(record, 'terminate').get('termination_confirmed') is True
    except Exception:
        return False
