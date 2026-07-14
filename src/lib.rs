//! FalkorDB Wasm Foreign Data Wrapper for Supabase Wrappers.
//!
//! Connects Postgres to a FalkorDB graph database through the FalkorDB
//! Browser REST API (HTTP + SSE), supporting reads with qual/sort/limit
//! pushdown and writes via parameterized Cypher templates.

#[allow(warnings)]
mod bindings;
mod client;
mod cypher;
mod schema;
mod sse;
mod types;

use serde_json::Value as JsonValue;

use bindings::{
    exports::supabase::wrappers::routines::Guest,
    supabase::wrappers::{
        stats, time,
        types::{
            Cell, Column, Context, FdwError, FdwResult, ImportForeignSchemaStmt, OptionsType,
            Row, TypeOid, Value,
        },
        utils,
    },
};

use client::FalkorClient;
use cypher::{CypherValue, PushQual, PushSort};
use types::{MappedCell, TargetType};

static FDW_NAME: &str = "FalkorDbFdw";

#[derive(Debug, Default)]
struct FalkorDbFdw {
    client: FalkorClient,
    default_timeout: String,
    default_graph: Option<String>,

    // scan state
    src_rows: Vec<JsonValue>,
    src_idx: usize,

    // modify state
    modify_graph: String,
    modify_timeout: String,
    rowid_col: String,
    insert_query: Option<String>,
    update_query: Option<String>,
    delete_query: Option<String>,
}

static mut INSTANCE: *mut FalkorDbFdw = std::ptr::null_mut::<FalkorDbFdw>();

impl FalkorDbFdw {
    fn init_instance() {
        let instance = Self::default();
        unsafe {
            INSTANCE = Box::leak(Box::new(instance));
        }
    }

