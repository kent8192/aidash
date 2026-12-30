"""Check fresh ChatGPT models and Node catalog GET responses before submission.

Pass --models the /plan-connections/chatgpt/models response and --catalog the
/authorization/{tenant}/catalog?node={node} response. Specify registry routes
as id@version=provider_slug. This command never requests or grants approval.
"""

import argparse
import json
from pathlib import Path

SHELL = {"aidash.shell@1.1.0", "aidash.shell_poll@1.0.0", "aidash.shell_cancel@1.0.0"}


def check(models, catalog, tenant, node, routes):
    offered = {model["slug"] for model in models["models"]}
    required = SHELL.copy()
    pinned = {}
    for role, route in routes.items():
        entry, _, slug = route.partition("=")
        name, _, version = entry.rpartition("@")
        if not name or not version or not slug or slug not in offered:
            raise ValueError(f"{role}: require a pinned, available model route")
        if pinned.setdefault(entry, slug) != slug:
            raise ValueError(f"{role}: conflicting provider models for {entry}")
        required.add(entry)
    approved = {
        f"{row['entry_id']}@{row['entry_version']}" for row in catalog
        if row["tenant"] == tenant and row["node"] == node
        and row["enabled"] is True and row.get("restriction") is None
    }
    missing = required - approved
    if missing:
        raise ValueError("missing, disabled or restricted: " + ", ".join(sorted(missing)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--models", required=True, type=Path)
    parser.add_argument("--catalog", required=True, type=Path)
    for field in ("tenant", "node", "ocr", "conductor", "skill"):
        parser.add_argument("--" + field, required=True)
    args = parser.parse_args()
    routes = {role: getattr(args, role) for role in ("ocr", "conductor", "skill")}
    try:
        check(json.loads(args.models.read_text()), json.loads(args.catalog.read_text()),
              args.tenant, args.node, routes)
    except (ValueError, KeyError, TypeError, OSError) as error:
        parser.exit(1, f"Route preflight failed: {error}\n")
    print("Requested slugs are listed and the Node catalog contains the required approvals.")


if __name__ == "__main__":
    main()
