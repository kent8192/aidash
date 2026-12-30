"""Starts one Script tool inside the sandbox the Runner made for it (#1657).

    python3 -I -B script_launch.py WORKDIR SHA256 (stdin | file)

The Runner hands over one JSON payload, on stdin or as `WORKDIR/payload.json`,
and its SHA-256. This program unpacks the payload's dependency files into
`WORKDIR/deps` and runs the script through `script_exec.run_sandbox_request`.

Exit codes: 0 when stdout holds a whole `script_exec` frame, of a success or of
a failure, and 124 when the script reached its time limit. Anything else means
that the launcher itself did not work. A failure's frame names its reason.
"""

from __future__ import annotations

import base64
import gzip
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import stat
import sys
import tarfile
import tempfile
import time
from types import ModuleType
from typing import Any, BinaryIO, Callable, Iterator, Mapping
import zipfile
import zlib

# The same limits the server applies when it registers a version
# (aidash-integrations `script_packages/archive.rs`), over all dependencies.
MAX_UNPACKED_BYTES = 128 * 1024 * 1024
MAX_ENTRIES = 20_000
MAX_PAYLOAD_BYTES = 32 * 1024 * 1024
TIMED_OUT = 124
_CHUNK_BYTES = 64 * 1024
_KEPT_ENV = ("PATH", "HOME", "LANG", "DENO_DIR")
_PROXY_ENV = ("HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy", "NO_PROXY")
_DEFAULT_DENO_DIR = "/opt/aidash/deno-cache"
_NPM_REGISTRY = "registry.npmjs.org"
_JSR_REGISTRY = "npm.jsr.io"


# What a damaged archive raises, or two packages whose paths exclude each other.
_DAMAGED = (
    tarfile.TarError,
    zipfile.BadZipFile,
    zlib.error,
    EOFError,
    OSError,
    ValueError,
    RuntimeError,
)


class LaunchError(Exception):
    """Why the script did not start."""


def _load_script_exec() -> ModuleType:
    # `python3 -I` leaves this directory off sys.path, and it holds programs whose
    # names a script's own imports may use.
    path = Path(__file__).resolve().parent / "script_exec.py"
    spec = importlib.util.spec_from_file_location("script_exec", path)
    if spec is None or spec.loader is None:
        raise ImportError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class _Budget:
    """What all dependency files of one script may still unpack to."""

    def __init__(self) -> None:
        self.bytes = MAX_UNPACKED_BYTES
        self.entries = MAX_ENTRIES

    def entry(self) -> None:
        self.entries -= 1
        if self.entries < 0:
            raise LaunchError("it holds too many files")

    def take(self, count: int) -> None:
        self.bytes -= count
        if self.bytes < 0:
            raise LaunchError("it unpacks to too many bytes")


class _Bounded:
    """Reads an unpacked stream and refuses one that never ends: tar headers
    and skipped files cost memory and time without counting as contents."""

    def __init__(self, source: BinaryIO, limit: int) -> None:
        self._source = source
        self._left = limit

    def read(self, size: int = -1) -> bytes:
        wanted = self._left + 1 if size < 0 else min(size, self._left + 1)
        data = self._source.read(wanted)
        self._left -= len(data)
        if self._left < 0:
            raise LaunchError("it unpacks to too many bytes")
        return data


def _parts(name: str) -> list[str]:
    """An archive entry's path as components below the package."""
    if (
        not name
        or name.startswith("/")
        or "\\" in name
        or "\0" in name
        or ".." in name.split("/")
    ):
        raise LaunchError("it holds a path outside the package")
    return [part for part in name.split("/") if part not in ("", ".")]


def _write(target: Path, source: BinaryIO, size: int, budget: _Budget) -> None:
    budget.take(size)
    target.parent.mkdir(parents=True, exist_ok=True)
    written = 0
    # Nothing here ever makes a link, so no component of `target` is one.
    with open(target, "wb") as output:
        while chunk := source.read(_CHUNK_BYTES):
            written += len(chunk)
            if written > size:
                raise LaunchError("it is damaged")
            output.write(chunk)
    if written != size:
        raise LaunchError("it is damaged")


