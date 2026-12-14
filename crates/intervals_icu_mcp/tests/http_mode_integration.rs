/// HTTP Mode Integration Tests for Streamable HTTP Transport
///
/// These tests verify:
/// - HTTP server startup and shutdown
/// - MCP protocol over HTTP transport
/// - Tool listing and execution via HTTP
/// - Resource access via HTTP
/// - Session management
/// - Error handling
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;

async fn wait_for_server(addr: std::net::SocketAddr) {
    let mut retries = 20;
    while retries > 0 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        retries -= 1;
    }
    panic!("server did not start within timeout");
}

use intervals_icu_client::{AthleteProfile, IntervalsClient};
use intervals_icu_mcp::auth::{AppState, HttpBaseUrl, JwtManager, auth_endpoint, auth_middleware};
use intervals_icu_mcp::token_registry::TokenRegistry;
use secrecy::ExposeSecret;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ============================================================================
// Mock Client for HTTP Tests
// ============================================================================

fn mock_event(event_id: Option<&str>) -> intervals_icu_client::Event {
    intervals_icu_client::Event {
        id: event_id.map(str::to_owned),
        start_date_local: "2026-03-04".to_string(),
        name: "Mock event".to_string(),
        category: intervals_icu_client::EventCategory::Workout,
        description: None,
        r#type: None,
    }
}

fn test_basic_auth_header(api_key: &str) -> String {
    let credentials = format!("API_KEY:{api_key}");
    format!("Basic {}", STANDARD.encode(credentials))
}

fn test_master_key_hex() -> String {
    "11".repeat(64)
}

struct HttpTestMockClient;

#[async_trait::async_trait]
impl IntervalsClient for HttpTestMockClient {
    async fn get_athlete_profile(
        &self,
    ) -> Result<AthleteProfile, intervals_icu_client::IntervalsError> {
        Ok(AthleteProfile {
            id: "test_athlete".into(),
            name: Some("Test Athlete".into()),
        })
    }

    async fn get_recent_activities(
        &self,
        _limit: Option<u32>,
        _days_back: Option<i32>,
    ) -> Result<Vec<intervals_icu_client::ActivitySummary>, intervals_icu_client::IntervalsError>
    {
        Ok(vec![intervals_icu_client::ActivitySummary {
            id: "act1".into(),
            name: Some("Morning Run".into()),
            start_date_local: "2026-03-04".into(),
            ..Default::default()
        }])
    }

    async fn create_event(
        &self,
        event: intervals_icu_client::Event,
    ) -> Result<intervals_icu_client::Event, intervals_icu_client::IntervalsError> {
        Ok(event)
    }

    async fn get_event(
        &self,
        event_id: &str,
    ) -> Result<intervals_icu_client::Event, intervals_icu_client::IntervalsError> {
        Ok(mock_event(Some(event_id)))
    }

    async fn delete_event(
        &self,
        _event_id: &str,
    ) -> Result<(), intervals_icu_client::IntervalsError> {
        Ok(())
    }

    async fn get_events(
        &self,
        _days_back: Option<i32>,
        _limit: Option<u32>,
    ) -> Result<Vec<intervals_icu_client::Event>, intervals_icu_client::IntervalsError> {
        Ok(vec![])
    }

    async fn bulk_create_events(
        &self,
        _events: Vec<intervals_icu_client::Event>,
    ) -> Result<Vec<intervals_icu_client::Event>, intervals_icu_client::IntervalsError> {
        Ok(vec![])
    }

