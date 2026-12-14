//! # Intervals.icu MCP Server
//!
//! Model Context Protocol server that exposes Intervals.icu training data
//! as AI-agent tools (intents).  Built on top of `intervals_icu_client`.
//!
//! ## Layout
//!
//! - [`engines`] — domain logic: analysis, metrics, fetch orchestration
//! - [`intents`] — MCP tool handlers (intents) and routing
//! - [`auth`] — JWT-based authentication for multi-tenant HTTP mode
//! - [`domains`] — domain types and value objects
//! - [`metrics`] — Prometheus metrics recording
//! - [`dynamic`] — dynamic OpenAPI-driven tool registry
//! - [`token_registry`] — server-side record of issued tokens (ADR-0011)

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rmcp::ErrorData;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CompleteRequestParams, CompleteResult, CompletionInfo,
    GetPromptRequestParams, GetPromptResponse, GetPromptResult, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    Prompt, PromptArgument, PromptMessage, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Reference, ResourceContents, Role, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use secrecy::SecretString;

use crate::auth::{DecryptedCredentials, HttpBaseUrl};

use crate::intents::handlers::{
    AnalyzeRaceHandler, AnalyzeTrainingHandler, AnnotateActivityHandler, AssessRecoveryHandler,
    ComparePeriodsHandler, ManageGearHandler, ManageProfileHandler, ModifyTrainingHandler,
    PlanTrainingHandler, TrackProgressHandler,
};
use crate::intents::journal::OperationJournal;
use crate::intents::{
    IdempotencyMiddleware, IntentRouter, intent_error_to_call_tool_result,
    intent_error_to_error_data, intent_output_to_call_tool_result_with_fallback,
};
use intervals_icu_client::IntervalsClient;

pub mod auth;
pub mod auth_ui;
pub mod compact;
pub mod content;
pub mod domains;
pub mod dynamic;
pub mod engines;
pub mod intents;
pub mod metrics;
pub mod session;
pub(crate) mod state_store;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod token_registry;

// Infrastructure modules: kept private at the crate root, with the
// previously root-level public items re-exported below so existing
// `intervals_icu_mcp::…` paths stay stable.
mod http_middleware;
mod http_server;
mod observability;
mod skills;

pub use http_middleware::{ClientIp, RequestId};
pub use http_server::{
    apply_public_base_path, build_mcp_rmcp_config, build_mcp_rmcp_config_with_origins,
    normalize_base_path, run_http_server,
};
pub use observability::init_tracing;

