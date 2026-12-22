"""Tests of runner/script_launch.py, mostly through its command line (#1657)."""

from __future__ import annotations

import base64
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
from typing import Any
import unittest
from unittest.mock import patch
import zipfile

RUNNER_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(RUNNER_DIR))

import script_exec  # noqa: E402
import script_launch  # noqa: E402

LAUNCHER = RUNNER_DIR / "script_launch.py"
HAS_DENO = shutil.which("deno") is not None
MARK = script_exec.OUTPUT_MARK.encode()
ERROR = script_exec.ERROR_MARK.encode()
# Nothing listens there, so an attempt to fetch anything fails.
NO_NETWORK = {"HTTP_PROXY": "http://127.0.0.1:9", "HTTPS_PROXY": "http://127.0.0.1:9"}


def wheel(files: dict[str, str | bytes]) -> bytes:
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, content in files.items():
            archive.writestr(name, content)
    return data.getvalue()


def npm(manifest: dict[str, Any], files: dict[str, str]) -> bytes:
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz") as archive:
        for name, content in {"package.json": json.dumps(manifest), **files}.items():
            member = tarfile.TarInfo(f"package/{name}")
            member.size = len(content.encode())
            archive.addfile(member, io.BytesIO(content.encode()))
    return data.getvalue()


def tar(*members: tuple[tarfile.TarInfo, bytes]) -> bytes:
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz") as archive:
        for member, content in members:
            member.size = len(content)
            archive.addfile(member, io.BytesIO(content))
    return data.getvalue()


def member(name: str, kind: bytes = tarfile.REGTYPE, link: str = "") -> tarfile.TarInfo:
    info = tarfile.TarInfo(name)
    info.type = kind
    info.linkname = link
    return info


def artifact(ecosystem: str, name: str, version: str, data: bytes) -> dict[str, Any]:
    return {
        "ecosystem": ecosystem,
        "name": name,
        "version": version,
        "digest": hashlib.sha256(data).hexdigest(),
        "data": base64.b64encode(data).decode(),
    }


def payload(source: str, **changes: Any) -> dict[str, Any]:
    return {
        "language": "python",
        "source": source,
        "effects": [],
        "bundled_app": False,
        "node": None,
        "input": {},
        "mock_models": None,
        "seconds": 30,
        "artifacts": [],
    } | changes


