//! Outermost HTTP middleware: per-request correlation IDs and trusted-proxy
//! client IP resolution shared with inner auth and tool-call handlers.

/// Correlation identifier for a single HTTP request, assigned by HTTP
/// middleware and passed to inner handlers as a request extension so auth
/// and tool events can be joined per request.
#[derive(Clone, Debug)]
pub struct RequestId(pub String);

/// Keep only sane inbound correlation IDs (bounded length, visible ASCII);
/// anything else falls back to local generation instead of trusting clients.
fn normalize_inbound_request_id(value: Option<&str>) -> Option<&str> {
    let candidate = value?.trim();
    let usable = !candidate.is_empty()
        && candidate.len() <= 128
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    usable.then_some(candidate)
}

fn new_request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Client IP to report in logs and access records: the address behind a
/// reverse proxy when the direct TCP peer is a local relay (Docker bridge,
/// nginx, sidecar), otherwise the socket peer itself. Assigned by the
/// outermost HTTP middleware and shared with inner auth handlers.
#[derive(Clone, Debug)]
pub struct ClientIp(pub String);

/// Loopback/private/link-local peers can only be local relays, so their
/// forwarding headers are believable; a public direct peer must never be
/// allowed to claim a different origin.
fn is_trusted_proxy_peer(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback() || v4.is_private() || (o[0] == 169 && o[1] == 254)
        }
        std::net::IpAddr::V6(v6) => {
            // fc00::/7 unique-local range (`Ipv6Addr::is_private` is unstable).
            let unique_local = v6.segments()[0] & 0xfe00 == 0xfc00;
            v6.is_loopback() || unique_local || v6.is_unicast_link_local()
        }
    }
}

fn last_parseable_ip(headers: &axum::http::HeaderMap, name: &str) -> Option<std::net::IpAddr> {
    let mut candidate = None;
    for value in headers.get_all(name) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for token in value.split(',') {
            if let Ok(ip) = token.trim().parse::<std::net::IpAddr>() {
                candidate = Some(ip);
            }
        }
    }
    candidate
}

/// Resolve the real client IP. Forwarding headers are consulted only when
/// the direct TCP peer is a trusted local relay; then the right-most
/// `X-Forwarded-For` entry wins (it is the hop observed by the nearest
/// proxy, so a client cannot spoof it with a fabricated left-most hop),
/// with `X-Real-IP` as the fallback.
fn effective_client_ip(headers: &axum::http::HeaderMap, peer: std::net::SocketAddr) -> String {
    if !is_trusted_proxy_peer(peer.ip()) {
        return peer.to_string();
    }
    last_parseable_ip(headers, "x-forwarded-for")
        .or_else(|| last_parseable_ip(headers, "x-real-ip"))
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| peer.to_string())
}

/// Maximum visible characters logged from an inbound `User-Agent` header.
const MAX_USER_AGENT_LOG_CHARS: usize = 160;

/// Sanitize an inbound `User-Agent` header for structured access logs on 4xx/5xx responses.
fn sanitize_user_agent(headers: &axum::http::HeaderMap) -> String {
    let Some(raw) = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
    else {
        return "none".to_string();
    };
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return "none".to_string();
    }
    cleaned.chars().take(MAX_USER_AGENT_LOG_CHARS).collect()
}

/// Resolve the public request path for access logs, preserving any outer
/// `MCP_PUBLIC_BASE_PATH` prefix captured in Axum's [`axum::extract::OriginalUri`].
fn resolved_request_path(request: &axum::extract::Request) -> String {
    request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map(|orig| orig.0.path().to_string())
        .unwrap_or_else(|| request.uri().path().to_string())
}

