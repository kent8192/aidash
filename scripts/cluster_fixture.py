#!/usr/bin/env python3
"""The golden path's scripted model in a Pod; it never calls a paid provider.

`GET /status` tells the test outside the cluster how far the Runs are, and `POST /interrupted`
tells the model that the Worker is dead.
"""
import json
import threading

from golden_path import ResearchModel

PORT = 8000


class ClusterModel(ResearchModel):
    def __init__(self, address=("0.0.0.0", PORT)):
        super().__init__(address)

    def status(self):
        with self.lock:
            return {"holding": self.holding.is_set(), "requests": len(self.requests), "errors": [repr(e) for e in self.errors]}

    def _handler(self):
        model = self

        class Handler(super()._handler()):
            def answer(self):
                raw = json.dumps(model.status()).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self):
                self.answer() if self.path == "/status" else self.send_error(404)

            def do_POST(self):
                if self.path != "/interrupted":
                    return super().do_POST()
                model.interrupted.set()
                self.answer()

        return Handler


if __name__ == "__main__":
    with ClusterModel():
        threading.Event().wait()
