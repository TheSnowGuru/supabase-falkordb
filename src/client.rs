//! HTTP client for the FalkorDB Browser REST API: authenticated requests,
//! retry with exponential backoff, and SSE/JSON response handling.

use serde_json::Value as JsonValue;

use crate::bindings::supabase::wrappers::{http, stats, time};
use crate::sse::{self, QueryResult};

/// HTTP status codes we retry with backoff.
const RETRYABLE: [u16; 4] = [429, 502, 503, 504];

/// Connection settings resolved from foreign server options.
#[derive(Debug, Default, Clone)]
pub(crate) struct FalkorClient {
    pub base_url: String,
    pub headers: Vec<(String, String)>,
    pub max_retries: u32,
    pub retry_backoff_ms: u64,
}

/// Percent-encode a string for use inside a URL query value or path segment
/// (RFC 3986: unreserved characters pass through).
pub(crate) fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl FalkorClient {
    /// Send a GET request with retries; returns the raw response.
    fn get_with_retries(&self, url: &str, fdw_name: &str) -> Result<http::Response, String> {
        let req = http::Request {
            method: http::Method::Get,
            url: url.to_string(),
            headers: self.headers.clone(),
            body: String::default(),
        };

        let mut attempt: u32 = 0;
        loop {
            let resp = http::get(&req)?;

            if RETRYABLE.contains(&resp.status_code) {
                attempt += 1;
                if attempt > self.max_retries {
                    return Err(format!(
                        "FalkorDB request failed with status {} after {} retries",
                        resp.status_code, self.max_retries
                    ));
                }
                // exponential backoff: base * 2^(attempt-1)
                let delay = self.retry_backoff_ms.saturating_mul(1 << (attempt - 1));
                time::sleep(delay);
                continue;
            }

            if resp.status_code == 401 || resp.status_code == 403 {
                return Err(format!(
                    "FalkorDB authentication failed (status {}): check api_token / api_token_id server options",
                    resp.status_code
                ));
            }

            stats::inc_stats(fdw_name, stats::Metric::BytesIn, resp.body.len() as i64);
            return Ok(resp);
        }
    }

    /// Execute a Cypher query via `GET /api/graph/{graph}` and parse the SSE
    /// response. `timeout` is passed through to the Browser `timeout` query
    /// parameter.
    pub(crate) fn run_query(
        &self,
        graph: &str,
        query: &str,
        timeout: &str,
        readonly: bool,
        fdw_name: &str,
    ) -> Result<QueryResult, String> {
        let mut url = format!(
            "{}/api/graph/{}?query={}&timeout={}",
            self.base_url.trim_end_matches('/'),
            url_encode(graph),
            url_encode(query),
            url_encode(timeout),
        );
        if readonly {
            url.push_str("&role=readOnly&readOnly=true");
        }

        let resp = self.get_with_retries(&url, fdw_name)?;

        // non-2xx with JSON body: surface the FalkorDB error message
        if resp.status_code >= 400 {
            let msg = serde_json::from_str::<JsonValue>(&resp.body)
                .ok()
                .and_then(|j| j["message"].as_str().map(|s| s.to_string()))
                .unwrap_or_else(|| resp.body.clone());
            return Err(format!(
                "FalkorDB query failed (status {}): {}",
                resp.status_code, msg
            ));
        }

        sse::parse_query_response(&resp.body)
    }

    /// GET a plain JSON endpoint (graph list, graph info, status).
    pub(crate) fn get_json(&self, path: &str, fdw_name: &str) -> Result<JsonValue, String> {
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), path);
        let resp = self.get_with_retries(&url, fdw_name)?;
        http::error_for_status(&resp).map_err(|e| format!("{e}: {}", resp.body))?;
        serde_json::from_str(&resp.body)
            .map_err(|e| format!("invalid JSON from FalkorDB endpoint {path}: {e}"))
    }
}