    fn this_mut() -> &'static mut Self {
        unsafe { &mut (*INSTANCE) }
    }

    /// Resolve the target graph for a table: table option or server default.
    fn resolve_graph(&self, opts: &bindings::supabase::wrappers::types::Options) -> Result<String, FdwError> {
        match opts.get("graph") {
            Some(g) => Ok(g),
            None => self.default_graph.clone().ok_or_else(|| {
                "no 'graph' table option and no 'default_graph' server option set".to_string()
            }),
        }
    }

    /// Resolve the query timeout for a table: table option or server default.
    fn resolve_timeout(&self, opts: &bindings::supabase::wrappers::types::Options) -> String {
        opts.get("timeout_ms").unwrap_or_else(|| self.default_timeout.clone())
    }

    /// Map a host TypeOid to our host-independent target type.
    fn target_type(oid: &TypeOid) -> Result<TargetType, FdwError> {
        match oid {
            TypeOid::Bool => Ok(TargetType::Bool),
            TypeOid::I8 => Ok(TargetType::I8),
            TypeOid::I16 => Ok(TargetType::I16),
            TypeOid::I32 => Ok(TargetType::I32),
            TypeOid::I64 => Ok(TargetType::I64),
            TypeOid::F32 => Ok(TargetType::F32),
            TypeOid::F64 => Ok(TargetType::F64),
            TypeOid::Numeric => Ok(TargetType::Numeric),
            TypeOid::String => Ok(TargetType::String),
            TypeOid::Timestamp => Ok(TargetType::Timestamp),
            TypeOid::Timestamptz => Ok(TargetType::Timestamptz),
            TypeOid::Json => Ok(TargetType::Json),
            _ => Err(format!("column type {oid:?} is not supported")),
        }
    }

    /// Convert one source row value into a Postgres cell for a target column.
    fn src_to_cell(&self, src_row: &JsonValue, tgt_col: &Column) -> Result<Option<Cell>, FdwError> {
        let tgt_col_name = tgt_col.name();

        // full source row as JSON in the '_attrs' column
        if tgt_col_name == "_attrs" {
            return Ok(Some(Cell::Json(src_row.to_string())));
        }

        let src = src_row
            .as_object()
            .and_then(|v| v.get(&tgt_col_name))
            .ok_or(format!(
                "source column '{tgt_col_name}' not found; make sure the Cypher RETURN clause aliases it (e.g. 'RETURN n.{tgt_col_name} AS {tgt_col_name}')"
            ))?;

        let mapped = types::json_to_cell(src, Self::target_type(&tgt_col.type_oid())?)
            .map_err(|e| format!("column '{tgt_col_name}': {e}"))?;

        let cell = match mapped {
            MappedCell::Null => None,
            MappedCell::Bool(v) => Some(Cell::Bool(v)),
            MappedCell::I8(v) => Some(Cell::I8(v)),
            MappedCell::I16(v) => Some(Cell::I16(v)),
            MappedCell::I32(v) => Some(Cell::I32(v)),
            MappedCell::I64(v) => Some(Cell::I64(v)),
            MappedCell::F32(v) => Some(Cell::F32(v)),
            MappedCell::F64(v) => Some(Cell::F64(v)),
            MappedCell::Numeric(v) => Some(Cell::Numeric(v)),
            MappedCell::String(v) => Some(Cell::String(v)),
            MappedCell::Json(v) => Some(Cell::Json(v)),
            MappedCell::TimestampStr(s) => {
                let ts = time::parse_from_rfc3339(&s)?;
                match tgt_col.type_oid() {
                    TypeOid::Timestamptz => Some(Cell::Timestamptz(ts)),
                    _ => Some(Cell::Timestamp(ts)),
                }
            }
        };

        Ok(cell)
    }

    /// Extract pushdown-eligible quals from the scan context.
    fn extract_quals(ctx: &Context) -> Vec<PushQual> {
        ctx.get_quals()
            .iter()
            .map(|q| {
                let op = q.operator();
                let value = match q.value() {
                    Value::Cell(cell) => match &cell {
                        // 'x is null' arrives as operator "is" + string "null"
                        Cell::String(s) if s == "null" && (op == "is" || op == "is not") => None,
                        _ => Self::cell_to_cypher_value(&cell),
                    },
                    // array values (IN lists) are not pushed down
                    Value::Array(_) => Some(CypherValue::Null),
                };
                // unsupported cell types → mark unpushable via bogus operator
                match value {
                    Some(CypherValue::Null) if op != "is" && op != "is not" => PushQual {
                        field: q.field(),
                        operator: "<unsupported>".to_string(),
                        value: Some(CypherValue::Null),
                    },
                    v => PushQual {
                        field: q.field(),
                        operator: op,
                        value: v,
                    },
                }
            })
            .collect()
    }

    /// Convert a host cell to a Cypher parameter value; None if unsupported.
    fn cell_to_cypher_value(cell: &Cell) -> Option<CypherValue> {
        match cell {
            Cell::Bool(v) => Some(CypherValue::Bool(*v)),
            Cell::I8(v) => Some(CypherValue::Int(*v as i64)),
            Cell::I16(v) => Some(CypherValue::Int(*v as i64)),
            Cell::I32(v) => Some(CypherValue::Int(*v as i64)),
            Cell::I64(v) => Some(CypherValue::Int(*v)),
            Cell::F32(v) => Some(CypherValue::Float(*v as f64)),
            Cell::F64(v) => Some(CypherValue::Float(*v)),
            Cell::Numeric(v) => Some(CypherValue::Float(*v)),
            Cell::String(v) => Some(CypherValue::Str(v.clone())),
            Cell::Json(v) => Some(CypherValue::Str(v.clone())),
            _ => None,
        }
    }

    /// Fetch rows for a scan (regular query or meta object) into src_rows.
    fn fetch_scan_rows(&mut self, ctx: &Context) -> FdwResult {
        self.src_rows.clear();
        self.src_idx = 0;

        let opts = ctx.get_options(&OptionsType::Table);

        // meta tables: object 'graphs' | 'labels'
        if let Some(object) = opts.get("object") {
            let rows = match object.as_str() {
                "graphs" => schema::fetch_graphs(&self.client, FDW_NAME)?,
                "labels" => {
                    let graph = self.resolve_graph(&opts)?;
                    schema::fetch_labels(&self.client, &graph, FDW_NAME)?
                }
                other => return Err(format!("unknown meta object '{other}', expected 'graphs' or 'labels'")),
            };
            self.src_rows = rows;
            return Ok(());
        }

        // regular table: base Cypher query with pushdown
        let base_query = opts.require("query")?;
        let graph = self.resolve_graph(&opts)?;
        let timeout = self.resolve_timeout(&opts);
        let readonly = opts.get("readonly").map(|v| v == "true").unwrap_or(false);

        let columns: Vec<String> = ctx.get_columns().iter().map(|c| c.name()).collect();
        let quals = Self::extract_quals(ctx);
        let sorts: Vec<PushSort> = ctx
            .get_sorts()
            .iter()
            .map(|s| PushSort {
                field: s.field(),
                reversed: s.reversed(),
            })
            .collect();
        let limit = ctx.get_limit().map(|l| (l.offset(), l.count()));

        let scan = cypher::build_scan_query(&base_query, &columns, &quals, &sorts, limit);

        if !quals.is_empty() && !scan.all_quals_pushed {
            utils::report_info(&format!(
                "{FDW_NAME}: some WHERE conditions were not pushed down and will be applied locally by Postgres"
            ));
        }

        let result = self
            .client
            .run_query(&graph, &scan.query, &timeout, readonly, FDW_NAME)?;
        self.src_rows = result.rows;

        Ok(())
    }

    /// Run a parameterized write query built from a table option template.
    fn run_write(&self, template: &str, params: &[(String, CypherValue)]) -> FdwResult {
        let query = cypher::build_write_query(template, params);
        let result = self
            .client
            .run_query(&self.modify_graph, &query, &self.modify_timeout, false, FDW_NAME)?;
        // surface FalkorDB write statistics (e.g. "Nodes created: 1")
        if let Some(meta) = result.metadata.as_array() {
            let stats_msg: Vec<String> = meta
                .iter()
                .filter_map(|m| m.as_str().map(|s| s.to_string()))
                .collect();
            if !stats_msg.is_empty() {
                utils::report_info(&format!("{FDW_NAME}: {}", stats_msg.join(", ")));
            }
        }
        Ok(())
    }

    /// Collect named Cypher parameters from a row's columns and cells.
    fn row_to_params(row: &Row) -> Result<Vec<(String, CypherValue)>, FdwError> {
        row.cols()
            .iter()
            .zip(row.cells().iter())
            .filter(|(col, _)| col.as_str() != "_attrs")
            .map(|(col, cell)| {
                let value = match cell {
                    None => CypherValue::Null,
                    Some(c) => Self::cell_to_cypher_value(c).ok_or(format!(
                        "column '{col}' type is not supported as a Cypher write parameter"
                    ))?,
                };
                Ok((col.clone(), value))
            })
            .collect()
    }
}

