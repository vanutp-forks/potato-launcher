#!/usr/bin/env bash

set -euo pipefail
cd "$(dirname "$0")/../.."

name="${LAUNCHER_NAME:-}"
if [ -z "$name" ] && [ -f build.env ]; then
  name="$(grep -E '^LAUNCHER_NAME=' build.env | head -n1 | cut -d= -f2-)"
fi
if [ -z "$name" ]; then
  echo "LAUNCHER_NAME is not set (workflow vars or build.env)" >&2
  exit 1
fi

update_url="${LAUNCHER_UPDATE_URL:-}"
if [ -z "$update_url" ] && [ -f build.env ]; then
  update_url="$(sed -n 's/^LAUNCHER_UPDATE_URL=//p' build.env | head -n1)"
fi

release_version() {
  if [ "${GITHUB_REF_TYPE:-}" = tag ]; then
    echo "$GITHUB_REF_NAME"
  else
    echo "$GITHUB_SHA"
  fi
}

lower="$(echo "$name" | tr '[:upper:]' '[:lower:]' | tr -d "'" | tr ' ' '_')"

{
  echo "LAUNCHER_NAME=$name"
  echo "LAUNCHER_UPDATE_URL=$update_url"
  echo "LOWER_LAUNCHER_NAME=$lower"
  echo "VERSION=$(release_version)"
} >> "$GITHUB_ENV"
