"""Locate the process-feature binary when running the cross-language tests."""
import os
from pathlib import Path


def acp_binary():
    default = Path(__file__).resolve().parents[1] / 'crates/aidash-integrations/acp/target'
    binary = Path(os.environ.get('CARGO_TARGET_DIR', default)) / 'debug/aidash-acp'
    return binary.resolve(strict=True)
