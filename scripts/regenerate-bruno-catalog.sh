#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
  echo "Usage: $0 <saved-showurls> <saved-openapi-json>" >&2
  exit 2
fi

catalog=server/tests/bruno/contracts.json
python3 scripts/export-bruno-catalog.py --showurls "$1" --openapi "$2" --metadata "$catalog" --output "$catalog"
trunk fmt "$catalog"