/// Outermost HTTP middleware: assigns one `request_id` per request (adopting
/// a valid inbound `X-Request-ID` when present per correlation-ID practice),
/// exposes it to inner layers, echoes it on the response for client-side
/// debugging, records one per-request completion event (5xx `warn`, 4xx
/// `info`, otherwise `debug`; liveness/metrics probes stay silent), and
/// resolves the real client IP across trusted proxy hops for every log line.
pub async fn request_id_middleware(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let request_id = normalize_inbound_request_id(
        request
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok()),
    )
    .map(str::to_string)
    .unwrap_or_else(new_request_id);
    let method = request.method().clone();
    let path = resolved_request_path(&request);
    let user_agent = sanitize_user_agent(request.headers());
    let client_ip = match request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .cloned()
    {
        Some(axum::extract::ConnectInfo(peer)) => effective_client_ip(request.headers(), peer),
        None => "unknown".to_string(),
    };
    request
        .extensions_mut()
        .insert(RequestId(request_id.clone()));
    request.extensions_mut().insert(ClientIp(client_ip.clone()));

    let started = std::time::Instant::now();
    let mut response = next.run(request).await;
    if let Ok(value) = axum::http::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }

    let status = response.status();
    let liveness_probe = path.ends_with("/health") || path.ends_with("/metrics");
    if !liveness_probe {
        let latency_ms = started.elapsed().as_millis();
        if status.is_server_error() {
            tracing::warn!(
                request_id = %request_id,
                %method,
                %path,
                %client_ip,
                user_agent = %user_agent,
                status = status.as_u16(),
                latency_ms,
                "http request failed"
            );
        } else if status.is_client_error() {
            tracing::info!(
                request_id = %request_id,
                %method,
                %path,
                %client_ip,
                user_agent = %user_agent,
                status = status.as_u16(),
                latency_ms,
                "http request completed"
            );
        } else {
            tracing::debug!(
                request_id = %request_id,
                %method,
                %path,
                %client_ip,
                status = status.as_u16(),
                latency_ms,
                "http request completed"
            );
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbound_request_id_is_adopted_when_well_formed() {
        assert_eq!(
            normalize_inbound_request_id(Some("req-7F21_abc.9")),
            Some("req-7F21_abc.9")
        );
        assert_eq!(
            normalize_inbound_request_id(Some("  padded-id ")),
            Some("padded-id")
        );
    }

    #[test]
    fn inbound_request_id_is_rejected_when_unusable() {
        assert_eq!(normalize_inbound_request_id(None), None);
        assert_eq!(normalize_inbound_request_id(Some("")), None);
        assert_eq!(normalize_inbound_request_id(Some("   ")), None);
        assert_eq!(normalize_inbound_request_id(Some("bad id!")), None);
        assert_eq!(normalize_inbound_request_id(Some("\u{1f600}id")), None);
        let too_long = "a".repeat(129);
        assert_eq!(normalize_inbound_request_id(Some(&too_long)), None);
    }

    #[test]
    fn generated_request_ids_are_unique_and_well_formed() {
        let first = new_request_id();
        let second = new_request_id();
        assert_ne!(first, second);
        assert_eq!(first.len(), 32);
        assert!(normalize_inbound_request_id(Some(&first)).is_some());
    }

    #[test]
    fn proxied_client_ip_prefers_right_most_forwarded_entry() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            axum::http::HeaderValue::from_static("198.51.100.2, 203.0.113.7"),
        );
        let peer = std::net::SocketAddr::from(([172, 26, 0, 1], 49_796));
        assert_eq!(effective_client_ip(&headers, peer), "203.0.113.7");
    }

    #[test]
    fn proxied_client_ip_falls_back_to_real_ip_header() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-real-ip",
            axum::http::HeaderValue::from_static("203.0.113.9"),
        );
        let peer = std::net::SocketAddr::from(([127, 0, 0, 1], 8080));
        assert_eq!(effective_client_ip(&headers, peer), "203.0.113.9");
    }

    #[test]
    fn public_peer_ignores_forwarded_headers() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            axum::http::HeaderValue::from_static("203.0.113.7"),
        );
        let peer = std::net::SocketAddr::from(([8, 8, 8, 8], 1234));
        assert_eq!(effective_client_ip(&headers, peer), "8.8.8.8:1234");
    }

    #[test]
    fn unparseable_forwarded_values_are_skipped() {
        let peer = std::net::SocketAddr::from(([172, 26, 0, 1], 80));

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            axum::http::HeaderValue::from_static("unknown, 2001:db8::42"),
        );
        assert_eq!(effective_client_ip(&headers, peer), "2001:db8::42");

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            axum::http::HeaderValue::from_static("not-an-ip"),
        );
        assert_eq!(effective_client_ip(&headers, peer), "172.26.0.1:80");
    }

    #[test]
    fn only_local_relay_peers_are_trusted() {
        assert!(is_trusted_proxy_peer(std::net::IpAddr::from([
            127, 0, 0, 1
        ])));
        assert!(is_trusted_proxy_peer(std::net::IpAddr::from([
            172, 26, 0, 1
        ])));
        assert!(is_trusted_proxy_peer(std::net::IpAddr::from([
            192, 168, 1, 5
        ])));
        assert!(!is_trusted_proxy_peer(std::net::IpAddr::from([8, 8, 8, 8])));
    }

    #[test]
    fn sanitize_user_agent_handles_missing_control_chars_and_length_cap() {
        let empty = axum::http::HeaderMap::new();
        assert_eq!(sanitize_user_agent(&empty), "none");

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            axum::http::HeaderValue::from_static("  zeroclaw/0.9.1  reqwest/0.13  "),
        );
        assert_eq!(sanitize_user_agent(&headers), "zeroclaw/0.9.1 reqwest/0.13");

        let mut long_headers = axum::http::HeaderMap::new();
        let long_val = "x".repeat(220);
        long_headers.insert(
            axum::http::header::USER_AGENT,
            axum::http::HeaderValue::from_str(&long_val).unwrap(),
        );
        assert_eq!(
            sanitize_user_agent(&long_headers).len(),
            MAX_USER_AGENT_LOG_CHARS
        );
    }

    #[test]
    fn resolved_request_path_prefers_original_uri_under_nested_base_path() {
        let mut req = axum::http::Request::builder()
            .uri("/mcp")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(resolved_request_path(&req), "/mcp");

        req.extensions_mut()
            .insert(axum::extract::OriginalUri(axum::http::Uri::from_static(
                "/intervals/mcp",
            )));
        assert_eq!(resolved_request_path(&req), "/intervals/mcp");
    }
}
