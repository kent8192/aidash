import hashlib
import http.client
import json
import socket
import threading
from http.server import ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from uuid import uuid4

from base_transfer import materialize
from handler_fixture import Handler
from task_pods import TaskPods

TOKEN = 'runner-token'
STREAM = 'application/offset+octet-stream'


def sha(data):
    return hashlib.sha256(data).hexdigest()


class TusTests(TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.pods = TaskPods(SimpleNamespace(root=self.root))
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.runner = SimpleNamespace(token=TOKEN, task_pods=self.pods)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.space = str(uuid4())

    def call(self, method, data, body=None, **headers):
        base = {'Authorization': 'Bearer ' + TOKEN, 'Tus-Resumable': '1.0.0'}
        if method == 'PATCH':
            base['Content-Type'] = STREAM
        base.update({name.replace('_', '-'): value for name, value in headers.items()})
        base = {name: value for name, value in base.items() if value is not None}
        connection = http.client.HTTPConnection('127.0.0.1', self.server.server_port)
        connection.request(method, f'/v3/spaces/{self.space}/base/blobs/{sha(data)}', body, base)
        response = connection.getresponse()
        payload = response.read()
        connection.close()
        return response, payload

    def patch(self, data, start, end, **headers):
        headers.setdefault('Upload_Offset', str(start))
        headers.setdefault('Upload_Length', str(len(data)))
        return self.call('PATCH', data, data[start:end], **headers)

    def blob(self, data):
        return self.pods.space_staging(self.space) / sha(data)

    def test_head_recovers_a_final_write_interrupted_before_rename(self):
        for data, final, expected in [(b'good', b'od', '4'), (b'fail', b'xx', '0')]:
            with self.subTest(data=data):
                self.assertEqual(self.patch(data, 0, 2)[0].status, 204)
                target = self.blob(data)
                with target.with_suffix('.partial').open('ab') as out:
                    out.write(final)
                response, _ = self.call('HEAD', data)
                self.assertEqual(response.status, 200)
                self.assertEqual(response.getheader('Upload-Offset'), expected)
                if expected == '0':
                    self.assertFalse(target.exists())
                    self.assertEqual(self.patch(data, 0, len(data))[0].status, 204)
                self.assertEqual(target.read_bytes(), data)
                self.assertFalse(target.with_suffix('.partial').exists())

    def test_fresh_head_defers_length(self):
        response, payload = self.call('HEAD', b'fresh')
        assert response.status == 200 and payload == b''
        assert response.getheader('Upload-Offset') == '0'
        assert response.getheader('Upload-Defer-Length') == '1'
        assert response.getheader('Upload-Length') is None
        assert response.getheader('Cache-Control') == 'no-store'
        assert response.getheader('Tus-Resumable') == '1.0.0'

    def test_options_advertises_tus(self):
        response, _ = self.call('OPTIONS', b'x', Tus_Resumable=None)
        assert response.status == 204
        assert response.getheader('Tus-Version') == '1.0.0'
        assert response.getheader('Tus-Extension') == 'creation-defer-length'

    def test_sequence_completes_and_verifies(self):
        data = b'0123456789'
        for start, end in ((0, 4), (4, 8), (8, 10)):
            response, payload = self.patch(data, start, end)
            assert response.status == 204 and payload == b''
            assert response.getheader('Upload-Offset') == str(end)
        assert self.blob(data).read_bytes() == data
        assert not self.blob(data).with_suffix('.partial').exists()
        assert not self.blob(data).with_suffix('.length').exists()
        response, _ = self.call('HEAD', data)
        assert response.getheader('Upload-Offset') == response.getheader('Upload-Length') == '10'

    def test_resume_after_partial(self):
        data = b'0123456789'
        self.patch(data, 0, 6)
        response, _ = self.call('HEAD', data)
        assert response.getheader('Upload-Offset') == '6'
        assert response.getheader('Upload-Length') == '10'
        response, _ = self.patch(data, 6, 10, Upload_Length=None)
        assert response.status == 204
        assert self.blob(data).read_bytes() == data

    def test_offset_mismatch_changes_nothing(self):
        data = b'0123456789'
        self.patch(data, 0, 4)
        response, payload = self.patch(data, 2, 6)
        assert response.status == 409
        assert json.loads(payload)['code'] == 'offset_mismatch'
        assert self.blob(data).with_suffix('.partial').read_bytes() == data[:4]

    def test_required_headers(self):
        data = b'0123456789'
        assert self.call('PATCH', data, data, Upload_Offset='0', Upload_Length='10', Content_Type='text/plain')[0].status == 415
        response, _ = self.call('PATCH', data, data, Upload_Offset='0', Upload_Length='10', Tus_Resumable=None)
        assert response.status == 412 and response.getheader('Tus-Version') == '1.0.0'
        assert self.call('HEAD', data, Tus_Resumable=None)[0].status == 412
        assert self.call('HEAD', data, Authorization='Bearer wrong')[0].status == 401
        assert not self.blob(data).with_suffix('.partial').exists()

    def test_unknown_length_then_final_patch_declares_it(self):
        data = b'0123456789'
        for start, end in ((0, 4), (4, 8)):
            response, _ = self.call('PATCH', data, data[start:end], Upload_Offset=str(start))
            assert response.status == 204 and response.getheader('Upload-Offset') == str(end)
        response, _ = self.call('HEAD', data)
        assert response.getheader('Upload-Defer-Length') == '1'
        response, _ = self.patch(data, 8, 10)
        assert response.status == 204 and response.getheader('Upload-Offset') == '10'
        assert self.blob(data).read_bytes() == data

    def test_empty_final_patch_completes(self):
        data = b'0123456789'
        self.call('PATCH', data, data, Upload_Offset='0')
        assert not self.blob(data).exists()
        response, _ = self.call('PATCH', data, b'', Upload_Offset='10', Upload_Length='10')
        assert response.status == 204 and response.getheader('Upload-Offset') == '10'
        assert self.blob(data).read_bytes() == data

    def test_zero_length_blob_completes(self):
        response, _ = self.call('PATCH', b'', b'', Upload_Offset='0', Upload_Length='0')
        assert response.status == 204
        assert self.blob(b'').read_bytes() == b''

    def test_length_below_new_offset_is_rejected_without_writing(self):
        data = b'0123456789'
        response, _ = self.call('PATCH', data, data, Upload_Offset='0', Upload_Length='5')
        assert response.status == 400
        assert not self.blob(data).with_suffix('.length').exists()
        assert self.call('HEAD', data)[0].getheader('Upload-Offset') == '0'

    def test_conflicting_length_is_rejected(self):
        data = b'0123456789'
        self.patch(data, 0, 4)
        assert self.patch(data, 4, 6, Upload_Length='11')[0].status == 400

    def test_oversize_body_is_refused_before_reading_and_closes(self):
        data = b'0123456789'
        with socket.create_connection(('127.0.0.1', self.server.server_port)) as connection:
            connection.sendall(
                (
                    f'PATCH /v3/spaces/{self.space}/base/blobs/{sha(data)} HTTP/1.1\r\nHost: x\r\n'
                    f'Authorization: Bearer {TOKEN}\r\nTus-Resumable: 1.0.0\r\nContent-Type: {STREAM}\r\n'
                    f'Upload-Offset: 0\r\nUpload-Length: 10\r\nContent-Length: {(16 << 20) + 1}\r\n\r\n'
                ).encode()
            )
            reply = connection.makefile('rb').read()
        assert reply.startswith(b'HTTP/1.1 413')
        assert b'Connection: close' in reply and b'request_rejected' in reply

    def test_digest_mismatch_removes_partial(self):
        data = b'0123456789'
        self.patch(data, 0, 4)
        response, payload = self.call('PATCH', data, b'XXXXXX', Upload_Offset='4', Upload_Length='10')
        assert response.status == 460
        assert json.loads(payload)['code'] == 'checksum_mismatch'
        folder = self.pods.space_staging(self.space)
        assert not list(folder.glob('*.partial')) and not list(folder.glob('*.length'))
        assert not self.blob(data).exists()
        assert self.call('HEAD', data)[0].getheader('Upload-Offset') == '0'

    def test_patch_on_finished_blob(self):
        data = b'0123456789'
        self.patch(data, 0, 10)
        response, _ = self.call('PATCH', data, b'', Upload_Offset='10', Upload_Length='10')
        assert response.status == 204 and response.getheader('Upload-Offset') == '10'
        assert self.call('PATCH', data, b'x', Upload_Offset='4', Upload_Length='10')[0].status == 409

    def test_invalid_space_and_digest(self):
        connection = http.client.HTTPConnection('127.0.0.1', self.server.server_port)
        headers = {'Authorization': 'Bearer ' + TOKEN, 'Tus-Resumable': '1.0.0'}
        connection.request('HEAD', f'/v3/spaces/not-a-space/base/blobs/{sha(b"x")}', headers=headers)
        assert connection.getresponse().status == 404
        connection.close()
        connection = http.client.HTTPConnection('127.0.0.1', self.server.server_port)
        connection.request('HEAD', f'/v3/spaces/{str(uuid4()).upper()}/base/blobs/{sha(b"x")}', headers=headers)
        assert connection.getresponse().status == 400
        connection.close()

    def test_removed_v2_routes(self):
        for route in ('/v2/base/has', '/v2/base/chunk'):
            connection = http.client.HTTPConnection('127.0.0.1', self.server.server_port)
            connection.request('POST', route, b'{}', {'Authorization': 'Bearer ' + TOKEN})
            assert connection.getresponse().status == 404
            connection.close()

    def test_materialize_reads_the_space_folder(self):
        blob = b'file contents'
        manifest = json.dumps({'a.txt': sha(blob)}).encode()
        folder = self.pods.space_staging(self.space)
        folder.mkdir(parents=True)
        (folder / sha(blob)).write_bytes(blob)
        (folder / sha(manifest)).write_bytes(manifest)
        sent = self.root / 'sent'
        backend = SimpleNamespace(environment={})
        materialize(backend, ['sh', '-c', f'cat > {sent}', 'guard'], {'version': sha(manifest)}, folder)
        assert blob in sent.read_bytes()
