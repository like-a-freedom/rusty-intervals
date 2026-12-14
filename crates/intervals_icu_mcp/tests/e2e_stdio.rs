use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams, ResourceContents};
use rmcp::transport::TokioChildProcess;
use serde_json::json;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;

use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

fn stdio_command(db: &std::path::Path, base_url: &str, athlete: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_intervals_icu_mcp"));
    command
        .env("MCP_STATE_DB_PATH", db)
        .env("MCP_STATE_ENCRYPTION_KEY", "11".repeat(32))
        .env("INTERVALS_ICU_BASE_URL", base_url)
        .env("INTERVALS_ICU_ATHLETE_ID", athlete)
        .env("INTERVALS_ICU_API_KEY", "test-key")
        .env("MCP_TRANSPORT", "stdio")
        .env("RUST_LOG", "error")
        .env_remove("MCP_TOKEN_REGISTRY_PATH")
        .env_remove("INTERVALS_ICU_OPENAPI_SPEC")
        .env_remove("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED");
    command
}

async fn mount_empty_period(upstream: &MockServer) {
    for endpoint in ["activities", "events", "wellness"] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/athlete/i111/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(upstream)
            .await;
    }
}

#[tokio::test]
async fn stdio_reads_assigned_plan_as_opt_in_context_without_calendar_writes() {
    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    mount_empty_period(&upstream).await;
    let transport = TokioChildProcess::new(stdio_command(
        &state.path().join("state.sqlite3"),
        &upstream.uri(),
        "i111",
    ))
    .unwrap();
    let service = ().serve(transport).await.unwrap();
    let call = |include: bool| {
        let mut args = json!({
            "target_type": "period", "period_start": "2026-12-01", "period_end": "2026-12-10"
        });
        if include {
            args["include_plan_context"] = json!(true);
        }
        service.call_tool(
            CallToolRequestParams::new("analyze_training")
                .with_arguments(args.as_object().unwrap().clone()),
        )
    };
    assert!(
        call(false).await.unwrap().structured_content.unwrap()["metadata"]["plan_assignment"]
            .is_null()
    );
    assert!(
        !upstream.received_requests().await.unwrap().iter().any(|r| r
            .url
            .path()
            .ends_with("/training-plan")
            || r.url.path().contains("/folders"))
    );

    for (response, expected) in [
        (ResponseTemplate::new(200).set_body_json(json!({
            "athlete_id": "i111", "training_plan_id": 42, "training_plan_start_date": "2026-12-06",
            "training_plan": {"id":42, "name":"Winter base","shareToken":"private-fixture"}
        })), "assigned"),
        (ResponseTemplate::new(200).set_body_json(json!({"athlete_id":"i111","training_plan_id":null})), "not_assigned"),
        (ResponseTemplate::new(403), "unavailable"),
    ] {
        let _mount = Mock::given(method("GET"))
            .and(path("/api/v1/athlete/i111/training-plan"))
            .respond_with(response)
            .expect(1)
            .mount_as_scoped(&upstream)
            .await;
        let result = call(true).await.unwrap().structured_content.unwrap();
        let assignment = &result["metadata"]["plan_assignment"];
        assert_eq!(assignment["status"], expected);
        if expected == "assigned" {
            assert_eq!(assignment["plan_id"], 42);
            assert_eq!(assignment["name"], "Winter base");
            assert!(!result.to_string().contains("private-fixture"));
            assert!(analysis_narrative(&result).contains("does not establish the workout planned for a specific day"));
        }
    }
    assert!(
        upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == wiremock::http::Method::GET)
    );
    service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_reads_only_the_requested_folder_and_reports_legacy_source() {
    for dynamic in [false, true] {
        let state = tempfile::tempdir().unwrap();
        let upstream = MockServer::start().await;
        mount_empty_period(&upstream).await;
        let mut command =
            stdio_command(&state.path().join("state.sqlite3"), &upstream.uri(), "i111");
        if dynamic {
            let spec = include_str!("fixtures/intervals-icu-workout-openapi-2026-12-10.json")
                .replace(
                    "/api/v1/athlete/{id}/folders/{folderId}/workouts",
                    "/api/v1/athlete/{id}/contract-probe/folders/{folderId}/workouts",
                );
            configure_dynamic_spec(&mut command, state.path(), &spec);
        }
        let service = ().serve(TokioChildProcess::new(command).unwrap()).await.unwrap();
        let tools = service.list_all_tools().await.unwrap();
        let analysis = tools.iter().find(|t| t.name == "analyze_training").unwrap();

        for (folder_id, response) in [
            (
                42,
                ResponseTemplate::new(200).set_body_json(json!([
                    {"id":101,"name":"Tempo","type":"Run","folder_id":42,"moving_time":2400},
                    {"id":202,"name":"Not in this folder","type":"Run","folder_id":43}
                ])),
            ),
            (
                43,
                ResponseTemplate::new(200)
                    .set_body_json(json!([{"id":202,"name":"Easy","folder_id":43}])),
            ),
            (44, ResponseTemplate::new(200).set_body_json(json!([]))),
            (45, ResponseTemplate::new(404)),
            (46, ResponseTemplate::new(403)),
            (47, ResponseTemplate::new(404)),
            (
                48,
                ResponseTemplate::new(200).set_body_json(json!([
                    {"id":101,"name":"Wrong folder","folder_id":42}
                ])),
            ),
            (
                49,
                ResponseTemplate::new(200).set_body_json(
                    (1..=21)
                        .map(|id| json!({"id":id,"name":"Workout","folder_id":49}))
                        .collect::<Vec<_>>(),
                ),
            ),
        ] {
            let prefix = if dynamic { "/contract-probe" } else { "" };
            Mock::given(method("GET"))
                .and(path(format!(
                    "/api/v1/athlete/i111{prefix}/folders/{folder_id}/workouts"
                )))
                .respond_with(response)
                .expect(1)
                .mount(&upstream)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/api/v1/athlete/i111/folders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id":45,"name":"Old folder","type":"FOLDER","children":[{"id":303,"name":"Legacy workout","type":"Ride"}]},
                {"id":47,"name":"Incomplete legacy folder","type":"FOLDER","children":[],"num_workouts":3},
                {"id":304,"name":"Unrelated","type":"Run","folder_id":42}
            ])))
            .expect(2)
            .mount(&upstream)
            .await;

        for (folder_id, source, workouts) in [
            (42, Some("scoped_folder"), &[101][..]),
            (43, Some("scoped_folder"), &[202][..]),
            (44, Some("scoped_folder"), &[][..]),
            (45, Some("legacy_library"), &[303][..]),
            (46, None, &[][..]),
            (47, None, &[][..]),
            (48, None, &[][..]),
            (49, Some("scoped_folder"), &(1..=20).collect::<Vec<_>>()[..]),
        ] {
            let args = json!({
                "target_type": "period", "period_start": "2026-12-01", "period_end": "2026-12-10",
                "library_folder_id": folder_id,
            });
            let result = service
                .call_tool(
                    CallToolRequestParams::new(analysis.name.clone())
                        .with_arguments(args.as_object().unwrap().clone()),
                )
                .await
                .unwrap()
                .structured_content
                .unwrap();
            let folder = &result["metadata"]["library_folder"];
            assert_eq!(folder["folder_id"], folder_id);
            assert_eq!(
                folder["status"],
                if source.is_some() {
                    "available"
                } else {
                    "unavailable"
                }
            );
            if let Some(source) = source {
                assert_eq!(folder["source"], source);
                let ids: Vec<_> = folder["workouts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|w| w["id"].as_i64().unwrap())
                    .collect();
                assert_eq!(ids, workouts);
                assert_eq!(folder["truncated"], folder_id == 49);
                if folder_id == 42 {
                    assert_eq!(folder["workouts"][0]["sport_type"], "Run");
                    assert_eq!(folder["workouts"][0]["duration_s"].as_f64(), Some(2400.0));
                }
                if folder_id == 49 {
                    assert_eq!(folder["workout_count"], 21);
                }
            }
        }
        assert_eq!(
            analysis.input_schema["properties"]["library_folder_id"]["type"],
            "integer"
        );
        let before_invalid = upstream.received_requests().await.unwrap().len();
        let invalid = json!({"target_type":"single","date":"2026-12-10","library_folder_id":42});
        let error = service
            .call_tool(
                CallToolRequestParams::new(analysis.name.clone())
                    .with_arguments(invalid.as_object().unwrap().clone()),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("only for period analysis"));
        assert_eq!(
            upstream.received_requests().await.unwrap().len(),
            before_invalid
        );
        assert!(
            upstream
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| r.method == wiremock::http::Method::GET)
        );
        service.cancel().await.unwrap();
    }
}

fn enable_dynamic_workout_fixture(command: &mut Command, state_dir: &std::path::Path) {
    let document = include_str!("fixtures/intervals-icu-workout-openapi-2026-12-10.json").replace(
        "/api/v1/activity/{id}/sft-analysis",
        "/contract-probe/api/v1/activity/{id}/sft-analysis",
    );
    configure_dynamic_spec(command, state_dir, &document);
}

fn configure_dynamic_spec(command: &mut Command, state_dir: &std::path::Path, document: &str) {
    let spec = state_dir.join("openapi.json");
    std::fs::write(&spec, document).unwrap();
    command.env("INTERVALS_ICU_OPENAPI_SPEC", spec);
    command.env("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED", "1");
}

