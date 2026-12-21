"""Unprivileged isolated Pod entry point. Arguments come from the Pod spec."""
import json
import os
from pathlib import Path
import resource
import socket
import sys
import time

COLLECTOR = ('127.0.0.1', 7071)
CONNECT_SECONDS = 5


def collector_stream(address=COLLECTOR, seconds=CONNECT_SECONDS):
    """Connect once the collector listens, then wait for its readiness byte.

    The request file can appear before the sidecar binds its listener. A
    refused loopback connect returns at once, so the socket timeout alone is
    no retry budget (#1961). Retry until one shared deadline expires.
    """
    deadline = time.monotonic() + seconds
    while True:
        try:
            stream = socket.create_connection(address, timeout=max(.05, deadline - time.monotonic()))
            break
        except OSError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(.05)
    try:
        if stream.recv(1) != b'R':
            raise RuntimeError('collector stream unavailable')
    except BaseException:
        stream.close()
        raise
    stream.settimeout(None)
    return stream


def main():
    request = Path('/request/request.json')
    while not request.exists():
        time.sleep(.1)
    limit = json.loads(request.read_bytes())['processes']
    resource.setrlimit(resource.RLIMIT_NPROC, (limit, limit))
    os.chdir('/work')
    with collector_stream() as stream:
        os.dup2(stream.fileno(), 1)
        os.dup2(stream.fileno(), 2)

    if sys.argv[1] == 'journal_eval':
        import tempfile
        # The IPython compiler uses this path for virtual cell filenames.
        tempfile.tempdir = "/tmp"
        from ipykernel.ipkernel import IPythonKernel
        from ipykernel.kernelapp import IPKernelApp
        from ipykernel.zmqshell import ZMQInteractiveShell

        sys.path.insert(0, '/opt/aidash')
        from journal_access import journal

        # IPython otherwise tries to create a temporary profile when HOME and
        # the preinstalled profile are read-only.
        class JournalShell(ZMQInteractiveShell):
            def init_ipython_dir(self, ipython_dir):
                super().init_ipython_dir('/opt/aidash/ipython')

        class JournalKernel(IPythonKernel):
            shell_class = JournalShell

        os.environ['JUPYTER_RUNTIME_DIR'] = '/request'
        app = IPKernelApp.instance(kernel_class=JournalKernel)
        app.initialize(['--IPKernelApp.connection_file=/request/kernel.json',
                        '--IPKernelApp.ipython_dir=/opt/aidash/ipython',
                        '--HistoryManager.hist_file=:memory:'])
        app.shell.user_ns['journal'] = journal
        app.start()
    elif sys.argv[1] == 'document':
        os.environ['AIDASH_ISOLATED_DOCUMENT'] = '1'
        os.execv(sys.argv[2], sys.argv[2:])


if __name__ == '__main__':
    main()
