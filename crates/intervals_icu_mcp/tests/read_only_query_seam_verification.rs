//! Representative 10-scenario verification suite over live MCP transport
//! (in-memory rmcp duplex against wiremock Intervals.icu upstream).
//!
//! Verifies:
//! - Public MCP surface tool count (11 tools) and `tools/list` schema token budget
//! - Curated intents handle common coaching workflows in 1 call (Phases 1.1-1.4)
//! - `discover_raw_data` + `query_raw_data` cover unrendered endpoints compactly (Phase 2)
//! - Write/binary/oversize/secret-leak guardrails hold under realistic payloads

use std::sync::Arc;

use intervals_icu_client::http_client::ReqwestIntervalsClient;
use intervals_icu_mcp::IntervalsMcpHandler;
use intervals_icu_mcp::dynamic::{DynamicRuntime, DynamicRuntimeConfig};
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use secrecy::SecretString;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn make_openapi_spec() -> serde_json::Value {
    serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Intervals.icu Verification Spec", "version": "1.0.0" },
        "components": {
            "schemas": {
                "WeatherSummary": {
                    "type": "object",
                    "properties": {
                        "temp_c": { "type": "number" },
                        "wind_kph": { "type": "number" },
                        "gear": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "name": { "type": "string" }
                            }
                        },
                        "icu_api_key": { "type": "string" },
                        "shareToken": { "type": "string" }
                    }
                },
                "AthleteRoute": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer" },
                        "name": { "type": "string" },
                        "distance": { "type": "number" },
                        "elevation_gain": { "type": "number" }
                    }
                }
            }
        },
        "paths": {
            "/api/v1/athlete/{id}/weather": {
                "get": {
                    "operationId": "getAthleteWeather",
                    "tags": ["Weather"],
                    "summary": "Get weather forecast for athlete",
                    "parameters": [
                        { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
                    ],
                    "responses": {
                        "200": {
                            "description": "ok",
                            "content": {
                                "*/*": {
                                    "schema": { "$ref": "#/components/schemas/WeatherSummary" }
                                }
                            }
                        }
                    }
                }
            },
            "/api/v1/athlete/{id}/routes": {
                "get": {
                    "operationId": "listAthleteRoutes",
                    "tags": ["Routes"],
                    "summary": "List athlete routes",
                    "parameters": [
                        { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
                    ],
                    "responses": {
                        "200": {
                            "description": "ok",
                            "content": {
                                "*/*": {
                                    "schema": {
                                        "type": "array",
                                        "items": { "$ref": "#/components/schemas/AthleteRoute" }
                                    }
                                }
                            }
                        }
                    }
                }
            },
            "/api/v1/activity/{id}/streams{ext}": {
                "get": {
                    "operationId": "getActivityStreamsRaw",
                    "tags": ["Activities"],
                    "summary": "Get activity streams",
                    "parameters": [
                        { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
                        { "name": "ext", "in": "path", "required": false, "schema": { "type": "string" } }
                    ],
                    "responses": { "200": { "description": "ok" } }
                }
            },
            "/api/v1/activity/{id}/fit-file": {
                "get": {
                    "operationId": "downloadActivityFitFile",
                    "tags": ["Activities"],
                    "summary": "Download FIT file",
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
                    "summary": "Create calendar event",
                    "parameters": [
                        { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
                    ],
                    "responses": { "200": { "description": "ok" } }
                }
            }
        }
    })
}

fn call_params(name: &str, args: serde_json::Value) -> CallToolRequestParams {
    CallToolRequestParams::new(name.to_string())
        .with_arguments(args.as_object().cloned().unwrap_or_default())
}

#[tokio::test]
async fn verify_ten_representative_agent_workflows_and_token_budgets() {
    let upstream = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/api/v1/docs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(make_openapi_spec()))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "athlete": { "id": "ath1", "name": "Verify Athlete" }
        })))
        .mount(&upstream)
        .await;

    let old_date = (chrono::Utc::now().date_naive() - chrono::Duration::days(120))
        .format("%Y-%m-%d")
        .to_string();
    let prev_date = (chrono::Utc::now().date_naive() - chrono::Duration::days(10))
        .format("%Y-%m-%d")
        .to_string();
    let recent_date = (chrono::Utc::now().date_naive() - chrono::Duration::days(2))
        .format("%Y-%m-%d")
        .to_string();

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-hist-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "act-hist-1",
            "name": "Mountain Trail Race",
            "type": "TrailRun",
            "start_date_local": format!("{old_date}T08:00:00"),
            "moving_time": 14400,
            "distance": 42200.0,
            "total_elevation_gain": 2150.0,
            "average_heartrate": 154.0,
            "icu_training_load": 265.0,
            "feel": 2,
            "icu_rpe": 8
        })))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/activities/act-hist-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "id": "act-hist-1",
                "name": "Mountain Trail Race",
                "type": "TrailRun",
                "start_date_local": format!("{old_date}T08:00:00"),
                "moving_time": 14400,
                "distance": 42200.0,
                "icu_training_load": 265,
                "average_heartrate": 154.0
            }
        ])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-hist-1/intervals"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-hist-1/streams"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/activities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "id": "act-hist-1",
                "name": "Mountain Trail Race",
                "type": "TrailRun",
                "start_date_local": format!("{old_date}T08:00:00"),
                "moving_time": 14400,
                "distance": 42200.0,
                "icu_training_load": 265,
                "average_heartrate": 154.0
            },
            {
                "id": "act-prev-1",
                "name": "Base Tempo",
                "type": "Ride",
                "start_date_local": format!("{prev_date}T07:30:00"),
                "moving_time": 3600,
                "distance": 32000.0,
                "icu_training_load": 80,
                "average_heartrate": 152.0
            },
            {
                "id": "act-recent-1",
                "name": "Threshold Intervals",
                "type": "Ride",
                "start_date_local": format!("{recent_date}T07:30:00"),
                "moving_time": 3600,
                "distance": 34000.0,
                "icu_training_load": 92,
                "average_heartrate": 161.0
            }
        ])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/sport-settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "type": "Ride", "ftp": 300, "fthr": 170 },
            { "type": "Run", "ftp": 320, "fthr": 168 }
        ])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-recent-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "act-recent-1",
            "name": "Threshold Intervals",
            "type": "Ride",
            "start_date_local": format!("{recent_date}T07:30:00"),
            "moving_time": 3600,
            "distance": 34000.0,
            "icu_training_load": 92.0,
            "average_heartrate": 161.0
        })))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-recent-1/intervals"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-recent-1/streams"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/athlete-summary.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "id": recent_date, "ctl": 62.0, "atl": 58.0, "rampRate": 2.4 }
        ])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/activity-power-curves"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "secs": [60, 300, 1200, 3600],
            "curves": [
                {
                    "id": "act-prev-1",
                    "start_date_local": format!("{prev_date}T07:30:00"),
                    "watts": [440.0, 350.0, 300.0, 280.0]
                },
                {
                    "id": "act-recent-1",
                    "start_date_local": format!("{recent_date}T07:30:00"),
                    "watts": [460.0, 365.0, 315.0, 290.0]
                }
            ]
        })))
        .mount(&upstream)
        .await;

    let today_date = chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-hist-1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-recent-1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path(format!("/api/v1/athlete/ath1/wellness/{today_date}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": today_date,
            "ctl": 62.0,
            "atl": 58.0,
            "restingHR": 47,
            "hrv": 68.0
        })))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/wellness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "id": recent_date,
                "ctl": 62.0,
                "atl": 58.0,
                "restingHR": 47,
                "hrv": 68.0,
                "sleepSecs": 28800,
                "sleepScore": 86.0,
                "soreness": 2.0,
                "weight": 71.4,
                "comments": "Legs felt snappy"
            }
        ])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/weather"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "temp_c": 19.5,
            "wind_kph": 14.0,
            "gear": { "id": "b1", "name": "Tarmac SL8" },
            "icu_api_key": "never-expose-me",
            "shareToken": "never-expose-share",
            "raw_blob": "skip"
        })))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath1/routes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "id": 1, "name": "River Loop", "distance": 32000, "elevation_gain": 240 },
            { "id": 2, "name": "Col Climb", "distance": 58000, "elevation_gain": 1450 },
            { "id": 3, "name": "Gravel Ridge", "distance": 44000, "elevation_gain": 820 },
            { "id": 4, "name": "City Sprint", "distance": 18000, "elevation_gain": 90 }
        ])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/act-huge/streams"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "watts": vec![250; 20000],
            "heartrate": vec![155; 20000]
        })))
        .mount(&upstream)
        .await;

    let client = ReqwestIntervalsClient::new(
        &upstream.uri(),
        "ath1".to_string(),
        SecretString::new("tok".into()),
    )
    .expect("client");
    let runtime = DynamicRuntime::new(
        DynamicRuntimeConfig::builder()
            .base_url(upstream.uri())
            .athlete_id("ath1")
            .api_key("tok")
            .build(),
    );
    let handler = IntervalsMcpHandler::with_dynamic_runtime(Arc::new(client), runtime);

    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let server_task = tokio::spawn(async move {
        let server = rmcp::serve_server(handler, server_io).await.unwrap();
        let _ = server.waiting().await;
    });
    let service = ().serve(client_io).await.unwrap();

    // 1. tools/list surface and schema budget check
    let tools = service.list_tools(Default::default()).await.unwrap();
    assert_eq!(tools.tools.len(), 12);
    let tools_json = serde_json::to_string(&tools.tools).unwrap();
    eprintln!(
        "Prompt 1 (tools/list 12 tools): {} bytes (~{} tokens)",
        tools_json.len(),
        tools_json.len() / 4
    );
    assert!(tools_json.len() < 40_000);

    // 2. Curated single workout by activity_id (>30d ago)
    let single = service
        .call_tool(call_params(
            "analyze_training",
            serde_json::json!({
                "target_type": "single",
                "activity_id": "act-hist-1",
                "analysis_type": "detailed"
            }),
        ))
        .await
        .unwrap();
    assert_ne!(single.is_error, Some(true));
    let single_text = serde_json::to_string(&single.structured_content).unwrap();
    assert!(single_text.contains("2150"), "{single_text}");
    eprintln!(
        "Prompt 2 (analyze_training single >30d): 1 call, {} bytes",
        single_text.len()
    );

    // 3. Curated period analysis with session list + real power curves
    let period_start = (chrono::Utc::now().date_naive() - chrono::Duration::days(7))
        .format("%Y-%m-%d")
        .to_string();
    let period_end = chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    let period = match service
        .call_tool(call_params(
            "analyze_training",
            serde_json::json!({
                "target_type": "period",
                "period_start": period_start,
                "period_end": period_end,
                "analysis_type": "detailed"
            }),
        ))
        .await
    {
        Ok(res) => res,
        Err(e) => {
            let paths: Vec<_> = upstream
                .received_requests()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|r| r.url.to_string())
                .collect();
            panic!("period failed: {e:?}; requests: {paths:?}");
        }
    };
    assert_ne!(period.is_error, Some(true));
    let period_text = serde_json::to_string(&period.structured_content).unwrap();
    assert!(period_text.contains("Threshold Intervals"), "{period_text}");
    assert!(
        period_text.contains("Power Curve Comparison"),
        "{period_text}"
    );
    assert!(period_text.contains("+4.5%"), "{period_text}");
    eprintln!(
        "Prompt 3 (analyze_training period detailed): 1 call, {} bytes",
        period_text.len()
    );

    // 4. Curated recovery assessment with daily wellness + notes
    let recovery = service
        .call_tool(call_params(
            "assess_recovery",
            serde_json::json!({ "period_days": 7 }),
        ))
        .await
        .unwrap();
    assert_ne!(recovery.is_error, Some(true));
    let recovery_text = serde_json::to_string(&recovery.structured_content).unwrap();
    assert!(
        recovery_text.contains("Legs felt snappy"),
        "{recovery_text}"
    );
    eprintln!(
        "Prompt 4 (assess_recovery 7d): 1 call, {} bytes",
        recovery_text.len()
    );

    // 5. Curated historical race analysis (>60d ago)
    let race = service
        .call_tool(call_params(
            "analyze_race",
            serde_json::json!({ "date": old_date, "analysis_mode": "performance" }),
        ))
        .await
        .unwrap();
    assert_ne!(race.is_error, Some(true));
    let race_text = serde_json::to_string(&race.structured_content).unwrap();
    assert!(race_text.contains("Mountain Trail Race"), "{race_text}");
    eprintln!(
        "Prompt 5 (analyze_race >60d): 1 call, {} bytes",
        race_text.len()
    );

    // 6. Raw discovery search (filters out POST & FIT downloads)
    let discover_search = service
        .call_tool(call_params(
            "discover_raw_data",
            serde_json::json!({ "limit": 20 }),
        ))
        .await
        .unwrap();
    assert_ne!(discover_search.is_error, Some(true));
    let discover_json = discover_search.structured_content.unwrap();
    let ops = discover_json["operations"].as_array().unwrap();
    let op_ids: Vec<&str> = ops
        .iter()
        .filter_map(|o| o["operation_id"].as_str())
        .collect();
    assert!(op_ids.contains(&"getAthleteWeather"));
    assert!(op_ids.contains(&"listAthleteRoutes"));
    assert!(!op_ids.contains(&"createEvent"));
    assert!(!op_ids.contains(&"downloadActivityFitFile"));

    // 7. Raw discovery inspect ($ref response_fields + secret stripping)
    let discover_inspect = service
        .call_tool(call_params(
            "discover_raw_data",
            serde_json::json!({ "operation_id": "getAthleteWeather" }),
        ))
        .await
        .unwrap();
    assert_ne!(discover_inspect.is_error, Some(true));
    let inspect_json = discover_inspect.structured_content.unwrap();
    let fields: Vec<&str> = inspect_json["operation"]["response_fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(fields.contains(&"temp_c"));
    assert!(!fields.contains(&"icu_api_key"));
    assert!(!fields.contains(&"shareToken"));

    // 8. Raw query with dotted field projection + secret redaction
    let weather_query = service
        .call_tool(call_params(
            "query_raw_data",
            serde_json::json!({
                "operation_id": "getAthleteWeather",
                "fields": ["temp_c", "gear.name", "icu_api_key", "shareToken"]
            }),
        ))
        .await
        .unwrap();
    assert_ne!(weather_query.is_error, Some(true));
    let weather_json = weather_query.structured_content.unwrap();
    assert_eq!(weather_json["data"]["temp_c"], 19.5);
    assert_eq!(weather_json["data"]["gear"]["name"], "Tarmac SL8");
    assert!(weather_json["data"].get("icu_api_key").is_none());
    assert!(weather_json["data"].get("shareToken").is_none());
    assert!(weather_json["data"].get("raw_blob").is_none());
    eprintln!(
        "Prompt 8 (query_raw_data projected): {} bytes",
        serde_json::to_string(&weather_json).unwrap().len()
    );

    // 9. Raw query array pagination
    let routes_page = service
        .call_tool(call_params(
            "query_raw_data",
            serde_json::json!({
                "operation_id": "listAthleteRoutes",
                "fields": ["id", "name"],
                "offset": 1,
                "limit": 2
            }),
        ))
        .await
        .unwrap();
    assert_ne!(routes_page.is_error, Some(true));
    let routes_json = routes_page.structured_content.unwrap();
    assert_eq!(routes_json["meta"]["total_items"], 4);
    assert_eq!(routes_json["meta"]["returned_items"], 2);
    assert_eq!(routes_json["meta"]["has_more"], true);
    assert_eq!(routes_json["meta"]["next_offset"], 3);
    assert_eq!(routes_json["data"][0]["name"], "Col Climb");

    // 10. Raw query guardrails: write denial, binary denial, non-JSON ext, >48 KB cap
    let denied_write = service
        .call_tool(call_params(
            "query_raw_data",
            serde_json::json!({ "operation_id": "createEvent" }),
        ))
        .await
        .unwrap();
    assert_eq!(denied_write.is_error, Some(true));
    assert_eq!(
        denied_write.structured_content.unwrap()["error"],
        "write_operation_denied"
    );

    let denied_binary = service
        .call_tool(call_params(
            "query_raw_data",
            serde_json::json!({
                "operation_id": "downloadActivityFitFile",
                "params": { "id": "act-hist-1" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(denied_binary.is_error, Some(true));
    assert_eq!(
        denied_binary.structured_content.unwrap()["error"],
        "binary_download_denied"
    );

    let denied_ext = service
        .call_tool(call_params(
            "query_raw_data",
            serde_json::json!({
                "operation_id": "getActivityStreamsRaw",
                "params": { "id": "act-huge", "ext": ".csv" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(denied_ext.is_error, Some(true));
    let denied_ext_json = denied_ext.structured_content.unwrap();
    assert_eq!(denied_ext_json["error"], "invalid_params");
    assert!(
        denied_ext_json["message"]
            .as_str()
            .unwrap_or_default()
            .contains("only permits JSON"),
        "{denied_ext_json}"
    );

    let too_large = service
        .call_tool(call_params(
            "query_raw_data",
            serde_json::json!({
                "operation_id": "getActivityStreamsRaw",
                "params": { "id": "act-huge" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(too_large.is_error, Some(true));
    let too_large_json = too_large.structured_content.unwrap();
    assert_eq!(too_large_json["error"], "response_too_large");
    assert!(too_large_json["sample_keys"].as_array().unwrap().len() >= 2);

    service.cancel().await.unwrap();
    server_task.abort();
}
