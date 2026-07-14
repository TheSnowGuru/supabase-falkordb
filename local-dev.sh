#!/usr/bin/env bash
# Convenience wrapper: build, verify, and copy the Wasm FDW into a local
# Supabase db container. Equivalent to:
#   ./scripts/verify-fdw.sh --copy-to-supabase

set -euo pipefail
exec "$(dirname "$0")/scripts/verify-fdw.sh" --copy-to-supabase "$@"