impl Guest for FalkorDbFdw {
    fn host_version_requirement() -> String {
        // semver ref: https://docs.rs/semver/latest/semver/enum.Op.html
        "^0.1.0".to_string()
    }

    fn init(ctx: &Context) -> FdwResult {
        Self::init_instance();
        let this = Self::this_mut();

        let opts = ctx.get_options(&OptionsType::Server);
        this.client.base_url = opts.require("api_url")?;
        this.default_timeout = opts.require_or("default_timeout_ms", "30000");
        this.default_graph = opts.get("default_graph");
        this.client.max_retries = opts
            .require_or("max_retries", "3")
            .parse::<u32>()
            .map_err(|_| "server option 'max_retries' must be a number".to_string())?;
        this.client.retry_backoff_ms = opts
            .require_or("retry_backoff_ms", "1000")
            .parse::<u64>()
            .map_err(|_| "server option 'retry_backoff_ms' must be a number".to_string())?;

        // auth: static token (dev) or Supabase Vault secret (production)
        let api_token = match opts.get("api_token") {
            Some(token) => token,
            None => {
                let token_id = opts.require("api_token_id").map_err(|_| {
                    "server requires either 'api_token' or 'api_token_id' (Vault) option"
                        .to_string()
                })?;
                utils::get_vault_secret(&token_id)
                    .ok_or(format!("cannot get secret '{token_id}' from Supabase Vault"))?
            }
        };

        this.client.headers = vec![
            ("user-agent".to_string(), "Wrappers FalkorDB FDW".to_string()),
            ("accept".to_string(), "text/event-stream".to_string()),
            ("authorization".to_string(), format!("Bearer {api_token}")),
        ];

        stats::inc_stats(FDW_NAME, stats::Metric::CreateTimes, 1);

        Ok(())
    }