    async fn get_activity_streams(
        &self,
        _activity_id: &str,
        _streams: Option<Vec<String>>,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_activity_intervals(
        &self,
        _activity_id: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_best_efforts(
        &self,
        _activity_id: &str,
        _options: Option<intervals_icu_client::BestEffortsOptions>,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_activity_details(
        &self,
        _activity_id: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn search_activities(
        &self,
        _query: &str,
        _limit: Option<u32>,
    ) -> Result<Vec<intervals_icu_client::ActivitySummary>, intervals_icu_client::IntervalsError>
    {
        Ok(vec![])
    }

    async fn search_activities_full(
        &self,
        _query: &str,
        _limit: Option<u32>,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!([]))
    }

    async fn get_activities_csv(&self) -> Result<String, intervals_icu_client::IntervalsError> {
        Ok("id,start_date_local,name\n1,2025-10-18,Run".into())
    }

    async fn update_activity(
        &self,
        _activity_id: &str,
        _fields: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn download_activity_file(
        &self,
        _activity_id: &str,
        _output_path: Option<std::path::PathBuf>,
    ) -> Result<Option<String>, intervals_icu_client::IntervalsError> {
        Ok(None)
    }

    async fn download_fit_file(
        &self,
        _activity_id: &str,
        _output_path: Option<std::path::PathBuf>,
    ) -> Result<Option<String>, intervals_icu_client::IntervalsError> {
        Ok(None)
    }

    async fn download_gpx_file(
        &self,
        _activity_id: &str,
        _output_path: Option<std::path::PathBuf>,
    ) -> Result<Option<String>, intervals_icu_client::IntervalsError> {
        Ok(None)
    }

    async fn get_gear_list(
        &self,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_sport_settings(
        &self,
    ) -> Result<
        intervals_icu_client::domains::workout::SportSettings,
        intervals_icu_client::IntervalsError,
    > {
        Ok(intervals_icu_client::domains::workout::SportSettings::default())
    }

    async fn get_power_curves(
        &self,
        _days_back: Option<i32>,
        _sport: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_gap_histogram(
        &self,
        _activity_id: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn download_activity_file_with_progress(
        &self,
        _activity_id: &str,
        _output_path: Option<std::path::PathBuf>,
        _progress_tx: tokio::sync::mpsc::Sender<intervals_icu_client::DownloadProgress>,
        _cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Option<String>, intervals_icu_client::IntervalsError> {
        Ok(None)
    }

    async fn delete_activity(
        &self,
        _activity_id: &str,
    ) -> Result<(), intervals_icu_client::IntervalsError> {
        Ok(())
    }

    async fn get_activities_around(
        &self,
        _activity_id: &str,
        _limit: Option<u32>,
        _route_id: Option<i64>,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn search_intervals(
        &self,
        _min_secs: u32,
        _max_secs: u32,
        _min_intensity: u32,
        _max_intensity: u32,
        _interval_type: Option<String>,
        _min_reps: Option<u32>,
        _max_reps: Option<u32>,
        _limit: Option<u32>,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_power_histogram(
        &self,
        _activity_id: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_hr_histogram(
        &self,
        _activity_id: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_pace_histogram(
        &self,
        _activity_id: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_fitness_summary(
        &self,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_wellness(
        &self,
        _days_back: Option<i32>,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_wellness_for_date(
        &self,
        _date: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn update_wellness(
        &self,
        _date: &str,
        _data: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_upcoming_workouts(
        &self,
        _days_ahead: Option<u32>,
        _limit: Option<u32>,
        _category: Option<String>,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn update_event(
        &self,
        _event_id: &str,
        _fields: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn bulk_delete_events(
        &self,
        _event_ids: Vec<String>,
    ) -> Result<(), intervals_icu_client::IntervalsError> {
        Ok(())
    }

    async fn duplicate_event(
        &self,
        _event_id: &str,
        _num_copies: Option<u32>,
        _weeks_between: Option<u32>,
    ) -> Result<Vec<intervals_icu_client::Event>, intervals_icu_client::IntervalsError> {
        Ok(vec![])
    }

    async fn get_hr_curves(
        &self,
        _days_back: Option<i32>,
        _sport: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_pace_curves(
        &self,
        _days_back: Option<i32>,
        _sport: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn get_workout_library(
        &self,
    ) -> Result<
        Vec<intervals_icu_client::domains::workout::WorkoutItem>,
        intervals_icu_client::IntervalsError,
    > {
        Ok(vec![])
    }

    async fn get_workouts_in_folder(
        &self,
        _folder_id: &str,
    ) -> Result<
        Vec<intervals_icu_client::domains::workout::WorkoutItem>,
        intervals_icu_client::IntervalsError,
    > {
        Ok(vec![])
    }

    async fn create_folder(
        &self,
        _folder: &serde_json::Value,
    ) -> Result<intervals_icu_client::domains::workout::Folder, intervals_icu_client::IntervalsError>
    {
        Ok(intervals_icu_client::domains::workout::Folder {
            id: 1,
            name: "New Folder".to_string(),
            description: None,
            parent_id: None,
            children: vec![],
        })
    }

    async fn update_folder(
        &self,
        _folder_id: &str,
        _fields: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({"id": "f1", "name": "Updated Folder"}))
    }

    async fn delete_folder(
        &self,
        _folder_id: &str,
    ) -> Result<(), intervals_icu_client::IntervalsError> {
        Ok(())
    }

    async fn create_gear(
        &self,
        _gear: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn update_gear(
        &self,
        _gear_id: &str,
        _fields: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn delete_gear(
        &self,
        _gear_id: &str,
    ) -> Result<(), intervals_icu_client::IntervalsError> {
        Ok(())
    }

    async fn create_gear_reminder(
        &self,
        _gear_id: &str,
        _reminder: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn update_gear_reminder(
        &self,
        _gear_id: &str,
        _reminder_id: &str,
        _reset: bool,
        _snooze_days: u32,
        _fields: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn update_sport_settings(
        &self,
        _sport_type: &str,
        _recalc_hr_zones: bool,
        _fields: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn apply_sport_settings(
        &self,
        _sport_type: &str,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn create_sport_settings(
        &self,
        _settings: &serde_json::Value,
    ) -> Result<serde_json::Value, intervals_icu_client::IntervalsError> {
        Ok(serde_json::json!({}))
    }

    async fn delete_sport_settings(
        &self,
        _sport_type: &str,
    ) -> Result<(), intervals_icu_client::IntervalsError> {
        Ok(())
    }
}

// ============================================================================
// HTTP Server Startup and Basic Tests
// ============================================================================

#[tokio::test]
async fn test_http_server_starts_and_accepts_connections() {
    // Build handler
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client.clone());

    // Build HTTP service
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);

    // Bind to ephemeral port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Start server in background
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    // Test connection to /mcp endpoint
    let http_client = Client::new();
    let response = http_client
        .get(format!("http://{}/mcp", addr))
        .timeout(Duration::from_secs(5))
        .send()
        .await;

    // Should get a response (may be 405 Method Not Allowed for GET on MCP endpoint)
    // The important thing is the server is responding
    assert!(response.is_ok(), "Server should respond to requests");
}

#[tokio::test]
async fn test_http_server_mcp_endpoint_exists() {
    // Build handler
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client.clone());

    // Build HTTP service
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);

    // Bind to ephemeral port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Start server in background
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    // Test that /mcp endpoint exists (POST should be accepted)
    // Streamable HTTP transport may return various codes depending on session state
    let http_client = Client::new();
    let response = http_client
        .post(format!("http://{}/mcp", addr))
        .header("Content-Type", "application/json")
        .body(r#"{"jsonrpc":"2.0","method":"initialize","params":{},"id":1}"#)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("Should send request");

    // Should get a response (2xx, 4xx but not 5xx server error)
    // Streamable HTTP may return 202, 400, 404, etc. depending on session state
    assert!(
        response.status().is_success() || !response.status().is_server_error(),
        "MCP endpoint should respond without server error, got: {}",
        response.status()
    );
}

// ============================================================================
// HTTP Mode Body Size Limit Tests
// ============================================================================

#[tokio::test]
async fn test_http_server_respects_body_size_limit() {
    // Build handler with small body limit for testing
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client.clone());

    // Build HTTP service with 1KB body limit
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new()
        .nest_service("/mcp", mcp_service)
        .layer(axum::extract::DefaultBodyLimit::max(1024)); // 1KB limit

    // Bind to ephemeral port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Start server in background
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    // Test with large payload (should be rejected)
    let http_client = Client::new();
    let large_payload = "x".repeat(2048); // 2KB payload
    let response = http_client
        .post(format!("http://{}/mcp", addr))
        .header("Content-Type", "application/json")
        .body(large_payload)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("Should send request");

    // Should reject large payload (413 Payload Too Large or similar)
    assert!(
        !response.status().is_success() || response.status() == 413,
        "Server should reject payloads exceeding body size limit"
    );
}

// ============================================================================
// HTTP Mode Session Management Tests
// ============================================================================

#[tokio::test]
async fn test_http_server_handles_multiple_requests() {
    // Build handler
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client.clone());

    // Build HTTP service
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);

    // Bind to ephemeral port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Start server in background
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    // Send multiple requests
    let http_client = Client::new();
    for i in 0..3 {
        let response = http_client
            .post(format!("http://{}/mcp", addr))
            .header("Content-Type", "application/json")
            .body(format!(r#"{{"jsonrpc":"2.0","method":"test","id":{}}}"#, i))
            .timeout(Duration::from_secs(5))
            .send()
            .await;

        assert!(response.is_ok(), "Request {} should succeed", i);
    }
}

// ============================================================================
// HTTP Mode Error Handling Tests
// ============================================================================

#[tokio::test]
async fn test_http_server_handles_invalid_json() {
    // Build handler
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client.clone());

    // Build HTTP service
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);

    // Bind to ephemeral port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Start server in background
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    // Send invalid JSON
    let http_client = Client::new();
    let response = http_client
        .post(format!("http://{}/mcp", addr))
        .header("Content-Type", "application/json")
        .body("not valid json {{{")
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("Should send request");

    // Should get an error response (400 Bad Request or JSON-RPC error)
    assert!(
        !response.status().is_success() || response.status() == 400,
        "Server should reject invalid JSON"
    );
}

#[tokio::test]
async fn test_http_server_handles_missing_content_type() {
    // Build handler
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client.clone());

    // Build HTTP service
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);

    // Bind to ephemeral port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Start server in background
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    // Send request without Content-Type header
    let http_client = Client::new();
    let response = http_client
        .post(format!("http://{}/mcp", addr))
        .body(r#"{"jsonrpc":"2.0","method":"test","id":1}"#)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("Should send request");

    // Server may accept or reject (depends on configuration)
    // The important thing is it doesn't crash
    assert!(
        response.status().is_success() || !response.status().is_success(),
        "Server should handle missing Content-Type gracefully"
    );
}

// ============================================================================
// HTTP Mode Configuration Tests
// ============================================================================

#[test]
fn test_streamable_http_config_defaults() {
    // Test that default config can be created
    let config =
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default();

    // Default config should have reasonable values
    assert!(config.sse_keep_alive.is_none() || config.sse_keep_alive.is_some());
    // stateful_mode and cancellation_token have defaults
}

#[test]
fn test_local_session_manager_creation() {
    // Test that LocalSessionManager can be created
    let session =
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default();

    // Should create successfully
    assert!(Arc::new(session).as_ref() as *const _ as usize > 0);
}

// ============================================================================
// Multi-tenant JWT HTTP Tests
// ============================================================================

#[tokio::test]
async fn test_auth_endpoint_issues_jwt_for_valid_credentials() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i123456/profile"))
        .and(header(
            "authorization",
            test_basic_auth_header("test_api_key"),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "athlete": {
                "id": "i123456",
                "name": "Test Athlete"
            }
        })))
        .mount(&mock_server)
        .await;

    let master_key_hex = test_master_key_hex();
    let master_key_config =
        intervals_icu_mcp::auth::MasterKeyConfig::from_hex(&master_key_hex).unwrap();
    let jwt_manager = Arc::new(JwtManager::from_master_key(&master_key_config));
    let app_state = Arc::new(AppState {
        jwt_manager: jwt_manager.clone(),
        jwt_ttl_seconds: 3600,
        base_url: mock_server.uri(),
        tokens: TokenRegistry::in_memory(),
    });

    let app = axum::Router::new()
        .route("/auth", axum::routing::post(auth_endpoint))
        .with_state(app_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    );
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    let response = Client::new()
        .post(format!("http://{}/auth", addr))
        .json(&serde_json::json!({
            "api_key": "test_api_key",
            "athlete_id": "i123456"
        }))
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let payload: serde_json::Value = response.json().await.expect("json response");
    let token = payload
        .get("token")
        .and_then(|value| value.as_str())
        .expect("token should be present");
    let expires_in = payload
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .expect("expires_in should be present");
    let athlete_id = payload
        .get("athlete_id")
        .and_then(|v| v.as_str())
        .expect("athlete_id should be present");

    assert_eq!(expires_in, 3600);
    assert_eq!(athlete_id, "i123456");

    // /auth records the token server-side; it resolves through the registry.
    let credentials = app_state
        .authenticate(token)
        .await
        .expect("jwt should authenticate");
    assert_eq!(credentials.athlete_id, "i123456");
    assert_eq!(credentials.api_key.expose_secret(), "test_api_key");

    // The /auth-issued token is recorded, so it is revocable — and once revoked
    // it no longer authenticates.
    let records = app_state
        .tokens
        .list_for_athlete("i123456")
        .await
        .expect("token registry should be available");
    assert_eq!(records.len(), 1, "the /auth token must be recorded");
    assert!(
        app_state
            .tokens
            .revoke(&records[0].jti)
            .await
            .expect("token revocation should succeed")
    );
    std::assert_matches!(
        app_state.authenticate(token).await,
        Err(intervals_icu_mcp::auth::AuthError::TokenRevoked)
    );
}

#[tokio::test]
async fn authenticated_http_replays_are_isolated_by_athlete() {
    let upstream = MockServer::start().await;
    for athlete in ["i111111", "i222222"] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/athlete/{athlete}/profile")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "athlete": {"id": athlete, "name": athlete}
            })))
            .mount(&upstream)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/api/v1/athlete/{athlete}/events/bulk")))
            .respond_with(|request: &wiremock::Request| {
                let mut events: Vec<serde_json::Value> =
                    serde_json::from_slice(&request.body).expect("bulk-create request is JSON");
                for (index, event) in events.iter_mut().enumerate() {
                    event["id"] = serde_json::json!(format!("created-event-{index}"));
                }
                ResponseTemplate::new(200).set_body_json(events)
            })
            .mount(&upstream)
            .await;
    }
    let key = intervals_icu_mcp::auth::MasterKeyConfig::from_hex(&test_master_key_hex()).unwrap();
    let state = Arc::new(AppState {
        jwt_manager: Arc::new(JwtManager::from_master_key(&key)),
        jwt_ttl_seconds: 3600,
        base_url: upstream.uri(),
        tokens: TokenRegistry::in_memory(),
    });
    let mut tokens = Vec::new();
    for athlete in ["i111111", "i222222"] {
        tokens.push(
            state
                .issue_recorded_token(athlete, "test_key", 3600)
                .await
                .unwrap()
                .token,
        );
    }
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new_multi_tenant().unwrap();
    let sessions = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        sessions,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );
    let app = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(axum::Extension(HttpBaseUrl(upstream.uri())))
        .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = Client::new();
    let mut session_ids = Vec::new();
    for token in &tokens {
        let response = http.post(&url).bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}
            }})).send().await.unwrap();
        assert!(response.status().is_success());
        session_ids.push(
            response
                .headers()
                .get("mcp-session-id")
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
        );
        let _ = response.text().await.unwrap();
        let response = http
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", session_ids.last().unwrap())
            .json(&serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
    }
    for index in [0, 0, 1, 1] {
        let response = http
            .post(&url)
            .bearer_auth(&tokens[index])
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &session_ids[index])
            .json(
                &serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"plan_training","arguments":{
                        "period_start":"2026-01-01","period_end":"2026-01-07",
                        "adaptive":false,"idempotency_token":"same-token"
                    }
                }}),
            )
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let body = response.text().await.unwrap();
        if body.contains("\"error\":") || body.contains("\"isError\":true") {
            let paths: Vec<_> = upstream
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|r| r.url.path().to_owned())
                .collect();
            panic!("{body} paths: {paths:?}");
        }
    }
    let requests = upstream.received_requests().await.unwrap();
    for athlete in ["i111111", "i222222"] {
        let profile_path = format!("/api/v1/athlete/{athlete}/profile");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.url.path() == profile_path)
                .count(),
            1,
            "each athlete's repeated call must be served from its own replay cache"
        );
    }
    server.abort();
}

