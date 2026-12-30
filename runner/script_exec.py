r"""Sandboxed execution wrapper for registered Script tools (#1657).

Runs Python (`python3 -I`), shell (`/bin/sh`), and TypeScript/Deno scripts with:
- Duty-script framing (`\\x1eaidash-duty-script-output\\n` / `\\x1eaidash-duty-script-error `),
- 8 MiB stdout cap (overflow emits an error frame within the cap so the collector
  never truncates the error marker),
- existing command timeout (600 s default),
- JSON validation on stdin and stdout,
- zero runtime downloads,
- zero Deno permissions when `effects` is empty (`pure`), and minimal
  `--allow-net` / `--allow-env` flags when non-empty,
- explicit rejection of `shell` for app-bundled Script tools.
"""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
from typing import Any, Mapping, Sequence
from urllib.parse import urlparse

OUTPUT_MARK = "\x1eaidash-duty-script-output\n"
ERROR_MARK = "\x1eaidash-duty-script-error "
MAX_OUTPUT_BYTES = 8 * 1024 * 1024
DEFAULT_TIMEOUT_SECONDS = 600.0
STDERR_TAIL_BYTES = 2000
DEFAULT_API_HOST = "api.aidash.internal"
ALLOWED_DENO_ENV_VARS = (
    "HTTP_PROXY",
    "NO_PROXY",
    "AIDASH_API_URL",
    "AIDASH_APP_TOKEN",
    "AIDASH_NODE",
    "AIDASH_SDK_MOCK_MODELS",
)
SUPPORTED_LANGUAGES = frozenset({"python", "shell", "typescript"})
_READ_CHUNK_BYTES = 64 * 1024

_RUNNER_DIR = Path(__file__).resolve().parent
SDK_PYTHON_DIR = _RUNNER_DIR / "sdk" / "python"
SDK_TS_IMPORT_MAP = _RUNNER_DIR / "sdk" / "ts" / "import_map.json"
SDK_BIN_DIR = _RUNNER_DIR / "sdk" / "bin"

# Passed to `python -I -c` so isolated mode still ignores ambient PYTHONPATH
# and user site-packages while explicitly loading only trusted SDK/pre-fetched paths.
_PYTHON_BOOTSTRAP = (
    "import runpy, sys\n"
    "script = sys.argv[1]\n"
    "for extra in reversed(sys.argv[2:]):\n"
    "    if extra not in sys.path:\n"
    "        sys.path.insert(0, extra)\n"
    "sys.argv = [script]\n"
    "runpy.run_path(script, run_name='__main__')\n"
)


@dataclass(frozen=True)
class ScriptResult:
    """Outcome of executing one Script tool invocation."""

    exit_code: int
    stdout: bytes
    stderr: bytes
    framed: bytes
    output: Any = None
    overflow: bool = False
    timed_out: bool = False
    error: str | None = None


def _proxy_net_entry(proxy_url: str | None) -> str | None:
    if not proxy_url:
        return None
    candidate = proxy_url.strip()
    if not candidate:
        return None
    parsed = urlparse(candidate if "://" in candidate else f"http://{candidate}")
    host = parsed.hostname
    if not host:
        return None
    formatted_host = f"[{host}]" if ":" in host else host
    try:
        port = parsed.port
    except ValueError:
        return None
    return f"{formatted_host}:{port}" if port is not None else formatted_host


def build_deno_args(
    script_path: str,
    effects: Sequence[str],
    *,
    deno_executable: str = "deno",
    proxy_url: str | None = None,
    import_map: str | None = None,
) -> list[str]:
    """Construct the Deno command line for a TypeScript Script tool."""
    args = [deno_executable, "run", "--no-remote", "--no-prompt", "--cached-only"]
    if import_map:
        args.extend(["--import-map", import_map])
    if effects:
        allow_net = [DEFAULT_API_HOST]
        proxy_entry = _proxy_net_entry(proxy_url)
        if proxy_entry and proxy_entry not in allow_net:
            allow_net.append(proxy_entry)
        args.append(f"--allow-net={','.join(allow_net)}")
        args.append(f"--allow-env={','.join(ALLOWED_DENO_ENV_VARS)}")
    args.append(script_path)
    return args


