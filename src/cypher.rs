//! Cypher query construction: qual/sort/limit pushdown and safe parameter
//! encoding using FalkorDB's parameterized query prefix (`CYPHER k=v ... query`).
//!
//! Pushdown strategy for the read path:
//!
//! - The table's base `query` option must end in a `RETURN` clause whose
//!   aliases match the foreign table column names.
//! - WHERE pushdown rewrites the final `RETURN` into `WITH`, appends
//!   `WHERE <conds>` referencing the aliases, then re-adds
//!   `RETURN <columns>`. Values are bound as `CYPHER` parameters, never
//!   spliced into the query text.
//! - ORDER BY and LIMIT are appended after the (possibly rebuilt) RETURN.
//! - If the base query already contains ORDER BY / SKIP / LIMIT / UNION,
//!   pushdown is skipped entirely and Postgres filters locally. This is
//!   always correct because Postgres re-checks quals on returned rows.

/// A parameter value bound via the `CYPHER` prefix.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CypherValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
}

impl CypherValue {
    /// Encode as a literal for the `CYPHER k=v` parameter prefix.
    fn encode(&self) -> String {
        match self {
            CypherValue::Str(s) => {
                // escape backslash and single quote; FalkorDB uses
                // single-quoted string literals in the CYPHER prefix
                let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
                format!("'{escaped}'")
            }
            CypherValue::Int(n) => n.to_string(),
            CypherValue::Float(f) => {
                if f.is_finite() {
                    f.to_string()
                } else {
                    "null".to_string()
                }
            }
            CypherValue::Bool(b) => b.to_string(),
            CypherValue::Null => "null".to_string(),
        }
    }
}

/// A WHERE condition candidate extracted from a Postgres qual.
#[derive(Debug)]
pub(crate) struct PushQual {
    pub field: String,
    /// Postgres operator name, e.g. "=", "<>", ">", "is", "is not".
    pub operator: String,
    /// None means the qual compares against NULL (for "is"/"is not").
    pub value: Option<CypherValue>,
}

/// Cypher identifiers we allow as pushdown targets: plain alias names only.
fn is_safe_identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Map a Postgres qual operator to its Cypher equivalent.
fn map_operator(op: &str) -> Option<&'static str> {
    match op {
        "=" => Some("="),
        "<>" | "!=" => Some("<>"),
        "<" => Some("<"),
        ">" => Some(">"),
        "<=" => Some("<="),
        ">=" => Some(">="),
        _ => None,
    }
}

