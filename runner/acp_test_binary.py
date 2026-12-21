"""Locate the process-feature binary when running the cross-language tests."""
import os
from pathlib import Path
import pytest


def acp_binary():
    default = Path(__file__).resolve().parents[1] / 'crates/aidash-integrations/acp/target'
    binary = Path(os.environ.get('CARGO_TARGET_DIR', default)) / 'debug/aidash-acp'
    if not binary.is_file():
        pytest.skip('Run cargo test --features process in the ACP workspace first')
    return binary.resolve()
