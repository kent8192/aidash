"""Shared inventory of native migration sources and their applied ledger."""
import re


def migration_identities(root):
    """Read every native source; refuse missing or duplicate migration headers."""
    sources = {
        str(path): path.read_text()
        for path in sorted((root / "server/migrations").glob("*/*.rs"))
    }
    identities = set()
    for path, source in sources.items():
        headers = re.findall(
            r'Migration::new\(\s*"([^"\n]+)"\s*,\s*"([^"\n]+)"\s*,?\s*\)', source
        )
        if len(headers) != 1 or "// reinhardt-migration-source: 1" not in source:
            raise RuntimeError("invalid native migration header: " + path)
        name, app = headers[0]
        identity = (app, name)
        if identity in identities:
            raise RuntimeError("duplicate native migration identity: " + repr(identity))
        identities.add(identity)
    if not identities:
        raise RuntimeError("native migration history is empty")
    return identities


def validate_ledger(records, expected):
    actual = [(record["app"], record["name"]) for record in records]
    return len(actual) == len(set(actual)) and set(actual) == expected
