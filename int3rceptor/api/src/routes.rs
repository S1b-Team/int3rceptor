use crate::{
    models::{
        ActivityQuery, AppSettings, HeaderPatch, ManualRequest, ManualResponse, PluginInfo,
        PluginToggle, RepeatRequest,
    },
    state::AppState,
};
use axum::extract::{Extension, Multipart, Path, Query};
use axum::http::{header, HeaderMap, HeaderName, StatusCode};
use axum::response::{IntoResponse, Json};
use axum::routing::{delete, get, post};
use axum::Router;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::{Method, Request, Uri};
use interceptor_core::capture::{CaptureEntry, CaptureQuery, CapturedRequest, CapturedResponse};
use interceptor_core::comparer::{CompareRequest, Comparer};
use interceptor_core::connection_pool::ProxyBody;
use interceptor_core::encoding::{Encoder, TransformRequest};
use interceptor_core::metrics;
use interceptor_core::plugin::config::PluginConfig;
use interceptor_core::rules::Rule;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

// Maximum allowed body size to prevent DoS attacks (10MB)
const MAX_BODY_SIZE: usize = 10 * 1024 * 1024;

// ... existing handlers ...

async fn upload_plugin(
    Extension(state): Extension<Arc<AppState>>,
    mut multipart: Multipart,
) -> impl IntoResponse {
    while let Some(field) = multipart.next_field().await.unwrap_or(None) {
        let file_name = if let Some(name) = field.file_name() {
            name.to_string()
        } else {
            continue;
        };

        if !file_name.ends_with(".wasm") {
            continue;
        }

        let data = if let Ok(bytes) = field.bytes().await {
            bytes
        } else {
            continue;
        };

        // Ensure plugins directory exists
        let plugins_dir = PathBuf::from("plugins");
        if !plugins_dir.exists() {
            let _ = fs::create_dir_all(&plugins_dir);
        }

        let file_path = plugins_dir.join(&file_name);
        if let Err(e) = fs::write(&file_path, &data) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to save file: {}", e) })),
            );
        }

        // Create config and load
        let plugin_name = file_name.trim_end_matches(".wasm").to_string();
        let config = PluginConfig {
            name: plugin_name.clone(),
            path: file_path,
            enabled: true,
            priority: 100,
            ..Default::default()
        };

        if let Err(e) = state.plugin_manager.load_plugin(config) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to load plugin: {}", e) })),
            );
        }

        return (
            StatusCode::OK,
            Json(
                json!({ "message": "Plugin uploaded and loaded successfully", "name": plugin_name }),
            ),
        );
    }

    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "No .wasm file found in request" })),
    )
}

pub fn router() -> Router {
    Router::new()
        .route("/api/requests", get(list_requests).delete(clear_requests))
        .route("/api/requests/:id", get(get_request))
        .route("/api/requests/:id/repeat", post(repeat_request))
        .route("/api/repeater/send", post(send_manual_request))
        .route("/api/settings", get(get_settings).put(update_settings))
        .route("/api/plugins", get(list_plugins))
        .route("/api/plugins/upload", post(upload_plugin))
        .route("/api/plugins/:name/toggle", post(toggle_plugin))
        .route("/api/requests/export", get(export_requests))
        .route("/api/requests/import", post(import_requests))
        .route("/api/ca-cert", get(download_ca_cert))
        .route(
            "/api/rules",
            get(list_rules).post(add_rule).delete(clear_rules),
        )
        .route("/api/scope", get(get_scope).put(set_scope))
        .route("/api/intruder/generate", post(intruder_generate))
        .route(
            "/api/intruder/results",
            get(intruder_results).delete(intruder_clear),
        )
        .route("/api/intruder/start", post(intruder_start))
        .route("/api/intruder/stop", post(intruder_stop))
        .route("/api/intruder/status", get(intruder_status))
        .route("/api/intruder/payloads", get(intruder_payloads))
        // Scanner routes
        .route(
            "/api/scanner/config",
            get(scanner_get_config).put(scanner_set_config),
        )
        .route("/api/scanner/rules", get(scanner_get_rules))
        .route("/api/scanner/start", post(scanner_start))
        .route("/api/scanner/stop", post(scanner_stop))
        .route(
            "/api/scanner/findings",
            get(scanner_get_findings).delete(scanner_clear_findings),
        )
        .route("/api/scanner/stats", get(scanner_get_stats))
        // Encoding & Comparer routes
        .route("/api/encoding/transform", post(encoding_transform))
        .route("/api/comparer/diff", post(comparer_diff))
        .route("/api/websocket/connections", get(ws_connections))
        .route("/api/websocket/frames/:connection_id", get(ws_frames))
        .route("/api/websocket/stats", get(ws_stats))
        .route("/api/websocket/clear", delete(ws_clear))
        // Project routes
        .route("/api/project/save", post(project_save))
        .route("/api/project/load", post(project_load))
        .route("/api/project/info", get(project_info).put(project_update))
        .route("/api/project/new", post(project_new))
        // Metrics and monitoring
        .route("/api/metrics", get(get_metrics))
        .route("/api/metrics/reset", post(reset_metrics))
        .route("/api/health", get(health_check))
        .route("/api/dashboard/metrics", get(get_dashboard_metrics))
        .route("/api/dashboard/activity", get(get_dashboard_activity))
        .route(
            "/api/dashboard/activity/clear",
            delete(clear_dashboard_activity),
        )
        // Security management routes
        .route(
            "/api/security/ip-filter",
            get(crate::security_routes::get_ip_filter_config)
                .put(crate::security_routes::set_ip_filter_config),
        )
        .route(
            "/api/security/ip-filter/allow",
            post(crate::security_routes::add_allowed_ip),
        )
        .route(
            "/api/security/ip-filter/block",
            post(crate::security_routes::add_blocked_ip),
        )
        .route(
            "/api/security/audit-log/info",
            get(crate::security_routes::get_audit_log_info),
        )
        .route(
            "/api/security/audit-log/rotate",
            post(crate::security_routes::rotate_audit_log),
        )
        // License routes
        .route("/api/license", get(get_license))
        // Proxy control
        .route("/api/proxy/status", get(proxy_status))
        .route("/api/proxy/start", post(proxy_start))
        .route("/api/proxy/stop", post(proxy_stop))
        // Interactive intercept queue
        .route(
            "/api/intercept",
            get(list_intercept).put(set_intercept_enabled),
        )
        .route("/api/intercept/:id/forward", post(intercept_forward))
        .route("/api/intercept/:id/drop", post(intercept_drop))
        .route("/api/intercept/:id/edit", post(intercept_edit))
}

async fn get_license(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    let license = state.license_manager.license();
    let tier = state.license_manager.tier();

    Json(json!({
        "tier": tier,
        "license": license,
        "features": {
            "intruder": state.license_manager.check_feature("intruder"),
            "websocket": state.license_manager.check_feature("websocket"),
            "rules": state.license_manager.check_feature("rules"),
            "export": state.license_manager.check_feature("export"),
        }
    }))
}