def build_python_args(
    script_path: str,
    *,
    python_executable: str | None = None,
    sdk_python_dir: str | None = None,
    deps_dir: str | None = None,
) -> list[str]:
    """Construct the isolated `python -I` command line for a Python Script tool."""
    executable = python_executable or sys.executable
    extra_paths: list[str] = []
    if deps_dir:
        extra_paths.append(deps_dir)
    if sdk_python_dir:
        extra_paths.append(sdk_python_dir)
    # `-I` ignores PYTHONDONTWRITEBYTECODE, and compiled files beside the SDK
    # would become changes of the Task's own files.
    return [executable, "-I", "-B", "-c", _PYTHON_BOOTSTRAP, script_path, *extra_paths]


def frame_output(
    stdout: bytes,
    *,
    exit_code: int,
    stderr: bytes = b"",
    overflow: bool = False,
) -> bytes:
    """Frame script output using the exact Duty script wire markers."""
    mark = OUTPUT_MARK.encode("utf-8")
    if overflow:
        err = (
            f"\n{ERROR_MARK}{exit_code or 1}\n"
            f"script stdout exceeded {MAX_OUTPUT_BYTES} byte limit\n"
        ).encode("utf-8")
        return mark + err
    if exit_code == 0:
        return mark + stdout[:MAX_OUTPUT_BYTES]
    tail = stderr[-STDERR_TAIL_BYTES:]
    suffix = f"\n{ERROR_MARK}{exit_code}\n".encode("utf-8") + tail
    max_stdout = max(0, MAX_OUTPUT_BYTES - len(mark) - len(suffix))
    return mark + stdout[:max_stdout] + suffix


def _error_result(message: str, *, exit_code: int = 1, stdout: bytes = b"", stderr: bytes = b"", overflow: bool = False, timed_out: bool = False) -> ScriptResult:
    detail = message.encode("utf-8", errors="replace")
    combined_stderr = stderr if stderr else detail
    framed = frame_output(
        stdout,
        exit_code=exit_code,
        stderr=combined_stderr,
        overflow=overflow,
    )
    return ScriptResult(
        exit_code=exit_code,
        stdout=stdout,
        stderr=combined_stderr,
        framed=framed,
        output=None,
        overflow=overflow,
        timed_out=timed_out,
        error=message,
    )


def _kill_process_group(proc: subprocess.Popen[bytes]) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except OSError:
        try:
            proc.kill()
        except OSError:
            pass


def _build_child_env(
    *,
    language: str,
    base_env: Mapping[str, str] | None,
    api_url: str | None,
    app_token: str | None,
    node: str | None,
    proxy_url: str | None,
    no_proxy: str | None,
    mock_models_raw: str | None,
    mock_state_file: str | None,
    deno_dir: str | None,
    deps_dir: str | None,
    sdk_python_dir: str | None,
) -> dict[str, str]:
    env: dict[str, str] = {}
    if base_env is not None:
        env.update({str(k): str(v) for k, v in base_env.items()})
    else:
        for key in ("PATH", "HOME", "LANG", "DENO_DIR"):
            if key in os.environ:
                env[key] = os.environ[key]

    # Ensure `aidash` CLI is reachable inside shell scripts.
    path_parts = [str(SDK_BIN_DIR)]
    if env.get("PATH"):
        path_parts.append(env["PATH"])
    env["PATH"] = os.pathsep.join(path_parts)

    if language == "python":
        py_parts: list[str] = []
        if deps_dir:
            py_parts.append(deps_dir)
        if sdk_python_dir:
            py_parts.append(sdk_python_dir)
        if py_parts:
            env["PYTHONPATH"] = os.pathsep.join(py_parts)

    if deno_dir:
        env["DENO_DIR"] = deno_dir
    elif language == "typescript" and deps_dir:
        candidate = Path(deps_dir) / "deno-cache"
        if candidate.is_dir():
            env["DENO_DIR"] = str(candidate)

    if api_url:
        env["AIDASH_API_URL"] = api_url
    if app_token:
        env["AIDASH_APP_TOKEN"] = app_token
    if node:
        env["AIDASH_NODE"] = node
    if proxy_url:
        env["HTTP_PROXY"] = proxy_url
    if no_proxy:
        env["NO_PROXY"] = no_proxy
    if mock_models_raw is not None:
        env["AIDASH_SDK_MOCK_MODELS"] = mock_models_raw
    if mock_state_file:
        env["AIDASH_SDK_MOCK_STATE_FILE"] = mock_state_file
    return env


