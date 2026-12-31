#!/usr/bin/env python3
"""Run one of several disjoint libtest shards through Cargo's target runner (ADR 0269)."""

import os
from pathlib import Path
import subprocess
import sys


def main():
    shard = int(os.environ["AIDASH_RUST_TEST_SHARD"])
    count = int(os.environ["AIDASH_RUST_TEST_SHARD_COUNT"])
    if not 1 <= shard <= count:
        raise ValueError(f"Rust test shard must be between 1 and {count}")
    binary, *arguments = sys.argv[1:]
    # libtest refuses an option given twice, and callers may choose a color for the run.
    options = [argument for argument in arguments if not argument.startswith("--color=")]
    listing = subprocess.check_output(
        [binary, *options, "--list", "--format=terse", "--color=never"], text=True,
    )
    names = sorted(
        line.rsplit(": ", 1)[0] for line in listing.splitlines()
        if line.endswith((": test", ": benchmark"))
    )
    if len(names) != len(set(names)):
        raise ValueError("libtest listed duplicate test identities")
    selected = names[shard - 1::count]
    print(f"Rust shard {shard}/{count}: {len(selected)}/{len(names)} tests in {Path(binary).name}", flush=True)
    if not selected:
        return 0
    # Optional opt-in serialization via comma-separated test-name prefixes when
    # diagnosing contention without reintroducing blanket single-thread caps.
    serial_prefixes = tuple(
        prefix.strip()
        for prefix in os.environ.get("AIDASH_SERIAL_TEST_PREFIXES", "").split(",")
        if prefix.strip()
    )
    if serial_prefixes:
        serial = [name for name in selected if name.startswith(serial_prefixes)]
        if serial:
            result = subprocess.run(
                [binary, *arguments, "--exact", *serial],
                env={**os.environ, "RUST_TEST_THREADS": "1"},
            )
            others = [name for name in selected if name not in serial]
            if not others:
                return result.returncode
            remaining = subprocess.run([binary, *arguments, "--exact", *others])
            return result.returncode or remaining.returncode
    # Multiple exact libtest filters are ORed; parameterized cases retain their
    # full names. Tests share the injected PostgreSQL/NATS containers and
    # on-demand template databases at full shard concurrency.
    os.execv(binary, [binary, *arguments, "--exact", *selected])


if __name__ == "__main__":
    sys.exit(main())