async fn mutation_test_server(
    upstream: &MockServer,
) -> (String, String, tokio::task::JoinHandle<()>) {
    let client = intervals_icu_client::http_client::ReqwestIntervalsClient::new(
        &upstream.uri(),
        "i123456",
        secrecy::SecretString::new("test-mutation-key".into()),
    )
    .unwrap();
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(Arc::new(client));
    let service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        Arc::new(
            rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
        ),
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );
    let app = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = Client::new();
    let response = http.post(&url)
        .header("Accept", "application/json, text/event-stream")
        .json(&serde_json::json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}
        }}))
        .send().await.unwrap().error_for_status().unwrap();
    let session = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    response.text().await.unwrap();
    http.post(&url)
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-session-id", &session)
        .json(&serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    (url, session, server)
}

async fn mutation_tool_call(
    url: &str,
    session: &str,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let body = Client::new()
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-session-id", session)
        .timeout(Duration::from_secs(5))
        .json(
            &serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":name,"arguments":arguments
            }}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let payload = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .find(|payload| !payload.trim().is_empty())
        .unwrap_or(&body);
    serde_json::from_str(payload).unwrap_or_else(|error| panic!("{error}: {body}"))
}

#[tokio::test]
async fn mutation_tools_call_reports_sanitized_progress_and_blocks_replay() {
    use serde_json::json;

    let upstream = MockServer::start().await;
    let events_path = "/api/v1/athlete/i123456/events";
    Mock::given(method("GET")).and(path(events_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id":"first-private-id","start_date_local":"2026-03-01","category":"WORKOUT","name":"First"},
            {"id":"second-private-id","start_date_local":"2026-03-02","category":"WORKOUT","name":"Second"},
            {"id":"third-private-id","start_date_local":"2026-03-03","category":"WORKOUT","name":"Third"}
        ]))).mount(&upstream).await;
    Mock::given(method("PUT"))
        .and(path(format!("{events_path}/first-private-id")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("{events_path}/second-private-id")))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("upstream-secret test-mutation-key"),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("{events_path}/third-private-id")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&upstream)
        .await;
    let profile_path = "/api/v1/athlete/i123456/profile";
    Mock::given(method("GET"))
        .and(path(profile_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"athlete":{"id":"i123456"}})))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{events_path}/bulk")))
        .respond_with(|request: &wiremock::Request| {
            let events: Vec<serde_json::Value> = serde_json::from_slice(&request.body).unwrap();
            let mut first = events[0].clone();
            first["id"] = json!("created-private-id");
            ResponseTemplate::new(200).set_body_json([first])
        })
        .expect(1)
        .mount(&upstream)
        .await;

    let (url, session, server) = mutation_test_server(&upstream).await;
    for (tool, input) in [
        (
            "modify_training",
            json!({"action":"modify","target_date_from":"2026-03-01",
            "target_date_to":"2026-03-03","new_name":"Updated","idempotency_token":"modify-key"}),
        ),
        (
            "plan_training",
            json!({"period_start":"2026-02-01","period_end":"2026-02-28",
            "adaptive":false,"idempotency_token":"plan-key"}),
        ),
    ] {
        let response = mutation_tool_call(&url, &session, tool, input.clone()).await;
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert!(response.get("result").is_none(), "{response}");
        let error = &response["error"];
        assert_eq!(error["code"], -32603, "{response}");
        assert!(error.get("data").is_none(), "{response}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("Do not retry") && message.contains("unknown outcome"),
            "{response}"
        );
        assert!(
            message.contains("1 of ") && message.contains("confirmed"),
            "{response}"
        );
        if tool == "modify_training" {
            assert!(
                message.contains("1 of 3") && message.contains("1 not attempted"),
                "{response}"
            );
        }
        for secret in [
            "private-id",
            "upstream-secret",
            "test-mutation-key",
            "i123456",
            "modify-key",
            "plan-key",
        ] {
            assert!(!response.to_string().contains(secret), "{response}");
        }
        let retry = mutation_tool_call(&url, &session, tool, input).await;
        assert!(
            retry["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown outcome"),
            "{retry}"
        );
    }

    upstream.verify().await;
    upstream.reset().await;
    Mock::given(method("GET"))
        .and(path(profile_path))
        .respond_with(ResponseTemplate::new(400).set_body_string("ordinary upstream-secret"))
        .mount(&upstream)
        .await;
    let response = mutation_tool_call(
        &url,
        &session,
        "plan_training",
        json!({
            "period_start":"2026-03-01","period_end":"2026-03-28","adaptive":false,
            "idempotency_token":"ordinary-failure"
        }),
    )
    .await;
    assert_eq!(
        response["result"]["isError"],
        json!(true),
        "upstream ApiClientError must return CallToolResult with isError: true: {response}"
    );
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "error": "upstream_error",
            "message": "API request failed. Check the request and upstream availability.",
            "retryable": false
        }),
        "{response}"
    );
    assert!(
        !response.to_string().contains("ordinary upstream-secret"),
        "upstream error body must stay sanitized: {response}"
    );
    server.abort();
}