def _wheel_path(parts: list[str]) -> list[str]:
    """Where an installer puts a wheel's file: `NAME.data/purelib` and `platlib`
    are the package directory itself."""
    if len(parts) > 2 and parts[0].endswith(".data") and parts[1] in ("purelib", "platlib"):
        return parts[2:]
    return parts


def unpack_wheel(archive: BinaryIO, directory: Path, budget: _Budget) -> None:
    with zipfile.ZipFile(archive) as wheel:
        for info in wheel.infolist():
            budget.entry()
            # `filename` is already cut at a NUL.
            parts = _parts(info.orig_filename)
            kind = stat.S_IFMT(info.external_attr >> 16)
            if kind not in (0, stat.S_IFREG, stat.S_IFDIR):
                raise LaunchError("it holds a link")
            if info.flag_bits & 1:
                raise LaunchError("it is encrypted")
            if info.is_dir() or not parts:
                continue
            with wheel.open(info) as source:
                _write(directory.joinpath(*_wheel_path(parts)), source, info.file_size, budget)


def unpack_npm(archive: BinaryIO, directory: Path, budget: _Budget) -> None:
    """Unpacks an npm package without its one leading directory."""
    directory.mkdir(parents=True, exist_ok=True)
    unpacked = _Bounded(gzip.GzipFile(fileobj=archive), MAX_UNPACKED_BYTES * 2)
    with tarfile.open(fileobj=unpacked, mode="r|") as package:
        for member in package:
            budget.entry()
            parts = _parts(member.name)
            if member.isdir():
                continue
            if not member.isreg() or member.issparse():
                raise LaunchError("it holds a link or a special file")
            if len(parts) < 2:
                raise LaunchError("it holds a file outside its package directory")
            source = package.extractfile(member)
            assert source is not None
            _write(directory.joinpath(*parts[1:]), source, member.size, budget)


def _npm_name(ecosystem: str, name: str) -> str:
    if ecosystem == "npm":
        return name
    # JSR's npm registry serves `@scope/name` as `@jsr/scope__name`.
    scope, _, package = name.removeprefix("@").partition("/")
    if not scope or not package:
        raise LaunchError("a JSR package is named @scope/name")
    return f"@jsr/{scope}__{package}"


def _cache_folder(npm_name: str) -> str:
    if npm_name == npm_name.lower():
        return npm_name
    # Deno's own encoding for names that a case-insensitive disk would merge.
    encoded = base64.b32encode(npm_name.encode()).decode().rstrip("=").lower()
    return f"_{encoded}"


def _names(value: Any) -> dict[str, str]:
    if not isinstance(value, dict):
        return {}
    return {k: v for k, v in value.items() if isinstance(k, str) and isinstance(v, str)}


def _dependency_name(alias: str, wanted: str) -> str:
    """The package a `dependencies` entry means: `"a": "npm:b@1"` means `b`."""
    if not wanted.startswith("npm:"):
        return alias
    target = wanted.removeprefix("npm:")
    at = target.find("@", 1)
    return target if at < 0 else target[:at]


def _release(npm_name: str, version: str, manifest: Mapping[str, Any], known: set[str]) -> dict[str, Any]:
    """The registry's record of one release, limited to what the tool declares.
    Nothing can be fetched later, so a package that is not there stays absent."""

    def present(entries: Mapping[str, str]) -> dict[str, str]:
        return {k: v for k, v in entries.items() if _dependency_name(k, v) in known}

    optional = _names(manifest.get("optionalDependencies"))
    required = {
        k: v for k, v in _names(manifest.get("dependencies")).items() if k not in optional
    }
    missing = sorted(
        _dependency_name(k, v) for k, v in required.items() if _dependency_name(k, v) not in known
    )
    if missing:
        raise LaunchError(f"it needs {', '.join(missing)}, which the tool does not declare")
    release: dict[str, Any] = {
        "version": version,
        "dist": {"tarball": f"https://{_NPM_REGISTRY}/{npm_name}/-/{version}.tgz"},
        "dependencies": required | present(optional),
        "optionalDependencies": present(optional),
        "peerDependencies": present(_names(manifest.get("peerDependencies"))),
    }
    if "bin" in manifest:
        release["bin"] = manifest["bin"]
    return release


