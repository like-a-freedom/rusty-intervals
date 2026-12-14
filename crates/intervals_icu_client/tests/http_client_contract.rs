mod common;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{Duration, Utc};
use intervals_icu_client::IntervalsClient;
use intervals_icu_client::http_client::ReqwestIntervalsClient;
use secrecy::SecretString;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

const LIVE_OPENAPI_SPEC_URL: &str = "https://intervals.icu/api/v1/docs";

async fn fetch_live_openapi_spec() -> serde_json::Value {
    reqwest::Client::new()
        .get(LIVE_OPENAPI_SPEC_URL)
        .send()
        .await
        .expect("fetch live OpenAPI spec")
        .error_for_status()
        .expect("live OpenAPI status")
        .json()
        .await
        .expect("parse live OpenAPI spec")
}

fn spec_operation<'a>(
    spec: &'a serde_json::Value,
    path_name: &str,
    method_name: &str,
) -> &'a serde_json::Value {
    spec.get("paths")
        .and_then(|paths| paths.get(path_name))
        .and_then(|path_item| path_item.get(method_name))
        .unwrap_or_else(|| panic!("missing {method_name} {path_name} in live spec"))
}

fn assert_query_param(
    spec: &serde_json::Value,
    path_name: &str,
    method_name: &str,
    param_name: &str,
) {
    let params = spec_operation(spec, path_name, method_name)
        .get("parameters")
        .and_then(serde_json::Value::as_array)
        .unwrap_or_else(|| panic!("missing parameters for {method_name} {path_name}"));
    assert!(
        params.iter().any(|param| {
            param.get("in").and_then(serde_json::Value::as_str) == Some("query")
                && param.get("name").and_then(serde_json::Value::as_str) == Some(param_name)
        }),
        "missing query param {param_name} for {method_name} {path_name}"
    );
}

#[tokio::test]
async fn activity_streams_use_documented_types_query_only_when_selected() {
    let server = common::setup_mock().await;
    let body = serde_json::json!([{"type": "time", "data": [0, 1]}]);
    Mock::given(method("GET"))
        .and(path("/api/v1/activity/i123/streams"))
        .and(query_param("types", "time,heartrate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&body))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/activity/i123/streams"))
        .and(|request: &wiremock::Request| request.url.query().is_none())
        .respond_with(ResponseTemplate::new(200).set_body_json(&body))
        .expect(1)
        .mount(&server)
        .await;
    let client =
        ReqwestIntervalsClient::new(&server.uri(), "i111", SecretString::new("synthetic".into()))
            .unwrap();
    assert_eq!(
        client
            .get_activity_streams("i123", Some(vec!["time".into(), "heartrate".into()]))
            .await
            .unwrap(),
        body
    );
    assert_eq!(
        client.get_activity_streams("i123", None).await.unwrap(),
        body
    );
}

#[tokio::test]
async fn get_activities_around_uses_activities_around_path() {
    let mock_server = common::setup_mock().await;
    let athlete = "ath";
    let expected = serde_json::json!([
        {"id": "a-prev", "name": "Warmup Ride"}
    ]);

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath/activities-around"))
        .and(query_param("activity_id", "a1"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&expected))
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), athlete, SecretString::new("key".into()))
            .expect("new");
    let res = client
        .get_activities_around("a1", Some(5), None)
        .await
        .expect("activities around response");
    assert_eq!(res, expected);
}

#[tokio::test]
async fn apply_sport_settings_uses_put() {
    let mock_server = common::setup_mock().await;
    let sport = "Run";
    let athlete = "ath";

    Mock::given(method("GET"))
        .and(path(format!("/api/v1/athlete/{athlete}/sport-settings")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"id": 1_783_043, "types": ["Run", "VirtualRun", "TrailRun"]}
        ])))
        .mount(&mock_server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/api/v1/athlete/ath/sport-settings/1783043/apply"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status":"ok"})))
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), athlete, SecretString::new("key".into()))
            .expect("new");
    let res = client.apply_sport_settings(sport).await;
    assert!(res.is_ok());
    let v = res.unwrap();
    assert_eq!(v.get("status").and_then(|s| s.as_str()), Some("ok"));
}

