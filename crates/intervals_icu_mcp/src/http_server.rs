//! HTTP transport bootstrap: server assembly, rate limiting,
//! reverse-proxy base-path mounting, TCP keepalive, and graceful shutdown.

use std::sync::Arc;

use crate::IntervalsMcpHandler;
use crate::auth;
use crate::auth_ui;
use crate::http_middleware::request_id_middleware;
use crate::intents::journal::OperationJournal;
use crate::metrics;
use crate::reject_legacy_token_registry_path;
use crate::state_store;
use crate::token_registry;

/// Resolve once a shutdown signal arrives, recording the signal time so the
/// caller can measure how long draining in-flight requests took.
async fn shutdown_signal(
    signal_at: Arc<std::sync::OnceLock<std::time::Instant>>,
    on_shutdown: impl FnOnce() + Send + 'static,
) {
    #[cfg(unix)]
    let reason = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut sigterm) => tokio::select! {
            _ = tokio::signal::ctrl_c() => "ctrl_c",
            _ = sigterm.recv() => "sigterm",
        },
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            "ctrl_c"
        }
    };
    #[cfg(not(unix))]
    let reason = {
        let _ = tokio::signal::ctrl_c().await;
        "ctrl_c"
    };
    let _ = signal_at.set(std::time::Instant::now());
    on_shutdown();
    tracing::info!(
        signal = reason,
        "shutdown signal received, draining in-flight requests"
    );
}

/// Default JWT lifetime: 90 days in seconds.
const DEFAULT_JWT_TTL_SECONDS: u64 = 7_776_000;
/// Default MCP `/mcp` rate limit in requests per second.
const DEFAULT_MCP_RATE_PER_SECOND: u64 = 5;
/// Default MCP `/mcp` token bucket burst capacity.
const DEFAULT_MCP_BURST_SIZE: u32 = 30;
/// Default request-handling timeout before answering 408.
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;
/// Default idle-connection timeout (also the TCP keepalive idle probe).
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;
/// Fallback upstream base URL when `INTERVALS_ICU_BASE_URL` is unset.
const DEFAULT_BASE_URL: &str = "https://intervals.icu";

/// Tunables for the HTTP transport, parsed once at startup.
///
/// Reading goes through [`HttpServerConfig::from_lookup`] so unit tests can
/// pin parsing behavior without mutating process-global environment variables.
struct HttpServerConfig {
    jwt_ttl_seconds: u64,
    request_timeout: std::time::Duration,
    idle_timeout: std::time::Duration,
    mcp_rate_per_second: u64,
    mcp_burst_size: u32,
    base_url: String,
    cookie_secure: bool,
    base_path: String,
    allowed_hosts: String,
    allowed_origins: String,
}

impl HttpServerConfig {
    /// Resolve every tunable through `get`, falling back to defaults when a
    /// key is absent, unparsable, or (for rate limits) zero.
    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let (mcp_rate_per_second, mcp_burst_size) = parse_rate_limit_values(
            get("MCP_RATE_LIMIT_PER_SECOND").as_deref(),
            get("MCP_RATE_LIMIT_BURST").as_deref(),
        );
        Self {
            jwt_ttl_seconds: get("JWT_TTL_SECONDS")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(DEFAULT_JWT_TTL_SECONDS),
            request_timeout: std::time::Duration::from_secs(
                get("REQUEST_TIMEOUT_SECONDS")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS),
            ),
            idle_timeout: std::time::Duration::from_secs(
                get("IDLE_TIMEOUT_SECONDS")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS),
            ),
            mcp_rate_per_second,
            mcp_burst_size,
            base_url: get("INTERVALS_ICU_BASE_URL").unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            cookie_secure: get("MCP_COOKIE_SECURE").is_none_or(|v| v != "false" && v != "0"),
            base_path: normalize_base_path(&get("MCP_PUBLIC_BASE_PATH").unwrap_or_default()),
            allowed_hosts: get("MCP_ALLOWED_HOSTS").unwrap_or_default(),
            allowed_origins: get("MCP_ALLOWED_ORIGINS").unwrap_or_default(),
        }
    }

    /// Load tunables from the process environment.
    fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }
}

