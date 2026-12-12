"""Cleartext HTTP fixtures for tests of Runner routes. Real TLS is covered in test_workload_tls."""
from control import Handler as WorkloadHandler
from runner_journal import Rejected


class Handler(WorkloadHandler):
    def authorize(self):
        if self.headers.get('Authorization') != 'Bearer ' + self.server.runner.token:
            raise Rejected(401, 'unauthenticated fixture request')
