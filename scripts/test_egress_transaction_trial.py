"""Collector export and three-Space trial contracts for #909."""

import json
import subprocess
import sys
import tempfile
import time
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Thread

from egress_transaction_trial import interval, parse

POOLS = """
aidash_db_pool_max_connections{pool="egress"} 8
aidash_db_pool_connections{state="idle",pool="egress"} 2
aidash_db_pool_connections{pool="egress",state="in_use"} 6
"""


class EgressTrial(unittest.TestCase):
    def test_a_dropped_counter_or_replica_change_cannot_turn_into_a_faster_run(self):
        before = parse(POOLS + "aidash_egress_debit_retries_total 4")
        for suffix in (
            "",
            "aidash_egress_debit_retries_total 1",
            "aidash_egress_debit_retries_total 4\naidash_egress_debit_seconds_count 1",
        ):
            with self.assertRaises(ValueError):
                interval(before, parse(POOLS + suffix))
        with self.assertRaises(ValueError):
            parse(
                POOLS
                + 'aidash_db_pool_max_connections{pool="egress",instance="other"} 8'
            )

    def test_replacement_with_larger_counters_is_not_a_delta(self):
        def export(instance, count):
            return parse(
                POOLS.replace("{", f'{{instance="{instance}",')
                + f'aidash_egress_debit_retries_total{{instance="{instance}"}} {count}'
            )

        with self.assertRaisesRegex(ValueError, "target"):
            interval(export("gateway-a", 10), export("gateway-b", 100))

    def test_cli_measures_three_installs_and_separates_lock_operations(self):
        class Export(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                n = self.server.count
                self.server.count += 1
                lines = [
                    POOLS,
                    'aidash_egress_open_connections{tenant="private"} 3',
                    "aidash_egress_open_connections_total 3",
                    f"aidash_egress_debit_retries_total {10 if n == 0 else 100 + n}",
                ]
                for metric, operation in [
                    ("budget_lock", "refund"),
                    ("budget_lock", "debit"),
                    ("store_begin", ""),
                    ("host_connection_check", ""),
                    ("refund", ""),
                    ("debit", ""),
                ]:
                    labels = f'{{operation="{operation}"}}' if operation else ""
                    lines.extend(
                        [
                            f"aidash_egress_{metric}_seconds_sum{labels} {20 + n}",
                            f"aidash_egress_{metric}_seconds_count{labels} {40 + 4 * n}",
                        ]
                    )
                # Hold back the last export beyond one sampling period.
                ready = self.server.done.exists()
                if ready:
                    self.server.after += 1
                stamp = time.time_ns() // 1_000_000
                if (
                    n == 0
                    or self.server.no_baseline
                    or (ready and (self.server.stale or self.server.after < 4))
                ):
                    stamp = 1
                lines = [
                    line.replace("{", '{instance="private",', 1)
                    if "{" in line
                    else line.replace(" ", '{instance="private"} ', 1)
                    for line in "\n".join(lines).splitlines()
                    if line
                ]
                lines = [f"{line} {stamp}" for line in lines]
                self.send_response(200)
                self.end_headers()
                self.wfile.write("\n".join(lines).encode())

        with (
            tempfile.TemporaryDirectory() as tmp,
            HTTPServer(("127.0.0.1", 0), Export) as server,
        ):
            server.count = server.after = 0
            server.done = Path(tmp) / "done"
            server.stale = server.no_baseline = False
            thread = Thread(target=server.serve_forever, args=(0.01,))
            thread.start()
            launcher = Path(tmp) / "install"
            launcher.write_text(
                '#!/bin/sh\nprintf "%s" "$2" > "$1"\nsleep 0.05; touch done\n'
            )
            launcher.chmod(0o700)
            command = [
                sys.executable,
                Path(__file__).resolve().with_name("egress_transaction_trial.py"),
                "--load",
                "quiet",
                "--limit",
                "32",
                "--interval",
                "0.02",
                "--delivery-timeout",
                "1",
                "--collector",
                f"http://127.0.0.1:{server.server_port}/metrics",
                launcher,
                "one",
                "two",
                "three",
            ]
            try:
                output = subprocess.check_output(
                    command, cwd=tmp, timeout=10, text=True
                )
                self.assertGreaterEqual(server.after, 4)
                result = json.loads(output)
                self.assertEqual(
                    result["total"]["counters"]["debit_retries_total"],
                    len(result["samples"]),
                )
                server.done.unlink()
                server.stale = True
                command[command.index("--delivery-timeout") + 1] = "0.1"
                stale = subprocess.run(
                    command,
                    check=False,
                    cwd=tmp,
                    timeout=5,
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(stale.returncode, 2)
                self.assertIn(
                    "post-install export", json.loads(stale.stdout)["missing"]
                )
                server.done.unlink()
                server.no_baseline = True
                blocked = subprocess.run(
                    command,
                    check=False,
                    cwd=tmp,
                    timeout=5,
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(blocked.returncode, 2)
                report = json.loads(blocked.stdout)
                self.assertEqual(report["missing"], ["pre-install export"])
                self.assertEqual(report["installs"], [])
                self.assertFalse(server.done.exists())
            finally:
                server.shutdown()
                thread.join()
            self.assertEqual(
                [(Path(tmp) / name).read_text() for name in ("one", "two", "three")],
                ["pnpm", "pnpm", "bun"],
            )
            self.assertNotIn("private", output)
            total = result["total"]
            self.assertEqual(total["gauges"]["connections/egress/in_use"], 6)
            for op in ("refund", "debit"):
                self.assertEqual(total["seconds"]["budget_lock/" + op]["mean"], 0.25)
