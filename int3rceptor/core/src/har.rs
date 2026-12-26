//! Import of HAR 1.2 files into capture entries.
//!
//! Two header layouts are accepted: the standard `[{"name": .., "value": ..}]`
//! written by browsers and proxies, and the `[[name, value], ..]` pairs written by
//! this project's own HAR export. Entries that cannot be used are skipped and
//! counted, so one bad entry does not discard the rest of a large file.

use crate::capture::{CaptureEntry, CapturedRequest, CapturedResponse};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::de::{DeserializeSeed, Deserializer, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::fmt;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

/// Upper bound on entries per import. Enforced while log.entries is read, so a
/// file with more entries is rejected without building the rest of the array.
pub const MAX_HAR_ENTRIES: usize = 10_000;

/// Upper bound on the HAR payload in bytes. Matches the default API body limit
/// (INTERCEPTOR_MAX_BODY_BYTES, 2 MiB) and the default limit of the Bytes
/// extractor. parse_har enforces it on its own, so callers that do not go
/// through those limits are bounded too.
pub const MAX_HAR_BYTES: usize = 2 * 1024 * 1024;

/// Marker carried by the deserializer error raised when log.entries exceeds
/// MAX_HAR_ENTRIES.
const TOO_MANY_ENTRIES: &str = "too many HAR entries";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HarError {
    #[error("not valid JSON: {0}")]
    InvalidJson(String),
    #[error("not a HAR file: missing log.entries array")]
    MissingEntries,
    #[error("too many entries: {count} (maximum {max})")]
    TooManyEntries { count: usize, max: usize },
    #[error("payload too large: {size} bytes (maximum {max})")]
    PayloadTooLarge { size: usize, max: usize },
}

/// Result of parsing a HAR file.
#[derive(Debug)]
pub struct HarImport {
    /// Usable entries, oldest first. Ids are assigned when they are captured.
    pub entries: Vec<CaptureEntry>,
    /// Entries that were present but could not be used.
    pub skipped: usize,
}

/// Typed HAR envelope. Only log.entries is read; other HAR fields are ignored.
#[derive(Deserialize)]
struct HarDocument {
    log: Option<HarLog>,
}

#[derive(Deserialize)]
struct HarLog {
    #[serde(default)]
    entries: Option<BoundedEntries>,
}

/// log.entries, collected with a cap of MAX_HAR_ENTRIES.
struct BoundedEntries {
    items: Vec<Value>,
}

impl<'de> Deserialize<'de> for BoundedEntries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(BoundedEntriesVisitor)
    }
}

struct BoundedEntriesVisitor;

impl<'de> Visitor<'de> for BoundedEntriesVisitor {
    type Value = BoundedEntries;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a HAR log.entries array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        // Each element is kept as JSON so one malformed entry can be skipped later
        // without rejecting the file. The loop stops at the first entry past the cap.
        while let Some(item) = seq.next_element_seed(EntryValue)? {
            if items.len() == MAX_HAR_ENTRIES {
                return Err(serde::de::Error::custom(TOO_MANY_ENTRIES));
            }
            items.push(item);
        }
        Ok(BoundedEntries { items })
    }
}

/// Reads one array element as a JSON value.
struct EntryValue;

impl<'de> DeserializeSeed<'de> for EntryValue {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        Value::deserialize(deserializer)
    }
}

fn map_de_error(err: serde_json::Error) -> HarError {
    if err.to_string().contains(TOO_MANY_ENTRIES) {
        return HarError::TooManyEntries {
            count: MAX_HAR_ENTRIES + 1,
            max: MAX_HAR_ENTRIES,
        };
    }
    match err.classify() {
        serde_json::error::Category::Data => HarError::MissingEntries,
        _ => HarError::InvalidJson(err.to_string()),
    }
}

/// Parse a HAR document. Never makes network requests.
///
/// Payloads larger than MAX_HAR_BYTES are rejected before any JSON is parsed.
pub fn parse_har(bytes: &[u8]) -> Result<HarImport, HarError> {
    if bytes.len() > MAX_HAR_BYTES {
        return Err(HarError::PayloadTooLarge {
            size: bytes.len(),
            max: MAX_HAR_BYTES,
        });
    }

    let document: HarDocument = serde_json::from_slice(bytes).map_err(map_de_error)?;
    let raw = document
        .log
        .and_then(|log| log.entries)
        .ok_or(HarError::MissingEntries)?
        .items;

    let mut entries: Vec<CaptureEntry> = raw.iter().filter_map(parse_entry).collect();
    let skipped = raw.len() - entries.len();
    // Capture shows newest first, so push oldest first. The sort is stable.
    entries.sort_by_key(|entry| entry.request.timestamp_ms);
    Ok(HarImport { entries, skipped })
}

