#!/usr/bin/env bash
set -euo pipefail

identity="${DIVE_DEV_SIGN_IDENTITY:-${GRAPH_DEV_SIGN_IDENTITY:-}}"

if [[ "${1:-}" == "--sign-and-run" ]]; then
  shift
  if ! codesign --force --sign "$identity" --identifier dive "$1" 2>/dev/null; then
    echo "cargo-signed: couldn't sign with \"$identity\"; running unsigned. Check it with: security find-identity -v -p codesigning" >&2
  fi
  exec "$@"
fi

if [[ -z "$identity" || "$(uname)" != "Darwin" ]]; then
  exec cargo "$@"
fi

script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"
exec cargo --config "target.'cfg(target_os = \"macos\")'.runner = ['$script', '--sign-and-run']" "$@"