/// Find the byte offset of the last top-level `RETURN` keyword
/// (case-insensitive, word-bounded, outside string literals).
fn find_last_return(query: &str) -> Option<usize> {
    let bytes = query.as_bytes();
    let lower = query.to_ascii_lowercase();
    let mut last = None;
    let mut in_str: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match in_str {
            Some(q) => {
                if c == b'\\' {
                    i += 1; // skip escaped char
                } else if c == q {
                    in_str = None;
                }
            }
            None => {
                if c == b'\'' || c == b'"' {
                    in_str = Some(c);
                } else if lower[i..].starts_with("return") {
                    let before_ok = i == 0
                        || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                    let after = i + 6;
                    let after_ok = after >= bytes.len()
                        || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                    if before_ok && after_ok {
                        last = Some(i);
                        i = after;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    last
}

/// True if the query contains a clause that makes appending unsafe.
fn has_terminal_clause(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    ["order by", " limit ", " skip ", " union "]
        .iter()
        .any(|kw| lower.contains(kw))
        || lower.ends_with(" limit")
        || lower.ends_with(" skip")
}

/// A sort key pushed down from Postgres.
#[derive(Debug)]
pub(crate) struct PushSort {
    pub field: String,
    pub reversed: bool,
}

/// Output of the scan query builder.
#[derive(Debug)]
pub(crate) struct ScanQuery {
    /// Full query text including the `CYPHER` parameter prefix when needed.
    pub query: String,
    /// True when every qual was pushed down (enables LIMIT pushdown).
    pub all_quals_pushed: bool,
}

/// Build the remote Cypher query for a scan.
///
/// `columns` are the foreign table column names (RETURN aliases); `_attrs`
/// is excluded from the rebuilt RETURN list automatically.
pub(crate) fn build_scan_query(
    base_query: &str,
    columns: &[String],
    quals: &[PushQual],
    sorts: &[PushSort],
    limit: Option<(i64, i64)>, // (offset, count)
) -> ScanQuery {
    let base = base_query.trim().trim_end_matches(';').trim();

    // pushdown requires a rewritable query and known column aliases
    let tgt_cols: Vec<&String> = columns.iter().filter(|c| c.as_str() != "_attrs").collect();
    let rewritable = !has_terminal_clause(base) && !tgt_cols.is_empty();

    if !rewritable {
        return ScanQuery {
            query: base.to_string(),
            all_quals_pushed: false,
        };
    }

    // collect pushable conditions and CYPHER parameters
    let mut params: Vec<(String, String)> = Vec::new();
    let mut conds: Vec<String> = Vec::new();
    let mut all_pushed = true;

    for q in quals {
        let field_ok =
            is_safe_identifier(&q.field) && tgt_cols.iter().any(|c| c.as_str() == q.field);
        if !field_ok {
            all_pushed = false;
            continue;
        }
        match (q.operator.as_str(), &q.value) {
            ("is", None) => conds.push(format!("{} IS NULL", q.field)),
            ("is not", None) => conds.push(format!("{} IS NOT NULL", q.field)),
            (op, Some(v)) => {
                if let Some(cy_op) = map_operator(op) {
                    let pname = format!("q{}", params.len());
                    params.push((pname.clone(), v.encode()));
                    conds.push(format!("{} {} ${}", q.field, cy_op, pname));
                } else {
                    all_pushed = false;
                }
            }
            _ => all_pushed = false,
        }
    }

    // rebuild query: replace last RETURN with WITH + WHERE + RETURN cols
    let mut query = if conds.is_empty() {
        base.to_string()
    } else if let Some(pos) = find_last_return(base) {
        let head = &base[..pos];
        let tail = &base[pos + "return".len()..];
        let col_list = tgt_cols
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{head}WITH{tail} WHERE {} RETURN {col_list}",
            conds.join(" AND ")
        )
    } else {
        // no RETURN found: cannot rewrite, run base query unfiltered
        all_pushed = false;
        base.to_string()
    };

    // ORDER BY pushdown (only safe alias fields)
    let sort_exprs: Vec<String> = sorts
        .iter()
        .filter(|s| is_safe_identifier(&s.field) && tgt_cols.iter().any(|c| c.as_str() == s.field))
        .map(|s| {
            if s.reversed {
                format!("{} DESC", s.field)
            } else {
                s.field.clone()
            }
        })
        .collect();
    if !sort_exprs.is_empty() && sort_exprs.len() == sorts.len() {
        query.push_str(&format!(" ORDER BY {}", sort_exprs.join(", ")));
    }

    // LIMIT pushdown: only when no filter is applied locally, otherwise we
    // could truncate rows Postgres still needs. Postgres re-applies
    // LIMIT/OFFSET locally, so push offset+count.
    if all_pushed {
        if let Some((offset, count)) = limit {
            let real_limit = offset.max(0) + count.max(0);
            query.push_str(&format!(" LIMIT {real_limit}"));
        }
    }

    prefix_params(&params, &query, all_pushed)
}

/// Build a parameterized write query from a Cypher template and named params.
pub(crate) fn build_write_query(template: &str, params: &[(String, CypherValue)]) -> String {
    let encoded: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (k.clone(), v.encode()))
        .collect();
    prefix_params(&encoded, template.trim().trim_end_matches(';'), true).query
}

/// Prepend the `CYPHER k=v ...` parameter prefix when parameters exist.
fn prefix_params(params: &[(String, String)], query: &str, all_quals_pushed: bool) -> ScanQuery {
    let query = if params.is_empty() {
        query.to_string()
    } else {
        let prefix = params
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ");
        format!("CYPHER {prefix} {query}")
    };
    ScanQuery {
        query,
        all_quals_pushed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_pushdown_returns_base_query() {
        let q = build_scan_query(
            "MATCH (n:Person) RETURN n.name AS name",
            &cols(&["name"]),
            &[],
            &[],
            None,
        );
        assert_eq!(q.query, "MATCH (n:Person) RETURN n.name AS name");
        assert!(q.all_quals_pushed);
    }

    #[test]
    fn equality_qual_rewrites_return_to_with() {
        let q = build_scan_query(
            "MATCH (r:Rider)-[:rides]->(t:Team) RETURN r.name AS name, t.name AS team",
            &cols(&["name", "team", "_attrs"]),
            &[PushQual {
                field: "team".into(),
                operator: "=".into(),
                value: Some(CypherValue::Str("Yamaha".into())),
            }],
            &[],
            None,
        );
        assert_eq!(
            q.query,
            "CYPHER q0='Yamaha' MATCH (r:Rider)-[:rides]->(t:Team) WITH r.name AS name, t.name AS team WHERE team = $q0 RETURN name, team"
        );
        assert!(q.all_quals_pushed);
    }

    #[test]
    fn string_values_are_escaped() {
        let q = build_scan_query(
            "MATCH (n) RETURN n.name AS name",
            &cols(&["name"]),
            &[PushQual {
                field: "name".into(),
                operator: "=".into(),
                value: Some(CypherValue::Str("O'Brien \\ co".into())),
            }],
            &[],
            None,
        );
        assert!(q.query.starts_with("CYPHER q0='O\\'Brien \\\\ co' "));
    }

    #[test]
    fn null_quals_use_is_null() {
        let q = build_scan_query(
            "MATCH (n) RETURN n.name AS name",
            &cols(&["name"]),
            &[PushQual {
                field: "name".into(),
                operator: "is".into(),
                value: None,
            }],
            &[],
            None,
        );
        assert!(q.query.contains("WHERE name IS NULL"));
    }

    #[test]
    fn unsupported_operator_is_skipped_and_blocks_limit() {
        let q = build_scan_query(
            "MATCH (n) RETURN n.name AS name",
            &cols(&["name"]),
            &[PushQual {
                field: "name".into(),
                operator: "~~".into(),
                value: Some(CypherValue::Str("%x%".into())),
            }],
            &[],
            Some((0, 10)),
        );
        // qual not pushed, so no WHERE and no LIMIT
        assert_eq!(q.query, "MATCH (n) RETURN n.name AS name");
        assert!(!q.all_quals_pushed);
    }

    #[test]
    fn unknown_column_is_not_pushed() {
        let q = build_scan_query(
            "MATCH (n) RETURN n.name AS name",
            &cols(&["name"]),
            &[PushQual {
                field: "other".into(),
                operator: "=".into(),
                value: Some(CypherValue::Int(1)),
            }],
            &[],
            None,
        );
        assert!(!q.query.contains("WHERE"));
        assert!(!q.all_quals_pushed);
    }

    #[test]
    fn sorts_and_limit_appended() {
        let q = build_scan_query(
            "MATCH (n) RETURN n.name AS name, n.age AS age",
            &cols(&["name", "age"]),
            &[],
            &[
                PushSort {
                    field: "age".into(),
                    reversed: true,
                },
                PushSort {
                    field: "name".into(),
                    reversed: false,
                },
            ],
            Some((5, 10)),
        );
        assert!(q.query.ends_with("ORDER BY age DESC, name LIMIT 15"));
    }

    #[test]
    fn base_query_with_limit_disables_pushdown() {
        let base = "MATCH (n) RETURN n.name AS name LIMIT 10";
        let q = build_scan_query(
            base,
            &cols(&["name"]),
            &[PushQual {
                field: "name".into(),
                operator: "=".into(),
                value: Some(CypherValue::Str("x".into())),
            }],
            &[],
            None,
        );
        assert_eq!(q.query, base);
        assert!(!q.all_quals_pushed);
    }

    #[test]
    fn return_inside_string_literal_is_ignored() {
        let base = "MATCH (n) WHERE n.note = 'please RETURN it' RETURN n.name AS name";
        let pos = find_last_return(base).unwrap();
        assert_eq!(&base[pos..pos + 6], "RETURN");
        assert!(base[..pos].contains("please"));
    }

    #[test]
    fn write_query_binds_params() {
        let q = build_write_query(
            "CREATE (r:Rider {name: $name, age: $age, active: $active})",
            &[
                ("name".into(), CypherValue::Str("Rossi".into())),
                ("age".into(), CypherValue::Int(46)),
                ("active".into(), CypherValue::Bool(true)),
            ],
        );
        assert_eq!(
            q,
            "CYPHER name='Rossi' age=46 active=true CREATE (r:Rider {name: $name, age: $age, active: $active})"
        );
    }

    #[test]
    fn numeric_qual_pushdown() {
        let q = build_scan_query(
            "MATCH (n) RETURN n.name AS name, n.age AS age",
            &cols(&["name", "age"]),
            &[PushQual {
                field: "age".into(),
                operator: ">=".into(),
                value: Some(CypherValue::Int(30)),
            }],
            &[],
            Some((0, 5)),
        );
        assert_eq!(
            q.query,
            "CYPHER q0=30 MATCH (n) WITH n.name AS name, n.age AS age WHERE age >= $q0 RETURN name, age LIMIT 5"
        );
    }
}
