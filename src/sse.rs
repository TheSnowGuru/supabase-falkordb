//! Parser for the FalkorDB Browser Server-Sent Events (SSE) response.
//!
//! The Browser query endpoint (`GET /api/graph/{graph}`) streams its result
//! as SSE. A successful query emits one `result` event whose `data:` lines,
//! concatenated, form a JSON object like:
//!
//! ```text
//! event: result
//! data: {
//! data: "data":[
//! data: {"name":"Valentino Rossi","team":"Yamaha"},
//! data: {"name":"Dani Pedrosa","team":"Honda"}
//! data: ]
//! data: ,"metadata":[...]}
//! ```
//!
//! A failure emits an `error` event with `data: {"message":"...","status":N}`.

use serde_json::Value as JsonValue;

/// Result of a FalkorDB query, extracted from the SSE stream.
#[derive(Debug, Default)]
pub(crate) struct QueryResult {
    /// Result rows; each row is a JSON object keyed by RETURN alias.
    pub rows: Vec<JsonValue>,
    /// Execution statistics reported by FalkorDB (e.g. run time, rows created).
    pub metadata: JsonValue,
}

/// A single SSE event: name (defaults to "message") and concatenated data.
#[derive(Debug)]
struct SseEvent {
    event: String,
    data: String,
}

/// Split a raw SSE body into events. Multi-line `data:` fields are joined
/// with newlines per the SSE specification (JSON parsing is unaffected).
fn parse_events(body: &str) -> Vec<SseEvent> {
    let mut events = Vec::new();
    let mut event_name = String::new();
    let mut data_lines: Vec<&str> = Vec::new();

    // normalize CRLF then process line by line; blank line ends an event
    let normalized = body.replace("\r\n", "\n");
    for line in normalized.split('\n') {
        if line.is_empty() {
            if !data_lines.is_empty() || !event_name.is_empty() {
                events.push(SseEvent {
                    event: if event_name.is_empty() {
                        "message".to_string()
                    } else {
                        event_name.clone()
                    },
                    data: data_lines.join("\n"),
                });
            }
            event_name.clear();
            data_lines.clear();
        } else if let Some(rest) = line.strip_prefix("event:") {
            event_name = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            // SSE spec strips a single leading space after the colon
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
        // ignore comments (":...") and other fields (id:, retry:)
    }

    // flush a trailing event not terminated by a blank line
    if !data_lines.is_empty() || !event_name.is_empty() {
        events.push(SseEvent {
            event: if event_name.is_empty() {
                "message".to_string()
            } else {
                event_name
            },
            data: data_lines.join("\n"),
        });
    }

    events
}

/// Parse the SSE body of a FalkorDB Browser query response.
///
/// Returns the query result on success, or an error string containing the
/// FalkorDB error message (fatal `error` events reject the whole scan).
pub(crate) fn parse_query_response(body: &str) -> Result<QueryResult, String> {
    let events = parse_events(body);

    if events.is_empty() {
        // some endpoints (or older Browser versions) reply with plain JSON
        if let Ok(json) = serde_json::from_str::<JsonValue>(body) {
            return extract_result(&json);
        }
        return Err("empty response from FalkorDB".to_string());
    }

    for ev in &events {
        match ev.event.as_str() {
            "result" => {
                let json: JsonValue = serde_json::from_str(&ev.data)
                    .map_err(|e| format!("invalid JSON in SSE result event: {e}"))?;
                return extract_result(&json);
            }
            "error" => {
                let (message, status) = serde_json::from_str::<JsonValue>(&ev.data)
                    .map(|j| {
                        (
                            j["message"]
                                .as_str()
                                .unwrap_or("unknown FalkorDB error")
                                .to_string(),
                            j["status"].as_i64().unwrap_or(0),
                        )
                    })
                    .unwrap_or_else(|_| (ev.data.clone(), 0));
                return Err(format!("FalkorDB query failed (status {status}): {message}"));
            }
            _ => {} // ignore keep-alive/message events
        }
    }

    Err("no result event in FalkorDB SSE response".to_string())
}

/// Pull rows and metadata out of the result JSON object.
fn extract_result(json: &JsonValue) -> Result<QueryResult, String> {
    // Browser streams `{"data":[...], "metadata":[...]}`; `data` may be
    // absent for write-only queries (e.g. CREATE without RETURN).
    let rows = match json.get("data") {
        Some(JsonValue::Array(arr)) => arr.clone(),
        Some(JsonValue::Null) | None => Vec::new(),
        Some(other) => vec![other.clone()],
    };
    Ok(QueryResult {
        rows,
        metadata: json.get("metadata").cloned().unwrap_or(JsonValue::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_line_result_event() {
        let body = "event: result\ndata: {\"data\":[{\"name\":\"Rossi\"}],\"metadata\":[\"t=1ms\"]}\n\n";
        let res = parse_query_response(body).unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0]["name"], "Rossi");
        assert_eq!(res.metadata[0], "t=1ms");
    }

    #[test]
    fn parses_chunked_multiline_result_event() {
        // shape produced by the Browser's streamResult(): one data line per chunk
        let body = concat!(
            "event: result\n",
            "data: {\n",
            "data: \"data\":[\n",
            "data: {\"name\":\"Rossi\",\"team\":\"Yamaha\"},\n",
            "data: {\"name\":\"Pedrosa\",\"team\":\"Honda\"}\n",
            "data: ]\n",
            "data: ,\"metadata\":[\"Query internal execution time: 1 ms\"]}\n",
            "\n",
        );
        let res = parse_query_response(body).unwrap();
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[1]["team"], "Honda");
    }

    #[test]
    fn surfaces_error_event() {
        let body = "event: error\ndata: {\"message\":\"Type mismatch\",\"status\":400}\n\n";
        let err = parse_query_response(body).unwrap_err();
        assert!(err.contains("Type mismatch"));
        assert!(err.contains("400"));
    }

    #[test]
    fn handles_write_query_without_data() {
        let body = "event: result\ndata: {\"metadata\":[\"Nodes created: 1\"]}\n\n";
        let res = parse_query_response(body).unwrap();
        assert!(res.rows.is_empty());
        assert_eq!(res.metadata[0], "Nodes created: 1");
    }

    #[test]
    fn falls_back_to_plain_json_body() {
        let body = "{\"data\":[{\"n\":1}]}";
        let res = parse_query_response(body).unwrap();
        assert_eq!(res.rows.len(), 1);
    }

    #[test]
    fn empty_body_is_an_error() {
        assert!(parse_query_response("").is_err());
    }
}
