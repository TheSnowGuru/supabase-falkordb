//! Meta tables (graph/label discovery) and IMPORT FOREIGN SCHEMA support.

use serde_json::{json, Value as JsonValue};

use crate::client::{url_encode, FalkorClient};

/// Fetch the graph list (`GET /api/graph`) as meta rows: `{name, _attrs}`.
pub(crate) fn fetch_graphs(client: &FalkorClient, fdw_name: &str) -> Result<Vec<JsonValue>, String> {
    let resp = client.get_json("/api/graph", fdw_name)?;
    // Browser returns {"opts": ["graph1", ...]} (older versions: {"result": [...]})
    let names = resp["opts"]
        .as_array()
        .or_else(|| resp["result"].as_array())
        .ok_or("unexpected response from GET /api/graph")?;
    Ok(names
        .iter()
        .filter_map(|n| n.as_str())
        .map(|n| json!({ "name": n }))
        .collect())
}

/// Fetch node labels of a graph (`GET /api/graph/{g}/info?type=(label)`)
/// as meta rows: `{label, _attrs}`.
pub(crate) fn fetch_labels(
    client: &FalkorClient,
    graph: &str,
    fdw_name: &str,
) -> Result<Vec<JsonValue>, String> {
    let path = format!(
        "/api/graph/{}/info?type={}",
        url_encode(graph),
        url_encode("(label)"),
    );
    let resp = client.get_json(&path, fdw_name)?;
    // {"result": {"data": [{"(label)": "Person"}, ...]}}
    let rows = resp["result"]["data"]
        .as_array()
        .ok_or("unexpected response from graph info endpoint")?;
    Ok(rows
        .iter()
        .filter_map(|r| r["(label)"].as_str())
        .map(|l| json!({ "label": l }))
        .collect())
}

/// Generate foreign table DDL for IMPORT FOREIGN SCHEMA.
///
/// Always emits the graph list meta table; emits the labels meta table too
/// when a `graph` option is given in the IMPORT statement OPTIONS clause.
pub(crate) fn import_schema_ddl(server_name: &str, graph: Option<String>) -> Vec<String> {
    let mut ddl = vec![format!(
        r#"create foreign table if not exists falkordb_graphs (
  name text,
  _attrs jsonb
)
server {server_name} options (
  object 'graphs'
)"#
    )];

    if let Some(graph) = graph {
        // escape single quotes for the SQL option literal
        let graph_sql = graph.replace('\'', "''");
        ddl.push(format!(
            r#"create foreign table if not exists falkordb_labels (
  label text,
  _attrs jsonb
)
server {server_name} options (
  object 'labels',
  graph '{graph_sql}'
)"#
        ));
    }

    ddl
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddl_always_includes_graphs_table() {
        let ddl = import_schema_ddl("falkordb_server", None);
        assert_eq!(ddl.len(), 1);
        assert!(ddl[0].contains("falkordb_graphs"));
        assert!(ddl[0].contains("server falkordb_server"));
    }

    #[test]
    fn ddl_includes_labels_when_graph_given() {
        let ddl = import_schema_ddl("s", Some("MotoGP".to_string()));
        assert_eq!(ddl.len(), 2);
        assert!(ddl[1].contains("graph 'MotoGP'"));
    }

    #[test]
    fn graph_name_quotes_are_escaped_in_ddl() {
        let ddl = import_schema_ddl("s", Some("it's".to_string()));
        assert!(ddl[1].contains("graph 'it''s'"));
    }
}