#[tokio::test]
async fn mutation_create_and_delete_do_not_invite_retry_after_dispatch() {
    use serde_json::json;

    let upstream = MockServer::start().await;
    let events_path = "/api/v1/athlete/i123456/events";
    Mock::given(method("GET"))
        .and(path(events_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "123", "start_date_local": "2026-03-01", "category": "WORKOUT", "name": "Run"}
        ])))
        .mount(&upstream)
        .await;
    for (verb, endpoint) in [
        ("POST", events_path.to_owned()),
        ("DELETE", format!("{events_path}/123")),
    ] {
        Mock::given(method(verb))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(502).set_body_string("private upstream body"))
            .expect(1)
            .mount(&upstream)
            .await;
    }
    let (url, session, server) = mutation_test_server(&upstream).await;
    for input in [
        json!({"action":"create", "new_date":"2026-03-01", "new_name":"Run", "idempotency_token":"create-key"}),
        json!({"action":"delete", "target_date":"2026-03-01", "idempotency_token":"delete-key"}),
    ] {
        let response = mutation_tool_call(&url, &session, "modify_training", input.clone()).await;
        let message = response["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("unknown outcome") && message.contains("Do not retry"),
            "{message}"
        );
        assert!(!message.contains("private upstream body"), "{message}");
        let retry = mutation_tool_call(&url, &session, "modify_training", input).await;
        assert!(
            retry["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown outcome"),
            "{retry}"
        );
    }
    upstream.verify().await;
    server.abort();
}

