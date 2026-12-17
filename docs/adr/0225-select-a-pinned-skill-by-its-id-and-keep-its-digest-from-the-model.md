# Select a Pinned Skill by its ID and keep its digest from the model

Decided on 2026-12-17 in #1844. This amends [ADR 0011](0011-loaded-skill-bodies-stay-resident.md). Follow-up #1856 covers `capability_load`, `skill_asset_read` and the other tools that still ask the model to copy a digest.

## Context

Two OCR Readers stopped with a Repeat Pause ([ADR 0186](0186-correct-harmless-tool-input.md)) after three `skill_load` calls refused with `INVALID_SKILL_DIGEST`. The tool asked the model to copy a 71-character `sha256:` digest from `skill_list`. The model sent 47 and 51 characters: a correct start followed by invented digits. It sent the same call three times, after the correction guidance and after the warning.

That digest protected nothing. A Run copies its Skills when it starts and later reads only that copy, a **Pinned Skill**. Storage checks each read against the pinned digest and size. Inside one Run, a digest from the caller could differ from the pin only through the model's own copying error.

## Decision

1. `skill_load` 1.1.0 and `skill_read` 1.2.0 select a Pinned Skill by `skill_id` alone. A supplied digest is optional and must match the pin exactly. A malformed digest is refused with `INVALID_SKILL_DIGEST`, a different one with `SKILL_CONTENT_CHANGED`. The corrected example in both refusals is the same call without the digest. A refusal never shows a digest.
2. Under these versions and `skill_list` 1.1.0 the model sees no Skill digest. The `skill_list` result, the Pinned Skills list at the start of the Run and the `skill_load` and `skill_read` results all leave it out, over HTTP too.
3. The three versions form one set. Saved Agent bindings on the old versions (`skill_list` 1.0.0, `skill_load` 1.0.0, `skill_read` 1.0.0 or 1.1.0), explicit pins included, move to the set together. A Bundle that lists an old version reaches the set the same way when it is expanded. A new definition that mixes old and new versions is refused with `SKILL_TOOLS_MIXED`. As with earlier tool upgrades, a Run admitted on the old versions does not carry over: its Binding snapshot no longer matches its Agent's bindings, so the Run fails its snapshot check. Aidash is not deployed, so no Run has to carry over.
4. Repeat Pause does not change. It stopped a Run that could not correct itself, as intended.

## Considered Options

- Keep the digest required and improve the guidance. Rejected: the Readers already saw the guidance and the warning and repeated the call unchanged.
- Accept a digest prefix or fill in the digest for the model. Rejected: the values sent were not prefixes, and a server that completes a model's digest turns the check into decoration.
- Make the digest optional but keep showing it. Rejected by the owner: a visible digest still invites the model to copy it.
- Change every tool that asks for a digest at once. Deferred to #1856. Those tools need their own answer on whether the digest can change within a Run.

## Consequences

- The HTTP endpoints `/api/executions/{id}/skills/load` and `/skills/read` share the request shape, so they also accept a request without a digest. A digest that differs from the pin now answers 400 instead of 409, because only the caller can have made it wrong.
- The published schemas of the old and new versions are recorded in a test fixture. An unversioned change to them fails the test.
- Under deferred exposure the Pinned Skills list still shows digests, because `capability_load` and `skill_asset_read` still require one (#1856).