#[tokio::test]
async fn get_wellness_translates_days_back_to_oldest_and_newest() {
    let mock_server = common::setup_mock().await;
    let athlete = "ath";
    let before = Utc::now().date_naive();

    Mock::given(method("GET"))
        .and(path(format!("/api/v1/athlete/{athlete}/wellness")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), athlete, SecretString::new("key".into()))
            .expect("new");
    let res = client
        .get_wellness(Some(5))
        .await
        .expect("wellness response");
    let after = Utc::now().date_naive();

    assert_eq!(res, serde_json::json!([]));

    let requests = mock_server
        .received_requests()
        .await
        .expect("received requests should be available");
    assert_eq!(requests.len(), 1);

    let query: std::collections::HashMap<String, String> = requests[0]
        .url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    let newest = query.get("newest").expect("newest query param");
    let oldest = query.get("oldest").expect("oldest query param");

    let before_newest = before.to_string();
    let after_newest = after.to_string();
    let before_oldest = (before - Duration::days(5)).to_string();
    let after_oldest = (after - Duration::days(5)).to_string();

    assert!(
        (newest == &before_newest && oldest == &before_oldest)
            || (newest == &after_newest && oldest == &after_oldest),
        "unexpected wellness date window: oldest={oldest}, newest={newest}"
    );
}

#[tokio::test]
async fn get_events_translates_days_back_to_oldest_and_newest() {
    let mock_server = common::setup_mock().await;
    let athlete = "ath";
    let before = Utc::now().date_naive();
    let event_day = before.to_string();

    Mock::given(method("GET"))
        .and(path(format!("/api/v1/athlete/{athlete}/events")))
        .and(query_param("limit", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "id": "evt-1",
                "start_date_local": event_day,
                "name": "Workout",
                "category": "WORKOUT"
            }
        ])))
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), athlete, SecretString::new("key".into()))
            .expect("new");
    let res = client
        .get_events(Some(7), Some(3))
        .await
        .expect("events response");
    let after = Utc::now().date_naive();

    assert_eq!(res.len(), 1);
    assert_eq!(res[0].id.as_deref(), Some("evt-1"));

    let requests = mock_server
        .received_requests()
        .await
        .expect("received requests should be available");
    assert_eq!(requests.len(), 1);

    let query: std::collections::HashMap<String, String> = requests[0]
        .url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    let newest = query.get("newest").expect("newest query param");
    let oldest = query.get("oldest").expect("oldest query param");

    let before_newest = before.to_string();
    let after_newest = after.to_string();
    let before_oldest = (before - Duration::days(7)).to_string();
    let after_oldest = (after - Duration::days(7)).to_string();

    assert!(
        (newest == &before_newest && oldest == &before_oldest)
            || (newest == &after_newest && oldest == &after_oldest),
        "unexpected event date window: oldest={oldest}, newest={newest}"
    );
}

#[tokio::test]
async fn download_fit_file_uses_fit_file_endpoint() {
    let mock_server = common::setup_mock().await;
    let bytes = vec![1u8, 2, 3];

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/a1/fit-file"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), "ath", SecretString::new("key".into()))
            .expect("new");

    let res = client
        .download_fit_file("a1", None)
        .await
        .expect("fit file download");
    assert_eq!(res, Some(STANDARD.encode(bytes)));
}

#[tokio::test]
async fn download_gpx_file_uses_gpx_file_endpoint() {
    let mock_server = common::setup_mock().await;
    let bytes = vec![4u8, 5, 6];

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/a1/gpx-file"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), "ath", SecretString::new("key".into()))
            .expect("new");

    let res = client
        .download_gpx_file("a1", None)
        .await
        .expect("gpx file download");
    assert_eq!(res, Some(STANDARD.encode(bytes)));
}