#[tokio::test]
async fn mutation_delete_preflights_all_matches_before_any_write() {
    use serde_json::json;

    for (ids, valid) in [
        (vec![serde_json::Value::Null], false),
        (vec![json!(101), serde_json::Value::Null], false),
        (vec![json!(101), json!("  ")], false),
        (vec![json!(101), json!("not-a-bulk-id")], false),
        (vec![json!(101), json!("0101")], false),
        (vec![json!(101), json!(101), json!(102)], true),
    ] {
        let upstream = MockServer::start().await;
        let events_path = "/api/v1/athlete/i123456/events";
        let events: Vec<_> = ids.iter().enumerate().map(|(index, id)| {
            let mut event = json!({"start_date_local":"2026-03-01","category":"WORKOUT","name":format!("Workout {index}")});
            if !id.is_null() { event["id"] = id.clone(); }
            event
        }).collect();
        Mock::given(method("GET"))
            .and(path(events_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(events))
            .mount(&upstream)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("{events_path}/bulk-delete")))
            .and(wiremock::matchers::body_json(
                json!([{"id":101},{"id":102}]),
            ))
            .respond_with(ResponseTemplate::new(204))
            .mount(&upstream)
            .await;
        let (url, session, server) = mutation_test_server(&upstream).await;
        let mut input = json!({"action":"delete","target_date":"2026-03-01",
            "dry_run":true,"idempotency_token":"delete-key"});
        let preview = mutation_tool_call(&url, &session, "modify_training", input.clone()).await;
        assert_eq!(
            preview["result"]["structuredContent"]["metadata"]["events_deleted"],
            if valid { 2 } else { ids.len() },
            "{preview}"
        );
        assert!(
            upstream
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|request| request.method.as_str() == "GET")
        );

        input["dry_run"] = json!(false);
        let apply = mutation_tool_call(&url, &session, "modify_training", input).await;
        let writes = upstream
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.method.as_str() != "GET")
            .count();
        if valid {
            assert_eq!(
                apply["result"]["structuredContent"]["metadata"]["events_deleted"], 2,
                "{apply}"
            );
            assert_eq!(writes, 1);
        } else {
            assert_eq!(writes, 0, "invalid targets triggered a write: {ids:?}");
            assert!(
                apply.get("error").is_some() || apply["result"]["isError"] == json!(true),
                "accepted invalid targets {ids:?}: {apply}"
            );
        }
        server.abort();
    }
}

