#!/usr/bin/env python3
"""Run a command and report the peak memory of every `aidash_server` compiler under it (#1865).

    scripts/measure-server-rustc.py COMMAND [ARGUMENT...]

Reads the high-water mark and the swapped-out memory of each compiler from /proc and prints them
with the runner's free memory and swap as the build goes on, because a runner that runs out of
memory is lost before the compiler can report anything itself. Free swap tells the two ways apart:
none left means the kernel kills processes, some left means the runner is busy swapping. Cargo's
environment stays as it is, so its fingerprints, caches and coverage wrapper do not change. The
command keeps its exit status. Without /proc it only runs the command."""

import pathlib
import signal
import subprocess
import sys

INTERVAL_SECONDS = 15
COMPILERS = ("rustc", "clippy-driver")  # Clippy is the compiler with its lints added.


def kib(path, key):
    """The value of `key` in a `/proc` file of `Key:  N kB` lines, or None."""
    for line in path.read_text().splitlines():
        name, _, value = line.partition(":")
        if name == key:
            return int(value.split()[0])
    return None


def compilers(proc):
    """(pid, peak RSS, swapped-out memory) in KiB of each running compiler of the server's crate."""
    found = []
    for entry in proc.iterdir():
        if not entry.name.isdigit():
            continue
        try:
            argv = (entry / "cmdline").read_bytes().split(b"\0")
            if pathlib.PurePosixPath(argv[0].decode(errors="replace")).name not in COMPILERS:
                continue
            if (b"--crate-name", b"aidash_server") not in zip(argv, argv[1:]):
                continue
            peak = kib(entry / "status", "VmHWM")
            swapped = kib(entry / "status", "VmSwap")
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue  # The process ended between two reads.
        if peak is not None:
            found.append((int(entry.name), peak, swapped))
    return sorted(found)


def sample(proc, peaks):
    """Print each running compiler's memory and what the runner has left, and keep the highest peak."""
    running = compilers(proc)
    if not running:
        return
    available = kib(proc / "meminfo", "MemAvailable")
    swap_free = kib(proc / "meminfo", "SwapFree")
    for pid, peak, swapped in running:
        peaks[pid] = max(peak, peaks.get(pid, 0))
        print(
            f"aidash_server rustc pid={pid} peak_rss_kib={peak} swapped_kib={swapped} "
            f"available_kib={available} swap_free_kib={swap_free}",
            flush=True,
        )


def main(command, proc=pathlib.Path("/proc"), interval=INTERVAL_SECONDS):
    child = subprocess.Popen(command)
    for number in (signal.SIGINT, signal.SIGTERM):
        signal.signal(number, lambda received, _frame: child.send_signal(received))
    peaks = {}
    while True:
        try:
            status = child.wait(timeout=interval)
            break
        except subprocess.TimeoutExpired:
            if proc.is_dir():
                try:
                    sample(proc, peaks)
                except Exception as error:  # A failed reading must not end the build.
                    print(f"could not read the compiler's memory: {error}", file=sys.stderr)
    for pid, peak in sorted(peaks.items()):
        print(f"aidash_server rustc pid={pid} highest_peak_rss_kib={peak}", flush=True)
    return status if status >= 0 else 128 - status


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1:]))
