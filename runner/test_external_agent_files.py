"""ACP file handoff remains independent of the Runner journal."""
import hashlib
import io

import pytest

import external_agent_files as files


def test_workspace_round_trip_and_canonical_manifest_ids(tmp_path):
    contents = b'example\x00payload'
    checksum = hashlib.sha256(contents).hexdigest()
    with files.workspace_file(tmp_path, 'nested/input', create=True) as destination:
        assert files.copy_exact(io.BytesIO(contents), destination, len(contents)) == checksum
    entries = files.workspace_manifest(tmp_path)
    assert files.manifest(entries) == len(contents)
    entry, = entries
    assert entry['path'] == 'nested/input'
    assert entry['digest'] == checksum
    with files.workspace_file(tmp_path, entry['path']) as source:
        assert source.read() == contents
    with pytest.raises(files.Rejected, match='canonical UUID required'):
        files.manifest([dict(entry, id=entry['id'].replace('-', ''))])
