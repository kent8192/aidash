# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Read-only Environment observation; publish one fail-closed snapshot.

The observer and edge contract is documented in "Activity observation contract"
in enterprise/infra/gcp/helm/environment/README.md.
"""
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import socket
import ssl
import sys
import time
import urllib.error
import urllib.request

# The minute CronJob and the controller's on-demand Job may publish together.
PUBLISH_ATTEMPTS = 3
# The observer's output is a fixed-size summary of a few hundred bytes. Anything
# larger is not that contract, whatever it contains, so it is never trusted.
MAX_OBSERVATION_BYTES = 64 * 1024


def digest(transfers):
    # Only a previous snapshot written before the observer summarized receipts
    # carries a receipt list.
    return hashlib.sha256('\n'.join(sorted(transfers)).encode()).hexdigest()


def read_observation(path):
    data = path.read_bytes()
    if len(data) > MAX_OBSERVATION_BYTES:
        raise ValueError('oversized database observation')
    return json.loads(data)


def receipt_summary(database):
    """The observer's fixed-size receipt summary; anything else is unavailable."""
    count, seen = database.get('completed_transfers_count'), database.get('completed_transfers_digest')
    # The summary replaces the receipt list; an observer that still sends one is
    # not the bounded contract and its list must never reach the ConfigMap.
    valid = type(count) is int and count >= 0 and isinstance(seen, str) and re.fullmatch(r'[0-9a-f]{64}', seen)
    if 'completed_transfers' in database or not valid:
        raise ValueError('invalid receipt summary')
    return count, seen


def combine(database, edge, runner, previous, now):
    if database['protocol'] != 'aidash-infra-activity/1' or runner['protocol'] != 'aidash-runner-activity/1':
        raise ValueError('unknown activity protocol')
    counts = dict(database['counts'], **runner['counts'], http_requests=edge['inflight'])
    if any(type(value) is not int or value < 0 for value in counts.values()):
        raise ValueError('invalid activity counts')
    gap = not 0 <= now - previous.get('observed_at', 0) <= 120
    # Periodic DB bookkeeping does not renew idle; sealing rechecks it later.
    active = any(value for key, value in counts.items() if key != 'database_work')
    last = max(previous.get('last_active', now), edge['last_active'],
               database.get('last_work_completed', 0), runner.get('last_work_completed', 0))
    # Receipts are durable and only accumulate, while a ConfigMap is capped near
    # 1 MiB. The observer sends a fixed-size count and digest and this persists
    # the same pair, never the set. Any change renews idle, so the post-transfer
    # interval is never shortened. A previous snapshot without a digest is
    # compared as its legacy list, or as no transfers when it has neither.
    count, seen = receipt_summary(database)
    before = previous.get('completed_transfers_digest') or digest(previous.get('completed_transfers', []))
    # The pair is the renewal key: a changed count alone also renews.
    before_count = previous.get('completed_transfers_count', len(previous.get('completed_transfers', [])))
    if active or gap or previous.get('busy', True) or seen != before or count != before_count:
        last = now
    return dict(database, counts=counts, busy=active or gap, observation_gap=gap,
                observed_at=now, last_active=last, edge_closed=edge['closed'],
                completed_transfers_digest=seen, completed_transfers_count=count)


def request(url, token=None, *, data=None, method=None, context=None):
    headers = {'Content-Type': 'application/merge-patch+json'}
    if token:
        headers['Authorization'] = 'Bearer ' + token
    with urllib.request.urlopen(urllib.request.Request(url, data=data, headers=headers,
                                                      method=method), context=context, timeout=15) as response:
        return json.load(response)


def unavailable():
    # Unavailable observations never authorize a stop and never emit secrets.
    now = time.time()
    return {'protocol': 'aidash-infra-activity/1', 'busy': True, 'observed_at': now, 'last_active': now,
            'observation_gap': True, 'error': 'activity unavailable'}


def configmap():
    account = Path('/var/run/secrets/kubernetes.io/serviceaccount')
    token = (account / 'token').read_text().strip()
    namespace = (account / 'namespace').read_text().strip()
    api = f'https://{os.environ["KUBERNETES_SERVICE_HOST"]}:{os.environ["KUBERNETES_SERVICE_PORT"]}'
    url = f'{api}/api/v1/namespaces/{namespace}/configmaps/{os.environ["ACTIVITY_CONFIGMAP"]}'
    context = ssl.create_default_context(cafile=str(account / 'ca.crt'))
    return url, token, context