#[tokio::test]
async fn stdio_plan_training_reports_assignment_even_when_calendar_conflict_prevents_writes() {
    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    for (endpoint, body) in [
        (
            "profile",
            json!({"athlete":{"id":"i111","name":"Test Athlete"}}),
        ),
        (
            "contract-probe/training-plan",
            json!({"training_plan_id":42,"training_plan":{"id":42,"name":"Winter base"}}),
        ),
        (
            "events",
            json!([{"id":91,"name":"Already on the calendar","category":"WORKOUT","start_date_local":"2026-12-10T09:00:00"}]),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/athlete/i111/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&upstream)
            .await;
    }
    let mut command = stdio_command(&state.path().join("state.sqlite3"), &upstream.uri(), "i111");
    // The alternate fixture route proves the opt-in adapter actually dispatched.
    let spec = include_str!("fixtures/intervals-icu-workout-openapi-2026-12-10.json").replace(
        "/api/v1/athlete/{id}/training-plan",
        "/api/v1/athlete/{id}/contract-probe/training-plan",
    );
    configure_dynamic_spec(&mut command, state.path(), &spec);
    let service = ().serve(TokioChildProcess::new(command).unwrap()).await.unwrap();
    let input = json!({
        "period_start":"2026-12-07","period_end":"2026-12-13",
        "adaptive":false,"idempotency_token":"planning-with-conflict"
    });
    let call = || {
        service.call_tool(
            CallToolRequestParams::new("plan_training")
                .with_arguments(input.as_object().unwrap().clone()),
        )
    };
    let report = call().await.unwrap().structured_content.unwrap();
    assert_eq!(report["metadata"]["plan_assignment"]["name"], "Winter base");
    assert!(analysis_narrative(&report).contains("Conflict Detected"));
    let original = upstream.received_requests().await.unwrap();
    assert!(
        original
            .iter()
            .all(|r| r.method == wiremock::http::Method::GET)
    );
    assert_eq!(
        original
            .iter()
            .filter(|r| r.url.path().ends_with("/training-plan"))
            .count(),
        1
    );
    let replay = call().await.unwrap().structured_content.unwrap();
    assert_eq!(
        replay["metadata"]["plan_assignment"],
        report["metadata"]["plan_assignment"]
    );
    let after_replay = upstream.received_requests().await.unwrap();
    assert_eq!(after_replay.len(), original.len() + 1);
    assert_eq!(
        after_replay.last().unwrap().url.path(),
        "/api/v1/athlete/i111/contract-probe/training-plan"
    );
    service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_journals_plan_writes_before_reading_optional_assignment_context() {
    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    for (endpoint, body) in [
        (
            "profile",
            json!({"athlete":{"id":"i111","name":"Test Athlete"}}),
        ),
        ("events", json!([])),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/athlete/i111/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v1/athlete/i111/events/bulk"))
        .respond_with(|request: &wiremock::Request| {
            let mut rows: Vec<serde_json::Value> = serde_json::from_slice(&request.body).unwrap();
            for (index, row) in rows.iter_mut().enumerate() {
                row["id"] = json!(101 + index);
            }
            ResponseTemplate::new(200).set_body_json(rows)
        })
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/training-plan"))
        .respond_with(ResponseTemplate::new(403))
        .expect(2)
        .mount(&upstream)
        .await;
    let service = ()
        .serve(
            TokioChildProcess::new(stdio_command(
                &state.path().join("state.sqlite3"),
                &upstream.uri(),
                "i111",
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    let input = json!({
        "period_start":"2026-12-07","period_end":"2026-12-13",
        "adaptive":false,"idempotency_token":"planning-with-context-failure"
    });
    for _ in 0..2 {
        let report = service
            .call_tool(
                CallToolRequestParams::new("plan_training")
                    .with_arguments(input.as_object().unwrap().clone()),
            )
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(report["metadata"]["events_created"], 4);
        assert_eq!(
            report["metadata"]["plan_assignment"]["status"],
            "unavailable"
        );
    }
    let requests = upstream.received_requests().await.unwrap();
    let receipts: Vec<_> = requests
        .iter()
        .filter_map(|r| {
            let route = r.url.path();
            (route.ends_with("/events/bulk") || route.ends_with("/training-plan")).then_some(route)
        })
        .collect();
    assert_eq!(
        receipts,
        [
            "/api/v1/athlete/i111/events/bulk",
            "/api/v1/athlete/i111/training-plan",
            "/api/v1/athlete/i111/training-plan",
        ]
    );
    service.cancel().await.unwrap();
}

fn mutation_call(token: &str) -> CallToolRequestParams {
    CallToolRequestParams::new("modify_training").with_arguments(
        serde_json::json!({
            "action": "create", "new_date": "2026-01-01", "new_name": "Run",
            "idempotency_token": token
        })
        .as_object()
        .unwrap()
        .clone(),
    )
}

async fn mount_create(upstream: &MockServer, athlete: &str) {
    Mock::given(method("POST"))
        .and(path(format!("/api/v1/athlete/{athlete}/events")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 123, "name": "Run", "category": "WORKOUT", "start_date_local": "2026-01-01"
        })))
        .expect(1)
        .mount(upstream)
        .await;
}

#[tokio::test]
async fn stdio_restarts_isolate_mutations_by_athlete_and_upstream() {
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("state.sqlite3");
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_create(&first, "i111").await;
    mount_create(&first, "i222").await;
    mount_create(&second, "i111").await;

    for (upstream, athlete) in [
        (&first, "i111"),
        (&first, "i111"),
        (&first, "i222"),
        (&second, "i111"),
    ] {
        let transport =
            TokioChildProcess::new(stdio_command(&db, &upstream.uri(), athlete)).unwrap();
        let service = ().serve(transport).await.unwrap();
        let result = service
            .call_tool(mutation_call("shared-key"))
            .await
            .unwrap();
        assert_ne!(result.is_error, Some(true));
        service.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn stdio_blocks_unscoped_sqlite_history_without_replaying_it() {
    use sha2::{Digest, Sha256};

    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("state.sqlite3");
    let upstream = MockServer::start().await;
    let transport = TokioChildProcess::new(stdio_command(&db, &upstream.uri(), "i111")).unwrap();
    ().serve(transport).await.unwrap().cancel().await.unwrap();

    {
        let connection = rusqlite::Connection::open(&db).unwrap();
        for (token, state) in [
            ("legacy-unknown", "unknown"),
            ("legacy-completed", "completed"),
        ] {
            // Storage key used by the unscoped STDIO router before this cutover.
            let prior_key = hex::encode(Sha256::digest(format!(r#"[null,null,"{token}"]"#)));
            let scope_hash = Sha256::digest(
                [
                    b"intervals-icu-mcp:operation-scope:v1\0".as_slice(),
                    prior_key.as_bytes(),
                ]
                .concat(),
            );
            let completed = state == "completed";
            connection.execute(
                "INSERT INTO idempotency_operations (scope_hash, fingerprint_hash, state, created_at,
                    expires_at, result_nonce, result_ciphertext) VALUES (?1, zeroblob(32), ?2, 0, ?3, ?4, ?5)",
                rusqlite::params![scope_hash.as_slice(), state, completed.then_some(i64::MAX), completed.then_some([0u8;12]), completed.then_some([0u8;16])],
            ).unwrap();
        }
    }

    let transport = TokioChildProcess::new(stdio_command(&db, &upstream.uri(), "i222")).unwrap();
    let service = ().serve(transport).await.unwrap();
    for token in ["legacy-unknown", "legacy-completed"] {
        let error = service.call_tool(mutation_call(token)).await.unwrap_err();
        assert!(error.to_string().contains("do not retry"), "{error}");
    }
    service.cancel().await.unwrap();
    assert!(
        upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method != wiremock::http::Method::POST)
    );
}

#[tokio::test]
async fn stdio_restart_blocks_a_mutation_interrupted_before_or_after_dispatch() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    for (tool, boundary_method, boundary_path, arguments, expected_writes) in [
        (
            "plan_training",
            "GET",
            "/api/v1/athlete/i111/profile",
            serde_json::json!({"period_start":"2026-01-01", "period_end":"2026-01-07", "adaptive":false, "idempotency_token":"interrupted"}),
            0,
        ),
        (
            "modify_training",
            "POST",
            "/api/v1/athlete/i111/events",
            serde_json::json!({"action":"create", "new_date":"2026-01-01", "new_name":"Run", "idempotency_token":"interrupted"}),
            1,
        ),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(method(boundary_method))
            .and(path(boundary_path))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(15)))
            .expect(1)
            .mount(&upstream)
            .await;

        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("state.sqlite3");
        let mut child = stdio_command(&db, &upstream.uri(), "i111")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n").await.unwrap();
        let initialized = tokio::time::timeout(Duration::from_secs(10), output.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            serde_json::from_str::<serde_json::Value>(&initialized)
                .unwrap()
                .get("result")
                .is_some(),
            "{initialized}"
        );
        input
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();
        let call = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":arguments}});
        input
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .any(|request| request.url.path() == boundary_path)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the server should reach the controlled boundary");
        child.kill().await.unwrap();
        drop(input);
        drop(output);

        let transport =
            TokioChildProcess::new(stdio_command(&db, &upstream.uri(), "i111")).unwrap();
        let service = ().serve(transport).await.unwrap();
        let retry =
            CallToolRequestParams::new(tool).with_arguments(arguments.as_object().unwrap().clone());
        let error = tokio::time::timeout(Duration::from_secs(5), service.call_tool(retry))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("unknown outcome"), "{error}");
        service.cancel().await.unwrap();
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method == wiremock::http::Method::POST)
                .count(),
            expected_writes
        );
    }
}

#[tokio::test]
async fn stdio_refuses_a_legacy_file_as_the_state_database() {
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("old-journal.json");
    let legacy = br#"[["legacy-key",{"result":{"content":[]}}]]"#;
    std::fs::write(&db, legacy).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    let result = stdio_command(&db, "http://127.0.0.1:1", "i111")
        .output()
        .await
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("durable state store"));
    assert_eq!(std::fs::read(&db).unwrap(), legacy);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(db).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}

#[tokio::test]
async fn e2e_stdio_lists_tools_and_calls_profile() {
    // Start a mock Intervals API
    let mock = MockServer::start().await;

    // Mock profile endpoint
    let profile_body = serde_json::json!({ "athlete": { "id": "ath123", "name": "Test Athlete" } });
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath123/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile_body))
        .mount(&mock)
        .await;

    // Mock activities endpoint
    let acts_body = serde_json::json!([ { "id": "act1", "name": "Run" } ]);
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath123/activities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(acts_body))
        .mount(&mock)
        .await;

    // The OpenAPI registry is private server state. It deliberately contains
    // operations that must never become client-visible MCP tools.
    let openapi = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "private test API", "version": "1" },
        "paths": {
            "/api/v1/raw-profile": {
                "get": {
                    "operationId": "rawGetProfile",
                    "responses": { "200": { "description": "ok" } }
                }
            },
            "/api/v1/raw-activities": {
                "get": {
                    "operationId": "rawListActivities",
                    "responses": { "200": { "description": "ok" } }
                }
            }
        }
    });
    Mock::given(method("GET"))
        .and(path("/api/v1/docs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openapi))
        .mount(&mock)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/raw-profile"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "sentinel": "raw-dispatch" })),
        )
        .mount(&mock)
        .await;

    // Spawn the server as a child process via TokioChildProcess transport.
    // Always use the prebuilt test binary to avoid expensive recompiles under coverage tools.
    // Prefer the prebuilt test binary; if missing, build once and use it to avoid re-running `cargo run` under coverage.
    let bin = std::env::var("CARGO_BIN_EXE_intervals_icu_mcp")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let manifest_dir = PathBuf::from(
                std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
            );
            let workspace_root = manifest_dir
                .parent()
                .and_then(|p| p.parent())
                .unwrap_or(&manifest_dir)
                .to_path_buf();
            let target_root = std::env::var("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| workspace_root.join("target"));

            let mut path = target_root.join("debug");
            path.push(if cfg!(windows) {
                "intervals_icu_mcp.exe"
            } else {
                "intervals_icu_mcp"
            });
            if !path.exists() {
                let status = std::process::Command::new("cargo")
                    .args([
                        "build",
                        "-p",
                        "intervals_icu_mcp",
                        "--bin",
                        "intervals_icu_mcp",
                        "--quiet",
                    ])
                    .status()
                    .expect("failed to build server binary");
                assert!(
                    status.success(),
                    "failed to build intervals_icu_mcp binary (status {status})"
                );
            }
            path
        });
    let state_dir = tempfile::tempdir().expect("create temporary state directory");
    let state_db_path = state_dir.path().join("mcp-state.sqlite3");
    let mut cmd = Command::new(bin);
    cmd.env("MCP_STATE_DB_PATH", state_db_path);
    cmd.env("MCP_STATE_ENCRYPTION_KEY", "11".repeat(32));
    cmd.env("INTERVALS_ICU_BASE_URL", mock.uri());
    cmd.env("INTERVALS_ICU_ATHLETE_ID", "ath123");
    cmd.env("INTERVALS_ICU_API_KEY", "tok");
    cmd.env("MCP_TRANSPORT", "stdio");
    // keep child stderr quieter to avoid stdio backpressure during long e2e runs
    cmd.env("RUST_LOG", "info");

    // `TokioChildProcess::new` takes the configured `Command`.
    // spawn with piped stderr so we can capture server logs on failure
    let (child, mut stderr_opt) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    let service = match ().serve(child).await {
        Ok(s) => s,
        Err(e) => {
            if let Some(ref mut stderr) = stderr_opt {
                use tokio::io::AsyncReadExt;
                let mut buf = String::new();
                let _ = stderr.read_to_string(&mut buf).await;
                eprintln!("child stderr:\n{}", buf);
            }
            panic!("serve failed: {e}");
        }
    };

    // Wait for server to initialize (retry instead of fixed sleep)
    for _ in 0..20 {
        if service.peer_info().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let peer_info = service.peer_info().expect("server should be initialized");
    assert!(
        peer_info.capabilities.tools.is_some(),
        "server initialize must advertise tool capability or MCP hosts may discover zero tools"
    );
    assert!(
        peer_info.capabilities.resources.is_some(),
        "server initialize must advertise resource capability"
    );

    // The public MCP contract is exactly the curated intent surface.
    let tools = match tokio::time::timeout(
        std::time::Duration::from_secs(20),
        service.list_tools(Default::default()),
    )
    .await
    {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            if let Some(ref mut stderr) = stderr_opt {
                use tokio::io::AsyncReadExt;
                let mut buf = String::new();
                let _ = stderr.read_to_string(&mut buf).await;
                eprintln!("child stderr after list_tools error:\n{}", buf);
            }
            panic!("list tools failed: {e}")
        }
        Err(_) => {
            if let Some(ref mut stderr) = stderr_opt {
                use tokio::io::AsyncReadExt;
                let mut buf = String::new();
                let _ = stderr.read_to_string(&mut buf).await;
                eprintln!("child stderr after list_tools timeout:\n{}", buf);
            }
            panic!("list tools timed out")
        }
    };
    let expected_tool_names = [
        "plan_training",
        "analyze_training",
        "modify_training",
        "compare_periods",
        "assess_recovery",
        "manage_profile",
        "manage_gear",
        "analyze_race",
        "track_progress",
        "annotate_activity",
        "discover_raw_data",
        "query_raw_data",
    ];

    let actual_names: std::collections::BTreeSet<String> = tools
        .tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    let expected_names = std::collections::BTreeSet::from_iter(
        expected_tool_names.iter().map(|name| (*name).to_string()),
    );
    assert_eq!(actual_names, expected_names);
    assert_eq!(tools.tools.len(), expected_tool_names.len());

    // Every public tool must carry complete input/output schemas, human-readable title, and annotations.
    for tool in &tools.tools {
        let title = tool
            .title
            .as_deref()
            .unwrap_or_else(|| panic!("{} should expose a title", tool.name));
        assert!(
            !title.trim().is_empty(),
            "{} title should be non-empty",
            tool.name
        );
        assert_ne!(
            title,
            tool.name.as_ref(),
            "{} title should be human-readable, not raw tool name",
            tool.name
        );
        let annotations = tool
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("{} should expose tool annotations", tool.name));
        if tool.name == "plan_training" {
            assert_eq!(
                annotations.idempotent_hint,
                Some(false),
                "bounded replay protection must not advertise unbounded idempotence"
            );
        }
        if tool.name == "annotate_activity" {
            assert_eq!(annotations.read_only_hint, Some(false));
            assert_eq!(annotations.destructive_hint, Some(true));
            assert_eq!(annotations.idempotent_hint, Some(false));
            assert_eq!(annotations.open_world_hint, Some(true));
        }
        assert!(
            annotations.read_only_hint.is_some()
                && annotations.destructive_hint.is_some()
                && annotations.idempotent_hint.is_some()
                && annotations.open_world_hint.is_some(),
            "{} annotations should set all 4 MCP hints: {annotations:?}",
            tool.name
        );

        assert!(
            !tool.input_schema.is_empty(),
            "{} should expose a non-empty input schema",
            tool.name
        );
        assert_eq!(
            tool.input_schema
                .get("type")
                .and_then(serde_json::Value::as_str),
            Some("object"),
            "{} input schema should be a JSON object schema",
            tool.name
        );
        assert!(
            tool.input_schema.contains_key("properties"),
            "{} input schema should include properties",
            tool.name
        );

        let output_schema = tool.output_schema.as_ref().unwrap_or_else(|| {
            panic!(
                "{} should expose an output schema to MCP clients",
                tool.name
            )
        });
        assert_eq!(
            output_schema
                .get("type")
                .and_then(serde_json::Value::as_str),
            Some("object"),
            "{} output schema should be a JSON object schema",
            tool.name
        );

        let output_properties = output_schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .unwrap_or_else(|| panic!("{} output schema should include properties", tool.name));
        match tool.name.as_ref() {
            "discover_raw_data" => {
                assert!(output_properties.contains_key("mode"));
                assert!(output_properties.contains_key("meta"));
            }
            "query_raw_data" => {
                assert!(output_properties.contains_key("operation_id"));
                assert!(output_properties.contains_key("data"));
                assert!(output_properties.contains_key("meta"));
            }
            _ => {
                assert!(
                    output_properties.contains_key("content"),
                    "{} output schema should expose content blocks",
                    tool.name
                );
                assert!(
                    output_properties.contains_key("suggestions"),
                    "{} output schema should expose suggestions",
                    tool.name
                );
                assert!(
                    output_properties.contains_key("next_actions"),
                    "{} output schema should expose next_actions",
                    tool.name
                );
            }
        }
    }

    // Raw OpenAPI operation ids must not bypass the public tool boundary.
    let raw_call = service
        .call_tool(CallToolRequestParams::new("rawGetProfile"))
        .await;
    assert!(
        raw_call.is_err(),
        "raw OpenAPI operation must not be an MCP tool"
    );
    assert!(
        raw_call.unwrap_err().to_string().contains("Unknown intent"),
        "the server must reject the raw name at the intent boundary"
    );
    let requests = mock.received_requests().await.unwrap_or_default();
    assert!(
        !requests
            .iter()
            .any(|request| request.url.path() == "/api/v1/raw-profile"),
        "unknown MCP tools must not dispatch raw upstream operations"
    );

    // Note: Full intent execution testing requires mock API endpoints for all internal calls
    // This test verifies the MCP layer exposes only the curated intents + read-only query seam
    // Integration tests in e2e_http.rs cover full intent execution with mocked APIs

    tokio::time::timeout(std::time::Duration::from_secs(10), service.cancel())
        .await
        .expect("cancel timeout")
        .expect("cancel");
}

