"""Unprivileged isolated Pod entry point. Arguments come from the Pod spec."""
import json
import os
from pathlib import Path
import resource
import socket
import sys
import time

request = Path('/request/request.json')
while not request.exists():
    time.sleep(.1)
limit = json.loads(request.read_bytes())['processes']
resource.setrlimit(resource.RLIMIT_NPROC, (limit, limit))
os.chdir('/work')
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
    endpoint = request.with_name('output.sock')
    while not endpoint.exists():
        time.sleep(.05)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stream:
        stream.settimeout(5)
        stream.connect(str(endpoint))
        if stream.recv(1) != b'R':
            raise RuntimeError('document output unavailable')
        stream.settimeout(None)
        os.dup2(stream.fileno(), 1)
        os.dup2(stream.fileno(), 2)
    os.environ['AIDASH_ISOLATED_DOCUMENT'] = '1'
    argv = list(sys.argv[2:])
    tools = '/opt/aidash/aidash-sandbox-tools'
    if argv[:3] == ['/usr/local/bin/python', '-I', '/opt/aidash/render.py'] and os.access(tools, os.X_OK):
        argv = [tools, 'render', *argv[3:]]
    elif argv[:2] == [tools, 'render'] and not os.access(tools, os.X_OK):
        argv = ['/usr/local/bin/python', '-I', '/opt/aidash/render.py', *argv[2:]]
    os.execv(argv[0], argv)