#[tokio::test]
async fn create_gear_reminder_uses_singular_reminder_endpoint() {
    let mock_server = common::setup_mock().await;
    let expected = serde_json::json!({"id":"g1"});

    Mock::given(method("POST"))
        .and(path("/api/v1/athlete/ath/gear/g1/reminder"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&expected))
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), "ath", SecretString::new("key".into()))
            .expect("new");

    let res = client
        .create_gear_reminder("g1", &serde_json::json!({"note":"check chain"}))
        .await
        .expect("gear reminder create response");
    assert_eq!(res, expected);
}

#[tokio::test]
async fn update_wellness_bulk_uses_bulk_endpoint() {
    let mock_server = common::setup_mock().await;

    Mock::given(method("PUT"))
        .and(path("/api/v1/athlete/ath/wellness-bulk"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), "ath", SecretString::new("key".into()))
            .expect("new");
    let res = client
        .update_wellness_bulk(&[serde_json::json!({"id": "2026-03-01", "sleepSecs": 28800})])
        .await;
    assert!(res.is_ok());
}

#[tokio::test]
async fn weather_config_uses_spec_endpoints() {
    let mock_server = common::setup_mock().await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath/weather-config"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"provider": "yr.no"})),
        )
        .mount(&mock_server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/api/v1/athlete/ath/weather-config"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"provider": "open-meteo"})),
        )
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), "ath", SecretString::new("key".into()))
            .expect("new");

    let current = client.get_weather_config().await.expect("weather config");
    assert_eq!(
        current.get("provider").and_then(|v| v.as_str()),
        Some("yr.no")
    );

    let updated = client
        .update_weather_config(&serde_json::json!({"provider": "open-meteo"}))
        .await
        .expect("update weather config");
    assert_eq!(
        updated.get("provider").and_then(|v| v.as_str()),
        Some("open-meteo")
    );
}

#[tokio::test]
async fn routes_use_current_spec_paths() {
    let mock_server = common::setup_mock().await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath/routes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"route": {"id": 11}, "count": 4}
        ])))
        .mount(&mock_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath/routes/11"))
        .and(query_param("includePath", "true"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": 11, "name": "Lunch Loop"})),
        )
        .mount(&mock_server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/api/v1/athlete/ath/routes/11"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": 11, "name": "Updated Loop"})),
        )
        .mount(&mock_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath/routes/11/similarity/12"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"similarity": 0.97})),
        )
        .mount(&mock_server)
        .await;

    let client =
        ReqwestIntervalsClient::new(&mock_server.uri(), "ath", SecretString::new("key".into()))
            .expect("new");

    let routes = client.list_routes().await.expect("list routes");
    assert_eq!(routes.as_array().map(Vec::len), Some(1));

    let route = client.get_route(11, true).await.expect("get route");
    assert_eq!(
        route.get("id").and_then(serde_json::Value::as_i64),
        Some(11)
    );

    let updated = client
        .update_route(11, &serde_json::json!({"name": "Updated Loop"}))
        .await
        .expect("update route");
    assert_eq!(
        updated.get("name").and_then(|v| v.as_str()),
        Some("Updated Loop")
    );

    let similarity = client
        .get_route_similarity(11, 12)
        .await
        .expect("route similarity");
    assert_eq!(
        similarity
            .get("similarity")
            .and_then(serde_json::Value::as_f64),
        Some(0.97)
    );
}