    fn begin_scan(ctx: &Context) -> FdwResult {
        Self::this_mut().fetch_scan_rows(ctx)
    }

    fn iter_scan(ctx: &Context, row: &Row) -> Result<Option<u32>, FdwError> {
        let this = Self::this_mut();

        if this.src_idx >= this.src_rows.len() {
            stats::inc_stats(FDW_NAME, stats::Metric::RowsIn, this.src_rows.len() as i64);
            stats::inc_stats(FDW_NAME, stats::Metric::RowsOut, this.src_rows.len() as i64);
            return Ok(None);
        }

        let src_row = &this.src_rows[this.src_idx];
        for tgt_col in ctx.get_columns() {
            let cell = this.src_to_cell(src_row, &tgt_col)?;
            row.push(cell.as_ref());
        }

        this.src_idx += 1;

        Ok(Some(0))
    }

    fn re_scan(ctx: &Context) -> FdwResult {
        Self::this_mut().fetch_scan_rows(ctx)
    }

    fn end_scan(_ctx: &Context) -> FdwResult {
        let this = Self::this_mut();
        this.src_rows.clear();
        this.src_idx = 0;
        Ok(())
    }

    fn begin_modify(ctx: &Context) -> FdwResult {
        let this = Self::this_mut();
        let opts = ctx.get_options(&OptionsType::Table);

        if opts.get("readonly").map(|v| v == "true").unwrap_or(false) {
            return Err("foreign table is marked readonly; writes are disabled".to_string());
        }

        this.modify_graph = this.resolve_graph(&opts)?;
        this.modify_timeout = this.resolve_timeout(&opts);
        this.rowid_col = opts.require("rowid_column")?;
        this.insert_query = opts.get("insert_query");
        this.update_query = opts.get("update_query");
        this.delete_query = opts.get("delete_query");

        Ok(())
    }

    fn insert(_ctx: &Context, row: &Row) -> FdwResult {
        let this = Self::this_mut();
        let template = this
            .insert_query
            .clone()
            .ok_or("table option 'insert_query' is required for INSERT".to_string())?;
        let params = Self::row_to_params(row)?;
        this.run_write(&template, &params)?;
        stats::inc_stats(FDW_NAME, stats::Metric::RowsOut, 1);
        Ok(())
    }

    fn update(_ctx: &Context, rowid: Cell, new_row: &Row) -> FdwResult {
        let this = Self::this_mut();
        let template = this
            .update_query
            .clone()
            .ok_or("table option 'update_query' is required for UPDATE".to_string())?;
        let mut params = Self::row_to_params(new_row)?;
        let rowid_value = Self::cell_to_cypher_value(&rowid)
            .ok_or("rowid column type is not supported".to_string())?;
        params.push(("rowid".to_string(), rowid_value));
        this.run_write(&template, &params)?;
        stats::inc_stats(FDW_NAME, stats::Metric::RowsOut, 1);
        Ok(())
    }

    fn delete(_ctx: &Context, rowid: Cell) -> FdwResult {
        let this = Self::this_mut();
        let template = this
            .delete_query
            .clone()
            .ok_or("table option 'delete_query' is required for DELETE".to_string())?;
        let rowid_value = Self::cell_to_cypher_value(&rowid)
            .ok_or("rowid column type is not supported".to_string())?;
        this.run_write(&template, &[("rowid".to_string(), rowid_value)])?;
        Ok(())
    }

    fn end_modify(_ctx: &Context) -> FdwResult {
        Ok(())
    }

    fn import_foreign_schema(
        ctx: &Context,
        stmt: ImportForeignSchemaStmt,
    ) -> Result<Vec<String>, FdwError> {
        let opts = ctx.get_options(&OptionsType::ImportSchema);
        Ok(schema::import_schema_ddl(&stmt.server_name, opts.get("graph")))
    }
}

bindings::export!(FalkorDbFdw with_types_in bindings);
