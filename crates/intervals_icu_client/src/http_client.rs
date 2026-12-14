//! HTTP client implementation for the Intervals.icu API.
//!
//! This module provides a reqwest-based implementation of the [`IntervalsClient`](crate::IntervalsClient) trait.
//!
//! The implementation is split across several submodules grouped by API
//! surface: [`activities`], [`athlete`], [`events`], [`downloads`],
//! [`wellness`], [`curves`], [`gear`], [`sport`], and
//! [`weather_routes`]. The `mod.rs` here owns the [`ReqwestIntervalsClient`]
//! struct, transport plumbing (auth, circuit breaker, error mapping), and
//! cross-cutting helpers.
//!
//! The weather/route submodule methods are named with a `fetch_` prefix to
//! avoid a name collision with the trait-method dispatchers in the
//! `impl IntervalsClient for ReqwestIntervalsClient` block below.

pub(crate) mod activities;
pub(crate) mod athlete;
pub(crate) mod curves;
pub(crate) mod downloads;
pub(crate) mod events;
pub(crate) mod gear;
pub(crate) mod sport;
pub(crate) mod weather_routes;
pub(crate) mod wellness;

use crate::circuit_breaker::CircuitBreaker;
use crate::upstream_limiter::{UpstreamRateLimitConfig, UpstreamRateLimiter};
use crate::{
    ActivityMessage, AthleteProfile, BestEffortsOptions, IntervalsError, Result, TransportError,
    ValidationError,
};
use ::metrics::{counter, histogram};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use secrecy::{ExposeSecret, SecretString};
use std::path::PathBuf;
use std::sync::Arc;

// ADR-0003: single conversion site from the HTTP transport to the domain error.
// Every `reqwest::Error` produced in this module reaches `IntervalsError` via
// these two impls — the rest of the codebase never sees `reqwest::Error`.
// The chain is: reqwest::Error -> TransportError -> IntervalsError.
impl From<reqwest::Error> for TransportError {
    fn from(e: reqwest::Error) -> Self {
        TransportError {
            message: e.to_string(),
            is_timeout: e.is_timeout(),
            is_connect: e.is_connect(),
        }
    }
}

// Convenience: let `?` on a `Result<_, reqwest::Error>` auto-convert to
// `Result<_, IntervalsError>` inside this module. Outside `http_client.rs`
// callers must use `TransportError::from` explicitly so the transport detail
// doesn't leak back into the rest of the crate.
impl From<reqwest::Error> for IntervalsError {
    fn from(e: reqwest::Error) -> Self {
        Self::Transport(TransportError::from(e))
    }
}

/// Maximum number of characters to keep in error body snippets.
///
/// Truncation is codepoint-safe via `chars().take(N)`. A multi-byte UTF-8
/// character (e.g., `é`, emoji) is never split mid-byte. However, a grapheme
/// cluster (e.g., ZWJ-joined emoji like 👨‍👩‍👧‍👦) may be split, leaving a trailing
/// incomplete cluster. Acceptable for diagnostic-only error output.
const ERROR_BODY_MAX: usize = 256;
/// Maximum number of characters to keep when decoding an unexpected response body.
///
/// Codepoint-safe via `chars().take(N)`; grapheme clusters may be split
/// (see `ERROR_BODY_MAX` for rationale). Diagnostic-only.
pub(super) const DECODE_BODY_SNIPPET_MAX: usize = 512;
use tokio::io::AsyncWriteExt;

/// Reusable HTTP connection pool, circuit breaker, and upstream pacer, without credentials.
#[derive(Clone)]
pub struct IntervalsTransport {
    client: reqwest::Client,
    circuit_breaker: Arc<CircuitBreaker>,
    rate_limiter: Arc<UpstreamRateLimiter>,
}

impl IntervalsTransport {
    /// Whether the transport is shared or its circuit is still in cooldown.
    #[must_use]
    pub fn is_in_use(&self) -> bool {
        Arc::strong_count(&self.circuit_breaker) > 1
            || self.circuit_breaker.state() == crate::circuit_breaker::CircuitState::Open
    }

    /// Create an independent transport, circuit breaker, and default upstream rate limiter.
    ///
    /// # Errors
    /// Returns an error if the HTTP client cannot be built.
    pub fn new() -> Result<Self> {
        Self::with_rate_limit(UpstreamRateLimitConfig::default())
    }

    /// Create an independent transport with a custom [`UpstreamRateLimitConfig`].
    ///
    /// # Errors
    /// Returns an error if the HTTP client cannot be built.
    pub fn with_rate_limit(rate_limit: UpstreamRateLimitConfig) -> Result<Self> {
        let client = reqwest::Client::builder().build().map_err(|e| {
            IntervalsError::Config(crate::ConfigError::Other(format!(
                "failed to build HTTP client: {e}"
            )))
        })?;
        Ok(Self {
            client,
            circuit_breaker: Arc::new(CircuitBreaker::default()),
            rate_limiter: Arc::new(UpstreamRateLimiter::new(rate_limit)),
        })
    }
}

/// Client for the Intervals.icu API using reqwest.
#[derive(Clone)]
pub struct ReqwestIntervalsClient {
    base_url: String,
    athlete_id: String,
    api_key: SecretString,
    client: reqwest::Client,
    circuit_breaker: Arc<CircuitBreaker>,
    rate_limiter: Arc<UpstreamRateLimiter>,
}

impl std::fmt::Debug for ReqwestIntervalsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReqwestIntervalsClient")
            .field("base_url", &self.base_url)
            .field("athlete_id", &self.athlete_id)
            .field("circuit_breaker", &self.circuit_breaker)
            .finish_non_exhaustive()
    }
}

impl ReqwestIntervalsClient {
    /// Create a new client instance.
    ///
    /// # Arguments
    /// * `base_url` - The base URL of the Intervals.icu API (e.g., `<https://intervals.icu>`)
    /// * `athlete_id` - The athlete ID for authentication
    /// * `api_key` - The API key for authentication
    pub fn new(
        base_url: &str,
        athlete_id: impl Into<String>,
        api_key: SecretString,
    ) -> Result<Self> {
        Ok(Self::with_transport(
            base_url,
            athlete_id,
            api_key,
            &IntervalsTransport::new()?,
        ))
    }