MATERIAL = Path('/run/aidash/workload')


def runner_activity():
    name = 'runner.' + os.environ['WORKLOAD_CELL'] + '.workload.aidash.internal'
    context = ssl.create_default_context(cafile=str(MATERIAL / 'ca.pem'))
    context.load_cert_chain(MATERIAL / 'tls.crt', MATERIAL / 'tls.key')
    with socket.create_connection((os.environ['RUNNER_SERVICE'], 8949), timeout=10) as stream:
        with context.wrap_socket(stream, server_hostname=name) as tls:
            client = http.client.HTTPSConnection(name, context=context, timeout=10)
            client.sock = tls
            client.request('GET', '/v1/activity')
            response = client.getresponse()
            if response.status != 200:
                raise ValueError('Runner activity unavailable')
            return json.loads(response.read(MAX_OBSERVATION_BYTES + 1))


def await_release(job, expiry):
    if not job:
        raise ValueError('missing observation Job name')
    if re.fullmatch(r'seal-[0-9a-f]{32}', job):
        url, token, context = configmap()
        deadline = time.monotonic() + 480  # 300-second drain and 180 seconds for release.
        request(url, token, method='PATCH', context=context,
                data=json.dumps({'data': {'prepared.' + job: 'true'}}).encode())
        while time.monotonic() < deadline:
            data = request(url, token, context=context).get('data', {})
            if data.get('released.' + job) == 'true' and time.monotonic() < deadline:
                break
            time.sleep(2)
        else:
            return False
    return expiry - time.time() >= 300


def prepare():
    # The image installs this module alongside the Runner. Isolated mode excludes
    # the current working directory and user site packages.
    sys.path.insert(0, '/opt/aidash')
    import workload_enrol
    try:
        config = {'host': os.environ['ISSUER_SERVICE'],
                  'identity': {'workload': 'activity', 'cell': os.environ['WORKLOAD_CELL']}}
        expiry = workload_enrol.enrol(config, MATERIAL, Path('/run/aidash/enrolment/token').read_text().strip(),
                                      Path('/run/aidash/trust/ca.pem').read_bytes(), workload_enrol.new_request(MATERIAL))
        if await_release(os.environ['OBSERVATION_JOB'], expiry):
            workload_enrol.publish(MATERIAL / 'observe', b'released')
    except Exception as error:
        # A failed init still lets the collector publish the existing busy result.
        print('activity preparation unavailable:', type(error).__name__, file=sys.stderr)


def main():
    url, token, context = configmap()
    previous = request(url, token, context=context)
    try:
        if not (MATERIAL / 'observe').is_file():
            raise ValueError('observation was not released')
        observed = (
            read_observation(Path('/snapshot/database.json')),
            request(os.environ['EDGE_ACTIVITY_ENDPOINT'] + '/activity'),
            runner_activity(),
        )
    except Exception:
        observed = None
    for attempt in range(PUBLISH_ATTEMPTS):
        try:
            snapshot = unavailable() if observed is None else combine(
                *observed, json.loads(previous['data']['snapshot.json']), time.time())
        except Exception:
            snapshot = unavailable()
        # The seal accepts only the snapshot its own Job published: a concurrent
        # minute Job may publish later with evidence gathered before the drain.
        snapshot['observation_job'] = os.environ.get('OBSERVATION_JOB', '')
        patch = {'metadata': {'resourceVersion': previous['metadata']['resourceVersion']},
                 'data': {'snapshot.json': json.dumps(snapshot)}}
        try:
            request(url, token, data=json.dumps(patch).encode(), method='PATCH', context=context)
            return
        except urllib.error.HTTPError as error:
            if error.code != 409 or attempt + 1 == PUBLISH_ATTEMPTS:
                raise
        # Another collector published first: combine against its snapshot so the
        # gap, idle history and transfer digest stay continuous.
        previous = request(url, token, context=context)


if __name__ == '__main__':
    prepare() if sys.argv[1:] == ['prepare'] else main()