def _jsr_subpaths(manifest: Mapping[str, Any]) -> list[str]:
    exports = manifest.get("exports")
    if not isinstance(exports, dict):
        return []
    return [key[1:] for key in exports if key.startswith("./") and "*" not in key]


def _specifiers(
    ecosystem: str, name: str, npm_name: str, version: str, manifest: Mapping[str, Any]
) -> dict[str, str]:
    """How a script may write the import of one declared package. Deno itself
    resolves `npm:` from the prepared cache."""
    pinned = f"{npm_name}@{version}"
    imports = {name: f"npm:{pinned}", f"{name}/": f"npm:/{pinned}/"}
    if ecosystem == "jsr":
        # `jsr:` would ask the registry. An import map matches such a specifier
        # only as a whole, so each exported path is listed.
        for written in (f"jsr:{name}", f"jsr:{name}@{version}"):
            imports[written] = f"npm:{pinned}"
            for path in _jsr_subpaths(manifest):
                imports[written + path] = f"npm:/{pinned}{path}"
    return imports


def _sdk_imports(sdk_map: Path) -> dict[str, str]:
    """The image's own import map with absolute targets: `script_exec` uses the
    dependencies' map instead of it, so that one must name the SDK too."""
    if not sdk_map.is_file():
        return {}
    imports = json.loads(sdk_map.read_text(encoding="utf-8")).get("imports", {})
    return {
        name: (sdk_map.parent / target).resolve().as_uri() if target.startswith(".") else target
        for name, target in imports.items()
    }


def _named(artifact: Mapping[str, Any]) -> str:
    return f"{artifact['name']}@{artifact['version']}"


def _unpacked(
    artifact: Mapping[str, Any],
    unpack: Callable[[BinaryIO, Path, _Budget], None],
    directory: Path,
    budget: _Budget,
) -> None:
    path = Path(artifact["file"])
    try:
        with open(path, "rb") as archive:
            unpack(archive, directory, budget)
    except LaunchError as error:
        raise LaunchError(f"dependency {_named(artifact)} cannot be used: {error}") from error
    except _DAMAGED as error:
        raise LaunchError(f"dependency {_named(artifact)} cannot be unpacked: {error}") from error
    finally:
        path.unlink(missing_ok=True)


def _files(artifacts: list[Mapping[str, Any]], directory: Path) -> Iterator[dict[str, Any]]:
    """Moves each archive to disk and checks its digest once more."""
    directory.mkdir()
    for index, artifact in enumerate(artifacts):
        try:
            data = base64.b64decode(artifact["data"], validate=True)
        except ValueError as error:
            raise LaunchError(f"dependency {_named(artifact)} is not base64") from error
        if hashlib.sha256(data).hexdigest() != artifact["digest"]:
            raise LaunchError(f"dependency {_named(artifact)} does not match its digest")
        path = directory / str(index)
        path.write_bytes(data)
        yield {**{k: artifact[k] for k in ("ecosystem", "name", "version")}, "file": str(path)}


