# Domain Context — rusty_intervals_mcp

Single-context repo. This glossary is the canonical vocabulary for code, plans,
ADRs, and review output. When a term appears in an issue title, refactor
proposal, or test name, use the term as defined here.

## System shape

The server is an MCP (Model Context Protocol) bridge between an LLM host and the
Intervals.icu coaching API. Two transport modes (STDIO single-user, HTTP
multi-tenant) share one execution pipeline.

## Two-layer architecture

| Layer | Role | Stability |
|---|---|---|
| **Intent layer** (`intents/`) | Primary public MCP contract: ten curated coaching tools (`plan_training`, `analyze_training`, `modify_training`, `annotate_activity`, `compare_periods`, `assess_recovery`, `manage_profile`, `manage_gear`, `analyze_race`, `track_progress`) handling all deterministic coaching analytics and all writes. `IntentRouter` owns intent tool definitions and dispatch. | Stable. Curated. Survives upstream API drift. |
| **Read-only query seam** (`dynamic/` read surface) | Secondary public MCP contract: two strictly read-only JSON tools (`discover_raw_data`, `query_raw_data`) exposing long-tail upstream `GET` operations and raw fields when the ten intents are insufficient. Enabled by default; can be disabled via `MCP_READ_ONLY_QUERY_ENABLED=false`. | Bounded. Read-only. Redacted and size-capped. |
| **Dynamic upstream adapter** (`dynamic/`) | Internal capability catalogue: fetches, parses, caches the live OpenAPI spec from `/api/v1/docs` (with build-time fallback), exposes operation metadata, and dispatches HTTP calls for both the intent layer and the read-only query seam. | Adapts. Reflects current upstream shape. Write operations are never exposed directly to MCP clients. |

The intent layer and dynamic adapter connect via an `IntervalsClient` adapter: the typed trait stays as the intent-side contract; the dynamic runtime is the wire-side transport. See [ADR-0001](docs/adr/0001-two-layer-architecture-with-dynamic-upstream-adapter.md), [ADR-0013](docs/adr/0013-read-only-dynamic-query-seam.md), [ADR-0014](docs/adr/0014-native-rmcp-and-mcp-spec-alignment.md), and [ADR-0017](docs/adr/0017-activity-annotations-and-blood-lactate.md).

## Vocabulary

### Architecture terms

- **Intent** — a coaching capability exposed to the LLM host. Has a curated
  name, input schema, output schema, and handler. Never derived from an
  upstream operation id.
- **Capability boundary** — the public MCP surface crossed by `tools/list` and
  `tools/call`. Consists of the ten curated intents (owned by `IntentRouter`)
  plus the two read-only query seam tools (`discover_raw_data`,
  `query_raw_data`, when enabled). All mutating capabilities remain exclusively
  inside curated intents.
- **Read-only query seam** — the bounded, `GET`-only MCP surface
  (`discover_raw_data`, `query_raw_data`) that lets agents discover and fetch
  unmapped Intervals.icu JSON read operations and raw fields with projection,
  pagination, secret redaction, and response size limits. Never executes writes
  or file downloads. See [ADR-0013](docs/adr/0013-read-only-dynamic-query-seam.md).
- **Upstream operation** — a single HTTP operation in the Intervals.icu API,
  identified by its OpenAPI `operationId`. Write and binary operations stay
  private; eligible JSON `GET` operations may be discovered and queried through
  the read-only query seam.
- **Dynamic adapter** — the internal module that turns an upstream operation
  id into an actual HTTP call. Serves `IntervalsClient` for intents and the
  read-only query seam for eligible `GET` operations; write and binary
  operations are never exposed directly.
- **Strangler fig** — the migration pattern: typed `IntervalsClient` methods
  and dynamic dispatch coexist; new endpoints arrive via dynamic dispatch
  immediately, typed methods migrate incrementally. See ADR-0001.
- **Render seam** — presentation is not engine logic. Engines never
  construct `ContentBlock`s; engine presentation lives in
  `engines/analyze_training/render/` (data flows through
  `engines/{single,compare,period}.rs` untouched). Intent handlers own
  theirs, including `intents/handlers/render/` and handler-local markdown.

