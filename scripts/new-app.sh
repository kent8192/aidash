#!/usr/bin/env bash
set -euo pipefail

# Scaffold a new Aidash Tenant App from apps/template/.
#
# Usage:
#   scripts/new-app.sh <slug> [--name "Display Name"] [--source builtin|marketplace] [--dir <dest>]

usage() {
  cat <<'EOF'
Usage: scripts/new-app.sh <slug> [--name "Display Name"] [--source builtin|marketplace] [--dir <dest>]

Creates a new Tenant App package from apps/template/ with the standard modular
layout (lib/, api/, domain/, views/, routes/, static/, tests/) and updates
app.json and static/index.html.

Options:
  --name <title>     Human-readable app name (default: derived from <slug>)
  --source <kind>    "builtin" or "marketplace" (default: builtin)
  --dir <path>       Destination directory (default: apps/builtin/<slug> for builtin,
                     private/apps/<slug> for marketplace)
  -h, --help         Show this help
EOF
}

if [[ $# -lt 1 ]] || [[ $1 == "-h" ]] || [[ $1 == "--help" ]]; then
  usage
  exit 0
fi

SLUG="$1"
shift

if [[ ! ${SLUG} =~ ^[a-z][a-z0-9-]{0,63}$ ]]; then
  echo "error: slug '${SLUG}' must match ^[a-z][a-z0-9-]{0,63}$" >&2
  exit 1
fi

NAME=""
SOURCE="builtin"
DEST=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --name)
      NAME="${2:-}"
      shift 2
      ;;
    --source)
      SOURCE="${2:-}"
      shift 2
      ;;
    --dir)
      DEST="${2:-}"
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument '$1'" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [[ ${SOURCE} != "builtin" ]] && [[ ${SOURCE} != "marketplace" ]]; then
  echo "error: --source must be 'builtin' or 'marketplace' (got '${SOURCE}')" >&2
  exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TEMPLATE_DIR="${ROOT_DIR}/apps/template"

if [[ ! -d ${TEMPLATE_DIR} ]]; then
  echo "error: template directory not found at ${TEMPLATE_DIR}" >&2
  exit 1
fi

if [[ -z ${DEST} ]]; then
  if [[ ${SOURCE} == "builtin" ]]; then
    DEST="${ROOT_DIR}/apps/builtin/${SLUG}"
  else
    DEST="${ROOT_DIR}/private/apps/${SLUG}"
  fi
fi

if [[ -e ${DEST} ]]; then
  echo "error: destination already exists: ${DEST}" >&2
  exit 1
fi

if [[ -z ${NAME} ]]; then
  NAME="$(
    python3 - "${SLUG}" <<'PY'
import sys
print(" ".join(part.capitalize() for part in sys.argv[1].split("-")))
PY
  )"
fi

mkdir -p "$(dirname "${DEST}")"
cp -R "${TEMPLATE_DIR}" "${DEST}"
rm -f "${DEST}/README.md"

python3 - "${DEST}" "${SLUG}" "${NAME}" "${SOURCE}" <<'PY'
import json
import pathlib
import sys

dest = pathlib.Path(sys.argv[1])
slug = sys.argv[2]
name = sys.argv[3]
source = sys.argv[4]

app_id = f"aidash.{slug}" if source == "builtin" else f"example.{slug}"

manifest_path = dest / "app.json"
manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
manifest["id"] = app_id
manifest["version"] = "0.1.0"
manifest["name"] = name
manifest["description"] = f"{name} Tenant App."
manifest["source"] = source
if isinstance(manifest.get("settings_schema"), dict):
    manifest["settings_schema"]["$id"] = (
        f"https://aidash.internal/apps/{source}/{slug}/settings.schema.json"
    )
    manifest["settings_schema"]["title"] = f"{name} Placement Settings"
manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

index_path = dest / "static" / "index.html"
index_html = index_path.read_text(encoding="utf-8")
index_path.write_text(
    index_html.replace("<title>App Template</title>", f"<title>{name}</title>"),
    encoding="utf-8",
)
PY

echo "Created Tenant App scaffold at ${DEST}"
echo "Next steps:"
echo "  1. Edit ${DEST}/app.json, api/, domain/, views/, routes/, and static/"
echo "  2. Run: deno test ${DEST}/tests/"
echo "  3. Run: ./target/debug/app-check ${DEST}"
echo "  4. Run: python3 scripts/static_checks.py tenant-apps"