def _validate_stdin_json(stdin_text: str) -> str | None:
    if not stdin_text:
        return "script stdin must be valid JSON"
    try:
        json.loads(stdin_text)
    except ValueError as err:
        return f"script stdin is not valid JSON: {err}"
    return None


def _read_stdout_capped(
    stream: Any,
    chunks: list[bytes],
    overflow_flag: list[bool],
    proc: subprocess.Popen[bytes],
) -> None:
    total = 0
    try:
        while True:
            chunk = stream.read(_READ_CHUNK_BYTES)
            if not chunk:
                break
            if total + len(chunk) > MAX_OUTPUT_BYTES:
                overflow_flag[0] = True
                remaining = max(0, MAX_OUTPUT_BYTES - total)
                if remaining:
                    chunks.append(chunk[:remaining])
                    total += remaining
                _kill_process_group(proc)
                break
            chunks.append(chunk)
            total += len(chunk)
    finally:
        stream.close()


def _read_stderr_tail(stream: Any, buf: bytearray) -> None:
    try:
        while True:
            chunk = stream.read(_READ_CHUNK_BYTES)
            if not chunk:
                break
            buf.extend(chunk)
            if len(buf) > STDERR_TAIL_BYTES * 2:
                del buf[:-STDERR_TAIL_BYTES]
    finally:
        stream.close()


def _write_stdin(stream: Any, data: bytes) -> None:
    try:
        if data:
            stream.write(data)
            stream.flush()
    except BrokenPipeError:
        pass
    finally:
        stream.close()