async fn list_requests(
    Query(params): Query<ListParams>,
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    let query: CaptureQuery = params.into();
    let items = state.capture.query(&query);
    Json(items)
}

async fn get_request(
    Path(id): Path<u64>,
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    match state.capture.get(id) {
        Some(item) => Json(item).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn repeat_request(
    Path(id): Path<u64>,
    Extension(state): Extension<Arc<AppState>>,
    Json(payload): Json<RepeatRequest>,
) -> impl IntoResponse {
    let Some(entry) = state.capture.get(id) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let target_url = payload.url.as_deref().unwrap_or(&entry.request.url);
    let uri: Uri = match target_url.parse() {
        Ok(u) => u,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let body_bytes = if let Some(body) = payload.modified_body {
        let bytes = body.into_bytes();
        if bytes.len() > MAX_BODY_SIZE {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body exceeds maximum size of 10MB",
            )
                .into_response();
        }
        bytes
    } else {
        entry.request.body.clone()
    };

    let method_str = payload.method.as_deref().unwrap_or(&entry.request.method);
    let method = match method_str.parse::<Method>() {
        Ok(m) => m,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let mut builder = Request::builder().method(method.clone()).uri(uri.clone());

    let header_source: Vec<HeaderPatch> = payload
        .headers
        .clone()
        .unwrap_or_else(|| to_header_patches(&entry.request.headers));

    for pair in &header_source {
        if pair.name.is_empty() {
            continue;
        }
        if let Ok(header_name) = HeaderName::from_bytes(pair.name.as_bytes()) {
            builder = builder.header(header_name, &pair.value);
        }
    }

    let request_body = ProxyBody::from(Bytes::from(body_bytes.clone()));
    let request = match builder.body(request_body) {
        Ok(req) => req,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let client = state.pool.client();
    let start = std::time::Instant::now();
    let response = match client.request(request).await {
        Ok(resp) => resp,
        Err(err) => {
            tracing::warn!(%err, "replay request failed");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let duration = start.elapsed().as_millis();

    let (parts, body) = response.into_parts();
    let body_bytes_resp = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => {
            tracing::warn!(%err, "failed to read replay response");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let preview_len = body_bytes_resp.len().min(4096);
    let body_preview = BASE64.encode(&body_bytes_resp[..preview_len]);

    let mut captured_request = CapturedRequest::new(
        method.to_string(),
        uri.to_string(),
        uri.scheme_str() == Some("https"),
    );
    captured_request.headers = header_source
        .iter()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect();
    captured_request.body = body_bytes.clone();
    captured_request.timestamp_ms = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;

    let response_headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
        .collect();

    let captured_response = CapturedResponse {
        request_id: 0,
        status_code: parts.status.as_u16(),
        headers: response_headers.clone(),
        body: body_bytes_resp.clone().to_vec(),
        duration_ms: duration,
    };
    state
        .capture
        .push(captured_request, Some(captured_response));

    Json(json!({
        "id": id,
        "status": parts.status.as_u16(),
        "duration_ms": duration,
        "timestamp_ms": (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000),
        "headers": response_headers,
        "body_preview": body_preview,
    }))
    .into_response()
}

async fn export_requests(
    Query(params): Query<ExportParams>,
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    let query: CaptureQuery = params.filters.into();
    let entries = state.capture.query(&query);
    build_export_response(entries, params.format)
}

/// Import a HAR file (the raw JSON body) into the capture. The size is bounded by
/// the API body limit and by `MAX_HAR_BYTES`, and the entry count by `MAX_HAR_ENTRIES`.
async fn import_requests(
    Extension(state): Extension<Arc<AppState>>,
    body: Bytes,
) -> impl IntoResponse {
    let import = match interceptor_core::har::parse_har(&body) {
        Ok(import) => import,
        Err(err) => {
            let status = match err {
                interceptor_core::har::HarError::PayloadTooLarge { .. } => {
                    StatusCode::PAYLOAD_TOO_LARGE
                }
                _ => StatusCode::BAD_REQUEST,
            };
            return (status, Json(json!({ "error": err.to_string() }))).into_response();
        }
    };

    let imported = import.entries.len();
    let skipped = import.skipped;
    let capture = state.capture.clone();
    // Capturing can write to SQLite for every entry, so keep it off the async runtime.
    let pushed = tokio::task::spawn_blocking(move || {
        for entry in import.entries {
            capture.push(entry.request, entry.response);
        }
    })
    .await;
    if pushed.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    Json(json!({ "imported": imported, "skipped": skipped })).into_response()
}

fn to_header_patches(headers: &[(String, String)]) -> Vec<HeaderPatch> {
    headers
        .iter()
        .map(|(name, value)| HeaderPatch {
            name: name.clone(),
            value: value.clone(),
        })
        .collect()
}

#[derive(Debug, Deserialize, Default)]
struct ListParams {
    method: Option<String>,
    host: Option<String>,
    status: Option<u16>,
    tls: Option<bool>,
    search: Option<String>,
    limit: Option<usize>,
}

impl From<ListParams> for CaptureQuery {
    fn from(value: ListParams) -> Self {
        CaptureQuery {
            method: value.method,
            host: value.host,
            status: value.status,
            tls: value.tls,
            search: value.search,
            limit: value.limit,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ExportParams {
    #[serde(flatten)]
    filters: ListParams,
    #[serde(default)]
    format: ExportFormat,
}

#[derive(Debug, Deserialize, Clone, Copy, Default)]
#[serde(rename_all = "lowercase")]
enum ExportFormat {
    #[default]
    Json,
    Csv,
    Har,
}

fn build_export_response(entries: Vec<CaptureEntry>, format: ExportFormat) -> impl IntoResponse {
    match format {
        ExportFormat::Json => Json(entries).into_response(),
        ExportFormat::Csv => {
            let mut w = String::from("id,timestamp_ms,method,url,status,duration_ms\n");
            for entry in &entries {
                let status = entry
                    .response
                    .as_ref()
                    .map(|r| r.status_code.to_string())
                    .unwrap_or_else(|| "".into());
                let duration = entry
                    .response
                    .as_ref()
                    .map(|r| r.duration_ms.to_string())
                    .unwrap_or_else(|| "".into());
                w.push_str(&format!(
                    "{},{},{},{},{},{}\n",
                    entry.request.id,
                    entry.request.timestamp_ms,
                    entry.request.method,
                    entry.request.url.replace(',', " "),
                    status,
                    duration
                ));
            }
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, "text/csv".parse().unwrap());
            headers.insert(
                header::CONTENT_DISPOSITION,
                "attachment; filename=interceptor.csv".parse().unwrap(),
            );
            (headers, w).into_response()
        }
        ExportFormat::Har => {
            let log_entries: Vec<_> = entries
                .iter()
                .map(|entry| {
                    let started = OffsetDateTime::from_unix_timestamp_nanos(entry.request.timestamp_ms * 1_000_000)
                        .unwrap_or_else(|_| OffsetDateTime::now_utc());
                    let started_str = started
                        .format(&Rfc3339)
                        .unwrap_or_else(|_| started.to_string());
                    json!({
                        "startedDateTime": started_str,
                        "time": entry.response.as_ref().map(|r| r.duration_ms as u64).unwrap_or(0),
                        "request": {
                            "method": entry.request.method,
                            "url": entry.request.url,
                            "headers": entry.request.headers,
                            "bodySize": entry.request.body.len(),
                        },
                        "response": {
                            "status": entry.response.as_ref().map(|r| r.status_code).unwrap_or(0),
                            "headers": entry.response.as_ref().map(|r| r.headers.clone()).unwrap_or_default(),
                            "bodySize": entry.response.as_ref().map(|r| r.body.len()).unwrap_or(0),
                        }
                    })
                })
                .collect();
            let payload = json!({
                "log": {
                    "version": "1.2",
                    "creator": {"name": "INT3RCEPTOR", "version": env!("CARGO_PKG_VERSION")},
                    "entries": log_entries,
                }
            });
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            headers.insert(
                header::CONTENT_DISPOSITION,
                "attachment; filename=interceptor.har".parse().unwrap(),
            );
            (headers, Json(payload)).into_response()
        }
    }
}

async fn clear_requests(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    let cleared_count = state.capture.len();
    state.capture.clear();
    Json(json!({ "cleared_count": cleared_count }))
}

async fn download_ca_cert(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    match state.cert_manager.ca_pem() {
        Ok(pem) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                "application/x-pem-file".parse().unwrap(),
            );
            headers.insert(
                header::CONTENT_DISPOSITION,
                "attachment; filename=interceptor-ca.pem".parse().unwrap(),
            );
            (headers, pem).into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn list_rules(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    let rules = state.rules.get_rules();
    Json(rules)
}

async fn add_rule(
    Extension(state): Extension<Arc<AppState>>,
    Json(rule): Json<Rule>,
) -> impl IntoResponse {
    state.rules.add_rule(rule);
    StatusCode::CREATED
}

async fn clear_rules(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    state.rules.clear_rules();
    StatusCode::NO_CONTENT
}

// Scope handlers
async fn get_scope(
    Extension(state): Extension<Arc<AppState>>,
) -> Json<interceptor_core::scope::ScopeConfig> {
    Json(state.scope.get_config())
}

async fn set_scope(
    Extension(state): Extension<Arc<AppState>>,
    Json(config): Json<interceptor_core::scope::ScopeConfig>,
) -> StatusCode {
    state.scope.set_config(config);
    StatusCode::NO_CONTENT
}

// Intruder handlers
async fn intruder_generate(
    Extension(state): Extension<Arc<AppState>>,
    Json(req): Json<IntruderGenerateRequest>,
) -> impl IntoResponse {
    match state.intruder.generate_requests(&req.template, &req.config) {
        Ok(requests) => {
            // Only return request strings for preview, not payloads
            let request_strings: Vec<String> = requests.into_iter().map(|(r, _)| r).collect();
            Json(json!({ "requests": request_strings })).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn intruder_results(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.intruder.get_results())
}

async fn intruder_clear(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    state.intruder.clear_results();
    StatusCode::NO_CONTENT
}

async fn intruder_start(
    Extension(state): Extension<Arc<AppState>>,
    Json(req): Json<IntruderGenerateRequest>,
) -> impl IntoResponse {
    match state
        .intruder
        .start_attack(req.template, req.config, state.pool.clone())
        .await
    {
        Ok(_) => StatusCode::OK.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn intruder_stop(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    state.intruder.stop_attack();
    StatusCode::OK
}

async fn intruder_status(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.intruder.status())
}

/// Built-in list of plain fuzzing payloads a client can load as a starting set.
///
/// Goes through [`interceptor_core::intruder::active_payloads`] so a `pro`
/// build can supply premium payload intelligence without changing this route.
async fn intruder_payloads() -> impl IntoResponse {
    Json(json!({ "payloads": interceptor_core::intruder::active_payloads() }))
}

#[derive(Deserialize)]
struct IntruderGenerateRequest {
    template: String,
    config: interceptor_core::intruder::IntruderConfig,
}

// WebSocket handlers
async fn ws_connections(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.ws_capture.get_connections())
}

async fn ws_frames(
    Extension(state): Extension<Arc<AppState>>,
    Path(connection_id): Path<String>,
) -> impl IntoResponse {
    Json(state.ws_capture.get_frames(&connection_id))
}

async fn ws_clear(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    state.ws_capture.clear();
    StatusCode::NO_CONTENT
}

async fn ws_stats(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.ws_capture.get_stats())
}

// Metrics handlers
async fn get_metrics() -> impl IntoResponse {
    let snapshot = metrics::metrics().snapshot();
    Json(snapshot)
}

async fn reset_metrics() -> impl IntoResponse {
    metrics::metrics().reset();
    StatusCode::NO_CONTENT
}

async fn health_check(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    let m = metrics::metrics().snapshot();
    Json(json!({
        "status": "healthy",
        "uptime_secs": m.uptime_secs,
        "connections_active": m.connections_active,
        "requests_total": m.requests_total,
        "capture_count": state.capture.len(),
    }))
}

async fn get_dashboard_metrics() -> impl IntoResponse {
    let snapshot = metrics::metrics().snapshot();
    Json(crate::dashboard_metrics::RateSampler::global().sample(&snapshot, Instant::now()))
}

// Dashboard Activity handlers

async fn get_dashboard_activity(
    Query(params): Query<ActivityQuery>,
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    let activities = state.capture.get_activity(&params);
    Json(activities)
}

async fn clear_dashboard_activity(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    state.capture.clear_activity();
    StatusCode::NO_CONTENT
}

/// Validates URL to prevent SSRF attacks
fn validate_url(url: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("Invalid URL: {}", e))?;

    // Check scheme
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err("Only HTTP and HTTPS URLs are allowed".to_string());
    }

    // Check host
    let host = parsed.host_str().ok_or("URL must have a host")?;

    // Block private IP ranges and localhost
    if host == "localhost"
        || host == "127.0.0.1"
        || host.starts_with("10.")
        || host.starts_with("192.168.")
        || host.starts_with("172.")
        || host == "[::1]"
        || host.starts_with("[fc00:")
        || host.starts_with("[fe80:")
    {
        return Err("Access to internal addresses is not allowed".to_string());
    }

    // Check for IP addresses in private ranges
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        let is_internal = match ip {
            std::net::IpAddr::V4(ipv4) => {
                ipv4.is_loopback()
                    || ipv4.is_private()
                    || ipv4.is_link_local()
                    || ipv4.is_multicast()
            }
            std::net::IpAddr::V6(ipv6) => ipv6.is_loopback() || ipv6.is_multicast(),
        };
        if is_internal {
            return Err("Access to internal IP addresses is not allowed".to_string());
        }
    }

    Ok(parsed)
}

async fn send_manual_request(Json(payload): Json<ManualRequest>) -> impl IntoResponse {
    // Validate URL to prevent SSRF
    let parsed_url = match validate_url(&payload.url) {
        Ok(url) => url,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };

    // Only allow invalid certs in development mode
    let allow_invalid_certs = std::env::var("INTERCEPTOR_DEV_MODE")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    let client = Client::builder()
        .danger_accept_invalid_certs(allow_invalid_certs)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap_or_default();

    let method = match payload.method.parse::<reqwest::Method>() {
        Ok(m) => m,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let start = Instant::now();

    let mut req_builder = client.request(method, parsed_url);

    if let Some(headers) = payload.headers {
        for (k, v) in headers {
            req_builder = req_builder.header(k, v);
        }
    }

    if let Some(body) = payload.body {
        req_builder = req_builder.body(body);
    }

    match req_builder.send().await {
        Ok(res) => {
            let status = res.status().as_u16();
            let status_text = res.status().canonical_reason().unwrap_or("").to_string();

            let mut headers = std::collections::HashMap::new();
            for (k, v) in res.headers() {
                headers.insert(k.to_string(), v.to_str().unwrap_or("").to_string());
            }

            let body_bytes = res.bytes().await.unwrap_or_default();
            let size_bytes = body_bytes.len();
            let body = String::from_utf8_lossy(&body_bytes).to_string();
            let time_ms = start.elapsed().as_millis() as u64;

            Json(ManualResponse {
                status,
                status_text,
                headers,
                body,
                time_ms,
                size_bytes,
            })
            .into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, format!("Request failed: {}", e)).into_response(),
    }
}

async fn get_settings(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    let settings = state.settings.read().await;
    Json(settings.clone())
}

async fn update_settings(
    Extension(state): Extension<Arc<AppState>>,
    Json(new_settings): Json<AppSettings>,
) -> impl IntoResponse {
    let mut settings = state.settings.write().await;
    *settings = new_settings;
    Json(settings.clone())
}

async fn list_plugins(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    let plugins = state.plugin_manager.list_plugins();
    let mut plugin_infos = Vec::new();

    for name in plugins {
        plugin_infos.push(PluginInfo {
            name: name.clone(),
            version: "1.0.0".to_string(),
            enabled: state.plugin_manager.is_loaded(&name),
            description: "WASM Plugin".to_string(),
        });
    }

    Json(plugin_infos)
}

async fn toggle_plugin(
    Path(name): Path<String>,
    Extension(state): Extension<Arc<AppState>>,
    Json(payload): Json<PluginToggle>,
) -> impl IntoResponse {
    if payload.enabled {
        match state.plugin_manager.reload_plugin(&name) {
            Ok(_) => StatusCode::OK.into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    } else {
        match state.plugin_manager.unload_plugin(&name) {
            Ok(_) => StatusCode::OK.into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }
}

// ============= SCANNER HANDLERS =============

async fn scanner_get_config(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.scanner.get_config())
}

async fn scanner_set_config(
    Extension(state): Extension<Arc<AppState>>,
    Json(config): Json<interceptor_core::ScanConfig>,
) -> impl IntoResponse {
    state.scanner.configure(config);
    StatusCode::OK
}

async fn scanner_get_rules(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.scanner.get_rules())
}

#[derive(Deserialize)]
struct ScanStartRequest {
    targets: Vec<String>,
}

async fn scanner_start(
    Extension(state): Extension<Arc<AppState>>,
    Json(payload): Json<ScanStartRequest>,
) -> impl IntoResponse {
    match state
        .scanner
        .clone()
        .start_active_scan(payload.targets, state.pool.clone())
        .await
    {
        Ok(scan_id) => Json(json!({ "scan_id": scan_id, "status": "started" })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn scanner_stop(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    state.scanner.stop_scan();
    Json(json!({ "status": "stopped" }))
}

async fn scanner_get_findings(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.scanner.get_findings())
}

async fn scanner_clear_findings(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    state.scanner.clear_findings();
    StatusCode::OK
}

async fn scanner_get_stats(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.scanner.get_stats())
}

// Encoding & Comparer Handlers

async fn encoding_transform(Json(req): Json<TransformRequest>) -> impl IntoResponse {
    let response = Encoder::transform(req);
    Json(response)
}

async fn comparer_diff(Json(req): Json<CompareRequest>) -> impl IntoResponse {
    let response = Comparer::compare(req);
    Json(response)
}

// Project Handlers

#[derive(Deserialize)]
struct ProjectSaveRequest {
    path: String,
    scope: Vec<String>,
    /// Defaults to the exclusions currently active on the server.
    #[serde(default)]
    excludes: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ProjectLoadRequest {
    path: String,
}

#[derive(Deserialize)]
struct ProjectNewRequest {
    name: String,
}

#[derive(Deserialize)]
struct ProjectUpdateRequest {
    name: Option<String>,
    description: Option<String>,
}

async fn project_save(
    Extension(state): Extension<Arc<AppState>>,
    Json(req): Json<ProjectSaveRequest>,
) -> impl IntoResponse {
    let settings = serde_json::to_value(&*state.settings.read().await).unwrap_or_default();
    let excludes = req
        .excludes
        .unwrap_or_else(|| state.scope.get_config().excludes);
    match state.project_manager.export(req.scope, excludes, settings) {
        Ok(data) => match data.save_to_file(&req.path) {
            Ok(_) => StatusCode::OK.into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        },
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn project_load(
    Extension(state): Extension<Arc<AppState>>,
    Json(req): Json<ProjectLoadRequest>,
) -> impl IntoResponse {
    match interceptor_core::project::ProjectData::load_from_file(&req.path) {
        Ok(data) => {
            // Restore scope
            state
                .scope
                .set_config(interceptor_core::scope::ScopeConfig {
                    includes: data.scope.clone(),
                    excludes: data.excludes.clone(),
                });

            // Restore settings
            if let Ok(settings) = serde_json::from_value(data.settings.clone()) {
                *state.settings.write().await = settings;
            }

            match state.project_manager.import(data) {
                Ok(_) => StatusCode::OK.into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response(),
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn project_info(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.project_manager.current_info())
}

async fn project_update(
    Extension(state): Extension<Arc<AppState>>,
    Json(req): Json<ProjectUpdateRequest>,
) -> impl IntoResponse {
    state.project_manager.update_info(req.name, req.description);
    StatusCode::OK
}

async fn project_new(
    Extension(state): Extension<Arc<AppState>>,
    Json(req): Json<ProjectNewRequest>,
) -> impl IntoResponse {
    state.project_manager.new_project(req.name);
    // Clear other state
    state
        .scope
        .set_config(interceptor_core::scope::ScopeConfig::default());
    state.intruder.clear_results();
    state.ws_capture.clear();
    state.scanner.clear_findings();

    StatusCode::OK
}

// ============= PROXY CONTROL =============

async fn proxy_status(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    Json(state.proxy.status())
}

async fn proxy_start(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    // Keep listen address in sync with settings.
    let settings = state.settings.read().await;
    let addr = format!("{}:{}", settings.proxy.host, settings.proxy.port);
    drop(settings);
    if let Ok(parsed) = addr.parse() {
        state.proxy.set_addr(parsed);
    }

    match state.proxy.start().await {
        Ok(status) => Json(status).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err })),
        )
            .into_response(),
    }
}

async fn proxy_stop(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    match state.proxy.stop().await {
        Ok(status) => Json(status).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err })),
        )
            .into_response(),
    }
}

// ============= INTERCEPT QUEUE =============

#[derive(Deserialize)]
struct InterceptEnableRequest {
    enabled: bool,
}

#[derive(Deserialize)]
struct InterceptEditRequest {
    method: Option<String>,
    url: Option<String>,
    headers: Option<Vec<(String, String)>>,
    /// Raw body text (UTF-8). Prefer this for UI edits.
    body: Option<String>,
    /// Optional base64 body; used when body is omitted.
    body_base64: Option<String>,
}

fn held_to_json(held: &interceptor_core::HeldRequest) -> serde_json::Value {
    let body_text = String::from_utf8(held.body.clone()).ok();
    json!({
        "id": held.id,
        "method": held.method,
        "url": held.url,
        "headers": held.headers,
        "body_base64": BASE64.encode(&held.body),
        "body_text": body_text,
        "tls": held.tls,
        "timestamp_ms": held.timestamp_ms,
    })
}

async fn list_intercept(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    let status = state.intercept.status();
    let items: Vec<_> = state.intercept.list().iter().map(held_to_json).collect();
    Json(json!({
        "enabled": status.enabled,
        "held_count": status.held_count,
        "items": items,
    }))
}

async fn set_intercept_enabled(
    Extension(state): Extension<Arc<AppState>>,
    Json(payload): Json<InterceptEnableRequest>,
) -> impl IntoResponse {
    state.intercept.set_enabled(payload.enabled);
    let status = state.intercept.status();
    Json(json!({
        "enabled": status.enabled,
        "held_count": status.held_count,
    }))
}

async fn intercept_forward(
    Path(id): Path<u64>,
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    if state.intercept.forward(id) {
        Json(json!({ "id": id, "action": "forward" })).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn intercept_drop(
    Path(id): Path<u64>,
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    if state.intercept.drop_request(id) {
        Json(json!({ "id": id, "action": "drop" })).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn intercept_edit(
    Path(id): Path<u64>,
    Extension(state): Extension<Arc<AppState>>,
    Json(payload): Json<InterceptEditRequest>,
) -> impl IntoResponse {
    let body = if let Some(text) = payload.body {
        Some(text.into_bytes())
    } else if let Some(b64) = payload.body_base64 {
        match BASE64.decode(b64.as_bytes()) {
            Ok(bytes) => Some(bytes),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "invalid body_base64" })),
                )
                    .into_response();
            }
        }
    } else {
        None
    };

    if state
        .intercept
        .edit(id, payload.method, payload.url, payload.headers, body)
    {
        Json(json!({ "id": id, "action": "edit" })).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

#[cfg(test)]
mod proxy_route_tests {
    use super::*;
    use crate::ip_filter::IpFilter;
    use crate::models::{AppSettings, ProxyConfig, UiConfig};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use interceptor_core::{
        capture::RequestCapture, cert_manager::CertManager, connection_pool::ConnectionPool,
        plugin::config::PluginSystemConfig, plugin::manager::PluginManager, rules::RuleEngine,
        InterceptQueue, Intruder, ProjectManager, ProxyController, Scanner, ScopeManager,
        WsCapture,
    };
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::RwLock;
    use tower::util::ServiceExt;

    /// One throwaway CA directory per test binary, so tests never read or
    /// write the real ~/.interceptor/ca. Tests running in parallel share it;
    /// CertManager creates the CA atomically under a lock.
    fn test_ca_dir() -> &'static std::path::Path {
        static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        DIR.get_or_init(|| tempfile::tempdir().expect("temp CA dir"))
            .path()
    }

    async fn test_state() -> Arc<AppState> {
        interceptor_core::connection_pool::install_crypto_provider();
        let capture = Arc::new(RequestCapture::new(100));
        let rules = Arc::new(RuleEngine::new());
        let scope = Arc::new(ScopeManager::new());
        let intercept = Arc::new(InterceptQueue::new());
        let scanner = Arc::new(Scanner::new());
        let plugin_manager = Arc::new(PluginManager::new(PluginSystemConfig::default()));
        let proxy = Arc::new(ProxyController::new(
            "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
            capture.clone(),
            rules.clone(),
            scope.clone(),
            None,
            Some(plugin_manager.clone()),
            Some(scanner.clone()),
            intercept.clone(),
        ));
        let cert_manager =
            Arc::new(CertManager::with_dir(test_ca_dir().join("ca")).expect("cert manager"));
        let mut license_manager = interceptor_core::license::LicenseManager::new();
        let _ = license_manager.load_license();

        Arc::new(AppState {
            capture,
            cert_manager,
            pool: ConnectionPool::new(),
            rules,
            scope,
            intruder: Arc::new(Intruder::new()),
            scanner,
            ws_capture: Arc::new(WsCapture::new(100)),
            project_manager: Arc::new(ProjectManager::new(None)),
            api_token: None,
            max_body_bytes: 1024 * 1024,
            max_concurrency: 8,
            audit_logger: None,
            csrf_protection: None,
            ip_filter: Arc::new(IpFilter::new(crate::ip_filter::IpFilterConfig::default())),
            settings: Arc::new(RwLock::new(AppSettings {
                proxy: ProxyConfig {
                    port: 8080,
                    host: "127.0.0.1".into(),
                    intercept_https: false,
                    http2: false,
                },
                ui: UiConfig {
                    theme: "cyberpunk".into(),
                    animations: false,
                    notifications: false,
                },
            })),
            plugin_manager,
            license_manager: Arc::new(license_manager),
            proxy,
            intercept,
        })
    }

    async fn post_import(state: Arc<AppState>, body: Vec<u8>) -> (StatusCode, serde_json::Value) {
        let app = router().layer(Extension(state));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/import")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn import_har_adds_entries_to_the_capture() {
        let state = test_state().await;
        let har = serde_json::json!({"log": {"version": "1.2", "entries": [
            {
                "startedDateTime": "2026-03-01T10:00:00Z",
                "time": 12,
                "request": {
                    "method": "GET",
                    "url": "https://example.com/a",
                    "headers": [{"name": "Accept", "value": "*/*"}]
                },
                "response": {"status": 200, "headers": [], "content": {"text": "hi"}}
            },
            {"request": {"method": "GET", "url": "ftp://example.com/skipped"}}
        ]}});

        let (status, body) = post_import(state.clone(), serde_json::to_vec(&har).unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["imported"], 1);
        assert_eq!(body["skipped"], 1);

        let stored = state.capture.get_all();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].request.url, "https://example.com/a");
        assert_eq!(stored[0].response.as_ref().unwrap().body, b"hi");
    }

    #[tokio::test]
    async fn import_har_rejects_malformed_input_with_400() {
        let state = test_state().await;
        for body in [b"not json".to_vec(), b"{}".to_vec(), b"[]".to_vec()] {
            let (status, body) = post_import(state.clone(), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["error"].is_string());
        }
        assert!(state.capture.is_empty());
    }

    #[tokio::test]
    async fn import_har_rejects_oversized_payload_with_413() {
        let state = test_state().await;
        let body = vec![b'x'; interceptor_core::har::MAX_HAR_BYTES + 1];
        let (status, body) = post_import(state.clone(), body).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        // When the body reaches the handler, the error is JSON. The Bytes extractor
        // may answer 413 first when its default limit is the same 2 MiB.
        if !body.is_null() {
            assert!(body["error"].is_string());
        }
        assert!(state.capture.is_empty());
    }

    #[tokio::test]
    async fn har_export_can_be_imported_again() {
        let source = test_state().await;
        let mut request = CapturedRequest::new("POST", "https://example.com/login", true);
        request.headers = vec![("Content-Type".into(), "application/json".into())];
        request.body = b"{}".to_vec();
        source.capture.push(
            request,
            Some(CapturedResponse {
                request_id: 0,
                status_code: 403,
                headers: vec![("Server".into(), "x".into())],
                body: Vec::new(),
                duration_ms: 7,
            }),
        );

        let export = router()
            .layer(Extension(source))
            .oneshot(
                Request::builder()
                    .uri("/api/requests/export?format=har")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(export.status(), StatusCode::OK);
        let har = export.into_body().collect().await.unwrap().to_bytes();

        let target = test_state().await;
        let (status, body) = post_import(target.clone(), har.to_vec()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["imported"], 1);

        let entry = &target.capture.get_all()[0];
        assert_eq!(entry.request.method, "POST");
        assert_eq!(entry.request.url, "https://example.com/login");
        assert!(entry.request.tls);
        assert_eq!(
            entry.request.headers,
            vec![("Content-Type".to_string(), "application/json".to_string())]
        );
        let response = entry.response.as_ref().unwrap();
        assert_eq!(response.status_code, 403);
        assert_eq!(response.duration_ms, 7);
    }

    async fn post_status(state: Arc<AppState>, uri: &str, body: serde_json::Value) -> StatusCode {
        router()
            .layer(Extension(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn project_save_and_load_keep_scope_excludes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.i3p").to_string_lossy().into_owned();

        let state = test_state().await;
        state
            .scope
            .set_config(interceptor_core::scope::ScopeConfig {
                includes: vec!["example.com".into()],
                excludes: vec!["logout".into()],
            });
        let saved = post_status(
            state.clone(),
            "/api/project/save",
            serde_json::json!({ "path": path, "scope": ["example.com"] }),
        )
        .await;
        assert_eq!(saved, StatusCode::OK);

        state
            .scope
            .set_config(interceptor_core::scope::ScopeConfig::default());
        let loaded = post_status(
            state.clone(),
            "/api/project/load",
            serde_json::json!({ "path": path }),
        )
        .await;
        assert_eq!(loaded, StatusCode::OK);

        let scope = state.scope.get_config();
        assert_eq!(scope.includes, vec!["example.com".to_string()]);
        assert_eq!(scope.excludes, vec!["logout".to_string()]);
    }

    #[tokio::test]
    async fn dashboard_metrics_contract() {
        let state = test_state().await;
        let app = router().layer(Extension(state));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/dashboard/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        // Every field of the frontend `SystemMetrics` type that the backend provides.
        for field in [
            "timestamp",
            "requests_per_sec",
            "avg_response_time_ms",
            "memory_usage_mb",
            "active_connections",
            "bytes_in_sec",
            "bytes_out_sec",
            "error_rate_percent",
            "uptime_seconds",
        ] {
            assert!(body[field].is_number(), "{field} must be a number");
        }
        assert!(body["timestamp"].as_i64().unwrap() > 1_600_000_000_000);
    }

    #[tokio::test]
    async fn websocket_stats_contract() {
        use interceptor_core::websocket::{WsDirection, WsFrameType};

        let state = test_state().await;
        state
            .ws_capture
            .register_connection("conn-a".into(), "wss://example.com/ws".into());
        state
            .ws_capture
            .capture_frame(
                "conn-a".into(),
                WsDirection::ClientToServer,
                WsFrameType::Text,
                b"ping-body".to_vec(),
                true,
            )
            .expect("capture frame");

        let app = router().layer(Extension(state));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/websocket/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(body["active_connections"], 1);
        assert_eq!(body["total_connections"], 1);
        assert_eq!(body["total_frames"], 1);
        assert_eq!(body["text_frames"], 1);
        assert_eq!(body["binary_frames"], 0);
        assert_eq!(body["control_frames"], 0);
        assert_eq!(body["total_bytes"], 9);
        assert_eq!(body["frames_by_connection"]["conn-a"], 1);

        // Idle capture still returns the full contract (zeros).
        let idle_state = test_state().await;
        let idle_app = router().layer(Extension(idle_state));
        let idle_response = idle_app
            .oneshot(
                Request::builder()
                    .uri("/api/websocket/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(idle_response.status(), StatusCode::OK);
        let idle_bytes = idle_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let idle: serde_json::Value = serde_json::from_slice(&idle_bytes).unwrap();
        assert_eq!(idle["active_connections"], 0);
        assert_eq!(idle["total_connections"], 0);
        assert_eq!(idle["total_frames"], 0);
        assert_eq!(idle["total_bytes"], 0);
        assert!(idle["frames_by_connection"].as_object().unwrap().is_empty());
    }

    #[tokio::test]
    async fn proxy_status_reports_stopped() {
        let state = test_state().await;
        let app = router().layer(Extension(state));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/proxy/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["running"], false);
        assert!(body.get("port").is_some());
        assert!(body.get("intercept_enabled").is_some());
    }

    #[tokio::test]
    async fn intercept_enable_and_list() {
        let state = test_state().await;
        let app = router().layer(Extension(state));
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/intercept")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"enabled":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["enabled"], true);
    }

    /// CLI starts the proxy with the same capture the API serves. A request
    /// through that listener must show up on GET /api/requests (Traffic tab).
    #[tokio::test]
    async fn cli_proxy_request_shows_up_on_traffic_list() {
        interceptor_core::connection_pool::install_crypto_provider();

        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("upstream bind");
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = upstream.accept().await.expect("upstream accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                let n = sock.read(&mut tmp).await.expect("upstream read");
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let body = b"ok";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(response.as_bytes())
                .await
                .expect("upstream write");
            sock.write_all(body).await.expect("upstream body");
        });

        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("proxy bind");
        let proxy_addr = reserved.local_addr().unwrap();
        drop(reserved);

        let state = test_state().await;
        state.proxy.set_addr(proxy_addr);
        state.proxy.start().await.expect("proxy start");

        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("api bind");
        let api_addr = api_listener.local_addr().unwrap();
        let app = crate::build_router(state.clone());
        tokio::spawn(async move {
            axum::serve(
                api_listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("api serve");
        });

        let mut client = None;
        for _ in 0..50 {
            match tokio::net::TcpStream::connect(proxy_addr).await {
                Ok(sock) => {
                    client = Some(sock);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        }
        let mut client = client.expect("proxy did not accept");
        let marker = format!("/smoke-cli-traffic-{}", proxy_addr.port());
        let request = format!(
            "GET http://{upstream_addr}{marker} HTTP/1.1\r\nHost: {upstream_addr}\r\nConnection: close\r\n\r\n"
        );
        client
            .write_all(request.as_bytes())
            .await
            .expect("proxy write");
        let mut proxied = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = tokio::time::timeout(std::time::Duration::from_secs(3), client.read(&mut tmp))
                .await
                .expect("proxy response timeout")
                .expect("proxy read");
            if n == 0 {
                break;
            }
            proxied.extend_from_slice(&tmp[..n]);
            if proxied.windows(2).any(|w| w == b"ok") {
                break;
            }
        }
        let proxied = String::from_utf8_lossy(&proxied);
        assert!(
            proxied.contains("200"),
            "proxy did not return the upstream response: {proxied}"
        );

        let mut listed = String::new();
        for _ in 0..25 {
            let mut api = match tokio::net::TcpStream::connect(api_addr).await {
                Ok(sock) => sock,
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    continue;
                }
            };
            let http = format!(
                "GET /api/requests HTTP/1.1\r\nHost: {api_addr}\r\nConnection: close\r\n\r\n"
            );
            api.write_all(http.as_bytes()).await.expect("api write");
            listed.clear();
            let mut tmp = [0u8; 2048];
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(2), api.read(&mut tmp))
                    .await
                {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => listed.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    Ok(Err(_)) => break,
                }
            }
            if listed.contains(&marker) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        assert!(
            listed.contains(&marker),
            "GET /api/requests did not include traffic captured by the proxy: {listed}"
        );

        state.proxy.stop().await.expect("proxy stop");
    }

    /// HTTPS through the listener must be decrypted, not stored as only a CONNECT tunnel.
    #[tokio::test]
    async fn https_request_shows_inner_url_on_traffic_list() {
        interceptor_core::connection_pool::install_crypto_provider();

        let (origin_ca, origin_cert, origin_key) = test_origin_material();
        let mut server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![origin_cert], origin_key)
            .expect("origin cert");
        server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("upstream bind");
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = upstream.accept().await.expect("upstream accept");
            let mut tls = acceptor.accept(sock).await.expect("origin tls");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                let n = tls.read(&mut tmp).await.expect("origin read");
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let body = b"https-ok";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            tls.write_all(response.as_bytes())
                .await
                .expect("origin write");
            tls.write_all(body).await.expect("origin body");
        });

        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("proxy bind");
        let proxy_addr = reserved.local_addr().unwrap();
        drop(reserved);

        let base = test_state().await;
        let disk_ca = std::fs::read_to_string(base.cert_manager.ca_directory().join("ca_cert.pem"))
            .expect("existing interceptor CA");
        let interceptor_pem = base.cert_manager.ca_pem().expect("ca pem");
        assert_eq!(
            interceptor_pem, disk_ca,
            "runtime CA diverged from the CA on disk"
        );

        let tls = Arc::new(
            interceptor_core::tls::TlsInterceptor::new(base.cert_manager.clone()).expect("mitm"),
        );
        let mut state = (*base).clone();
        let proxy = Arc::new(ProxyController::new(
            proxy_addr,
            state.capture.clone(),
            state.rules.clone(),
            state.scope.clone(),
            Some(tls),
            Some(state.plugin_manager.clone()),
            Some(state.scanner.clone()),
            state.intercept.clone(),
        ));
        proxy.set_connection_pool(ConnectionPool::trusting_extra(vec![origin_ca]));
        state.proxy = proxy;
        let state = Arc::new(state);
        state.proxy.start().await.expect("proxy start");

        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("api bind");
        let api_addr = api_listener.local_addr().unwrap();
        let app = crate::build_router(state.clone());
        tokio::spawn(async move {
            axum::serve(
                api_listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("api serve");
        });

        let mut client = None;
        for _ in 0..50 {
            match tokio::net::TcpStream::connect(proxy_addr).await {
                Ok(sock) => {
                    client = Some(sock);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        }
        let mut client = client.expect("proxy did not accept");
        let connect = format!("CONNECT {upstream_addr} HTTP/1.1\r\nHost: {upstream_addr}\r\n\r\n");
        client
            .write_all(connect.as_bytes())
            .await
            .expect("connect write");
        let mut preface = Vec::new();
        let mut tmp = [0u8; 256];
        loop {
            let n = tokio::time::timeout(std::time::Duration::from_secs(3), client.read(&mut tmp))
                .await
                .expect("connect timeout")
                .expect("connect read");
            assert!(n > 0, "proxy closed before CONNECT response");
            preface.extend_from_slice(&tmp[..n]);
            if preface.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let preface_text = String::from_utf8_lossy(&preface);
        assert!(
            preface_text.contains("200"),
            "CONNECT was not accepted: {preface_text}"
        );

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(pem_certificate(&interceptor_pem))
            .expect("interceptor CA");
        let mut client_config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
        let server_name = rustls::pki_types::ServerName::try_from("127.0.0.1")
            .expect("ip server name")
            .to_owned();
        let mut tls_stream = connector
            .connect(server_name, client)
            .await
            .expect("mitm handshake");
        let inner = format!(
            "GET /inner-https HTTP/1.1\r\nHost: {upstream_addr}\r\nConnection: close\r\n\r\n"
        );
        tls_stream
            .write_all(inner.as_bytes())
            .await
            .expect("inner write");
        let mut proxied = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n =
                tokio::time::timeout(std::time::Duration::from_secs(5), tls_stream.read(&mut tmp))
                    .await
                    .expect("inner response timeout")
                    .expect("inner read");
            if n == 0 {
                break;
            }
            proxied.extend_from_slice(&tmp[..n]);
            if proxied.windows(8).any(|w| w == b"https-ok") {
                break;
            }
        }
        let proxied = String::from_utf8_lossy(&proxied);
        assert!(
            proxied.contains("200"),
            "decrypted request was not forwarded: {proxied}"
        );

        let marker = format!("https://{upstream_addr}/inner-https");
        let mut listed = String::new();
        for _ in 0..25 {
            let mut api = match tokio::net::TcpStream::connect(api_addr).await {
                Ok(sock) => sock,
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    continue;
                }
            };
            let http = format!(
                "GET /api/requests HTTP/1.1\r\nHost: {api_addr}\r\nConnection: close\r\n\r\n"
            );
            api.write_all(http.as_bytes()).await.expect("api write");
            listed.clear();
            let mut tmp = [0u8; 4096];
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(2), api.read(&mut tmp))
                    .await
                {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => listed.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    Ok(Err(_)) => break,
                }
            }
            if listed.contains(&marker) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        assert!(
            listed.contains(&marker),
            "GET /api/requests did not include the decrypted URL {marker}: {listed}"
        );

        state.proxy.stop().await.expect("proxy stop");
    }

    fn pem_certificate(pem: &str) -> rustls::pki_types::CertificateDer<'static> {
        let b64: String = pem.lines().filter(|line| !line.starts_with('-')).collect();
        rustls::pki_types::CertificateDer::from(BASE64.decode(b64.trim()).expect("pem base64"))
    }

    fn test_origin_material() -> (
        rustls::pki_types::CertificateDer<'static>,
        rustls::pki_types::CertificateDer<'static>,
        rustls::pki_types::PrivateKeyDer<'static>,
    ) {
        use rcgen::{
            BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
        };
        use time::{Duration, OffsetDateTime};

        let mut ca_params = CertificateParams::new(vec!["Test Origin CA".to_string()]).unwrap();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Test Origin CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca_params.not_before = OffsetDateTime::now_utc() - Duration::days(1);
        ca_params.not_after = OffsetDateTime::now_utc() + Duration::days(2);
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), &ca_key).unwrap();

        let mut leaf = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        leaf.distinguished_name
            .push(DnType::CommonName, "127.0.0.1");
        leaf.not_before = ca_params.not_before;
        leaf.not_after = ca_params.not_after;
        let leaf_key = KeyPair::generate().unwrap();
        let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();

        let ca_der = pem_certificate(&ca_cert.pem());
        let leaf_der = rustls::pki_types::CertificateDer::from(leaf_cert.der().to_vec());
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
        );
        (ca_der, leaf_der, key)
    }

    /// An attack started over the API must surface its results over the API:
    /// POST /api/intruder/start, observe running while upstream is held open,
    /// then release and confirm final rows on GET /api/intruder/results.
    #[tokio::test]
    async fn intruder_attack_results_come_back_over_api() {
        interceptor_core::connection_pool::install_crypto_provider();

        // Gate: upstream holds each response open until the test releases it,
        // so status can be observed while the attack is still in flight.
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let arrived = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("upstream bind");
        let upstream_addr = upstream.local_addr().unwrap();
        let arrived_up = arrived.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match upstream.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let mut release_rx = release_rx.clone();
                let arrived = arrived_up.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    arrived.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    while !*release_rx.borrow() {
                        if release_rx.changed().await.is_err() {
                            return;
                        }
                    }
                    let body = b"ok";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });

        let state = test_state().await;
        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("api bind");
        let api_addr = api_listener.local_addr().unwrap();
        let app = crate::build_router(state.clone());
        tokio::spawn(async move {
            axum::serve(
                api_listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("api serve");
        });

        // Build the attack body with serde so the template (CRLFs and markers)
        // is encoded correctly.
        let template = format!(
            "GET http://{upstream_addr}/probe-\u{00a7}x\u{00a7} HTTP/1.1\r\nHost: {upstream_addr}\r\nConnection: close\r\n\r\n"
        );
        let body = serde_json::json!({
            "template": template,
            "config": {
                "positions": [{ "start": 0, "end": 0, "name": "x" }],
                "payloads": ["alpha", "beta"],
                "attack_type": "Sniper",
                "options": { "concurrency": 2, "delay_ms": 0 }
            }
        })
        .to_string();

        // POST /api/intruder/start
        let start = post_json(api_addr, "/api/intruder/start", &body).await;
        assert!(
            start.contains("200 OK"),
            "intruder start was rejected: {start}"
        );

        // Wait until at least one probe has reached the held-open upstream.
        let mut saw_arrival = false;
        for _ in 0..50 {
            if arrived.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                saw_arrival = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        assert!(saw_arrival, "upstream never saw an in-flight probe");

        // While upstream is still holding responses, status must report running.
        let mid = get_path(api_addr, "/api/intruder/status").await;
        assert!(
            mid.contains("\"running\":true"),
            "status did not report running while attack was in flight: {mid}"
        );

        // Release upstream so in-flight requests can finish.
        release_tx.send(true).expect("release send");

        // Poll GET /api/intruder/status until the attack drains (2 payloads).
        let mut drained = false;
        for _ in 0..50 {
            let status = get_path(api_addr, "/api/intruder/status").await;
            if status.contains("\"result_count\":2") && status.contains("\"running\":false") {
                drained = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        assert!(drained, "attack did not finish with 2 results in time");

        // GET /api/intruder/results must carry both payloads.
        let results = get_path(api_addr, "/api/intruder/results").await;
        assert!(
            results.contains("alpha") && results.contains("beta"),
            "results did not come back over the API: {results}"
        );
        assert!(
            results.contains("\"status_code\":200"),
            "upstream status was not recorded: {results}"
        );
    }

    async fn post_json(addr: SocketAddr, path: &str, body: &str) -> String {
        let mut sock = tokio::net::TcpStream::connect(addr)
            .await
            .expect("api connect");
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(req.as_bytes()).await.expect("api write");
        read_response(sock).await
    }

    async fn get_path(addr: SocketAddr, path: &str) -> String {
        let mut sock = tokio::net::TcpStream::connect(addr)
            .await
            .expect("api connect");
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.expect("api write");
        read_response(sock).await
    }

    async fn read_response(mut sock: tokio::net::TcpStream) -> String {
        let mut out = String::new();
        let mut tmp = [0u8; 2048];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(3), sock.read(&mut tmp)).await
            {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(n)) => out.push_str(&String::from_utf8_lossy(&tmp[..n])),
                Ok(Err(_)) => break,
            }
        }
        out
    }
}
