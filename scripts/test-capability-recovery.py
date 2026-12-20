#!/usr/bin/env python3
"""Crash only the owned acceptance controller; prove durable, non-replayed effects."""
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
    original_profile = (private / 'profile.json').read_text()
    profile = json.loads(original_profile)
    runner = profile['runner']
    assert runner['endpoint'].startswith('https://runner.default.workload.aidash.internal:')
    from workload_fixture import client as workload_client
    client = workload_client(private / 'server')
    checks = []
    report = {'schema': 'aidash-runner-recovery/1', 'checks': checks, 'passed': False}

    def check(name, condition):
        checks.append({'name': name, 'passed': bool(condition)})
        assert condition, name

    def call(path, value=None, expected=200):
        data = None if value is None else json.dumps(value).encode()
        request = urllib.request.Request(runner['endpoint'] + path, data=data, headers={'Content-Type': 'application/json'})
        try:
            response = client.open(request, timeout=15)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            assert response.status == expected, (path, response.status)
            return json.loads(response.read())

    sessions = '/v2/journal-eval/sessions'

    def query(body, expected=200):
        request = body.copy()
        return call(sessions + '/' + request.pop('session_id') + '/query', request, expected)

    def until(body, states, seconds=120):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            result = query(body)
            if result['status'] in states:
                return result
            assert result['status'] not in ('failed', 'cancelled', 'uncertain'), result
            time.sleep(.2)
        raise AssertionError('cell did not reach ' + repr(states))

    def prepare(delay):
        binding = call(sessions, dict(profile='journal_eval', run_id=str(uuid.uuid4())))
        data = b'{"seq":1}'
        body = dict(**binding, profile='journal_eval', operation_id=str(uuid.uuid4()), epoch=1,
                    usage_tenant='runner-recovery-fixture', seconds=120,
                    code=f'import time; n = globals().get("n", 0) + 1; time.sleep({delay}); print(n)',
                    input=dict(path='journal.jsonl', size=len(data), digest=hashlib.sha256(data).hexdigest()))
        query(dict(body, chunk=dict(offset=0, data=base64.b64encode(data).decode())))
        return body

    try:
        before = call('/v1/health')
        identity = json.loads((Path(runner['journal']) / 'instance').read_text())
        check('controller belongs to the owned persistent journal', before['instance'] == identity)
        command = subprocess.check_output(['ps', '-p', str(args.controller_pid), '-o', 'command='], text=True)
        check('crash targets this checkout controller', str(ROOT / 'runner/control.py') in command)
        known = prepare(20)
        until(known, ['running'])
        unknown = prepare(100)
        until(unknown, ['running'])
        os.kill(args.controller_pid, signal.SIGKILL)
        # Remove the one accepted fixture Pod while the observer is down. Its
        # effects cannot be reconstructed from an absent collector or journal.
        kube = [runner['kubectl'], '--kubeconfig', runner['kubeconfig'], '--namespace', runner['namespace']]
        pods = json.loads(subprocess.check_output(kube + ['get', 'pods', '-l', 'aidash-area=' + unknown['run_id'], '-o', 'json']))['items']
        journal = json.loads((Path(runner['journal']) / (unknown['operation_id'] + '.json')).read_text())
        check('only the unknown fixture Pod is selected', len(pods) == 1 and pods[0]['metadata']['uid'] == journal['pod_uid'])
        # This fault deliberately loses provider evidence. Production never removes
        # this finalizer before capture; remove only this owned fixture's barrier.
        subprocess.run(kube + ['delete', 'pod', pods[0]['metadata']['name'], '--wait=false'], check=True, stdout=subprocess.DEVNULL)
        finalizers = pods[0]['metadata'].get('finalizers', [])
        patch = [{'op':'test', 'path':'/metadata/uid', 'value':journal['pod_uid']},
                 {'op':'test', 'path':'/metadata/finalizers', 'value':finalizers},
                 {'op':'replace', 'path':'/metadata/finalizers', 'value':[f for f in finalizers if f != 'aidash.dev/allocation-receipt']}]
        subprocess.run(kube + ['patch', 'pod', pods[0]['metadata']['name'], '--type=json', '-p', json.dumps(patch)], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(kube + ['wait', '--for=delete', 'pod/' + pods[0]['metadata']['name'], '--timeout=60s'], check=True, stdout=subprocess.DEVNULL)
        # Simulate unavailable node evidence for only this destroyed Pod. Other
        # Pods, including fresh deployment admission probes, use the real adapter.
        # This avoids pretending a recoverable, proven-stopped writer is unknown.
        fault_adapter = private / 'lost-fixture-evidence.py'
        fault_adapter.write_text(
            'import json, subprocess, sys\n'
            'data = sys.stdin.buffer.read()\n'
            f'if json.loads(data)["pod_uid"] == {journal["pod_uid"]!r}:\n'
            '    print(json.dumps({"error": "fixture node evidence unavailable"})); sys.exit(1)\n'
            f'sys.exit(subprocess.run({runner["node_guard"]!r}, input=data).returncode)\n'
        )
        runner['node_guard'] = [sys.executable, str(fault_adapter)]
        (private / 'profile.json').write_text(json.dumps(profile))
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
        result = until(known, ['completed'])
        check('known writer frozen', result['writer_frozen'])
        check('cell was never replayed', base64.b64decode(result['stdout']).strip() == b'1')
        check('same invocation returns the durable result', query(known) == result)
        query(dict(known, code='print(2)'), expected=409)
        lost = until(unknown, ['uncertain'])
        check('retry cannot recreate an uncertain kernel', query(unknown)['status'] == 'uncertain')
        if not lost.get('termination_confirmed'):
            query(dict(unknown, operation_id=str(uuid.uuid4()), epoch=2,
                       chunk=dict(offset=0, data='')), expected=409)
        check('known session stops', call(sessions + '/' + known['session_id'] + '/stop',
              dict(run_id=known['run_id'], instance=known['instance']))['termination_confirmed'])
        report.update(passed=True, image=after['image'], instance=after['instance'])
        print('Owned controller crash/recovery probes passed.')
    finally:
        (private / 'profile.json').write_text(original_profile)
        (evidence / 'runner-recovery.json').write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    main()