class LaunchTest(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.workdir = Path(folder.name) / "work"
        self.workdir.mkdir()

    def launch(
        self, body: dict[str, Any], *, mode: str = "stdin", digest: str | None = None,
        env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[bytes]:
        data = json.dumps(body).encode()
        if mode == "file":
            (self.workdir / "payload.json").write_bytes(data)
        return subprocess.run(
            [
                sys.executable, "-I", "-B", str(LAUNCHER), str(self.workdir),
                digest or hashlib.sha256(data).hexdigest(), mode,
            ],
            input=data if mode == "stdin" else b"",
            capture_output=True,
            env={"PATH": os.environ["PATH"], **NO_NETWORK, **(env or {})},
            timeout=60,
        )

    def output(self, body: dict[str, Any], **options: Any) -> Any:
        done = self.launch(body, **options)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(done.stdout.startswith(MARK), done.stdout)
        self.assertNotIn(ERROR, done.stdout)
        return json.loads(done.stdout.removeprefix(MARK))

    def failure(self, body: dict[str, Any], **options: Any) -> str:
        done = self.launch(body, **options)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn(ERROR, done.stdout)
        return done.stdout.rpartition(ERROR)[2].decode()

    def test_the_payload_arrives_on_stdin_or_as_a_file_that_goes(self) -> None:
        body = payload("import sys; print(sys.stdin.read())", input={"n": [1, None, "é"]})
        self.assertEqual(self.output(body), {"n": [1, None, "é"]})
        self.assertEqual(self.output(body, mode="file"), {"n": [1, None, "é"]})
        self.assertFalse(self.workdir.exists())

    def test_null_is_an_answer_and_an_input(self) -> None:
        body = payload("import sys; assert sys.stdin.read() == 'null'; print('null')", input=None)
        self.assertIsNone(self.output(body))

    def test_a_changed_payload_does_not_run(self) -> None:
        body = payload("print(1)")
        self.assertIn("did not arrive", self.failure(body, digest="0" * 64))

    def test_a_failing_script_is_a_whole_frame(self) -> None:
        body = payload("import sys; print('part'); sys.exit('no such invoice')")
        self.assertIn("no such invoice", self.failure(body))
        # Its own 124 is not the time limit.
        self.assertTrue(self.failure(payload("raise SystemExit(124)")).startswith("124\n"))

    def test_the_time_limit_has_its_own_exit_code(self) -> None:
        started = time.monotonic()
        done = self.launch(payload("import time; time.sleep(30)", seconds=1))
        self.assertEqual(done.returncode, script_launch.TIMED_OUT, done.stderr)
        self.assertLess(time.monotonic() - started, 15)

    def test_only_a_script_with_effects_sees_the_proxy(self) -> None:
        source = (
            "import json, os\n"
            "print(json.dumps(sorted(k for k in os.environ if 'PROXY' in k.upper() or 'SECRET' in k)))"
        )
        self.assertEqual(self.output(payload(source), env={"SECRET": "x"}), [])
        seen = self.output(payload(source, effects=["records:read"]), env={"SECRET": "x"})
        self.assertEqual(seen, ["HTTPS_PROXY", "HTTP_PROXY"])

    def test_the_node_and_mocked_models_reach_the_sdk(self) -> None:
        source = (
            "import aidash, json, os\n"
            "print(json.dumps([os.environ['AIDASH_NODE'], aidash.model.generate('m@1', 'x'), aidash.model.generate('m@1', 'y')]))"
        )
        body = payload(
            source, node="calm-river", effects=["model:m@1"], mock_models={"m@1": ["first", {"n": 2}]}
        )
        self.assertEqual(self.output(body), ["calm-river", "first", {"n": 2}])

    def test_wheels_are_importable_and_removed_afterwards(self) -> None:
        body = payload(
            "import json, data_only, pkg.inner; print(json.dumps([pkg.inner.N, data_only.N]))",
            artifacts=[
                artifact("pypi", "pkg", "1.0", wheel({"pkg/__init__.py": "", "pkg/inner.py": "N = 4"})),
                artifact("pypi", "data-only", "2.0", wheel({"data_only-2.0.data/purelib/data_only.py": "N = 5"})),
            ],
        )
        self.assertEqual(self.output(body), [4, 5])
        self.assertEqual(list(self.workdir.iterdir()), [])

    def test_a_dependency_that_differs_from_its_digest_does_not_run(self) -> None:
        changed = artifact("pypi", "pkg", "1.0", wheel({"pkg.py": "N = 4"})) | {"digest": "0" * 64}
        self.assertIn("pkg@1.0 does not match its digest", self.failure(payload("print(1)", artifacts=[changed])))

    def test_unsafe_wheels_are_refused(self) -> None:
        link = zipfile.ZipInfo("pkg/link")
        link.external_attr = (stat.S_IFLNK | 0o777) << 16
        linked = io.BytesIO()
        with zipfile.ZipFile(linked, "w") as archive:
            archive.writestr(link, "/etc/passwd")
        cases = {
            "../escaped.py": wheel({"../escaped.py": "x"}),
            "a/../../escaped.py": wheel({"a/../../escaped.py": "x"}),
            "/escaped.py": wheel({"/escaped.py": "x"}),
            "back\\slash": wheel({"back\\slash.py": "x"}),
            "a link": linked.getvalue(),
            "no archive": b"not a zip file",
            "a cut archive": wheel({"pkg.py": "x" * 4096})[:-40],
        }
        for name, data in cases.items():
            with self.subTest(name):
                reason = self.failure(payload("print(1)", artifacts=[artifact("pypi", "pkg", "1.0", data)]))
                self.assertIn("dependency pkg@1.0 cannot be", reason)
                self.assertFalse((self.workdir.parent / "escaped.py").exists())
                self.assertEqual(list(self.workdir.iterdir()), [])

    def test_unsafe_npm_packages_are_refused(self) -> None:
        cases = {
            "parent": tar((member("package/../../escaped.js"), b"x")),
            "absolute": tar((member("/package/escaped.js"), b"x")),
            "symlink": tar((member("package/link", tarfile.SYMTYPE, "/etc/passwd"), b"")),
            "hard link": tar((member("package/link", tarfile.LNKTYPE, "../../x"), b"")),
            "device": tar((member("package/null", tarfile.CHRTYPE), b"")),
            "no gzip": b"plain",
            "no package.json": tar((member("package/index.js"), b"x")),
        }
        for name, data in cases.items():
            with self.subTest(name):
                body = payload("1", language="typescript", artifacts=[artifact("npm", "pkg", "1.0.0", data)])
                self.assertIn("dependency pkg@1.0.0 cannot be", self.failure(body))
                self.assertFalse((self.workdir.parent / "escaped.js").exists())

    def test_the_limits_count_all_dependencies_together(self) -> None:
        def prepare(*archives: bytes) -> None:
            shutil.rmtree(self.workdir)
            self.workdir.mkdir()
            script_launch.prepare_dependencies(
                "python",
                [artifact("pypi", f"p{i}", "1", data) for i, data in enumerate(archives)],
                self.workdir,
                script_exec.SDK_TS_IMPORT_MAP,
            )

        half, few = wheel({"a": b"\0" * 600}), wheel({f"{i}": "" for i in range(3)})
        with patch.object(script_launch, "MAX_UNPACKED_BYTES", 1000):
            prepare(half)
            with self.assertRaisesRegex(script_launch.LaunchError, "p1@1 .*too many bytes"):
                prepare(half, half)
        with patch.object(script_launch, "MAX_ENTRIES", 5):
            prepare(few)
            with self.assertRaisesRegex(script_launch.LaunchError, "p1@1 .*too many files"):
                prepare(few, few)
        self.assertEqual(script_launch.MAX_UNPACKED_BYTES, 128 << 20)
        self.assertEqual(script_launch.MAX_ENTRIES, 20_000)

    def test_an_npm_stream_that_never_ends_is_refused(self) -> None:
        # A long-name header claims more than any package holds.
        header = member("package/x", tarfile.GNUTYPE_LONGNAME)
        header.size = 8 << 30
        data = gzip.compress(header.tobuf(tarfile.GNU_FORMAT) + b"\0" * 5000)
        with patch.object(script_launch, "MAX_UNPACKED_BYTES", 1000):
            with self.assertRaisesRegex(script_launch.LaunchError, "too many bytes"):
                script_launch.unpack_npm(io.BytesIO(data), self.workdir / "p", script_launch._Budget())

    def test_the_runner_and_the_launcher_agree(self) -> None:
        # `script/tests.rs` builds these payloads and reads these frames.
        golden = json.loads((RUNNER_DIR / "fixtures" / "script-launch.json").read_text())
        for name, frame in (("run", 0), ("test", 1)):
            with self.subTest(name):
                sent = golden[f"{name}_payload"].encode()
                done = subprocess.run(
                    [sys.executable, "-I", "-B", str(LAUNCHER), str(self.workdir),
                     hashlib.sha256(sent).hexdigest(), "stdin"],
                    input=sent, capture_output=True, env={"PATH": os.environ["PATH"]}, timeout=60,
                )
                self.assertEqual(done.returncode, golden["frames"][frame]["exit"], done.stderr)
                self.assertEqual(
                    json.loads(done.stdout.removeprefix(MARK)), golden["frames"][frame]["output"]
                )
        for frame in golden["frames"]:
            of = frame["of"]
            self.assertEqual(
                script_exec.frame_output(
                    of["stdout"].encode(), exit_code=of["exit_code"],
                    stderr=of["stderr"].encode(), overflow=of["overflow"],
                ).decode(),
                frame["stdout"],
            )

    @unittest.skipUnless(HAS_DENO, "deno is not installed locally")
    def test_typescript_resolves_declared_packages_without_a_network(self) -> None:
        artifacts = [
            artifact("npm", "esm-a", "1.2.0", npm(
                {"name": "esm-a", "version": "1.2.0", "type": "module",
                 "exports": {".": "./index.js", "./sub": "./sub.js"},
                 "dependencies": {"cjs-b": "^2.0.0"},
                 "optionalDependencies": {"absent": "*"}, "peerDependencies": {"absent-peer": "*"}},
                {"index.js": "import b from 'cjs-b'; export const a = 'a+' + b.b;", "sub.js": "export const s = 5;"},
            )),
            artifact("npm", "cjs-b", "2.0.1", npm(
                {"name": "cjs-b", "version": "2.0.1", "main": "main.js"},
                {"main.js": "module.exports = { b: 'b' + require('./deep/h') };", "deep/h.js": "module.exports = 'H';"},
            )),
            artifact("npm", "JSONThing", "1.0.0", npm(
                {"name": "JSONThing", "version": "1.0.0"}, {"index.js": "module.exports = 9;"},
            )),
            artifact("jsr", "@std/calc", "0.5.0", npm(
                {"name": "@jsr/std__calc", "version": "0.5.0", "type": "module",
                 "exports": {".": {"default": "./_dist/mod.js"}, "./sub": {"default": "./_dist/sub.js"}}},
                {"_dist/mod.js": "export const c = 'c';", "_dist/sub.js": "export const q = 3;"},
            )),
        ]
        source = (
            "import { help } from 'aidash';\n"
            "import { a } from 'esm-a';\n"
            "import { s } from 'esm-a/sub';\n"
            "import b from 'npm:cjs-b@2.0.1';\n"
            "import thing from 'JSONThing';\n"
            "import { c } from '@std/calc';\n"
            "import { c as c2 } from 'jsr:@std/calc@0.5.0';\n"
            "import { q } from 'jsr:@std/calc/sub';\n"
            "import { q as q2 } from 'jsr:@std/calc@0.5.0/sub';\n"
            "console.log(JSON.stringify([a, s, b.b, thing, c, c2, q, q2, help('effects').length > 3]));\n"
        )
        body = payload(source, language="typescript", artifacts=artifacts)
        self.assertEqual(self.output(body), ["a+bH", 5, "bH", 9, "c", "c", 3, 3, True])

    @unittest.skipUnless(HAS_DENO, "deno is not installed locally")
    def test_typescript_needs_every_package_declared(self) -> None:
        needy = npm({"name": "needy", "version": "1.0.0", "dependencies": {"other": "1"}}, {"index.js": ""})
        body = payload("import 'needy';", language="typescript", artifacts=[artifact("npm", "needy", "1.0.0", needy)])
        self.assertIn("needs other, which the tool does not declare", self.failure(body))
        body = payload("import 'left-pad'; console.log(1);", language="typescript")
        self.assertIn("left-pad", self.failure(body))


if __name__ == "__main__":
    unittest.main()