/// HTTP mode: multi-tenant with JWT authentication.
pub async fn run_http_server(
    address: std::net::SocketAddr,
    max_body_size: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    reject_legacy_token_registry_path()?;
    let _ = metrics::init_prometheus_recorder();

    let jwt_master_key_hex = std::env::var("JWT_MASTER_KEY")
        .map_err(|_| "JWT_MASTER_KEY environment variable is required for HTTP mode")?;

    let master_key_config = auth::MasterKeyConfig::from_hex(&jwt_master_key_hex)
        .map_err(|e| format!("Invalid JWT_MASTER_KEY: {e}"))?;

    let jwt_manager = Arc::new(auth::JwtManager::from_master_key(&master_key_config));

    let config = HttpServerConfig::from_env();

    let state_store = state_store::StateStore::from_env()?;
    let operation_journal = OperationJournal::new(state_store.clone());
    operation_journal.refresh_unknown_metrics().await;
    let token_registry = token_registry::TokenRegistry::from_store(state_store.clone());

    let app_state = Arc::new(auth::AppState {
        jwt_manager,
        jwt_ttl_seconds: config.jwt_ttl_seconds,
        base_url: config.base_url.clone(),
        tokens: token_registry,
    });

    let handler = IntervalsMcpHandler::new_multi_tenant_with_journal(operation_journal)?;

    let (app, mcp_shutdown) = build_app_with_shutdown(handler, app_state, &config, max_body_size);

    // Configuration summary as one auditable event (values only, never secrets).
    tracing::info!(
        %address,
        base_url = %config.base_url,
        request_timeout_secs = config.request_timeout.as_secs(),
        idle_timeout_secs = config.idle_timeout.as_secs(),
        jwt_ttl_seconds = config.jwt_ttl_seconds,
        mcp_rate_per_second = config.mcp_rate_per_second,
        mcp_burst_size = config.mcp_burst_size,
        max_body_size,
        cookie_secure = config.cookie_secure,
        "starting HTTP server with JWT authentication"
    );

    let listener = bind_listener(address, config.idle_timeout)?;
    let signal_at: Arc<std::sync::OnceLock<std::time::Instant>> =
        Arc::new(std::sync::OnceLock::new());
    serve_with_shutdown(
        listener,
        app,
        shutdown_signal(Arc::clone(&signal_at), mcp_shutdown),
    )
    .await?;

    let drain_ms = signal_at
        .get()
        .map_or_default(|signal_time| signal_time.elapsed().as_millis());
    tracing::info!(drain_ms, "HTTP server stopped");

    Ok(())
}

/// Assemble the complete application router: root redirect, auth, operator UI,
/// MCP endpoint, health, and metrics, mounted under the public base path.
#[cfg(test)]
fn build_app(
    handler: IntervalsMcpHandler,
    app_state: Arc<auth::AppState>,
    config: &HttpServerConfig,
    max_body_size: usize,
) -> axum::Router {
    build_app_with_shutdown(handler, app_state, config, max_body_size).0
}

