#!/usr/bin/env bash
# Local verification for the FalkorDB Wasm FDW.
#
# Replaces the GitHub Actions release workflow for day-to-day development:
#   - ensures Rust / wasm32 / cargo-component are available
#   - generates bindings, runs unit tests
#   - builds the release .wasm artifact
#   - writes dist/ with checksum.txt and README.txt (install DDL)
#
# Usage:
#   ./scripts/verify-fdw.sh                 # test + release build + dist/
#   ./scripts/verify-fdw.sh --test-only     # unit tests only
#   ./scripts/verify-fdw.sh --integration   # also smoke-test FalkorDB Browser HTTP
#   ./scripts/verify-fdw.sh --copy-to-supabase  # copy wasm into local Supabase db container
#   ./scripts/verify-fdw.sh --start-falkordb    # start FalkorDB via docker compose first
#
# Environment overrides:
#   FALKORDB_URL      Browser base URL (default http://localhost:3000)
#   FALKORDB_GRAPH    Graph name for integration query (default falkordb_fdw_test)
#   SKIP_TOOLCHAIN=1  skip auto-install of rust target / cargo-component

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

MODE="full"
START_FALKORDB=0
COPY_TO_SUPABASE=0
RUN_INTEGRATION=0

for arg in "$@"; do
  case "$arg" in
    --test-only) MODE="test" ;;
    --integration) RUN_INTEGRATION=1 ;;
    --start-falkordb) START_FALKORDB=1; RUN_INTEGRATION=1 ;;
    --copy-to-supabase) COPY_TO_SUPABASE=1 ;;
    -h|--help)
      sed -n '2,18p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown argument: $arg (try --help)" >&2
      exit 1
      ;;
  esac
done

log() { printf '==> %s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || fail "missing required command: $1"
}

ensure_toolchain() {
  if [[ "${SKIP_TOOLCHAIN:-}" == "1" ]]; then
    return
  fi

  require_cmd rustc
  require_cmd cargo

  if ! rustup target list --installed | grep -q '^wasm32-unknown-unknown$'; then
    log "adding wasm32-unknown-unknown target"
    rustup target add wasm32-unknown-unknown
  fi

  if ! cargo component --version >/dev/null 2>&1; then
    log "installing cargo-component"
    cargo install cargo-component --locked
  fi
}

read_metadata() {
  # cargo metadata is the same source the GitHub workflow uses
  local meta
  meta="$(cargo metadata --format-version 1 --no-deps --offline)"
  PROJECT="$(echo "$meta" | python3 -c "import json,sys; print(json.load(sys.stdin)['packages'][0]['name'])")"
  PACKAGE="$(echo "$meta" | python3 -c "import json,sys; print(json.load(sys.stdin)['packages'][0]['metadata']['component']['package'])")"
  VERSION="$(echo "$meta" | python3 -c "import json,sys; print(json.load(sys.stdin)['packages'][0]['version'])")"
}

run_unit_tests() {
  log "generating Wasm bindings (debug build)"
  cargo component build --target wasm32-unknown-unknown

  log "running unit tests"
  cargo test
}

build_release() {
  log "building release Wasm component"
  cargo component build --release --target wasm32-unknown-unknown

  WASM_PATH="target/wasm32-unknown-unknown/release/${PROJECT}.wasm"
  [[ -f "$WASM_PATH" ]] || fail "expected artifact not found: $WASM_PATH"

  # basic sanity: wasm magic bytes \0asm
  local magic
  magic="$(dd if="$WASM_PATH" bs=1 count=4 2>/dev/null | xxd -p)"
  [[ "$magic" == "0061736d" ]] || fail "artifact is not a valid wasm file: $WASM_PATH"
}

write_dist() {
  local dist="$ROOT/dist/v${VERSION}"
  mkdir -p "$dist"

  cp "$WASM_PATH" "$dist/${PROJECT}.wasm"
  chmod +r "$dist/${PROJECT}.wasm"

  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$dist/${PROJECT}.wasm" | tee "$dist/checksum.txt"
  else
    sha256sum "$dist/${PROJECT}.wasm" | tee "$dist/checksum.txt"
  fi
  CHECKSUM="$(awk '{print $1}' "$dist/checksum.txt")"

  local repo="${PUBLIC_RELEASE_REPO:-TheSnowGuru/supabase-falkordb}"

  cat >"$dist/README.txt" <<EOF
To use the FalkorDB Wasm foreign data wrapper on Supabase, create a foreign
server and foreign table like below,

create extension if not exists wrappers with schema extensions;

create foreign data wrapper wasm_wrapper
  handler wasm_fdw_handler
  validator wasm_fdw_validator;

create server falkordb_server
  foreign data wrapper wasm_wrapper
  options (
    fdw_package_url 'https://github.com/${repo}/releases/download/v${VERSION}/${PROJECT}.wasm',
    fdw_package_name '${PACKAGE}',
    fdw_package_version '${VERSION}',
    fdw_package_checksum '${CHECKSUM}',

    -- FalkorDB Browser base URL (official Docker image serves it on :3000)
    api_url 'https://your-falkordb-browser.example.com',

    -- JWT auth: Supabase Vault in production, or api_token for local dev
    api_token_id '<vault secret id>',

    default_timeout_ms '30000'
  );

create schema if not exists falkordb_private;

create foreign table falkordb_private.riders (
  name text,
  team text,
  _attrs jsonb
)
  server falkordb_server
  options (
    graph 'MotoGP',
    query 'MATCH (r:Rider)-[:rides]->(t:Team) RETURN r.name AS name, t.name AS team',
    rowid_column 'name',
    insert_query 'CREATE (r:Rider {name: \$name})-[:rides]->(:Team {name: \$team})',
    update_query 'MATCH (r:Rider {name: \$rowid}) SET r.name = \$name',
    delete_query 'MATCH (r:Rider {name: \$rowid}) DETACH DELETE r'
  );

For local Supabase development, copy the wasm into your db container and use:
  fdw_package_url 'file:///${PROJECT}.wasm'

Artifact directory: ${dist}
EOF

  log "wrote release bundle to $dist"
  log "  wasm:      $dist/${PROJECT}.wasm"
  log "  checksum:  $CHECKSUM"
  log "  install:   $dist/README.txt"
}

