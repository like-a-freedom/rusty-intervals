use super::idempotency::IdempotencyMiddleware;
use super::journal::scoped_operation_token;
use super::types::{
    ExecutionContext, IntentError, IntentHandler, IntentOutput, ToolDefinition,
    standard_output_schema,
};
use crate::metrics;
use intervals_icu_client::IntervalsClient;
use serde_json::{Map, Value};

use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, info};

/// Tenant and ownership scope for routing an intent call.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RouteScope<'a> {
    pub athlete_id: Option<&'a str>,
    pub base_url: Option<&'a str>,
    pub owner: Option<&'a str>,
}

#[derive(Clone)]
pub struct IntentRouter {
    handlers: Arc<HashMap<String, Box<dyn IntentHandler>>>,
    idempotency: Arc<IdempotencyMiddleware>,
    client: Arc<dyn IntervalsClient>,
}

impl IntentRouter {
    pub fn new(
        handlers: Vec<Box<dyn IntentHandler>>,
        client: Arc<dyn IntervalsClient>,
        idempotency: Arc<IdempotencyMiddleware>,
    ) -> Self {
        let map: HashMap<String, Box<dyn IntentHandler>> = handlers
            .into_iter()
            .map(|h| (h.name().to_string(), h))
            .collect();
        info!(handler_count = map.len(), "IntentRouter initialized");
        Self {
            handlers: Arc::new(map),
            idempotency,
            client,
        }
    }
    pub async fn route(
        &self,
        name: &str,
        input: Value,
        athlete_id: Option<&str>,
    ) -> Result<IntentOutput, IntentError> {
        self.route_with_base_url(name, input, athlete_id, None, None)
            .await
    }

    pub(crate) async fn route_with_base_url(
        &self,
        name: &str,
        input: Value,
        athlete_id: Option<&str>,
        base_url: Option<&str>,
        owner: Option<&str>,
    ) -> Result<IntentOutput, IntentError> {
        self.route_with_context(
            name,
            input,
            athlete_id,
            base_url,
            owner,
            &ExecutionContext::noop(),
        )
        .await
    }

    pub(crate) async fn route_with_context(
        &self,
        name: &str,
        input: Value,
        athlete_id: Option<&str>,
        base_url: Option<&str>,
        owner: Option<&str>,
        ctx: &ExecutionContext,
    ) -> Result<IntentOutput, IntentError> {
        self.route_with_client_and_context(
            self.client.clone(),
            name,
            input,
            RouteScope {
                athlete_id,
                base_url,
                owner,
            },
            ctx,
        )
        .await
    }

    pub(crate) async fn route_with_client_and_context(
        &self,
        client: Arc<dyn IntervalsClient>,
        name: &str,
        input: Value,
        scope: RouteScope<'_>,
        ctx: &ExecutionContext,
    ) -> Result<IntentOutput, IntentError> {
        let RouteScope {
            athlete_id,
            base_url,
            owner,
        } = scope;
        let start = std::time::Instant::now();
        debug!(
            tool = name,
            athlete_id = athlete_id.unwrap_or("unknown"),
            "Tool call started"
        );

        let handler = self
            .handlers
            .get(name)
            .ok_or_else(|| IntentError::UnknownIntent(name.to_string()))?;

        // Pre-flight cancellation check before reserving any idempotency journal
        // entry or dispatching upstream calls.
        if ctx.is_cancelled() {
            return Err(IntentError::cancelled(format!(
                "intent '{name}' cancelled before execution"
            )));
        }

        let is_mutating_journaled = handler.requires_idempotency_for(&input);
        let mut result = if is_mutating_journaled {
            if let Some(token) = handler.extract_idempotency_token(&input) {
                let dry_run = handler.is_preview(&input);

                if dry_run {
                    tokio::select! {
                        biased;
                        () = ctx.cancel.cancelled() => Err(IntentError::cancelled(format!(
                            "dry-run intent '{name}' cancelled"
                        ))),
                        res = handler.execute_with_context(input, client.clone(), None, ctx) => res,
                    }
                } else {
                    let validation = handler.validate_before_write(&input);
                    if let Err(error) = validation {
                        Err(error)
                    } else if ctx.is_cancelled() {
                        Err(IntentError::cancelled(format!(
                            "mutating intent '{name}' cancelled before journal reservation"
                        )))
                    } else {
                        // Once we enter the journaled write path, do NOT cancel mid-flight:
                        // ADR-0012 / ADR-0014 requires the OperationJournal entry to reach a
                        // terminal state so retries cannot duplicate mutations.
                        let request_fingerprint = fingerprint_request(name, &input);
                        let base_url = base_url.map(|url| url.trim_end_matches('/'));
                        let tenant_scope = serde_json::json!([base_url, athlete_id]).to_string();
                        let scoped_token = scoped_operation_token(base_url, athlete_id, &token);
                        self.idempotency
                            .execute_for_owner_with_legacy(
                                &scoped_token,
                                &request_fingerprint,
                                owner,
                                Some(&token),
                                Some(&tenant_scope),
                                || async {
                                    handler
                                        .execute_with_context(
                                            input.clone(),
                                            client.clone(),
                                            None,
                                            ctx,
                                        )
                                        .await
                                },
                            )
                            .await
                    }
                }
            } else {
                Err(IntentError::validation("Idempotency token required"))
            }
        } else {
            tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => Err(IntentError::cancelled(format!(
                    "read-only intent '{name}' cancelled"
                ))),
                res = handler.execute_with_context(input, client.clone(), None, ctx) => res,
            }
        };

        // Post-execution enrichment (e.g., attaching read-only live assignment
        // context on replay without delaying or blocking journaled writes).
        if let Ok(output) = &mut result {
            handler.enrich_output(output, client.as_ref()).await;
        }

        let duration = start.elapsed().as_secs_f64();
        let success = result.is_ok();

        // Record metrics
        metrics::record_tool_call(name, success, duration);

        // Track athlete activity for observability (no high-cardinality labels)
        if let Some(aid) = athlete_id {
            metrics::record_athlete_activity(aid);
        }

        debug!(
            tool = name,
            athlete_id = athlete_id.unwrap_or("unknown"),
            duration_secs = duration,
            "Tool call completed"
        );

        result
    }

    pub fn tool_definitions(&self) -> Vec<ToolDefinition> {
        let output_schema = standard_output_schema();
        self.handlers
            .values()
            .map(|h| {
                ToolDefinition::new(h.name(), h.description(), h.input_schema())
                    .with_title(h.title())
                    .with_output_schema(output_schema.clone())
                    .with_annotations(h.annotations())
            })
            .collect()
    }

    pub fn get_handler(&self, name: &str) -> Option<&dyn IntentHandler> {
        self.handlers.get(name).map(|h| h.as_ref())
    }

    pub fn intent_names(&self) -> Vec<&str> {
        self.handlers.keys().map(|s| s.as_str()).collect()
    }
}