    /// Bind fresh credentials to an existing transport.
    ///
    /// All clients bound to the same transport share a circuit breaker. Callers
    /// must isolate transports for upstreams or tenants that must fail independently.
    #[must_use]
    pub fn with_transport(
        base_url: &str,
        athlete_id: impl Into<String>,
        api_key: SecretString,
        transport: &IntervalsTransport,
    ) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            athlete_id: athlete_id.into(),
            api_key,
            client: transport.client.clone(),
            circuit_breaker: transport.circuit_breaker.clone(),
            rate_limiter: transport.rate_limiter.clone(),
        }
    }

    /// Build an API URL from path segments.
    ///
    /// # Arguments
    /// * `segments` - Path segments (e.g., `&["athlete", athlete_id, "events"]`)
    ///
    /// # Returns
    /// Full URL like `https://intervals.icu/api/v1/athlete/i123/events`
    fn api_url(&self, segments: &[&str]) -> String {
        let mut url = format!("{}/api/v1", self.base_url);
        for segment in segments {
            url.push('/');
            url.push_str(segment);
        }
        url
    }

    /// Build an authenticated request with the given HTTP method.
    ///
    /// Replaces the previous `get_request`/`post_request`/`put_request`/`delete_request`
    /// quartet — all four were identical except for the verb, and callers had to know
    /// which `reqwest::Method` to pick. Single entry point reduces duplication and
    /// makes future auth changes (e.g. switching from Basic to Bearer) one-line.
    /// Build an authenticated request using this client's transport.
    pub fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, url)
            .basic_auth("API_KEY", Some(self.api_key.expose_secret()))
    }

    /// HTTP method, method string, and path of a request builder, for diagnostics and retry gating.
    /// `try_clone` fails only for non-cloneable (streaming) bodies, which
    /// this client never sends.
    fn request_method_and_path(
        request: &reqwest::RequestBuilder,
    ) -> (Option<reqwest::Method>, String, String) {
        request
            .try_clone()
            .and_then(|builder| builder.build().ok())
            .map(|built| {
                let m = built.method().clone();
                let m_str = m.as_str().to_string();
                let path = built.url().path().to_string();
                (Some(m), m_str, path)
            })
            .unwrap_or_else(|| (None, "unknown".to_string(), "unknown".to_string()))
    }

    #[cfg(test)]
    fn request_method_path(request: &reqwest::RequestBuilder) -> (String, String) {
        let (_, method, path) = Self::request_method_and_path(request);
        (method, path)
    }

    /// Log one upstream failure event. 5xx, auth, transport, circuit-open
    /// and 429 failures are `warn` (operator-visible upstream/pressure
    /// signals); 4xx and not-found responses are `debug` (they follow from
    /// caller input)
    fn log_upstream_error(
        &self,
        method: &str,
        path: &str,
        latency_ms: Option<u128>,
        status: Option<u16>,
        err: &IntervalsError,
    ) {
        let error_kind = Self::upstream_error_type(err);
        if matches!(error_kind, "not_found" | "4xx" | "other") && status != Some(429) {
            tracing::debug!(
                athlete_id = %self.athlete_id,
                %method,
                %path,
                latency_ms,
                status = ?status,
                error_kind,
                error = %err,
                "upstream request failed"
            );
        } else {
            tracing::warn!(
                athlete_id = %self.athlete_id,
                %method,
                %path,
                latency_ms,
                status = ?status,
                error_kind,
                error = %err,
                "upstream request failed"
            );
        }
    }

    /// Execute a request and return the raw response.
    ///
    /// Handles per-athlete rate shaping, `429` cooldown/retry for safe reads,
    /// circuit breaker, timing, metrics, and transport errors.
    /// The caller is responsible for interpreting the response body.
    ///
    /// # Errors
    /// Returns a transport error or an error when the circuit is open.
    pub async fn execute_raw(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        self.execute_raw_with_method(request)
            .await
            .map(|(resp, _)| resp)
    }

    /// Execute a request and return both the raw response and the resolved HTTP method name.
    pub(crate) async fn execute_raw_with_method(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<(reqwest::Response, String)> {
        let (http_method, method, path) = Self::request_method_and_path(&request);
        let mut current = request;
        let mut attempt = 0u32;

        loop {
            let Some(permit) = self.circuit_breaker.acquire() else {
                tracing::warn!(
                    athlete_id = %self.athlete_id,
                    %method,
                    %path,
                    error_kind = "circuit_open",
                    "upstream request rejected"
                );
                return Err(IntervalsError::Api(crate::error::ApiError::new(
                    503,
                    "circuit breaker open — upstream is unavailable",
                    "",
                )));
            };

            let limiter_permit = self.rate_limiter.acquire().await;
            let retry_clone = http_method
                .as_ref()
                .filter(|m| self.rate_limiter.should_retry_429(m, attempt))
                .and_then(|_| current.try_clone());

            let start = std::time::Instant::now();
            let resp = current.send().await;
            let duration = start.elapsed().as_secs_f64();
            let latency_ms = start.elapsed().as_millis();

            let resp = match resp {
                Ok(r) => {
                    permit.complete(!r.status().is_server_error());
                    r
                }
                Err(e) => {
                    drop(limiter_permit);
                    permit.complete(false);
                    histogram!("intervals_icu_client_upstream_request_duration_seconds")
                        .record(duration);
                    let err = IntervalsError::Transport(e.into());
                    Self::record_upstream_error(&err);
                    self.log_upstream_error(&method, &path, Some(latency_ms), None, &err);
                    return Err(err);
                }
            };

            drop(limiter_permit);

            let status = resp.status().as_u16();

            histogram!("intervals_icu_client_upstream_request_duration_seconds").record(duration);
            counter!(
                "intervals_icu_client_upstream_requests_total",
                "status" => status.to_string()
            )
            .increment(1);

            if status == 429 {
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok());
                let delay = self
                    .rate_limiter
                    .record_rate_limit(retry_after, attempt)
                    .await;
                if let Some(next_request) = retry_clone {
                    tracing::debug!(
                        athlete_id = %self.athlete_id,
                        %method,
                        %path,
                        attempt = attempt + 1,
                        delay_ms = delay.as_millis() as u64,
                        "upstream rate-limited (429); backing off before retry"
                    );
                    tokio::time::sleep(delay).await;
                    current = next_request;
                    attempt += 1;
                    continue;
                }
            }

            // Status interpretation stays with the callers: fallback probes
            // (e.g. best-efforts parameter retries) legitimately observe 4xx
            // responses without treating them as failures.
            return Ok((resp, method));
        }
    }

    /// Execute a request and expect a JSON response.
    async fn execute_json<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T> {
        let (resp, method) = self.execute_raw_with_method(request).await?;
        self.handle_response_with_method(resp, &method)
            .await
            .inspect_err(|e| {
                // Status failures were already recorded in error_from_response_with_method;
                // this arm only fires for 2xx bodies that fail to decode.
                if matches!(
                    e,
                    IntervalsError::JsonDecode(_) | IntervalsError::Decode { .. }
                ) {
                    Self::record_upstream_error(e);
                    tracing::warn!(
                        athlete_id = %self.athlete_id,
                        %method,
                        error_kind = "decode",
                        error = %e,
                        "upstream response decode failed"
                    );
                }
            })
    }

    /// Execute a request and expect a text response.
    async fn execute_text(&self, request: reqwest::RequestBuilder) -> Result<String> {
        let (resp, method) = self.execute_raw_with_method(request).await?;
        if !resp.status().is_success() {
            return Err(self.error_from_response_with_method(resp, &method).await);
        }
        Ok(resp.text().await?)
    }

    /// Execute a request with no expected response body.
    async fn execute_empty(&self, request: reqwest::RequestBuilder) -> Result<()> {
        let (resp, method) = self.execute_raw_with_method(request).await?;
        if !resp.status().is_success() {
            return Err(self.error_from_response_with_method(resp, &method).await);
        }
        Ok(())
    }

    /// Record an upstream error metric based on error type.
    fn record_upstream_error(err: &IntervalsError) {
        let error_type = Self::upstream_error_type(err);
        counter!(
            "intervals_icu_client_upstream_errors_total",
            "error_type" => error_type
        )
        .increment(1);
    }

    fn upstream_error_type(err: &IntervalsError) -> &'static str {
        match err {
            IntervalsError::Transport(_) if err.is_timeout() => "timeout",
            IntervalsError::Transport(_) if err.is_connect() => "network",
            IntervalsError::Transport(_) => "network",
            IntervalsError::Auth(_) => "auth",
            IntervalsError::NotFound(_) => "not_found",
            IntervalsError::Api(api) if api.status == 429 => "rate_limited",
            IntervalsError::Api(api) if api.status >= 500 => "5xx",
            IntervalsError::Api(api) if api.status >= 400 => "4xx",
            _ => "other",
        }
    }

    /// Handle a response, converting status codes to appropriate errors.
    async fn handle_response_with_method<T: serde::de::DeserializeOwned>(
        &self,
        resp: reqwest::Response,
        method: &str,
    ) -> Result<T> {
        let status = resp.status();
        if !status.is_success() {
            return Err(self.error_from_response_with_method(resp, method).await);
        }
        Ok(resp.json::<T>().await?)
    }

    /// Extract error information from a failed response.
    ///
    /// This is the single choke point for non-success responses (every
    /// caller funnels here), so the upstream failure metric and log event
    /// are recorded exactly once, here.
    pub(crate) async fn error_from_response_with_method(
        &self,
        resp: reqwest::Response,
        method: &str,
    ) -> IntervalsError {
        let status = resp.status().as_u16();
        let path = resp.url().path().to_string();
        let body = resp.text().await.unwrap_or_default();
        let err = Self::error_from_response_parts(status, &body);
        Self::record_upstream_error(&err);
        self.log_upstream_error(method, &path, None, Some(status), &err);
        err
    }

    fn error_from_response_parts(status: u16, body: &str) -> IntervalsError {
        let body_snippet = Self::truncate_error_body(body);
        IntervalsError::from_status(status, body_snippet)
    }

    fn truncate_error_body(body: &str) -> String {
        body.chars().take(ERROR_BODY_MAX).collect()
    }

    /// Download a file from a URL, optionally saving to disk.
    async fn download_file(
        &self,
        url: String,
        output_path: Option<PathBuf>,
    ) -> Result<Option<String>> {
        let (resp, method) = self
            .execute_raw_with_method(self.request(reqwest::Method::GET, &url))
            .await?;
        if !resp.status().is_success() {
            return Err(self.error_from_response_with_method(resp, &method).await);
        }

        if let Some(path) = output_path {
            let mut stream = resp.bytes_stream();
            let mut file = tokio::fs::File::create(&path).await?;
            while let Some(chunk) = stream.next().await {
                let bytes = chunk
                    .map_err(TransportError::from)
                    .map_err(IntervalsError::from)?;
                file.write_all(&bytes).await?;
            }
            file.sync_all().await?;
            return Ok(None);
        }

        let bytes = resp.bytes().await?;
        Ok(Some(STANDARD.encode(&bytes)))
    }
}