#[tokio::test]
async fn e2e_stdio_respects_read_only_query_disabled_flag() {
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("state.sqlite3");
    let upstream = MockServer::start().await;

    let mut cmd = stdio_command(&db, &upstream.uri(), "ath123");
    cmd.env("MCP_READ_ONLY_QUERY_ENABLED", "false");
    let transport = TokioChildProcess::new(cmd).unwrap();
    let service = ().serve(transport).await.unwrap();

    let tools = service.list_tools(Default::default()).await.unwrap();
    let names: std::collections::BTreeSet<String> =
        tools.tools.iter().map(|t| t.name.to_string()).collect();
    assert_eq!(names.len(), 10);
    assert!(!names.contains("discover_raw_data"));
    assert!(!names.contains("query_raw_data"));

    let err = service
        .call_tool(CallToolRequestParams::new("discover_raw_data"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Unknown intent"), "{err}");

    service.cancel().await.unwrap();
}

#[tokio::test]
async fn e2e_stdio_discovers_and_queries_raw_data_with_redaction() {
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("state.sqlite3");
    let upstream = MockServer::start().await;

    let openapi = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Test API", "version": "1" },
        "paths": {
            "/api/v1/athlete/{id}/weather-forecast": {
                "get": {
                    "operationId": "getWeatherForecast",
                    "tags": ["Weather"],
                    "summary": "Get weather forecast",
                    "parameters": [
                        { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
                    ],
                    "responses": {
                        "200": {
                            "description": "ok",
                            "content": {
                                "*/*": {
                                    "schema": {
                                        "type": "object",
                                        "properties": {
                                            "temp": { "type": "number" },
                                            "wind_kph": { "type": "number" },
                                            "icu_api_key": { "type": "string" }
                                        }
                                    }
                                }
                            }
                        }
                    }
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
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath777/weather-forecast"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "temp": 18.5,
            "wind_kph": 12.0,
            "icu_api_key": "secret-leak-token",
            "extra_unused": "skip-me"
        })))
        .mount(&upstream)
        .await;

    let transport = TokioChildProcess::new(stdio_command(&db, &upstream.uri(), "ath777")).unwrap();
    let service = ().serve(transport).await.unwrap();

    let discovered = service
        .call_tool(
            CallToolRequestParams::new("discover_raw_data").with_arguments(
                serde_json::json!({ "query": "weather" })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .unwrap();
    assert_ne!(discovered.is_error, Some(true));
    let discovered_json = discovered.structured_content.unwrap();
    assert_eq!(discovered_json["mode"], "search");
    let ops = discovered_json["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0]["operation_id"], "getWeatherForecast");

    let queried = service
        .call_tool(
            CallToolRequestParams::new("query_raw_data").with_arguments(
                serde_json::json!({
                    "operation_id": "getWeatherForecast",
                    "fields": ["temp", "icu_api_key"]
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap();
    assert_ne!(queried.is_error, Some(true));
    let queried_json = queried.structured_content.unwrap();
    assert_eq!(queried_json["data"]["temp"], 18.5);
    assert!(queried_json["data"].get("icu_api_key").is_none());
    assert!(queried_json["data"].get("extra_unused").is_none());

    let denied_write = service
        .call_tool(
            CallToolRequestParams::new("query_raw_data").with_arguments(
                serde_json::json!({ "operation_id": "createEvent" })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(denied_write.is_error, Some(true));
    let denied_json = denied_write.structured_content.unwrap();
    assert_eq!(denied_json["error"], "write_operation_denied");

    service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_discovers_activity_streams_as_templates() {
    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    for (endpoint, payload) in [
        (
            "profile",
            serde_json::json!({"athlete": {"id": "i111", "name": "Test Athlete"}}),
        ),
        ("athlete-summary.json", serde_json::json!({"ctl": 42})),
        ("sport-settings", serde_json::json!([])),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/athlete/i111/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(payload))
            .expect(1)
            .mount(&upstream)
            .await;
    }
    let transport = TokioChildProcess::new(stdio_command(
        &state.path().join("state.sqlite3"),
        &upstream.uri(),
        "i111",
    ))
    .unwrap();
    let service = ().serve(transport).await.unwrap();

    let mut templates = service
        .list_resource_templates(None)
        .await
        .unwrap()
        .resource_templates;
    templates.sort_by(|a, b| a.uri_template.cmp(&b.uri_template));
    assert_eq!(
        templates
            .iter()
            .map(|template| template.uri_template.as_str())
            .collect::<Vec<_>>(),
        [
            "activity://{activity_id}/streams/hr",
            "activity://{activity_id}/streams/pace",
            "activity://{activity_id}/streams/power",
        ]
    );
    for template in templates {
        assert_eq!(template.mime_type.as_deref(), Some("application/json"));
    }

    let resources = service.list_resources(None).await.unwrap().resources;
    let profile_uri = "intervals-icu://athlete/profile";
    assert_eq!(
        resources
            .iter()
            .map(|resource| resource.uri.as_str())
            .collect::<Vec<_>>(),
        [
            profile_uri,
            "skill://intervals-analyze-training/SKILL.md",
            "skill://intervals-assess-recovery/SKILL.md",
            "skill://intervals-compare-periods/SKILL.md",
            "skill://intervals-analyze-race/SKILL.md",
            "skill://intervals-track-progress/SKILL.md",
            "skill://intervals-plan-training/SKILL.md",
            "skill://intervals-modify-training/SKILL.md",
            "skill://intervals-annotate-activity/SKILL.md",
            "skill://intervals-manage-profile/SKILL.md",
            "skill://intervals-manage-gear/SKILL.md",
            "skill://intervals-raw-data/SKILL.md",
        ]
    );
    let profile = service
        .read_resource(ReadResourceRequestParams::new(profile_uri))
        .await
        .unwrap();
    let [ResourceContents::TextResourceContents { uri, text, .. }] = profile.contents.as_slice()
    else {
        panic!("expected one text resource, got {profile:?}");
    };
    assert_eq!(uri, profile_uri);
    let payload: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["profile"]["id"], "i111");
    assert_eq!(payload["fitness"]["ctl"], 42);
    service.cancel().await.unwrap();
}

struct WorkoutMcp {
    service: rmcp::service::RunningService<rmcp::RoleClient, ()>,
    upstream: MockServer,
    tool: rmcp::model::Tool,
    _state: tempfile::TempDir,
}

#[tokio::test]
async fn stdio_hidden_activity_without_interval_bounds_does_not_invent_evidence() {
    let mcp = WorkoutMcp::start_with_intervals(json!({
        "icu_intervals":[{"moving_time":120,"average_watts":200}]
    }))
    .await;
    let _detail = Mock::given(method("GET"))
        .and(path("/api/v1/activity/i123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"i123","source":"STRAVA","_note":"Activity details hidden"
        })))
        .with_priority(1)
        .expect(2)
        .mount_as_scoped(&mcp.upstream)
        .await;
    let intervals = mcp.analyze().await;
    assert!(!intervals.to_string().contains("work intervals"));
    let detailed = mcp
        .call(json!({
            "target_type":"single","activity_id":"i123","analysis_type":"detailed"
        }))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert!(detailed["metadata"]["workout_evidence"].is_null());
    assert!(
        mcp.upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| !request.url.path().ends_with("/sft-analysis"))
    );
    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_reports_recorded_strength_and_conditional_submax_evidence() {
    for dynamic in [false, true] {
        let ordinary =
            WorkoutMcp::start_with_workout_fixture(json!([]), None, false, dynamic).await;
        let result = ordinary
            .call(json!({
                "target_type": "single", "activity_id": "i123", "analysis_type": "detailed"
            }))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert!(result["metadata"]["workout_evidence"].is_null());
        ordinary.service.cancel().await.unwrap();

        for (marker, expected, reply) in [
            (json!({"type":"NONE"}), None, None),
            (json!({"type":"POWER","ignore":true}), Some("ignored"), None),
            (json!({"type":"POWER","duration":360}), Some("unavailable"), Some(ResponseTemplate::new(403))),
            (json!({"type":"POWER","duration":360}), Some("INSUFFICIENT_DATA"),
                Some(ResponseTemplate::new(200).set_body_json(json!({
                    "status":"INSUFFICIENT_DATA", "baselineTests":0,
                    "reasons":[{"indicator":"NEUTRAL","text":"No comparable tests. Wellness history is insufficient."}]
                })))),
            (json!({"type":"PACE","duration":360}), Some("WITHIN_NOISE"),
                Some(ResponseTemplate::new(200).set_body_json(json!({
                    "status":"WITHIN_NOISE", "baselineTests":4, "reasons":[{"indicator":"NEUTRAL","text":"Change is within normal test variability."}]
                })))),
        ] {
        let mcp = WorkoutMcp::start_with_workout_fixture(json!([]), None, false, dynamic).await;
            let call = |analysis_type: &str| {
                mcp.call(json!({
                    "target_type": "single", "activity_id": "i123", "analysis_type": analysis_type
                }))
            };
            let _detail = Mock::given(method("GET")).and(path("/api/v1/activity/i123"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id":"i123","type":"WeightTraining","moving_time":1920,"submax_fatigue_test":marker,
                    "strength":{"exercises":[{"name":"Squat","measure":"weight_reps","sets":[
                        {"type":"warmup","kg":20,"reps":8},{"type":"normal","kg":50,"reps":6,"rpe":7.5}
                    ]},{"name":"Carry","measure":"weight_distance","per_side":true,"sets":[
                        {"type":"normal","kg":16,"meters":40,"seconds":30}
                    ]}]}
                }))).with_priority(1).expect(2).mount_as_scoped(&mcp.upstream).await;
            let _sft = Mock::given(method("GET"))
                .and(path(if dynamic { "/contract-probe/api/v1/activity/i123/sft-analysis" } else { "/api/v1/activity/i123/sft-analysis" }))
                .respond_with(reply.clone().unwrap_or_else(|| ResponseTemplate::new(500)))
                .expect(u64::from(reply.is_some()))
                .mount_as_scoped(&mcp.upstream).await;
            let summary = call("summary").await.unwrap().structured_content.unwrap();
            assert!(summary["metadata"]["workout_evidence"].is_null());
            let detail = call("detailed").await.unwrap().structured_content.unwrap();
            let evidence = &detail["metadata"]["workout_evidence"];
            let exercises = &evidence["strength"]["exercises"];
            assert_eq!(exercises[0]["sets"][0]["type"], "warmup");
            assert_eq!(exercises[0]["sets"][0]["kg"].as_f64(), Some(20.0));
            assert!(exercises[0]["sets"][0].get("rpe").is_none());
            assert_eq!(exercises[0]["sets"][1]["rpe"].as_f64(), Some(7.5));
            assert_eq!(exercises[1]["sets"][0]["meters"].as_f64(), Some(40.0));
            assert_eq!(exercises[1]["sets"][0]["seconds"], 30);
            assert_eq!(exercises[1]["per_side"], true);
            match expected {
                Some(status) => assert_eq!(evidence["submax_test"]["status"], status, "{evidence} for {marker} (dynamic={dynamic})"),
                None => assert!(evidence.get("submax_test").is_none()),
            }
            if expected == Some("INSUFFICIENT_DATA") {
                assert!(evidence["submax_test"]["reasons"].to_string().contains("No comparable tests"));
                assert!(analysis_narrative(&detail).contains("Wellness history is insufficient"));
            }
            assert!(
                mcp.upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .all(|r| r.method == wiremock::http::Method::GET)
            );
            mcp.service.cancel().await.unwrap();
        }
    }
}

impl WorkoutMcp {
    async fn start() -> Self {
        Self::start_with_intervals(json!([
            {"start_index": 0, "end_index": 2398, "moving_time": 2399, "average_speed": 2.7}
        ]))
        .await
    }

    async fn start_with_intervals(intervals: serde_json::Value) -> Self {
        Self::start_with_activity(intervals, None).await
    }

    async fn start_with_activity(
        intervals: serde_json::Value,
        paired_event_id: Option<i32>,
    ) -> Self {
        Self::start_with_workout_fixture(intervals, paired_event_id, false, false).await
    }

    async fn start_with_workout_fixture(
        intervals: serde_json::Value,
        paired_event_id: Option<i32>,
        multiple: bool,
        dynamic: bool,
    ) -> Self {
        let state = tempfile::tempdir().unwrap();
        let upstream = MockServer::start().await;
        let activity = json!({
            "id": "i123", "name": "4 x 2 min", "type": "VirtualRun",
            "start_date_local": "2026-12-10T09:00:00", "elapsed_time": 2399,
            "paired_event_id": paired_event_id
        });
        let day = if multiple {
            json!([activity, {
                "id": "i124", "name": "Easy Ride", "type": "Ride",
                "start_date_local": "2026-12-10T18:00:00"
            }])
        } else {
            json!([activity])
        };
        Mock::given(method("GET"))
            .and(path("/api/v1/athlete/i111/activities"))
            .and(wiremock::matchers::query_param(
                "oldest",
                "2026-12-10T00:00:00",
            ))
            .and(wiremock::matchers::query_param(
                "newest",
                "2026-12-10T23:59:59.999",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(day))
            .mount(&upstream)
            .await;
        for (endpoint, payload) in [
            ("/api/v1/athlete/i111/activities/i123", json!([activity])),
            ("/api/v1/activity/i123", activity),
            ("/api/v1/activity/i123/intervals", intervals),
        ] {
            Mock::given(method("GET"))
                .and(path(endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_json(payload))
                .mount(&upstream)
                .await;
        }

        let mut command =
            stdio_command(&state.path().join("state.sqlite3"), &upstream.uri(), "i111");
        if dynamic {
            enable_dynamic_workout_fixture(&mut command, state.path());
        }
        let transport = TokioChildProcess::new(command).unwrap();
        let service = ().serve(transport).await.unwrap();
        let tool = service
            .list_all_tools()
            .await
            .unwrap()
            .into_iter()
            .find(|tool| tool.name == "analyze_training")
            .expect("public workout analysis intent");
        Self {
            service,
            upstream,
            tool,
            _state: state,
        }
    }

    async fn call(
        &self,
        args: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ServiceError> {
        self.service
            .call_tool(
                CallToolRequestParams::new(self.tool.name.clone())
                    .with_arguments(args.as_object().unwrap().clone()),
            )
            .await
    }

    async fn analyze(&self) -> serde_json::Value {
        self.call(json!({
            "target_type": "single", "analysis_type": "intervals", "date": "2026-12-10"
        }))
        .await
        .unwrap()
        .structured_content
        .expect("interval response in structuredContent")
    }

    async fn window(&self, start: i32, end: i32) -> serde_json::Value {
        self.call(window_args(start, end))
            .await
            .unwrap()
            .structured_content
            .expect("window response in structuredContent")
    }
}

fn window_args(start: i32, end: i32) -> serde_json::Value {
    json!({
        "target_type": "single", "analysis_type": "streams", "date": "2026-12-10",
        "stream_start_s": start, "stream_end_s": end
    })
}

fn stream_mock(streams: serde_json::Value) -> Mock {
    Mock::given(method("GET"))
        .and(path("/api/v1/activity/i123/streams"))
        .respond_with(ResponseTemplate::new(200).set_body_json(streams))
}

fn four_repeat_stream() -> (Vec<i32>, Vec<Option<f64>>, Vec<i32>) {
    let time: Vec<i32> = (0..2399).collect();
    let (speed, heart_rate): (Vec<_>, Vec<_>) = time
        .iter()
        .map(|&t| {
            let work = [600, 840, 1080, 1320]
                .into_iter()
                .any(|start| (start..start + 120).contains(&t));
            (
                (t != 100).then_some(if work { 4.0 } else { 2.4 }),
                if work { 165 } else { 132 },
            )
        })
        .unzip();
    (time, speed, heart_rate)
}

#[tokio::test]
async fn stdio_distinguishes_ambiguous_historical_plans_from_a_confirmed_event() {
    let mcp = WorkoutMcp::start().await;
    Mock::given(method("GET")).and(path("/api/v1/athlete/i111/events"))
        .and(wiremock::matchers::query_param("oldest", "2026-12-10"))
        .and(wiremock::matchers::query_param("newest", "2026-12-10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id":41,"start_date_local":"2026-12-10T07:00:00","name":"Repeated title","category":"WORKOUT"},
            {"id":42,"start_date_local":"2026-12-10T09:00:00","name":"Repeated title","category":"WORKOUT"},
            {"id":43,"start_date_local":"2026-12-11T09:00:00","name":"Repeated title","category":"WORKOUT"}
        ]))).expect(1).mount(&mcp.upstream).await;
    Mock::given(method("GET")).and(path("/api/v1/athlete/i111/events/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":42,"start_date_local":"2026-12-10T09:00:00","name":"Repeated title","category":"WORKOUT"
        }))).expect(1).mount(&mcp.upstream).await;
    let mut args = json!({
        "target_type":"single","date":"2026-12-10","analysis_type":"detailed","compare_with_plan":true
    });
    let response = mcp
        .call(args.clone())
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(
        response["metadata"]["plan_comparison"]["matching"]["status"],
        "ambiguous"
    );
    assert_eq!(
        response["metadata"]["plan_comparison"]["matching"]["candidate_count"],
        2
    );
    assert!(
        response["next_actions"]
            .to_string()
            .contains("planned_event_id")
    );
    args["planned_event_id"] = json!(42);
    let response = mcp
        .call(args.clone())
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(
        response["metadata"]["plan_comparison"]["matching"]["status"],
        "selected"
    );
    assert_eq!(
        response["metadata"]["plan_comparison"]["coverage"],
        "targets_unavailable"
    );
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/events/43"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&mcp.upstream)
        .await;
    args["planned_event_id"] = json!(43);
    let response = mcp.call(args).await.unwrap().structured_content.unwrap();
    let matching = &response["metadata"]["plan_comparison"]["matching"];
    assert_eq!(matching["status"], "unavailable");
    assert_eq!(matching["event_id"], "43");
    let actions = response["next_actions"].to_string();
    assert!(actions.contains("planned_event_id 43"));
    assert!(actions.contains("analysis_type 'detailed'"));
    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_replays_threshold_only_and_blocks_an_unavailable_history_apply() {
    let mcp = WorkoutMcp::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/docs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"paths": {}})))
        .mount(&mcp.upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/sport-settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id":12,"types":["Run"],"threshold_aet_hr":150,"lthr":170}
        ])))
        .mount(&mcp.upstream)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/athlete/i111/sport-settings/12"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&mcp.upstream)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/athlete/i111/sport-settings/12/apply"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&mcp.upstream)
        .await;
    let call = |input: serde_json::Value| {
        mcp.service.call_tool(
            CallToolRequestParams::new("manage_profile")
                .with_arguments(input.as_object().unwrap().clone()),
        )
    };
    let mut input = json!({
        "action":"update_thresholds","new_aet_hr":155,"new_lt_hr":175,"idempotency_token":"apply-history"
    });
    let mut invalid = input.clone();
    invalid["new_aet_hr"] = json!(0);
    assert!(
        call(invalid)
            .await
            .unwrap_err()
            .to_string()
            .contains("positive integer")
    );
    let mut preview = input.clone();
    preview["dry_run"] = json!(true);
    assert!(
        call(preview)
            .await
            .unwrap_err()
            .to_string()
            .contains("dry_run is not supported")
    );
    let blocked = call(input.clone())
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert!(analysis_narrative(&blocked).contains("No thresholds were changed"));
    assert_eq!(
        blocked["metadata"]["threshold_update"]["history_apply"],
        "unavailable"
    );
    input["apply_to_activities"] = json!(false);
    input["idempotency_token"] = json!("thresholds-only");
    let first = call(input.clone())
        .await
        .unwrap()
        .structured_content
        .unwrap();
    let replay = call(input).await.unwrap().structured_content.unwrap();
    assert!(analysis_narrative(&first).contains("Apply to history: No"));
    assert_eq!(
        first["metadata"]["threshold_update"]["thresholds_updated"],
        true
    );
    assert_eq!(first["content"], replay["content"]);
    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_distinguishes_confirmed_and_uncertain_history_apply() {
    let mcp = WorkoutMcp::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/docs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "paths": {"/api/v1/athlete/{athleteId}/sport-settings/{id}/apply": {
                "put": {"operationId": "applyToActivities"}
            }}
        })))
        .expect(2)
        .mount(&mcp.upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/sport-settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id":12,"types":["Run"],"threshold_aet_hr":150,"lthr":170}
        ])))
        .mount(&mcp.upstream)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/athlete/i111/sport-settings/12"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(2)
        .mount(&mcp.upstream)
        .await;

    for (token, apply_result) in [
        (
            "confirmed",
            ResponseTemplate::new(200).set_body_json(json!({})),
        ),
        // A successful HTTP status with a broken body leaves the write outcome unknown.
        ("uncertain", ResponseTemplate::new(200).set_body_string("{")),
    ] {
        let _apply = Mock::given(method("PUT"))
            .and(path("/api/v1/athlete/i111/sport-settings/12/apply"))
            .respond_with(apply_result)
            .expect(1)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let call = || {
            let args = json!({
                "action":"update_thresholds","new_aet_hr":155,"new_lt_hr":175,"idempotency_token":token
            });
            mcp.service.call_tool(
                CallToolRequestParams::new("manage_profile")
                    .with_arguments(args.as_object().unwrap().clone()),
            )
        };
        let first = call().await;
        let replay = call().await;
        if token == "confirmed" {
            let first = first.unwrap().structured_content.unwrap();
            let replay = replay.unwrap().structured_content.unwrap();
            assert_eq!(
                first["metadata"]["threshold_update"]["history_apply"],
                "applied"
            );
            assert_eq!(first["content"], replay["content"]);
        } else {
            let initial_error = first.unwrap_err().to_string();
            assert!(
                initial_error.contains("Thresholds were updated"),
                "{initial_error}"
            );
            assert!(
                initial_error.contains("could not be confirmed"),
                "{initial_error}"
            );
            assert!(initial_error.contains("Do not retry"), "{initial_error}");
            let replay_error = replay.unwrap_err().to_string();
            assert!(replay_error.contains("unknown outcome"), "{replay_error}");
            assert!(replay_error.contains("do not retry"), "{replay_error}");
        }
    }

    let requests = mcp.upstream.received_requests().await.unwrap();
    let writes: Vec<_> = requests
        .iter()
        .filter(|request| request.method == wiremock::http::Method::PUT)
        .map(|request| request.url.path())
        .collect();
    let update = "/api/v1/athlete/i111/sport-settings/12";
    let apply = "/api/v1/athlete/i111/sport-settings/12/apply";
    assert_eq!(writes, [update, apply, update, apply]);
    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_compares_recorded_efforts_with_the_paired_historical_event() {
    let mcp = WorkoutMcp::start_with_activity(json!([]), Some(42)).await;
    let (time, mut speed, heart_rate) = four_repeat_stream();
    speed[1320..1440].fill(Some(3.75));
    stream_mock(json!({"time":time,"velocity_smooth":speed,"heartrate":heart_rate}))
        .expect(2)
        .mount(&mcp.upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/events"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&mcp.upstream)
        .await;
    for effort_duration in [120, 30] {
        let _planned = Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/events/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 42, "name": "4 x 2 min plan", "start_date_local": "2026-12-10T08:30:00",
            "workout_doc": {"steps": [
                {"duration": 1200, "pace":{"units":"secs/km","value":375}},
                {"reps":4,"steps":[
                    {"duration":effort_duration,"pace":{"units":"secs/km","start":245,"end":255}},
                    {"duration":120,"pace":{"units":"secs/km","value":400}}
                ]}
            ]}
        })))
        .expect(1)
        .mount_as_scoped(&mcp.upstream)
        .await;
        let result = mcp.call(json!({
        "target_type":"single","date":"2026-12-10","analysis_type":"intervals","compare_with_plan":true
    })).await.unwrap().structured_content.unwrap();
        let plan = &result["metadata"]["plan_comparison"];
        assert_eq!(plan["matching"]["status"], "paired");
        assert_eq!(plan["matching"]["event"]["id"], "42");
        assert_eq!(plan["planned_set"]["repetitions"], 4);
        if effort_duration == 120 {
            assert_eq!(plan["observed_efforts"][0]["in_target_range"], true);
            assert_eq!(plan["observed_efforts"][3]["in_target_range"], false);
            assert!(analysis_narrative(&result).contains("4 × 120 s"));
        } else {
            assert_eq!(plan["coverage"], "efforts_unmatched");
            assert_eq!(
                plan["observed_efforts"][0]["planned_effort"],
                serde_json::Value::Null
            );
            assert_eq!(
                plan["observed_efforts"][0]["in_target_range"],
                serde_json::Value::Null
            );
            assert!(analysis_narrative(&result).contains("could not be associated confidently"));
        }
    }
    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_preserves_observed_repeats_when_calendar_evidence_is_unavailable() {
    let mcp = WorkoutMcp::start_with_activity(json!([]), Some(42)).await;
    let (time, speed, heart_rate) = four_repeat_stream();
    stream_mock(json!({"time":time,"velocity_smooth":speed,"heartrate":heart_rate}))
        .expect(1)
        .mount(&mcp.upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/events/42"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&mcp.upstream)
        .await;
    let result = mcp.call(json!({
        "target_type":"single","date":"2026-12-10","analysis_type":"intervals","compare_with_plan":true
    })).await.unwrap().structured_content.unwrap();
    assert_four_repeats(&result);
    let plan = &result["metadata"]["plan_comparison"];
    assert_eq!(plan["matching"]["status"], "unavailable");
    assert_eq!(plan["coverage"], "targets_unavailable");
    assert_eq!(
        plan["observed_efforts"][0]["in_target_range"],
        serde_json::Value::Null
    );
    let actions = result["next_actions"].to_string();
    assert!(actions.contains("calendar is reachable again"));
    assert!(actions.contains("stream_start_s 600"));
    assert_eq!(plan["activity_id"], "i123");
    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_discovers_candidates_compares_the_selected_workout_and_reads_its_evidence() {
    for dynamic in [false, true] {
        let mcp = WorkoutMcp::start_with_workout_fixture(json!([]), Some(42), true, dynamic).await;
        assert_eq!(
            mcp.tool.input_schema["properties"]["activity_id"]["type"],
            "string"
        );
        assert_eq!(
            mcp.tool.input_schema["properties"]["compare_with_plan"]["type"],
            "boolean"
        );

        let (time, speed, heart_rate) = four_repeat_stream();
        stream_mock(json!({"time":time,"velocity_smooth":speed,"heartrate":heart_rate}))
            .expect(3)
            .mount(&mcp.upstream)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/athlete/i111/events/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 42, "name": "4 x 2 min plan", "start_date_local": "2026-12-10T08:30:00",
                "workout_doc": {"steps": [{"reps":4,"steps":[
                    {"duration":120,"pace":{"units":"secs/km","start":245,"end":255}},
                    {"duration":120,"pace":{"units":"secs/km","value":400}}
                ]}]}
            })))
            .expect(1)
            .mount(&mcp.upstream)
            .await;
        let results = mcp.analyze().await;
        let candidates = &results["metadata"]["activity_candidates"];
        assert_eq!(candidates.as_array().unwrap().len(), 2);
        assert_eq!(
            candidates[0],
            json!({
                "activity_id":"i123","name":"4 x 2 min","local_start":"2026-12-10T09:00:00","sport_type":"VirtualRun"
            })
        );
        assert_eq!(candidates[1]["sport_type"], "Ride");
        assert!(results["next_actions"].to_string().contains("activity_id"));
        let selected = &candidates[0]["activity_id"];
        assert_eq!(
            mcp.tool.input_schema["properties"]["activity_id"]["pattern"],
            "^[A-Za-z0-9._~-]+$"
        );
        assert!(
            mcp.call(json!({
                "target_type":"single","activity_id":"i123,i124","analysis_type":"intervals"
            }))
            .await
            .unwrap_err()
            .to_string()
            .contains("one recorded activity ID")
        );
        assert!(
            mcp.call(json!({
                "target_type":"single","activity_id":selected,"analysis_type":"intervals","date":"2026-12-10"
            })).await.unwrap_err().to_string().contains("Use activity_id alone")
        );
        let analysis = mcp
            .call(json!({
                "target_type":"single","activity_id":selected,"analysis_type":"intervals","compare_with_plan":true
            }))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_four_repeats(&analysis);
        let plan = &analysis["metadata"]["plan_comparison"];
        assert_eq!(plan["matching"]["event"]["id"], "42");
        assert_eq!(plan["observed_efforts"][0]["in_target_range"], true);
        let window = mcp
            .call(json!({
                "target_type":"single","activity_id":selected,"analysis_type":"streams",
                "stream_start_s":600,"stream_end_s":603
            }))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(
            window["metadata"]["stream_window"]["activity_id"],
            *selected
        );
        assert_eq!(
            window["metadata"]["stream_window"]["rows"][0],
            json!([600.0, 4.0, 165.0])
        );
        let pace = mcp
            .service
            .read_resource(ReadResourceRequestParams::new(
                "activity://i123/streams/pace",
            ))
            .await
            .unwrap();
        assert_eq!(pace.contents.len(), 1);
        let requests = mcp.upstream.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.url.path() == "/api/v1/athlete/i111/activities/i123")
                .count(),
            2
        );
        assert!(
            requests
                .iter()
                .all(|r| r.method == wiremock::http::Method::GET)
        );
        mcp.service.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn stdio_analyzes_and_inspects_the_same_four_repeat_workout() {
    let mcp = WorkoutMcp::start().await;
    let (time, speed, heart_rate) = four_repeat_stream();

    for streams in [
        json!({"time": time, "velocity_smooth": speed, "heartrate": heart_rate}),
        json!([
            {"type": "time", "data": time},
            {"type": "velocity_smooth", "data": speed},
            {"type": "heartrate", "data": heart_rate}
        ]),
    ] {
        let _mount = stream_mock(streams)
            .expect(4)
            .mount_as_scoped(&mcp.upstream)
            .await;

        let intervals = mcp.analyze().await;
        assert_four_repeats(&intervals);

        let response = mcp.window(99, 102).await;
        let window = &response["metadata"]["stream_window"];
        assert_eq!(window["activity_id"], "i123");
        assert_eq!(
            window["columns"],
            json!(["elapsed_s", "speed", "heartrate"])
        );
        assert_eq!(
            window["units"],
            json!({"elapsed_s": "s", "speed": "m/s", "heartrate": "bpm"})
        );
        assert_eq!(window["sampled"], false);
        assert_eq!(
            window["rows"],
            json!([
                [99.0, 2.4, 132.0],
                [100.0, null, 132.0],
                [101.0, 2.4, 132.0]
            ])
        );

        let sampled = mcp.window(590, 1500).await;
        let sampled = &sampled["metadata"]["stream_window"];
        assert_eq!(sampled["status"], "success");
        assert_eq!(sampled["sampled"], true);
        assert_eq!(sampled["source_rows"], 910);
        assert_eq!(sampled["returned_rows"], 200);
        assert_eq!(sampled["rows"][0], json!([590.0, 2.4, 132.0]));
        assert_eq!(sampled["rows"][199], json!([1499.0, 2.4, 132.0]));
        for row in sampled["rows"].as_array().unwrap() {
            let at = row[0].as_f64().unwrap() as usize;
            assert_eq!(row[1], json!(speed[at]));
            assert_eq!(row[2], json!(heart_rate[at] as f64));
        }

        let pace = mcp
            .service
            .list_resource_templates(None)
            .await
            .unwrap()
            .resource_templates
            .into_iter()
            .find(|template| template.uri_template == "activity://{activity_id}/streams/pace")
            .expect("discoverable recorded pace stream");
        let uri = pace
            .uri_template
            .replace("{activity_id}", window["activity_id"].as_str().unwrap());
        let resource = mcp
            .service
            .read_resource(ReadResourceRequestParams::new(&uri))
            .await
            .unwrap();
        let [
            ResourceContents::TextResourceContents {
                uri: returned_uri,
                mime_type,
                text,
                ..
            },
        ] = resource.contents.as_slice()
        else {
            panic!("expected one text resource, got {resource:?}");
        };
        assert_eq!(returned_uri, &uri);
        assert_eq!(mime_type.as_deref(), Some("application/json"));
        let speeds: Vec<f64> = serde_json::from_str(text).unwrap();
        assert_eq!(speeds.len(), 200);
        assert_eq!(speeds.first(), Some(&2.4));
        assert!(speeds.contains(&4.0));
    }

    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_distinguishes_missing_and_sampled_window_evidence() {
    let mcp = WorkoutMcp::start().await;
    let (time, _, _) = four_repeat_stream();

    let mut sparse_speed = vec![None; time.len()];
    sparse_speed[1] = Some(4.0);
    let _mount = stream_mock(json!({"time": time, "velocity_smooth": sparse_speed}))
        .expect(4)
        .mount_as_scoped(&mcp.upstream)
        .await;

    let response = mcp.window(99, 102).await;
    let window = &response["metadata"]["stream_window"];
    assert_eq!(window["status"], "partial");
    assert_eq!(window["columns"], json!(["elapsed_s"]));
    assert_eq!(window["unavailable_signals"]["speed"], "no_valid_samples");
    assert_eq!(window["rows"], json!([[99.0], [100.0], [101.0]]));

    let response = mcp.window(0, 2399).await;
    let window = &response["metadata"]["stream_window"];
    assert_eq!(window["status"], "partial");
    assert_eq!(window["sampled"], true);
    assert_eq!(window["source_rows"], 2399);
    assert_eq!(window["returned_rows"], 200);
    assert_eq!(window["rows"][0], json!([0.0]));
    assert_eq!(window["rows"][199], json!([2398.0]));
    assert_eq!(window["gap_count"], 0);
    assert_eq!(
        window["unavailable_signals"]["speed"],
        "not_in_sampled_rows"
    );
    assert!(analysis_narrative(&response).contains("omitted by sampling"));
    assert!(response["next_actions"].to_string().contains("narrower"));

    let response = mcp.window(2399, 2400).await;
    let window = &response["metadata"]["stream_window"];
    assert_eq!(window["status"], "empty");
    assert_eq!(window["rows"], json!([]));

    let invalid = mcp.call(window_args(100, 99)).await.unwrap_err();
    assert!(invalid.to_string().contains("greater than"));

    let compact = mcp
        .call(json!({
            "target_type": "single", "analysis_type": "streams", "date": "2026-12-10"
        }))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert!(compact["metadata"].get("stream_window").is_none());
    assert!(analysis_narrative(&compact).contains("Stream"));

    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_classifies_structured_and_non_structured_efforts_from_recorded_evidence() {
    let mcp = WorkoutMcp::start().await;
    let (time, speed, heart_rate) = four_repeat_stream();

    {
        let sparse_speed: Vec<_> = time
            .iter()
            .zip(&speed)
            .map(|(&second, &value)| if second % 20 == 0 { value } else { None })
            .collect();
        let power: Vec<_> = speed
            .iter()
            .map(|&v| if v == Some(4.0) { 300 } else { 110 })
            .collect();
        let _mount =
            stream_mock(json!({"time": time, "velocity_smooth": sparse_speed, "watts": power}))
                .expect(1)
                .mount_as_scoped(&mcp.upstream)
                .await;
        let analysis = mcp.analyze().await;
        assert_four_repeats(&analysis);
        assert!(analysis_narrative(&analysis).contains("Boundaries use recorded power"));
    }

    let weak_speed: Vec<_> = speed
        .iter()
        .map(|&speed| if speed == Some(4.0) { 4.0 } else { 3.2 })
        .collect();
    {
        let _mount = stream_mock(json!({"time": time, "velocity_smooth": weak_speed}))
            .expect(1)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let analysis = mcp.analyze().await;
        let narrative = analysis_narrative(&analysis);
        assert!(
            narrative.contains("insufficient intensity separation"),
            "{narrative}"
        );
        assert!(narrative.contains("Observed surges"), "{narrative}");
        assert_eq!(effort_rows(&analysis).len(), 4);
        assert!(!analysis.to_string().contains("4 work intervals"));
    }

    {
        let mut transition_speed = speed.clone();
        transition_speed[840] = None;
        let _mount = stream_mock(json!({"time": time, "velocity_smooth": transition_speed}))
            .expect(1)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let analysis = mcp.analyze().await;
        let narrative = analysis_narrative(&analysis);
        assert!(
            narrative.contains("transition timing is uncertain"),
            "{narrative}"
        );
        assert!(narrative.contains("no structured work count"));
        assert_eq!(effort_rows(&analysis).len(), 4);
        assert_eq!(effort_rows(&analysis)[1][1], "1:59");
        assert_eq!(effort_rows(&analysis)[1][2], "14:01");
    }

    let mut nine_missing = speed.clone();
    for t in [450, 640, 750, 890, 1010, 1150, 1360, 2000] {
        nine_missing[t] = None;
    }
    for (streams, note, inspect_dropout) in [
        (
            json!({"time": time, "velocity_smooth": nine_missing, "heartrate": heart_rate}),
            Some("9 missing or invalid speed samples"),
            true,
        ),
        (
            json!({
                "time": time[600..1440], "velocity_smooth": speed[600..1440],
                "heartrate": heart_rate[600..1440]
            }),
            None,
            false,
        ),
        (
            json!({
                "time": time, "heartrate": heart_rate,
                "watts": speed.iter().map(|s| if *s == Some(4.0) { 300 } else { 160 }).collect::<Vec<_>>(),
            }),
            Some("Boundaries use recorded power"),
            false,
        ),
    ] {
        let _mount = stream_mock(streams)
            .expect(1 + u64::from(inspect_dropout))
            .mount_as_scoped(&mcp.upstream)
            .await;
        let analysis = mcp.analyze().await;
        assert_four_repeats(&analysis);
        if let Some(note) = note {
            assert!(analysis_narrative(&analysis).contains(note), "{analysis}");
        }
        if inspect_dropout {
            let response = mcp.window(639, 642).await;
            assert_eq!(
                response["metadata"]["stream_window"]["rows"],
                json!([
                    [639.0, 4.0, 165.0],
                    [640.0, null, 165.0],
                    [641.0, 4.0, 165.0]
                ])
            );
        }
    }

    let steady = vec![2.4; time.len()];
    let fartlek: Vec<_> = time
        .iter()
        .map(|t| {
            if [600..630, 815..925, 1130..1180, 1260..1435]
                .iter()
                .any(|r| r.contains(t))
            {
                4.0
            } else {
                2.4
            }
        })
        .collect();
    for (speed, reason, efforts) in [
        (steady, "no intensity variation", 0),
        (fartlek, "irregular surges detected", 4),
    ] {
        let _mount = stream_mock(json!({"time": time, "velocity_smooth": speed}))
            .expect(1)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let analysis = mcp.analyze().await;
        let narrative = analysis_narrative(&analysis);
        assert!(narrative.contains(reason), "{narrative}");
        assert!(narrative.contains("no structured work count"));
        assert_eq!(effort_rows(&analysis).len(), efforts);
        assert!(!analysis.to_string().contains("4 work intervals"));
    }

    {
        let gap_time: Vec<_> = time
            .iter()
            .copied()
            .filter(|t| !(750..800).contains(t))
            .collect();
        let gap_speed: Vec<_> = gap_time.iter().map(|&t| speed[t as usize]).collect();
        let _mount = stream_mock(json!({"time": gap_time, "velocity_smooth": gap_speed}))
            .expect(2)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let analysis = mcp.analyze().await;
        let narrative = analysis_narrative(&analysis);
        assert!(
            narrative.contains("1 recording gaps excluded from recovery"),
            "{narrative}"
        );
        assert!(narrative.contains("recovery could not be verified"));
        assert_eq!(effort_rows(&analysis).len(), 4);
        assert_eq!(segment_rows(&analysis, "Recoveries").len(), 2);

        let response = mcp.window(745, 805).await;
        let window = &response["metadata"]["stream_window"];
        assert_eq!(window["gap_count"], 1);
        assert_eq!(window["gap_examples"], json!([[749.0, 800.0]]));
    }

    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_excludes_recording_gaps_from_enriched_upstream_recoveries() {
    let mcp = WorkoutMcp::start_with_intervals(json!([
        {"type": "RECOVERY", "start_index": 1, "end_index": 3, "elapsed_time": 182}
    ]))
    .await;
    stream_mock(json!({
        "time": [118, 119, 300, 301], "velocity_smooth": [null, 4.0, null, null],
        "heartrate": [170, 170, 130, 130]
    }))
    .expect(1)
    .mount(&mcp.upstream)
    .await;
    let analysis = mcp.analyze().await;
    let narrative = analysis_narrative(&analysis);
    assert!(narrative.contains("Upstream Interval Reference"));
    assert!(narrative.contains("spanning recording gaps"));
    assert!(segment_rows(&analysis, "Recoveries").is_empty());
    assert!(!analysis.to_string().contains("4:10 /km"));
    mcp.service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_qualifies_grade_and_interval_fallback_when_evidence_is_unusable() {
    let mcp = WorkoutMcp::start().await;
    let (time, speed, heart_rate) = four_repeat_stream();
    {
        let mut negative_time = time.clone();
        negative_time[0] = -1;
        let _mount = stream_mock(json!({"time": negative_time, "heartrate": heart_rate}))
            .expect(2)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let analysis = mcp.analyze().await;
        let narrative = analysis_narrative(&analysis);
        assert!(
            narrative.contains("elapsed timestamps are missing, invalid"),
            "{narrative}"
        );
        assert!(
            narrative.contains("Upstream Interval Reference"),
            "{narrative}"
        );
        assert!(
            !analysis
                .to_string()
                .contains("Intervals.icu upstream boundaries")
        );
        let response = mcp.window(0, 3).await;
        assert_eq!(
            response["metadata"]["stream_window"]["status"],
            "unavailable"
        );
    }

    for (heart_rate, expected) in [
        (vec![Some(0); time.len()], "B is the default grade"),
        (
            time.iter()
                .map(|&t| match t {
                    100 => Some(120),
                    1100 => Some(120),
                    1300 => Some(144),
                    1350 => Some(0),
                    1400 => Some(-1),
                    _ => None,
                })
                .collect(),
            "heart-rate drift estimate (20.0%)",
        ),
    ] {
        let _mount = stream_mock(json!({"time": time, "heartrate": heart_rate}))
            .expect(1)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let narrative = analysis_narrative(&mcp.analyze().await);
        assert!(narrative.contains(expected), "{narrative}");
        assert!(narrative.contains("No training plan was compared"));
    }

    for (streams, reason, aligned) in [
        (
            json!({"time": time, "heartrate": heart_rate}),
            "no usable speed or power",
            true,
        ),
        (
            json!({"velocity_smooth": speed, "heartrate": heart_rate}),
            "elapsed timestamps are missing",
            false,
        ),
    ] {
        let _mount = stream_mock(streams)
            .expect(1)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let analysis = mcp.analyze().await;
        let narrative = analysis_narrative(&analysis);
        assert!(
            narrative.contains("Interval source: Intervals.icu reference"),
            "{narrative}"
        );
        assert!(narrative.contains(reason), "{narrative}");
        assert!(narrative.contains("do not establish completed repetitions"));
        assert!(!analysis.to_string().contains("work intervals"));
        assert_eq!(
            segment_rows(&analysis, "Intervals — Intervals.icu upstream boundaries").len(),
            usize::from(aligned)
        );
    }

    mcp.service.cancel().await.unwrap();
    {
        let mcp = WorkoutMcp::start_with_intervals(json!([])).await;
        let _streams = stream_mock(json!({"time": time, "heartrate": heart_rate}))
            .expect(1)
            .mount_as_scoped(&mcp.upstream)
            .await;
        let analysis = mcp.analyze().await;
        let narrative = analysis_narrative(&analysis);
        assert!(
            narrative.contains("no usable speed or power"),
            "{narrative}"
        );
        assert!(narrative.contains("No usable Intervals.icu reference rows"));
        assert!(!analysis.to_string().contains("work intervals"));
        assert!(
            analysis["next_actions"]
                .to_string()
                .contains("Ask for the elapsed time and recorded speed or power")
        );
        mcp.service.cancel().await.unwrap();
    }
}

fn analysis_narrative(analysis: &serde_json::Value) -> String {
    analysis["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|block| block["markdown"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_four_repeats(analysis: &serde_json::Value) {
    let narrative = analysis_narrative(analysis);
    assert!(
        narrative.contains("Structured session with 4 detected work intervals, 3 recoveries"),
        "{narrative}"
    );
    assert!(narrative.contains("local stream detection"), "{narrative}");
    assert!(!narrative.contains("Upstream Interval Reference"));
    let effort_rows = segment_rows(analysis, "Work intervals — Local structured detector");
    let rows: Vec<_> = effort_rows
        .iter()
        .map(|row| (row[1].as_str(), row[2].as_str()))
        .collect();
    assert_eq!(
        rows,
        ["10:00", "14:00", "18:00", "22:00"].map(|start| (Some("2:00"), Some(start)))
    );
    if !narrative.contains("Boundaries use recorded power") {
        assert!(effort_rows.iter().all(|row| row[4] == "4:10 /km"));
    }
    assert_eq!(segment_rows(analysis, "Recoveries").len(), 3);
    assert!(
        analysis["suggestions"]
            .to_string()
            .contains("4 work intervals")
    );
}

fn effort_rows(analysis: &serde_json::Value) -> &[serde_json::Value] {
    segment_rows(analysis, "Observed surges — Local detector")
}

fn segment_rows<'a>(analysis: &'a serde_json::Value, title: &str) -> &'a [serde_json::Value] {
    analysis["content"]
        .as_array()
        .unwrap()
        .array_windows::<2>()
        .find(|[first, _]| first["markdown"] == title)
        .and_then(|[_, second]| second["rows"].as_array())
        .map_or_default(Vec::as_slice)
}

#[tokio::test]
async fn stdio_reads_single_numeric_stream_from_both_upstream_shapes() {
    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let watts = (100..500).collect::<Vec<_>>();
    for (activity, streams) in [
        (
            "i123",
            serde_json::json!({
                "watts": watts, "heartrate": [135, null, 152],
                "velocity_smooth": [2.4, null, 4.0],
            }),
        ),
        (
            "i124",
            serde_json::json!([
                {"type": "velocity_smooth", "data": [2.4, null, 4.0]},
                {"type": "watts", "data": watts},
                {"type": "heartrate", "data": [135, null, 152]},
            ]),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/activity/{activity}/streams")))
            .respond_with(ResponseTemplate::new(200).set_body_json(streams))
            .expect(3)
            .mount(&upstream)
            .await;
    }

    let transport = TokioChildProcess::new(stdio_command(
        &state.path().join("state.sqlite3"),
        &upstream.uri(),
        "i111",
    ))
    .unwrap();
    let service = ().serve(transport).await.unwrap();
    for activity in ["i123", "i124"] {
        for signal in ["power", "hr", "pace"] {
            let uri = format!("activity://{activity}/streams/{signal}");
            let result = service
                .read_resource(ReadResourceRequestParams::new(&uri))
                .await
                .unwrap();
            let [
                ResourceContents::TextResourceContents {
                    uri: returned_uri,
                    mime_type,
                    text,
                    ..
                },
            ] = result.contents.as_slice()
            else {
                panic!("expected one text resource, got {result:?}");
            };
            assert_eq!(returned_uri, &uri);
            assert_eq!(mime_type.as_deref(), Some("application/json"));
            let points: Vec<f64> = serde_json::from_str(text).unwrap();
            match signal {
                "power" => {
                    assert_eq!(points.len(), 200);
                    assert_eq!(points[..3], [100.0, 102.0, 104.0]);
                    assert_eq!(points[199], 498.0);
                }
                "hr" => assert_eq!(points, [135.0, 152.0]),
                "pace" => assert_eq!(points, [2.4, 4.0]),
                _ => unreachable!(),
            }
        }
    }

    let before_invalid_reads = upstream.received_requests().await.unwrap().len();
    for uri in [
        "activity://i123/not-streams/power",
        "activity://i123/streams/power/extra",
        "activity://{activity_id}/streams/power",
        "activity://i123?ignored/streams/power",
        "activity://../streams/power",
        "activity://%2e%2e/streams/power",
    ] {
        assert!(
            service
                .read_resource(ReadResourceRequestParams::new(uri))
                .await
                .is_err(),
            "{uri} must not resolve"
        );
    }
    assert_eq!(
        upstream.received_requests().await.unwrap().len(),
        before_invalid_reads
    );
    service.cancel().await.unwrap();
}

#[tokio::test]
async fn e2e_stdio_emits_progress_notifications_and_honors_cancellation() {
    use rmcp::ClientHandler;
    use rmcp::model::{
        ClientRequest, NumberOrString, ProgressNotificationParam, ProgressToken, RequestMetaObject,
    };
    use rmcp::service::{NotificationContext, PeerRequestOptions, RoleClient};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct ProgressRecorder {
        notifications: Arc<Mutex<Vec<ProgressNotificationParam>>>,
    }

    impl ClientHandler for ProgressRecorder {
        async fn on_progress(
            &self,
            params: ProgressNotificationParam,
            _context: NotificationContext<RoleClient>,
        ) {
            self.notifications.lock().unwrap().push(params);
        }
    }

    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/activities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "act-1", "name": "Run 1", "start_date_local": "2026-12-02T07:00:00", "type": "Run"},
            {"id": "act-2", "name": "Run 2", "start_date_local": "2026-12-03T07:00:00", "type": "Run"}
        ])))
        .mount(&upstream)
        .await;
    for id in ["act-1", "act-2"] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/activity/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "name": id,
                "type": "Run",
                "start_date_local": "2026-12-02T07:00:00",
                "moving_time": 1800,
                "distance": 5000.0
            })))
            .mount(&upstream)
            .await;
    }
    for endpoint in ["events", "wellness"] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/athlete/i111/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&upstream)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/wellness/2026-12-10"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/sport-settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&upstream)
        .await;

    let recorder = ProgressRecorder::default();
    let notifications = Arc::clone(&recorder.notifications);

    let transport = TokioChildProcess::new(stdio_command(
        &state.path().join("state.sqlite3"),
        &upstream.uri(),
        "i111",
    ))
    .unwrap();
    let service = recorder.serve(transport).await.unwrap();

    // 1. Send analyze_training(period) with _meta.progressToken and assert progress notifications arrive.
    let mut meta = RequestMetaObject::new();
    meta.set_progress_token(ProgressToken(NumberOrString::String(
        "prog-period-1".into(),
    )));

    let req = ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
        CallToolRequestParams::new("analyze_training").with_arguments(
            json!({
                "target_type": "period",
                "period_start": "2026-12-01",
                "period_end": "2026-12-10",
                "analysis_type": "summary"
            })
            .as_object()
            .unwrap()
            .clone(),
        ),
    ));
    let mut options = PeerRequestOptions::default();
    options.meta = Some(meta);
    let handle = service
        .peer()
        .send_request_with_option(req, options)
        .await
        .unwrap();
    let response = handle.await_response().await.unwrap();
    std::assert_matches!(response, rmcp::model::ServerResult::CallToolResult(_));

    let recorded = notifications.lock().unwrap().clone();
    assert!(
        !recorded.is_empty(),
        "expected at least one notifications/progress event"
    );
    assert!(
        recorded
            .iter()
            .any(|p| p.progress >= 2.0 && p.total == Some(2.0)),
        "expected progress to reach 2/2 activity details: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|p| p.message.as_deref() == Some("Fetched 2/2 activity details")),
        "expected detail fetch progress message: {recorded:?}"
    );

    // 2. Send a slow read-only analyze_training request and cancel it via notifications/cancelled.
    let slow_upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/activities"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_secs(10))
                .set_body_json(json!([])),
        )
        .mount(&slow_upstream)
        .await;

    let slow_state = tempfile::tempdir().unwrap();
    let slow_transport = TokioChildProcess::new(stdio_command(
        &slow_state.path().join("state.sqlite3"),
        &slow_upstream.uri(),
        "i111",
    ))
    .unwrap();
    let slow_service = ().serve(slow_transport).await.unwrap();

    let slow_req = ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
        CallToolRequestParams::new("analyze_training").with_arguments(
            json!({
                "target_type": "period",
                "period_start": "2026-12-01",
                "period_end": "2026-12-10",
                "analysis_type": "summary"
            })
            .as_object()
            .unwrap()
            .clone(),
        ),
    ));
    let slow_handle = slow_service
        .peer()
        .send_request_with_option(slow_req, PeerRequestOptions::default())
        .await
        .unwrap();
    let req_id = slow_handle.id.clone();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let started_cancel = std::time::Instant::now();
    slow_service
        .peer()
        .notify_cancelled(rmcp::model::CancelledNotificationParam::new(
            Some(req_id),
            Some("user cancelled".to_string()),
        ))
        .await
        .unwrap();
    let cancel_result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        slow_handle.await_response(),
    )
    .await;
    assert!(
        started_cancel.elapsed() < std::time::Duration::from_secs(4),
        "cancellation should abort promptly instead of waiting 10s"
    );
    // Under MCP spec, server either drops response or returns error on cancelled request.
    let _ = cancel_result;

    service.cancel().await.unwrap();
    slow_service.cancel().await.unwrap();
}

