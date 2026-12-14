# AGENTS.md

Purpose: crate-level operating manual for coding agents working in `crates/intervals_icu_mcp`.

## Scope and precedence

- This file applies to everything under `crates/intervals_icu_mcp/`.
- It complements the repository-root `AGENTS.md`.
- If instructions conflict, follow the closest file in the directory tree (this one for crate files).

## Fast validation commands (crate-focused)

- Format (workspace-safe): `cargo fmt --all -- --check`
- Lint (strict): `cargo clippy -p intervals_icu_mcp --all-targets --all-features -- -D warnings`
- Unit/lib tests: `cargo test -p intervals_icu_mcp --lib`
- Integration tests: `cargo test -p intervals_icu_mcp --tests --all-features`
- HTTP E2E: `cargo test -p intervals_icu_mcp --test e2e_http -- --no-capture`
- STDIO E2E: `cargo test -p intervals_icu_mcp --test e2e_stdio -- --no-capture`

## Crate mission

`intervals_icu_mcp` is the MCP server crate that:
- implements `IntervalsMcpHandler` (RMCP `ServerHandler`),
- exposes ten curated coaching intents (including `annotate_activity`) plus two read-only raw query tools (`discover_raw_data`, `query_raw_data`, enabled by default via `MCP_READ_ONLY_QUERY_ENABLED`), resources (`intervals-icu://athlete/profile` + three `activity://{activity_id}/streams/...` templates), and eleven embedded coaching skills; individual OpenAPI operations and writes stay internal,
- uses `IntervalsClient` for typed upstream calls, optionally dispatching mapped calls through the dynamic OpenAPI runtime,
- exposes prompts/resources for training analytics workflows,
- supports HTTP/stdio MCP usage.

## Important files and modules

- `src/lib.rs` — MCP handler, prompt/resource routing, dynamic dispatch entry.
- `src/skills.rs`, `skills/` — embedded coaching skills, native discovery and resource reads; JSON flow frontmatter is a YAML subset, parsed without a new dependency.
- `src/main.rs` — binary entry point; `run` in `src/lib.rs` selects STDIO or Streamable HTTP and wires transport-specific state.
- `src/auth.rs`, `src/auth_ui.rs`, `src/token_registry.rs` — JWT exchange and verification, browser token administration, and registry persistence.
- `src/state_store.rs`, `src/intents/journal.rs` — SQLite startup and durable replay for `plan_training`, `modify_training`, `annotate_activity`, and `manage_profile` threshold writes using `idempotency_token`.
- `src/metrics.rs`, `src/session.rs` — HTTP/Prometheus instrumentation and rmcp session lifecycle.
- `build.rs` — optional build-time OpenAPI spec bundling (`INTERVALS_ICU_FETCH_SPEC_AT_BUILD=1`) for Tier 2 fallback.
- `src/dynamic/` — OpenAPI parsing, registry generation, dispatch runtime, and `raw_query/` (`discover.rs`, `execute.rs`, `policy.rs`).
- `src/compact.rs` — compact response shaping/token-efficiency behavior and dot-path `project_value_fields`.
- `src/domains/` — domain-specific helpers and value objects (including `lactate.rs` + `lactate/` for blood lactate validation/alignment/codec/readback and `progress.rs` for progress tracking).
- `src/engines/` — deterministic analytics: `changepoint.rs` (CTL plateau detection), `progress_tracking.rs` (progress report assembly, TID drift, hypotheses), `coach_metrics.rs` (load/HRV helpers), and many more.
- `src/intents/handlers/` — 10 intent handlers including `annotate_activity.rs` (recorded activity annotations + `annotate_activity/render.rs`), `track_progress.rs` (progress tracking), and `render/progress.rs`.
- `tests/e2e_http.rs`, `tests/http_mode_integration.rs`, `tests/e2e_mcp_tools_call.rs`, `tests/read_only_query_seam_verification.rs`, and `tests/e2e_stdio.rs` — end-to-end contract and multi-tenant isolation tests.
- `tests/dispatch_tests.rs` and `tests/dynamic_registry_tests.rs` — dynamic tool/runtime correctness.
- `tests/progress_tracking_integration.rs` — progress engine-level integration tests.

