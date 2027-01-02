#!/usr/bin/env python3
"""S3-compatible HTTP/TLS object storage fixture with deterministic fault injection.

Implements the S3 path-style API used by Aidash's `object_store::aws::AmazonS3` client
(PUT/GET/HEAD/DELETE, ListObjectsV2, Batch DeleteObjects, CopyObject, and multipart
upload/copy with conditional `If-None-Match: *`) plus fault-injection control routes:

- `POST /_faults`   `{"op": "put"|"get", "prefix": "...", "mode": "503"|"truncate"|"flip", "count": 1}`
- `GET  /_faults`   lists active rules and total hits
- `DELETE /_faults` clears all active fault rules
- `GET  /_objects`  lists stored objects (`?prefix=...`) with size and SHA-256
- `POST /_corrupt`  `{"bucket": "...", "key": "...", "mode": "truncate"|"flip"}`
- `GET  /_health`   readiness probe
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
from datetime import datetime, timezone
from email.utils import format_datetime
import hashlib
import http.server
import json
from pathlib import Path
import ssl
import threading
import urllib.parse
import uuid
import xml.etree.ElementTree as ET

S3_XMLNS = "http://s3.amazonaws.com/doc/2006-03-01/"
VALID_OPS = frozenset({"put", "get"})
VALID_MODES = frozenset({"503", "truncate", "flip"})


@dataclass
class FaultRule:
    op: str
    prefix: str
    mode: str
    remaining: int | None = None
    applied: int = 0
    id: str = field(default_factory=lambda: uuid.uuid4().hex[:12])

    def matches(self, op: str, bucket: str, key: str) -> bool:
        if self.op != op:
            return False
        if self.remaining is not None and self.remaining <= 0:
            return False
        if not self.prefix:
            return True
        full = f"{bucket}/{key}" if key else bucket
        return key.startswith(self.prefix) or full.startswith(self.prefix)

    def to_dict(self) -> dict:
        return {
            "id": self.id,
            "op": self.op,
            "prefix": self.prefix,
            "mode": self.mode,
            "remaining": self.remaining,
            "applied": self.applied,
        }


@dataclass
class StoredObject:
    data: bytes
    content_type: str
    etag: str
    last_modified: datetime


@dataclass
class MultipartUpload:
    upload_id: str
    bucket: str
    key: str
    content_type: str
    parts: dict[int, tuple[bytes, str]] = field(default_factory=dict)


def _etag(data: bytes) -> str:
    return f'"{hashlib.md5(data).hexdigest()}"'


def _corrupt_bytes(data: bytes, mode: str) -> bytes:
    if mode == "truncate":
        if not data:
            return b""
        cut = max(0, len(data) // 2)
        if cut == len(data):
            cut = len(data) - 1
        return data[:cut]
    if mode == "flip":
        if not data:
            return b"\xff"
        buf = bytearray(data)
        buf[len(buf) // 2] ^= 0xFF
        return bytes(buf)
    raise ValueError(f"unsupported corruption mode: {mode}")


def _http_date(when: datetime) -> str:
    return format_datetime(when.astimezone(timezone.utc), usegmt=True)


def _iso_date(when: datetime) -> str:
    return when.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z")


def _xml_error(code: str, message: str, resource: str = "") -> bytes:
    root = ET.Element("Error")
    ET.SubElement(root, "Code").text = code
    ET.SubElement(root, "Message").text = message
    if resource:
        ET.SubElement(root, "Resource").text = resource
    ET.SubElement(root, "RequestId").text = uuid.uuid4().hex
    return ET.tostring(root, encoding="utf-8", xml_declaration=True)


class S3FixtureStore:
    """Thread-safe S3 object store with deterministic fault rules."""

    def __init__(self, data_dir: Path | None = None):
        self.lock = threading.RLock()
        self.data_dir = data_dir
        self.buckets: set[str] = set()
        self.objects: dict[tuple[str, str], StoredObject] = {}
        self.uploads: dict[str, MultipartUpload] = {}
        self.faults: list[FaultRule] = []
        if self.data_dir is not None:
            self.data_dir.mkdir(parents=True, exist_ok=True)
            self._load_disk()

    def _disk_path(self, bucket: str, key: str) -> Path | None:
        if self.data_dir is None:
            return None
        safe_parts = [p for p in Path(key).parts if p not in ("", ".", "..", "/")]
        return self.data_dir / bucket / Path(*safe_parts)

    def _load_disk(self) -> None:
        if self.data_dir is None:
            return
        for bucket_dir in self.data_dir.iterdir():
            if not bucket_dir.is_dir():
                continue
            bucket = bucket_dir.name
            self.buckets.add(bucket)
            for path in bucket_dir.rglob("*"):
                if not path.is_file():
                    continue
                key = path.relative_to(bucket_dir).as_posix()
                raw = path.read_bytes()
                mtime = datetime.fromtimestamp(path.stat().st_mtime, tz=timezone.utc)
                self.objects[(bucket, key)] = StoredObject(
                    data=raw,
                    content_type="application/octet-stream",
                    etag=_etag(raw),
                    last_modified=mtime,
                )

    def _persist(self, bucket: str, key: str, data: bytes) -> None:
        path = self._disk_path(bucket, key)
        if path is not None:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def _unpersist(self, bucket: str, key: str) -> None:
        path = self._disk_path(bucket, key)
        if path is not None:
            path.unlink(missing_ok=True)

    def add_fault(self, op: str, prefix: str, mode: str, count: int | None = None) -> FaultRule:
        if op not in VALID_OPS:
            raise ValueError(f"invalid fault op: {op!r}; expected one of {sorted(VALID_OPS)}")
        if mode not in VALID_MODES:
            raise ValueError(f"invalid fault mode: {mode!r}; expected one of {sorted(VALID_MODES)}")
        if count is not None and count <= 0:
            count = None
        rule = FaultRule(op=op, prefix=prefix, mode=mode, remaining=count)
        with self.lock:
            self.faults.append(rule)
        return rule

    def clear_faults(self) -> int:
        with self.lock:
            cleared = len(self.faults)
            self.faults.clear()
            return cleared

    def list_faults(self) -> list[dict]:
        with self.lock:
            return [rule.to_dict() for rule in self.faults]

    def consume_fault(self, op: str, bucket: str, key: str) -> str | None:
        with self.lock:
            for rule in self.faults:
                if rule.matches(op, bucket, key):
                    rule.applied += 1
                    if rule.remaining is not None:
                        rule.remaining -= 1
                    return rule.mode
            return None

    def put_object(
        self,
        bucket: str,
        key: str,
        data: bytes,
        content_type: str = "application/octet-stream",
        *,
        if_none_match: bool = False,
    ) -> StoredObject:
        with self.lock:
            self.buckets.add(bucket)
            if if_none_match and (bucket, key) in self.objects:
                raise FileExistsError(f"{bucket}/{key}")
            obj = StoredObject(
                data=data,
                content_type=content_type,
                etag=_etag(data),
                last_modified=datetime.now(timezone.utc),
            )
            self.objects[(bucket, key)] = obj
            self._persist(bucket, key, data)
            return obj

    def get_object(self, bucket: str, key: str) -> StoredObject | None:
        with self.lock:
            return self.objects.get((bucket, key))

    def delete_object(self, bucket: str, key: str) -> bool:
        with self.lock:
            existed = self.objects.pop((bucket, key), None) is not None
            self._unpersist(bucket, key)
            return existed

    def list_objects(self, bucket: str, prefix: str = "") -> list[tuple[str, StoredObject]]:
        with self.lock:
            items = [
                (key, obj)
                for (b, key), obj in self.objects.items()
                if b == bucket and key.startswith(prefix)
            ]
            items.sort(key=lambda pair: pair[0])
            return items

    def list_all_objects(self, prefix: str = "") -> list[dict]:
        with self.lock:
            rows = []
            for (bucket, key), obj in sorted(self.objects.items()):
                full = f"{bucket}/{key}"
                if prefix and not (key.startswith(prefix) or full.startswith(prefix)):
                    continue
                rows.append({
                    "bucket": bucket,
                    "key": key,
                    "size": len(obj.data),
                    "etag": obj.etag,
                    "sha256": hashlib.sha256(obj.data).hexdigest(),
                    "last_modified": _iso_date(obj.last_modified),
                })
            return rows

    def corrupt_object(self, bucket: str, key: str, mode: str) -> StoredObject:
        with self.lock:
            existing = self.objects.get((bucket, key))
            if existing is None:
                raise KeyError(f"{bucket}/{key}")
            damaged = _corrupt_bytes(existing.data, mode)
            obj = StoredObject(
                data=damaged,
                content_type=existing.content_type,
                etag=_etag(damaged),
                last_modified=datetime.now(timezone.utc),
            )
            self.objects[(bucket, key)] = obj
            self._persist(bucket, key, damaged)
            return obj

    def create_multipart(self, bucket: str, key: str, content_type: str) -> MultipartUpload:
        with self.lock:
            self.buckets.add(bucket)
            upload_id = uuid.uuid4().hex
            upload = MultipartUpload(
                upload_id=upload_id,
                bucket=bucket,
                key=key,
                content_type=content_type,
            )
            self.uploads[upload_id] = upload
            return upload

    def put_part(self, upload_id: str, part_number: int, data: bytes) -> str:
        with self.lock:
            upload = self.uploads.get(upload_id)
            if upload is None:
                raise KeyError(upload_id)
            etag = _etag(data)
            upload.parts[part_number] = (data, etag)
            return etag

    def complete_multipart(
        self,
        upload_id: str,
        part_numbers: list[int],
        *,
        if_none_match: bool = False,
        corrupt_mode: str | None = None,
    ) -> StoredObject:
        with self.lock:
            upload = self.uploads.pop(upload_id, None)
            if upload is None:
                raise KeyError(upload_id)
            ordered = part_numbers if part_numbers else sorted(upload.parts)
            payload = b"".join(upload.parts[num][0] for num in ordered)
            if corrupt_mode in ("truncate", "flip"):
                payload = _corrupt_bytes(payload, corrupt_mode)
            return self.put_object(
                upload.bucket,
                upload.key,
                payload,
                upload.content_type,
                if_none_match=if_none_match,
            )

    def abort_multipart(self, upload_id: str) -> None:
        with self.lock:
            self.uploads.pop(upload_id, None)


def _parse_copy_source(raw: str) -> tuple[str, str]:
    cleaned = urllib.parse.unquote(raw.lstrip("/"))
    if "?" in cleaned:
        cleaned = cleaned.split("?", 1)[0]
    bucket, _, key = cleaned.partition("/")
    return bucket, key


def _parse_byte_range(header: str, total: int) -> tuple[int, int] | None:
    if not header.startswith("bytes="):
        return None
    spec = header[len("bytes="):].split(",", 1)[0].strip()
    start_str, _, end_str = spec.partition("-")
    if not start_str and not end_str:
        return None
    if not start_str:
        suffix = int(end_str)
        start = max(0, total - suffix)
        end = total - 1
    else:
        start = int(start_str)
        end = total - 1 if not end_str else min(total - 1, int(end_str))
    if start < 0 or start > end or start >= total:
        return None
    return start, end


class S3FixtureServer:
    """Runnable HTTP/TLS server wrapping :class:`S3FixtureStore`."""

    def __init__(
        self,
        address: tuple[str, int] = ("127.0.0.1", 0),
        *,
        data_dir: Path | None = None,
        certfile: Path | None = None,
        keyfile: Path | None = None,
    ):
        self.store = S3FixtureStore(data_dir=data_dir)
        self.server = http.server.ThreadingHTTPServer(address, self._build_handler())
        self.server.daemon_threads = True
        self.scheme = "http"
        if certfile and keyfile:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(certfile=str(certfile), keyfile=str(keyfile))
            self.server.socket = context.wrap_socket(self.server.socket, server_side=True)
            self.scheme = "https"
        host = address[0] if address[0] not in ("0.0.0.0", "") else "127.0.0.1"
        self.endpoint = f"{self.scheme}://{host}:{self.server.server_port}"

    def __enter__(self) -> S3FixtureServer:
        threading.Thread(
            target=self.server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True
        ).start()
        return self

    def __exit__(self, *_) -> None:
        self.server.shutdown()
        self.server.server_close()

    def _build_handler(self):
        store = self.store

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_):
                pass

            def _read_body(self) -> bytes:
                if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                    chunks: list[bytes] = []
                    while True:
                        line = self.rfile.readline().strip()
                        if not line:
                            break
                        size = int(line.split(b";", 1)[0], 16)
                        if size == 0:
                            self.rfile.readline()
                            break
                        chunks.append(self.rfile.read(size))
                        self.rfile.readline()
                    return b"".join(chunks)
                length = int(self.headers.get("Content-Length", "0") or "0")
                return self.rfile.read(length) if length > 0 else b""

            def _send(
                self,
                status: int,
                body: bytes = b"",
                content_type: str = "application/xml",
                headers: dict[str, str] | None = None,
                *,
                head_only: bool = False,
            ) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                for name, value in (headers or {}).items():
                    self.send_header(name, value)
                self.end_headers()
                if not head_only and body:
                    self.wfile.write(body)

            def _send_json(self, status: int, payload: dict) -> None:
                self._send(status, json.dumps(payload).encode(), "application/json")

            def _send_s3_error(self, status: int, code: str, message: str, resource: str = "") -> None:
                self._send(status, _xml_error(code, message, resource), "application/xml")

            def _split_s3_path(self) -> tuple[str, str, dict[str, list[str]]]:
                parsed = urllib.parse.urlsplit(self.path)
                query = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                raw_path = urllib.parse.unquote(parsed.path.lstrip("/"))
                bucket, _, key = raw_path.partition("/")
                return bucket, key, query

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                query = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                if parsed.path == "/_health":
                    self._send_json(200, {"ok": True})
                    return
                if parsed.path == "/_faults":
                    self._send_json(200, {"faults": store.list_faults()})
                    return
                if parsed.path == "/_objects":
                    prefix = (query.get("prefix") or [""])[0]
                    self._send_json(200, {"objects": store.list_all_objects(prefix)})
                    return
                bucket, key, query = self._split_s3_path()
                if not bucket:
                    self._send_s3_error(404, "NoSuchBucket", "Bucket missing")
                    return
                if not key:
                    self._handle_list_objects(bucket, query)
                    return
                self._handle_get_or_head(bucket, key, head_only=False)

            def do_HEAD(self) -> None:
                bucket, key, _ = self._split_s3_path()
                if not bucket:
                    self._send(404, b"", head_only=True)
                    return
                if not key:
                    self._send(200, b"", head_only=True)
                    return
                self._handle_get_or_head(bucket, key, head_only=True)

            def do_PUT(self) -> None:
                bucket, key, query = self._split_s3_path()
                body = self._read_body()
                if not bucket:
                    self._send_s3_error(400, "InvalidBucketName", "Bucket missing")
                    return
                if not key:
                    with store.lock:
                        store.buckets.add(bucket)
                    self._send(200, b"")
                    return
                upload_id = (query.get("uploadId") or [None])[0]
                part_number_str = (query.get("partNumber") or [None])[0]
                if upload_id and part_number_str:
                    fault = store.consume_fault("put", bucket, key)
                    if fault == "503":
                        self._send_s3_error(503, "ServiceUnavailable", "Injected PUT 503", key)
                        return
                    copy_source = self.headers.get("x-amz-copy-source")
                    if copy_source:
                        src_bucket, src_key = _parse_copy_source(copy_source)
                        src = store.get_object(src_bucket, src_key)
                        if src is None:
                            self._send_s3_error(404, "NoSuchKey", "Copy source missing", src_key)
                            return
                        data = src.data
                        copy_range = self.headers.get("x-amz-copy-source-range")
                        if copy_range:
                            bounds = _parse_byte_range(copy_range, len(data))
                            if bounds is not None:
                                data = data[bounds[0]:bounds[1] + 1]
                    else:
                        data = body
                    if fault in ("truncate", "flip"):
                        data = _corrupt_bytes(data, fault)
                    try:
                        etag = store.put_part(upload_id, int(part_number_str), data)
                    except KeyError:
                        self._send_s3_error(404, "NoSuchUpload", "Upload missing", key)
                        return
                    if copy_source:
                        root = ET.Element("CopyPartResult", xmlns=S3_XMLNS)
                        ET.SubElement(root, "LastModified").text = _iso_date(datetime.now(timezone.utc))
                        ET.SubElement(root, "ETag").text = etag
                        self._send(200, ET.tostring(root, encoding="utf-8", xml_declaration=True),
                                   headers={"ETag": etag})
                    else:
                        self._send(200, b"", headers={"ETag": etag})
                    return

                fault = store.consume_fault("put", bucket, key)
                if fault == "503":
                    self._send_s3_error(503, "ServiceUnavailable", "Injected PUT 503", key)
                    return
                if_none_match = self.headers.get("If-None-Match") == "*"
                copy_source = self.headers.get("x-amz-copy-source")
                if copy_source:
                    src_bucket, src_key = _parse_copy_source(copy_source)
                    src = store.get_object(src_bucket, src_key)
                    if src is None:
                        self._send_s3_error(404, "NoSuchKey", "Copy source missing", src_key)
                        return
                    payload = src.data
                    content_type = src.content_type
                else:
                    payload = body
                    content_type = self.headers.get("Content-Type", "application/octet-stream")
                if fault in ("truncate", "flip"):
                    payload = _corrupt_bytes(payload, fault)
                try:
                    obj = store.put_object(
                        bucket, key, payload, content_type, if_none_match=if_none_match
                    )
                except FileExistsError:
                    self._send_s3_error(412, "PreconditionFailed", "Object already exists", key)
                    return
                if copy_source:
                    root = ET.Element("CopyObjectResult", xmlns=S3_XMLNS)
                    ET.SubElement(root, "LastModified").text = _iso_date(obj.last_modified)
                    ET.SubElement(root, "ETag").text = obj.etag
                    self._send(200, ET.tostring(root, encoding="utf-8", xml_declaration=True),
                               headers={"ETag": obj.etag})
                else:
                    self._send(200, b"", headers={"ETag": obj.etag})

            def do_POST(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                body = self._read_body()
                if parsed.path == "/_faults":
                    try:
                        payload = json.loads(body.decode() or "{}")
                        rules_in = payload["faults"] if "faults" in payload else [payload]
                        created = []
                        for item in rules_in:
                            rule = store.add_fault(
                                op=item["op"],
                                prefix=item.get("prefix", ""),
                                mode=item["mode"],
                                count=item.get("count"),
                            )
                            created.append(rule.to_dict())
                    except (KeyError, ValueError, json.JSONDecodeError) as error:
                        self._send_json(400, {"error": str(error)})
                        return
                    self._send_json(201, {"faults": created})
                    return
                if parsed.path == "/_corrupt":
                    try:
                        payload = json.loads(body.decode() or "{}")
                        obj = store.corrupt_object(
                            payload["bucket"], payload["key"], payload["mode"]
                        )
                    except KeyError as error:
                        self._send_json(404, {"error": f"object not found: {error}"})
                        return
                    except (ValueError, json.JSONDecodeError) as error:
                        self._send_json(400, {"error": str(error)})
                        return
                    self._send_json(200, {
                        "size": len(obj.data),
                        "etag": obj.etag,
                        "sha256": hashlib.sha256(obj.data).hexdigest(),
                    })
                    return

                bucket, key, query = self._split_s3_path()
                if not bucket:
                    self._send_s3_error(400, "InvalidBucketName", "Bucket missing")
                    return
                if not key and "delete" in query:
                    self._handle_batch_delete(bucket, body)
                    return
                if "uploads" in query:
                    fault = store.consume_fault("put", bucket, key)
                    if fault == "503":
                        self._send_s3_error(503, "ServiceUnavailable", "Injected PUT 503", key)
                        return
                    upload = store.create_multipart(
                        bucket, key, self.headers.get("Content-Type", "application/octet-stream")
                    )
                    root = ET.Element("InitiateMultipartUploadResult", xmlns=S3_XMLNS)
                    ET.SubElement(root, "Bucket").text = bucket
                    ET.SubElement(root, "Key").text = key
                    ET.SubElement(root, "UploadId").text = upload.upload_id
                    self._send(200, ET.tostring(root, encoding="utf-8", xml_declaration=True))
                    return
                upload_id = (query.get("uploadId") or [None])[0]
                if upload_id:
                    fault = store.consume_fault("put", bucket, key)
                    if fault == "503":
                        self._send_s3_error(503, "ServiceUnavailable", "Injected PUT 503", key)
                        return
                    part_numbers: list[int] = []
                    if body.strip():
                        tree = ET.fromstring(body)
                        for elem in tree.iter():
                            if elem.tag.endswith("PartNumber") and elem.text:
                                part_numbers.append(int(elem.text.strip()))
                    if_none_match = self.headers.get("If-None-Match") == "*"
                    try:
                        obj = store.complete_multipart(
                            upload_id,
                            part_numbers,
                            if_none_match=if_none_match,
                            corrupt_mode=fault if fault in ("truncate", "flip") else None,
                        )
                    except KeyError:
                        self._send_s3_error(404, "NoSuchUpload", "Upload missing", key)
                        return
                    except FileExistsError:
                        self._send_s3_error(412, "PreconditionFailed", "Object already exists", key)
                        return
                    root = ET.Element("CompleteMultipartUploadResult", xmlns=S3_XMLNS)
                    ET.SubElement(root, "Location").text = f"/{bucket}/{key}"
                    ET.SubElement(root, "Bucket").text = bucket
                    ET.SubElement(root, "Key").text = key
                    ET.SubElement(root, "ETag").text = obj.etag
                    self._send(200, ET.tostring(root, encoding="utf-8", xml_declaration=True),
                               headers={"ETag": obj.etag})
                    return
                self._send_s3_error(400, "InvalidRequest", "Unsupported POST request", self.path)

            def do_DELETE(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                if parsed.path == "/_faults":
                    cleared = store.clear_faults()
                    self._send_json(200, {"cleared": cleared})
                    return
                bucket, key, query = self._split_s3_path()
                upload_id = (query.get("uploadId") or [None])[0]
                if upload_id:
                    store.abort_multipart(upload_id)
                    self._send(204, b"")
                    return
                if bucket and key:
                    store.delete_object(bucket, key)
                    self._send(204, b"")
                    return
                self._send(204, b"")

            def _handle_get_or_head(self, bucket: str, key: str, *, head_only: bool) -> None:
                fault = store.consume_fault("get", bucket, key)
                if fault == "503":
                    self._send_s3_error(503, "ServiceUnavailable", "Injected GET 503", key)
                    return
                obj = store.get_object(bucket, key)
                if obj is None:
                    if head_only:
                        self._send(404, b"", head_only=True)
                    else:
                        self._send_s3_error(404, "NoSuchKey", "Object not found", key)
                    return
                data = obj.data
                if not head_only and fault in ("truncate", "flip"):
                    data = _corrupt_bytes(data, fault)
                headers = {
                    "ETag": obj.etag,
                    "Last-Modified": _http_date(obj.last_modified),
                    "Accept-Ranges": "bytes",
                }
                range_header = self.headers.get("Range")
                if range_header and not head_only:
                    bounds = _parse_byte_range(range_header, len(data))
                    if bounds is None:
                        self._send_s3_error(416, "InvalidRange", "Invalid byte range", key)
                        return
                    start, end = bounds
                    sliced = data[start:end + 1]
                    headers["Content-Range"] = f"bytes {start}-{end}/{len(data)}"
                    self._send(206, sliced, obj.content_type, headers)
                    return
                self._send(200, data, obj.content_type, headers, head_only=head_only)

            def _handle_list_objects(self, bucket: str, query: dict[str, list[str]]) -> None:
                prefix = (query.get("prefix") or [""])[0]
                delimiter = (query.get("delimiter") or [""])[0]
                max_keys = int((query.get("max-keys") or ["1000"])[0])
                items = store.list_objects(bucket, prefix)
                root = ET.Element("ListBucketResult", xmlns=S3_XMLNS)
                ET.SubElement(root, "Name").text = bucket
                ET.SubElement(root, "Prefix").text = prefix
                ET.SubElement(root, "MaxKeys").text = str(max_keys)
                common_prefixes: list[str] = []
                contents: list[tuple[str, StoredObject]] = []
                seen_cp: set[str] = set()
                for key, obj in items:
                    if delimiter:
                        tail = key[len(prefix):]
                        if delimiter in tail:
                            cp = prefix + tail.split(delimiter, 1)[0] + delimiter
                            if cp not in seen_cp:
                                seen_cp.add(cp)
                                common_prefixes.append(cp)
                            continue
                    contents.append((key, obj))
                truncated = len(contents) > max_keys
                contents = contents[:max_keys]
                ET.SubElement(root, "KeyCount").text = str(len(contents) + len(common_prefixes))
                ET.SubElement(root, "IsTruncated").text = "true" if truncated else "false"
                for key, obj in contents:
                    entry = ET.SubElement(root, "Contents")
                    ET.SubElement(entry, "Key").text = key
                    ET.SubElement(entry, "LastModified").text = _iso_date(obj.last_modified)
                    ET.SubElement(entry, "ETag").text = obj.etag
                    ET.SubElement(entry, "Size").text = str(len(obj.data))
                    ET.SubElement(entry, "StorageClass").text = "STANDARD"
                for cp in sorted(common_prefixes):
                    node = ET.SubElement(root, "CommonPrefixes")
                    ET.SubElement(node, "Prefix").text = cp
                self._send(200, ET.tostring(root, encoding="utf-8", xml_declaration=True))

            def _handle_batch_delete(self, bucket: str, body: bytes) -> None:
                root = ET.Element("DeleteResult", xmlns=S3_XMLNS)
                if body.strip():
                    tree = ET.fromstring(body)
                    for elem in tree.iter():
                        if elem.tag.endswith("Key") and elem.text:
                            key = elem.text
                            store.delete_object(bucket, key)
                            deleted = ET.SubElement(root, "Deleted")
                            ET.SubElement(deleted, "Key").text = key
                self._send(200, ET.tostring(root, encoding="utf-8", xml_declaration=True))

        return Handler


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=9000)
    parser.add_argument("--data-dir", type=Path, default=None)
    parser.add_argument("--cert", type=Path, default=None)
    parser.add_argument("--key", type=Path, default=None)
    args = parser.parse_args()
    with S3FixtureServer(
        (args.host, args.port),
        data_dir=args.data_dir,
        certfile=args.cert,
        keyfile=args.key,
    ) as server:
        print(f"s3_fixture listening on {server.endpoint}", flush=True)
        threading.Event().wait()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
