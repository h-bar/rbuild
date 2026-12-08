#!/usr/bin/env bash
set -euo pipefail
scripts=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
case $(uname -s) in
    Darwin) exec python3 "$scripts/setup-macos.py" "$@" ;;
    Linux) exec bash "$scripts/setup-linux.sh" "$@" ;;
    *) printf 'setup: supported clients are macOS and Linux\n' >&2; exit 1 ;;
esac
