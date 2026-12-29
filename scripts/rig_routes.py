"""Check pinned model routes against a Workspace model list before submission.

Pass the GET /api/workspaces/{ws}/models response to --models and specify
each route as id@version=provider_slug. This check makes no requests.
"""

import argparse
import json
from pathlib import Path


def check(models, routes):
    offered = {model["slug"] for model in models["models"]}
    pinned = {}
    for role, route in routes.items():
        entry, _, slug = route.partition("=")
        name, _, version = entry.rpartition("@")
        if not name or not version or not slug or slug not in offered:
            raise ValueError(f"{role}: require a pinned, available model route")
        if pinned.setdefault(entry, slug) != slug:
            raise ValueError(f"{role}: conflicting provider models for {entry}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--models", required=True, type=Path)
    for field in ("ocr", "skill"):
        parser.add_argument("--" + field, required=True)
    parser.add_argument("--judge")
    args = parser.parse_args()
    routes = {"ocr": args.ocr, "skill": args.skill}
    if args.judge is not None:
        routes["judge"] = args.judge
    try:
        check(json.loads(args.models.read_text()), routes)
    except (ValueError, KeyError, TypeError, OSError) as error:
        parser.exit(1, f"Route preflight failed: {error}\n")
    print("The Workspace lists all requested model slugs.")


if __name__ == "__main__":
    main()