impl ReqwestIntervalsClient {
    /// Map case-insensitive sport names to their canonical API form.
    #[must_use]
    pub fn normalize_sport(s: &str) -> String {
        const SPORTS: &[&str] = &[
            "Ride",
            "Run",
            "Swim",
            "WeightTraining",
            "Hike",
            "Walk",
            "AlpineSki",
            "BackcountrySki",
            "Badminton",
            "Canoeing",
            "Crossfit",
            "EBikeRide",
            "EMountainBikeRide",
            "Elliptical",
            "Golf",
            "GravelRide",
            "TrackRide",
            "Handcycle",
            "HighIntensityIntervalTraining",
            "Hockey",
            "IceSkate",
            "InlineSkate",
            "Kayaking",
            "Kitesurf",
            "MountainBikeRide",
            "NordicSki",
            "OpenWaterSwim",
            "Padel",
            "Pilates",
            "Pickleball",
            "Racquetball",
            "Rugby",
            "RockClimbing",
            "RollerSki",
            "Rowing",
            "Sail",
            "Skateboard",
            "Snowboard",
            "Snowshoe",
            "Soccer",
            "Squash",
            "StairStepper",
            "StandUpPaddling",
            "Surfing",
            "TableTennis",
            "Tennis",
            "TrailRun",
            "Transition",
            "Velomobile",
            "VirtualRide",
            "VirtualRow",
            "VirtualRun",
            "VirtualSki",
            "WaterSport",
            "Wheelchair",
            "Windsurf",
            "Workout",
            "Yoga",
            "Other",
        ];
        let lowered = s.to_lowercase();
        for &c in SPORTS {
            if c.to_lowercase() == lowered {
                return c.to_string();
            }
        }
        // Fallback: capitalize first character
        if s.is_empty() {
            return s.to_string();
        }
        let mut chrs = s.chars();
        let first = chrs
            .next()
            .unwrap_or('X')
            .to_uppercase()
            .collect::<String>();
        format!("{}{}", first, chrs.as_str())
    }

    /// Normalize `start_date_local` for events: preserve time when provided;
    /// if only date is given, set time to 00:00:00.
    fn normalize_event_start(s: &str) -> Option<String> {
        crate::utils::normalize_event_start(s)
    }

    /// Fetch activity curves of a given type (power, hr, pace) for a sport.
    async fn get_curves(
        &self,
        days_back: Option<i32>,
        sport: &str,
        curve_type: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/api/v1/athlete/{}/activity-{}-curves",
            self.base_url, self.athlete_id, curve_type
        );
        let today = chrono::Utc::now().date_naive();
        let oldest = if let Some(days) = days_back {
            today - chrono::Duration::days(i64::from(days))
        } else {
            today - chrono::Duration::days(90)
        };