copy_to_supabase() {
  require_cmd docker
  local container
  container="$(docker ps --format '{{.Names}}' | grep -E 'supabase_db_' | head -1 || true)"
  [[ -n "$container" ]] || fail "no running supabase_db_* container found (start Supabase local first)"

  log "copying ${PROJECT}.wasm to container $container:/"
  docker cp "$WASM_PATH" "${container}:/${PROJECT}.wasm"
  log "use fdw_package_url 'file:///${PROJECT}.wasm' in CREATE SERVER"
}

start_falkordb() {
  require_cmd docker
  local compose_file="$ROOT/docker-compose.fdw-test.yml"
  [[ -f "$compose_file" ]] || fail "missing $compose_file"

  log "starting FalkorDB test stack (docker compose)"
  docker compose -f "$compose_file" up -d --wait
}

wait_for_falkordb() {
  local base="${FALKORDB_URL:-http://localhost:3000}"
  local tries=30
  log "waiting for FalkorDB Browser at $base"
  while (( tries > 0 )); do
    if curl -fsS "$base/api/status" >/dev/null 2>&1; then
      log "FalkorDB Browser is up"
      return
    fi
    tries=$((tries - 1))
    sleep 2
  done
  fail "FalkorDB Browser not reachable at $base (run with --start-falkordb or start docker manually)"
}

run_integration_smoke() {
  local base="${FALKORDB_URL:-http://localhost:3000}"
  local graph="${FALKORDB_GRAPH:-falkordb_fdw_test}"
  require_cmd curl
  require_cmd python3

  if [[ "$START_FALKORDB" == "1" ]]; then
    start_falkordb
  fi
  wait_for_falkordb

  log "minting Browser JWT for integration smoke test"
  local token_resp token
  token_resp="$(curl -fsS -X POST "$base/api/auth/tokens/credentials" \
    -H 'Content-Type: application/json' \
    -d '{"username":"default","password":"","host":"falkordb","port":"6379","tls":"false"}')"
  token="$(echo "$token_resp" | python3 -c "import json,sys; print(json.load(sys.stdin)['token'])")"
  [[ -n "$token" ]] || fail "could not mint FalkorDB JWT: $token_resp"

  log "seeding test graph '$graph'"
  local seed_query="CREATE (:Rider {name:'Integration Test'})-[:rides]->(:Team {name:'Test Team'})"
  local seed_url="$base/api/graph/$(python3 -c "import urllib.parse,sys; print(urllib.parse.quote(sys.argv[1]))" "$graph")"
  curl -fsS -N -G "$seed_url" \
    -H "Authorization: Bearer $token" \
    -H "Accept: text/event-stream" \
    --data-urlencode "query=$seed_query" \
    --data-urlencode "timeout=30000" \
    -o /tmp/falkordb-fdw-seed.sse || fail "seed query failed"

  log "running read query against '$graph'"
  local read_query="MATCH (r:Rider)-[:rides]->(t:Team) RETURN r.name AS name, t.name AS team LIMIT 5"
  curl -fsS -N -G "$seed_url" \
    -H "Authorization: Bearer $token" \
    -H "Accept: text/event-stream" \
    --data-urlencode "query=$read_query" \
    --data-urlencode "timeout=30000" \
    -o /tmp/falkordb-fdw-read.sse || fail "read query failed"

  python3 - <<'PY'
import pathlib, sys
body = pathlib.Path("/tmp/falkordb-fdw-read.sse").read_text()
if "event: result" not in body and '"data"' not in body:
    print("integration response missing result payload:", body[:500], file=sys.stderr)
    sys.exit(1)
if "Integration Test" not in body:
    print("integration response missing seeded row:", body[:500], file=sys.stderr)
    sys.exit(1)
print("integration smoke test passed (SSE contains seeded row)")
PY
}

main() {
  ensure_toolchain
  read_metadata

  case "$MODE" in
    test)
      run_unit_tests
      log "unit tests passed"
      ;;
    full)
      run_unit_tests
      build_release
      write_dist
      if [[ "$RUN_INTEGRATION" == "1" ]]; then
        run_integration_smoke
      fi
      if [[ "$COPY_TO_SUPABASE" == "1" ]]; then
        copy_to_supabase
      fi
      log "verify-fdw completed successfully"
      ;;
  esac
}

main "$@"