fn build_app_with_shutdown(
    handler: IntervalsMcpHandler,
    app_state: Arc<auth::AppState>,
    config: &HttpServerConfig,
    max_body_size: usize,
) -> (axum::Router, Box<dyn FnOnce() + Send + 'static>) {
    let request_timeout = config.request_timeout;
    if !config.base_path.is_empty() {
        tracing::info!(
            base_path = %config.base_path,
            "serving under public base path (reverse proxy must pass the prefix through, no rewrite)"
        );
    }
    let ui_state = auth_ui::UiState::new(
        app_state.clone(),
        config.cookie_secure,
        config.base_path.clone(),
    );

    let ui_config = tower_governor::governor::GovernorConfigBuilder::default()
        .per_second(2)
        .burst_size(5)
        .finish()
        .unwrap();

    let ui_route = axum::Router::new()
        .route("/ui", axum::routing::get(auth_ui::ui_home))
        .route("/ui/token", axum::routing::post(auth_ui::ui_create_token))
        .route("/ui/tokens", axum::routing::get(auth_ui::ui_list_tokens))
        .route(
            "/ui/revoke/{jti}",
            axum::routing::post(auth_ui::ui_revoke_token),
        )
        .route("/ui/static/css", axum::routing::get(auth_ui::serve_css))
        .layer(tower_governor::GovernorLayer::new(ui_config))
        .with_state(ui_state);

    let auth_config = tower_governor::governor::GovernorConfigBuilder::default()
        .per_second(1)
        .burst_size(3)
        .finish()
        .unwrap();
    let auth_route = axum::Router::new()
        .route("/auth", axum::routing::post(auth::auth_endpoint))
        .layer(tower_governor::GovernorLayer::new(auth_config))
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .with_state(app_state.clone());

    let session = Arc::new(crate::session::LoggingSessionManager::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    ));

    let mcp_rmcp_config = build_mcp_rmcp_config_with_origins(
        &config.allowed_hosts,
        &config.allowed_origins,
        max_body_size,
    );
    let mcp_shutdown = mcp_rmcp_config.cancellation_token.clone();
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || Ok(handler.clone()),
        session,
        mcp_rmcp_config,
    );

    let mcp_route = apply_mcp_governor_layer(
        axum::Router::new()
            .nest_service("/mcp", mcp_service)
            .layer(axum::Extension(auth::HttpBaseUrl(config.base_url.clone()))),
        config.mcp_rate_per_second,
        config.mcp_burst_size,
    )
    .layer(axum::middleware::from_fn_with_state(
        app_state.clone(),
        auth::auth_middleware,
    ))
    .layer(axum::extract::DefaultBodyLimit::max(max_body_size))
    .layer(tower_http::timeout::TimeoutLayer::with_status_code(
        axum::http::StatusCode::REQUEST_TIMEOUT,
        request_timeout,
    ));

    let health_route = axum::Router::new().route("/health", axum::routing::get(|| async { "ok" }));

    let metrics_route = metrics::create_metrics_router();

    let root_redirect_target = format!("{}/ui", config.base_path);
    let app = axum::Router::new()
        .route(
            "/",
            axum::routing::get(move || {
                let target = root_redirect_target.clone();
                async move { axum::response::Redirect::to(target.as_str()) }
            }),
        )
        .merge(auth_route)
        .merge(ui_route)
        .merge(mcp_route)
        .merge(health_route)
        .merge(metrics_route)
        .layer(axum::middleware::from_fn(metrics::metrics_middleware));

    (
        apply_public_base_path(app, &config.base_path)
            .layer(axum::middleware::from_fn(request_id_middleware)),
        Box::new(move || mcp_shutdown.cancel()),
    )
}

/// Create a TCP listener on `address` with keepalive to prevent idle
/// connection drops, ready for [`serve_with_shutdown`].
fn bind_listener(
    address: std::net::SocketAddr,
    idle_timeout: std::time::Duration,
) -> Result<tokio::net::TcpListener, std::io::Error> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    configure_tcp_keepalive(&socket, idle_timeout)?;
    socket.set_nonblocking(true)?;
    let sock_addr = socket2::SockAddr::from(address);
    socket.bind(&sock_addr)?;
    socket.listen(128)?;
    // Convert socket2::Socket → std::net::TcpListener → tokio::net::TcpListener
    let std_listener: std::net::TcpListener = socket.into();
    tokio::net::TcpListener::from_std(std_listener)
}

