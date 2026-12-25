#!/usr/bin/env python3
"""Tests the apps this repository ships: the template and the built-in ones.

For every package it type-checks the App Server, runs the Deno and Python tests
beside it, and runs each example of its bundled Script tools the way the Runner
runs a Script tool (#1657 decision 30). Marketplace apps have their examples
run when a Tenant imports them; a built-in app is never imported, so a wrong
example would otherwise reach a release.

Usage: python3 scripts/test_apps.py [APP_DIR ...]
"""

import json
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "runner"))

import script_exec  # noqa: E402

LANGUAGES = {"python": "python", "deno": "typescript"}


def packages(root):
    apps = root / "apps"
    return [apps / "template", *sorted(path.parent for path in apps.glob("builtin/*/app.json"))]


def example_failure(tool, source, example):
    """Why the example fails, or None. The rules are `script_tests::evaluate`'s."""
    result = script_exec.execute_script(
        language=LANGUAGES[tool["runtime"]],
        source=source,
        stdin_text=json.dumps(example["input"]),
        effects=tool.get("declared_effects", ()),
        bundled_app=True,
        mock_models=example.get("mock_models"),
        timeout_seconds=30,
        # An example must not depend on a server: none answers here.
        api_url="http://127.0.0.1:9/",
        app_token="example",
        node="example",
    )
    if "expected_error" in example:
        if result.exit_code == 0:
            return f"succeeded, expected an error with {example['expected_error']!r}"
        if example["expected_error"] not in (result.error or ""):
            return f"failed with {result.error!r}, expected {example['expected_error']!r}"
        return None
    if result.exit_code != 0:
        return f"failed: {result.error}"
    if result.output != example["expected_output"]:
        return f"returned {result.output!r}, expected {example['expected_output']!r}"
    return None


def example_failures(app):
    manifest = json.loads((app / "app.json").read_text(encoding="utf-8"))
    failures = []
    for tool in manifest.get("bundled_tools", []):
        source = (app / tool["entry"]).read_text(encoding="utf-8")
        examples = tool.get("examples", [])
        if not examples:
            failures.append(f"{app.name}/{tool['name']}: has no example")
        for example in examples:
            failure = example_failure(tool, source, example)
            if failure:
                failures.append(f"{app.name}/{tool['name']} example {example['name']!r}: {failure}")
        print(f"{app.name}/{tool['name']}: ran {len(examples)} example(s)", flush=True)
    return failures


# The gateway passes `/` to the app, so the app itself answers with the document
# that loads its styles and scripts. A bare view would open without either.
OPENS = """
const { default: app } = await import(`file://${Deno.cwd()}/server.ts`);
const page = await app.fetch(
  new Request("http://app.local/", { headers: { "x-aidash-viewer-token": "t" } }),
);
const text = await page.text();
if (page.status !== 200 || !/^<!doctype html>/i.test(text) || !text.includes("<script")) {
  console.error(`GET / answers ${page.status} without the app's document`);
  Deno.exit(1);
}
"""


def commands(app):
    yield ["deno", "check", "server.ts"]
    yield ["deno", "eval", OPENS]
    yield ["deno", "test", "--quiet", "--allow-all"]
    if any(app.rglob("test_*.py")):
        for folder in sorted({path.parent for path in app.rglob("test_*.py")}):
            yield [
                sys.executable, "-B", "-m", "unittest", "discover",
                "-s", str(folder.relative_to(app)), "-p", "test_*.py",
            ]


def main(arguments):
    failures = []
    for app in [pathlib.Path(path).resolve() for path in arguments] or packages(ROOT):
        for command in commands(app):
            shown = "opens its document" if OPENS in command else " ".join(command)
            print(f"{app.name}: {shown}", flush=True)
            if subprocess.run(command, cwd=app, check=False).returncode:
                failures.append(f"{app.name}: {shown} failed")
        failures.extend(example_failures(app))
    for failure in failures:
        print(f"FAIL {failure}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
