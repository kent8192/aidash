"""Independent Python encoding of the frozen cross-language journal and receipt examples."""
import hashlib
import hmac
import json
from pathlib import Path
from uuid import UUID


FIXTURES = Path(__file__).parent / 'fixtures'


def identifier(n):
    return str(UUID(int=n))


def check_fixture(name, value):
    path = FIXTURES / name
    encoded = (json.dumps(value, indent=2, ensure_ascii=False) + '\n').encode()
    assert path.read_bytes() == encoded


def receipt():
    start, end = '2026-01-01T00:00:00Z', '2026-01-01T00:00:05Z'
    return dict(protocol='aidash-allocation/1', allocation_id=identifier(15),
                runner_instance=identifier(16), tenant='東京🚀', area_id=identifier(17),
                epoch=1, operation_id=identifier(3), started_at=start, ended_at=end,
                evidence=dict(pod_uid=identifier(15), start_time=start,
                              containers=[dict(name='execution', finished_at=end)]))


def canonical(value, ascii_only=True):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=ascii_only)


def test_wire_parity():
    command = dict(code='日本語🚀\n', timeout_seconds=5, extra=[1.25, -2, 1.0])
    identities = []
    for request in (command, dict(command, proxy_credential='one'),
                    dict(command, proxy_credential='two'), dict(command, cwd=None)):
        named = {k: v for k, v in request.items() if k != 'proxy_credential'}
        wire = canonical(named)
        identities.append(dict(request=request, wire=wire, sha256=hashlib.sha256(wire.encode()).hexdigest()))
    assert len({v['sha256'] for v in identities[:3]}) == 1
    assert identities[-1]['sha256'] != identities[0]['sha256']

    proofs = []
    key = b'public-fixture-key'
    for case in json.loads((FIXTURES / 'helper-protocol-receipts.json').read_bytes()):
        result = dict(case['result'], message='終了🚀')
        auth = hmac.new(key, canonical(result).encode(), hashlib.sha256).hexdigest()
        proofs.append(dict(result=result, wire=canonical(result), key=key.decode(), auth=auth))

    allocation = receipt()
    record = dict(operation_id=identifier(3), status='interrupted', outcome='unknown',
                  request_digest=identities[0]['sha256'], message='中断🚀', exit_code=None)
    check_fixture('wire-parity-golden.json', dict(
        identities=identities, proofs=proofs,
        allocation=dict(receipt=allocation, wire=canonical(allocation, False),
                        sha256=hashlib.sha256(canonical(allocation, False).encode()).hexdigest()),
        journal=dict(record=record, wire=canonical(record))))