## Implementation rules

- Keep the typed client as the default execution path and preserve the opt-in dynamic adapter and internal registry.
- Keep MCP contract stable (`list_tools`, `call_tool`, prompts/resources behavior).
- Prefer additive changes with backward compatibility in tool argument handling.
- Use `?` and typed errors; do not use `unwrap()`/`expect()` in non-test code.
- Keep token-efficiency features (`compact`, field filtering, summary pathways) intact unless explicitly changing behavior.

## Testing expectations

- Any change in dynamic parsing/dispatch must update or add tests in:
  - `tests/dynamic_registry_tests.rs`,
  - `tests/dispatch_tests.rs`,
  - and relevant e2e tests when wire behavior changes.
- Any prompt/resource routing change in `src/lib.rs` should include coverage for the updated route or argument handling.
- Never remove failing assertions to make tests pass.

## Environment and runtime notes

- Both standard transports require `MCP_STATE_DB_PATH` (persistent local SQLite, one process per database) and `MCP_STATE_ENCRYPTION_KEY` (64 hex characters). There is no JSON import or standard in-memory fallback.
- STDIO requires `INTERVALS_ICU_API_KEY` and `INTERVALS_ICU_ATHLETE_ID`. HTTP instead requires `JWT_MASTER_KEY` (128 hex characters); `/auth` and the UI validate per-athlete credentials before issuing tokens.
- Dynamic registry & query seam settings: `INTERVALS_ICU_OPENAPI_SPEC`, `INTERVALS_ICU_SPEC_REFRESH_SECS`, `INTERVALS_ICU_DYNAMIC_DISPATCH_ENABLED` (off by default), `MCP_READ_ONLY_QUERY_ENABLED` (on by default), and build-time `INTERVALS_ICU_FETCH_SPEC_AT_BUILD`.
- Use `RUST_LOG` for logging filters. With a reverse proxy, pass `MCP_PUBLIC_BASE_PATH` through unchanged and configure `MCP_ALLOWED_HOSTS` for the MCP `Host` check. Restrict access to the operator UI separately.
- See the [root README](../../README.md#runtime-configuration) and [HTTP reliability notes](../../docs/HTTP_RELIABILITY.md).

## Code Navigation Rules

ALWAYS use octocode MCP tools before reading files directly:
- Use `semantic_search` to find relevant code by meaning
- Use `view_signatures` to understand file structure
- Use `graphrag` to explore dependencies between files
- Use `structural_search` for AST-level pattern search (replaces grep/rg)

NEVER:
- Run grep, rg, find to locate code — use semantic_search instead
- Read entire files to understand structure — use view_signatures instead
- Guess file locations — use graphrag overview first

WORKFLOW for any task:
1. graphrag overview → understand project structure
2. semantic_search → find relevant files
3. view_signatures → inspect structure of found files
4. Read only specific sections if needed

## Boundaries

### Always

- Read current code paths before refactoring (`src/lib.rs` + relevant `src/dynamic/*`).
- Run strict lint and relevant tests before finalizing.
- Keep changes minimal and focused on the requested behavior.

### Ask first

- Changes to public MCP behavior or wire-format semantics.
- New dependencies in `Cargo.toml`.
- Major changes to prompt set, resource URIs, or transport behavior.

### Never

- Hardcode secrets or log API keys/tokens.
- Bypass failing checks by suppressing warnings globally.
- Expose individual OpenAPI operations or mutating endpoints directly as public MCP tools, or replace the dynamic registry with static endpoint definitions (`discover_raw_data` / `query_raw_data` remain a strictly `GET`-only, JSON-only, credential-redacted, 48 KB-capped fallback).
- Modify unrelated workspace crates/files “while here”.

## Local Cargo commands

- For local Rust builds, checks, tests, and lints that call Cargo directly, use the `cargo gc` CLI (for example, `cargo gc build`, `cargo gc check`, `cargo gc test`, and `cargo gc clippy`). Preserve the documented arguments and use project-specific wrappers where required.