fn parse_entry(entry: &Value) -> Option<CaptureEntry> {
    let request = entry.get("request")?;

    let method = request.get("method")?.as_str()?;
    // RFC 9110 methods are tokens, so digits and characters such as '-' are valid
    // (for example M-SEARCH).
    if !is_http_token(method) {
        return None;
    }
    let url = request.get("url")?.as_str()?;
    let tls = is_http_url(url)?;

    let mut captured = CapturedRequest::new(method.to_ascii_uppercase(), url, tls);
    captured.headers = parse_headers(request.get("headers"));
    captured.body = request
        .pointer("/postData/text")
        .and_then(Value::as_str)
        .map(|text| text.as_bytes().to_vec())
        .unwrap_or_default();
    if let Some(ms) = entry
        .get("startedDateTime")
        .and_then(Value::as_str)
        .and_then(parse_timestamp_ms)
    {
        captured.timestamp_ms = ms;
    }

    let response = entry
        .get("response")
        .and_then(|resp| parse_response(resp, entry.get("time")));
    Some(CaptureEntry {
        request: captured,
        response,
    })
}

/// `Some(true)` for https, `Some(false)` for http, `None` for anything else.
fn is_http_url(url: &str) -> Option<bool> {
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        Some(true)
    } else if lower.starts_with("http://") {
        Some(false)
    } else {
        None
    }
}

fn parse_response(response: &Value, time_ms: Option<&Value>) -> Option<CapturedResponse> {
    let status = response.get("status")?.as_u64()?;
    // A status of 0 is how HAR (and this project's export) mark "no response".
    if status == 0 || status > 999 {
        return None;
    }

    let content = response.get("content");
    let text = content
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let is_base64 = content
        .and_then(|c| c.get("encoding"))
        .and_then(Value::as_str)
        .is_some_and(|e| e.eq_ignore_ascii_case("base64"));
    let body = if is_base64 {
        // Keep the raw text when it is not valid base64, so a corrupt body is not
        // silently imported as empty.
        BASE64
            .decode(text)
            .unwrap_or_else(|_| text.as_bytes().to_vec())
    } else {
        text.as_bytes().to_vec()
    };

    // HAR uses -1 for "unknown".
    let duration_ms = time_ms
        .and_then(Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map_or(0, |ms| ms.round() as u128);

    Some(CapturedResponse {
        request_id: 0,
        status_code: status as u16,
        headers: parse_headers(response.get("headers")),
        body,
        duration_ms,
    })
}

fn parse_headers(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let (name, value) = match item {
                Value::Object(map) => (map.get("name")?.as_str()?, map.get("value")?.as_str()?),
                Value::Array(pair) if pair.len() == 2 => (pair[0].as_str()?, pair[1].as_str()?),
                _ => return None,
            };
            // Keep only RFC 9110 token names. This drops empty names, HTTP/2
            // pseudo-headers (":authority"), and names with CR, LF, spaces, or
            // other characters that are not valid in a header name.
            if !is_http_token(name) {
                return None;
            }
            Some((name.to_string(), value.to_string()))
        })
        .collect()
}

/// RFC 9110 token: one or more ASCII letters, digits, or the characters
/// ! # $ % & ' * + - . ^ _ ` | ~
fn is_http_token(value: &str) -> bool {
    const TOKEN_PUNCT: &[u8] = b"!#$%&'*+-.^_`|~";
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || TOKEN_PUNCT.contains(&b))
}

