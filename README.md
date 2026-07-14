# Supabase FalkorDB Integration

Query FalkorDB graph data from Postgres with plain SQL using a Supabase Wasm foreign data wrapper.

## Quick start

### 1. Run FalkorDB

```bash
docker run -p 6379:6379 -p 3000:3000 -it --rm falkordb/falkordb:latest
```

### 2. Install

See [`sql/setup.sql`](sql/setup.sql) for the full DDL. Requires Supabase Wrappers >= 0.4.1.

```sql
create extension if not exists wrappers with schema extensions;
create foreign data wrapper wasm_wrapper
  handler wasm_fdw_handler validator wasm_fdw_validator;
```

Pin the Wasm artifact from [GitHub Releases](https://github.com/TheSnowGuru/supabase-falkordb/releases).

### 3. Basic example

```sql
select name, team
from falkordb_private.riders
where team = 'Yamaha'
limit 10;
```

## Supported features

- Wasm FDW for Supabase Postgres (Wrappers >= 0.4.1)
- Read/write via parameterized Cypher templates
- WHERE / ORDER BY / LIMIT pushdown
- Supabase Vault for JWT secrets
- Private schema + SECURITY DEFINER patterns

## Architecture

```mermaid
flowchart LR
  subgraph platform [Supabase]
    App[Your application]
    DataLayer[Postgres + Wasm FDW]
  end
  subgraph falkordb [FalkorDB]
    Browser[Browser REST API]
    Graph[Graph engine]
  end
  App --> DataLayer
  DataLayer --> Browser
  Browser --> Graph
```

## FalkorDB Cloud Discount

Use code `THESNOWGURU` for 10% off FalkorDB Cloud.
Using this code also supports the continued maintenance of this connector.

[Create a FalkorDB Cloud account](https://falkordb.com/supa?ref=supabase-connector)

## Other FalkorDB connectors

- Firebase (coming soon)
- Amazon Bedrock (coming soon)
- Google Vertex AI (coming soon)
- [Development monorepo](https://github.com/TheSnowGuru/falkordb-connectors)

## Production support

Report issues and request features on [GitHub](https://github.com/TheSnowGuru/falkordb-connectors/issues).

## License

MIT — see [LICENSE](LICENSE).
