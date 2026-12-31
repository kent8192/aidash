#!/usr/bin/env python3
import json
import os
from pathlib import Path
import subprocess
import sys
import unittest


class RouteProbeTest(unittest.TestCase):
    def test_probe_dry_run_preserves_reasoning_and_pins_route(self):
        script = Path(__file__).resolve().parent / "prompt_cache_route_probe.py"
        completed = subprocess.run([sys.executable, str(script), "--route", "example/model@Example", "--max-spend-usd", "1", "--echo-upstream-body"],
                                   text=True, capture_output=True, check=True, env={"PATH": os.environ["PATH"]})
        value = json.loads(completed.stdout)
        self.assertEqual(len(value["requests"]), 4)
        request = value["requests"][1]
        self.assertEqual(request["provider"]["only"], ["Example"])
        self.assertEqual(request["debug"], {"echo_upstream_body": True})
        assistant = next(m for m in request["messages"] if m["role"] == "assistant")
        self.assertEqual(assistant["reasoning_details"], [{"type": "reasoning.text", "text": "dry-run reasoning"}])
        self.assertEqual(len([m for m in value["requests"][-1]["messages"] if m["role"] == "tool"]), 3)


if __name__ == "__main__":
    unittest.main()