fn parse_timestamp_ms(value: &str) -> Option<i128> {
    OffsetDateTime::parse(value, &Rfc3339)
        .ok()
        .map(|dt| dt.unix_timestamp_nanos() / 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn har(entries: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({"log": {"version": "1.2", "entries": entries}})).unwrap()
    }

    fn browser_entry() -> Value {
        json!({
            "startedDateTime": "2026-03-01T10:00:00.250Z",
            "time": 123.4,
            "request": {
                "method": "post",
                "url": "https://example.com/api/login",
                "headers": [
                    {"name": ":authority", "value": "example.com"},
                    {"name": "Content-Type", "value": "application/json"}
                ],
                "postData": {"mimeType": "application/json", "text": "{\"u\":1}"}
            },
            "response": {
                "status": 401,
                "headers": [{"name": "Content-Type", "value": "text/plain"}],
                "content": {"size": 4, "text": "nope"}
            }
        })
    }

    #[test]
    fn imports_a_browser_style_entry() {
        let import = parse_har(&har(json!([browser_entry()]))).unwrap();
        assert_eq!(import.skipped, 0);
        let entry = &import.entries[0];

        assert_eq!(entry.request.method, "POST");
        assert_eq!(entry.request.url, "https://example.com/api/login");
        assert!(entry.request.tls);
        assert_eq!(entry.request.body, b"{\"u\":1}");
        assert_eq!(entry.request.timestamp_ms, 1_772_359_200_250);
        // The pseudo-header is dropped, the real one is kept.
        assert_eq!(
            entry.request.headers,
            vec![("Content-Type".to_string(), "application/json".to_string())]
        );

        let response = entry.response.as_ref().unwrap();
        assert_eq!(response.status_code, 401);
        assert_eq!(response.body, b"nope");
        assert_eq!(response.duration_ms, 123);
    }

    #[test]
    fn accepts_the_pair_headers_written_by_our_own_export() {
        let entry = json!({
            "startedDateTime": "2026-03-01T10:00:00Z",
            "time": 5,
            "request": {
                "method": "GET",
                "url": "http://example.com/",
                "headers": [["Host", "example.com"], ["Accept", "*/*"]],
                "bodySize": 0
            },
            "response": {"status": 200, "headers": [["Server", "x"]], "bodySize": 0}
        });
        let import = parse_har(&har(json!([entry]))).unwrap();
        let entry = &import.entries[0];
        assert!(!entry.request.tls);
        assert_eq!(entry.request.headers.len(), 2);
        assert_eq!(
            entry.response.as_ref().unwrap().headers,
            vec![("Server".to_string(), "x".to_string())]
        );
    }

    #[test]
    fn decodes_base64_response_bodies() {
        let mut entry = browser_entry();
        entry["response"]["content"] = json!({"encoding": "base64", "text": "AAEC/w=="});
        let import = parse_har(&har(json!([entry]))).unwrap();
        let response = import.entries[0].response.as_ref().unwrap();
        assert_eq!(response.body, vec![0, 1, 2, 255]);
    }

    #[test]
    fn status_zero_means_no_response() {
        let mut entry = browser_entry();
        entry["response"]["status"] = json!(0);
        let import = parse_har(&har(json!([entry]))).unwrap();
        assert!(import.entries[0].response.is_none());
    }

    #[test]
    fn unknown_duration_is_zero_not_negative() {
        let mut entry = browser_entry();
        entry["time"] = json!(-1);
        let import = parse_har(&har(json!([entry]))).unwrap();
        assert_eq!(import.entries[0].response.as_ref().unwrap().duration_ms, 0);
    }

    #[test]
    fn unusable_entries_are_skipped_and_counted() {
        let entries = json!([
            browser_entry(),
            {"request": {"method": "GET", "url": "ftp://example.com/file"}},
            {"request": {"method": "GET", "url": "http://exa mple.com/"}},
            {"request": {"method": "GET /", "url": "http://example.com/"}},
            {"request": {"url": "http://example.com/"}},
            {"nothing": true},
            "not an object"
        ]);
        let import = parse_har(&har(entries)).unwrap();
        assert_eq!(import.entries.len(), 1);
        assert_eq!(import.skipped, 6);
    }

    #[test]
    fn entries_come_out_oldest_first() {
        let mut newer = browser_entry();
        newer["startedDateTime"] = json!("2026-03-01T12:00:00Z");
        let mut older = browser_entry();
        older["startedDateTime"] = json!("2026-03-01T08:00:00Z");
        let import = parse_har(&har(json!([newer, older]))).unwrap();
        assert!(import.entries[0].request.timestamp_ms < import.entries[1].request.timestamp_ms);
    }

    #[test]
    fn rejects_input_that_is_not_a_har_file() {
        assert!(matches!(
            parse_har(b"not json"),
            Err(HarError::InvalidJson(_))
        ));
        assert_eq!(parse_har(b"{}").unwrap_err(), HarError::MissingEntries);
        assert_eq!(
            parse_har(br#"{"log": {"entries": "nope"}}"#).unwrap_err(),
            HarError::MissingEntries
        );
        assert_eq!(parse_har(b"[]").unwrap_err(), HarError::MissingEntries);
    }

    #[test]
    fn rejects_files_with_too_many_entries() {
        let entries: Vec<Value> = (0..=MAX_HAR_ENTRIES).map(|_| json!({})).collect();
        let err = parse_har(&har(Value::Array(entries))).unwrap_err();
        assert_eq!(
            err,
            HarError::TooManyEntries {
                count: MAX_HAR_ENTRIES + 1,
                max: MAX_HAR_ENTRIES
            }
        );
    }

    #[test]
    fn an_empty_entries_array_is_a_valid_empty_import() {
        let import = parse_har(&har(json!([]))).unwrap();
        assert!(import.entries.is_empty());
        assert_eq!(import.skipped, 0);
    }

    #[test]
    fn accepts_token_methods_such_as_m_search() {
        let mut entry = browser_entry();
        entry["request"]["method"] = json!("M-SEARCH");
        let import = parse_har(&har(json!([entry]))).unwrap();
        assert_eq!(import.skipped, 0);
        assert_eq!(import.entries[0].request.method, "M-SEARCH");
    }

    #[test]
    fn invalid_base64_response_body_falls_back_to_the_raw_text() {
        let mut entry = browser_entry();
        entry["response"]["content"] = json!({"encoding": "base64", "text": "%%%not-base64%%%"});
        let import = parse_har(&har(json!([entry]))).unwrap();
        let response = import.entries[0].response.as_ref().unwrap();
        assert_eq!(response.body, b"%%%not-base64%%%");
    }

    #[test]
    fn drops_header_names_that_are_not_http_tokens() {
        let mut entry = browser_entry();
        entry["request"]["headers"] = json!([
            {"name": "Content-Type", "value": "application/json"},
            {"name": "Bad Name", "value": "x"},
            {"name": "Bad\r\nName", "value": "x"},
            {"name": "Bad:Name", "value": "x"},
            {"name": ":authority", "value": "example.com"},
            {"name": "", "value": "x"},
            ["Also Bad", "x"],
            ["X-Ok", "yes"]
        ]);
        let import = parse_har(&har(json!([entry]))).unwrap();
        assert_eq!(
            import.entries[0].request.headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("X-Ok".to_string(), "yes".to_string()),
            ]
        );
    }

    #[test]
    fn rejects_payloads_larger_than_max_bytes_before_parsing() {
        // Not valid JSON: the size check must win over the JSON error.
        let oversized = vec![b'x'; MAX_HAR_BYTES + 1];
        assert_eq!(
            parse_har(&oversized).unwrap_err(),
            HarError::PayloadTooLarge {
                size: MAX_HAR_BYTES + 1,
                max: MAX_HAR_BYTES,
            }
        );
    }

    #[test]
    fn accepts_a_payload_of_exactly_max_bytes() {
        let mut body = har(json!([browser_entry()]));
        assert!(body.len() < MAX_HAR_BYTES);
        body.resize(MAX_HAR_BYTES, b' ');
        let import = parse_har(&body).unwrap();
        assert_eq!(import.entries.len(), 1);
    }

    #[test]
    fn rejects_too_many_entries_while_reading_the_array() {
        let mut entries: Vec<Value> = (0..=MAX_HAR_ENTRIES).map(|_| json!({})).collect();
        entries.push(json!("ignored tail"));
        let err = parse_har(&har(Value::Array(entries))).unwrap_err();
        assert_eq!(
            err,
            HarError::TooManyEntries {
                count: MAX_HAR_ENTRIES + 1,
                max: MAX_HAR_ENTRIES,
            }
        );
    }

    #[test]
    fn accepts_exactly_max_entries() {
        let entries: Vec<Value> = (0..MAX_HAR_ENTRIES).map(|_| json!({})).collect();
        let import = parse_har(&har(Value::Array(entries))).unwrap();
        assert!(import.entries.is_empty());
        assert_eq!(import.skipped, MAX_HAR_ENTRIES);
    }
}