#[tokio::test]
#[ignore = "hits the live Intervals.icu OpenAPI endpoint"]
async fn live_openapi_spec_contract_smoke() {
    let spec = fetch_live_openapi_spec().await;

    spec_operation(&spec, "/api/v1/activity/{id}/fit-file", "get");
    spec_operation(&spec, "/api/v1/activity/{id}/gpx-file", "get");
    spec_operation(
        &spec,
        "/api/v1/athlete/{id}/gear/{gearId}/reminder/{reminderId}",
        "put",
    );
    spec_operation(&spec, "/api/v1/athlete/{id}/weather-config", "get");
    spec_operation(&spec, "/api/v1/athlete/{id}/weather-config", "put");
    spec_operation(&spec, "/api/v1/athlete/{id}/routes", "get");
    spec_operation(&spec, "/api/v1/athlete/{id}/routes/{route_id}", "get");
    spec_operation(&spec, "/api/v1/athlete/{id}/routes/{route_id}", "put");
    spec_operation(
        &spec,
        "/api/v1/athlete/{id}/routes/{route_id}/similarity/{other_id}",
        "get",
    );
    spec_operation(&spec, "/api/v1/athlete/{id}/wellness-bulk", "put");
    // Historical application is an optional capability checked before the MCP write.
    assert_query_param(&spec, "/api/v1/activity/{id}/streams{ext}", "get", "types");
    spec_operation(&spec, "/api/v1/athlete/{athleteId}/activities/{ids}", "get");
    spec_operation(&spec, "/api/v1/athlete/{id}/events/{eventId}", "get");
    assert_eq!(
        spec_operation(&spec, "/api/v1/athlete/{id}/training-plan", "get")["operationId"],
        "getAthleteTrainingPlan"
    );
    assert_eq!(
        spec_operation(
            &spec,
            "/api/v1/athlete/{id}/folders/{folderId}/workouts",
            "get"
        )["operationId"],
        "listFolderWorkouts"
    );
    let totals_path = "/api/v1/athlete/{id}/totals";
    let totals = spec_operation(&spec, totals_path, "get");
    assert_eq!(totals["operationId"], "getAthleteTotals");
    for parameter in [
        "oldest",
        "newest",
        "groupBy",
        "activityFields",
        "wellnessFields",
        "type",
    ] {
        assert_query_param(&spec, totals_path, "get", parameter);
    }
    assert_query_param(&spec, "/api/v1/athlete/{id}/activities", "get", "fields");
    assert_eq!(
        spec_operation(&spec, "/api/v1/activity/{id}/sft-analysis", "get")["operationId"],
        "getSFTAnalysis"
    );
    assert_eq!(
        spec_operation(&spec, "/api/v1/activity/{id}/intervals", "get")["operationId"],
        "getIntervals"
    );
    let schemas = &spec["components"]["schemas"];
    assert_eq!(
        schemas["Activity"]["properties"]["strength"]["$ref"],
        "#/components/schemas/Strength"
    );
    assert_eq!(
        schemas["Activity"]["properties"]["submax_fatigue_test"]["$ref"],
        "#/components/schemas/SubmaxFatigueTest"
    );
    for measurement in ["kg", "meters", "rpe"] {
        assert_eq!(schemas["Set"]["properties"][measurement]["type"], "number");
    }

    assert_query_param(
        &spec,
        "/api/v1/athlete/{id}/activities-around",
        "get",
        "activity_id",
    );
    assert_query_param(
        &spec,
        "/api/v1/athlete/{id}/activities-around",
        "get",
        "route_id",
    );
    assert_query_param(
        &spec,
        "/api/v1/athlete/{id}/events{format}",
        "get",
        "oldest",
    );
    assert_query_param(
        &spec,
        "/api/v1/athlete/{id}/events{format}",
        "get",
        "newest",
    );
    assert_query_param(&spec, "/api/v1/athlete/{id}/wellness{ext}", "get", "oldest");
    assert_query_param(&spec, "/api/v1/athlete/{id}/wellness{ext}", "get", "newest");
    assert_query_param(
        &spec,
        "/api/v1/athlete/{id}/routes/{route_id}",
        "get",
        "includePath",
    );
    assert_eq!(
        spec_operation(&spec, "/api/v1/activity/{id}/messages", "post")["operationId"],
        "sendActivityMessage"
    );
}

