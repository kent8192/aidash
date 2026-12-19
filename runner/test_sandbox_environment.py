"""The sandbox passes only allowlisted variables through, including what uv needs."""
import ast
import socket
import sys
import threading
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sandbox

SANDBOX = Path(__file__).with_name("sandbox.py")


def environment_allowlist():
    # sandbox.py serves a request at import time, so read its allowlist statically.
    tree = ast.parse(SANDBOX.read_text(encoding="utf-8"))
    for node in ast.walk(tree):
        if isinstance(node, ast.Set):
            names = {item.value for item in node.elts if isinstance(item, ast.Constant)}
            if "PATH" in names:
                return names
    raise AssertionError("environment allowlist not found in sandbox.py")


class SandboxEnvironmentTest(unittest.TestCase):
    def test_allowlist_passes_uv_python_selection(self):
        allowlist = environment_allowlist()
        self.assertTrue({"UV_PYTHON_DOWNLOADS", "UV_PYTHON"} <= allowlist)

    def test_allowlist_passes_the_office_node_modules(self):
        # The image's NODE_PATH lets Office Skill generators find their packages.
        self.assertIn("NODE_PATH", environment_allowlist())

    def test_allowlist_excludes_credentials(self):
        for name in environment_allowlist():
            for marker in ("TOKEN", "SECRET", "PASSWORD", "KEY", "CREDENTIAL"):
                self.assertNotIn(marker, name)

    def test_connect_output_retries_until_collector_binds(self):
        # Reserve an unused ephemeral port, release it so initial connects get
        # ConnectionRefusedError, then bind it after a short delay.
        probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()

        accepted = []

        def delayed_server():
            time.sleep(0.15)
            srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            srv.bind(("127.0.0.1", port))
            srv.listen(1)
            try:
                conn, _ = srv.accept()
                conn.sendall(b"R")
                conn.close()
                accepted.append(True)
            finally:
                srv.close()

        thread = threading.Thread(target=delayed_server, daemon=True)
        thread.start()
        with sandbox.connect_output(("127.0.0.1", port), timeout=2.0, interval=0.02) as conn:
            self.assertEqual(conn.recv(1), b"R")
        thread.join(timeout=2.0)
        self.assertEqual(accepted, [True])

    def test_connect_output_raises_after_deadline_when_collector_never_binds(self):
        probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()
        with self.assertRaises(ConnectionRefusedError):
            sandbox.connect_output(("127.0.0.1", port), timeout=0.12, interval=0.02)


if __name__ == "__main__":
    unittest.main()