def prepare_dependencies(
    language: str, artifacts: list[Mapping[str, Any]], workdir: Path, sdk_map: Path
) -> Path:
    """Builds the `deps_dir` that `script_exec` expects for `language`."""
    deps = workdir / "deps"
    deps.mkdir()
    budget = _Budget()
    archives = list(_files(artifacts, workdir / "archives"))
    if language == "python":
        for artifact in archives:
            _unpacked(artifact, unpack_wheel, deps, budget)
        return deps
    if language != "typescript":
        raise LaunchError(f"{language} scripts take no dependencies")
    # Deno resolves packages by their names and metadata alone, so its cache is
    # laid out as if it had fetched each declared release itself.
    names = {_npm_name(a["ecosystem"], a["name"]) for a in archives}
    imports = _sdk_imports(sdk_map)
    for artifact in archives:
        npm_name = _npm_name(artifact["ecosystem"], artifact["name"])
        version = artifact["version"]
        registry = _JSR_REGISTRY if npm_name.startswith("@jsr/") else _NPM_REGISTRY
        package = deps / "deno-cache" / "npm" / registry / _cache_folder(npm_name)
        _unpacked(artifact, unpack_npm, package / version, budget)
        try:
            manifest = json.loads((package / version / "package.json").read_bytes())
            if not isinstance(manifest, dict):
                raise ValueError("package.json is not an object")
            release = _release(npm_name, version, manifest, names)
        except (OSError, ValueError, LaunchError) as error:
            raise LaunchError(f"dependency {_named(artifact)} cannot be used: {error}") from error
        (package / "registry.json").write_text(
            json.dumps(
                {
                    "name": npm_name,
                    "versions": {version: release},
                    "dist-tags": {"latest": version},
                }
            ),
            encoding="utf-8",
        )
        imports.update(
            _specifiers(artifact["ecosystem"], artifact["name"], npm_name, version, manifest)
        )
    (deps / "import_map.json").write_text(json.dumps({"imports": imports}), encoding="utf-8")
    return deps


def read_payload(source: BinaryIO, digest: str) -> dict[str, Any]:
    data = source.read(MAX_PAYLOAD_BYTES + 1)
    if hashlib.sha256(data).hexdigest() != digest:
        raise LaunchError("the script did not arrive as it was sent")
    payload = json.loads(data)
    if not isinstance(payload, dict):
        raise LaunchError("the script did not arrive as it was sent")
    return payload


def child_environment(environ: Mapping[str, str], effects: list[str]) -> dict[str, str]:
    """What the script may see. A pure script gets no way to the network."""
    names = _KEPT_ENV + (_PROXY_ENV if effects else ())
    env = {name: environ[name] for name in names if environ.get(name)}
    env.setdefault("DENO_DIR", _DEFAULT_DENO_DIR)
    return env


def launch(workdir: Path, digest: str, source: BinaryIO, script_exec: ModuleType) -> int:
    started = time.monotonic()
    payload = read_payload(source, digest)
    seconds = payload["seconds"]
    effects = payload["effects"]
    request: dict[str, Any] = {
        "kind": "script",
        "language": payload["language"],
        "source": payload["source"],
        "effects": effects,
        "bundled_app": payload["bundled_app"],
        "input": payload["input"],
    }
    for name in ("node", "mock_models"):
        if payload.get(name) is not None:
            request[name] = payload[name]
    if payload["artifacts"]:
        request["deps_dir"] = str(
            prepare_dependencies(
                payload["language"], payload["artifacts"], workdir, script_exec.SDK_TS_IMPORT_MAP
            )
        )
    payload.clear()
    left = seconds - (time.monotonic() - started)
    if left <= 0:
        return TIMED_OUT
    request["timeout_seconds"] = left
    # The script's own files go where the Runner removes everything.
    tempfile.tempdir = str(workdir)
    code = script_exec.run_sandbox_request(request, child_environment(os.environ, effects))
    # A script may exit with 124 itself, before its time is over.
    return TIMED_OUT if code == TIMED_OUT and time.monotonic() - started >= seconds else 0


def main(arguments: list[str]) -> int:
    if len(arguments) != 3 or arguments[2] not in ("stdin", "file"):
        print("usage: script_launch.py WORKDIR SHA256 (stdin | file)", file=sys.stderr)
        return 2
    workdir = Path(arguments[0])
    script_exec = _load_script_exec()
    try:
        if arguments[2] == "stdin":
            return launch(workdir, arguments[1], sys.stdin.buffer, script_exec)
        staged = workdir / "payload.json"
        with open(staged, "rb") as source:
            staged.unlink()
            return launch(workdir, arguments[1], source, script_exec)
    except LaunchError as error:
        sys.stdout.buffer.write(
            script_exec.frame_output(b"", exit_code=1, stderr=str(error).encode("utf-8", "replace"))
        )
        sys.stdout.buffer.flush()
        return 0
    finally:
        for name in ("deps", "archives"):
            shutil.rmtree(workdir / name, ignore_errors=True)
        if arguments[2] == "file":
            shutil.rmtree(workdir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