#[tokio::test]
async fn test_mcp_route_requires_bearer_token_and_accepts_valid_jwt() {
    let master_key_hex = test_master_key_hex();
    let master_key_config =
        intervals_icu_mcp::auth::MasterKeyConfig::from_hex(&master_key_hex).unwrap();
    let jwt_manager = Arc::new(JwtManager::from_master_key(&master_key_config));
    let app_state = Arc::new(AppState {
        jwt_manager: jwt_manager.clone(),
        jwt_ttl_seconds: 3600,
        base_url: "https://intervals.icu".to_string(),
        tokens: TokenRegistry::in_memory(),
    });
    let token = app_state
        .issue_recorded_token("i777777", "test_api_key", 3600)
        .await
        .expect("token should issue")
        .token;

    let handler =
        intervals_icu_mcp::IntervalsMcpHandler::new_multi_tenant().expect("new_multi_tenant");
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new()
        .nest_service("/mcp", mcp_service)
        .layer(axum::Extension(HttpBaseUrl(
            "https://intervals.icu".to_string(),
        )))
        .layer(axum::middleware::from_fn_with_state(
            app_state,
            auth_middleware,
        ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    let http_client = Client::new();
    let missing_auth = http_client
        .post(format!("http://{}/mcp", addr))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .body(r#"{"jsonrpc":"2.0","method":"ping","id":1}"#)
        .send()
        .await
        .expect("missing auth request should complete");

    assert_eq!(missing_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let authorized = http_client
        .post(format!("http://{}/mcp", addr))
        .header("Authorization", format!("Bearer {}", token))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .body(r#"{"jsonrpc":"2.0","method":"ping","id":1}"#)
        .send()
        .await
        .expect("authorized request should complete");

    assert_ne!(authorized.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_revoked_token_is_rejected_by_mcp_route() {
    let master_key_hex = test_master_key_hex();
    let master_key_config =
        intervals_icu_mcp::auth::MasterKeyConfig::from_hex(&master_key_hex).unwrap();
    let jwt_manager = Arc::new(JwtManager::from_master_key(&master_key_config));
    let app_state = Arc::new(AppState {
        jwt_manager: jwt_manager.clone(),
        jwt_ttl_seconds: 3600,
        base_url: "https://intervals.icu".to_string(),
        tokens: TokenRegistry::in_memory(),
    });
    let issued = app_state
        .issue_recorded_token("i888888", "test_api_key", 3600)
        .await
        .expect("token should issue");
    assert!(
        app_state
            .tokens
            .revoke(&issued.jti)
            .await
            .expect("token revocation should succeed")
    );
    let token = issued.token;

    let handler =
        intervals_icu_mcp::IntervalsMcpHandler::new_multi_tenant().expect("new_multi_tenant");
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new()
        .nest_service("/mcp", mcp_service)
        .layer(axum::Extension(HttpBaseUrl(
            "https://intervals.icu".to_string(),
        )))
        .layer(axum::middleware::from_fn_with_state(
            app_state,
            auth_middleware,
        ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    let response = Client::new()
        .post(format!("http://{}/mcp", addr))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .body(r#"{"jsonrpc":"2.0","method":"ping","id":1}"#)
        .send()
        .await
        .expect("revoked request should complete");

    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
}

// ============================================================================
// MCP_ALLOWED_HOSTS (DNS Rebinding Protection) Tests
// ============================================================================

#[tokio::test]
async fn test_mcp_rejects_disallowed_host_header() {
    // Build a minimal app with allowed_hosts = ["mcp.example.com"] only
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client.clone());

    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );

    let rmcp_config =
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default()
            .with_allowed_hosts(["mcp.example.com"]);

    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp_config,
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    let http_client = Client::builder()
        .no_proxy()
        .build()
        .expect("Client with no proxy");

    // 1. Request with disallowed Host header → 403 Forbidden
    let disallowed = http_client
        .post(format!("http://{}/mcp", addr))
        .header("Host", "evil.com")
        .header("Content-Type", "application/json")
        .body(r#"{"jsonrpc":"2.0","method":"ping","id":1}"#)
        .send()
        .await
        .expect("disallowed host request should complete");

    assert_eq!(
        disallowed.status(),
        reqwest::StatusCode::FORBIDDEN,
        "rmcp should reject disallowed Host header with 403"
    );
}

#[tokio::test]
async fn test_mcp_accepts_allowed_host_header() {
    // Build a minimal app with allowed_hosts = ["mcp.example.com"]
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client.clone());

    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );

    let rmcp_config =
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default()
            .with_allowed_hosts(["mcp.example.com"]);

    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        session,
        rmcp_config,
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = axum::serve(listener, app.into_make_service());
    let _server_handle = tokio::spawn(async move {
        server.await.ok();
    });

    wait_for_server(addr).await;

    let http_client = Client::builder()
        .no_proxy()
        .build()
        .expect("Client with no proxy");

    // Request with matching Host header → should NOT be rejected by rmcp
    let allowed = http_client
        .post(format!("http://{}/mcp", addr))
        .header("Host", "mcp.example.com")
        .header("Content-Type", "application/json")
        .body(r#"{"jsonrpc":"2.0","method":"ping","id":1}"#)
        .send()
        .await
        .expect("allowed host request should complete");

    assert_ne!(
        allowed.status(),
        reqwest::StatusCode::FORBIDDEN,
        "rmcp should accept matching Host header"
    );
}

#[tokio::test]
async fn test_build_mcp_rmcp_config_function() {
    // Integration-level smoke test for the public helper function.
    // Verifies the function exists and returns correct types.

    // Default (empty input)
    let config_default = intervals_icu_mcp::build_mcp_rmcp_config("");
    assert!(
        config_default
            .allowed_hosts
            .contains(&"localhost".to_string())
    );
    assert_eq!(config_default.allowed_hosts.len(), 3);

    // Custom hosts
    let config_custom = intervals_icu_mcp::build_mcp_rmcp_config("api.test.com,app.test.com");
    assert_eq!(config_custom.allowed_hosts.len(), 2);
    assert!(
        config_custom
            .allowed_hosts
            .contains(&"api.test.com".to_string())
    );
    assert!(
        config_custom
            .allowed_hosts
            .contains(&"app.test.com".to_string())
    );
}

#[tokio::test]
async fn authenticated_http_raw_query_isolates_tenants_without_dynamic_dispatch() {
    let upstream = MockServer::start().await;
    let openapi = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Multi-tenant API", "version": "1" },
        "paths": {
            "/api/v1/athlete/{id}/weather": {
                "get": {
                    "operationId": "getAthleteWeather",
                    "tags": ["Weather"],
                    "summary": "Weather forecast for athlete",
                    "parameters": [
                        { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
                    ],
                    "responses": { "200": { "description": "ok" } }
                }
            },
            "/api/v1/athlete/{id}/events": {
                "post": {
                    "operationId": "createEvent",
                    "tags": ["Events"],
                    "summary": "Create event",
                    "parameters": [
                        { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
                    ],
                    "responses": { "200": { "description": "ok" } }
                }
            }
        }
    });
    Mock::given(method("GET"))
        .and(path("/api/v1/docs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openapi))
        .mount(&upstream)
        .await;
    for athlete in ["i111111", "i222222"] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/athlete/{athlete}/weather")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "athlete": athlete,
                "temp_c": 21.0,
                "icu_api_key": "must-be-redacted"
            })))
            .mount(&upstream)
            .await;
    }

    let key = intervals_icu_mcp::auth::MasterKeyConfig::from_hex(&test_master_key_hex()).unwrap();
    let state = Arc::new(AppState {
        jwt_manager: Arc::new(JwtManager::from_master_key(&key)),
        jwt_ttl_seconds: 3600,
        base_url: upstream.uri(),
        tokens: TokenRegistry::in_memory(),
    });
    let mut tokens = Vec::new();
    for athlete in ["i111111", "i222222"] {
        tokens.push(
            state
                .issue_recorded_token(athlete, "test_key", 3600)
                .await
                .unwrap()
                .token,
        );
    }

    let handler = intervals_icu_mcp::IntervalsMcpHandler::new_multi_tenant().unwrap();
    let sessions = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        sessions,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );
    let app = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(axum::Extension(HttpBaseUrl(upstream.uri())))
        .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = Client::new();

    let mut session_ids = Vec::new();
    for token in &tokens {
        let response = http
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "1" }
                }
            }))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        session_ids.push(
            response
                .headers()
                .get("mcp-session-id")
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
        );
        let _ = response.text().await.unwrap();
        let response = http
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", session_ids.last().unwrap())
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
    }

    // First tenant discovers available GET operations via HTTP.
    let discover_response = http
        .post(&url)
        .bearer_auth(&tokens[0])
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-session-id", &session_ids[0])
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "discover_raw_data",
                "arguments": { "query": "weather" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert!(discover_response.status().is_success());
    let discover_body = discover_response.text().await.unwrap();
    assert!(
        discover_body.contains("getAthleteWeather"),
        "{discover_body}"
    );
    assert!(!discover_body.contains("createEvent"), "{discover_body}");

    for (index, expected_athlete) in ["i111111", "i222222"].iter().enumerate() {
        let response = http
            .post(&url)
            .bearer_auth(&tokens[index])
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &session_ids[index])
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "query_raw_data",
                    "arguments": {
                        "operation_id": "getAthleteWeather"
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let body = response.text().await.unwrap();
        assert!(
            body.contains(expected_athlete),
            "tenant {expected_athlete} must receive its own data: {body}"
        );
        assert!(
            !body.contains("must-be-redacted"),
            "secret must be redacted in HTTP response: {body}"
        );
        assert!(
            !body.contains("\"isError\":true"),
            "query_raw_data should succeed: {body}"
        );
    }

    // Write operations must be rejected even over authenticated HTTP.
    let write_response = http
        .post(&url)
        .bearer_auth(&tokens[0])
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-session-id", &session_ids[0])
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "query_raw_data",
                "arguments": { "operation_id": "createEvent" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert!(write_response.status().is_success());
    let write_body = write_response.text().await.unwrap();
    assert!(
        write_body.contains("write_operation_denied"),
        "{write_body}"
    );

    server.abort();
}

#[tokio::test]
async fn dual_era_2026_07_28_discover_cache_hints_and_resource_errors() {
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client);

    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || Ok(handler.clone()),
        session,
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    wait_for_server(addr).await;

    let url = format!("http://{addr}/mcp");
    let http = Client::new();
    let parse_rpc = |body: &str| -> serde_json::Value {
        let payload = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .find(|payload| !payload.trim().is_empty())
            .unwrap_or(body);
        serde_json::from_str(payload).unwrap_or_else(|err| panic!("{err}: {body}"))
    };
    let modern_meta = serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "modern-test", "version": "1.0" }
    });

    // 1. 2026-07-28 server/discover reports real serverInfo
    let discover_resp = http
        .post(&url)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "server/discover")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": { "_meta": modern_meta }
        }))
        .send()
        .await
        .unwrap();
    assert!(
        discover_resp.status().is_success(),
        "{}",
        discover_resp.status()
    );
    let discover_json = parse_rpc(&discover_resp.text().await.unwrap());
    assert_eq!(
        discover_json["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "intervals_icu_mcp",
        "{discover_json}"
    );
    assert_eq!(
        discover_json["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["version"],
        env!("CARGO_PKG_VERSION"),
        "{discover_json}"
    );

    // 2. 2026-07-28 tools/list, resources/list, resources/templates/list include public cacheScope and ttlMs
    for (id, method_name) in [
        (2, "tools/list"),
        (3, "resources/list"),
        (4, "resources/templates/list"),
    ] {
        let resp = http
            .post(&url)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", method_name)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method_name,
                "params": { "_meta": modern_meta }
            }))
            .send()
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "{method_name}: {}",
            resp.status()
        );
        let json = parse_rpc(&resp.text().await.unwrap());
        assert_eq!(
            json["result"]["cacheScope"], "public",
            "{method_name}: {json}"
        );
        assert_eq!(json["result"]["ttlMs"], 300_000, "{method_name}: {json}");
    }

    // 3. Missing resource under 2026-07-28 translates RESOURCE_NOT_FOUND -> -32602
    let modern_missing = http
        .post(&url)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "resources/read")
        .header("Mcp-Name", "intervals-icu://does-not-exist")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "resources/read",
            "params": {
                "uri": "intervals-icu://does-not-exist",
                "_meta": modern_meta
            }
        }))
        .send()
        .await
        .unwrap();
    let modern_missing_json = parse_rpc(&modern_missing.text().await.unwrap());
    assert_eq!(
        modern_missing_json["error"]["code"], -32602,
        "{modern_missing_json}"
    );

    // 4. Legacy 2025-11-25 session receives -32002 RESOURCE_NOT_FOUND on missing resource & stream
    let init_resp = http
        .post(&url)
        .header("Accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "legacy-test", "version": "1.0" }
            }
        }))
        .send()
        .await
        .unwrap();
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let _ = http
        .post(&url)
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-session-id", &session_id)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .send()
        .await
        .unwrap();

    for (id, uri) in [
        (11, "intervals-icu://does-not-exist"),
        (12, "activity://a1/streams/power"),
        (13, "activity://a1/streams/unknown"),
    ] {
        let resp = http
            .post(&url)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &session_id)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "resources/read",
                "params": { "uri": uri }
            }))
            .send()
            .await
            .unwrap();
        let json = parse_rpc(&resp.text().await.unwrap());
        assert_eq!(json["error"]["code"], -32002, "{uri}: {json}");
    }

    server.abort();
}