/// Serve `app` until `shutdown` resolves, draining in-flight requests.
async fn serve_with_shutdown(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), std::io::Error> {
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

/// Build the rmcp `StreamableHttpServerConfig`, applying allowed hosts,
/// allowed origins, `json_response: true`, and `max_request_body_bytes`.
///
/// - When `allowed_hosts_input` is empty, uses the rmcp default
///   (`localhost`, `127.0.0.1`, `::1`) for DNS-rebinding protection.
/// - When `allowed_origins_input` is empty, calls `enforce_origin_validation()`
///   so any request bearing an `Origin` header is rejected with `403 Forbidden`,
///   while non-browser MCP clients without `Origin` continue to pass.
/// - When `allowed_origins_input` is non-empty, parses comma-separated origins
///   (with whitespace trimming) into `with_allowed_origins(...)`.
pub fn build_mcp_rmcp_config_with_origins(
    allowed_hosts_input: &str,
    allowed_origins_input: &str,
    max_body_size: usize,
) -> rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig {
    let mut cfg =
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default()
            .with_json_response(true)
            .with_max_request_body_bytes(max_body_size);

    let hosts: Vec<String> = allowed_hosts_input
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if !hosts.is_empty() {
        cfg = cfg.with_allowed_hosts(hosts);
    }

    let origins: Vec<String> = allowed_origins_input
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if origins.is_empty() {
        cfg = cfg.enforce_origin_validation();
    } else {
        cfg = cfg.with_allowed_origins(origins);
    }

    cfg
}

/// Build the rmcp `StreamableHttpServerConfig`, applying allowed hosts from env.
///
/// Backward-compatible wrapper around [`build_mcp_rmcp_config_with_origins`]
/// using default Origin enforcement and 1 MiB body cap.
pub fn build_mcp_rmcp_config(
    allowed_hosts_input: &str,
) -> rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig {
    build_mcp_rmcp_config_with_origins(allowed_hosts_input, "", 1024 * 1024)
}

/// Normalize a public base path from configuration.
///
/// Returns an empty string for root deployment (no prefix). Otherwise returns
/// a canonical path starting with `/` and without a trailing `/`.
/// Examples: `"intervals"` → `"/intervals"`, `"/intervals/"` → `"/intervals"`,
/// `"/"` → `""`, `""` → `""`.
pub fn normalize_base_path(raw: &str) -> String {
    // Collapse duplicate slashes so axum `nest` never sees a `//…` path
    // (nest panics on those), then trim leading/trailing slashes.
    let trimmed: Vec<&str> = raw
        .trim()
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    if trimmed.is_empty() {
        return String::new();
    }
    format!("/{}", trimmed.join("/"))
}

/// Mount `app` under `base_path` for reverse-proxy prefix pass-through.
///
/// The proxy forwards the full public path (e.g. `/intervals/mcp`) without
/// rewriting; this nests every route under `{base_path}/…`. The argument is
/// re-normalized via [`normalize_base_path`] so any raw input is safe.
///
/// - `base_path == ""` returns `app` unchanged (root deployment).
/// - `GET {base_path}` is matched by the app's inner `/` route (axum `nest`
///   matches the bare prefix); the inner `/` handler must redirect to
///   `{base_path}/ui`.
/// - `GET {base_path}/` is NOT matched by `nest` (axum matches `/x` but not
///   `/x/`), so this outer fallback redirects it to `{base_path}/ui`.
/// - Every other unmatched path — including root-level paths outside the
///   prefix — returns 404, freeing the domain root for other services.
pub fn apply_public_base_path(app: axum::Router, base_path: &str) -> axum::Router {
    use axum::response::IntoResponse as _;

    let base_path = normalize_base_path(base_path);
    if base_path.is_empty() {
        return app;
    }
    let ui_index = format!("{base_path}/ui");
    let trailing_slash = format!("{base_path}/");
    axum::Router::new()
        .nest(&base_path, app)
        .fallback(move |uri: axum::http::Uri| {
            let ui_index = ui_index.clone();
            let trailing_slash = trailing_slash.clone();
            async move {
                if uri.path() == trailing_slash.as_str() {
                    return axum::response::Redirect::to(ui_index.as_str()).into_response();
                }
                (axum::http::StatusCode::NOT_FOUND, axum::body::Body::empty()).into_response()
            }
        })
}

/// Rate limit key extractor that uses `athlete_id` from JWT credentials
/// as the rate-limiting key. Falls back to client IP for unauthenticated requests.
#[derive(Debug, Clone)]
struct AthleteKeyExtractor;

impl tower_governor::key_extractor::KeyExtractor for AthleteKeyExtractor {
    type Key = String;

    fn extract<T>(
        &self,
        req: &axum::http::Request<T>,
    ) -> Result<String, tower_governor::errors::GovernorError> {
        // Prefer athlete_id from JWT credentials (set by auth_middleware)
        if let Some(creds) = req.extensions().get::<auth::DecryptedCredentials>() {
            return Ok(creds.athlete_id.clone());
        }
        // Fallback to client IP for unauthenticated endpoints
        if let Some(addr) = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        {
            return Ok(format!("ip:{}", addr.0.ip()));
        }
        Err(tower_governor::errors::GovernorError::UnableToExtractKey)
    }
}

/// Convert a requests-per-second target into `tower_governor`'s nanosecond
/// replenishment interval (how often 1 token is added to the bucket).
fn replenishment_interval_ns(requests_per_second: u64) -> u64 {
    (1_000_000_000 / requests_per_second.max(1)).max(1)
}

/// Apply the per-athlete `/mcp` governor layer where `requests_per_second`
/// truly means requests per second (not seconds per token).
fn apply_mcp_governor_layer<S>(
    router: axum::Router<S>,
    requests_per_second: u64,
    burst_size: u32,
) -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let mcp_config = tower_governor::governor::GovernorConfigBuilder::default()
        .per_nanosecond(replenishment_interval_ns(requests_per_second))
        .burst_size(burst_size.max(1))
        .key_extractor(AthleteKeyExtractor)
        .finish()
        .unwrap();
    let mcp_governor = tower_governor::GovernorLayer::new(mcp_config).error_handler(|err| {
        if let tower_governor::errors::GovernorError::TooManyRequests { wait_time, .. } = &err {
            metrics::record_rate_limited("mcp");
            tracing::warn!(wait_time, "MCP rate limit exceeded");
        }
        err.into_response().map(axum::body::Body::from)
    });
    router.layer(mcp_governor)
}

