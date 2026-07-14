-- FalkorDB Wasm FDW: one-time setup on a Supabase project.
--
-- Requires the Wrappers extension >= 0.4.1:
--   select * from pg_available_extension_versions where name = 'wrappers';

create extension if not exists wrappers with schema extensions;

create foreign data wrapper wasm_wrapper
  handler wasm_fdw_handler
  validator wasm_fdw_validator;

-- Store the FalkorDB Browser JWT in Supabase Vault (recommended for
-- production). Copy the returned secret id into the server options below.
-- select vault.create_secret('<your JWT token>', 'falkordb_jwt', 'FalkorDB Browser API token');

create server falkordb_server
  foreign data wrapper wasm_wrapper
  options (
    -- pin the release artifact: url, name, version, and checksum
    -- (values come from the README.txt of the GitHub release)
    fdw_package_url 'https://github.com/TheSnowGuru/supabase-falkordb/releases/download/v0.1.0/falkordb_fdw.wasm',
    fdw_package_name 'falkordb:falkordb-fdw',
    fdw_package_version '0.1.0',
    fdw_package_checksum '<sha256 from release checksum.txt>',

    -- FalkorDB Browser base URL. The official falkordb/falkordb Docker
    -- image serves the Browser (REST API) on port 3000.
    api_url 'https://your-falkordb-browser.example.com',

    -- Authentication (choose one):
    --   api_token_id: Supabase Vault secret id holding the JWT (production)
    --   api_token:    the raw JWT (development only)
    api_token_id '<vault secret id>',

    -- optional settings and their defaults:
    default_timeout_ms '30000',   -- Browser query timeout parameter
    -- default_graph 'MyGraph',   -- fallback when a table omits 'graph'
    max_retries '3',              -- retries on HTTP 429/502/503/504
    retry_backoff_ms '1000'       -- base backoff, doubled per retry
  );

-- Keep all foreign tables in a private schema: FDW tables do not support
-- row level security, so they must never be exposed through the Data API.
create schema if not exists falkordb_private;
revoke all on schema falkordb_private from public;
revoke all on schema falkordb_private from anon, authenticated;

-- Bootstrap discovery meta tables (falkordb_graphs, falkordb_labels):
import foreign schema falkordb_meta
  from server falkordb_server
  into falkordb_private
  options (graph 'MyGraph');  -- omit 'graph' to import only falkordb_graphs

-- List all graphs on the FalkorDB instance:
-- select name from falkordb_private.falkordb_graphs;