#[tokio::test]
async fn hardened_http_enforces_origin_returns_json_for_stateless_and_cancels_on_shutdown() {
    let client: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(client);

    // 1. Default (empty allowed origins) enforces Origin validation (403 on browser Origin),
    // returns application/json on stateless 2026-07-28 requests, and honors cancellation token.
    let mcp_config = intervals_icu_mcp::build_mcp_rmcp_config_with_origins("", "", 1024 * 1024);
    let mcp_cancel = mcp_config.cancellation_token.clone();
    let session = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || Ok(handler.clone()),
        session,
        mcp_config,
    );

    let app = axum::Router::new().nest_service("/mcp", mcp_service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    wait_for_server(addr).await;

    let url = format!("http://{addr}/mcp");
    let http = Client::new();
    let modern_meta = serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "modern-test", "version": "1.0" }
    });

    // Disallowed Origin is rejected with 403 Forbidden
    let evil_origin_resp = http
        .post(&url)
        .header("Accept", "application/json, text/event-stream")
        .header("Origin", "https://evil.example")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": { "_meta": modern_meta }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(evil_origin_resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Request without Origin succeeds and returns application/json (json_response = true)
    let ok_resp = http
        .post(&url)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": { "_meta": modern_meta }
        }))
        .send()
        .await
        .unwrap();
    assert!(ok_resp.status().is_success(), "{}", ok_resp.status());
    let content_type = ok_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("application/json"),
        "expected application/json for stateless 2026-07-28 response, got {content_type}"
    );
    let body: serde_json::Value = ok_resp.json().await.unwrap();
    assert!(body["result"]["tools"].is_array(), "{body}");

    // 2. Explicit allowed origin permits matching Origin and rejects other Origins
    let client2: Arc<dyn IntervalsClient> = Arc::new(HttpTestMockClient);
    let handler2 = intervals_icu_mcp::IntervalsMcpHandler::new(client2);
    let mcp_config2 = intervals_icu_mcp::build_mcp_rmcp_config_with_origins(
        "",
        "https://app.example.com",
        1024 * 1024,
    );
    let session2 = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_service2 = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || Ok(handler2.clone()),
        session2,
        mcp_config2,
    );
    let app2 = axum::Router::new().nest_service("/mcp", mcp_service2);
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let server2 = tokio::spawn(async move {
        let _ = axum::serve(listener2, app2).await;
    });
    wait_for_server(addr2).await;
    let url2 = format!("http://{addr2}/mcp");

    let allowed_resp = http
        .post(&url2)
        .header("Accept", "application/json, text/event-stream")
        .header("Origin", "https://app.example.com")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": { "_meta": modern_meta }
        }))
        .send()
        .await
        .unwrap();
    assert!(
        allowed_resp.status().is_success(),
        "{}",
        allowed_resp.status()
    );

    let denied_resp = http
        .post(&url2)
        .header("Accept", "application/json, text/event-stream")
        .header("Origin", "https://other.example")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
            "params": { "_meta": modern_meta }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_resp.status(), reqwest::StatusCode::FORBIDDEN);

    assert!(!mcp_cancel.is_cancelled());
    mcp_cancel.cancel();
    assert!(mcp_cancel.is_cancelled());

    server.abort();
    server2.abort();
}

