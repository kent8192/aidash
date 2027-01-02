# Bruno API contracts

These requests hold a real server to `aidash openapi`, the definition that it
publishes itself. `scripts/bruno_contracts.py` renders them into `contracts/`,
which Git ignores. Never edit or commit a rendered file.

Run them against the programs of a directory, or without `AIDASH_RELEASE_DIR`
against a new debug build:

```bash
AIDASH_RELEASE_DIR="$PWD/target/debug" \
  npm exec --yes --package=@usebruno/cli@3.1.3 -- scripts/test-bruno-api.sh
```

The run needs Docker for its PostgreSQL and no network. It starts the server,
an OIDC issuer and one Worker, and lets an Agent finish one Task first.

## What a new operation needs

Add a `Step` to `STEPS` in `scripts/bruno_contracts.py`. Rendering stops until
each operation has a step that it accepts, or a step whose `why` names the
Rust test that proves its success. The status must be one that the definition
documents. The refusals of an operation come from its definition: a caller
without a credential, a forged one, a browser without the CSRF token or on
another origin, a person of another Tenant, and malformed JSON.

## Evidence

`private/bruno/<id>/report.json` names each request, its status and the places
of an answer that were wrong. It holds no address, header, body or credential.
A missing, repeated or unknown request fails the run.
