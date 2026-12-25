#!/usr/bin/env python3
"""Runs one bundled Script tool of the Pod's app for a screen (#1658 d22).

Reads `{"tool", "input", "token", "node", "seconds", "dependencies"}` from stdin and prints
`{"outcome": "succeeded", "output"}` or `{"outcome": "failed", "code", "message"}`.
The tool runs like in a Task Pod, with the Aidash SDK, and calls the App API with
the viewer's token.
"""

from __future__ import annotations

import json
import os
import pathlib
import sys
import tempfile
from typing import Any

HERE = pathlib.Path(__file__).resolve().parent
# `script_exec.py`, `script_launch.py` and the SDK lie beside this directory, here and in the image.
sys.path[:0] = [str(HERE), str(HERE.parent)]

import script_exec  # noqa: E402
import script_launch  # noqa: E402
import supervisor  # noqa: E402

# Bundled tools name a runtime the way `app.json` does.
LANGUAGES = {"python": "python", "deno": "typescript", "typescript": "typescript"}


def failed(code: str, message: str) -> dict[str, Any]:
    return {"outcome": "failed", "code": code, "message": message}


def call(package: pathlib.Path, request: dict[str, Any]) -> dict[str, Any]:
    manifest = supervisor.load_app_manifest(package)
    tool = next(
        (t for t in manifest.get("bundled_tools", []) if t.get("name") == request["tool"]),
        None,
    )
    if tool is None:
        return failed("tool_not_found", f"the app has no tool {request['tool']!r}")
    language = LANGUAGES.get(tool.get("language", tool.get("runtime", "")))
    if language is None:
        return failed("unsupported_language", "the tool's runtime is not supported")
    source = supervisor.resolve_inside_package(package, tool["entry"]).read_text("utf-8")
    token = request["token"]
    with tempfile.TemporaryDirectory(prefix="aidash-tool-") as workdir:
        deps_dir = None
        if artifacts := request.get("dependencies"):
            try:
                deps_dir = script_launch.prepare_dependencies(
                    language, artifacts, pathlib.Path(workdir), script_exec.SDK_TS_IMPORT_MAP
                )
            except script_launch.LaunchError as error:
                return failed("tool_failed", str(error))
        result = script_exec.execute_script(
            language=language,
            source=source,
            stdin_text=json.dumps(request["input"]),
            effects=tool.get("declared_effects", []),
            bundled_app=True,
            deps_dir=deps_dir,
            timeout_seconds=request["seconds"],
            # The tool gets the address of the App API that the app's server has.
            api_url=os.environ.get("AIDASH_API_URL"),
            app_token=token,
            node=request.get("node"),
        )
    if result.error is not None:
        code = "tool_timeout" if result.timed_out else "tool_failed"
        return failed(code, result.error.replace(token, "[redacted]"))
    return {"outcome": "succeeded", "output": result.output}


def main() -> int:
    request = json.load(sys.stdin)
    package = pathlib.Path(os.environ.get("AIDASH_APP_PKG_DIR", supervisor.DEFAULT_PKG_DIR))
    json.dump(call(package, request), sys.stdout)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
