#!/usr/bin/env bash
set -euo pipefail

# Resolve the script relative to this file and the project relative to the caller.
exec bash "$(dirname -- "${BASH_SOURCE[0]}")/scripts/register_gemini.sh" "$@"