fn fingerprint_request(name: &str, input: &Value) -> String {
    fn canonicalize(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut sorted = std::collections::BTreeMap::new();
                for (key, value) in map {
                    sorted.insert(key.clone(), canonicalize(value));
                }

                let normalized: Map<String, Value> = sorted.into_iter().collect();
                Value::Object(normalized)
            }
            Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
            other => other.clone(),
        }
    }

    let normalized = canonicalize(input);
    format!("{}:{}", name, normalized)
}

impl std::fmt::Debug for IntentRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntentRouter")
            .field("handlers", &self.handlers.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intents::types::{ContentBlock, IdempotencyCache};
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use std::sync::Once;

    fn setup_tracing() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_new("info")
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .try_init();
        });
    }

    struct MockIntentHandler {
        name: &'static str,
        description: &'static str,
        requires_token: bool,
    }

    impl MockIntentHandler {
        fn new(name: &'static str, requires_token: bool) -> Self {
            Self {
                name,
                description: "Test handler",
                requires_token,
            }
        }
    }

    #[async_trait]
    impl IntentHandler for MockIntentHandler {
        fn name(&self) -> &'static str {
            self.name
        }

        fn description(&self) -> &'static str {
            self.description
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }

        fn requires_idempotency_token(&self) -> bool {
            self.requires_token
        }

        fn is_preview(&self, input: &Value) -> bool {
            input.get("dry_run").and_then(Value::as_bool) == Some(true)
        }

        fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
            input
                .get("idempotency_token")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        }

        async fn execute(
            &self,
            _input: Value,
            _client: Arc<dyn IntervalsClient>,
            _idempotency_cache: Option<&IdempotencyCache>,
        ) -> Result<IntentOutput, IntentError> {
            Ok(IntentOutput::new(vec![ContentBlock::text(format!(
                "Executed {}",
                self.name
            ))]))
        }
    }

    use crate::test_support::mock::MockIntervalsClient;

    #[tokio::test]
    async fn router_rejects_raw_legacy_file_token_in_http_and_stdio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.json");
        let input = json!({"idempotency_token": "old-token"});
        let entry = super::super::idempotency::IdempotencyEntry::new(
            IntentOutput::markdown("private legacy result"),
            fingerprint_request("legacy_test", &input),
            std::time::Duration::from_hours(1),
        );
        let mut expired = entry.clone();
        expired.expires_at = chrono::Local::now() - chrono::Duration::seconds(1);
        let fixture = json!([["old-token", entry], ["expired-token", expired]]);
        std::fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
        let middleware = Arc::new(IdempotencyMiddleware::with_file(path));
        let router = IntentRouter::new(
            vec![Box::new(MockIntentHandler::new("legacy_test", true))],
            Arc::new(MockIntervalsClient::default()),
            middleware,
        );
        for (athlete, upstream, owner) in [
            (
                Some("athlete-a"),
                Some("https://first.example"),
                Some("jwt-a"),
            ),
            (
                Some("athlete-b"),
                Some("https://second.example"),
                Some("jwt-b"),
            ),
            (None, None, None),
        ] {
            let result = router
                .route_with_base_url("legacy_test", input.clone(), athlete, upstream, owner)
                .await;
            std::assert_matches!(
                result,
                Err(IntentError::IdempotencyConflict(_)),
                "legacy token must not replay or execute: {result:?}"
            );
        }
        let changed = json!({"idempotency_token": "old-token", "changed": true});
        std::assert_matches!(
            router
                .route_with_base_url(
                    "legacy_test",
                    changed,
                    Some("athlete-a"),
                    Some("https://first.example"),
                    Some("jwt-a")
                )
                .await,
            Err(IntentError::IdempotencyConflict(_))
        );
        for token in ["fresh-token", "expired-token"] {
            let result = router
                .route("legacy_test", json!({"idempotency_token": token}), None)
                .await;
            assert!(result.is_ok());
        }
    }

    #[tokio::test]
    async fn durable_journal_isolates_active_quotas_by_tenant_and_allows_replay() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Semaphore;
        use tokio::task::JoinSet;

        struct QuotaHandler {
            calls: Arc<AtomicUsize>,
            arrived: Arc<Semaphore>,
            release: Arc<Semaphore>,
        }

        #[async_trait]
        impl IntentHandler for QuotaHandler {
            fn name(&self) -> &'static str {
                "quota_test"
            }

            fn description(&self) -> &'static str {
                "Tracks calls for journal quota tests"
            }

            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }

            fn requires_idempotency_token(&self) -> bool {
                true
            }

            fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
                input
                    .get("idempotency_token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }

            async fn execute(
                &self,
                input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if input.get("hold").and_then(Value::as_bool) == Some(true) {
                    self.arrived.add_permits(1);
                    let permit = self.release.acquire().await.unwrap();
                    permit.forget();
                }
                Ok(IntentOutput::markdown("handled"))
            }
        }

        const ACTIVE_PER_TENANT_LIMIT: usize = 16;
        let directory = tempfile::tempdir().unwrap();
        let store = crate::state_store::StateStore::open(
            directory.path().join("operations.sqlite3"),
            [8; 32],
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let arrived = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let router = Arc::new(IntentRouter::new(
            vec![Box::new(QuotaHandler {
                calls: calls.clone(),
                arrived: arrived.clone(),
                release: release.clone(),
            })],
            Arc::new(MockIntervalsClient::default()),
            Arc::new(IdempotencyMiddleware::with_journal(
                crate::intents::journal::OperationJournal::new(store),
            )),
        ));

        let completed_input = json!({"idempotency_token": "completed", "hold": false});
        let completed = router
            .route_with_base_url(
                "quota_test",
                completed_input.clone(),
                Some("athlete-a"),
                Some("https://tenant-a.example/"),
                Some("jwt-a"),
            )
            .await
            .unwrap();

        let mut active = JoinSet::new();
        // Accumulate in-flight operations without racing SQLite writers. The
        // quota applies to active handlers, regardless of reservation order.
        for index in 0..ACTIVE_PER_TENANT_LIMIT {
            let router = router.clone();
            active.spawn(async move {
                router
                    .route_with_base_url(
                        "quota_test",
                        json!({"idempotency_token": format!("active-{index}"), "hold": true}),
                        Some("athlete-a"),
                        Some("https://tenant-a.example"),
                        Some("jwt-a"),
                    )
                    .await
            });
            tokio::select! {
                arrival = tokio::time::timeout(std::time::Duration::from_secs(30), arrived.acquire()) => {
                    arrival.expect("tenant A mutation should reach the handler").unwrap().forget();
                }
                early = active.join_next() => {
                    panic!("tenant A mutation completed before release: {early:?}");
                }
            }
        }

        let overflow = router
            .route_with_base_url(
                "quota_test",
                json!({"idempotency_token": "overflow", "hold": false}),
                Some("athlete-a"),
                Some("https://tenant-a.example"),
                Some("jwt-b"),
            )
            .await;
        assert!(
            overflow.is_err(),
            "tenant A must be rejected at its active quota"
        );
        assert_eq!(calls.load(Ordering::SeqCst), ACTIVE_PER_TENANT_LIMIT + 1);

        let tenant_b = router
            .route_with_base_url(
                "quota_test",
                json!({"idempotency_token": "tenant-b", "hold": false}),
                Some("athlete-b"),
                Some("https://tenant-a.example/"),
                Some("jwt-b"),
            )
            .await;
        assert!(
            tenant_b.is_ok(),
            "a different athlete at the same upstream should have its own quota"
        );

        let tenant_c = router
            .route_with_base_url(
                "quota_test",
                json!({"idempotency_token": "tenant-c", "hold": false}),
                Some("athlete-a"),
                Some("https://tenant-b.example"),
                Some("jwt-c"),
            )
            .await;
        assert!(
            tenant_c.is_ok(),
            "the same athlete at a different upstream should have its own quota"
        );

        let replay = router
            .route_with_base_url(
                "quota_test",
                completed_input,
                Some("athlete-a"),
                Some("https://tenant-a.example"),
                Some("jwt-a"),
            )
            .await
            .unwrap();
        assert_eq!(replay.content, completed.content);
        assert_eq!(calls.load(Ordering::SeqCst), ACTIVE_PER_TENANT_LIMIT + 3);

        for _ in 0..ACTIVE_PER_TENANT_LIMIT {
            release.add_permits(1);
            assert!(active.join_next().await.unwrap().unwrap().is_ok());
        }
    }

    #[tokio::test]
    async fn durable_journal_isolates_unknown_outcome_quotas_by_tenant() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct UncertainHandler(Arc<AtomicUsize>);

        #[async_trait]
        impl IntentHandler for UncertainHandler {
            fn name(&self) -> &'static str {
                "uncertain_quota_test"
            }

            fn description(&self) -> &'static str {
                "Creates unresolved outcomes for quota tests"
            }

            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }

            fn requires_idempotency_token(&self) -> bool {
                true
            }

            fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
                input
                    .get("idempotency_token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }

            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(IntentError::InternalError("uncertain outcome".to_string()))
            }
        }

        const UNKNOWN_PER_TENANT_LIMIT: usize = 128;
        let directory = tempfile::tempdir().unwrap();
        let store = crate::state_store::StateStore::open(
            directory.path().join("operations.sqlite3"),
            [9; 32],
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let router = IntentRouter::new(
            vec![Box::new(UncertainHandler(calls.clone()))],
            Arc::new(MockIntervalsClient::default()),
            Arc::new(IdempotencyMiddleware::with_journal(
                crate::intents::journal::OperationJournal::new(store),
            )),
        );

        for index in 0..UNKNOWN_PER_TENANT_LIMIT {
            let result = router
                .route_with_base_url(
                    "uncertain_quota_test",
                    json!({"idempotency_token": format!("unknown-{index}")}),
                    Some("athlete-a"),
                    Some("https://tenant-a.example"),
                    Some("jwt-a"),
                )
                .await;
            assert!(result.is_err());
        }
        assert_eq!(calls.load(Ordering::SeqCst), UNKNOWN_PER_TENANT_LIMIT);

        let tenant_a_overflow = router
            .route_with_base_url(
                "uncertain_quota_test",
                json!({"idempotency_token": "unknown-overflow"}),
                Some("athlete-a"),
                Some("https://tenant-a.example"),
                Some("jwt-a"),
            )
            .await;
        assert!(tenant_a_overflow.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), UNKNOWN_PER_TENANT_LIMIT);

        let tenant_b = router
            .route_with_base_url(
                "uncertain_quota_test",
                json!({"idempotency_token": "unknown-tenant-b"}),
                Some("athlete-b"),
                Some("https://tenant-a.example/"),
                Some("jwt-b"),
            )
            .await;
        assert!(tenant_b.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), UNKNOWN_PER_TENANT_LIMIT + 1);
    }

    #[tokio::test]
    async fn durable_journal_bounds_completed_storage_without_evicting_replay() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CompletedHandler(Arc<AtomicUsize>);

        #[async_trait]
        impl IntentHandler for CompletedHandler {
            fn name(&self) -> &'static str {
                "completed_quota_test"
            }

            fn description(&self) -> &'static str {
                "Tracks completed results for quota tests"
            }

            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }

            fn requires_idempotency_token(&self) -> bool {
                true
            }

            fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
                input
                    .get("idempotency_token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }

            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(IntentOutput::markdown("saved"))
            }
        }

        const COMPLETED_PER_TENANT_LIMIT: usize = 2048;
        let directory = tempfile::tempdir().unwrap();
        let store = crate::state_store::StateStore::open(
            directory.path().join("operations.sqlite3"),
            [10; 32],
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let router = IntentRouter::new(
            vec![Box::new(CompletedHandler(calls.clone()))],
            Arc::new(MockIntervalsClient::default()),
            Arc::new(IdempotencyMiddleware::with_journal(
                crate::intents::journal::OperationJournal::new(store),
            )),
        );

        for index in 0..COMPLETED_PER_TENANT_LIMIT {
            router
                .route_with_base_url(
                    "completed_quota_test",
                    json!({"idempotency_token": format!("completed-{index}")}),
                    Some("athlete-a"),
                    Some("https://tenant-a.example"),
                    Some("jwt-a"),
                )
                .await
                .expect("operation should fit within the completed-result quota");
        }
        assert_eq!(calls.load(Ordering::SeqCst), COMPLETED_PER_TENANT_LIMIT);

        let overflow = router
            .route_with_base_url(
                "completed_quota_test",
                json!({"idempotency_token": "completed-overflow"}),
                Some("athlete-a"),
                Some("https://tenant-a.example"),
                Some("jwt-a"),
            )
            .await;
        assert!(
            overflow.is_err(),
            "full result storage must reject before a write"
        );
        assert_eq!(calls.load(Ordering::SeqCst), COMPLETED_PER_TENANT_LIMIT);

        let replay = router
            .route_with_base_url(
                "completed_quota_test",
                json!({"idempotency_token": "completed-0"}),
                Some("athlete-a"),
                Some("https://tenant-a.example"),
                Some("jwt-a"),
            )
            .await
            .expect("completed replay must remain available at capacity");
        std::assert_matches!(
            &replay.content[0],
            crate::content::ContentBlock::Markdown { markdown } if markdown == "saved"
        );
        assert_eq!(calls.load(Ordering::SeqCst), COMPLETED_PER_TENANT_LIMIT);
    }

    #[tokio::test]
    async fn invalid_plans_do_not_exhaust_capacity_or_poison_token() {
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(
            vec![Box::new(
                crate::intents::handlers::PlanTrainingHandler::new(),
            )],
            Arc::new(MockIntervalsClient::default()),
            idempotency.clone(),
        );
        for i in 0..1024 {
            let input = json!({"idempotency_token": format!("invalid-{i}")});
            std::assert_matches!(
                router
                    .route("plan_training", input.clone(), Some("athlete"))
                    .await,
                Err(IntentError::ValidationError(_))
            );
            if i == 0 {
                std::assert_matches!(
                    router.route("plan_training", input, Some("athlete")).await,
                    Err(IntentError::ValidationError(_))
                );
            }
        }
        assert!(
            idempotency
                .execute_with_idempotency("another-tenant", "fp", || async {
                    Ok(IntentOutput::markdown("ok"))
                })
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn invalid_modify_does_not_poison_token() {
        let router = IntentRouter::new(
            vec![Box::new(
                crate::intents::handlers::ModifyTrainingHandler::new(),
            )],
            Arc::new(MockIntervalsClient::default()),
            Arc::new(IdempotencyMiddleware::new()),
        );
        for input in [
            json!({"action": "invalid", "idempotency_token": "one"}),
            json!({"action": "modify", "target_date": "bad", "idempotency_token": "two"}),
            json!({"action": "create", "idempotency_token": "three"}),
            json!({"action": "delete", "idempotency_token": "four"}),
        ] {
            for _ in 0..2 {
                std::assert_matches!(
                    router
                        .route("modify_training", input.clone(), Some("athlete"))
                        .await,
                    Err(IntentError::ValidationError(_))
                );
            }
        }
    }

    #[tokio::test]
    async fn locally_invalid_request_does_not_reserve_its_token() {
        struct ValidatingMockModifyHandler;

        #[async_trait::async_trait]
        impl IntentHandler for ValidatingMockModifyHandler {
            fn name(&self) -> &'static str {
                "modify_training"
            }
            fn description(&self) -> &'static str {
                "mock modify"
            }
            fn input_schema(&self) -> Value {
                json!({})
            }
            fn requires_idempotency_token(&self) -> bool {
                true
            }
            fn validate_before_write(&self, input: &Value) -> Result<(), IntentError> {
                super::super::handlers::ModifyTrainingHandler::validate_before_write(input)
            }
            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                Ok(IntentOutput::new(vec![ContentBlock::text(
                    "Executed modify_training",
                )]))
            }
        }

        let router = IntentRouter::new(
            vec![Box::new(ValidatingMockModifyHandler)],
            Arc::new(MockIntervalsClient::default()),
            Arc::new(IdempotencyMiddleware::new()),
        );
        let invalid = json!({"action": "create", "idempotency_token": "same-token"});
        std::assert_matches!(
            router
                .route("modify_training", invalid, Some("athlete"))
                .await,
            Err(IntentError::ValidationError(_))
        );

        let corrected = json!({
            "action": "create",
            "target_date": "2030-01-01",
            "idempotency_token": "same-token"
        });
        assert!(
            router
                .route("modify_training", corrected, Some("athlete"))
                .await
                .is_ok()
        );
    }

    #[test]
    fn fingerprint_request_is_stable_across_key_order() {
        let a = json!({
            "action": "modify",
            "target_date": "2026-03-23",
            "dry_run": false,
            "idempotency_token": "same"
        });
        let b = json!({
            "idempotency_token": "same",
            "dry_run": false,
            "target_date": "2026-03-23",
            "action": "modify"
        });

        assert_eq!(
            fingerprint_request("modify_training", &a),
            fingerprint_request("modify_training", &b)
        );
    }

    #[test]
    fn fingerprint_request_includes_name() {
        let input = json!({"key": "value"});
        let fp = fingerprint_request("test_intent", &input);
        assert!(fp.starts_with("test_intent:"));
    }

    #[test]
    fn fingerprint_request_nested_objects() {
        let a = json!({
            "outer": {
                "b": 2,
                "a": 1
            }
        });
        let b = json!({
            "outer": {
                "a": 1,
                "b": 2
            }
        });

        assert_eq!(
            fingerprint_request("test", &a),
            fingerprint_request("test", &b)
        );
    }

    #[test]
    fn fingerprint_request_arrays() {
        let input = json!({"items": [3, 1, 2]});
        let fp = fingerprint_request("test", &input);
        assert!(fp.contains("[3,1,2]"));
    }

    #[test]
    fn router_new_initializes_with_handlers() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("test_handler", false)) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());

        let router = IntentRouter::new(handlers, client, idempotency);
        assert_eq!(router.intent_names().len(), 1);
        assert!(router.intent_names().contains(&"test_handler"));
    }

    #[tokio::test]
    async fn router_routes_to_known_handler() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("test_handler", false)) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({"test": "data"});
        let result = router.route("test_handler", input, None).await;

        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(!output.content.is_empty());
    }

    #[tokio::test]
    async fn router_returns_error_for_unknown_handler() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("test_handler", false)) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({});
        let result = router.route("unknown_handler", input, None).await;

        assert!(result.is_err());
        std::assert_matches!(result.unwrap_err(), IntentError::UnknownIntent(_));
    }

    #[test]
    fn router_tool_definitions_returns_all_handlers() {
        let handlers = vec![
            Box::new(MockIntentHandler::new("handler1", false)) as Box<dyn IntentHandler>,
            Box::new(MockIntentHandler::new("handler2", false)) as Box<dyn IntentHandler>,
        ];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let definitions = router.tool_definitions();
        assert_eq!(definitions.len(), 2);

        let names: Vec<&str> = definitions.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"handler1"));
        assert!(names.contains(&"handler2"));
    }

    #[test]
    fn router_get_handler_returns_some_for_known() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("test_handler", false)) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        assert!(router.get_handler("test_handler").is_some());
    }

    #[test]
    fn router_get_handler_returns_none_for_unknown() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("test_handler", false)) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        assert!(router.get_handler("unknown").is_none());
    }

    #[test]
    fn router_debug_format() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("test_handler", false)) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let debug_str = format!("{:?}", router);
        assert!(debug_str.contains("IntentRouter"));
        assert!(debug_str.contains("test_handler"));
    }

    #[tokio::test]
    async fn router_idempotency_dry_run_bypasses_cache() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("idempotent_handler", true))
                as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({
            "idempotency_token": "token1",
            "dry_run": true
        });
        let result = router.route("idempotent_handler", input, None).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn router_idempotency_missing_token_returns_error() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("idempotent_handler", true))
                as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({
            "dry_run": false
        });
        let result = router.route("idempotent_handler", input, None).await;

        assert!(result.is_err());
        std::assert_matches!(result.unwrap_err(), IntentError::ValidationError(_));
    }

    #[tokio::test]
    async fn router_idempotency_with_token_executes_with_cache() {
        use crate::intents::ContentBlock;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static CALL_COUNT: AtomicUsize = AtomicUsize::new(0);

        struct CountingHandler;

        #[async_trait]
        impl IntentHandler for CountingHandler {
            fn name(&self) -> &'static str {
                "counting_handler"
            }

            fn description(&self) -> &'static str {
                "Test handler that counts calls"
            }

            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({})
            }

            fn requires_idempotency_token(&self) -> bool {
                true
            }

            fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
                input
                    .get("idempotency_token")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            }

            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                CALL_COUNT.fetch_add(1, Ordering::SeqCst);
                Ok(IntentOutput::new(vec![ContentBlock::text(format!(
                    "Call {}",
                    CALL_COUNT.load(Ordering::SeqCst)
                ))]))
            }
        }

        let handlers = vec![Box::new(CountingHandler) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        // First call
        let input = json!({
            "idempotency_token": "same-token"
        });
        let result1 = router.route("counting_handler", input.clone(), None).await;
        assert!(result1.is_ok());

        // Second call with same token should use cache
        let result2 = router.route("counting_handler", input, None).await;
        assert!(result2.is_ok());

        // Reset for other tests
        CALL_COUNT.store(0, Ordering::SeqCst);
    }

    #[test]
    fn router_tool_definitions_with_empty_handlers() {
        let handlers: Vec<Box<dyn IntentHandler>> = vec![];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let definitions = router.tool_definitions();
        assert!(definitions.is_empty());
    }

    #[test]
    fn router_intent_names_with_multiple_handlers() {
        let handlers = vec![
            Box::new(MockIntentHandler::new("handler_a", false)) as Box<dyn IntentHandler>,
            Box::new(MockIntentHandler::new("handler_b", false)) as Box<dyn IntentHandler>,
            Box::new(MockIntentHandler::new("handler_c", false)) as Box<dyn IntentHandler>,
        ];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let names = router.intent_names();
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"handler_a"));
        assert!(names.contains(&"handler_b"));
        assert!(names.contains(&"handler_c"));
    }

    #[test]
    fn fingerprint_request_primitives() {
        let input = json!({
            "string": "value",
            "number": 42,
            "boolean": true,
            "null": null
        });
        let fp = fingerprint_request("test", &input);
        assert!(fp.contains("value"));
        assert!(fp.contains("42"));
        assert!(fp.contains("true"));
    }

    #[test]
    fn fingerprint_request_nested_arrays() {
        let a = json!({
            "items": [[1, 2], [3, 4]]
        });
        let b = json!({
            "items": [[1, 2], [3, 4]]
        });
        assert_eq!(
            fingerprint_request("test", &a),
            fingerprint_request("test", &b)
        );
    }

    #[test]
    fn fingerprint_request_different_values() {
        let a = json!({"key": "value1"});
        let b = json!({"key": "value2"});
        assert_ne!(
            fingerprint_request("test", &a),
            fingerprint_request("test", &b)
        );
    }

    #[test]
    fn router_new_with_many_handlers() {
        // Use static handler names to avoid lifetime issues
        let handler_names: Vec<&'static str> = vec![
            "handler_0",
            "handler_1",
            "handler_2",
            "handler_3",
            "handler_4",
            "handler_5",
            "handler_6",
            "handler_7",
            "handler_8",
            "handler_9",
        ];
        let handlers: Vec<Box<dyn IntentHandler>> = handler_names
            .into_iter()
            .map(|name| Box::new(MockIntentHandler::new(name, false)) as Box<dyn IntentHandler>)
            .collect();
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        assert_eq!(router.intent_names().len(), 10);
    }

    #[tokio::test]
    async fn router_route_non_idempotent_handler() {
        let handlers = vec![
            Box::new(MockIntentHandler::new("non_idempotent", false)) as Box<dyn IntentHandler>
        ];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({"data": "test"});
        let result = router.route("non_idempotent", input, None).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn router_route_idempotent_handler_without_token() {
        let handlers = vec![
            Box::new(MockIntentHandler::new("requires_token", true)) as Box<dyn IntentHandler>
        ];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({});
        let result = router.route("requires_token", input, None).await;

        assert!(result.is_err());
        std::assert_matches!(result.unwrap_err(), IntentError::ValidationError(_));
    }

    // ------------------------------------------------------------------
    // route() — error propagation
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn router_route_execution_error_non_idempotent() {
        struct FailingHandler;

        #[async_trait]
        impl IntentHandler for FailingHandler {
            fn name(&self) -> &'static str {
                "failing_handler"
            }
            fn description(&self) -> &'static str {
                "Always fails"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn requires_idempotency_token(&self) -> bool {
                false
            }
            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                Err(IntentError::internal("Simulated failure"))
            }
        }

        let handlers = vec![Box::new(FailingHandler) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let result = router.route("failing_handler", json!({}), None).await;
        assert!(result.is_err());
        std::assert_matches!(result.unwrap_err(), IntentError::InternalError(_));
    }

    #[tokio::test]
    async fn router_route_idempotent_execution_error_inside_closure() {
        struct FailingIdempotentHandler;

        #[async_trait]
        impl IntentHandler for FailingIdempotentHandler {
            fn name(&self) -> &'static str {
                "failing_idempotent"
            }
            fn description(&self) -> &'static str {
                "Fails inside idempotency closure"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn requires_idempotency_token(&self) -> bool {
                true
            }
            fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
                input
                    .get("idempotency_token")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
            }
            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                Err(IntentError::api("API failure inside closure"))
            }
        }

        let handlers = vec![Box::new(FailingIdempotentHandler) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({"idempotency_token": "fail-token"});
        let result = router.route("failing_idempotent", input, None).await;
        assert!(result.is_err());
        std::assert_matches!(result.unwrap_err(), IntentError::ApiClientError(_));
    }

    #[tokio::test]
    async fn router_route_dry_run_execution_error() {
        struct FailingDryRunHandler;

        #[async_trait]
        impl IntentHandler for FailingDryRunHandler {
            fn name(&self) -> &'static str {
                "failing_dry_run"
            }
            fn description(&self) -> &'static str {
                "Fails on dry run execution"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn requires_idempotency_token(&self) -> bool {
                true
            }
            fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
                input
                    .get("idempotency_token")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
            }
            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                Err(IntentError::internal("Dry run failure"))
            }
        }

        let handlers = vec![Box::new(FailingDryRunHandler) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({
            "idempotency_token": "dry-run-token",
            "dry_run": true
        });
        let result = router.route("failing_dry_run", input, None).await;
        assert!(result.is_err());
    }

    // ------------------------------------------------------------------
    // route() — athlete_id = Some(...) branch
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn router_route_with_athlete_id_non_idempotent() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("test_handler", false)) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let result = router
            .route("test_handler", json!({}), Some("athlete_42"))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn router_route_with_athlete_id_idempotent_dry_run() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("idempotent_handler", true))
                as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({
            "idempotency_token": "athlete-token",
            "dry_run": true
        });
        let result = router
            .route("idempotent_handler", input, Some("athlete_99"))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn router_route_with_athlete_id_idempotent_execute() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("idempotent_handler", true))
                as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({"idempotency_token": "athlete-exec-token"});
        let result = router
            .route("idempotent_handler", input, Some("athlete_77"))
            .await;
        assert!(result.is_ok());
    }

    // ------------------------------------------------------------------
    // route() — idempotency fingerprint conflict through router
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn router_idempotency_conflict_different_fingerprint() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("idempotent_handler", true))
                as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input1 = json!({
            "idempotency_token": "conflict-token",
            "data": "first"
        });
        let result1 = router.route("idempotent_handler", input1, None).await;
        assert!(result1.is_ok());

        let input2 = json!({
            "idempotency_token": "conflict-token",
            "data": "second"
        });
        let result2 = router.route("idempotent_handler", input2, None).await;
        assert!(result2.is_err());
        std::assert_matches!(result2.unwrap_err(), IntentError::IdempotencyConflict(_));
    }

    // ------------------------------------------------------------------
    // route() — dry_run edge cases (non-bool, null, explicit false)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn router_route_dry_run_false_explicit() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("idempotent_handler", true))
                as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({
            "idempotency_token": "explicit-false",
            "dry_run": false
        });
        let result = router.route("idempotent_handler", input, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn router_route_dry_run_null() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("idempotent_handler", true))
                as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({
            "idempotency_token": "null-dry-run",
            "dry_run": null
        });
        let result = router.route("idempotent_handler", input, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn router_route_dry_run_non_bool() {
        let handlers =
            vec![Box::new(MockIntentHandler::new("idempotent_handler", true))
                as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input = json!({
            "idempotency_token": "string-dry-run",
            "dry_run": "yes"
        });
        let result = router.route("idempotent_handler", input, None).await;
        assert!(result.is_ok());
    }

    // ------------------------------------------------------------------
    // fingerprint_request edge cases
    // ------------------------------------------------------------------

    #[test]
    fn fingerprint_request_empty_object() {
        let fp = fingerprint_request("test", &json!({}));
        assert_eq!(fp, "test:{}");
    }

    #[test]
    fn fingerprint_request_empty_array() {
        let fp = fingerprint_request("test", &json!({"items": []}));
        assert!(fp.contains("[]"));
    }

    #[test]
    fn fingerprint_request_deep_nesting() {
        let a = json!({
            "level1": {
                "level2": {
                    "level3": {
                        "value": 42
                    }
                }
            }
        });
        let b = json!({
            "level1": {
                "level2": {
                    "level3": {
                        "value": 42
                    }
                }
            }
        });
        assert_eq!(
            fingerprint_request("test", &a),
            fingerprint_request("test", &b)
        );
    }

    #[test]
    fn fingerprint_request_different_deep_values() {
        let a = json!({
            "level1": {
                "level2": {
                    "value": "a"
                }
            }
        });
        let b = json!({
            "level1": {
                "level2": {
                    "value": "b"
                }
            }
        });
        assert_ne!(
            fingerprint_request("test", &a),
            fingerprint_request("test", &b)
        );
    }

    #[test]
    fn fingerprint_request_mixed_nesting() {
        let a = json!({
            "outer": [
                {"key": "value"},
                [1, 2, {"nested": true}]
            ]
        });
        let b = json!({
            "outer": [
                {"key": "value"},
                [1, 2, {"nested": true}]
            ]
        });
        assert_eq!(
            fingerprint_request("test", &a),
            fingerprint_request("test", &b)
        );
    }

    // ------------------------------------------------------------------
    // router — concurrent idempotency safety
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn router_idempotency_cache_hit_after_miss() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        struct CountHandler;

        #[async_trait]
        impl IntentHandler for CountHandler {
            fn name(&self) -> &'static str {
                "count_handler"
            }
            fn description(&self) -> &'static str {
                "Counts executions"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn requires_idempotency_token(&self) -> bool {
                true
            }
            fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
                input
                    .get("idempotency_token")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
            }
            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                COUNTER.fetch_add(1, Ordering::SeqCst);
                Ok(IntentOutput::new(vec![ContentBlock::text("done")]))
            }
        }

        let handlers = vec![Box::new(CountHandler) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let input1 = json!({"idempotency_token": "count-token", "dry_run": false});
        let r1 = router.route("count_handler", input1.clone(), None).await;
        assert!(r1.is_ok());

        let input2 = json!({"idempotency_token": "count-token", "dry_run": false});
        let r2 = router.route("count_handler", input2, None).await;
        assert!(r2.is_ok());

        assert_eq!(
            COUNTER.load(Ordering::SeqCst),
            1,
            "handler should execute only once"
        );
        COUNTER.store(0, Ordering::SeqCst);
    }

    // ------------------------------------------------------------------
    // route() — exercises MockClient methods via handler
    // ------------------------------------------------------------------

    struct ClientExercisingHandler;

    #[async_trait]
    impl IntentHandler for ClientExercisingHandler {
        fn name(&self) -> &'static str {
            "client_exerciser"
        }
        fn description(&self) -> &'static str {
            "Exercises multiple client methods"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({})
        }
        fn requires_idempotency_token(&self) -> bool {
            false
        }
        async fn execute(
            &self,
            _input: Value,
            client: Arc<dyn IntervalsClient>,
            _idempotency_cache: Option<&IdempotencyCache>,
        ) -> Result<IntentOutput, IntentError> {
            let _ = client.get_athlete_profile().await;
            let _ = client.get_recent_activities(None, None).await;
            let _ = client.get_events(None, None).await;
            let _ = client.get_gear_list().await;
            let _ = client.get_sport_settings().await;
            let _ = client.get_fitness_summary().await;
            let _ = client.get_workout_library().await;
            let _ = client.list_routes().await;
            let _ = client.get_event("evt_1").await;
            let _ = client.get_route(1, false).await;
            let _ = client.get_route_similarity(1, 2).await;
            let _ = client.get_weather_config().await;
            let _ = client.get_hr_curves(None, "cycling").await;
            let _ = client.get_pace_curves(None, "running").await;
            let _ = client.get_power_curves(None, "cycling").await;
            let _ = client.get_wellness(None).await;
            let _ = client.get_upcoming_workouts(None, None, None).await;
            let _ = client.get_hr_histogram("act_1").await;
            let _ = client.get_power_histogram("act_1").await;
            let _ = client.get_pace_histogram("act_1").await;
            let _ = client.get_gap_histogram("act_1").await;
            let _ = client.get_activity_details("act_1").await;
            let _ = client.get_activity_intervals("act_1").await;
            let _ = client.get_activity_streams("act_1", None).await;
            let _ = client.search_activities("run", None).await;
            let _ = client.get_best_efforts("act_1", None).await;
            let _ = client.get_activities_around("act_1", None, None).await;
            let _ = client
                .search_intervals(30, 120, 80, 120, None, None, None, None)
                .await;
            Ok(IntentOutput::new(vec![ContentBlock::text("done")]))
        }
    }

    #[tokio::test]
    async fn router_route_exercises_client_methods() {
        setup_tracing();
        let handlers = vec![Box::new(ClientExercisingHandler) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let result = router.route("client_exerciser", json!({}), None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn router_route_exercises_client_methods_with_athlete_id() {
        setup_tracing();
        let handlers = vec![Box::new(ClientExercisingHandler) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let result = router
            .route("client_exerciser", json!({}), Some("athlete_123"))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn router_idempotency_does_not_retry_unknown_outcome_after_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static TRY_COUNT: AtomicUsize = AtomicUsize::new(0);

        struct FailOnceHandler;

        #[async_trait]
        impl IntentHandler for FailOnceHandler {
            fn name(&self) -> &'static str {
                "fail_once"
            }
            fn description(&self) -> &'static str {
                "Fails on first call, succeeds on second"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn requires_idempotency_token(&self) -> bool {
                true
            }
            fn extract_idempotency_token(&self, input: &Value) -> Option<String> {
                input
                    .get("idempotency_token")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
            }
            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                let attempt = TRY_COUNT.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    Err(IntentError::internal("First attempt fails"))
                } else {
                    Ok(IntentOutput::new(vec![ContentBlock::text("success")]))
                }
            }
        }

        let handlers = vec![Box::new(FailOnceHandler) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        // First call fails; its upstream outcome is unknown.
        let input1 = json!({"idempotency_token": "fail-once-token"});
        let r1 = router.route("fail_once", input1, None).await;
        assert!(r1.is_err());

        // A retry must fail without executing the handler again.
        let input2 = json!({"idempotency_token": "fail-once-token"});
        let r2 = router.route("fail_once", input2, None).await;
        std::assert_matches!(
            r2, Err(IntentError::InternalError(message)) if message.contains("unknown outcome")
        );

        assert_eq!(
            TRY_COUNT.load(Ordering::SeqCst),
            1,
            "must not repeat an action with an unknown outcome"
        );
        TRY_COUNT.store(0, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn mutating_intent_pre_flight_cancel_skips_journal_and_upstream() {
        use crate::content::{CancellationSignal, ExecutionContext, NoopProgressReporter};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TrackingMutationHandler {
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl IntentHandler for TrackingMutationHandler {
            fn name(&self) -> &'static str {
                "track_mutation"
            }
            fn description(&self) -> &'static str {
                "mutation"
            }
            fn input_schema(&self) -> Value {
                json!({})
            }
            fn requires_idempotency_token(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(IntentOutput::markdown("mutated"))
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let handlers = vec![Box::new(TrackingMutationHandler {
            calls: Arc::clone(&calls),
        }) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let cancel = CancellationSignal::new();
        cancel.cancel();
        let ctx = ExecutionContext::new(cancel, Arc::new(NoopProgressReporter));

        let err = router
            .route_with_context(
                "track_mutation",
                json!({"idempotency_token": "tok-preflight-1"}),
                None,
                None,
                None,
                &ctx,
            )
            .await
            .expect_err("pre-flight cancelled mutation must fail");
        std::assert_matches!(err, IntentError::Cancelled(_), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Because pre-flight cancellation never reserved the journal entry,
        // a subsequent non-cancelled call with the same token succeeds cleanly.
        let ok = router
            .route_with_context(
                "track_mutation",
                json!({"idempotency_token": "tok-preflight-1"}),
                None,
                None,
                None,
                &ExecutionContext::noop(),
            )
            .await;
        assert!(ok.is_ok(), "{ok:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mutating_intent_mid_flight_cancel_still_completes_journal() {
        use crate::content::{CancellationSignal, ExecutionContext, NoopProgressReporter};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MidFlightCancelMutationHandler {
            calls: Arc<AtomicUsize>,
            cancel: CancellationSignal,
        }

        #[async_trait::async_trait]
        impl IntentHandler for MidFlightCancelMutationHandler {
            fn name(&self) -> &'static str {
                "mid_flight_mutation"
            }
            fn description(&self) -> &'static str {
                "mutation"
            }
            fn input_schema(&self) -> Value {
                json!({})
            }
            fn requires_idempotency_token(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _idempotency_cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                // Simulate client cancelling after upstream dispatch already started.
                self.cancel.cancel();
                tokio::task::yield_now().await;
                Ok(IntentOutput::markdown("mutated"))
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationSignal::new();
        let handlers = vec![Box::new(MidFlightCancelMutationHandler {
            calls: Arc::clone(&calls),
            cancel: cancel.clone(),
        }) as Box<dyn IntentHandler>];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        let ctx = ExecutionContext::new(cancel, Arc::new(NoopProgressReporter));
        let res = router
            .route_with_context(
                "mid_flight_mutation",
                json!({"idempotency_token": "tok-midflight-1", "dry_run": true}),
                None,
                None,
                None,
                &ctx,
            )
            .await;
        assert!(
            res.is_ok(),
            "in-flight journaled mutation must finish: {res:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Replaying the same token returns the journaled result without re-executing upstream.
        let replay = router
            .route_with_context(
                "mid_flight_mutation",
                json!({"idempotency_token": "tok-midflight-1", "dry_run": true}),
                None,
                None,
                None,
                &ExecutionContext::noop(),
            )
            .await;
        assert!(replay.is_ok(), "{replay:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn router_dispatches_manage_gear_and_profile_idempotency_polymorphically() {
        let handlers: Vec<Box<dyn IntentHandler>> = vec![
            Box::new(super::super::handlers::ManageGearHandler::new()),
            Box::new(super::super::handlers::ManageProfileHandler::new()),
        ];
        let client = Arc::new(MockIntervalsClient::default());
        let idempotency = Arc::new(IdempotencyMiddleware::new());
        let router = IntentRouter::new(handlers, client, idempotency);

        // Read-only actions do not require an idempotency token.
        let gear_list = router
            .route("manage_gear", json!({"action": "list"}), None)
            .await;
        assert!(gear_list.is_ok(), "{gear_list:?}");

        // Mutating manage_gear actions require an idempotency token via OCP hook.
        let gear_add_missing_token = router
            .route(
                "manage_gear",
                json!({"action": "add", "new_gear_name": "Pegasus"}),
                None,
            )
            .await;
        std::assert_matches!(
            gear_add_missing_token,
            Err(IntentError::ValidationError(msg)) if msg.contains("Idempotency token required")
        );

        // Local validation runs before reserving the journal token for manage_gear.
        let gear_add_missing_name = router
            .route(
                "manage_gear",
                json!({"action": "add", "idempotency_token": "gear-tok-1"}),
                None,
            )
            .await;
        std::assert_matches!(
            gear_add_missing_name,
            Err(IntentError::ValidationError(msg)) if msg.contains("new_gear_name")
        );

        // Mutating manage_profile action requires idempotency token via OCP hook.
        let profile_missing_token = router
            .route(
                "manage_profile",
                json!({"action": "update_thresholds", "new_aet_hr": 150, "new_lt_hr": 170}),
                None,
            )
            .await;
        std::assert_matches!(
            profile_missing_token,
            Err(IntentError::ValidationError(msg)) if msg.contains("Idempotency token required")
        );
    }

    #[tokio::test]
    async fn router_invokes_handler_enrich_output_polymorphically() {
        struct EnrichingHandler;

        #[async_trait]
        impl IntentHandler for EnrichingHandler {
            fn name(&self) -> &'static str {
                "custom_enrich"
            }

            fn description(&self) -> &'static str {
                "Test enriching handler"
            }

            fn input_schema(&self) -> Value {
                json!({"type": "object"})
            }

            async fn execute(
                &self,
                _input: Value,
                _client: Arc<dyn IntervalsClient>,
                _cache: Option<&IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                Ok(IntentOutput::markdown("base"))
            }

            async fn enrich_output(
                &self,
                output: &mut IntentOutput,
                _client: &dyn IntervalsClient,
            ) {
                output.note = Some("enriched via OCP hook".to_string());
            }
        }

        let router = IntentRouter::new(
            vec![Box::new(EnrichingHandler)],
            Arc::new(MockIntervalsClient::default()),
            Arc::new(IdempotencyMiddleware::new()),
        );
        let output = router
            .route("custom_enrich", json!({}), None)
            .await
            .expect("custom_enrich should succeed");
        assert_eq!(output.note.as_deref(), Some("enriched via OCP hook"));
    }
    #[tokio::test]
    async fn typed_inputs_reject_mistyped_optional_fields_before_execution() {
        use super::super::handlers::{
            ManageGearHandler, ManageProfileHandler, ModifyTrainingHandler, PlanTrainingHandler,
        };
        let cases: Vec<(Box<dyn IntentHandler>, Value)> = vec![
            (
                Box::new(ManageGearHandler::new()),
                json!({"action":"list","gear_type":42}),
            ),
            (
                Box::new(ManageProfileHandler::new()),
                json!({"action":"get","sections":42}),
            ),
            (
                Box::new(PlanTrainingHandler::new()),
                json!({"period_start":"next_monday","period_end":"12weeks","adaptive":"yes","idempotency_token":"typed"}),
            ),
            (
                Box::new(ModifyTrainingHandler::new()),
                json!({"action":"create","target_date":"2026-12-20","new_name":"Run","dry_run":"true","idempotency_token":"typed"}),
            ),
        ];
        for (handler, input) in cases {
            let result = handler
                .execute(input, Arc::new(MockIntervalsClient::default()), None)
                .await;
            std::assert_matches!(
                result,
                Err(IntentError::ValidationError(_)),
                "{}: {result:?}",
                handler.name()
            );
        }
    }

    #[tokio::test]
    async fn route_with_client_and_context_uses_per_request_client_without_rebuilding_router() {
        struct ClientNameHandler;

        #[async_trait::async_trait]
        impl IntentHandler for ClientNameHandler {
            fn name(&self) -> &'static str {
                "probe_client"
            }

            fn description(&self) -> &'static str {
                "Probe client"
            }

            fn input_schema(&self) -> Value {
                json!({"type": "object"})
            }

            async fn execute(
                &self,
                _input: Value,
                client: Arc<dyn IntervalsClient>,
                _cache: Option<&crate::intents::IdempotencyCache>,
            ) -> Result<IntentOutput, IntentError> {
                let profile = client
                    .get_athlete_profile()
                    .await
                    .map_err(|e| IntentError::api(e.to_string()))?;
                Ok(IntentOutput::markdown(profile.id))
            }
        }

        let default_client = MockIntervalsClient {
            athlete_profile: Some(intervals_icu_client::AthleteProfile {
                id: "default-athlete".to_string(),
                name: None,
            }),
            ..MockIntervalsClient::default()
        };

        let request_client = MockIntervalsClient {
            athlete_profile: Some(intervals_icu_client::AthleteProfile {
                id: "tenant-athlete-42".to_string(),
                name: None,
            }),
            ..MockIntervalsClient::default()
        };

        let router = IntentRouter::new(
            vec![Box::new(ClientNameHandler)],
            Arc::new(default_client),
            Arc::new(IdempotencyMiddleware::new()),
        );

        let output = router
            .route_with_client_and_context(
                Arc::new(request_client),
                "probe_client",
                json!({}),
                RouteScope {
                    athlete_id: Some("tenant-athlete-42"),
                    base_url: Some("https://intervals.icu"),
                    owner: Some("jwt-owner-1"),
                },
                &ExecutionContext::noop(),
            )
            .await
            .expect("per-request client dispatch should succeed");

        let rendered = match &output.content[0] {
            crate::intents::ContentBlock::Markdown { markdown } => markdown.as_str(),
            _ => "",
        };
        assert_eq!(rendered, "tenant-athlete-42");
    }
}
