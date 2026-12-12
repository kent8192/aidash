#!/usr/bin/env python3
"""Start the trusted runner with the local fixture certificate."""
import argparse
import os
from pathlib import Path
import sys

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("directory", type=Path)
args = parser.parse_args()
directory = args.directory.resolve()
profile_path = directory / "profile.json"
os.environ["AIDASH_WORKLOAD_DIR"] = str(directory / "runner")
os.environ["AIDASH_CAPABILITY_PROFILE"] = str(profile_path)
execution_pods = directory / 'execution-pods.json'
if execution_pods.exists():
    os.environ['AIDASH_EXECUTION_POD_CONFIG'] = str(execution_pods)
os.execv(sys.executable, [sys.executable, str(Path(__file__).resolve().parent.parent / "runner/control.py")])