        let pairs = crate::utils::QueryBuilder::new()
            .add("ext", "")
            .add("oldest", oldest.to_string())
            .add("newest", today.to_string())
            .add("type", sport)
            .build_owned();
        let qp: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.execute_json(self.request(reqwest::Method::GET, &url).query(&qp))
            .await
    }

    fn normalize_event_update_fields(fields: &serde_json::Value) -> Result<serde_json::Value> {
        let Some(mut object) = fields.as_object().cloned() else {
            return Ok(fields.clone());
        };

        if let Some(start_date_local) = object
            .get("start_date_local")
            .and_then(serde_json::Value::as_str)
        {
            let normalized = Self::normalize_event_start(start_date_local).ok_or_else(|| {
                IntervalsError::Validation(ValidationError::InvalidFormat {
                    field: "start_date_local".to_string(),
                    value: format!("invalid start_date_local: {start_date_local}"),
                })
            })?;
            object.insert(
                "start_date_local".to_string(),
                serde_json::Value::String(normalized),
            );
        }

        Ok(serde_json::Value::Object(object))
    }
}

// ============================================================================
// Athlete profile implementation lives in [`http_client::athlete`].
// Dispatchers below keep the trait surface intact.
// ============================================================================

#[async_trait::async_trait]
impl crate::IntervalsClient for ReqwestIntervalsClient {
    async fn get_athlete_profile(&self) -> Result<AthleteProfile> {
        self.fetch_athlete_profile().await
    }

    // Weather and routes — real implementations live in
    // [`http_client::weather_routes`]. Dispatchers below keep the trait
    // surface intact without duplicating the URL/query logic.

    async fn get_weather_config(&self) -> Result<serde_json::Value> {
        self.fetch_weather_config().await
    }

    async fn update_weather_config(&self, config: &serde_json::Value) -> Result<serde_json::Value> {
        self.fetch_update_weather_config(config).await
    }

    async fn list_routes(&self) -> Result<serde_json::Value> {
        self.fetch_list_routes().await
    }

    async fn get_route(&self, route_id: i64, include_path: bool) -> Result<serde_json::Value> {
        self.fetch_route(route_id, include_path).await
    }

    async fn update_route(
        &self,
        route_id: i64,
        route: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_update_route(route_id, route).await
    }

    async fn get_route_similarity(
        &self,
        route_id: i64,
        other_id: i64,
    ) -> Result<serde_json::Value> {
        self.fetch_route_similarity(route_id, other_id).await
    }

    async fn get_recent_activities(
        &self,
        limit: Option<u32>,
        days_back: Option<i32>,
    ) -> Result<Vec<crate::ActivitySummary>> {
        self.fetch_recent_activities(limit, days_back).await
    }

    async fn get_activity_details(&self, activity_id: &str) -> Result<serde_json::Value> {
        self.fetch_activity_details(activity_id).await
    }