#[tokio::test]
async fn send_activity_message_posts_trimmed_content_and_validates_inputs() {
    let server = wiremock::MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/activity/i98765/messages"))
        .and(wiremock::matchers::body_json(serde_json::json!({
            "content": "[Blood Lactate]\n- 09:03: 7.5 mmol/L"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 42,
            "message": { "id": 1001, "content": "[Blood Lactate]\n- 09:03: 7.5 mmol/L" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = ReqwestIntervalsClient::new(
        &server.uri(),
        "i12345",
        SecretString::new("test-key".into()),
    )
    .expect("create client");

    let response = client
        .send_activity_message("i98765", "  [Blood Lactate]\n- 09:03: 7.5 mmol/L  ")
        .await
        .expect("send_activity_message should succeed");
    assert_eq!(response["id"], 42);

    let empty_err = client
        .send_activity_message("i98765", "   ")
        .await
        .expect_err("blank message content must fail validation");
    std::assert_matches!(
        empty_err,
        intervals_icu_client::IntervalsError::Validation(_)
    );

    let bad_id_err = client
        .send_activity_message("../evil", "valid")
        .await
        .expect_err("invalid activity id must fail validation");
    std::assert_matches!(
        bad_id_err,
        intervals_icu_client::IntervalsError::Validation(_)
    );
}

#[tokio::test]
async fn get_retries_on_429_with_shared_cooldown_while_post_does_not_retry() {
    use intervals_icu_client::UpstreamRateLimitConfig;
    use intervals_icu_client::http_client::IntervalsTransport;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let server = wiremock::MockServer::start().await;
    let get_hits = Arc::new(AtomicUsize::new(0));
    let get_hits_clone = get_hits.clone();

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/i42"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = get_hits_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "0.05")
                    .set_body_string("slow down")
            } else {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "i42"}))
            }
        })
        .mount(&server)
        .await;

    let post_hits = Arc::new(AtomicUsize::new(0));
    let post_hits_clone = post_hits.clone();
    Mock::given(method("POST"))
        .and(path("/api/v1/activity/i42/messages"))
        .respond_with(move |_req: &wiremock::Request| {
            post_hits_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(429).set_body_string("write rate limited")
        })
        .mount(&server)
        .await;

    let transport = IntervalsTransport::with_rate_limit(UpstreamRateLimitConfig {
        enabled: true,
        max_concurrent: 2,
        min_interval: Duration::from_millis(10),
        max_retries_on_429: 2,
        base_retry_delay: Duration::from_millis(20),
        max_retry_wait: Duration::from_millis(100),
    })
    .expect("create paced transport");

    let client = ReqwestIntervalsClient::with_transport(
        &server.uri(),
        "i12345",
        SecretString::new("test-key".into()),
        &transport,
    );

    // Parallel GETs: one triggers 429 + Retry-After, retries and all succeed.
    let (r1, r2, r3) = tokio::join!(
        client.get_activity_details("i42"),
        client.get_activity_details("i42"),
        client.get_activity_details("i42"),
    );
    assert_eq!(
        r1.expect("r1").get("id").and_then(|v| v.as_str()),
        Some("i42")
    );
    assert_eq!(
        r2.expect("r2").get("id").and_then(|v| v.as_str()),
        Some("i42")
    );
    assert_eq!(
        r3.expect("r3").get("id").and_then(|v| v.as_str()),
        Some("i42")
    );
    assert_eq!(get_hits.load(Ordering::SeqCst), 4);

    // Mutating POST on 429 must fail immediately without auto-retrying.
    let post_err = client
        .send_activity_message("i42", "hello")
        .await
        .expect_err("POST 429 must not auto-retry");
    assert!(
        post_err.is_rate_limited(),
        "expected 429 error, got {post_err}"
    );
    assert_eq!(post_hits.load(Ordering::SeqCst), 1);
}