### Auth and token terms

- **Token record** — the server-side record of one issued bearer token:
  `jti`, athlete, issue/expiry timestamps, revocation state, and the athlete's
  upstream credential encrypted at rest.
- **Token registry** — the repository of token records, keyed by `jti`. The
  single source of truth for revocation and credential resolution for newly
  issued JWTs (from `/auth` and the UI alike). See [ADR-0011](docs/adr/0011-server-side-token-registry.md).
- **Upstream credential** — an athlete's Intervals.icu API key. Stored encrypted
  in the token registry; never embedded in a newly issued JWT.
- **Credential rotation** — replacement of the upstream API key on the same
  token record, preserving JWT identity, expiry, and replay ownership. Available
  to Rust embedders, not via HTTP, the operator panel, or MCP.
- **Legacy token** — a JWT that carries its encrypted upstream credential in
  its claims, with or without a registry `jti`. Valid legacy claims can still
  supply credentials when no stored credential is available; a known revocation,
  athlete mismatch, or registry read failure is not bypassed.
- **Operator panel** — the `/ui` token-management surface. A trusted,
  network-protected operator view (like `/metrics`), not a multi-tenant
  authenticated surface. OAuth discovery and exchange are proposed, not implemented.

### Mutation safety terms

- **Mutation journal** — local SQLite record of mutation reservations and outcomes,
  scoped by upstream base URL, athlete, and idempotency token. Standard STDIO
  and HTTP share this storage model; HTTP also persists the token registry there.
  MCP and browser sessions are separate. See [ADR-0012](docs/adr/0012-single-process-sqlite-state.md).
- **Replay owner** — the verified JWT `jti`, or a digest of the exact JWT when
  it lacks a `jti`. A reissued JWT is a different owner; STDIO uses its configured
  upstream and athlete without a JWT owner.
- **Replay** — return a retained completed result for the same operation scope,
  request fingerprint, and owner without repeating the upstream write.
- **Unknown outcome** — a reserved write whose effect could not be confirmed.
  It stays blocked across restarts; there is no supported in-server resolution action.

### Metric-domain terms

- **Load** — training stress value for one activity. Canonical source:
  `icu_training_load` (alias: `training_load`, `icuTrainingLoad`). Never
  derived from `moving_time`. Tracked in
  `analysis_fetch::extract_activity_load`.
- **Coverage** — fraction of activities in a window that expose a usable load
  value. Surfaced as `activities_with_load / activities_total`.
- **eFTP / W' / pMax** — Intervals.icu's power-duration anchors. Surfaced via
  `EspePowerAnchors` (never re-modelled locally) and gated off on non-power
  running, walking, and swimming workouts unless power data is present.
- **HRV / RHR baseline** — 60-day reference window, 7-day recent window,
  ln-transformed HRV, SWC = mean × CV × 0.5. Positions are neutral labels
  (Below / Within / Above), never medical claims.
- **Endurance evidence** — cycling-only, protocol-bound HR–power observations
  in matched 10-minute windows. Surfaced as observations with explicit
  availability reasons, never as composite scores or readiness labels. See
  `docs/METRIC_METHODS.md`.

### Module placement

| Concern | Module |
|---|---|
| Domain types (structs, enums) | `domains/` |
| Pure computation (no I/O) | `engines/` |
| I/O orchestration (fetch, decode, transform) | `engines/analysis_fetch/` |
| MCP intent handlers (validation + dispatch + render) | `intents/handlers/` |
| Coaching prompts & argument completions | `intents/prompts.rs` |
| Protocol-agnostic execution context (cancellation & progress) | `content/execution.rs` |
| Presentation (markdown rendering) | `intents/handlers/render/` and `engines/analyze_training/render/` |
| Upstream HTTP transport | `intervals_icu_client::http_client` |
| Dynamic OpenAPI runtime | `dynamic/` |
| Read-only query seam (`discover_raw_data`, `query_raw_data`) | `dynamic/raw_query/` |

## Out of vocabulary

Avoid: "service" (use **module**), "boundary" (use **seam** or **capability
boundary**), "API" for the MCP surface (use **contract** or **capability**),
"component" (use **module**).