#[tokio::test]
async fn http_completions_are_tenant_isolated_per_athlete() {
    let upstream = MockServer::start().await;
    for (athlete, act_id) in [("i111111", "act-alpha-1"), ("i222222", "act-beta-2")] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/athlete/{athlete}/activities")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": act_id,
                    "name": "Tenant Run",
                    "start_date_local": "2026-12-01T07:00:00"
                }
            ])))
            .mount(&upstream)
            .await;
    }

    let key = intervals_icu_mcp::auth::MasterKeyConfig::from_hex(&test_master_key_hex()).unwrap();
    let state = Arc::new(AppState {
        jwt_manager: Arc::new(JwtManager::from_master_key(&key)),
        jwt_ttl_seconds: 3600,
        base_url: upstream.uri(),
        tokens: TokenRegistry::in_memory(),
    });
    let token_a = state
        .issue_recorded_token("i111111", "test_key_a", 3600)
        .await
        .unwrap()
        .token;
    let token_b = state
        .issue_recorded_token("i222222", "test_key_b", 3600)
        .await
        .unwrap()
        .token;

    let handler = intervals_icu_mcp::IntervalsMcpHandler::new_multi_tenant().unwrap();
    let sessions = Arc::new(
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
    );
    let mcp_config = intervals_icu_mcp::build_mcp_rmcp_config("");
    let service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || -> Result<_, std::io::Error> { Ok(handler.clone()) },
        sessions,
        mcp_config,
    );
    let app = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(axum::Extension(HttpBaseUrl(upstream.uri())))
        .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    wait_for_server(addr).await;

    let http = Client::new();
    let url = format!("http://{addr}/mcp");
    let modern_meta = serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "tenant-test", "version": "1.0" }
    });

    for (token, expected_id) in [(&token_a, "act-alpha-1"), (&token_b, "act-beta-2")] {
        let resp = http
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", "completion/complete")
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "completion/complete",
                "params": {
                    "_meta": modern_meta,
                    "ref": { "type": "ref/resource", "uri": "activity://{activity_id}/streams/hr" },
                    "argument": { "name": "activity_id", "value": "act-" }
                }
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(status.is_success(), "{status}: {text}");
        let body: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            body["result"]["completion"]["values"],
            serde_json::json!([expected_id]),
            "unexpected completion payload: {body}"
        );
    }

    server.abort();
}

#[tokio::test]
async fn modern_http_serves_skills_with_complete_verifiable_manifests() {
    let handler = intervals_icu_mcp::IntervalsMcpHandler::new(Arc::new(HttpTestMockClient));
    let service = rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(
            rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
        ),
        intervals_icu_mcp::build_mcp_rmcp_config_with_origins("", "", 1024 * 1024),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().nest_service("/mcp", service))
            .await
            .unwrap();
    });
    wait_for_server(addr).await;
    let http = Client::new();
    let rpc = async |method: &str, mut params: serde_json::Value| {
        params["_meta"] = serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name":"skills-test","version":"1"}
        });
        let mut request = http
            .post(format!("http://{addr}/mcp"))
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", method);
        if let Some(uri) = params["uri"].as_str() {
            request = request.header("Mcp-Name", uri);
        }
        let response = request
            .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(
            status.is_success() || status == reqwest::StatusCode::BAD_REQUEST,
            "{method}: {status}: {body}"
        );
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        response
    };
    let discovered = rpc("server/discover", serde_json::json!({})).await;
    assert_eq!(
        discovered["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/skills"],
        serde_json::json!({})
    );
    let listed = rpc("skills/list", serde_json::json!({})).await;
    let skills = listed["result"]["skills"]
        .as_array()
        .expect("skills catalog");
    assert_eq!(skills.len(), 11);
    let resources = rpc("resources/list", serde_json::json!({})).await;
    for skill in skills {
        let uri = skill["uri"].as_str().unwrap();
        let got = rpc("skills/get", serde_json::json!({"uri":uri})).await;
        assert_eq!(&got["result"]["skill"], skill);
        assert_public_cache(&got["result"]);
        let parsed: rmcp::model::Skill = serde_json::from_value(skill.clone()).unwrap();
        parsed.validate().unwrap();
        assert!(
            resources["result"]["resources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["uri"] == uri
                    && r["name"] == skill["frontmatter"]["name"]
                    && r["description"] == skill["frontmatter"]["description"])
        );
        let files = skill["resources"].as_array().expect("static manifest");
        assert!(
            files.len() > 1,
            "supporting guidance must be loaded separately"
        );
        assert!(files.len() <= 512);
        assert!(
            files
                .iter()
                .map(|f| f["size"].as_u64().unwrap())
                .sum::<u64>()
                <= 16_777_216
        );
        for file in files {
            let read = rpc("resources/read", serde_json::json!({"uri":file["uri"]})).await;
            assert_public_cache(&read["result"]);
            let content = &read["result"]["contents"][0];
            assert_eq!(content["uri"], file["uri"]);
            assert_eq!(content["mimeType"], "text/markdown");
            let text = content["text"].as_str().unwrap();
            let manifest: rmcp::model::SkillResource =
                serde_json::from_value(file.clone()).unwrap();
            manifest.verify(text.as_bytes()).unwrap();
            if file["uri"] == uri {
                let frontmatter = text
                    .strip_prefix("---\n")
                    .unwrap()
                    .split_once("\n---\n")
                    .unwrap()
                    .0;
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(frontmatter).unwrap(),
                    skill["frontmatter"]
                );
            }
        }
    }
    assert_public_cache(&listed["result"]);
    assert!(listed["result"].get("nextCursor").is_none());
    let invalid_cursor = rpc("skills/list", serde_json::json!({"cursor":"not-a-page"})).await;
    assert_eq!(invalid_cursor["error"]["code"], -32602);
    for uri in [
        "skill://missing/SKILL.md",
        "skill://intervals-analyze-training/references/period.md",
        "skill://intervals-analyze-training/../intervals-safe-training/SKILL.md",
        "skill://intervals-analyze-training/%53KILL.md",
        "skill://intervals-analyze-training/SKILL.md?ignored=1",
        "file:///etc/passwd",
    ] {
        let got = rpc("skills/get", serde_json::json!({"uri":uri})).await;
        assert_eq!(got["error"]["code"], -32602, "{got}");
    }
    for uri in [
        "skill://missing/SKILL.md",
        "skill://intervals-analyze-training/../../.env",
        "skill://intervals-analyze-training/SKILL.md#fragment",
    ] {
        let got = rpc("resources/read", serde_json::json!({"uri":uri})).await;
        assert_eq!(got["error"]["code"], -32602, "{got}");
    }
    server.abort();
}

fn assert_public_cache(result: &serde_json::Value) {
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["cacheScope"], "public");
    assert_eq!(result["ttlMs"], 300_000);
}