#[tokio::test]
async fn e2e_stdio_surfaces_upstream_api_errors_as_structured_is_error_and_supports_text_fallback()
{
    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/activities"))
        .respond_with(ResponseTemplate::new(429).set_body_string("rate-limit-secret"))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/wellness/2026-12-10"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&upstream)
        .await;

    let transport = TokioChildProcess::new(stdio_command(
        &state.path().join("state.sqlite3"),
        &upstream.uri(),
        "i111",
    ))
    .unwrap();
    let service = ().serve(transport).await.unwrap();

    // 1. Upstream 429 on an intent surfaces as Ok(CallToolResult { is_error: Some(true), structured_content })
    let rate_limited = service
        .call_tool(
            CallToolRequestParams::new("analyze_training").with_arguments(
                json!({
                    "target_type": "period",
                    "period_start": "2026-12-01",
                    "period_end": "2026-12-10"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("upstream 429 must return CallToolResult with isError: true");
    assert_eq!(rate_limited.is_error, Some(true));
    let structured = rate_limited
        .structured_content
        .expect("structured_error payload");
    assert_eq!(structured["error"], "rate_limited");
    assert_eq!(structured["retryable"], true);
    assert!(!structured.to_string().contains("rate-limit-secret"));

    // 2. Validation errors remain JSON-RPC Err (-32602)
    let validation_err = service
        .call_tool(CallToolRequestParams::new("analyze_training"))
        .await
        .expect_err("missing target_type must remain JSON-RPC error");
    assert!(validation_err.to_string().contains("target_type"));

    service.cancel().await.unwrap();

    // 3. Opt-in MCP_INCLUDE_TEXT_FALLBACK=true populates content alongside structuredContent
    let fallback_state = tempfile::tempdir().unwrap();
    let fallback_upstream = MockServer::start().await;
    mount_empty_period(&fallback_upstream).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/wellness/2026-12-10"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&fallback_upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/sport-settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&fallback_upstream)
        .await;

    let mut cmd = stdio_command(
        &fallback_state.path().join("state.sqlite3"),
        &fallback_upstream.uri(),
        "i111",
    );
    cmd.env("MCP_INCLUDE_TEXT_FALLBACK", "true");
    let fb_transport = TokioChildProcess::new(cmd).unwrap();
    let fb_service = ().serve(fb_transport).await.unwrap();
    let fb_result = fb_service
        .call_tool(
            CallToolRequestParams::new("analyze_training").with_arguments(
                json!({
                    "target_type": "period",
                    "period_start": "2026-12-01",
                    "period_end": "2026-12-10",
                    "analysis_type": "summary"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap();
    assert!(fb_result.structured_content.is_some());
    assert_eq!(fb_result.content.len(), 1);
    assert!(fb_result.content[0].as_text().is_some());
    fb_service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_exposes_curated_coaching_prompts_and_validates_arguments() {
    use rmcp::model::GetPromptRequestParams;

    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let transport = TokioChildProcess::new(stdio_command(
        &state.path().join("state.sqlite3"),
        &upstream.uri(),
        "i111",
    ))
    .unwrap();
    let service = ().serve(transport).await.unwrap();

    // Prompts capability is advertised in serverInfo.
    assert!(
        service
            .peer_info()
            .expect("peer info")
            .capabilities
            .prompts
            .is_some(),
        "prompts capability must be enabled"
    );

    // prompts/list returns all 4 curated coaching prompts.
    let listed = service.list_prompts(None).await.expect("list_prompts");
    let names: Vec<&str> = listed.prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "weekly_coaching_review",
            "race_debrief",
            "readiness_check",
            "safe_training_plan_block",
        ]
    );

    // prompts/get renders weekly_coaching_review with defaults.
    let weekly = service
        .get_prompt(GetPromptRequestParams::new("weekly_coaching_review"))
        .await
        .expect("weekly_coaching_review");
    assert_eq!(weekly.messages.len(), 1);
    let weekly_text = weekly.messages[0]
        .content
        .as_text()
        .expect("prompt text message")
        .text
        .as_str();
    assert!(weekly_text.contains("analyze_training"));
    assert!(weekly_text.contains("assess_recovery"));

    // prompts/get renders safe_training_plan_block when required arguments are supplied.
    let plan = service
        .get_prompt(
            GetPromptRequestParams::new("safe_training_plan_block").with_arguments(
                json!({
                    "period_start": "2026-06-01",
                    "period_end": "2026-06-28",
                    "focus": "aerobic_base"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("safe_training_plan_block");
    let plan_text = plan.messages[0]
        .content
        .as_text()
        .expect("plan text")
        .text
        .as_str();
    assert!(plan_text.contains("idempotency_token"));
    assert!(plan_text.contains("2026-06-01"));

    // Missing required arguments -> INVALID_PARAMS (-32602).
    let missing_err = service
        .get_prompt(GetPromptRequestParams::new("safe_training_plan_block"))
        .await
        .expect_err("missing required arguments must return invalid_params");
    assert!(missing_err.to_string().contains("period_start"));

    // Unknown prompt name -> INVALID_PARAMS (-32602).
    let unknown_err = service
        .get_prompt(GetPromptRequestParams::new("does_not_exist"))
        .await
        .expect_err("unknown prompt must return invalid_params");
    assert!(unknown_err.to_string().contains("Unknown prompt"));

    service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_supports_prompt_and_activity_resource_completions() {
    use rmcp::model::{ArgumentInfo, CompleteRequestParams, Reference};

    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/i111/activities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "id": "act-run-1001",
                "name": "Morning Run",
                "start_date_local": "2026-12-01T07:00:00"
            },
            {
                "id": "act-run-1002",
                "name": "Threshold Intervals",
                "start_date_local": "2026-12-02T07:00:00"
            },
            {
                "id": "bike-2001",
                "name": "Endurance Ride",
                "start_date_local": "2026-12-03T08:00:00"
            }
        ])))
        .mount(&upstream)
        .await;

    let transport = TokioChildProcess::new(stdio_command(
        &state.path().join("state.sqlite3"),
        &upstream.uri(),
        "i111",
    ))
    .unwrap();
    let service = ().serve(transport).await.unwrap();

    assert!(
        service
            .peer_info()
            .expect("peer info")
            .capabilities
            .completions
            .is_some(),
        "completions capability must be enabled"
    );

    // 1. Prompt argument completion
    let prompt_completion = service
        .complete(CompleteRequestParams::new(
            Reference::for_prompt("readiness_check"),
            ArgumentInfo::new("target_activity", "t"),
        ))
        .await
        .expect("prompt completion");
    assert_eq!(
        prompt_completion.completion.values,
        vec!["tempo", "threshold"]
    );
    assert_eq!(prompt_completion.completion.has_more, Some(false));

    // 2. Resource template completion for activity_id
    let resource_completion = service
        .complete(CompleteRequestParams::new(
            Reference::for_resource("activity://{activity_id}/streams/power"),
            ArgumentInfo::new("activity_id", "ACT-"),
        ))
        .await
        .expect("resource completion");
    assert_eq!(
        resource_completion.completion.values,
        vec!["act-run-1001", "act-run-1002"]
    );
    assert_eq!(resource_completion.completion.total, Some(2));
    assert_eq!(resource_completion.completion.has_more, Some(false));

    service.cancel().await.unwrap();
}

#[tokio::test]
async fn stdio_serves_skills_and_legacy_resource_fallback_without_athlete_fetches() {
    use rmcp::model::{ClientConfig, GetSkillRequestParams, Implementation, ProtocolVersion};
    use rmcp::service::{ClientLifecycleMode, ClientServiceExt};

    let state = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    for (index, version) in [ProtocolVersion::V_2026_07_28, ProtocolVersion::V_2025_11_25]
        .into_iter()
        .enumerate()
    {
        let transport = TokioChildProcess::new(stdio_command(
            &state.path().join(format!("skills-{index}.sqlite3")),
            &upstream.uri(),
            "i111",
        ))
        .unwrap();
        let client = ClientConfig::new(Default::default(), Implementation::new("skills-test", "1"))
            .with_protocol_version(version.clone());
        let lifecycle = if version == ProtocolVersion::V_2026_07_28 {
            ClientLifecycleMode::Discover {
                preferred_versions: vec![version.clone()],
            }
        } else {
            ClientLifecycleMode::Initialize
        };
        let service = client
            .serve_with_lifecycle(transport, lifecycle)
            .await
            .unwrap();
        let info = service.peer_info().unwrap();
        assert_eq!(info.protocol_version, version);
        assert!(info.capabilities.supports_skills());
        assert!(!info.capabilities.supports_directory_read());
        let resources = service.list_resources(None).await.unwrap();
        let entries: Vec<_> = resources
            .resources
            .iter()
            .filter(|r| r.uri.starts_with("skill://"))
            .collect();
        assert_eq!(entries.len(), 11);
        let listed = service.list_skills(None).await.unwrap();
        for entry in entries {
            let read = service
                .read_resource(ReadResourceRequestParams::new(&entry.uri))
                .await
                .unwrap();
            let ResourceContents::TextResourceContents { text, .. } = &read.contents[0] else {
                panic!("markdown resource")
            };
            assert!(text.starts_with("---\n"));
            let got = service
                .get_skill(GetSkillRequestParams::new(&entry.uri))
                .await
                .unwrap();
            assert!(listed.skills.contains(&got.skill));
            let rmcp::model::SkillResources::Files(files) = &got.skill.resources else {
                panic!("static manifest")
            };
            files
                .iter()
                .find(|f| f.uri == entry.uri)
                .unwrap()
                .verify(text.as_bytes())
                .unwrap();
        }
        service.cancel().await.unwrap();
    }
    assert!(
        !upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path().contains("/athlete/"))
    );
}

#[tokio::test]
async fn stdio_annotates_suunto_activity_with_lactate_and_reads_back_in_analyze_training() {
    use std::sync::{Arc, Mutex};

    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("state.sqlite3");
    let upstream = MockServer::start().await;

    let stored_description: Arc<Mutex<String>> =
        Arc::new(Mutex::new("Suunto track session.".to_string()));

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath123/activities/i7001"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "id": "i7001",
                "name": "Threshold 2x8min",
                "start_date_local": "2026-12-07T08:40:00",
                "moving_time": 3300,
                "elapsed_time": 3300,
                "distance": 12000.0,
                "icu_training_load": 78
            }
        ])))
        .mount(&upstream)
        .await;

    let detail_desc = stored_description.clone();
    Mock::given(method("GET"))
        .and(path("/api/v1/activity/i7001"))
        .respond_with(move |_req: &wiremock::Request| {
            let desc = detail_desc.lock().unwrap().clone();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "i7001",
                "name": "Threshold 2x8min",
                "start_date_local": "2026-12-07T08:40:00",
                "moving_time": 3300,
                "elapsed_time": 3300,
                "distance": 12000.0,
                "icu_training_load": 78,
                "type": "Run",
                "source": "SUUNTO",
                "description": desc
            }))
        })
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/i7001/intervals"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "icu_intervals": [
                { "type": "RECOVERY", "start_time": 0, "end_time": 900, "label": "Warmup", "average_heartrate": 134.0, "average_speed": 3.1 },
                { "type": "WORK", "start_time": 900, "end_time": 1350, "label": "Rep 1", "average_heartrate": 171.0, "average_speed": 4.1667 }
            ]
        })))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/i7001/streams"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/activity/i7001/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath123/fitness-model-events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/athlete/ath123/wellness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&upstream)
        .await;

    let put_desc = stored_description.clone();
    Mock::given(method("PUT"))
        .and(path("/api/v1/activity/i7001"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().unwrap();
            if let Some(desc) = body.get("description").and_then(serde_json::Value::as_str) {
                *put_desc.lock().unwrap() = desc.to_string();
            }
            ResponseTemplate::new(200).set_body_json(body)
        })
        .expect(1)
        .mount(&upstream)
        .await;

    let cmd = stdio_command(&db, &upstream.uri(), "ath123");
    let transport = TokioChildProcess::new(cmd).unwrap();
    let service = ().serve(transport).await.unwrap();

    // 1. Preview first (dry_run = true): no PUT sent
    let preview = service
        .call_tool(
            CallToolRequestParams::new("annotate_activity").with_arguments(
                serde_json::json!({
                    "activity_id": "i7001",
                    "device": "EN31025110264",
                    "lactate_samples": [
                        { "mmol_l": 7.5, "timestamp": "12/07/2026 09:03" },
                        { "mmol_l": 2.5, "timestamp": "12/07/2026 09:43", "note": "clearance" }
                    ],
                    "dry_run": true,
                    "idempotency_token": "e2e-lac-preview"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap();
    let preview_text = format!("{preview:?}");
    assert!(preview_text.contains("Activity Annotation Preview (dry_run)"));
    assert!(preview_text.contains("7.5 mmol/L"));

    // 2. Apply (dry_run = false): writes description once via PUT
    let applied = service
        .call_tool(
            CallToolRequestParams::new("annotate_activity").with_arguments(
                serde_json::json!({
                    "activity_id": "i7001",
                    "device": "EN31025110264",
                    "lactate_samples": [
                        { "mmol_l": 7.5, "timestamp": "12/07/2026 09:03" },
                        { "mmol_l": 2.5, "timestamp": "12/07/2026 09:43", "note": "clearance" }
                    ],
                    "dry_run": false,
                    "idempotency_token": "e2e-lac-apply"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap();
    let applied_text = format!("{applied:?}");
    assert!(applied_text.contains("Activity Annotated"));

    let persisted = stored_description.lock().unwrap().clone();
    assert!(persisted.starts_with("Suunto track session."));
    assert!(persisted.contains("[Blood Lactate]"));
    assert!(persisted.contains("7.5 mmol/L"));

    // 3. Read back through analyze_training (summary mode)
    let analyzed = service
        .call_tool(
            CallToolRequestParams::new("analyze_training").with_arguments(
                serde_json::json!({
                    "target_type": "single",
                    "activity_id": "i7001",
                    "analysis_type": "summary"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap();
    let analyzed_text = format!("{analyzed:?}");
    assert!(analyzed_text.contains("Blood Lactate (2 sample(s), 2.5–7.5 mmol/L"));
    assert!(analyzed_text.contains("EN31025110264"));
    assert!(analyzed_text.contains("clearance"));

    service.cancel().await.unwrap();
}