fn all_intent_handlers() -> Vec<Box<dyn intents::IntentHandler>> {
    vec![
        Box::new(PlanTrainingHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(AnalyzeTrainingHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(ModifyTrainingHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(ComparePeriodsHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(AssessRecoveryHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(ManageProfileHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(ManageGearHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(AnalyzeRaceHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(TrackProgressHandler::new()) as Box<dyn intents::IntentHandler>,
        Box::new(AnnotateActivityHandler::new()) as Box<dyn intents::IntentHandler>,
    ]
}

#[derive(Clone)]
pub struct IntervalsMcpHandler {
    client: Arc<dyn IntervalsClient>,
    dynamic_runtime: dynamic::DynamicRuntime,
    intent_router: Arc<IntentRouter>,
    stdio_scope: Option<Arc<StdioOperationScope>>,
    transports: Arc<
        Mutex<HashMap<(String, String), intervals_icu_client::http_client::IntervalsTransport>>,
    >,
    dynamic_runtimes: Arc<Mutex<HashMap<String, Arc<dynamic::DynamicRuntime>>>>,
}

struct StdioOperationScope {
    base_url: String,
    athlete_id: String,
}

impl IntervalsMcpHandler {
    #[must_use]
    pub fn new(client: Arc<dyn IntervalsClient>) -> Self {
        Self::with_dynamic_runtime(client, dynamic::DynamicRuntime::from_env())
    }

    /// Create a non-durable handler for multi-tenant embedding.
    /// Standard HTTP startup uses `new_multi_tenant_with_journal` instead.
    pub fn new_multi_tenant() -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self::with_dynamic_runtime(
            Self::placeholder_client()?,
            dynamic::DynamicRuntime::from_env(),
        ))
    }

    pub(crate) fn new_multi_tenant_with_journal(
        journal: OperationJournal,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self::with_dynamic_runtime_and_journal(
            Self::placeholder_client()?,
            dynamic::DynamicRuntime::from_env(),
            journal,
        ))
    }

    fn placeholder_client() -> Result<Arc<dyn IntervalsClient>, Box<dyn std::error::Error>> {
        Ok(Arc::new(
            intervals_icu_client::http_client::ReqwestIntervalsClient::new(
                "https://intervals.icu",
                "placeholder".to_string(),
                SecretString::new("placeholder".into()),
            )?,
        ))
    }

    /// Create a non-durable handler around a custom client and runtime.
    /// Use the standard server entry points for SQLite-backed mutation safety.
    #[must_use]
    pub fn with_dynamic_runtime(
        client: Arc<dyn IntervalsClient>,
        dynamic_runtime: dynamic::DynamicRuntime,
    ) -> Self {
        Self::with_parts(
            client,
            dynamic_runtime,
            Arc::new(IdempotencyMiddleware::new()),
        )
    }

    pub(crate) fn with_dynamic_runtime_and_journal(
        client: Arc<dyn IntervalsClient>,
        dynamic_runtime: dynamic::DynamicRuntime,
        journal: OperationJournal,
    ) -> Self {
        Self::with_parts(
            client,
            dynamic_runtime,
            Arc::new(IdempotencyMiddleware::with_journal(journal)),
        )
    }

    fn with_parts(
        client: Arc<dyn IntervalsClient>,
        dynamic_runtime: dynamic::DynamicRuntime,
        idempotency: Arc<IdempotencyMiddleware>,
    ) -> Self {
        // Phase 2B (ADR-0001): when dynamic dispatch is enabled via
        // env var, wrap the typed client in `DynamicClientAdapter` so
        // mapped trait methods dispatch through the OpenAPI runtime;
        // everything else falls back to the typed path. Disabled by
        // default — flip with `INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED=1`
        // after Phase 2C proves a real call site.
        let client: Arc<dyn IntervalsClient> = if dynamic_dispatch_enabled() {
            Arc::new(dynamic::DynamicClientAdapter::new(
                Arc::new(dynamic_runtime.clone()),
                client,
            ))
        } else {
            client
        };

        let handlers = all_intent_handlers();
        let intent_router = Arc::new(IntentRouter::new(handlers, client.clone(), idempotency));

        Self {
            client,
            dynamic_runtime,
            intent_router,
            stdio_scope: None,
            transports: Arc::new(Mutex::new(HashMap::new())),
            dynamic_runtimes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[must_use]
    pub fn tool_count(&self) -> usize {
        self.intent_router.tool_definitions().len() + if read_only_query_enabled() { 2 } else { 0 }
    }

    #[must_use]
    fn public_tools(&self) -> Vec<rmcp::model::Tool> {
        let intent_tools = self.intent_router.tool_definitions();
        let extra = if read_only_query_enabled() { 2 } else { 0 };
        let mut public_tools: Vec<rmcp::model::Tool> =
            Vec::with_capacity(intent_tools.len() + extra);

        for tool_def in &intent_tools {
            let input_schema_arc = std::sync::Arc::new(
                tool_def
                    .input_schema
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            let output_schema_arc = tool_def
                .output_schema
                .as_ref()
                .map(|schema| std::sync::Arc::new(schema.as_object().cloned().unwrap_or_default()));

            let title = tool_def
                .title
                .clone()
                .unwrap_or_else(|| tool_def.name.clone());
            let mut tool = rmcp::model::Tool::new(
                tool_def.name.clone(),
                tool_def.description.clone(),
                input_schema_arc,
            )
            .with_title(title);

            if let Some(output_schema) = output_schema_arc {
                tool = tool.with_raw_output_schema(output_schema);
            }

            if let Some(ann) = tool_def.annotations {
                tool = tool.annotate(
                    rmcp::model::ToolAnnotations::new()
                        .read_only(ann.read_only)
                        .destructive(ann.destructive)
                        .idempotent(ann.idempotent)
                        .open_world(ann.open_world),
                );
            }

            public_tools.push(tool);
        }

        if read_only_query_enabled() {
            public_tools.push(dynamic::raw_query::discover_raw_data_tool());
            public_tools.push(dynamic::raw_query::query_raw_data_tool());
        }

        public_tools
    }

    pub async fn preload_dynamic_registry(&self) -> usize {
        let result: Result<std::sync::Arc<dynamic::DynamicRegistry>, _> =
            self.dynamic_runtime.ensure_registry().await;
        match result {
            Ok(registry) => registry.len(),
            Err(err) => {
                tracing::warn!(
                    error = %err.message,
                    "failed to preload dynamic OpenAPI registry"
                );
                0
            }
        }
    }

    #[must_use]
    fn request_parts(extensions: &rmcp::model::Extensions) -> Option<&axum::http::request::Parts> {
        extensions.get::<axum::http::request::Parts>()
    }

    #[must_use]
    fn request_credentials(extensions: &rmcp::model::Extensions) -> Option<DecryptedCredentials> {
        Self::request_parts(extensions)
            .and_then(|parts| parts.extensions.get::<DecryptedCredentials>())
            .cloned()
    }

    #[must_use]
    fn request_base_url(extensions: &rmcp::model::Extensions) -> Option<String> {
        Self::request_parts(extensions)
            .and_then(|parts| parts.extensions.get::<HttpBaseUrl>())
            .map(|base_url| base_url.0.clone())
    }

    #[must_use]
    fn request_request_id(extensions: &rmcp::model::Extensions) -> Option<String> {
        Self::request_parts(extensions)
            .and_then(|parts| parts.extensions.get::<RequestId>())
            .map(|request_id| request_id.0.clone())
    }

    /// Client identity from either per-request `2026-07-28` `_meta` or the
    /// legacy `initialize` handshake (`clientInfo`).
    fn request_client(context: &RequestContext<RoleServer>) -> (String, String) {
        context
            .client_info()
            .map(|info| (info.name, info.version))
            .unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()))
    }

    #[must_use]
    fn cached_dynamic_runtime(&self, base_url: &str) -> Option<Arc<dynamic::DynamicRuntime>> {
        let mut runtimes = self.dynamic_runtimes.lock().ok()?;
        let key = base_url.trim_end_matches('/').to_owned();
        if !runtimes.contains_key(&key) {
            if runtimes.len() >= 128 {
                let evicted = runtimes
                    .iter()
                    .find(|(_, runtime)| Arc::strong_count(runtime) == 1)
                    .map(|(key, _)| key.clone())?;
                runtimes.remove(&evicted);
            }
            runtimes.insert(
                key.clone(),
                Arc::new(self.dynamic_runtime.for_request(base_url)),
            );
        }
        runtimes.get(&key).cloned()
    }

    #[must_use]
    fn transport_for_request(
        &self,
        base_url: &str,
        athlete_id: &str,
    ) -> Option<intervals_icu_client::http_client::IntervalsTransport> {
        let mut transports = self.transports.lock().ok()?;
        let key = (
            base_url.trim_end_matches('/').to_owned(),
            athlete_id.to_owned(),
        );
        if !transports.contains_key(&key) {
            if transports.len() >= 128 {
                let evicted = transports
                    .iter()
                    .find(|(_, transport)| !transport.is_in_use())
                    .map(|(key, _)| key.clone())?;
                transports.remove(&evicted);
            }
            transports.insert(
                key.clone(),
                intervals_icu_client::http_client::IntervalsTransport::new().ok()?,
            );
        }
        transports.get(&key).cloned()
    }

    #[must_use]
    fn dynamic_runtime_for_request(
        &self,
        extensions: &rmcp::model::Extensions,
    ) -> Option<(dynamic::DynamicRuntime, DecryptedCredentials)> {
        let credentials = Self::request_credentials(extensions)?;
        let base_url = Self::request_base_url(extensions)
            .unwrap_or_else(|| "https://intervals.icu".to_string());
        let runtime = self.cached_dynamic_runtime(&base_url)?;
        let transport = self.transport_for_request(&base_url, &credentials.athlete_id)?;
        let typed = intervals_icu_client::http_client::ReqwestIntervalsClient::with_transport(
            &base_url,
            credentials.athlete_id.clone(),
            credentials.api_key.clone(),
            &transport,
        );
        Some((runtime.with_typed_client(typed), credentials))
    }

    #[must_use]
    fn client_for_extensions(
        &self,
        extensions: &rmcp::model::Extensions,
    ) -> Option<Arc<dyn IntervalsClient>> {
        let credentials = Self::request_credentials(extensions)?;
        let base_url = Self::request_base_url(extensions)
            .unwrap_or_else(|| "https://intervals.icu".to_string());

        let runtime = if dynamic_dispatch_enabled() {
            self.cached_dynamic_runtime(&base_url)
        } else {
            None
        };
        let transport = self.transport_for_request(&base_url, &credentials.athlete_id)?;
        let typed = intervals_icu_client::http_client::ReqwestIntervalsClient::with_transport(
            &base_url,
            credentials.athlete_id.clone(),
            credentials.api_key.clone(),
            &transport,
        );
        let client: Arc<dyn IntervalsClient> = Arc::new(typed.clone());
        Some(match runtime {
            Some(runtime) => Arc::new(dynamic::DynamicClientAdapter::for_request(
                Arc::new(runtime.with_typed_client(typed)),
                client,
                credentials,
            )),
            None => client,
        })
    }

    fn resolve_request_client(
        &self,
        extensions: &rmcp::model::Extensions,
    ) -> Result<Arc<dyn IntervalsClient>, ErrorData> {
        match self.client_for_extensions(extensions) {
            Some(client) => Ok(client),
            None if Self::request_credentials(extensions).is_some() => Err(
                ErrorData::internal_error("failed to create request client", None),
            ),
            None => Ok(self.client.clone()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_raw_query_tool(
        &self,
        tool_name: &str,
        args: rmcp::model::JsonObject,
        context: &RequestContext<RoleServer>,
        athlete_id: Option<&str>,
        request_id: Option<&str>,
        client_name: &str,
        client_version: &str,
        started: std::time::Instant,
    ) -> Result<CallToolResponse, ErrorData> {
        let (runtime, credentials) = if Self::request_credentials(&context.extensions).is_some() {
            let Some((runtime, credentials)) =
                self.dynamic_runtime_for_request(&context.extensions)
            else {
                return Err(ErrorData::internal_error(
                    "failed to create request dynamic runtime",
                    None,
                ));
            };
            (runtime, Some(credentials))
        } else {
            (self.dynamic_runtime.clone(), None)
        };

        let (registry, spec_source) = match runtime.ensure_registry_with_source().await {
            Ok(loaded) => loaded,
            Err(err) => {
                let elapsed = started.elapsed();
                metrics::record_raw_query(tool_name, "registry_unavailable");
                metrics::record_tool_call(tool_name, false, elapsed.as_secs_f64());
                tracing::warn!(
                    athlete_id = athlete_id.unwrap_or("unknown"),
                    client_name = %client_name,
                    client_version = %client_version,
                    tool = %tool_name,
                    request_id = request_id.unwrap_or("unknown"),
                    outcome = "registry_unavailable",
                    latency_ms = elapsed.as_millis(),
                    error = ?err,
                    "raw query registry load failed"
                );
                return Err(err);
            }
        };

        if let Some(aid) = athlete_id {
            metrics::record_athlete_activity(aid);
        }

        match tool_name {
            "discover_raw_data" => {
                let result = dynamic::raw_query::execute_discover_raw_data(
                    &registry,
                    spec_source,
                    Some(args),
                );
                let elapsed = started.elapsed();
                let latency_ms = elapsed.as_millis();
                match result {
                    Ok(response) => {
                        let (is_error, response_bytes) = match &response {
                            rmcp::model::CallToolResponse::Complete(result) => (
                                result.is_error == Some(true),
                                intents::types::structured_response_bytes(result),
                            ),
                            _ => (false, 0),
                        };
                        let outcome = if is_error { "policy_denied" } else { "success" };
                        metrics::record_raw_query(tool_name, outcome);
                        metrics::record_tool_call(
                            tool_name,
                            outcome == "success",
                            elapsed.as_secs_f64(),
                        );
                        tracing::info!(
                            athlete_id = athlete_id.unwrap_or("unknown"),
                            client_name = %client_name,
                            client_version = %client_version,
                            tool = %tool_name,
                            spec_source = spec_source.as_str(),
                            request_id = request_id.unwrap_or("unknown"),
                            outcome,
                            latency_ms,
                            response_bytes,
                            "raw query tool completed"
                        );
                        Ok(response)
                    }
                    Err(err) => {
                        metrics::record_raw_query(tool_name, "validation_error");
                        metrics::record_tool_call(tool_name, false, elapsed.as_secs_f64());
                        tracing::warn!(
                            athlete_id = athlete_id.unwrap_or("unknown"),
                            client_name = %client_name,
                            client_version = %client_version,
                            tool = %tool_name,
                            spec_source = spec_source.as_str(),
                            request_id = request_id.unwrap_or("unknown"),
                            outcome = "validation_error",
                            latency_ms,
                            error = ?err,
                            "raw query tool failed"
                        );
                        Err(err)
                    }
                }
            }
            "query_raw_data" => {
                let (exec_ctx, cancel_bridge_task) = execution_context_from_request(context);
                exec_ctx
                    .report_progress(0.0, Some(1.0), Some("Querying Intervals.icu raw endpoint"))
                    .await;
                let result = dynamic::raw_query::execute_query_raw_data(
                    &runtime,
                    credentials.as_ref(),
                    &registry,
                    spec_source,
                    Some(args),
                )
                .await;
                cancel_bridge_task.abort();
                if result.is_ok() {
                    exec_ctx
                        .report_progress(1.0, Some(1.0), Some("Raw query completed"))
                        .await;
                }
                let elapsed = started.elapsed();
                let latency_ms = elapsed.as_millis();
                match result {
                    Ok((response, telemetry)) => {
                        let outcome = telemetry.outcome.as_str();
                        let success =
                            telemetry.outcome == dynamic::raw_query::RawQueryOutcome::Success;
                        metrics::record_raw_query(tool_name, outcome);
                        metrics::record_tool_call(tool_name, success, elapsed.as_secs_f64());
                        if success && latency_ms < SLOW_TOOL_CALL_MS {
                            tracing::info!(
                                athlete_id = athlete_id.unwrap_or("unknown"),
                                client_name = %client_name,
                                client_version = %client_version,
                                tool = %tool_name,
                                operation_id = %telemetry.operation_id,
                                spec_source = telemetry.spec_source.as_str(),
                                request_id = request_id.unwrap_or("unknown"),
                                outcome,
                                latency_ms,
                                response_bytes = telemetry.response_bytes,
                                redacted_count = telemetry.redacted_count,
                                "raw query tool completed"
                            );
                        } else {
                            tracing::warn!(
                                athlete_id = athlete_id.unwrap_or("unknown"),
                                client_name = %client_name,
                                client_version = %client_version,
                                tool = %tool_name,
                                operation_id = %telemetry.operation_id,
                                spec_source = telemetry.spec_source.as_str(),
                                request_id = request_id.unwrap_or("unknown"),
                                outcome,
                                latency_ms,
                                response_bytes = telemetry.response_bytes,
                                redacted_count = telemetry.redacted_count,
                                "raw query tool completed"
                            );
                        }
                        Ok(response)
                    }
                    Err(err) => {
                        let outcome = if err.code == rmcp::model::ErrorCode::INVALID_PARAMS {
                            "validation_error"
                        } else {
                            "upstream_error"
                        };
                        metrics::record_raw_query(tool_name, outcome);
                        metrics::record_tool_call(tool_name, false, elapsed.as_secs_f64());
                        tracing::warn!(
                            athlete_id = athlete_id.unwrap_or("unknown"),
                            client_name = %client_name,
                            client_version = %client_version,
                            tool = %tool_name,
                            spec_source = spec_source.as_str(),
                            request_id = request_id.unwrap_or("unknown"),
                            outcome,
                            latency_ms,
                            error = ?err,
                            "raw query tool failed"
                        );
                        Err(err)
                    }
                }
            }
            _ => Err(ErrorData::invalid_params(
                format!("Unknown intent '{tool_name}'"),
                None,
            )),
        }
    }
}

/// Latency at which a tool call is reported as `warn "tool call slow"`
/// instead of the routine `info" completion event.
const SLOW_TOOL_CALL_MS: u128 = 10_000;

/// Public discovery cache TTL (5 minutes) for static tool/resource lists and
/// `server/discover` under MCP `2026-07-28+`.
const PUBLIC_DISCOVERY_TTL_MS: u64 = 300_000;

/// Reject continuation tokens for catalogs that never issue another page.
pub(crate) fn validate_single_page_request(
    request: Option<PaginatedRequestParams>,
) -> Result<(), ErrorData> {
    if request.is_some_and(|params| params.cursor.is_some()) {
        return Err(ErrorData::invalid_params(
            "Catalog has no further pages",
            None,
        ));
    }
    Ok(())
}

fn server_implementation_info() -> rmcp::model::Implementation {
    rmcp::model::Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
        .with_title("Intervals.icu MCP Server")
        .with_description(
            "Intent-driven training analysis, planning, recovery, and read-only Intervals.icu data access.",
        )
        .with_website_url("https://github.com/like-a-freedom/rusty-intervals-mcp")
}

struct RmcpProgressReporter {
    peer: rmcp::service::Peer<RoleServer>,
    token: rmcp::model::ProgressToken,
}

/// Stop the cancellation bridge even when the enclosing request is dropped.
struct CancellationBridge(tokio::task::JoinHandle<()>);

impl CancellationBridge {
    fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for CancellationBridge {
    fn drop(&mut self) {
        self.abort();
    }
}

impl content::ProgressReporter for RmcpProgressReporter {
    fn report<'a>(
        &'a self,
        progress: f64,
        total: Option<f64>,
        message: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        let peer = self.peer.clone();
        let token = self.token.clone();
        let message = message.map(ToOwned::to_owned);
        Box::pin(async move {
            let mut params = rmcp::model::ProgressNotificationParam::new(token, progress);
            if let Some(total) = total {
                params = params.with_total(total);
            }
            if let Some(message) = message {
                params = params.with_message(message);
            }
            if let Err(err) = peer.notify_progress(params).await {
                tracing::debug!(error = %err, "failed to deliver MCP progress notification");
            }
        })
    }
}

/// Bridge rmcp's `RequestContext` (`ct` cancellation token and optional
/// `_meta.progressToken`) into the protocol-agnostic `ExecutionContext` port.
fn execution_context_from_request(
    context: &RequestContext<RoleServer>,
) -> (content::ExecutionContext, CancellationBridge) {
    let cancel = content::CancellationSignal::new();
    let cancel_bridge = cancel.clone();
    let ct = context.ct.clone();
    if ct.is_cancelled() {
        cancel.cancel();
    }
    let bridge_task = tokio::spawn(async move {
        ct.cancelled().await;
        cancel_bridge.cancel();
    });

    let progress: std::sync::Arc<dyn content::ProgressReporter> =
        match context.meta.get_progress_token() {
            Some(token) => std::sync::Arc::new(RmcpProgressReporter {
                peer: context.peer.clone(),
                token,
            }),
            None => std::sync::Arc::new(content::NoopProgressReporter),
        };

    (
        content::ExecutionContext::new(cancel, progress),
        CancellationBridge(bridge_task),
    )
}

impl ServerHandler for IntervalsMcpHandler {
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ServerConfig, ErrorData> {
        metrics::record_mcp_session("started");
        // Self-reported client identity (codex/claude/zed/...) from clientInfo.
        tracing::info!(
            request_id = Self::request_request_id(&context.extensions)
                .as_deref()
                .unwrap_or("unknown"),
            client_name = %request.client_info.name,
            client_version = %request.client_info.version,
            "MCP client initialized"
        );
        let negotiated = self.negotiate_initialize(&request)?;
        context.peer.set_peer_info(request);
        Ok(negotiated)
    }

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::DiscoverResult, ErrorData> {
        metrics::record_mcp_method_call("server/discover");
        Ok(rmcp::model::DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_cache_scope(rmcp::model::CacheScope::Public)
        .with_ttl_ms(PUBLIC_DISCOVERY_TTL_MS))
    }

    fn get_info(&self) -> ServerConfig {
        let instructions = if read_only_query_enabled() {
            "Intervals.icu MCP server: use the 9 high-level intents for all standard analysis, \
             recovery, planning, and mutations, plus `intervals-icu://athlete/profile` and \
             `activity://{activity_id}/streams/{power|hr|pace}` resources. Use `discover_raw_data` \
             and `query_raw_data` only for unmapped read-only (GET) JSON endpoints or fields."
        } else {
            "Intervals.icu MCP server: provides 9 high-level intents plus \
             `intervals-icu://athlete/profile` and `activity://{activity_id}/streams/{power|hr|pace}` resources."
        };
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_skills()
                .enable_prompts()
                .enable_completions()
                .build(),
        )
        .with_server_info(server_implementation_info())
        .with_instructions(format!(
            "{instructions} Coaching workflows: discover via skills/list, then read the selected \
             SKILL.md and only the references needed via resources/read. Skill entrypoints also \
             appear in resources/list."
        ))
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        metrics::record_mcp_method_call("tools/list");
        validate_single_page_request(request)?;
        Ok(ListToolsResult::with_all_items(self.public_tools())
            .with_cache_scope(rmcp::model::CacheScope::Public)
            .with_ttl_ms(PUBLIC_DISCOVERY_TTL_MS))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        metrics::record_mcp_method_call("tools/call");
        let request_athlete_id =
            Self::request_credentials(&context.extensions).map(|c| c.athlete_id);
        let athlete_id = request_athlete_id.clone().or_else(|| {
            self.stdio_scope
                .as_ref()
                .map(|scope| scope.athlete_id.clone())
        });
        let request_id = Self::request_request_id(&context.extensions);
        let (client_name, client_version) = Self::request_client(&context);
        let started = std::time::Instant::now();

        let intent_name = request.name.as_ref();
        let args: rmcp::model::JsonObject = request.arguments.unwrap_or_default();

        if read_only_query_enabled()
            && matches!(intent_name, "discover_raw_data" | "query_raw_data")
        {
            return tokio::select! {
                biased;
                () = context.ct.cancelled() => Err(ErrorData::internal_error(
                    format!("Request cancelled: raw query '{intent_name}'"),
                    None,
                )),
                res = self.call_raw_query_tool(
                    intent_name,
                    args,
                    &context,
                    athlete_id.as_deref(),
                    request_id.as_deref(),
                    &client_name,
                    &client_version,
                    started,
                ) => res,
            };
        }

        let client_for_request = self.client_for_extensions(&context.extensions);
        if request_athlete_id.is_some() && client_for_request.is_none() {
            return Err(ErrorData::internal_error(
                "failed to create request client",
                None,
            ));
        }

        let (exec_ctx, cancel_bridge_task) = execution_context_from_request(&context);

        // Route through the curated intent layer. Individual dynamic OpenAPI operations
        // are private implementation capabilities, never MCP tool names.
        let intent_result = match &client_for_request {
            Some(client) => {
                let base_url = Self::request_base_url(&context.extensions)
                    .unwrap_or_else(|| "https://intervals.icu".to_string());
                let owner = Self::request_parts(&context.extensions)
                    .and_then(|parts| parts.extensions.get::<auth::IdempotencyOwner>())
                    .ok_or_else(|| {
                        cancel_bridge_task.abort();
                        ErrorData::internal_error("missing authenticated identity", None)
                    })?;
                self.intent_router
                    .route_with_client_and_context(
                        client.clone(),
                        intent_name,
                        serde_json::Value::Object(args.clone()),
                        intents::router::RouteScope {
                            athlete_id: athlete_id.as_deref(),
                            base_url: Some(&base_url),
                            owner: Some(&owner.0),
                        },
                        &exec_ctx,
                    )
                    .await
            }
            None => {
                self.intent_router
                    .route_with_context(
                        intent_name,
                        serde_json::Value::Object(args.clone()),
                        athlete_id.as_deref(),
                        self.stdio_scope
                            .as_ref()
                            .map(|scope| scope.base_url.as_str()),
                        None,
                        &exec_ctx,
                    )
                    .await
            }
        };
        cancel_bridge_task.abort();

        // Business audit event: who ran which tool, from which client, with
        // what outcome, latency and response budget.
        let latency_ms = started.elapsed().as_millis();
        match intent_result {
            Ok(output) => {
                let result = match intent_output_to_call_tool_result_with_fallback(
                    &output,
                    include_text_fallback_enabled(),
                ) {
                    Ok(result) => result,
                    Err(e) => {
                        tracing::warn!(
                            athlete_id = athlete_id.as_deref().unwrap_or("unknown"),
                            client_name = %client_name,
                            client_version = %client_version,
                            tool = %intent_name,
                            request_id = request_id.as_deref().unwrap_or("unknown"),
                            outcome = "error",
                            error_kind = "serialization",
                            latency_ms,
                            error = ?e,
                            "tool call failed to serialize response"
                        );
                        return Err(ErrorData::internal_error(e.to_string(), None));
                    }
                };
                let response_bytes = intents::types::structured_response_bytes(&result);
                if latency_ms >= SLOW_TOOL_CALL_MS {
                    tracing::warn!(
                        athlete_id = athlete_id.as_deref().unwrap_or("unknown"),
                        client_name = %client_name,
                        client_version = %client_version,
                        tool = %intent_name,
                        request_id = request_id.as_deref().unwrap_or("unknown"),
                        outcome = "slow",
                        latency_ms,
                        response_bytes,
                        "tool call slow"
                    );
                } else {
                    tracing::info!(
                        athlete_id = athlete_id.as_deref().unwrap_or("unknown"),
                        client_name = %client_name,
                        client_version = %client_version,
                        tool = %intent_name,
                        request_id = request_id.as_deref().unwrap_or("unknown"),
                        outcome = "ok",
                        latency_ms,
                        response_bytes,
                        "tool call completed"
                    );
                }
                Ok(CallToolResponse::from(result))
            }
            Err(e) => {
                tracing::warn!(
                    athlete_id = athlete_id.as_deref().unwrap_or("unknown"),
                    client_name = %client_name,
                    client_version = %client_version,
                    tool = %intent_name,
                    request_id = request_id.as_deref().unwrap_or("unknown"),
                    outcome = "error",
                    error_kind = e.kind(),
                    latency_ms,
                    error = ?e,
                    "tool call completed"
                );
                if let Some(tool_err) = intent_error_to_call_tool_result(&e) {
                    Ok(CallToolResponse::from(tool_err))
                } else {
                    Err(intent_error_to_error_data(&e))
                }
            }
        }
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        self.public_tools()
            .into_iter()
            .find(|tool| tool.name == name)
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        metrics::record_mcp_method_call("prompts/list");
        validate_single_page_request(request)?;
        let prompts: Vec<Prompt> = intents::prompts::list_coaching_prompts()
            .iter()
            .map(|def| {
                let args: Vec<PromptArgument> = def
                    .arguments
                    .iter()
                    .map(|arg| {
                        PromptArgument::new(arg.name)
                            .with_title(arg.title)
                            .with_description(arg.description)
                            .with_required(arg.required)
                    })
                    .collect();
                Prompt::new(def.name, Some(def.description), Some(args)).with_title(def.title)
            })
            .collect();
        Ok(ListPromptsResult::with_all_items(prompts)
            .with_cache_scope(rmcp::model::CacheScope::Public)
            .with_ttl_ms(PUBLIC_DISCOVERY_TTL_MS))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        metrics::record_mcp_method_call("prompts/get");
        let rendered =
            intents::prompts::render_coaching_prompt(&request.name, request.arguments.as_ref())
                .map_err(|err| ErrorData::invalid_params(err.to_string(), None))?;

        let messages = rendered
            .messages
            .into_iter()
            .map(|msg| {
                let role = match msg.role {
                    intents::prompts::PromptRole::User => Role::User,
                    intents::prompts::PromptRole::Assistant => Role::Assistant,
                };
                PromptMessage::new_text(role, msg.text)
            })
            .collect();

        Ok(GetPromptResult::new(messages)
            .with_description(rendered.description)
            .into())
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        metrics::record_mcp_method_call("completion/complete");
        match request.r#ref {
            Reference::Prompt(prompt_ref) => {
                let candidates = intents::prompts::prompt_argument_candidates(
                    &prompt_ref.name,
                    &request.argument.name,
                )
                .iter()
                .map(|value| (*value).to_string());
                let (values, total, has_more) = intents::prompts::filter_completion_values(
                    candidates,
                    &request.argument.value,
                    CompletionInfo::MAX_VALUES,
                );
                let info = CompletionInfo::with_pagination(values, Some(total), has_more)
                    .map_err(|err| ErrorData::internal_error(err, None))?;
                Ok(CompleteResult::new(info))
            }
            Reference::Resource(resource_ref) => {
                if request.argument.name != "activity_id"
                    || !resource_ref.uri.starts_with("activity://")
                {
                    let info = CompletionInfo::with_all_values(Vec::new())
                        .map_err(|err| ErrorData::internal_error(err, None))?;
                    return Ok(CompleteResult::new(info));
                }

                let client = self.resolve_request_client(&context.extensions)?;

                let fetch = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    client.get_recent_activities(Some(30), Some(90)),
                )
                .await;

                let activities = match fetch {
                    Ok(Ok(activities)) => activities,
                    Ok(Err(err)) => {
                        tracing::debug!(
                            error = %err,
                            uri = %resource_ref.uri,
                            "activity_id completion fetch failed; returning empty suggestions"
                        );
                        Vec::new()
                    }
                    Err(_) => {
                        tracing::debug!(
                            uri = %resource_ref.uri,
                            "activity_id completion fetch timed out; returning empty suggestions"
                        );
                        Vec::new()
                    }
                };

                let (values, total, has_more) = intents::prompts::filter_completion_values(
                    activities.into_iter().map(|activity| activity.id),
                    &request.argument.value,
                    CompletionInfo::MAX_VALUES,
                );
                let info = CompletionInfo::with_pagination(values, Some(total), has_more)
                    .map_err(|err| ErrorData::internal_error(err, None))?;
                Ok(CompleteResult::new(info))
            }
            _ => {
                let info = CompletionInfo::with_all_values(Vec::new())
                    .map_err(|err| ErrorData::internal_error(err, None))?;
                Ok(CompleteResult::new(info))
            }
        }
    }

    async fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListSkillsResult, ErrorData> {
        metrics::record_mcp_method_call("skills/list");
        skills::list(request)
    }

    async fn get_skill(
        &self,
        request: rmcp::model::GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetSkillResult, ErrorData> {
        metrics::record_mcp_method_call("skills/get");
        skills::get(&request.uri)
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        metrics::record_mcp_method_call("resources/list");
        validate_single_page_request(request)?;
        let mut resources = vec![domains::resources::athlete_profile_resource()];
        resources.extend(skills::resources()?);
        Ok(ListResourcesResult::with_all_items(resources)
            .with_cache_scope(rmcp::model::CacheScope::Public)
            .with_ttl_ms(PUBLIC_DISCOVERY_TTL_MS))
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        metrics::record_mcp_method_call("resources/templates/list");
        validate_single_page_request(request)?;
        Ok(ListResourceTemplatesResult::with_all_items(
            domains::resources::activity_stream_resource_templates(),
        )
        .with_cache_scope(rmcp::model::CacheScope::Public)
        .with_ttl_ms(PUBLIC_DISCOVERY_TTL_MS))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        metrics::record_mcp_method_call("resources/read");
        if request.uri.starts_with("skill://") {
            return skills::read(&request.uri).map(Into::into);
        }
        let client = self.resolve_request_client(&context.extensions)?;

        // P4.3 — activity stream resources
        if request.uri.starts_with("activity://") {
            let text = domains::resources::resolve_stream_resource_typed(&request.uri, &*client)
                .await
                .map_err(|err| match err {
                    domains::resources::ResourceReadError::NotFound(msg) => {
                        ErrorData::resource_not_found(msg, None)
                    }
                    domains::resources::ResourceReadError::Upstream(msg) => {
                        ErrorData::internal_error(msg, None)
                    }
                })?;

            return Ok(ReadResourceResult::new(vec![
                ResourceContents::text(text, request.uri).with_mime_type("application/json"),
            ])
            .into());
        }

        if request.uri == "intervals-icu://athlete/profile" {
            let text = domains::resources::build_athlete_profile_text(&*client)
                .await
                .map_err(|e| {
                    if e.is_not_found() {
                        ErrorData::resource_not_found(e.to_string(), None)
                    } else {
                        ErrorData::internal_error(e.to_string(), None)
                    }
                })?;

            Ok(ReadResourceResult::new(vec![
                ResourceContents::text(text, request.uri).with_mime_type("application/json"),
            ])
            .into())
        } else {
            Err(ErrorData::resource_not_found(
                format!("unknown resource URI: {}", request.uri),
                None,
            ))
        }
    }
}

// =============================================================================
// Server Bootstrap Functions
// =============================================================================

fn reject_legacy_token_registry_path() -> Result<(), String> {
    if std::env::var_os("MCP_TOKEN_REGISTRY_PATH").is_some() {
        return Err(
            "MCP_TOKEN_REGISTRY_PATH is no longer supported. Set MCP_STATE_DB_PATH to a separate SQLite file; existing JSON tokens are not imported and must be reissued."
                .to_string(),
        );
    }
    Ok(())
}

/// STDIO mode: initialize with credentials from env vars.
pub async fn initialize_handler_single_user() -> Result<IntervalsMcpHandler, String> {
    reject_legacy_token_registry_path()?;

    let base = std::env::var("INTERVALS_ICU_BASE_URL")
        .unwrap_or_else(|_| "https://intervals.icu".to_string());
    let athlete = std::env::var("INTERVALS_ICU_ATHLETE_ID")
        .map_err(|_| "INTERVALS_ICU_ATHLETE_ID is required for STDIO mode")?;
    let api_key = std::env::var("INTERVALS_ICU_API_KEY")
        .map_err(|_| "INTERVALS_ICU_API_KEY is required for STDIO mode")?;

    if api_key.trim().is_empty() || athlete.trim().is_empty() {
        return Err("Credentials cannot be empty".to_string());
    }

    tracing::info!(athlete_id = %athlete, "credentials validated");

    let api_key = secrecy::SecretString::new(api_key.into());
    let client = intervals_icu_client::http_client::ReqwestIntervalsClient::new(
        &base,
        athlete.clone(),
        api_key,
    )
    .map_err(|e| format!("failed to create client: {e}"))?;
    let state_store = state_store::StateStore::from_env()
        .map_err(|error| format!("failed to initialize durable state store: {error}"))?;
    let journal = OperationJournal::new(state_store);
    let runtime = dynamic::DynamicRuntime::from_env().with_typed_client(client.clone());
    let mut handler = IntervalsMcpHandler::with_dynamic_runtime_and_journal(
        std::sync::Arc::new(client),
        runtime,
        journal,
    );
    handler.stdio_scope = Some(Arc::new(StdioOperationScope {
        base_url: base,
        athlete_id: athlete,
    }));

    let dynamic_tools = if let Ok(count) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        handler.preload_dynamic_registry(),
    )
    .await
    {
        count
    } else {
        tracing::warn!("timed out preloading dynamic OpenAPI registry");
        0
    };

    tracing::info!(tool_count = dynamic_tools, "discovered dynamic tools");
    Ok(handler)
}

/// STDIO mode: run handler over stdio transport.
pub async fn run_stdio_server(
    handler: IntervalsMcpHandler,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("starting STDIO MCP server");

    use rmcp::serve_server;
    let transport = (tokio::io::stdin(), tokio::io::stdout());
    let _server = serve_server(handler, transport).await?;

    tracing::info!("STDIO service initialized");
    _server.waiting().await?;

    Ok(())
}

/// Top-level application entry point.
/// Initializes tracing, reads env vars, and dispatches to HTTP or STDIO mode.
pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();

    let version = env!("CARGO_PKG_VERSION");
    let transport_mode = std::env::var("MCP_TRANSPORT").unwrap_or_else(|_| "stdio".to_string());
    tracing::info!(version = %version, %transport_mode, "intervals_icu_mcp starting");

    match transport_mode.as_str() {
        "stdio" => {
            let handler = initialize_handler_single_user().await.inspect_err(|e| {
                tracing::error!(error = %e, "failed to initialize STDIO handler");
            })?;
            run_stdio_server(handler).await?;
        }
        "http" => {
            let address: std::net::SocketAddr = std::env::var("MCP_HTTP_ADDRESS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 3000)));

            let max_body_size = std::env::var("MAX_HTTP_BODY_SIZE")
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(4 * 1024 * 1024);

            run_http_server(address, max_body_size).await?;
        }
        other => {
            tracing::error!(mode = %other, "unknown transport mode; must be 'stdio' or 'http'");
            std::process::exit(1);
        }
    }

    Ok(())
}

/// Check whether dynamic upstream dispatch is enabled.
///
/// When `true`, [`IntervalsMcpHandler::with_dynamic_runtime`] wraps the
/// typed client in [`dynamic::DynamicClientAdapter`], routing mapped
/// trait methods through the live OpenAPI registry. Default: `false`.
/// Phase 2B of ADR-0001; flip to `1` after Phase 2C proves a real call
/// site.
fn dynamic_dispatch_enabled() -> bool {
    matches!(
        std::env::var("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

/// Check whether the read-only raw OpenAPI query seam (`discover_raw_data` &
/// `query_raw_data`) is enabled. Default: `true`; `"0"` or `"false"` disables.
fn include_text_fallback_enabled() -> bool {
    std::env::var("MCP_INCLUDE_TEXT_FALLBACK").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn read_only_query_enabled() -> bool {
    !matches!(
        std::env::var("MCP_READ_ONLY_QUERY_ENABLED")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0") | Some("false")
    )
}

#[cfg(test)]
mod tests {
    // Inline tests for private symbols of `lib.rs`.
    use crate::IntervalsMcpHandler;
    use crate::auth::{DecryptedCredentials, HttpBaseUrl};

    #[tokio::test]
    async fn single_page_catalogs_reject_supplied_cursors_over_mcp() {
        use crate::test_support::mock::MockIntervalsClient;
        use rmcp::ServiceExt;

        let handler = IntervalsMcpHandler::new(std::sync::Arc::new(MockIntervalsClient::default()));
        let (server_io, client_io) = tokio::io::duplex(8192);
        let (server, client) = tokio::join!(handler.serve(server_io), ().serve(client_io));
        let server = server.unwrap();
        let client = client.unwrap();
        assert!(client.list_tools(None).await.unwrap().next_cursor.is_none());
        assert!(
            client
                .list_prompts(None)
                .await
                .unwrap()
                .next_cursor
                .is_none()
        );
        assert!(
            client
                .list_resources(None)
                .await
                .unwrap()
                .next_cursor
                .is_none()
        );
        assert!(
            client
                .list_resource_templates(None)
                .await
                .unwrap()
                .next_cursor
                .is_none()
        );
        assert!(
            client
                .list_skills(None)
                .await
                .unwrap()
                .next_cursor
                .is_none()
        );
        for cursor in ["", "unsupported-cursor"] {
            for method in ["tools", "prompts", "resources", "templates", "skills"] {
                let params =
                    Some(serde_json::from_value(serde_json::json!({"cursor": cursor})).unwrap());
                let error = match method {
                    "tools" => client.list_tools(params).await.unwrap_err(),
                    "prompts" => client.list_prompts(params).await.unwrap_err(),
                    "resources" => client.list_resources(params).await.unwrap_err(),
                    "templates" => client.list_resource_templates(params).await.unwrap_err(),
                    "skills" => client.list_skills(params).await.unwrap_err(),
                    _ => unreachable!(),
                };
                let rmcp::ServiceError::McpError(error) = error else {
                    panic!("expected a protocol error for {method}");
                };
                assert_eq!(
                    error.code,
                    rmcp::model::ErrorCode::INVALID_PARAMS,
                    "{method}: {cursor:?}"
                );
            }
        }
        client.cancel().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn unknown_tool_returns_invalid_params_over_mcp() {
        use crate::test_support::mock::MockIntervalsClient;
        use rmcp::ServiceExt;

        let handler = IntervalsMcpHandler::new(std::sync::Arc::new(MockIntervalsClient::default()));
        let (server_io, client_io) = tokio::io::duplex(8192);
        let (server, client) = tokio::join!(handler.serve(server_io), ().serve(client_io));
        let server = server.unwrap();
        let client = client.unwrap();
        let error = client
            .call_tool(rmcp::model::CallToolRequestParams::new("missing_tool"))
            .await
            .unwrap_err();
        let rmcp::ServiceError::McpError(error) = error else {
            panic!("expected a protocol error");
        };
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(error.message.contains("missing_tool"));
        client.cancel().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn resource_discovery_lists_only_concrete_uris_and_keeps_stream_templates_readable() {
        use crate::test_support::mock::MockIntervalsClient;
        use rmcp::ServiceExt;

        let _env_guard =
            crate::test_support::EnvVarGuard::acquire(&["INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED"])
                .await;
        let upstream =
            MockIntervalsClient::builder().with_streams(serde_json::json!({"watts": [100, 200]}));
        let handler = IntervalsMcpHandler::new(std::sync::Arc::new(upstream));
        let (server_io, client_io) = tokio::io::duplex(8192);
        let (server, client) = tokio::join!(handler.serve(server_io), ().serve(client_io));
        let server = server.unwrap();
        let client = client.unwrap();
        let resources = client.list_resources(None).await.unwrap();
        assert!(
            resources
                .resources
                .iter()
                .all(|r| !r.uri.contains(['{', '}']))
        );
        assert!(
            resources
                .resources
                .iter()
                .any(|r| r.uri == "intervals-icu://athlete/profile")
        );
        assert_eq!(
            resources
                .resources
                .iter()
                .filter(|r| r.uri.starts_with("skill://"))
                .count(),
            11
        );
        let templates = client.list_resource_templates(None).await.unwrap();
        let uris: Vec<_> = templates
            .resource_templates
            .iter()
            .map(|t| t.uri_template.as_str())
            .collect();
        assert_eq!(
            uris,
            [
                "activity://{activity_id}/streams/power",
                "activity://{activity_id}/streams/hr",
                "activity://{activity_id}/streams/pace",
            ]
        );
        let resource = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(
                "activity://a1/streams/power",
            ))
            .await
            .unwrap();
        let rmcp::model::ResourceContents::TextResourceContents { text, .. } =
            &resource.contents[0]
        else {
            panic!("expected a stream resource");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap(),
            serde_json::json!([100.0, 200.0])
        );
        client.cancel().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn resource_profile_preserves_json_strings_over_mcp() {
        use crate::test_support::mock::MockIntervalsClient;
        use rmcp::ServiceExt;

        let _env_guard =
            crate::test_support::EnvVarGuard::acquire(&["INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED"])
                .await;
        let name = "Ada \"Fast\" \\ runner\n🚴";
        let upstream = MockIntervalsClient::builder()
            .with_athlete_profile(intervals_icu_client::AthleteProfile {
                id: "athlete-1".into(),
                name: Some(name.into()),
            })
            .with_fitness_summary(serde_json::json!({"ctl": 80}))
            .with_sport_settings(Default::default());
        let handler = IntervalsMcpHandler::new(std::sync::Arc::new(upstream));
        let (server_io, client_io) = tokio::io::duplex(8192);
        let (server, client) = tokio::join!(handler.serve(server_io), ().serve(client_io));
        let server = server.unwrap();
        let client = client.unwrap();
        let resource = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(
                "intervals-icu://athlete/profile",
            ))
            .await
            .unwrap();
        let rmcp::model::ResourceContents::TextResourceContents {
            text, mime_type, ..
        } = &resource.contents[0]
        else {
            panic!("expected a text resource");
        };
        assert_eq!(mime_type.as_deref(), Some("application/json"));
        let profile: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(profile["profile"]["name"], name);
        assert_eq!(profile["fitness"]["ctl"], 80);
        client.cancel().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[test]
    fn request_request_id_returns_none_without_parts() {
        let extensions = rmcp::model::Extensions::default();
        let result = IntervalsMcpHandler::request_request_id(&extensions);
        assert!(result.is_none());
    }
    use secrecy::{ExposeSecret, SecretString};

    #[test]
    fn request_extensions_extract_multi_tenant_credentials_and_base_url() {
        let mut extensions = rmcp::model::Extensions::default();
        let (mut parts, _body) = axum::http::Request::builder()
            .uri("http://localhost/mcp")
            .body(())
            .expect("request")
            .into_parts();

        parts.extensions.insert(DecryptedCredentials {
            athlete_id: "i123456".to_string(),
            api_key: SecretString::new("per-request-key".to_string().into()),
        });
        parts
            .extensions
            .insert(HttpBaseUrl("http://mock.local".to_string()));
        extensions.insert(parts);

        let credentials = IntervalsMcpHandler::request_credentials(&extensions)
            .expect("credentials should be extracted");
        let base_url =
            IntervalsMcpHandler::request_base_url(&extensions).expect("base url should exist");

        assert_eq!(credentials.athlete_id, "i123456");
        assert_eq!(credentials.api_key.expose_secret(), "per-request-key");
        assert_eq!(base_url, "http://mock.local");
    }

    #[test]
    fn request_credentials_returns_none_without_parts() {
        let extensions = rmcp::model::Extensions::default();
        let result = IntervalsMcpHandler::request_credentials(&extensions);
        assert!(result.is_none());
    }

    #[test]
    fn request_base_url_returns_none_without_parts() {
        let extensions = rmcp::model::Extensions::default();
        let result = IntervalsMcpHandler::request_base_url(&extensions);
        assert!(result.is_none());
    }

    #[test]
    fn request_parts_returns_none_without_parts() {
        let extensions = rmcp::model::Extensions::default();
        let result = IntervalsMcpHandler::request_parts(&extensions);
        assert!(result.is_none());
    }

    #[test]
    fn transport_cache_does_not_evict_an_active_tenant() {
        let handler = IntervalsMcpHandler::new_multi_tenant().unwrap();
        let base = "http://example.test";
        {
            let mut cache = handler.transports.lock().unwrap();
            for index in 0..128 {
                cache.insert(
                    (base.to_owned(), format!("i{index}")),
                    intervals_icu_client::http_client::IntervalsTransport::new().unwrap(),
                );
            }
        }
        let victim = handler
            .transports
            .lock()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        let make_extensions = |athlete: &str| {
            let (mut parts, _) = axum::http::Request::builder()
                .body(())
                .unwrap()
                .into_parts();
            parts.extensions.insert(DecryptedCredentials {
                athlete_id: athlete.to_owned(),
                api_key: SecretString::new("test-key".into()),
            });
            parts.extensions.insert(HttpBaseUrl(base.to_owned()));
            let mut extensions = rmcp::model::Extensions::default();
            extensions.insert(parts);
            extensions
        };
        let active = handler
            .client_for_extensions(&make_extensions(&victim.1))
            .unwrap();
        let _other = handler
            .client_for_extensions(&make_extensions("new-tenant"))
            .unwrap();
        assert!(
            handler.transports.lock().unwrap().contains_key(&victim),
            "active tenant transport was evicted"
        );
        drop(active);
    }

    #[test]
    fn transport_cache_isolates_base_urls_for_the_same_athlete() {
        let handler = IntervalsMcpHandler::new_multi_tenant().unwrap();
        let mut active = Vec::new();
        for base in ["http://first.test", "http://second.test"] {
            let (mut parts, _) = axum::http::Request::builder()
                .body(())
                .unwrap()
                .into_parts();
            parts.extensions.insert(DecryptedCredentials {
                athlete_id: "same-athlete".to_owned(),
                api_key: SecretString::new("test-key".into()),
            });
            parts.extensions.insert(HttpBaseUrl(base.to_owned()));
            let mut extensions = rmcp::model::Extensions::default();
            extensions.insert(parts);
            active.push(handler.client_for_extensions(&extensions).unwrap());
        }
        let cache = handler.transports.lock().unwrap();
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key(&("http://first.test".to_owned(), "same-athlete".to_owned())));
        assert!(cache.contains_key(&("http://second.test".to_owned(), "same-athlete".to_owned())));
        drop(active);
    }

    #[test]
    fn full_transport_cache_rejects_new_tenant_when_all_entries_are_active() {
        let handler = IntervalsMcpHandler::new_multi_tenant().unwrap();
        let mut active = Vec::new();
        {
            let mut cache = handler.transports.lock().unwrap();
            for index in 0..128 {
                let transport =
                    intervals_icu_client::http_client::IntervalsTransport::new().unwrap();
                active.push(transport.clone());
                cache.insert(
                    ("http://example.test".to_owned(), format!("i{index}")),
                    transport,
                );
            }
        }
        let (mut parts, _) = axum::http::Request::builder()
            .body(())
            .unwrap()
            .into_parts();
        parts.extensions.insert(DecryptedCredentials {
            athlete_id: "new-tenant".to_owned(),
            api_key: SecretString::new("test-key".into()),
        });
        parts
            .extensions
            .insert(HttpBaseUrl("http://example.test".to_owned()));
        let mut extensions = rmcp::model::Extensions::default();
        extensions.insert(parts);
        assert!(handler.client_for_extensions(&extensions).is_none());
        assert_eq!(handler.transports.lock().unwrap().len(), 128);
        drop(active);
    }

    #[test]
    fn client_for_extensions_returns_none_without_credentials() {
        let extensions = rmcp::model::Extensions::default();
        let handler = IntervalsMcpHandler::new_multi_tenant().unwrap();
        let result = handler.client_for_extensions(&extensions);
        assert!(result.is_none());
    }

    #[test]
    fn client_for_extensions_creates_client_with_credentials() {
        let mut extensions = rmcp::model::Extensions::default();
        let (mut parts, _body) = axum::http::Request::builder()
            .uri("http://localhost/mcp")
            .body(())
            .expect("request")
            .into_parts();

        parts.extensions.insert(DecryptedCredentials {
            athlete_id: "i123456".to_string(),
            api_key: SecretString::new("test-key".to_string().into()),
        });
        parts
            .extensions
            .insert(HttpBaseUrl("http://test.local".to_string()));
        extensions.insert(parts);

        let handler = IntervalsMcpHandler::new_multi_tenant().unwrap();
        let result = handler.client_for_extensions(&extensions);
        assert!(result.is_some());
    }

    #[test]
    fn client_for_extensions_uses_default_base_url_when_missing() {
        let mut extensions = rmcp::model::Extensions::default();
        let (mut parts, _body) = axum::http::Request::builder()
            .uri("http://localhost/mcp")
            .body(())
            .expect("request")
            .into_parts();

        parts.extensions.insert(DecryptedCredentials {
            athlete_id: "i123456".to_string(),
            api_key: SecretString::new("test-key".to_string().into()),
        });
        // No HttpBaseUrl inserted
        extensions.insert(parts);

        let handler = IntervalsMcpHandler::new_multi_tenant().unwrap();
        let result = handler.client_for_extensions(&extensions);
        assert!(result.is_some());
    }

    // ── dynamic_dispatch_enabled tests ─────────────────────────────────

    #[test]
    fn dynamic_dispatch_enabled_returns_false_by_default() {
        let _guard = crate::test_support::EnvVarGuard::acquire_blocking(&[
            "INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED",
        ]);
        unsafe {
            std::env::remove_var("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED");
        }
        assert!(!super::dynamic_dispatch_enabled());
    }

    #[test]
    fn dynamic_dispatch_enabled_true_value() {
        let _guard = crate::test_support::EnvVarGuard::acquire_blocking(&[
            "INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED",
        ]);
        unsafe {
            std::env::set_var("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED", "1");
        }
        assert!(super::dynamic_dispatch_enabled());
    }

    #[test]
    fn dynamic_dispatch_enabled_true_string() {
        let _guard = crate::test_support::EnvVarGuard::acquire_blocking(&[
            "INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED",
        ]);
        unsafe {
            std::env::set_var("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED", "true");
        }
        assert!(super::dynamic_dispatch_enabled());
    }

    #[test]
    fn dynamic_dispatch_enabled_true_uppercase() {
        let _guard = crate::test_support::EnvVarGuard::acquire_blocking(&[
            "INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED",
        ]);
        unsafe {
            std::env::set_var("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED", "TRUE");
        }
        assert!(super::dynamic_dispatch_enabled());
    }

    #[test]
    fn dynamic_dispatch_enabled_other_value_returns_false() {
        let _guard = crate::test_support::EnvVarGuard::acquire_blocking(&[
            "INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED",
        ]);
        unsafe {
            std::env::set_var("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED", "yes");
        }
        assert!(!super::dynamic_dispatch_enabled());
    }

    // ── read_only_query_enabled tests ──────────────────────────────────

    #[test]
    fn read_only_query_enabled_defaults_to_true() {
        let _guard =
            crate::test_support::EnvVarGuard::acquire_blocking(&["MCP_READ_ONLY_QUERY_ENABLED"]);
        unsafe {
            std::env::remove_var("MCP_READ_ONLY_QUERY_ENABLED");
        }
        assert!(super::read_only_query_enabled());
    }

    #[test]
    fn read_only_query_enabled_false_values() {
        let _guard =
            crate::test_support::EnvVarGuard::acquire_blocking(&["MCP_READ_ONLY_QUERY_ENABLED"]);
        for disabled in ["0", "false", "FALSE", "False"] {
            unsafe {
                std::env::set_var("MCP_READ_ONLY_QUERY_ENABLED", disabled);
            }
            assert!(
                !super::read_only_query_enabled(),
                "{disabled} should disable read-only query seam"
            );
        }
        unsafe {
            std::env::set_var("MCP_READ_ONLY_QUERY_ENABLED", "true");
        }
        assert!(super::read_only_query_enabled());
    }

    #[test]
    fn dynamic_runtime_for_request_works_without_dynamic_dispatch_enabled() {
        let _guard = crate::test_support::EnvVarGuard::acquire_blocking(&[
            "INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED",
        ]);
        unsafe {
            std::env::remove_var("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED");
        }
        let mut extensions = rmcp::model::Extensions::default();
        let (mut parts, _body) = axum::http::Request::builder()
            .uri("http://localhost/mcp")
            .body(())
            .expect("request")
            .into_parts();
        parts.extensions.insert(DecryptedCredentials {
            athlete_id: "i123456".to_string(),
            api_key: SecretString::new("test-key".to_string().into()),
        });
        parts
            .extensions
            .insert(HttpBaseUrl("http://test.local".to_string()));
        extensions.insert(parts);

        let handler = IntervalsMcpHandler::new_multi_tenant().unwrap();
        let resolved = handler.dynamic_runtime_for_request(&extensions);
        assert!(resolved.is_some());
        let (runtime, credentials) = resolved.unwrap();
        assert_eq!(runtime.base_url(), "http://test.local");
        assert_eq!(credentials.athlete_id, "i123456");
    }

    // ── all_intent_handlers tests ──────────────────────────────────────

    #[test]
    fn all_intent_handlers_returns_ten_handlers() {
        let handlers = super::all_intent_handlers();
        assert_eq!(handlers.len(), 10);
    }

    #[test]
    fn all_intent_handlers_have_distinct_names() {
        let handlers = super::all_intent_handlers();
        let names: Vec<String> = handlers.iter().map(|h| h.name().to_string()).collect();
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "handler names should be unique");
    }

    // ── IntervalsMcpHandler construction tests ─────────────────────────

    #[test]
    fn handler_new_returns_valid_handler() {
        use intervals_icu_client::IntervalsClient;
        use std::sync::Arc;

        let client: Arc<dyn IntervalsClient> =
            Arc::new(crate::test_support::mock::MockIntervalsClient::default());
        let handler = IntervalsMcpHandler::new(client);
        assert!(handler.tool_count() > 0);
    }

    #[test]
    fn handler_tool_count_matches_active_surface() {
        use intervals_icu_client::IntervalsClient;
        use std::sync::Arc;

        let _guard =
            crate::test_support::EnvVarGuard::acquire_blocking(&["MCP_READ_ONLY_QUERY_ENABLED"]);
        let client: Arc<dyn IntervalsClient> =
            Arc::new(crate::test_support::mock::MockIntervalsClient::default());
        let handler = IntervalsMcpHandler::new(client);

        unsafe {
            std::env::remove_var("MCP_READ_ONLY_QUERY_ENABLED");
        }
        assert_eq!(handler.tool_count(), 12);

        unsafe {
            std::env::set_var("MCP_READ_ONLY_QUERY_ENABLED", "false");
        }
        assert_eq!(handler.tool_count(), 10);
    }

    #[test]
    fn handler_get_tool_returns_public_tools_and_none_for_unknown() {
        use intervals_icu_client::IntervalsClient;
        use rmcp::ServerHandler;
        use std::sync::Arc;

        let _guard =
            crate::test_support::EnvVarGuard::acquire_blocking(&["MCP_READ_ONLY_QUERY_ENABLED"]);
        let client: Arc<dyn IntervalsClient> =
            Arc::new(crate::test_support::mock::MockIntervalsClient::default());
        let handler = IntervalsMcpHandler::new(client);

        unsafe {
            std::env::remove_var("MCP_READ_ONLY_QUERY_ENABLED");
        }
        assert!(handler.get_tool("plan_training").is_some());
        assert!(handler.get_tool("discover_raw_data").is_some());
        assert!(handler.get_tool("query_raw_data").is_some());
        assert!(handler.get_tool("rawGetProfile").is_none());
        assert!(handler.get_tool("any_name").is_none());

        unsafe {
            std::env::set_var("MCP_READ_ONLY_QUERY_ENABLED", "false");
        }
        assert!(handler.get_tool("plan_training").is_some());
        assert!(handler.get_tool("discover_raw_data").is_none());
        assert!(handler.get_tool("query_raw_data").is_none());
    }

    #[test]
    fn handler_get_info_reflects_read_only_query_toggle() {
        use intervals_icu_client::IntervalsClient;
        use rmcp::ServerHandler;
        use std::sync::Arc;

        let _guard =
            crate::test_support::EnvVarGuard::acquire_blocking(&["MCP_READ_ONLY_QUERY_ENABLED"]);
        let client: Arc<dyn IntervalsClient> =
            Arc::new(crate::test_support::mock::MockIntervalsClient::default());
        let handler = IntervalsMcpHandler::new(client);

        unsafe {
            std::env::remove_var("MCP_READ_ONLY_QUERY_ENABLED");
        }
        let info_enabled = handler.get_info().instructions.unwrap_or_default();
        assert!(info_enabled.contains("discover_raw_data"), "{info_enabled}");
        assert!(info_enabled.contains("query_raw_data"), "{info_enabled}");

        unsafe {
            std::env::set_var("MCP_READ_ONLY_QUERY_ENABLED", "false");
        }
        let info_disabled = handler.get_info().instructions.unwrap_or_default();
        assert!(
            info_disabled.contains("9 high-level intents"),
            "{info_disabled}"
        );
        assert!(
            !info_disabled.contains("discover_raw_data"),
            "{info_disabled}"
        );
    }

    #[test]
    fn handler_get_info_returns_server_info() {
        use intervals_icu_client::IntervalsClient;
        use rmcp::ServerHandler;
        use std::sync::Arc;

        let client: Arc<dyn IntervalsClient> =
            Arc::new(crate::test_support::mock::MockIntervalsClient::default());
        let handler = IntervalsMcpHandler::new(client);
        let info = handler.get_info();
        assert_eq!(info.server_info.name, env!("CARGO_PKG_NAME"));
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            info.server_info.title.as_deref(),
            Some("Intervals.icu MCP Server")
        );
        assert!(info.server_info.description.is_some());
        assert!(info.server_info.website_url.is_some());
    }

    #[tokio::test]
    async fn handler_preload_dynamic_registry_does_not_panic() {
        use intervals_icu_client::IntervalsClient;
        use std::sync::Arc;

        let client: Arc<dyn IntervalsClient> =
            Arc::new(crate::test_support::mock::MockIntervalsClient::default());
        let handler = IntervalsMcpHandler::new(client);
        let _count = handler.preload_dynamic_registry().await;
    }

    #[test]
    fn handler_new_multi_tenant_succeeds() {
        let result = IntervalsMcpHandler::new_multi_tenant();
        assert!(result.is_ok());
        let handler = result.unwrap();
        assert!(handler.tool_count() > 0);
    }

    #[test]
    fn stdio_startup_rejects_legacy_json_token_registry_path() {
        let _guard = crate::test_support::EnvVarGuard::acquire_blocking(&[
            "MCP_TOKEN_REGISTRY_PATH",
            "MCP_STATE_DB_PATH",
            "MCP_STATE_ENCRYPTION_KEY",
            "INTERVALS_ICU_ATHLETE_ID",
            "INTERVALS_ICU_API_KEY",
            "INTERVALS_ICU_BASE_URL",
        ]);
        unsafe {
            std::env::set_var("MCP_TOKEN_REGISTRY_PATH", "legacy-tokens.json");
            std::env::remove_var("MCP_STATE_DB_PATH");
            std::env::remove_var("MCP_STATE_ENCRYPTION_KEY");
            std::env::set_var("INTERVALS_ICU_ATHLETE_ID", "athlete");
            std::env::set_var("INTERVALS_ICU_API_KEY", "upstream-key");
            std::env::remove_var("INTERVALS_ICU_BASE_URL");
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create runtime");

        let Err(error) = runtime.block_on(crate::initialize_handler_single_user()) else {
            panic!("legacy JSON registry configuration must stop STDIO startup");
        };

        assert!(error.contains("MCP_TOKEN_REGISTRY_PATH"), "{error}");
        assert!(error.contains("MCP_STATE_DB_PATH"), "{error}");
    }

    #[test]
    fn handler_with_dynamic_runtime_dispatch_enabled_branch() {
        use intervals_icu_client::IntervalsClient;
        use std::sync::Arc;

        let _guard = crate::test_support::EnvVarGuard::acquire_blocking(&[
            "INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED",
        ]);
        unsafe {
            std::env::set_var("INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED", "1");
        }
        let client: Arc<dyn IntervalsClient> =
            Arc::new(crate::test_support::mock::MockIntervalsClient::default());
        let handler = IntervalsMcpHandler::with_dynamic_runtime(
            client,
            crate::dynamic::DynamicRuntime::from_env(),
        );
        assert!(handler.tool_count() > 0);
    }

    #[test]
    fn public_tools_expose_human_readable_titles_and_exact_annotations() {
        use intervals_icu_client::IntervalsClient;
        use std::collections::HashMap;
        use std::sync::Arc;

        let client: Arc<dyn IntervalsClient> =
            Arc::new(crate::test_support::mock::MockIntervalsClient::default());
        let handler = IntervalsMcpHandler::new(client);
        let tools: HashMap<String, rmcp::model::Tool> = handler
            .public_tools()
            .into_iter()
            .map(|tool| (tool.name.to_string(), tool))
            .collect();

        let expected = [
            (
                "analyze_training",
                "Analyze Training",
                true,
                false,
                true,
                true,
            ),
            ("analyze_race", "Analyze Race", true, false, true, true),
            (
                "assess_recovery",
                "Assess Recovery",
                true,
                false,
                true,
                true,
            ),
            (
                "compare_periods",
                "Compare Training Periods",
                true,
                false,
                true,
                true,
            ),
            (
                "track_progress",
                "Track Training Progress",
                true,
                false,
                true,
                true,
            ),
            (
                "plan_training",
                "Plan Training Block",
                false,
                false,
                false,
                true,
            ),
            (
                "modify_training",
                "Modify Training Calendar",
                false,
                true,
                false,
                true,
            ),
            (
                "manage_profile",
                "Manage Athlete Profile & Thresholds",
                false,
                true,
                false,
                true,
            ),
            (
                "manage_gear",
                "Manage Athlete Gear",
                false,
                true,
                false,
                true,
            ),
        ];

        for (name, title, read_only, destructive, idempotent, open_world) in expected {
            let tool = tools
                .get(name)
                .unwrap_or_else(|| panic!("missing tool {name}"));
            assert_eq!(
                tool.title.as_deref(),
                Some(title),
                "unexpected title for {name}"
            );
            assert_ne!(tool.title.as_deref(), Some(name));
            let ann = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("missing annotations for {name}"));
            assert_eq!(ann.read_only_hint, Some(read_only), "{name} read_only");
            assert_eq!(
                ann.destructive_hint,
                Some(destructive),
                "{name} destructive"
            );
            assert_eq!(ann.idempotent_hint, Some(idempotent), "{name} idempotent");
            assert_eq!(ann.open_world_hint, Some(open_world), "{name} open_world");
        }
    }
}