/// Parse rate limit config from optional string values.
/// Returns `(per_second, burst_size)` with defaults of 5 req/s and burst 30.
fn parse_rate_limit_values(per_second: Option<&str>, burst_size: Option<&str>) -> (u64, u32) {
    let rate = match per_second
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v > 0)
    {
        Some(v) => v,
        None => {
            if per_second.is_some() {
                tracing::warn!(
                    value = ?per_second,
                    "MCP_RATE_LIMIT_PER_SECOND is invalid or zero, using default {DEFAULT_MCP_RATE_PER_SECOND}"
                );
            }
            DEFAULT_MCP_RATE_PER_SECOND
        }
    };
    let burst = match burst_size
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&v| v > 0)
    {
        Some(v) => v,
        None => {
            if burst_size.is_some() {
                tracing::warn!(
                    value = ?burst_size,
                    "MCP_RATE_LIMIT_BURST is invalid or zero, using default {DEFAULT_MCP_BURST_SIZE}"
                );
            }
            DEFAULT_MCP_BURST_SIZE
        }
    };
    (rate, burst)
}

/// Configure TCP keepalive on a socket2::Socket.
///
/// Sets idle time before sending keepalive probes and interval between probes.
/// OS defaults are used for retry count.
fn configure_tcp_keepalive(
    socket: &socket2::Socket,
    idle: std::time::Duration,
) -> Result<(), std::io::Error> {
    socket.set_keepalive(true)?;
    // The OS rejects zero values for keepalive time; clamp to at least 1 second.
    let idle = if idle.is_zero() {
        std::time::Duration::from_secs(1)
    } else {
        idle
    };
    let ka = socket2::TcpKeepalive::new()
        .with_time(idle)
        .with_interval(std::time::Duration::from_secs(10));
    socket.set_tcp_keepalive(&ka)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::DecryptedCredentials;
    use secrecy::SecretString;

    // ── AthleteKeyExtractor tests ──────────────────────────────────────

    #[test]
    fn athlete_key_extractor_extracts_athlete_id_from_credentials() {
        use tower_governor::key_extractor::KeyExtractor;

        let mut req = axum::http::Request::builder()
            .uri("http://localhost/mcp")
            .body(())
            .unwrap();
        req.extensions_mut().insert(DecryptedCredentials {
            athlete_id: "athlete-42".to_string(),
            api_key: SecretString::new("secret-key".to_string().into()),
        });

        let key = AthleteKeyExtractor.extract(&req).unwrap();
        assert_eq!(key, "athlete-42");
    }

    #[test]
    fn athlete_key_extractor_falls_back_to_ip_when_no_credentials() {
        use tower_governor::key_extractor::KeyExtractor;

        let addr: std::net::SocketAddr = "10.0.0.1:54321".parse().unwrap();
        let mut req = axum::http::Request::builder()
            .uri("http://localhost/mcp")
            .body(())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));

        let key = AthleteKeyExtractor.extract(&req).unwrap();
        assert_eq!(key, "ip:10.0.0.1");
    }

    #[test]
    fn athlete_key_extractor_returns_error_when_no_key_available() {
        use tower_governor::key_extractor::KeyExtractor;

        let req = axum::http::Request::builder()
            .uri("http://localhost/mcp")
            .body(())
            .unwrap();

        let result = AthleteKeyExtractor.extract(&req);
        assert!(result.is_err());
    }

    #[test]
    fn athlete_key_extractor_prefers_credentials_over_ip() {
        use tower_governor::key_extractor::KeyExtractor;

        let addr: std::net::SocketAddr = "10.0.0.1:54321".parse().unwrap();
        let mut req = axum::http::Request::builder()
            .uri("http://localhost/mcp")
            .body(())
            .unwrap();
        req.extensions_mut().insert(DecryptedCredentials {
            athlete_id: "athlete-99".to_string(),
            api_key: SecretString::new("key".to_string().into()),
        });
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));

        let key = AthleteKeyExtractor.extract(&req).unwrap();
        assert_eq!(key, "athlete-99");
    }

    // ── Rate limit config parsing tests ─────────────────────────────────

    #[test]
    fn parse_rate_limit_both_none_returns_defaults() {
        let (rate, burst) = parse_rate_limit_values(None, None);
        assert_eq!(rate, 5);
        assert_eq!(burst, 30);
    }

    #[test]
    fn parse_rate_limit_valid_values() {
        let (rate, burst) = parse_rate_limit_values(Some("10"), Some("30"));
        assert_eq!(rate, 10);
        assert_eq!(burst, 30);
    }

    #[test]
    fn parse_rate_limit_invalid_rate_returns_default() {
        let (rate, _) = parse_rate_limit_values(Some("not-a-number"), Some("30"));
        assert_eq!(rate, 5);
    }

    #[test]
    fn parse_rate_limit_invalid_burst_returns_default() {
        let (_, burst) = parse_rate_limit_values(Some("10"), Some("also-not"));
        assert_eq!(burst, 30);
    }

    #[test]
    fn parse_rate_limit_zero_rate_returns_default() {
        let (rate, _) = parse_rate_limit_values(Some("0"), Some("30"));
        assert_eq!(rate, 5);
    }

    #[test]
    fn parse_rate_limit_zero_burst_returns_default() {
        let (_, burst) = parse_rate_limit_values(Some("10"), Some("0"));
        assert_eq!(burst, 30);
    }

    #[test]
    fn parse_rate_limit_mixed_valid_invalid() {
        let (rate, burst) = parse_rate_limit_values(Some("8"), None);
        assert_eq!(rate, 8);
        assert_eq!(burst, 30);
    }

    #[test]
    fn replenishment_interval_ns_converts_requests_per_second_accurately() {
        assert_eq!(replenishment_interval_ns(5), 200_000_000);
        assert_eq!(replenishment_interval_ns(10), 100_000_000);
        assert_eq!(replenishment_interval_ns(1), 1_000_000_000);
        assert_eq!(replenishment_interval_ns(0), 1_000_000_000);
    }

    #[tokio::test]
    async fn mcp_governor_allows_default_burst_and_replenishes_at_req_per_sec() {
        let app = apply_mcp_governor_layer(
            axum::Router::new().route("/mcp", axum::routing::post(|| async { "ok" })),
            5,
            30,
        )
        .layer(axum::middleware::from_fn(
            |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.extensions_mut().insert(auth::DecryptedCredentials {
                    athlete_id: "i426992".to_string(),
                    api_key: secrecy::SecretString::new("test-key".into()),
                });
                next.run(req).await
            },
        ));

        let listener = tokio::net::TcpListener::bind(std::net::SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            0,
        )))
        .await
        .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/mcp");

        // All 30 burst requests succeed without hitting 429.
        for i in 0..30 {
            let resp = client.post(&url).send().await.unwrap();
            assert_eq!(
                resp.status().as_u16(),
                200,
                "request {i} should fit in default burst=30"
            );
        }

        // The 31st immediate request hits 429 and includes retry-after.
        let limited = client.post(&url).send().await.unwrap();
        assert_eq!(limited.status().as_u16(), 429);
        assert!(limited.headers().contains_key("retry-after"));

        // After 250ms (5 req/s => 1 token every 200ms), another request succeeds.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let replenished = client.post(&url).send().await.unwrap();
        assert_eq!(replenished.status().as_u16(), 200);

        server.abort();
    }

    // ── TCP keepalive tests ────────────────────────────────────────────

    #[test]
    fn configure_tcp_keepalive_sets_keepalive_on_socket() {
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(addr),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .unwrap();

        let idle = std::time::Duration::from_mins(1);
        configure_tcp_keepalive(&socket, idle).unwrap();

        // Verify keepalive is enabled by checking the socket option
        assert!(
            socket.keepalive().unwrap(),
            "TCP keepalive should be enabled on the socket"
        );
    }

    #[test]
    fn configure_tcp_keepalive_with_zero_duration_still_sets_keepalive() {
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(addr),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .unwrap();

        let idle = std::time::Duration::from_secs(0);
        configure_tcp_keepalive(&socket, idle).unwrap();

        // Even with 0 duration, keepalive should be set (OS will use minimum)
        assert!(socket.keepalive().unwrap());
    }

    // ── build_mcp_rmcp_config tests ───────────────────────────────────

    #[test]
    fn build_mcp_rmcp_config_empty_uses_default() {
        let config = super::build_mcp_rmcp_config("");
        // Default config should work without panicking
        let _ = config;
    }

    // ── normalize_base_path tests ─────────────────────────────────────

    #[test]
    fn normalize_base_path_cases() {
        assert_eq!(super::normalize_base_path(""), "");
        assert_eq!(super::normalize_base_path("/"), "");
        assert_eq!(super::normalize_base_path("//"), "");
        assert_eq!(super::normalize_base_path("intervals"), "/intervals");
        assert_eq!(super::normalize_base_path("/intervals"), "/intervals");
        assert_eq!(super::normalize_base_path("/intervals/"), "/intervals");
        assert_eq!(super::normalize_base_path("  /intervals/  "), "/intervals");
        assert_eq!(super::normalize_base_path("intervals/"), "/intervals");
        // Multi-segment prefixes are supported (nest accepts them).
        assert_eq!(
            super::normalize_base_path("/mcp/intervals/"),
            "/mcp/intervals"
        );
        // Duplicate slashes are collapsed anywhere in the path —
        // axum::nest panics on "//…" paths.
        assert_eq!(super::normalize_base_path("//intervals//"), "/intervals");
        assert_eq!(super::normalize_base_path("///"), "");
        assert_eq!(super::normalize_base_path("/a//b"), "/a/b");
        assert_eq!(
            super::normalize_base_path("intervals//mcp"),
            "/intervals/mcp"
        );
        // Raw/unnormalized input is safe for apply_public_base_path.
        assert_eq!(super::normalize_base_path("  //a/b/  "), "/a/b");
    }

    #[test]
    fn build_mcp_rmcp_config_with_hosts() {
        let config = super::build_mcp_rmcp_config("example.com, api.example.com");
        let _ = config;
    }

    // ── HttpServerConfig tests ────────────────────────────────────────

    /// Build a config from explicit key/value pairs so tests never depend
    /// on process-global environment variables.
    fn config_from(pairs: &[(&str, &str)]) -> HttpServerConfig {
        HttpServerConfig::from_lookup(|key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        })
    }

    #[test]
    fn http_config_defaults_when_no_values_present() {
        let config = config_from(&[]);
        assert_eq!(config.jwt_ttl_seconds, 7_776_000);
        assert_eq!(config.request_timeout, std::time::Duration::from_secs(30));
        assert_eq!(config.idle_timeout, std::time::Duration::from_mins(1));
        assert_eq!(config.mcp_rate_per_second, 5);
        assert_eq!(config.mcp_burst_size, 30);
        assert_eq!(config.base_url, "https://intervals.icu");
        assert!(config.cookie_secure);
        assert_eq!(config.base_path, "");
        assert_eq!(config.allowed_hosts, "");
        assert_eq!(config.allowed_origins, "");
    }

    #[test]
    fn http_config_parses_values_from_lookup() {
        let config = config_from(&[
            ("JWT_TTL_SECONDS", "120"),
            ("REQUEST_TIMEOUT_SECONDS", "5"),
            ("IDLE_TIMEOUT_SECONDS", "7"),
            ("MCP_RATE_LIMIT_PER_SECOND", "9"),
            ("MCP_RATE_LIMIT_BURST", "20"),
            ("INTERVALS_ICU_BASE_URL", "https://example.com"),
            ("MCP_COOKIE_SECURE", "false"),
            ("MCP_PUBLIC_BASE_PATH", "/intervals/"),
            ("MCP_ALLOWED_HOSTS", "a.example, b.example"),
            (
                "MCP_ALLOWED_ORIGINS",
                "https://app.example.com, http://localhost:*",
            ),
        ]);
        assert_eq!(config.jwt_ttl_seconds, 120);
        assert_eq!(config.request_timeout, std::time::Duration::from_secs(5));
        assert_eq!(config.idle_timeout, std::time::Duration::from_secs(7));
        assert_eq!(config.mcp_rate_per_second, 9);
        assert_eq!(config.mcp_burst_size, 20);
        assert_eq!(config.base_url, "https://example.com");
        assert!(!config.cookie_secure);
        assert_eq!(config.base_path, "/intervals");
        assert_eq!(config.allowed_hosts, "a.example, b.example");
        assert_eq!(
            config.allowed_origins,
            "https://app.example.com, http://localhost:*"
        );
    }

    #[test]
    fn build_mcp_rmcp_config_with_origins_enforces_security_and_body_cap() {
        let cfg = super::build_mcp_rmcp_config_with_origins("", "", 256 * 1024);
        assert!(cfg.json_response);
        assert_eq!(cfg.max_request_body_bytes, 256 * 1024);
        assert!(cfg.allowed_origins.is_empty());

        let cfg_with_origins = super::build_mcp_rmcp_config_with_origins(
            "api.example.com",
            "https://app.example.com, https://admin.example.com",
            512 * 1024,
        );
        assert!(cfg_with_origins.json_response);
        assert_eq!(cfg_with_origins.max_request_body_bytes, 512 * 1024);
        assert_eq!(
            cfg_with_origins.allowed_origins,
            vec![
                "https://app.example.com".to_string(),
                "https://admin.example.com".to_string(),
            ]
        );
    }

    #[test]
    fn http_config_invalid_values_fall_back_to_defaults() {
        let config = config_from(&[
            ("JWT_TTL_SECONDS", "not-a-number"),
            ("REQUEST_TIMEOUT_SECONDS", "-1"),
            ("MCP_RATE_LIMIT_PER_SECOND", "0"),
            ("MCP_RATE_LIMIT_BURST", "lots"),
            ("MCP_COOKIE_SECURE", "0"),
        ]);
        assert_eq!(config.jwt_ttl_seconds, 7_776_000);
        assert_eq!(config.request_timeout, std::time::Duration::from_secs(30));
        assert_eq!(config.mcp_rate_per_second, 5);
        assert_eq!(config.mcp_burst_size, 30);
        assert!(!config.cookie_secure);
    }

    // ── build_app tests ───────────────────────────────────────────────

    fn build_test_app(base_path: &str) -> axum::Router {
        let secret = b"test_secret_key_for_jwt_signing_12345678901234567890123456789012";
        let app_state = std::sync::Arc::new(auth::AppState {
            jwt_manager: std::sync::Arc::new(auth::JwtManager::new(secret, [0u8; 32])),
            jwt_ttl_seconds: 3600,
            base_url: "https://intervals.icu".to_string(),
            tokens: token_registry::TokenRegistry::in_memory(),
        });
        let handler = IntervalsMcpHandler::new_multi_tenant().expect("test handler");
        let config = config_from(&[("MCP_PUBLIC_BASE_PATH", base_path)]);
        build_app(handler, app_state, &config, 1024 * 1024)
    }

    async fn spawn_app(app: axum::Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        addr
    }

    fn no_redirect_client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn build_app_serves_health_and_redirects_root_to_ui() {
        let addr = spawn_app(build_test_app("")).await;
        let client = no_redirect_client();

        let resp = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(resp.status(), 303);
        assert_eq!(resp.headers().get("location").unwrap(), "/ui");

        let resp = client
            .get(format!("http://{addr}/does-not-exist"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn build_app_serves_operator_ui_pages() {
        let addr = spawn_app(build_test_app("")).await;

        let resp = reqwest::get(format!("http://{addr}/ui")).await.unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert!(body.contains("MCP Server Token"), "home page should render");

        let resp = reqwest::get(format!("http://{addr}/ui/static/css"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn build_app_mounts_routes_under_public_base_path() {
        let addr = spawn_app(build_test_app("/intervals")).await;
        let client = no_redirect_client();

        let resp = client
            .get(format!("http://{addr}/intervals/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // Root-level paths outside the prefix stay free for other services.
        let resp = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);

        let resp = client
            .get(format!("http://{addr}/intervals"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 303);
        assert_eq!(resp.headers().get("location").unwrap(), "/intervals/ui");
    }

    // ── bind/serve tests ──────────────────────────────────────────────

    #[tokio::test]
    async fn bind_listener_binds_requested_address() {
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let listener = bind_listener(addr, std::time::Duration::from_mins(1)).unwrap();
        let bound = listener.local_addr().unwrap();
        assert_eq!(
            bound.ip(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        );
        assert_ne!(bound.port(), 0);
    }

    #[tokio::test]
    async fn serve_with_shutdown_serves_until_shutdown_fires() {
        let app = axum::Router::new().route("/health", axum::routing::get(|| async { "ok" }));
        let listener = bind_listener(
            "127.0.0.1:0".parse().unwrap(),
            std::time::Duration::from_mins(1),
        )
        .unwrap();
        let addr = listener.local_addr().unwrap();

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_with_shutdown(listener, app, async move {
            let _ = shutdown_rx.await;
        }));

        // No connection pooling: an idle keep-alive connection must not be
        // able to keep the server alive past the shutdown signal.
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap();
        let resp = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        shutdown_tx.send(()).unwrap();
        server.await.unwrap().expect("server shuts down cleanly");
    }
}