    async fn get_submax_test_analysis(&self, activity_id: &str) -> Result<serde_json::Value> {
        crate::utils::validate_single_activity_id(activity_id)?;
        let url = self.api_url(&["activity", activity_id, "sft-analysis"]);
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    async fn get_activity_candidates(
        &self,
        date: chrono::NaiveDate,
    ) -> Result<Vec<crate::ActivityCandidate>> {
        let url = self.api_url(&["athlete", &self.athlete_id, "activities"]);
        self.execute_json(
            self.request(reqwest::Method::GET, &url)
                .query(&crate::utils::activity_day_bounds(date)),
        )
        .await
    }

    async fn get_athlete_activity(
        &self,
        activity_id: &str,
    ) -> Result<Option<crate::ActivitySummary>> {
        self.fetch_athlete_activity(activity_id).await
    }

    async fn get_event_details(&self, event_id: &str) -> Result<serde_json::Value> {
        self.fetch_event_details(event_id).await
    }

    async fn get_events_on(&self, date: chrono::NaiveDate) -> Result<Vec<crate::Event>> {
        self.fetch_events_on(date).await
    }

    async fn get_activity_messages(&self, activity_id: &str) -> Result<Vec<ActivityMessage>> {
        self.fetch_activity_messages(activity_id).await
    }

    async fn send_activity_message(
        &self,
        activity_id: &str,
        content: &str,
    ) -> Result<serde_json::Value> {
        self.fetch_send_activity_message(activity_id, content).await
    }

    async fn get_activity_streams(
        &self,
        activity_id: &str,
        streams: Option<Vec<String>>,
    ) -> Result<serde_json::Value> {
        self.fetch_activity_streams(activity_id, streams).await
    }

    async fn get_activity_intervals(&self, activity_id: &str) -> Result<serde_json::Value> {
        self.fetch_activity_intervals(activity_id).await
    }

    async fn get_best_efforts(
        &self,
        activity_id: &str,
        options: Option<BestEffortsOptions>,
    ) -> Result<serde_json::Value> {
        self.fetch_best_efforts(activity_id, options).await
    }

    async fn search_activities(
        &self,
        query: &str,
        limit: Option<u32>,
    ) -> Result<Vec<crate::ActivitySummary>> {
        self.fetch_search_activities(query, limit).await
    }

    async fn search_activities_full(
        &self,
        query: &str,
        limit: Option<u32>,
    ) -> Result<serde_json::Value> {
        self.fetch_search_activities_full(query, limit).await
    }

    async fn get_activities_csv(&self) -> Result<String> {
        self.fetch_activities_csv().await
    }

    async fn update_activity(
        &self,
        activity_id: &str,
        fields: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_update_activity(activity_id, fields).await
    }

    async fn delete_activity(&self, activity_id: &str) -> Result<()> {
        self.fetch_delete_activity(activity_id).await
    }

    async fn get_activities_around(
        &self,
        activity_id: &str,
        limit: Option<u32>,
        route_id: Option<i64>,
    ) -> Result<serde_json::Value> {
        self.fetch_activities_around(activity_id, limit, route_id)
            .await
    }

    async fn download_activity_file(
        &self,
        activity_id: &str,
        output_path: Option<std::path::PathBuf>,
    ) -> Result<Option<String>> {
        self.fetch_download_activity_file(activity_id, output_path)
            .await
    }

    async fn download_activity_file_with_progress(
        &self,
        activity_id: &str,
        output_path: Option<std::path::PathBuf>,
        progress_tx: tokio::sync::mpsc::Sender<crate::DownloadProgress>,
        cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Option<String>> {
        self.fetch_download_activity_file_with_progress(
            activity_id,
            output_path,
            progress_tx,
            cancel_rx,
        )
        .await
    }

    async fn download_fit_file(
        &self,
        activity_id: &str,
        output_path: Option<std::path::PathBuf>,
    ) -> Result<Option<String>> {
        self.fetch_download_fit_file(activity_id, output_path).await
    }

    async fn download_gpx_file(
        &self,
        activity_id: &str,
        output_path: Option<std::path::PathBuf>,
    ) -> Result<Option<String>> {
        self.fetch_download_gpx_file(activity_id, output_path).await
    }

    async fn get_gap_histogram(&self, activity_id: &str) -> Result<serde_json::Value> {
        self.fetch_gap_histogram(activity_id).await
    }

    async fn search_intervals(
        &self,
        min_secs: u32,
        max_secs: u32,
        min_intensity: u32,
        max_intensity: u32,
        interval_type: Option<String>,
        min_reps: Option<u32>,
        max_reps: Option<u32>,
        limit: Option<u32>,
    ) -> Result<serde_json::Value> {
        self.fetch_search_intervals(activities::IntervalSearchFilters {
            min_secs,
            max_secs,
            min_intensity,
            max_intensity,
            interval_type,
            min_reps,
            max_reps,
            limit,
        })
        .await
    }

    async fn get_power_histogram(&self, activity_id: &str) -> Result<serde_json::Value> {
        self.fetch_power_histogram(activity_id).await
    }

    async fn get_hr_histogram(&self, activity_id: &str) -> Result<serde_json::Value> {
        self.fetch_hr_histogram(activity_id).await
    }

    async fn get_pace_histogram(&self, activity_id: &str) -> Result<serde_json::Value> {
        self.fetch_pace_histogram(activity_id).await
    }

    async fn create_event(&self, event: crate::Event) -> Result<crate::Event> {
        self.fetch_create_event(event).await
    }

    async fn get_event(&self, event_id: &str) -> Result<crate::Event> {
        self.fetch_event(event_id).await
    }

    async fn delete_event(&self, event_id: &str) -> Result<()> {
        self.fetch_delete_event(event_id).await
    }

    async fn get_events(
        &self,
        days_back: Option<i32>,
        limit: Option<u32>,
    ) -> Result<Vec<crate::Event>> {
        self.fetch_events(days_back, limit).await
    }

    async fn bulk_create_events(&self, events: Vec<crate::Event>) -> Result<Vec<crate::Event>> {
        self.fetch_bulk_create_events(events).await
    }

    async fn get_upcoming_workouts(
        &self,
        days_ahead: Option<u32>,
        limit: Option<u32>,
        category: Option<String>,
    ) -> Result<serde_json::Value> {
        self.fetch_upcoming_workouts(days_ahead, limit, category)
            .await
    }

    async fn update_event(
        &self,
        event_id: &str,
        fields: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_update_event(event_id, fields).await
    }

    async fn bulk_delete_events(&self, event_ids: Vec<String>) -> Result<()> {
        self.fetch_bulk_delete_events(event_ids).await
    }

    async fn duplicate_event(
        &self,
        event_id: &str,
        num_copies: Option<u32>,
        weeks_between: Option<u32>,
    ) -> Result<Vec<crate::Event>> {
        self.fetch_duplicate_event(event_id, num_copies, weeks_between)
            .await
    }

    async fn get_fitness_summary(&self) -> Result<serde_json::Value> {
        let url = format!(
            "{}/api/v1/athlete/{}/athlete-summary.json",
            self.base_url, self.athlete_id
        );
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    async fn get_power_curves(
        &self,
        days_back: Option<i32>,
        sport: &str,
    ) -> Result<serde_json::Value> {
        self.fetch_power_curves(days_back, sport).await
    }

    async fn get_hr_curves(
        &self,
        days_back: Option<i32>,
        sport: &str,
    ) -> Result<serde_json::Value> {
        self.fetch_hr_curves(days_back, sport).await
    }

    async fn get_pace_curves(
        &self,
        days_back: Option<i32>,
        sport: &str,
    ) -> Result<serde_json::Value> {
        self.fetch_pace_curves(days_back, sport).await
    }

    async fn get_gear_list(&self) -> Result<serde_json::Value> {
        self.fetch_gear_list().await
    }

    async fn create_gear(&self, gear: &serde_json::Value) -> Result<serde_json::Value> {
        self.fetch_create_gear(gear).await
    }

    async fn update_gear(
        &self,
        gear_id: &str,
        fields: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_update_gear(gear_id, fields).await
    }

    async fn delete_gear(&self, gear_id: &str) -> Result<()> {
        self.fetch_delete_gear(gear_id).await
    }

    async fn create_gear_reminder(
        &self,
        gear_id: &str,
        reminder: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_create_gear_reminder(gear_id, reminder).await
    }

    async fn update_gear_reminder(
        &self,
        gear_id: &str,
        reminder_id: &str,
        reset: bool,
        snooze_days: u32,
        fields: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_update_gear_reminder(gear_id, reminder_id, reset, snooze_days, fields)
            .await
    }

    async fn get_wellness(&self, days_back: Option<i32>) -> Result<serde_json::Value> {
        self.fetch_wellness(days_back).await
    }

    async fn get_wellness_for_date(&self, date: &str) -> Result<serde_json::Value> {
        self.fetch_wellness_for_date(date).await
    }

    async fn update_wellness(
        &self,
        date: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_update_wellness(date, payload).await
    }

    async fn update_wellness_bulk(&self, entries: &[serde_json::Value]) -> Result<()> {
        self.fetch_update_wellness_bulk(entries).await
    }

    async fn get_workout_library(&self) -> Result<Vec<crate::domains::workout::WorkoutItem>> {
        self.fetch_workout_library().await
    }

    async fn get_training_plan_assignment(&self) -> Result<serde_json::Value> {
        let url = self.api_url(&["athlete", &self.athlete_id, "training-plan"]);
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    async fn get_workouts_in_folder(
        &self,
        folder_id: &str,
    ) -> Result<Vec<crate::domains::workout::WorkoutItem>> {
        // Legacy callers may use this method as an unscoped library read.
        // The MCP only uses the explicitly scoped numeric listing below.
        match crate::utils::parse_workout_folder_id(folder_id) {
            Ok(id) => Ok(self.get_folder_workout_listing(id).await?.workouts),
            Err(_) => self.fetch_workout_library().await,
        }
    }

    async fn get_scoped_folder_workouts(
        &self,
        folder_id: i32,
    ) -> Result<Vec<crate::domains::workout::WorkoutItem>> {
        self.fetch_workouts_in_folder(folder_id).await
    }

    async fn get_legacy_folder_workout_listing(
        &self,
        folder_id: i32,
    ) -> Result<crate::domains::workout::FolderWorkoutListing> {
        self.fetch_legacy_folder_workouts(folder_id).await
    }

    async fn create_folder(
        &self,
        folder: &serde_json::Value,
    ) -> Result<crate::domains::workout::Folder> {
        self.fetch_create_folder(folder).await
    }

    async fn update_folder(
        &self,
        folder_id: &str,
        fields: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_update_folder(folder_id, fields).await
    }

    async fn delete_folder(&self, folder_id: &str) -> Result<()> {
        self.fetch_delete_folder(folder_id).await
    }

    async fn get_sport_settings(&self) -> Result<crate::domains::workout::SportSettings> {
        self.fetch_sport_settings().await
    }

    async fn update_sport_settings(
        &self,
        sport_type: &str,
        recalc_hr_zones: bool,
        fields: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_update_sport_settings(sport_type, recalc_hr_zones, fields)
            .await
    }

    async fn apply_sport_settings(&self, sport_type: &str) -> Result<serde_json::Value> {
        self.fetch_apply_sport_settings(sport_type).await
    }

    async fn supports_sport_settings_apply(&self) -> Result<bool> {
        let url = self.api_url(&["docs"]);
        let spec: serde_json::Value = self
            .execute_json(self.request(reqwest::Method::GET, &url))
            .await?;
        Ok(
            spec["paths"]["/api/v1/athlete/{athleteId}/sport-settings/{id}/apply"]["put"]["operationId"]
                == "applyToActivities",
        )
    }

    async fn create_sport_settings(
        &self,
        settings: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.fetch_create_sport_settings(settings).await
    }

    async fn delete_sport_settings(&self, sport_type: &str) -> Result<()> {
        self.fetch_delete_sport_settings(sport_type).await
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        IntervalsClient, IntervalsError, ValidationError, http_client::ReqwestIntervalsClient,
    };
    use serde_json::json;

    #[test]
    fn request_method_path_extracts_verb_and_path() {
        let client = ReqwestIntervalsClient::new(
            "https://example.com",
            "i1",
            secrecy::SecretString::new("k".to_string().into()),
        )
        .expect("client builds");
        let request = client.request(
            reqwest::Method::GET,
            &client.api_url(&["athlete", "i1", "activities"]),
        );
        let (method, path) = ReqwestIntervalsClient::request_method_path(&request);
        assert_eq!(method, "GET");
        assert_eq!(path, "/api/v1/athlete/i1/activities");
    }

    #[test]
    fn normalize_sport_capitalizes_correctly() {
        assert_eq!(ReqwestIntervalsClient::normalize_sport("run"), "Run");
        assert_eq!(ReqwestIntervalsClient::normalize_sport("RIDE"), "Ride");
        assert_eq!(
            ReqwestIntervalsClient::normalize_sport("MountainBikeRide"),
            "MountainBikeRide"
        );
    }

    #[test]
    fn normalize_event_update_fields_expands_date_only() {
        let normalized = ReqwestIntervalsClient::normalize_event_update_fields(&json!({
            "start_date_local": "2026-03-16",
            "name": "Tempo Run"
        }))
        .expect("date-only update fields should normalize");

        assert_eq!(
            normalized
                .get("start_date_local")
                .and_then(serde_json::Value::as_str),
            Some("2026-03-16T00:00:00")
        );
        assert_eq!(
            normalized.get("name").and_then(serde_json::Value::as_str),
            Some("Tempo Run")
        );
    }

    #[test]
    fn normalize_event_update_fields_rejects_invalid_date() {
        let err = ReqwestIntervalsClient::normalize_event_update_fields(&json!({
            "start_date_local": "not-a-date",
            "name": "Tempo Run"
        }))
        .expect_err("invalid date should be rejected");

        std::assert_matches!(
            err,
            IntervalsError::Validation(ValidationError::InvalidFormat { field, value })
                if field == "start_date_local" && value.contains("not-a-date")
        );
    }

    #[test]
    fn resolve_sport_settings_id_from_flat_array_matches_type() {
        let settings = crate::domains::workout::SportSettings {
            sports: vec![crate::domains::workout::SportSetting {
                id: Some(1783043),
                types: Some(vec!["Run".into(), "VirtualRun".into(), "TrailRun".into()]),
                ..Default::default()
            }],
            age: None,
            weight: None,
        };

        let resolved =
            ReqwestIntervalsClient::resolve_sport_settings_id_from_settings(&settings, "run")
                .expect("sport type should resolve from settings");

        assert_eq!(resolved, "1783043");
    }

    #[test]
    fn resolve_sport_settings_id_from_nested_sports_matches_name() {
        let settings = crate::domains::workout::SportSettings {
            sports: vec![crate::domains::workout::SportSetting {
                id: Some(-7),
                name: Some("MountainBikeRide".into()),
                ..Default::default()
            }],
            age: None,
            weight: None,
        };

        let resolved = ReqwestIntervalsClient::resolve_sport_settings_id_from_settings(
            &settings,
            "mountainbikeride",
        )
        .expect("sport name should resolve from settings");

        assert_eq!(resolved, "-7");
    }

    #[test]
    fn resolve_sport_settings_id_from_single_object_matches_name() {
        let settings = crate::domains::workout::SportSettings {
            sports: vec![crate::domains::workout::SportSetting {
                id: Some(42),
                name: Some("Swim".into()),
                ..Default::default()
            }],
            age: None,
            weight: None,
        };

        let resolved =
            ReqwestIntervalsClient::resolve_sport_settings_id_from_settings(&settings, "swim")
                .expect("single sport settings object should resolve by name");

        assert_eq!(resolved, "42");
    }

    #[test]
    fn resolve_sport_settings_id_from_settings_rejects_unknown_sport() {
        let settings = crate::domains::workout::SportSettings {
            sports: vec![crate::domains::workout::SportSetting {
                id: Some(1783043),
                types: Some(vec!["Run".into(), "VirtualRun".into(), "TrailRun".into()]),
                ..Default::default()
            }],
            age: None,
            weight: None,
        };

        let err =
            ReqwestIntervalsClient::resolve_sport_settings_id_from_settings(&settings, "PogoStick")
                .expect_err("unknown sport should fail resolution");

        std::assert_matches!(
            err,
            IntervalsError::Validation(ValidationError::InvalidFormat { field, value })
                if field == "sport_type" && value.contains("PogoStick")
        );
    }

    #[test]
    fn error_from_response_parts_maps_not_found() {
        let err = ReqwestIntervalsClient::error_from_response_parts(404, "missing activity");

        std::assert_matches!(err, IntervalsError::NotFound(body) if body == "missing activity");
    }

    #[test]
    fn error_from_response_parts_maps_auth() {
        let err = ReqwestIntervalsClient::error_from_response_parts(403, "forbidden");

        std::assert_matches!(err, IntervalsError::Auth(body) if body == "forbidden");
    }

    #[test]
    fn error_from_response_parts_maps_validation() {
        let err = ReqwestIntervalsClient::error_from_response_parts(422, "bad payload");

        std::assert_matches!(
            err,
            IntervalsError::Validation(ValidationError::InvalidFormat { field, value })
                if field == "request" && value == "bad payload"
        );
    }

    #[test]
    fn error_from_response_parts_truncates_long_body() {
        let long_body = "é".repeat(300);
        let err = ReqwestIntervalsClient::error_from_response_parts(500, &long_body);

        match err {
            IntervalsError::Api(api) => {
                assert_eq!(api.status, 500);
                assert_eq!(api.message.chars().count(), super::ERROR_BODY_MAX);
                assert_eq!(api.raw_body.chars().count(), super::ERROR_BODY_MAX);
                assert_eq!(api.message, "é".repeat(super::ERROR_BODY_MAX));
                assert_eq!(api.raw_body, "é".repeat(super::ERROR_BODY_MAX));
            }
            other => panic!("expected API error, got {other:?}"),
        }
    }

    #[test]
    fn upstream_error_type_classifies_auth() {
        let err = IntervalsError::Auth("forbidden".to_string());

        assert_eq!(ReqwestIntervalsClient::upstream_error_type(&err), "auth");
    }

    #[test]
    fn upstream_error_type_classifies_not_found() {
        let err = IntervalsError::NotFound("missing".to_string());

        assert_eq!(
            ReqwestIntervalsClient::upstream_error_type(&err),
            "not_found"
        );
    }

    #[test]
    fn upstream_error_type_classifies_5xx_4xx_and_429_api_errors() {
        let server_err = IntervalsError::from_status(500, "boom");
        let client_err = IntervalsError::from_status(400, "bad input");
        let rate_limit_err = IntervalsError::from_status(429, "slow down");

        assert_eq!(
            ReqwestIntervalsClient::upstream_error_type(&server_err),
            "5xx"
        );
        assert_eq!(
            ReqwestIntervalsClient::upstream_error_type(&client_err),
            "4xx"
        );
        assert_eq!(
            ReqwestIntervalsClient::upstream_error_type(&rate_limit_err),
            "rate_limited"
        );
    }

    #[test]
    fn upstream_error_type_classifies_validation_as_other() {
        let err = IntervalsError::Validation(ValidationError::InvalidFormat {
            field: "request".to_string(),
            value: "bad payload".to_string(),
        });

        assert_eq!(ReqwestIntervalsClient::upstream_error_type(&err), "other");
    }

    #[test]
    fn extract_available_streams_reads_stream_object_keys() {
        let payload = json!({
            "streams": {
                "watts": [100, 120],
                "distance": [10.0, 20.0]
            }
        });

        let mut streams = super::activities::extract_available_streams(&payload);
        streams.sort();

        assert_eq!(streams, vec!["distance".to_string(), "watts".to_string()]);
    }

    #[test]
    fn extract_available_streams_reads_stream_array_name_or_type() {
        let payload = json!({
            "streams": [
                {"name": "watts"},
                {"type": "distance"}
            ]
        });

        let mut streams = super::activities::extract_available_streams(&payload);
        streams.sort();

        assert_eq!(streams, vec!["distance".to_string(), "watts".to_string()]);
    }

    #[test]
    fn extract_available_streams_reads_top_level_array_variants() {
        let payload = json!([
            {"name": "watts"},
            {"type": "distance"},
            {"name": ""},
            {"other": "ignored"}
        ]);

        let mut streams = super::activities::extract_available_streams(&payload);
        streams.sort();

        assert_eq!(streams, vec!["distance".to_string(), "watts".to_string()]);
    }

    #[test]
    fn extract_available_streams_reads_top_level_object_arrays() {
        let payload = json!({
            "watts": [100, 120],
            "distance": [1.0, 2.0],
            "meta": {"ignored": true}
        });

        let mut streams = super::activities::extract_available_streams(&payload);
        streams.sort();

        assert_eq!(streams, vec!["distance".to_string(), "watts".to_string()]);
    }

    #[test]
    fn annotate_best_efforts_payload_adds_missing_stream() {
        let payload = json!({"best_efforts": [{"duration": 60, "power": 300}]});

        let annotated = super::activities::annotate_best_efforts_payload(payload, Some("power"));

        assert_eq!(
            annotated.get("stream").and_then(serde_json::Value::as_str),
            Some("power")
        );
    }

    #[test]
    fn annotate_best_efforts_payload_preserves_existing_stream() {
        let payload = json!({
            "stream": "distance",
            "best_efforts": [{"distance": 1000, "power": 300}]
        });

        let annotated = super::activities::annotate_best_efforts_payload(payload, Some("power"));

        assert_eq!(
            annotated.get("stream").and_then(serde_json::Value::as_str),
            Some("distance")
        );
    }

    #[tokio::test]
    async fn half_open_allows_one_probe_and_recovers_after_cancellation() {
        use super::{CircuitBreaker, IntervalsTransport, ReqwestIntervalsClient};
        use std::{sync::Arc, time::Duration};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            assert!(first.read(&mut buf).await.unwrap() > 0);
            started_tx.send(()).unwrap();
            let (mut second, _) = listener.accept().await.unwrap();
            assert!(second.read(&mut buf).await.unwrap() > 0);
            second
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            let _ = release_rx.await;
        });
        let transport = IntervalsTransport {
            client: reqwest::Client::new(),
            circuit_breaker: Arc::new(CircuitBreaker::new(1, Duration::ZERO)),
            rate_limiter: Arc::new(super::UpstreamRateLimiter::new(
                super::UpstreamRateLimitConfig::disabled(),
            )),
        };
        transport.circuit_breaker.record_failure();
        let client = ReqwestIntervalsClient::with_transport(
            &base,
            "i1",
            secrecy::SecretString::new("key".into()),
            &transport,
        );
        let probe_client = client.clone();
        let probe = tokio::spawn(async move {
            probe_client
                .execute_raw(probe_client.request(reqwest::Method::GET, &format!("{base}/probe")))
                .await
        });
        started_rx.await.unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            client.execute_raw(client.request(reqwest::Method::GET, "http://127.0.0.1:1/parallel")),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            error.to_string().contains("circuit breaker open"),
            "{error}"
        );
        probe.abort();
        let _ = probe.await;
        let url = format!("{}/retry", client.base_url);
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.execute_raw(client.request(reqwest::Method::GET, &url)),
        )
        .await
        .unwrap();
        assert!(
            result.is_ok(),
            "cancelled probe must release the slot: {result:?}"
        );
        let _ = release_tx.send(());
        server.abort();
    }