def execute_script(
    *,
    language: str,
    source: str,
    stdin_text: str,
    effects: Sequence[str] = (),
    bundled_app: bool = False,
    deps_dir: str | Path | None = None,
    deno_dir: str | Path | None = None,
    mock_models: Any = None,
    timeout_seconds: float | None = None,
    base_env: Mapping[str, str] | None = None,
    api_url: str | None = None,
    app_token: str | None = None,
    node: str | None = None,
    proxy_url: str | None = None,
    no_proxy: str | None = None,
) -> ScriptResult:
    """Execute one Script tool invocation and return a framed `ScriptResult`."""
    if language not in SUPPORTED_LANGUAGES:
        return _error_result(f"unsupported script language: {language!r}")
    if bundled_app and language == "shell":
        return _error_result(
            "shell scripts are not allowed for bundled apps; use python or typescript"
        )
    if not isinstance(source, str) or not source.strip():
        return _error_result("script source must be non-empty")
    if "\0" in source:
        return _error_result("script source must not contain NUL bytes")

    stdin_err = _validate_stdin_json(stdin_text)
    if stdin_err is not None:
        return _error_result(stdin_err)

    resolved_deps: str | None = None
    if deps_dir is not None:
        deps_path = Path(deps_dir)
        if not deps_path.is_dir():
            return _error_result(f"pre-extracted dependencies directory not found: {deps_path}")
        resolved_deps = str(deps_path)

    effective_timeout = (
        DEFAULT_TIMEOUT_SECONDS if timeout_seconds is None else float(timeout_seconds)
    )
    if effective_timeout <= 0:
        return _error_result("timeout_seconds must be positive")

    effective_effects = tuple(str(e) for e in effects if str(e).strip())
    effective_proxy = proxy_url or (
        base_env.get("HTTP_PROXY") if base_env is not None else os.environ.get("HTTP_PROXY")
    )
    effective_no_proxy = no_proxy or (
        base_env.get("NO_PROXY") if base_env is not None else os.environ.get("NO_PROXY")
    )
    mock_models_raw: str | None = None
    if mock_models is not None:
        mock_models_raw = (
            mock_models if isinstance(mock_models, str) else json.dumps(mock_models)
        )

    sdk_py = str(SDK_PYTHON_DIR) if SDK_PYTHON_DIR.is_dir() else None
    suffix = {"python": ".py", "shell": ".sh", "typescript": ".ts"}[language]

    with tempfile.TemporaryDirectory(prefix="aidash-script-") as tmpdir:
        tmp_path = Path(tmpdir)
        script_file = tmp_path / f"script{suffix}"
        script_file.write_text(source, encoding="utf-8")

        mock_state_file: str | None = None
        if mock_models_raw is not None:
            mock_state_file = str(tmp_path / "mock_state.json")

        child_env = _build_child_env(
            language=language,
            base_env=base_env,
            api_url=api_url,
            app_token=app_token,
            node=node,
            proxy_url=effective_proxy,
            no_proxy=effective_no_proxy,
            mock_models_raw=mock_models_raw,
            mock_state_file=mock_state_file,
            deno_dir=str(deno_dir) if deno_dir is not None else None,
            deps_dir=resolved_deps,
            sdk_python_dir=sdk_py,
        )

        if language == "python":
            cmd = build_python_args(
                str(script_file),
                sdk_python_dir=sdk_py,
                deps_dir=resolved_deps,
            )
        elif language == "shell":
            cmd = ["/bin/sh", str(script_file)]
        else:
            deno_bin = shutil.which("deno", path=child_env.get("PATH"))
            if not deno_bin:
                return _error_result("deno runtime is not installed in this environment")
            import_map: str | None = None
            if resolved_deps and (Path(resolved_deps) / "import_map.json").is_file():
                import_map = str(Path(resolved_deps) / "import_map.json")
            elif SDK_TS_IMPORT_MAP.is_file():
                import_map = str(SDK_TS_IMPORT_MAP)
            cmd = build_deno_args(
                str(script_file),
                effective_effects,
                deno_executable=deno_bin,
                proxy_url=effective_proxy,
                import_map=import_map,
            )

        try:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=child_env,
                start_new_session=True,
            )
        except OSError as err:
            return _error_result(f"failed to start {language} script: {err}")

        assert proc.stdin is not None and proc.stdout is not None and proc.stderr is not None
        stdout_chunks: list[bytes] = []
        stderr_buf = bytearray()
        overflow_flag = [False]

        t_in = threading.Thread(target=_write_stdin, args=(proc.stdin, stdin_text.encode("utf-8")), daemon=True)
        t_out = threading.Thread(target=_read_stdout_capped, args=(proc.stdout, stdout_chunks, overflow_flag, proc), daemon=True)
        t_err = threading.Thread(target=_read_stderr_tail, args=(proc.stderr, stderr_buf), daemon=True)
        t_in.start()
        t_out.start()
        t_err.start()

        timed_out = False
        try:
            returncode = proc.wait(timeout=effective_timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            _kill_process_group(proc)
            returncode = proc.wait()

        t_in.join(timeout=2.0)
        t_out.join(timeout=2.0)
        t_err.join(timeout=2.0)
        # If a background descendant still holds stdout/stderr open, terminate
        # the process group and finish draining before inspecting the buffers.
        if t_out.is_alive() or t_err.is_alive():
            _kill_process_group(proc)
            t_out.join(timeout=2.0)
            t_err.join(timeout=2.0)
            if t_out.is_alive() or t_err.is_alive():
                return _error_result(
                    "script exited with descendants still holding output pipes open",
                    exit_code=1,
                    stdout=b"",
                    stderr=bytes(stderr_buf),
                )

        stdout_bytes = b"".join(stdout_chunks)
        stderr_bytes = bytes(stderr_buf)

        if overflow_flag[0]:
            return _error_result(
                f"script stdout exceeded {MAX_OUTPUT_BYTES} byte limit",
                exit_code=1,
                stdout=stdout_bytes,
                stderr=stderr_bytes,
                overflow=True,
            )
        if timed_out:
            return _error_result(
                f"script timed out after {effective_timeout} seconds",
                exit_code=124,
                stdout=stdout_bytes,
                stderr=f"script timed out after {effective_timeout} seconds\n".encode("utf-8") + stderr_bytes,
                timed_out=True,
            )
        if returncode != 0:
            code = returncode if returncode > 0 else 128 - returncode
            return ScriptResult(
                exit_code=code,
                stdout=stdout_bytes,
                stderr=stderr_bytes,
                framed=frame_output(stdout_bytes, exit_code=code, stderr=stderr_bytes),
                error=stderr_bytes[-STDERR_TAIL_BYTES:].decode("utf-8", errors="replace").strip()
                or f"script exited with code {code}",
            )

        try:
            decoded_stdout = stdout_bytes.decode("utf-8")
            parsed_output = json.loads(decoded_stdout)
        except (UnicodeDecodeError, ValueError) as err:
            return _error_result(
                f"script stdout is not valid JSON: {err}",
                exit_code=1,
                stdout=stdout_bytes,
                stderr=f"script stdout is not valid JSON: {err}\n".encode("utf-8"),
            )

        return ScriptResult(
            exit_code=0,
            stdout=stdout_bytes,
            stderr=stderr_bytes,
            framed=frame_output(stdout_bytes, exit_code=0),
            output=parsed_output,
        )


def run_sandbox_request(request: Mapping[str, Any], base_env: Mapping[str, str]) -> int:
    """Dispatch a `kind == "script"` sandbox request and emit framed output."""
    if "stdin" in request and request["stdin"] is not None:
        stdin_text = (
            request["stdin"]
            if isinstance(request["stdin"], str)
            else json.dumps(request["stdin"])
        )
    elif "input" in request:
        stdin_text = json.dumps(request["input"])
    else:
        stdin_text = "null"

    req_env = request.get("env") if isinstance(request.get("env"), Mapping) else {}
    result = execute_script(
        language=str(request.get("language", "")),
        source=str(request.get("source", request.get("code", ""))),
        stdin_text=stdin_text,
        effects=request.get("effects") or (),
        bundled_app=bool(request.get("bundled_app", False)),
        deps_dir=request.get("deps_dir"),
        deno_dir=request.get("deno_dir"),
        mock_models=request.get("mock_models"),
        timeout_seconds=request.get("timeout_seconds"),
        base_env=base_env,
        api_url=request.get("api_url") or req_env.get("AIDASH_API_URL"),
        app_token=request.get("app_token") or req_env.get("AIDASH_APP_TOKEN"),
        node=request.get("node") or req_env.get("AIDASH_NODE"),
        proxy_url=request.get("proxy_url") or req_env.get("HTTP_PROXY"),
        no_proxy=request.get("no_proxy") or req_env.get("NO_PROXY"),
    )
    if result.stderr:
        sys.stderr.buffer.write(result.stderr)
        sys.stderr.buffer.flush()
    sys.stdout.buffer.write(result.framed)
    sys.stdout.buffer.flush()
    return result.exit_code
