//! Mapping from FalkorDB JSON result values to Postgres cell values.
//!
//! This module is host-independent: it maps a `serde_json::Value` plus a
//! target column type into an intermediate [`MappedCell`], which `lib.rs`
//! converts into a Wasm host `Cell`.

use serde_json::Value as JsonValue;

/// Foreign table column types we support, mirrored from the host `TypeOid`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TargetType {
    Bool,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
    Numeric,
    String,
    Timestamp,
    Timestamptz,
    Json,
}

/// Host-independent cell value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MappedCell {
    Bool(bool),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    Numeric(f64),
    String(String),
    /// RFC3339 string to be parsed by the host time interface.
    TimestampStr(String),
    Json(String),
    Null,
}

/// Convert a FalkorDB result value to the target column type.
///
/// Graph entities (nodes, edges, paths, maps, arrays) are only convertible
/// to `jsonb` columns; scalars map to their natural Postgres types.
pub(crate) fn json_to_cell(src: &JsonValue, tgt: TargetType) -> Result<MappedCell, String> {
    if src.is_null() {
        return Ok(MappedCell::Null);
    }

    let unsupported = |t: &str| {
        Err(format!(
            "cannot convert source value {src} to column type {t}"
        ))
    };

    match tgt {
        TargetType::Bool => match src {
            JsonValue::Bool(b) => Ok(MappedCell::Bool(*b)),
            // FalkorDB sometimes surfaces booleans as "true"/"false" strings
            JsonValue::String(s) if s == "true" => Ok(MappedCell::Bool(true)),
            JsonValue::String(s) if s == "false" => Ok(MappedCell::Bool(false)),
            _ => unsupported("boolean"),
        },
        TargetType::I8 => src
            .as_i64()
            .and_then(|v| i8::try_from(v).ok())
            .map(MappedCell::I8)
            .ok_or_else(|| format!("cannot convert {src} to \"char\"")),
        TargetType::I16 => src
            .as_i64()
            .and_then(|v| i16::try_from(v).ok())
            .map(MappedCell::I16)
            .ok_or_else(|| format!("cannot convert {src} to smallint")),
        TargetType::I32 => src
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .map(MappedCell::I32)
            .ok_or_else(|| format!("cannot convert {src} to integer")),
        TargetType::I64 => match src.as_i64() {
            Some(v) => Ok(MappedCell::I64(v)),
            None => unsupported("bigint"),
        },
        TargetType::F32 => match src.as_f64() {
            Some(v) => Ok(MappedCell::F32(v as f32)),
            None => unsupported("real"),
        },
        TargetType::F64 => match src.as_f64() {
            Some(v) => Ok(MappedCell::F64(v)),
            None => unsupported("double precision"),
        },
        TargetType::Numeric => match src.as_f64() {
            Some(v) => Ok(MappedCell::Numeric(v)),
            None => unsupported("numeric"),
        },
        TargetType::String => match src {
            JsonValue::String(s) => Ok(MappedCell::String(s.clone())),
            // render scalar numbers/bools as text for convenience
            JsonValue::Number(n) => Ok(MappedCell::String(n.to_string())),
            JsonValue::Bool(b) => Ok(MappedCell::String(b.to_string())),
            _ => unsupported("text"),
        },
        TargetType::Timestamp | TargetType::Timestamptz => match src {
            JsonValue::String(s) => Ok(MappedCell::TimestampStr(s.clone())),
            _ => unsupported("timestamp"),
        },
        // any value (node, edge, path, map, array, scalar) fits jsonb
        TargetType::Json => Ok(MappedCell::Json(src.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scalars_map_to_native_types() {
        assert_eq!(
            json_to_cell(&json!("hi"), TargetType::String).unwrap(),
            MappedCell::String("hi".into())
        );
        assert_eq!(
            json_to_cell(&json!(true), TargetType::Bool).unwrap(),
            MappedCell::Bool(true)
        );
        assert_eq!(
            json_to_cell(&json!(42), TargetType::I64).unwrap(),
            MappedCell::I64(42)
        );
        assert_eq!(
            json_to_cell(&json!(1.5), TargetType::F64).unwrap(),
            MappedCell::F64(1.5)
        );
    }

    #[test]
    fn null_maps_to_null_for_any_type() {
        for t in [TargetType::Bool, TargetType::I64, TargetType::Json] {
            assert_eq!(json_to_cell(&JsonValue::Null, t).unwrap(), MappedCell::Null);
        }
    }

    #[test]
    fn node_maps_to_jsonb_only() {
        let node = json!({"id": 1, "labels": ["Person"], "properties": {"name": "Ann"}});
        let cell = json_to_cell(&node, TargetType::Json).unwrap();
        assert_eq!(cell, MappedCell::Json(node.to_string()));
        assert!(json_to_cell(&node, TargetType::String).is_err());
    }

    #[test]
    fn stringly_booleans_are_accepted() {
        assert_eq!(
            json_to_cell(&json!("true"), TargetType::Bool).unwrap(),
            MappedCell::Bool(true)
        );
    }

    #[test]
    fn numbers_render_as_text_when_asked() {
        assert_eq!(
            json_to_cell(&json!(7), TargetType::String).unwrap(),
            MappedCell::String("7".into())
        );
    }

    #[test]
    fn integer_overflow_is_an_error() {
        assert!(json_to_cell(&json!(40000), TargetType::I16).is_err());
    }
}