    #[tokio::test]
    async fn stale_success_does_not_close_circuit_opened_by_concurrent_failure() {
        use super::{CircuitBreaker, IntervalsTransport, ReqwestIntervalsClient};
        use std::{sync::Arc, time::Duration};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            assert!(first.read(&mut buf).await.unwrap() > 0);
            started_tx.send(()).unwrap();
            let (mut second, _) = listener.accept().await.unwrap();
            assert!(second.read(&mut buf).await.unwrap() > 0);
            second
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            release_rx.await.unwrap();
            first
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let transport = IntervalsTransport {
            client: reqwest::Client::new(),
            circuit_breaker: Arc::new(CircuitBreaker::new(1, Duration::from_mins(1))),
            rate_limiter: Arc::new(super::UpstreamRateLimiter::new(
                super::UpstreamRateLimitConfig::disabled(),
            )),
        };
        let client = ReqwestIntervalsClient::with_transport(
            &base,
            "i1",
            secrecy::SecretString::new("key".into()),
            &transport,
        );
        let old_client = client.clone();
        let old_url = format!("{base}/old");
        let old = tokio::spawn(async move {
            old_client
                .execute_raw(old_client.request(reqwest::Method::GET, &old_url))
                .await
        });
        started_rx.await.unwrap();
        assert_eq!(
            client
                .execute_raw(client.request(reqwest::Method::GET, &format!("{base}/fail")))
                .await
                .unwrap()
                .status(),
            503
        );
        release_tx.send(()).unwrap();
        assert!(old.await.unwrap().is_ok());
        let error = client
            .execute_raw(client.request(reqwest::Method::GET, &format!("{base}/blocked")))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("circuit breaker open"),
            "{error}"
        );
        server.await.unwrap();
    }

    #[test]
    fn expired_idle_breaker_can_be_evicted_but_shared_transport_cannot() {
        use super::{CircuitBreaker, IntervalsTransport};
        use std::sync::Arc;

        let transport = IntervalsTransport {
            client: reqwest::Client::new(),
            circuit_breaker: Arc::new(CircuitBreaker::new(1, std::time::Duration::from_millis(10))),
            rate_limiter: Arc::new(super::UpstreamRateLimiter::new(
                super::UpstreamRateLimitConfig::disabled(),
            )),
        };
        transport.circuit_breaker.record_failure();
        assert!(
            transport.is_in_use(),
            "open circuit must remain protected during cooldown"
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
        let active = super::ReqwestIntervalsClient::with_transport(
            "http://example.test",
            "i1",
            secrecy::SecretString::new("key".into()),
            &transport,
        );
        assert!(
            transport.is_in_use(),
            "active client must not be evicted after cooldown"
        );
        drop(active);
        assert!(
            !transport.is_in_use(),
            "expired idle circuit must become evictable"
        );
    }

    #[tokio::test]
    async fn circuit_breaker_open_returns_synthetic_503() {
        use crate::circuit_breaker::CircuitBreaker;
        use std::sync::Arc;
        use std::time::Duration;

        let cb = Arc::new(CircuitBreaker::new(1, Duration::from_mins(1)));
        cb.record_failure();
        assert!(!cb.allow_request());

        let inner: reqwest::Client = reqwest::Client::builder().build().unwrap();
        let client = super::ReqwestIntervalsClient {
            base_url: "http://localhost".into(),
            athlete_id: "999".into(),
            api_key: secrecy::SecretString::new("test-key".to_string().into_boxed_str()),
            client: inner,
            circuit_breaker: cb,
            rate_limiter: Arc::new(super::UpstreamRateLimiter::new(
                super::UpstreamRateLimitConfig::disabled(),
            )),
        };

        let request = client.client.get("http://localhost/events");
        let result = client.execute_raw(request).await;
        match result {
            Err(IntervalsError::Api(api_err)) => {
                assert_eq!(api_err.status, 503);
            }
            other => panic!("expected 503 Api error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn get_best_efforts_rejects_missing_stream() {
        use crate::BestEffortsOptions;
        use crate::circuit_breaker::CircuitBreaker;
        use std::sync::Arc;

        let inner: reqwest::Client = reqwest::Client::builder().build().unwrap();
        let client = super::ReqwestIntervalsClient {
            base_url: "http://localhost".into(),
            athlete_id: "999".into(),
            api_key: secrecy::SecretString::new("test-key".to_string().into_boxed_str()),
            client: inner,
            circuit_breaker: Arc::new(CircuitBreaker::default()),
            rate_limiter: Arc::new(super::UpstreamRateLimiter::new(
                super::UpstreamRateLimitConfig::disabled(),
            )),
        };

        // Missing stream should fail before any HTTP request.
        let opts = BestEffortsOptions {
            stream: None,
            duration: Some(120),
            distance: None,
            count: None,
            min_value: None,
            exclude_intervals: None,
            start_index: None,
            end_index: None,
        };
        let result = client.get_best_efforts("act_1", Some(opts)).await;
        match result {
            Err(IntervalsError::Validation(ValidationError::InvalidFormat { field, .. })) => {
                assert_eq!(field, "stream");
            }
            other => panic!("expected Validation error for stream, got: {other:?}"),
        }

        // Missing duration AND distance should fail before any HTTP request.
        let opts = BestEffortsOptions {
            stream: Some("watts".to_string()),
            duration: None,
            distance: None,
            count: None,
            min_value: None,
            exclude_intervals: None,
            start_index: None,
            end_index: None,
        };
        let result = client.get_best_efforts("act_1", Some(opts)).await;
        match result {
            Err(IntervalsError::Validation(ValidationError::InvalidFormat { field, .. })) => {
                assert_eq!(field, "duration/distance");
            }
            other => panic!("expected Validation error for duration/distance, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn bulk_delete_events_rejects_invalid_id() {
        use crate::circuit_breaker::CircuitBreaker;
        use std::sync::Arc;

        let inner: reqwest::Client = reqwest::Client::builder().build().unwrap();
        let client = super::ReqwestIntervalsClient {
            base_url: "http://localhost".into(),
            athlete_id: "999".into(),
            api_key: secrecy::SecretString::new("test-key".to_string().into_boxed_str()),
            client: inner,
            circuit_breaker: Arc::new(CircuitBreaker::default()),
            rate_limiter: Arc::new(super::UpstreamRateLimiter::new(
                super::UpstreamRateLimitConfig::disabled(),
            )),
        };

        // Non-numeric ID should fail during parsing before any HTTP request.
        let result = client.bulk_delete_events(vec!["abc".to_string()]).await;
        match result {
            Err(IntervalsError::Validation(ValidationError::InvalidFormat { field, .. })) => {
                assert_eq!(field, "event_id");
            }
            other => panic!("expected Validation error for event_id, got: {other:?}"),
        }
    }
}
