#!/usr/bin/env python3
"""Crash the owned Rust Runner and verify its journal and pending receipts over mTLS."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid

ROOT = Path(__file__).resolve().parent.parent


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('private', type=Path)
    parser.add_argument('evidence', type=Path)
    parser.add_argument('controller_pid', type=int)
    args = parser.parse_args()
    private = args.private.resolve()
    evidence = args.evidence.resolve()
    assert (private / 'owner.json').is_file(), 'an owned disposable installation is required'
    profile = json.loads((private / 'profile.json').read_text())
    runner = profile['runner']
    assert runner['endpoint'].startswith('https://runner.default.workload.aidash.internal:')
    from workload_fixture import client as workload_client
    client = workload_client(private / 'server')
    checks = []
    report = {'schema': 'aidash-runner-recovery/1', 'checks': checks, 'passed': False}

    def check(name, condition):
        checks.append({'name': name, 'passed': bool(condition)})
        assert condition, name

    def call(path, body=None):
        request = urllib.request.Request(
            runner['endpoint'] + path, data=None if body is None else json.dumps(body).encode(),
            headers={'Content-Type': 'application/json'})
        with client.open(request, timeout=180) as response:
            return json.load(response)

    try:
        before = call('/v1/health')
        identity = json.loads((Path(runner['journal']) / 'instance').read_text())
        check('controller belongs to the owned persistent journal', before['instance'] == identity)
        # A count of a non-document has a deterministic result and still
        # exercises staging, isolation, writer freeze and durable publication.
        jobs = '/v2/document-jobs'
        limits = call(jobs + '/limits')
        sample = b'a'
        op = str(uuid.uuid4())
        job = {
            'profile': 'document',
            'operation_id': op,
            'usage_tenant': 'runner-recovery-fixture',
            'seconds': 60,
            'output_bytes': min(limits['output_bytes'], 1 << 20),
            'disk_bytes': min(limits['disk_bytes'], 4 << 20),
            'operation': {'kind': 'extract', 'mode': 'count'},
            'input': {
                'path': 'original',
                'size': len(sample),
                'digest': hashlib.sha256(sample).hexdigest(),
            },
            'chunk': {'offset': 0, 'data': base64.b64encode(sample).decode()},
        }
        result = call(jobs, job)
        summary = json.loads(base64.b64decode(result['stdout']))
        check('count finished and writer stopped', result['status'] == 'completed'
              and result['termination_confirmed'] and summary['state'] == 'unsupported')
        pending = call('/v1/allocations/receipts')
        check('receipt source matches the journal', pending['instance'] == identity)
        command = subprocess.check_output(['ps', '-p', str(args.controller_pid), '-o', 'command='], text=True)
        check('crash targets this installation', command.strip() == str(private / 'aidash-runner'))
        os.kill(args.controller_pid, signal.SIGKILL)
        with (evidence / 'runner-restarted.log').open('w') as log:
            restarted = subprocess.Popen([sys.executable, str(ROOT / 'scripts/start-capability-runner.py'), str(private)], stdout=log, stderr=subprocess.STDOUT)
        (private / 'runner.pid').write_text(str(restarted.pid))
        deadline = time.monotonic() + 180
        while True:
            assert restarted.poll() is None, 'restarted controller exited'
            try:
                after = call('/v1/health')
                break
            except (urllib.error.URLError, TimeoutError):
                assert time.monotonic() < deadline, 'restart admission timeout'
                time.sleep(1)
        check('restart repeats physical isolation admission', after['verified'] and after['python_verified'])
        check('journal identity survives process death', after['instance'] == before['instance'])
        receipts = call('/v1/allocations/receipts')
        check('receipt journal belongs to the same instance', receipts['instance'] == identity)
        check('pending receipts survive restart', all(item in receipts['receipts'] for item in pending['receipts']))
        check('retry returns the original completion time and result', call(jobs, job) == result)
        try:
            call(jobs, dict(job, seconds=61))
        except urllib.error.HTTPError as error:
            with error:
                check('changed input conflicts under the same operation ID', error.code == 409)
        else:
            check('changed input conflicts under the same operation ID', False)
        ack = call(f"{jobs}/{op}/ack", {'result_digest': result['result_digest']})
        check('recovered job can be acknowledged', ack['acknowledged'])
        report.update(passed=True, image=after['image'], instance=after['instance'])
        print('Owned controller crash/recovery probes passed.')
    finally:
        (evidence / 'runner-recovery.json').write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    main()
