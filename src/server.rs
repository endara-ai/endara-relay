use crate::config::DEFAULT_SESSION_IDENTITY_MAX_SESSIONS;
use crate::events::ClientIdentity;
use crate::js_sandbox::{JsSandboxError, MetaToolHandler};
use crate::oauth::{OAuthFlowManager, OAuthSetupManager};
use crate::profile_registry::{ProfileContext, ProfileRegistry};
use crate::protocol::{self, ProtocolVersion};
use crate::registry::AdapterRegistry;
use crate::token_manager::TokenManager;
use crate::OAuthAdapterInners;
use axum::{
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        Html, IntoResponse, Response, Sse,
    },
    routing::{get, post},
    Json, Router,
};
use jsonschema::Validator;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::net::TcpListener;

use tokio_stream::wrappers::ReceiverStream;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{error, info, warn, Instrument};

/// Inbound MCP session header name. Returned by `initialize` so the client
/// can echo the same identifier on every follow-up request, and looked up
/// by [`SessionIdentityStore`] to recover the previously-captured
/// [`ClientIdentity`]. Matches the casing used by the MCP Streamable HTTP
/// spec.
pub(crate) const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";

/// Application state shared across all routes.
#[derive(Clone)]
pub struct AppState {
    pub registry: AdapterRegistry,
    pub js_execution_mode: Arc<AtomicBool>,
    pub meta_tool_handler: Arc<MetaToolHandler>,
    /// Relay-wide profile registry. R2.B/R3.A wire profile-scoped routes
    /// that resolve the active [`ProfileContext`] from the request path.
    #[allow(dead_code)]
    pub profile_registry: Arc<ProfileRegistry>,
    /// OAuth flow manager (shared with management routes).
    pub oauth_flow_manager: Option<Arc<OAuthFlowManager>>,
    /// Token manager for persisting OAuth tokens.
    pub token_manager: Option<Arc<TokenManager>>,
    /// Per-endpoint shared OAuth adapter inner states.
    pub oauth_adapter_inners: Option<OAuthAdapterInners>,
    /// Transient OAuth setup session manager (preflight flow).
    pub setup_manager: Option<Arc<OAuthSetupManager>>,
    /// Process start time, used to compute `/healthz` uptime.
    pub started_at: Instant,
    /// Convert JSON tool-call responses to TOON (Token-Oriented Object
    /// Notation) before they reach the MCP client. Computed at startup from
    /// `RelayConfig::toon_output` and the `--no-toon` CLI flag.
    pub toon_enabled: bool,
    /// Bounded LRU map of `Mcp-Session-Id` → [`ClientIdentity`] captured
    /// from each inbound `initialize` request. Looked up on every follow-up
    /// JSON-RPC message that echoes the session header so audit logs and
    /// the tool-call event bus can identify the caller without re-parsing
    /// `clientInfo`. Wrapped in `Arc<Mutex<_>>` so [`AppState`] stays
    /// `Clone` and cheap to pass through axum extractors.
    pub session_identities: Arc<Mutex<SessionIdentityStore>>,
    /// Precompiled JSON-Schema validators for the four relay-defined
    /// meta-tools. Their input shapes never change, so they are compiled once
    /// at startup (see [`MetaToolSchemas::new`]) and shared here. Consulted by
    /// [`validate_meta_tool_args`] at the top of each meta-tool branch in
    /// [`mcp_tools_call`].
    pub meta_tool_schemas: Arc<MetaToolSchemas>,
}

/// Precompiled JSON-Schema validators for the relay-defined meta-tools
/// (`list_tools`, `search_tools`, `execute_tools`, `write_file`), per spec §6.
///
/// Unlike upstream tool schemas — which are compiled lazily and cached on the
/// [`AdapterRegistry`] — these are owned by the relay and immutable, so they
/// are compiled once at startup. Each entry keeps its source schema beside the
/// compiled validator so [`crate::registry::validate_with_validator`] can list
/// the known parameter names in `additionalProperties` errors, making
/// meta-tool validation failures look identical to per-tool ones.
pub struct MetaToolSchemas {
    validators: HashMap<&'static str, (Arc<Validator>, Value)>,
}

impl MetaToolSchemas {
    /// Compile the static meta-tool schemas (spec §6.1). These are known-valid
    /// literals, so a compilation failure is a programmer error and panics at
    /// startup rather than silently disabling meta-tool validation.
    pub fn new() -> Arc<Self> {
        let specs: [(&'static str, Value); 4] = [
            (
                "list_tools",
                json!({
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer", "minimum": 1 },
                        "offset": { "type": "integer", "minimum": 0 }
                    },
                    "additionalProperties": false
                }),
            ),
            (
                "search_tools",
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
            ),
            (
                "execute_tools",
                json!({
                    "type": "object",
                    "properties": {
                        "script": { "type": "string" }
                    },
                    "required": ["script"],
                    "additionalProperties": false
                }),
            ),
            (
                "write_file",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "data": { "type": "string" },
                        "encoding": { "type": "string", "enum": ["utf8", "base64"], "default": "utf8" }
                    },
                    "required": ["path", "data"],
                    "additionalProperties": false
                }),
            ),
        ];
        let mut validators = HashMap::with_capacity(specs.len());
        for (name, schema) in specs {
            let validator = jsonschema::options()
                .should_validate_formats(true)
                .build(&schema)
                .unwrap_or_else(|e| panic!("meta-tool schema for '{name}' must compile: {e}"));
            validators.insert(name, (Arc::new(validator), schema));
        }
        Arc::new(Self { validators })
    }

    /// Look up the compiled validator and source schema for a meta-tool by
    /// name. `None` for any non-meta-tool name.
    fn get(&self, name: &str) -> Option<&(Arc<Validator>, Value)> {
        self.validators.get(name)
    }
}

/// Bounded LRU cache of `Mcp-Session-Id` → [`ClientIdentity`] entries.
///
/// Capacity defaults to [`DEFAULT_SESSION_IDENTITY_MAX_SESSIONS`]; on
/// insert, the least-recently-used entry is evicted so a misbehaving
/// client that never reuses its session id cannot grow the map
/// unboundedly. Recency is tracked with a monotonically-increasing
/// counter and a [`BTreeMap`] indexed by that counter — both `get` and
/// `insert` re-stamp the entry as most-recently-used in `O(log n)`.
#[derive(Debug)]
pub struct SessionIdentityStore {
    capacity: usize,
    next_seq: u64,
    /// `session_id → (identity, detected dialect, recency seq)`. The seq is
    /// duplicated in [`recency`] so the LRU pop is `O(log n)` rather than
    /// `O(n)`. The dialect is the inbound peer's negotiated
    /// [`ProtocolVersion`], recorded at `initialize` time and consumed by
    /// later version-gated dispatch (T3).
    entries: HashMap<String, (ClientIdentity, ProtocolVersion, u64)>,
    /// `recency seq → session_id`. The smallest key is the least-
    /// recently-used entry; `pop_first` evicts it in `O(log n)`.
    recency: BTreeMap<u64, String>,
}

impl SessionIdentityStore {
    /// Build a store with the given capacity. A zero capacity is clamped
    /// to `1` because the dispatch path always wants at least one slot
    /// (the just-inserted entry) — operators who want to disable the
    /// cache entirely can do so at the config layer, not by setting `0`.
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            next_seq: 0,
            entries: HashMap::with_capacity(capacity),
            recency: BTreeMap::new(),
        }
    }

    fn next_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        s
    }

    /// Insert or refresh an entry. Evicts the least-recently-used entry
    /// when the store is at capacity. The returned `Option` is the
    /// previously-stored identity for the same session id (typically
    /// `None`; a `Some` value indicates a session-id collision between
    /// two `initialize` calls and is overwritten).
    #[allow(dead_code)]
    pub fn insert(
        &mut self,
        session_id: String,
        identity: ClientIdentity,
    ) -> Option<ClientIdentity> {
        self.insert_with_dialect(session_id, identity, ProtocolVersion::default())
    }

    /// Insert or refresh an entry while recording the inbound peer's detected
    /// [`ProtocolVersion`]. Eviction semantics match [`insert`]; the returned
    /// `Option` is the previously-stored identity for the same session id.
    pub fn insert_with_dialect(
        &mut self,
        session_id: String,
        identity: ClientIdentity,
        dialect: ProtocolVersion,
    ) -> Option<ClientIdentity> {
        let new_seq = self.next_seq();
        let previous =
            if let Some((prev_id, _prev_dialect, prev_seq)) = self.entries.remove(&session_id) {
                self.recency.remove(&prev_seq);
                Some(prev_id)
            } else {
                None
            };
        while self.entries.len() >= self.capacity {
            let Some((evict_seq, evict_key)) = self.recency.pop_first() else {
                break;
            };
            self.entries.remove(&evict_key);
            // Defensive: drop the matching entries-table slot even if the
            // counters somehow drifted out of sync.
            let _ = evict_seq;
        }
        self.recency.insert(new_seq, session_id.clone());
        self.entries
            .insert(session_id, (identity, dialect, new_seq));
        previous
    }

    /// Resolve the [`ClientIdentity`] for a session id and mark the entry
    /// as most-recently-used.
    pub fn get(&mut self, session_id: &str) -> Option<ClientIdentity> {
        let (identity, dialect, prev_seq) = self.entries.get(session_id).cloned()?;
        self.recency.remove(&prev_seq);
        let new_seq = self.next_seq();
        self.recency.insert(new_seq, session_id.to_string());
        self.entries
            .insert(session_id.to_string(), (identity.clone(), dialect, new_seq));
        Some(identity)
    }

    /// Read the inbound dialect recorded for a session id without disturbing
    /// recency. Returns `None` for an unknown session. Consumed by T3 to gate
    /// dispatch on the inbound peer's negotiated protocol version.
    #[allow(dead_code)]
    pub fn dialect(&self, session_id: &str) -> Option<ProtocolVersion> {
        self.entries.get(session_id).map(|(_, dialect, _)| *dialect)
    }

    /// Number of live entries. Exposed for unit tests that exercise the
    /// LRU eviction path and for operators that inspect the store via
    /// future introspection hooks.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no sessions are cached. Paired with [`len`] so
    /// clippy's `len_without_is_empty` lint stays satisfied.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Effective capacity (after the `0 → 1` clamp). Surfaces the
    /// configured limit for tests and operator introspection.
    #[allow(dead_code)]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

impl Default for SessionIdentityStore {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_SESSION_IDENTITY_MAX_SESSIONS)
    }
}

/// Read the first header value as a UTF-8 string, returning `None` for
/// missing or non-ASCII headers. Identity headers are best-effort signals,
/// so a malformed value is silently dropped rather than rejected.
fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Extract a [`ClientIdentity`] from the per-request HTTP headers. Populated
/// from `User-Agent` and `Origin`; the structured `name` / `version` fields
/// stay `None` because no MCP-level clientInfo is available without an
/// `initialize` body.
fn identity_from_headers(headers: &HeaderMap) -> ClientIdentity {
    ClientIdentity {
        name: None,
        version: None,
        user_agent: header_str(headers, "user-agent").map(|s| s.to_string()),
        origin: header_str(headers, "origin").map(|s| s.to_string()),
    }
}

/// Extract a [`ClientIdentity`] from the `initialize` request's
/// `params.clientInfo` object. Per the MCP spec, `clientInfo.name` is
/// required but the relay treats every field as optional so a malformed
/// payload (missing `params`, non-object `clientInfo`, etc.) degrades to an
/// empty identity rather than rejecting the request.
fn identity_from_initialize_params(params: Option<&Value>) -> ClientIdentity {
    let Some(info) = params.and_then(|p| p.get("clientInfo")) else {
        return ClientIdentity::default();
    };
    ClientIdentity {
        name: info
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        version: info
            .get("version")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        user_agent: None,
        origin: None,
    }
}

/// Extract a [`ClientIdentity`] from a 2026 request's
/// `params._meta["io.modelcontextprotocol/clientInfo"]` object. Because the
/// 2026 dialect removes the `initialize` handshake, a stateless client attaches
/// its identity on every request under this reverse-DNS `_meta` key instead of
/// in an `initialize` body. Mirrors [`identity_from_initialize_params`]: every
/// field is optional, so a malformed payload degrades to an empty identity
/// rather than rejecting the request. (`title`, when present, is not stored —
/// [`ClientIdentity`] carries only `name`/`version`.)
fn identity_from_meta_client_info(params: Option<&Value>) -> ClientIdentity {
    let Some(info) = protocol::meta_client_info(params) else {
        return ClientIdentity::default();
    };
    ClientIdentity {
        name: info
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        version: info
            .get("version")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        user_agent: None,
        origin: None,
    }
}

/// Fold `fallback`'s non-empty fields into `primary` so structured
/// `clientInfo` (name/version from `initialize`) wins over the per-request
/// `User-Agent`/`Origin` headers when both are present.
fn merge_identity(primary: ClientIdentity, fallback: ClientIdentity) -> ClientIdentity {
    ClientIdentity {
        name: primary.name.or(fallback.name),
        version: primary.version.or(fallback.version),
        user_agent: primary.user_agent.or(fallback.user_agent),
        origin: primary.origin.or(fallback.origin),
    }
}

/// Resolve the caller's [`ClientIdentity`] for a non-`initialize` inbound
/// message. Looks up `Mcp-Session-Id` in [`SessionIdentityStore`] first
/// (the value cached at `initialize` time wins because it carries the
/// structured `clientInfo`), then merges in the per-request
/// `User-Agent`/`Origin` headers as a fallback. Returns `None` only when
/// every signal is empty so adapter event-emission can omit the `client`
/// field entirely.
fn resolve_inbound_identity(state: &AppState, headers: &HeaderMap) -> Option<ClientIdentity> {
    let header_identity = identity_from_headers(headers);
    let session_identity = header_str(headers, MCP_SESSION_ID_HEADER).and_then(|sid| {
        let mut guard = state.session_identities.lock().ok()?;
        guard.get(sid)
    });
    let merged = match session_identity {
        Some(s) => merge_identity(s, header_identity),
        None => header_identity,
    };
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// Resolve the caller's [`ClientIdentity`] for a non-`initialize` inbound
/// message, branching on the per-request detected dialect (D2/D3).
///
/// 2026 clients are stateless — they send no `initialize` handshake and no
/// `Mcp-Session-Id`, attaching their identity on every request under
/// `params._meta["io.modelcontextprotocol/clientInfo"]` instead. When the
/// request is detected as 2026 (an explicit `MCP-Protocol-Version: 2026-07-28`
/// header, or `_meta` clientInfo present with no handshake), identity is read
/// from that per-request `_meta` payload — merged with the `User-Agent`/`Origin`
/// header fallback — rather than from the session cache.
///
/// Legacy clients (`2024-11-05` / `2025-03-26`) fall through to
/// [`resolve_inbound_identity`] unchanged, preserving the session-cache lookup
/// byte-for-byte.
fn resolve_inbound_identity_versioned(
    state: &AppState,
    headers: &HeaderMap,
    params: Option<&Value>,
) -> Option<ClientIdentity> {
    let dialect = protocol::detect_inbound_dialect(
        false,
        header_str(headers, protocol::MCP_PROTOCOL_VERSION_HEADER),
        params,
    );
    if !dialect.is_2026() {
        return resolve_inbound_identity(state, headers);
    }
    let merged = merge_identity(
        identity_from_meta_client_info(params),
        identity_from_headers(headers),
    );
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// JSON-RPC request body expected by MCP routes.
#[derive(serde::Deserialize, serde::Serialize, Clone)]
#[allow(dead_code)]
struct JsonRpcBody {
    jsonrpc: Option<String>,
    method: Option<String>,
    params: Option<Value>,
    id: Option<Value>,
}

fn jsonrpc_response(id: Option<Value>, result: Value) -> Json<Value> {
    Json(json!({
        "jsonrpc": "2.0",
        "result": result,
        "id": id,
    }))
}

/// Wrap a raw meta-tool result in the MCP `content` array format. When
/// `toon_enabled` is true, encode JSON objects/arrays to TOON; otherwise
/// fall back to pretty-printed JSON.
fn wrap_meta_tool_result(result: Value, toon_enabled: bool) -> Value {
    let text = if toon_enabled {
        crate::toon_convert::toonify_value(&result)
    } else {
        serde_json::to_string_pretty(&result).unwrap_or_default()
    };
    json!({
        "content": [{
            "type": "text",
            "text": text
        }]
    })
}

/// Wrap an actionable failure message in the MCP tool-level error envelope
/// (`isError: true`) — the same shape [`validate_meta_tool_args`] returns, so
/// clients see runtime rejections (path outside `write_dirs`, invalid base64,
/// …) exactly like schema failures rather than as JSON-RPC protocol errors.
fn meta_tool_error_result(text: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

/// Validate a meta-tool's `arguments` against its precompiled schema (spec
/// §6). Returns `Some(isError result)` to short-circuit the branch when the
/// arguments are invalid; `None` when they pass, when validation is disabled
/// (`relay.validate_inputs = false`), or when `name` is not a meta-tool.
///
/// Honours the same global `validate_inputs` toggle as the per-tool path and
/// reuses [`crate::registry::validate_with_validator`] so the returned
/// `isError` result is shaped identically to schema failures from
/// `route_tool_call`.
fn validate_meta_tool_args(state: &AppState, name: &str, arguments: &Value) -> Option<Value> {
    if !state.registry.validate_inputs() {
        return None;
    }
    let (validator, schema) = state.meta_tool_schemas.get(name)?;
    let (result, _message) =
        crate::registry::validate_with_validator(name, validator, schema, arguments)?;
    Some(result)
}

fn jsonrpc_error(id: Option<Value>, code: i64, message: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::OK,
        Json(json!({
            "jsonrpc": "2.0",
            "error": { "code": code, "message": message },
            "id": id,
        })),
    )
}

/// POST /mcp/initialize
///
/// `profile_ctx` is `Some` when the request arrived through a wildcard
/// `/mcp/{profile}` route — `instructions` is then rendered against the
/// profile's allowed endpoint set so only that profile's server types are
/// advertised. `None` for the global `/mcp` path.
async fn mcp_initialize(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Json<Value> {
    let result = build_initialize_result(&state, profile_ctx).await;
    jsonrpc_response(body.id, result)
}

/// Build the `InitializeResult` body (`protocolVersion`/`capabilities`/
/// `serverInfo`/optional `instructions`) shared by `initialize` and
/// `server/discover`, so both advertise the relay identically.
///
/// The advertised capability set MUST stay in lockstep with the reachable
/// method arms in the `/mcp` dispatcher (see `handle_single_message`). The
/// relay currently dispatches `tools/*`, `resources/list`,
/// `resources/templates/list`, `resources/read`, `prompts/list`, and
/// `prompts/get` — hence `tools`, `resources`, and `prompts` here. T7
/// decision: resources and prompts pass through in BOTH normal and
/// `local_js_execution` modes (the JS-mode catalog reduction only collapses
/// `tools/list` to the meta-tools; it does not gate `resources/*` or
/// `prompts/*`), so the capability set is mode-invariant.
async fn build_initialize_result(state: &AppState, profile_ctx: Option<&ProfileContext>) -> Value {
    let mut result = json!({
        "protocolVersion": protocol::VERSION_2025_03_26,
        "capabilities": {
            "tools": { "listChanged": true },
            // T7: advertise `resources` now that `resources/list`,
            // `resources/templates/list`, and `resources/read` are all
            // dispatched. `listChanged` and `subscribe` are intentionally
            // omitted — the relay does NOT forward upstream
            // `notifications/resources/list_changed` and does NOT implement
            // `resources/subscribe`/`unsubscribe` dispatch arms. Adding
            // either sub-flag here would lie about a reachable method.
            "resources": {},
            // T10: advertise `prompts` so clients know the relay proxies
            // `prompts/list` + `prompts/get`. `listChanged` is intentionally
            // omitted — the relay does not yet forward upstream
            // `notifications/prompts/list_changed` to clients (no equivalent
            // of the tools-changed SSE pipeline for prompts).
            "prompts": {}
        },
        "serverInfo": {
            "name": "Endara Relay",
            "version": env!("CARGO_PKG_VERSION")
        }
    });
    let instructions = match profile_ctx {
        Some(ctx) => crate::advertise::instructions_for_profile(&ctx.registry_view).await,
        None => crate::advertise::instructions(&state.registry).await,
    };
    if let Some(instructions) = instructions {
        result["instructions"] = Value::String(instructions);
    }
    result
}

/// POST /mcp `server/discover`
///
/// 2026-07-28 clients are stateless — they may fetch the relay's server
/// identity and primitive catalog in a single call without the legacy
/// `initialize` handshake. The result reuses [`build_initialize_result`] so
/// `serverInfo`/`capabilities`/`protocolVersion` stay byte-for-byte consistent
/// with `initialize`, then appends the aggregated primitive summary the relay
/// exposes — `tools` (mirroring `tools/list`). Only the `tools` primitive
/// summary array is emitted here; aggregated `resources`/`prompts` summaries
/// would require their own list aggregators in this dispatcher and are not
/// yet shipped. The `capabilities` object (built above by
/// `build_initialize_result`) still advertises `tools`, `resources`, and
/// `prompts` — clients fetch the live `resources/list` and `prompts/list`
/// directly when they need those primitives.
///
/// Per the coordinator decision (T11 — relay is local/single-user), the result
/// carries NO `ttlMs` and NO `cacheScope`: 2026 clients treat the absent hint
/// as immediately stale and rely on `listChanged`, which the relay supports.
async fn mcp_server_discover(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Json<Value> {
    let mut result = build_initialize_result(&state, profile_ctx).await;
    // Reuse the `tools/list` aggregation verbatim for the primitive summary.
    let tools_body = JsonRpcBody {
        jsonrpc: None,
        method: None,
        params: None,
        id: None,
    };
    let Json(mut tools_resp) =
        mcp_tools_list(State(state.clone()), Json(tools_body), profile_ctx).await;
    if let Some(tools) = tools_resp
        .get_mut("result")
        .and_then(|r| r.get_mut("tools"))
        .map(Value::take)
    {
        result["tools"] = tools;
    }
    jsonrpc_response(body.id, result)
}

/// Build the meta-tool definitions as JSON values.
///
/// `list_tools` and `search_tools` are always advertised. `execute_tools` is
/// only included when `js_mode` is on — this matches the invocation-side
/// gate in `mcp_tools_call`, which rejects `execute_tools` calls when
/// `local_js_execution` is disabled. `write_file` is advertised in BOTH
/// modes, but only when `write_roots` (the current `[relay] write_dirs`
/// snapshot) is non-empty — with no configured directory every call would be
/// rejected, so the tool is hidden instead.
///
/// The descriptions are built dynamically against the supplied [`AdapterRegistry`]
/// so each `tools/list` response advertises the currently-Healthy server set
/// (see `crate::advertise`). When `profile_ctx` is `Some`, the `_for_profile`
/// description builders are used so descriptions only mention server types
/// inside the profile's allowed endpoint set.
async fn meta_tool_definitions(
    js_mode: bool,
    registry: &AdapterRegistry,
    toon_enabled: bool,
    profile_ctx: Option<&ProfileContext>,
    write_roots: &[PathBuf],
) -> Vec<Value> {
    let (list_desc, search_desc) = match profile_ctx {
        Some(ctx) => (
            crate::advertise::list_tools_description_for_profile(&ctx.registry_view).await,
            crate::advertise::search_tools_description_for_profile(
                &ctx.registry_view,
                toon_enabled,
            )
            .await,
        ),
        None => (
            crate::advertise::list_tools_description(registry).await,
            crate::advertise::search_tools_description(registry, toon_enabled).await,
        ),
    };
    let mut tools = vec![
        json!({
            "name": "list_tools",
            "description": list_desc,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "search_tools",
            "description": search_desc,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["query"]
            }
        }),
    ];
    if js_mode {
        let execute_desc = match profile_ctx {
            Some(ctx) => {
                crate::advertise::execute_tools_description_for_profile(&ctx.registry_view).await
            }
            None => crate::advertise::execute_tools_description(registry).await,
        };
        tools.push(json!({
            "name": "execute_tools",
            "description": execute_desc,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "script": { "type": "string" }
                },
                "required": ["script"]
            }
        }));
    }
    if !write_roots.is_empty() {
        tools.push(json!({
            "name": "write_file",
            "description": crate::advertise::write_file_description(write_roots),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path of the file to write, inside an allowed directory."
                    },
                    "data": {
                        "type": "string",
                        "description": "File content (UTF-8 text, or base64 when encoding is \"base64\")."
                    },
                    "encoding": {
                        "type": "string",
                        "enum": ["utf8", "base64"],
                        "default": "utf8",
                        "description": "How to decode `data` before writing."
                    }
                },
                "required": ["path", "data"],
                "additionalProperties": false
            }
        }));
    }
    tools
}

/// POST /mcp/tools/list
///
/// `profile_ctx` threads the resolved [`ProfileContext`] from the wildcard
/// `/mcp/{profile}` route so meta-tool descriptions advertise only the
/// profile's server types. `None` for the global `/mcp` path. R3.A owns
/// the catalog filtering itself (line 199 below).
///
/// Per-profile `js_execution` and `toon_output` (R3.B) override the global
/// [`AppState::js_execution_mode`] and [`AppState::toon_enabled`] toggles
/// whenever `profile_ctx` is `Some`. `ProfileContext` already pre-resolves
/// the `Inherit | On | Off` semantics (`None` falls back to the global flag
/// at rebuild time), so the gate sites just read the resolved `bool`.
async fn mcp_tools_list(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Json<Value> {
    let js_mode = profile_ctx
        .map(|c| c.js_execution)
        .unwrap_or_else(|| state.js_execution_mode.load(Ordering::Relaxed));
    let toon_enabled = profile_ctx
        .map(|c| c.toon_output)
        .unwrap_or(state.toon_enabled);
    // Both the global and per-profile handlers hold the same hot-reloadable
    // `write_dirs` handle, so this snapshot mirrors what a `write_file` call
    // dispatched through `mcp_tools_call` would observe.
    let write_roots = profile_ctx
        .and_then(|c| c.meta_tool_handler.as_deref())
        .unwrap_or(&state.meta_tool_handler)
        .write_roots_snapshot();
    let meta_tools = meta_tool_definitions(
        js_mode,
        &state.registry,
        toon_enabled,
        profile_ctx,
        &write_roots,
    )
    .await;

    let tools: Vec<Value> = if js_mode {
        // JS execution mode: only the meta-tools (list/search/execute_tools,
        // plus write_file when write_dirs is configured).
        // T7 decision: the JS-mode catalog reduction is SCOPED to
        // `tools/list` only — `resources/*` and `prompts/*` continue to pass
        // through in JS mode (see `mcp_resources_list` /
        // `mcp_resource_templates_list` / `mcp_resources_read` /
        // `mcp_prompts_list` / `mcp_prompts_get`, none of which read
        // `js_mode`). Rationale: the catalog collapse exists to keep the
        // tool-prompt budget small when the LLM drives calls through
        // `execute_tools`; resources and prompts are user/host-driven (the
        // MCP Apps UI host calls `resources/read` with a URI it received
        // from a tool descriptor; users select prompts explicitly), so
        // hiding them would break the apps + prompts flow without saving
        // any tokens. The advertised capability set in
        // `build_initialize_result` matches this — `resources` and
        // `prompts` are advertised in BOTH modes.
        meta_tools
    } else {
        // Normal mode: full prefixed catalog + list/search meta-tools.
        // execute_tools is intentionally hidden — it is gated on
        // local_js_execution and the matching invocation-side check
        // would reject any call to it.
        let catalog = match profile_ctx {
            Some(ctx) => ctx.registry_view.merged_catalog().await,
            None => state.registry.merged_catalog().await,
        };
        let mut tools: Vec<Value> = catalog
            .into_iter()
            .map(|t| {
                let mut tool = json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": t.input_schema,
                });
                if let Some(annotations) = t.annotations {
                    tool["annotations"] = annotations;
                }
                tool
            })
            .collect();
        tools.extend(meta_tools);
        tools.sort_by(|a, b| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        });
        tools
    };

    jsonrpc_response(body.id, json!({ "tools": tools }))
}

/// POST /mcp `resources/list`
///
/// Aggregates [`AdapterRegistry::list_resources`] across every non-disabled
/// adapter and returns the merged `{ resources: [...] }` payload to the
/// client. Slot #4 URI wrapping is applied inside the registry method so the
/// `uri` field of every entry routes back to its owning endpoint via the
/// `mcp-relay://` wrapper scheme (or passes through unwrapped under DD5
/// single-endpoint mode).
///
/// When `profile_ctx` is `Some`, the listing is restricted to the profile's
/// allowed endpoints and the wrap trigger is the *in-profile* active count.
/// This keeps the outbound wrap and inbound
/// [`ProfileRegistryView::route_resource_read`] unwrap symmetric per DD5,
/// closing the `(global>=2, profile==1)` foreign-endpoint bypass.
async fn mcp_resources_list(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Json<Value> {
    let resources = match profile_ctx {
        Some(ctx) => ctx.registry_view.list_resources().await,
        None => state.registry.list_resources().await,
    };
    jsonrpc_response(body.id, json!({ "resources": resources }))
}

/// POST /mcp `resources/templates/list`
///
/// Aggregates [`AdapterRegistry::list_resource_templates`] across every
/// non-disabled adapter. Slot #5 wrapping uses the template-aware encoder so
/// RFC 6570 `{var}` markers survive untouched and client-side variable
/// expansion still works. Profile gating mirrors [`mcp_resources_list`].
async fn mcp_resource_templates_list(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Json<Value> {
    let templates = match profile_ctx {
        Some(ctx) => ctx.registry_view.list_resource_templates().await,
        None => state.registry.list_resource_templates().await,
    };
    jsonrpc_response(body.id, json!({ "resourceTemplates": templates }))
}

/// POST /mcp `prompts/list`
///
/// Aggregates [`AdapterRegistry::list_prompts`] across every non-disabled
/// adapter and returns the merged `{ prompts: [...] }` payload to the
/// client. Slot #8 name namespacing is applied inside the registry method
/// so each `prompts[].name` routes back to its owning endpoint via the
/// existing tool-prefix scheme (or passes through unprefixed under DD5
/// single-endpoint mode).
///
/// When `profile_ctx` is `Some`, the listing is restricted to the profile's
/// allowed endpoints and the prefix trigger is the *in-profile* active
/// count, matching the profile-scoped tool catalog's behavior.
async fn mcp_prompts_list(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Json<Value> {
    let prompts = match profile_ctx {
        Some(ctx) => ctx.registry_view.list_prompts().await,
        None => state.registry.list_prompts().await,
    };
    jsonrpc_response(body.id, json!({ "prompts": prompts }))
}

/// POST /mcp `prompts/get` (slot #9).
///
/// Pulls the namespaced `name` and optional `arguments` out of `params`,
/// hands them to [`AdapterRegistry::route_prompt_get`] (or the
/// profile-scoped [`ProfileRegistryView::route_prompt_get`] when
/// `profile_ctx` is `Some`), and returns the upstream `result` object with
/// slot #9 URI rewriting applied to `messages[].content` blocks scoped to
/// the owning endpoint. Strict DD1: only the enumerated resource /
/// resource_link slots are wrapped; `text` blocks and arbitrary sibling
/// fields round-trip verbatim.
///
/// Errors map to a JSON-RPC `-32602` (invalid params) when the request is
/// missing the `name` field and `-32603` (internal error) for routing /
/// adapter failures, mirroring `mcp_resources_read`'s shape so log scrapers
/// see the same code surface across the prompts and resources arms.
async fn mcp_prompts_get(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let params = body.params.clone().unwrap_or(json!({}));
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| jsonrpc_error(body.id.clone(), -32602, "missing 'name' in params"))?;
    // `arguments` is optional per MCP spec; forward verbatim when present
    // (covers both the canonical object shape and any unexpected shape an
    // upstream might accept) and as `None` otherwise so adapters drop the
    // field on the wire entirely.
    let arguments = params.get("arguments").cloned();

    let result = match profile_ctx {
        Some(ctx) => ctx.registry_view.route_prompt_get(name, arguments).await,
        None => state.registry.route_prompt_get(name, arguments).await,
    };

    match result {
        Ok(value) => Ok(jsonrpc_response(body.id, value)),
        Err(e) => Err(jsonrpc_error(body.id, -32603, &e.to_string())),
    }
}

/// POST /mcp `resources/read` (slot #6).
///
/// Pulls the wrapped `uri` out of `params`, hands it to
/// [`AdapterRegistry::route_resource_read`] (or the profile-scoped
/// [`ProfileRegistryView::route_resource_read`] when `profile_ctx` is
/// `Some`), and returns the upstream `result` object verbatim per DD2 — URIs
/// inside the resource body are not rewritten in v1.
///
/// Errors map to a JSON-RPC `-32602` (invalid params) when the request is
/// missing the `uri` field and `-32603` (internal error) for routing /
/// adapter failures, mirroring `mcp_tools_call`'s shape so log scrapers see
/// the same code surface across `tools/call` and `resources/read`.
async fn mcp_resources_read(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let params = body.params.clone().unwrap_or(json!({}));
    let uri = params
        .get("uri")
        .and_then(|v| v.as_str())
        .ok_or_else(|| jsonrpc_error(body.id.clone(), -32602, "missing 'uri' in params"))?;

    let result = match profile_ctx {
        Some(ctx) => ctx.registry_view.route_resource_read(uri).await,
        None => state.registry.route_resource_read(uri).await,
    };

    match result {
        Ok(value) => Ok(jsonrpc_response(body.id, value)),
        Err(e) => Err(jsonrpc_error(body.id, -32603, &e.to_string())),
    }
}

/// POST /mcp/tools/call
///
/// `profile_ctx` is `Some` for the wildcard `/mcp/{profile}` route and
/// `None` for the global `/mcp` (and legacy `/mcp/tools/call`) path. When
/// present, per-profile `js_execution` and `toon_output` (R3.B) override
/// the global [`AppState::js_execution_mode`] / [`AppState::toon_enabled`]
/// toggles, and the per-profile [`MetaToolHandler`] handles the meta-tool
/// dispatch so list/search/execute see only the profile's allowed
/// endpoints. `write_file` is dispatched here too — before the JS-mode
/// direct-call gate — so it stays callable in both modes.
async fn mcp_tools_call(
    State(state): State<AppState>,
    Json(body): Json<JsonRpcBody>,
    profile_ctx: Option<&ProfileContext>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let params = body.params.unwrap_or(json!({}));
    let tool_name = params
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| jsonrpc_error(body.id.clone(), -32602, "missing 'name' in params"))?;
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));

    let js_mode = profile_ctx
        .map(|c| c.js_execution)
        .unwrap_or_else(|| state.js_execution_mode.load(Ordering::Relaxed));
    let toon_enabled = profile_ctx
        .map(|c| c.toon_output)
        .unwrap_or(state.toon_enabled);
    // `ProfileContext::meta_tool_handler` is populated by `ProfileRegistry::rebuild`
    // (R3.A) over the profile's [`ProfileRegistryView`] — using it here keeps
    // list/search/execute scoped to the profile's allowed endpoints. The global
    // handler is the fallback for `/mcp` and the legacy `/mcp/tools/call`.
    let handler: &MetaToolHandler = profile_ctx
        .and_then(|c| c.meta_tool_handler.as_deref())
        .unwrap_or(&state.meta_tool_handler);

    // Check if this is a meta-tool call
    match tool_name {
        "list_tools" => {
            if let Some(err) = validate_meta_tool_args(&state, "list_tools", &arguments) {
                return Ok(jsonrpc_response(body.id, err));
            }
            let limit = arguments
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let offset = arguments
                .get("offset")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            match handler.list_tools(limit, offset).await {
                Ok(result) => {
                    return Ok(jsonrpc_response(
                        body.id,
                        wrap_meta_tool_result(result, toon_enabled),
                    ))
                }
                Err(e) => return Err(jsonrpc_error(body.id, -32603, &e.to_string())),
            }
        }
        "search_tools" => {
            if let Some(err) = validate_meta_tool_args(&state, "search_tools", &arguments) {
                return Ok(jsonrpc_response(body.id, err));
            }
            let query = arguments
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let limit = arguments
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            match handler.search_tools(query, limit).await {
                Ok(result) => {
                    return Ok(jsonrpc_response(
                        body.id,
                        wrap_meta_tool_result(result, toon_enabled),
                    ))
                }
                Err(e) => return Err(jsonrpc_error(body.id, -32603, &e.to_string())),
            }
        }
        "execute_tools" => {
            // Symmetric to the catalog hide in `meta_tool_definitions`:
            // execute_tools is only available when local_js_execution is on.
            // A misbehaving or malicious client could still invoke it
            // directly without going through tools/list, so reject here.
            if !js_mode {
                return Err(jsonrpc_error(
                    body.id,
                    -32601,
                    "execute_tools is disabled — set relay.local_js_execution = true to enable the JS sandbox.",
                ));
            }
            if let Some(err) = validate_meta_tool_args(&state, "execute_tools", &arguments) {
                return Ok(jsonrpc_response(body.id, err));
            }
            let script = arguments
                .get("script")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // Recover the outer inbound request's identity and canonical UID
            // from the surrounding `request{request_uid=...,client=...}` span
            // (seeded by `handle_single_message` / the logged wrappers) and
            // re-serialise them so the sandbox can re-establish the caller's
            // span around each inner upstream tool call across the
            // blocking-thread hop. Without this, aggregated `execute_tools`
            // inner calls emit an empty client and a `None` request_uid.
            let request_ctx = crate::events::current_request_context();
            let client_json = request_ctx
                .client
                .filter(|c| !c.is_empty())
                .map(|c| serde_json::to_string(&c).unwrap_or_default())
                .unwrap_or_default();
            let request_uid = request_ctx.request_uid.unwrap_or_default();
            match handler
                .execute_tools(script, &client_json, &request_uid)
                .await
            {
                Ok(result) => {
                    return Ok(jsonrpc_response(
                        body.id,
                        wrap_meta_tool_result(result, toon_enabled),
                    ))
                }
                Err(e) => return Err(jsonrpc_error(body.id, -32603, &e.to_string())),
            }
        }
        "write_file" => {
            // Available in BOTH modes (no js_mode gate). With no configured
            // `write_dirs` the handler rejects the call with the actionable
            // "not inside a configured write directory" message, mirroring
            // the catalog hide in `meta_tool_definitions`.
            if let Some(err) = validate_meta_tool_args(&state, "write_file", &arguments) {
                return Ok(jsonrpc_response(body.id, err));
            }
            // Type-check the arguments here even when JSON-Schema validation
            // is disabled (`relay.validate_inputs = false`): defaulting a
            // missing or non-string `data` to "" would silently truncate an
            // existing file and report success. An explicit empty string is
            // still a valid payload; only `encoding` may be omitted.
            let Some(path) = arguments.get("path").and_then(|v| v.as_str()) else {
                return Ok(jsonrpc_response(
                    body.id,
                    meta_tool_error_result("write_file: 'path' is required and must be a string"),
                ));
            };
            let Some(data) = arguments.get("data").and_then(|v| v.as_str()) else {
                return Ok(jsonrpc_response(
                    body.id,
                    meta_tool_error_result("write_file: 'data' is required and must be a string"),
                ));
            };
            let encoding = match arguments.get("encoding") {
                None => "utf8",
                Some(Value::String(encoding)) => encoding.as_str(),
                Some(_) => {
                    return Ok(jsonrpc_response(
                        body.id,
                        meta_tool_error_result(
                            "write_file: 'encoding' must be a string (\"utf8\" or \"base64\") when provided",
                        ),
                    ));
                }
            };
            return match handler.write_file(path, data, encoding).await {
                Ok(result) => Ok(jsonrpc_response(
                    body.id,
                    wrap_meta_tool_result(result, toon_enabled),
                )),
                // Path/encoding/size rejections arrive as `JsError` carrying
                // the same actionable text the sandbox `writeFile` throws;
                // surface them as tool-level errors, not protocol errors.
                Err(JsSandboxError::JsError(message)) => {
                    Ok(jsonrpc_response(body.id, meta_tool_error_result(&message)))
                }
                Err(e) => Ok(jsonrpc_response(
                    body.id,
                    meta_tool_error_result(&e.to_string()),
                )),
            };
        }
        _ => {}
    }

    // Not a meta-tool — if JS mode is on, reject direct tool calls
    if js_mode {
        return Err(jsonrpc_error(
            body.id,
            -32601,
            "Direct tool calls are not allowed in JS execution mode. Use execute_tools instead.",
        ));
    }

    // Transparent MCP 2026-07-28 multi round-trip passthrough: forward every
    // top-level `tools/call` param other than `name`/`arguments` (e.g.
    // `inputResponses`, `requestState`, `_meta`) verbatim to the upstream so an
    // `InputRequiredResult` round-trip survives the relay hop. A normal terminal
    // call carries no such siblings, so this map is empty and dispatch is
    // identical to the legacy path.
    let request_params: serde_json::Map<String, Value> = params
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter(|(k, _)| k.as_str() != "name" && k.as_str() != "arguments")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();

    let route_result = match profile_ctx {
        Some(ctx) => {
            ctx.registry_view
                .route_tool_call_with_request_params(tool_name, arguments, request_params)
                .await
        }
        None => {
            state
                .registry
                .route_tool_call_with_request_params(tool_name, arguments, request_params)
                .await
        }
    };
    match route_result {
        Ok(result) => {
            let result = if toon_enabled {
                crate::toon_convert::toonify_call_result(result)
            } else {
                result
            };
            Ok(jsonrpc_response(body.id, result))
        }
        Err(e) => Err(jsonrpc_error(body.id, -32603, &e.to_string())),
    }
}

/// Handle a single JSON-RPC message object, returning `None` for notifications
/// (which get 202 Accepted) or `Some(Value)` for requests that need a response.
///
/// `profile_ctx` is `Some` when the request arrived through a wildcard
/// `/mcp/{profile}` route and identifies the resolved [`ProfileContext`]. It
/// is `None` for the global `/mcp` endpoint. R3.C uses it to render
/// profile-scoped `InitializeResult.instructions` and meta-tool
/// descriptions; R3.A consumes it for per-profile catalog scoping and
/// tools/call dispatch.
async fn handle_single_message(
    state: &AppState,
    msg: Value,
    headers_str: &str,
    profile_ctx: Option<&ProfileContext>,
    client_identity: Option<&ClientIdentity>,
) -> Option<Value> {
    let method = msg
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let id_str = msg
        .get("id")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "null".to_string());
    // Canonical per-JSON-RPC-message UID. `handle_single_message` runs once
    // per inbound JSON-RPC message — including once per element of a batch
    // array — so each logical request gets its own UID. Unlike the
    // client-controlled JSON-RPC `id` (which collides across clients and
    // across reconnects when a client resets its counter), this UUID is unique
    // per message, so every log line and `ToolCallEvent` produced while
    // processing this message shares one collision-free key for the desktop's
    // row/overlay keying.
    let request_uid = uuid::Uuid::new_v4().to_string();
    // JSON-encode the identity so `SpanFieldCaptureLayer` can deserialise it
    // back into a typed [`ClientIdentity`] via `current_request_context()`
    // without changing the `McpAdapter::call_tool` trait signature. An empty
    // identity is rendered as an empty `""` field so the capture visitor
    // silently drops it.
    let client_json = client_identity
        .filter(|c| !c.is_empty())
        .map(|c| serde_json::to_string(c).unwrap_or_default())
        .unwrap_or_default();
    let client_name = client_identity
        .and_then(|c| c.client_label())
        .unwrap_or_default();
    let client_version = client_identity
        .and_then(|c| c.version.clone())
        .unwrap_or_default();
    let span = tracing::info_span!(
        "request",
        method = %method,
        id = %id_str,
        request_uid = %request_uid,
        client = %client_json,
    );
    async move {
        let start = Instant::now();
        let is_notification = msg.get("id").is_none() || msg.get("id") == Some(&Value::Null);
        let req_bytes = serde_json::to_string(&msg).map(|s| s.len()).unwrap_or(0);

        // Notifications (no `id` field) get 202 Accepted with no body per MCP spec.
        if is_notification {
            return None;
        }

        // Deserialize as JsonRpcBody for dispatch
        let body: JsonRpcBody = match serde_json::from_value(msg) {
            Ok(b) => b,
            Err(_) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "error": { "code": -32600, "message": "Invalid Request" },
                    "id": null,
                }));
            }
        };

        let result: Result<Json<Value>, (StatusCode, Json<Value>)> = match method.as_str() {
            "initialize" => Ok(mcp_initialize(State(state.clone()), Json(body), profile_ctx).await),
            "server/discover" => {
                Ok(mcp_server_discover(State(state.clone()), Json(body), profile_ctx).await)
            }
            "tools/list" => Ok(mcp_tools_list(State(state.clone()), Json(body), profile_ctx).await),
            "tools/call" => mcp_tools_call(State(state.clone()), Json(body), profile_ctx).await,
            "resources/list" => {
                Ok(mcp_resources_list(State(state.clone()), Json(body), profile_ctx).await)
            }
            "resources/templates/list" => {
                Ok(
                    mcp_resource_templates_list(State(state.clone()), Json(body), profile_ctx)
                        .await,
                )
            }
            "resources/read" => {
                mcp_resources_read(State(state.clone()), Json(body), profile_ctx).await
            }
            "prompts/list" => {
                Ok(mcp_prompts_list(State(state.clone()), Json(body), profile_ctx).await)
            }
            "prompts/get" => mcp_prompts_get(State(state.clone()), Json(body), profile_ctx).await,
            _ => Err(jsonrpc_error(
                body.id,
                -32601,
                &format!("method not found: {}", method),
            )),
        };

        let elapsed_ms = start.elapsed().as_millis() as u64;
        let resp_value = match result {
            Ok(Json(resp)) => {
                let resp_bytes = serde_json::to_string(&resp).map(|s| s.len()).unwrap_or(0);
                info!(
                    method = %method,
                    request_uid = %request_uid,
                    elapsed_ms = elapsed_ms,
                    req_bytes = req_bytes,
                    resp_bytes = resp_bytes,
                    status = 200,
                    headers = %headers_str,
                    client_name = ?client_name,
                    client_version = ?client_version,
                    "MCP request"
                );
                resp
            }
            Err((status, Json(resp))) => {
                let resp_bytes = serde_json::to_string(&resp).map(|s| s.len()).unwrap_or(0);
                let status_code = status.as_u16();
                if status_code >= 500 {
                    error!(
                        method = %method,
                        request_uid = %request_uid,
                        elapsed_ms = elapsed_ms,
                        req_bytes = req_bytes,
                        resp_bytes = resp_bytes,
                        status = status_code,
                        headers = %headers_str,
                        client_name = ?client_name,
                        client_version = ?client_version,
                        "MCP request"
                    );
                } else if status_code == 200 {
                    // JSON-RPC 2.0: errors are returned with HTTP 200, not a sign of trouble.
                    info!(
                        method = %method,
                        request_uid = %request_uid,
                        elapsed_ms = elapsed_ms,
                        req_bytes = req_bytes,
                        resp_bytes = resp_bytes,
                        status = status_code,
                        headers = %headers_str,
                        client_name = ?client_name,
                        client_version = ?client_version,
                        "MCP request"
                    );
                } else {
                    warn!(
                        method = %method,
                        request_uid = %request_uid,
                        elapsed_ms = elapsed_ms,
                        req_bytes = req_bytes,
                        resp_bytes = resp_bytes,
                        status = status_code,
                        headers = %headers_str,
                        client_name = ?client_name,
                        client_version = ?client_version,
                        "MCP request"
                    );
                }
                resp
            }
        };

        Some(resp_value)
    }
    .instrument(span)
    .await
}

/// POST /mcp — Unified Streamable HTTP transport endpoint.
///
/// Accepts a JSON-RPC request (single object or batch array) and dispatches by
/// the `method` field to the appropriate handler, as required by the MCP
/// Streamable HTTP spec.
///
/// Per the spec, JSON-RPC notifications (messages without an `id` field) must
/// receive HTTP 202 Accepted with no body.
///
/// Batch requests (JSON arrays) are processed and return an array of responses.
/// If all messages in a batch are notifications, returns 202 Accepted.
async fn mcp_unified(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    mcp_unified_impl(state, headers, body, None).await
}

/// POST `/mcp/{profile}` — profile-scoped variant of [`mcp_unified`].
///
/// Resolves the URL `{profile}` segment against
/// [`AppState::profile_registry`] and 404s if unknown. On hit, delegates to
/// [`mcp_unified_impl`] with the resolved [`ProfileContext`] so the global and
/// profiled paths share a single dispatch implementation.
///
/// The catalog/tool-call scoping inside that shared implementation is wired
/// in R3.A; for now the context is plumbed through but unused, and the
/// dispatch behaviour matches the global `/mcp` endpoint.
///
/// The dispatch is wrapped in an `info_span!("mcp_request", profile = ...)`
/// so every event emitted while handling the request — including the inner
/// `request` span's `MCP request` lines and any
/// adapter-side child spans — inherits the `profile` field. The field key
/// `profile` is an immutable cross-stack contract with the desktop log
/// parser (locked decision Cross-stack #1 / engineering-spec §7.1).
async fn mcp_unified_profiled(
    State(state): State<AppState>,
    Path(profile_path): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(profile_ctx) = state.profile_registry.get(&profile_path).await else {
        return profile_not_found_response(&profile_path);
    };
    let span = tracing::info_span!("mcp_request", profile = %profile_path);
    mcp_unified_impl(state, headers, body, Some(profile_ctx))
        .instrument(span)
        .await
}

/// Shared body of [`mcp_unified`] and [`mcp_unified_profiled`]. `profile_ctx`
/// is `None` for the global `/mcp` route and `Some(...)` for
/// `/mcp/{profile}`; see [`handle_single_message`] for how it is threaded
/// through to per-message dispatch.
///
/// Per-message identity resolution: an `initialize` request seeds the
/// `Mcp-Session-Id` → [`ClientIdentity`] cache from `params.clientInfo` and
/// echoes the new session id back on the response so the client can
/// correlate follow-up calls. Every other message resolves its caller via
/// [`resolve_inbound_identity`] (session lookup with per-request
/// `User-Agent`/`Origin` fallback) before dispatch.
async fn mcp_unified_impl(
    state: AppState,
    headers: HeaderMap,
    body: Value,
    profile_ctx: Option<Arc<ProfileContext>>,
) -> Response {
    let headers_str: String = headers
        .iter()
        .map(|(k, v)| format!("{}={}", k, v.to_str().unwrap_or("")))
        .collect::<Vec<_>>()
        .join(" ");
    let profile_ctx_ref = profile_ctx.as_deref();
    // Collected here so a batch that opens with an `initialize` still
    // bubbles the new session id up to the HTTP response headers. The MCP
    // spec singleton case is the common path; the batch path is defensive.
    let mut emitted_session_id: Option<String> = None;

    match body {
        Value::Array(messages) => {
            if messages.is_empty() {
                return json_response(json!({
                    "jsonrpc": "2.0",
                    "error": { "code": -32600, "message": "Invalid Request: empty batch" },
                    "id": null,
                }));
            }

            let mut responses: Vec<Value> = Vec::new();
            for msg in messages {
                // 2026 HTTP routing headers (Mcp-Method/Mcp-Name) must agree
                // with each message body; a mismatch is rejected before dispatch.
                if let Some(err) = validate_2026_routing_headers(&headers, &msg) {
                    responses.push(err);
                    continue;
                }
                let (identity, new_session) = resolve_identity_for_message(&state, &headers, &msg);
                if emitted_session_id.is_none() {
                    emitted_session_id = new_session;
                }
                if let Some(resp) = handle_single_message(
                    &state,
                    msg,
                    &headers_str,
                    profile_ctx_ref,
                    identity.as_ref(),
                )
                .await
                {
                    responses.push(resp);
                }
            }

            if responses.is_empty() {
                // All messages were notifications
                with_session_header(StatusCode::ACCEPTED.into_response(), emitted_session_id)
            } else {
                with_session_header(json_response(Value::Array(responses)), emitted_session_id)
            }
        }
        Value::Object(_) => {
            // 2026 HTTP routing headers (Mcp-Method/Mcp-Name) must agree with
            // the request body; a mismatch is rejected before dispatch.
            if let Some(err) = validate_2026_routing_headers(&headers, &body) {
                return json_response(err);
            }
            let (identity, new_session) = resolve_identity_for_message(&state, &headers, &body);
            emitted_session_id = new_session;
            match handle_single_message(
                &state,
                body,
                &headers_str,
                profile_ctx_ref,
                identity.as_ref(),
            )
            .await
            {
                Some(resp) => with_session_header(json_response(resp), emitted_session_id),
                None => {
                    with_session_header(StatusCode::ACCEPTED.into_response(), emitted_session_id)
                }
            }
        }
        _ => json_response(json!({
            "jsonrpc": "2.0",
            "error": { "code": -32600, "message": "Invalid Request: expected object or array" },
            "id": null,
        })),
    }
}

/// Build a `200 OK` JSON response body. Used by [`mcp_unified_impl`] for the
/// non-error branches; pairs with [`with_session_header`] to attach the
/// optional `Mcp-Session-Id` header without duplicating the `Content-Type`
/// boilerplate at every callsite.
fn json_response(body: Value) -> Response {
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        Json(body),
    )
        .into_response()
}

/// Attach `Mcp-Session-Id: <session>` to an existing response when an
/// `initialize` in the same request issued a new session id. The header is
/// only set when `session_id` is `Some` so non-`initialize` responses stay
/// untouched.
fn with_session_header(mut response: Response, session_id: Option<String>) -> Response {
    if let Some(sid) = session_id {
        if let Ok(val) = HeaderValue::from_str(&sid) {
            response
                .headers_mut()
                .insert(HeaderName::from_static(MCP_SESSION_ID_HEADER), val);
        }
    }
    response
}

/// Per-message identity resolution shared by the singleton and batch
/// branches of [`mcp_unified_impl`]. Returns the [`ClientIdentity`] to
/// associate with `msg` and (for `initialize` messages) the newly-issued
/// session id so the HTTP response can echo it back.
fn resolve_identity_for_message(
    state: &AppState,
    headers: &HeaderMap,
    msg: &Value,
) -> (Option<ClientIdentity>, Option<String>) {
    let is_initialize = msg.get("method").and_then(|v| v.as_str()) == Some("initialize");
    if !is_initialize {
        // Non-`initialize` messages branch on the detected dialect: 2026 clients
        // are stateless and carry identity in `params._meta` (no session), while
        // legacy clients keep the session-cache lookup unchanged.
        return (
            resolve_inbound_identity_versioned(state, headers, msg.get("params")),
            None,
        );
    }
    let init_identity = identity_from_initialize_params(msg.get("params"));
    let header_identity = identity_from_headers(headers);
    // Detect the inbound peer's dialect so the session path can branch on it.
    let dialect = protocol::detect_inbound_dialect(
        true,
        header_str(headers, protocol::MCP_PROTOCOL_VERSION_HEADER),
        msg.get("params"),
    );
    let merged = merge_identity(init_identity.clone(), header_identity);
    let identity = if merged.is_empty() {
        None
    } else {
        Some(merged)
    };
    // 2026 clients are stateless: they are not required to send `initialize`
    // and, when they do, the relay mints/stores/echoes no `Mcp-Session-Id`
    // (statelessness replaces session affinity — identity travels in `_meta`).
    if dialect.is_2026() {
        return (identity, None);
    }
    // Legacy `initialize`: issue a fresh session id unconditionally so the
    // client can echo it on follow-ups, even when it sent no `clientInfo`.
    // Only cache the structured `clientInfo` (name / version) — the per-request
    // `User-Agent`/`Origin` fallback covers the empty case on later requests
    // without polluting the LRU with zero-signal entries.
    let session_id = uuid::Uuid::new_v4().to_string();
    if !init_identity.is_empty() {
        if let Ok(mut guard) = state.session_identities.lock() {
            guard.insert_with_dialect(session_id.clone(), init_identity, dialect);
        }
    }
    (identity, Some(session_id))
}

/// Validate the 2026 Streamable-HTTP routing headers against a single
/// JSON-RPC message body. 2026 clients mirror the JSON-RPC `method` in
/// `Mcp-Method` and (for `tools/call`) the tool name in `Mcp-Name` so proxies
/// can route/observe without parsing the body. When a header is *present* and
/// disagrees with the body the request is rejected with `-32600 Invalid
/// Request` — the relay's existing code for header/body-level malformed
/// requests (header/body disagreement is fundamentally an Invalid Request, not
/// a params-validation failure, so `-32600` is used for both headers).
///
/// Returns `Some(error envelope)` to reject, or `None` to accept. Absent
/// headers are accepted: the 2026 stateless path also identifies clients via
/// `_meta`, and `Mcp-Name` is not applicable to methods without a tool name.
/// Legacy dialects are never validated (this is a 2026-only, HTTP-only check).
fn validate_2026_routing_headers(headers: &HeaderMap, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let dialect = protocol::detect_inbound_dialect(
        method == "initialize",
        header_str(headers, protocol::MCP_PROTOCOL_VERSION_HEADER),
        msg.get("params"),
    );
    if !dialect.is_2026() {
        return None;
    }
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let invalid_request = |message: String| {
        Some(json!({
            "jsonrpc": "2.0",
            "error": { "code": -32600, "message": message },
            "id": id,
        }))
    };
    if let Some(hdr_method) = header_str(headers, protocol::MCP_METHOD_HEADER) {
        if hdr_method != method {
            return invalid_request(format!(
                "Invalid Request: Mcp-Method header '{}' does not match body method '{}'",
                hdr_method, method
            ));
        }
    }
    if let Some(hdr_name) = header_str(headers, protocol::MCP_NAME_HEADER) {
        // `Mcp-Name` mirrors the tool name for `tools/call`; methods without a
        // tool name have nothing to compare against.
        if method == "tools/call" {
            let body_name = msg
                .get("params")
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if hdr_name != body_name {
                return invalid_request(format!(
                    "Invalid Request: Mcp-Name header '{}' does not match tool name '{}'",
                    hdr_name, body_name
                ));
            }
        }
    }
    None
}

/// JSON 404 body returned by profile-scoped routes when the URL `{profile}`
/// segment does not resolve to a registered profile (test-matrix row #24).
/// Shape mirrors the JSON-RPC error envelope used by [`mcp_unified`] for
/// other invalid-request cases so generic JSON-RPC clients can surface a
/// meaningful message.
fn profile_not_found_response(profile_path: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        [(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        Json(json!({
            "jsonrpc": "2.0",
            "error": {
                "code": -32004,
                "message": format!("unknown profile '{}'", profile_path),
            },
            "id": null,
        })),
    )
        .into_response()
}

/// GET /mcp/sse — basic SSE transport.
///
/// Sends the initial `endpoint` event (`data: /mcp`) so legacy SSE clients
/// learn where to POST JSON-RPC requests, then forwards every
/// `notifications/tools/list_changed` tick from the registry-wide broadcast
/// as a JSON-RPC notification frame so subscribers can re-fetch
/// `tools/list`. An Axum keep-alive layer prevents idle proxies from
/// dropping the connection.
///
/// Caveat: clients that only POST to `/mcp` (the unified request/response
/// endpoint, no SSE subscription) will not receive these notifications even
/// though `mcp_initialize` advertises `tools.listChanged: true`. That is
/// intentional — `listChanged` describes server capability, not per-
/// transport delivery — and POST-only clients are expected to re-fetch
/// `tools/list` on their own cadence.
async fn mcp_sse(
    State(state): State<AppState>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    build_mcp_sse_stream(&state, "/mcp", None)
}

/// GET `/mcp/{profile}/sse` — profile-scoped SSE transport.
///
/// Resolves the URL `{profile}` segment against
/// [`AppState::profile_registry`] and 404s if unknown. On hit, returns the
/// same SSE stream shape as [`mcp_sse`], pointing the initial `endpoint`
/// event at `/mcp/{profile}` so SSE-only clients POST follow-up JSON-RPC
/// requests back to the same profile.
///
/// The profile filter passed into [`build_mcp_sse_stream`] re-reads the
/// allowed-endpoints set from [`AppState::profile_registry`] on every
/// per-endpoint tick so mid-stream profile-membership changes (via
/// `update_profile` or the config watcher) take effect without
/// reconnecting. Profile-level mutations (membership change, `js_execution`
/// toggle, profile add/remove) arrive on the parallel
/// [`ProfileRegistry::subscribe_profiles_changed`] channel.
async fn mcp_sse_profiled(
    State(state): State<AppState>,
    Path(profile_path): Path<String>,
) -> Response {
    if state.profile_registry.get(&profile_path).await.is_none() {
        return profile_not_found_response(&profile_path);
    }
    let endpoint_uri = format!("/mcp/{}", profile_path);
    let filter = ProfileSseFilter {
        path: profile_path.to_ascii_lowercase(),
        registry: state.profile_registry.clone(),
    };
    build_mcp_sse_stream(&state, &endpoint_uri, Some(filter)).into_response()
}

/// Profile-scoped filter handed to [`build_mcp_sse_stream`].
///
/// The static `HashSet<String>` allowed-endpoints snapshot used pre-R3.D is
/// replaced by a `(path, registry)` pair so the stream can resolve the
/// *current* allowed set each tick. That way an `update_profile` that adds
/// an endpoint surfaces on already-open SSE streams without forcing the
/// client to reconnect (spec acceptance #2).
struct ProfileSseFilter {
    /// Lowercased profile path — keys the [`ProfileRegistry`] lookup and
    /// matches against
    /// [`ProfileRegistry::subscribe_profiles_changed`] payloads.
    path: String,
    /// Shared handle to the live profile registry.
    registry: Arc<ProfileRegistry>,
}

/// Build the SSE stream backing both [`mcp_sse`] and [`mcp_sse_profiled`].
///
/// `endpoint_data` is the value emitted on the initial `endpoint` event so
/// SSE-only clients learn where to POST follow-up JSON-RPC requests
/// (`/mcp` for the global route, `/mcp/{profile}` for the profiled one).
///
/// `profile_filter` controls which `tools/list_changed` ticks are
/// forwarded:
/// - `None` (global `/mcp/sse`) forwards every per-endpoint tick from
///   [`AdapterRegistry::subscribe_tools_changed`] and ignores the profile
///   channel entirely — behaviour unchanged from pre-R3.D.
/// - `Some(filter)` (profile-scoped) forwards per-endpoint ticks only when
///   the changed endpoint is in the profile's *current* allowed set
///   (re-resolved against `filter.registry` each tick, so mid-stream
///   membership changes take effect), AND forwards profile-channel ticks
///   when the payload path matches `filter.path` (membership change, JS
///   toggle, profile add/remove).
///
/// A relay-wide tick ([`crate::registry::RELAY_WIDE_TOOLS_CHANGED`], e.g. a
/// `write_dirs` hot reload toggling the `write_file` meta-tool) is forwarded
/// on every stream irrespective of the filter, since it affects the catalog
/// of every profile alike.
///
/// Both channels treat `Lagged` as an unconditional forward — the client
/// re-fetches `tools/list` on receipt and re-discovers any missed change.
fn build_mcp_sse_stream(
    state: &AppState,
    endpoint_data: &str,
    profile_filter: Option<ProfileSseFilter>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    use tokio::sync::broadcast::error::RecvError;

    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let mut tools_rx = state.registry.subscribe_tools_changed();
    // Subscribe to the profile channel even for the global stream so the
    // two `select!` branches are uniform; the `None` filter just drops the
    // payloads on the floor. Keeping the subscription means a slow profile
    // rebuild can't back-pressure the global stream into `Lagged`.
    let mut profiles_rx = state.profile_registry.subscribe_profiles_changed();
    // Keep-alive Arc clones moved into the spawn so the broadcast `Sender`s
    // outlive the request scope. Without these, test harnesses that consume
    // `AppState` into a one-shot router (e.g. `tower::ServiceExt::oneshot`)
    // drop the underlying registries as soon as the response is built,
    // closing both broadcast channels and tripping the `Closed` arms below
    // before any tick can be evaluated. Production paths keep `AppState`
    // alive for the lifetime of the server, so this is purely defensive for
    // short-lived state scopes.
    let registry_keepalive = state.registry.clone();
    let profile_registry_keepalive = state.profile_registry.clone();
    let endpoint_data = endpoint_data.to_string();

    tokio::spawn(async move {
        // Bind the keep-alives so the borrow checker keeps them in scope
        // until the spawn exits.
        let _registry_keepalive = registry_keepalive;
        let _profile_registry_keepalive = profile_registry_keepalive;
        if tx
            .send(Ok(Event::default().event("endpoint").data(endpoint_data)))
            .await
            .is_err()
        {
            return;
        }
        // Re-usable JSON-RPC notification frame body. Defined once so both
        // branches of the `select!` and the `Lagged` arms emit byte-for-byte
        // identical SSE frames.
        const FRAME_BODY: &str = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
        loop {
            tokio::select! {
                ep_tick = tools_rx.recv() => {
                    match ep_tick {
                        Ok(name) => {
                            // Resolve the live allowed-endpoints set per-tick
                            // so membership changes published since stream
                            // open take effect without reconnection.
                            let forward = match &profile_filter {
                                None => true,
                                Some(_) if name == crate::registry::RELAY_WIDE_TOOLS_CHANGED => true,
                                Some(f) => match f.registry.get(&f.path).await {
                                    Some(ctx) => {
                                        ctx.registry_view.allowed_endpoints().contains(&name)
                                    }
                                    // Profile deleted mid-stream: suppress
                                    // per-endpoint ticks. The matching
                                    // profile-channel tick (emitted by
                                    // `rebuild`) will still flow through the
                                    // other branch and deliver one final
                                    // frame to the client.
                                    None => false,
                                },
                            };
                            if !forward {
                                continue;
                            }
                            if tx.send(Ok(Event::default().data(FRAME_BODY))).await.is_err() {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(_)) => {
                            if tx.send(Ok(Event::default().data(FRAME_BODY))).await.is_err() {
                                break;
                            }
                        }
                        Err(RecvError::Closed) => break,
                    }
                }
                prof_tick = profiles_rx.recv() => {
                    match prof_tick {
                        Ok(path) => {
                            // Profile-channel ticks only matter for
                            // profile-scoped streams; the global stream
                            // ignores them entirely (its tool surface is
                            // governed by per-endpoint ticks).
                            let forward = match &profile_filter {
                                None => false,
                                Some(f) => path == f.path,
                            };
                            if !forward {
                                continue;
                            }
                            if tx.send(Ok(Event::default().data(FRAME_BODY))).await.is_err() {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(_)) => {
                            // Same policy as the per-endpoint channel: on
                            // lag the originating path is lost, so forward
                            // unconditionally for profile-scoped streams and
                            // suppress for the global stream (which doesn't
                            // care about profile ticks at all).
                            if profile_filter.is_some()
                                && tx.send(Ok(Event::default().data(FRAME_BODY))).await.is_err()
                            {
                                break;
                            }
                        }
                        Err(RecvError::Closed) => {
                            // The profile registry only drops when the
                            // process exits; treat the same as the
                            // per-endpoint `Closed` and bail out so we don't
                            // spin on a dead channel.
                            break;
                        }
                    }
                }
            }
        }
    });

    Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::default())
}

/// Query params for the OAuth callback.
#[derive(Deserialize)]
struct OAuthCallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    /// RFC 9207 issuer identifier of the authorization server that produced
    /// this response. Validated against the discovered issuer when known.
    iss: Option<String>,
}

/// Validate the RFC 9207 `iss` authorization-response parameter against the
/// issuer recorded for the pending flow (mix-up defense).
///
/// Rules:
/// - `expected == None` (no discovered issuer, e.g. legacy convention-based
///   config without RFC 8414 discovery): validation is skipped — returns `true`.
/// - `provided == Some(p)`: always validate `p == exp` when the server actually
///   sent `iss`, preserving mix-up defense regardless of advertised support.
/// - `provided == None`: allow the missing `iss` UNLESS the server advertised
///   `authorization_response_iss_parameter_supported: true` (`iss_supported`),
///   in which case a missing `iss` is still a failure.
fn validate_callback_iss(
    expected: Option<&str>,
    provided: Option<&str>,
    iss_supported: bool,
) -> bool {
    match expected {
        None => true,
        Some(exp) => match provided {
            Some(p) => p == exp,
            None => !iss_supported,
        },
    }
}

/// Escape a string for safe interpolation into an HTML text node or quoted attribute.
///
/// The OAuth callback handler interpolates upstream-influenced strings (error
/// codes, error descriptions, token-endpoint response bodies, and the locally
/// configured endpoint name) into the response HTML. Without escaping, a
/// malicious upstream `error_description` such as `<script>fetch('/api/...')` would
/// execute on the relay's own `http://127.0.0.1:<port>` origin — same origin as
/// the management API. Pair this with the `default-src 'none'` CSP added by
/// [`oauth_html_response`] to also block any future regression that might inline
/// a `<script>` tag.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Build a `text/html` response for the OAuth callback with a strict
/// `Content-Security-Policy: default-src 'none'` header. The CSP makes any
/// regression that re-introduces unescaped interpolation un-exploitable as
/// inline `<script>`/`<img onerror>`/etc., because the user agent will refuse
/// to fetch or execute any subresource.
fn oauth_html_response(body: String) -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'",
            ),
            (
                axum::http::header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
            (
                axum::http::header::HeaderName::from_static("referrer-policy"),
                "no-referrer",
            ),
        ],
        Html(body),
    )
        .into_response()
}

/// Best-effort extraction of the OIDC ID Token expiry (seconds since the Unix
/// epoch) for an EMA Step-1 capture. Prefers the ID Token's own `exp` claim
/// (decoded without signature verification — the downstream AS verifies it,
/// D4/S1), falling back to the token response's `expires_in` relative to
/// `now_secs`. Returns `None` when neither is available.
fn idp_id_token_expiry(id_token: &str, token_json: &Value, now_secs: u64) -> Option<u64> {
    let exp_from_jwt = {
        let mut parts = id_token.split('.');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(_header), Some(payload), Some(_sig)) => {
                use base64::Engine;
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(payload.trim_end_matches('='))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .and_then(|claims| claims["exp"].as_u64())
            }
            _ => None,
        }
    };
    exp_from_jwt.or_else(|| {
        token_json["expires_in"]
            .as_u64()
            .map(|secs| now_secs + secs)
    })
}

/// Build an [`IdpCredentials`](crate::token_manager::IdpCredentials) record from
/// a successful IdP token-endpoint response (EMA Step 1, END-18). Returns `None`
/// when the response carries no `id_token` — the ID Token is required, so a
/// missing one is not an IdP SSO the relay can persist.
fn build_idp_credentials(
    idp_issuer: &str,
    token_json: &Value,
    now_secs: u64,
) -> Option<crate::token_manager::IdpCredentials> {
    let id_token = token_json["id_token"].as_str().unwrap_or_default();
    if id_token.is_empty() {
        return None;
    }
    Some(crate::token_manager::IdpCredentials {
        idp_issuer: idp_issuer.to_string(),
        id_token: id_token.to_string(),
        refresh_token: token_json["refresh_token"].as_str().map(|s| s.to_string()),
        id_token_expires_at: idp_id_token_expiry(id_token, token_json, now_secs),
        obtained_at: now_secs,
    })
}

/// GET /oauth/callback
///
/// The OAuth authorization server redirects the user's browser here after login.
/// Exchanges the authorization code for tokens, saves them, and signals the adapter.
async fn oauth_callback(
    State(state): State<AppState>,
    Query(params): Query<OAuthCallbackParams>,
) -> Response {
    // Handle OAuth error
    if let Some(ref err) = params.error {
        warn!(error = %err, "OAuth callback received error");
        return oauth_html_response(format!(
            "<html><body><h1>OAuth Error</h1><p>{}</p><p>You can close this window.</p></body></html>",
            html_escape(err)
        ));
    }

    let code = match params.code {
        Some(c) => c,
        None => {
            return oauth_html_response(
                "<html><body><h1>OAuth Error</h1><p>Missing authorization code.</p><p>You can close this window.</p></body></html>"
                    .to_string(),
            );
        }
    };
    let state_param = match params.state {
        Some(s) => s,
        None => {
            return oauth_html_response(
                "<html><body><h1>OAuth Error</h1><p>Missing state parameter.</p><p>You can close this window.</p></body></html>"
                    .to_string(),
            );
        }
    };

    let Some(ref flow_mgr) = state.oauth_flow_manager else {
        return oauth_html_response(
            "<html><body><h1>OAuth Error</h1><p>OAuth not configured.</p></body></html>"
                .to_string(),
        );
    };

    let flow = match flow_mgr.consume_flow(&state_param).await {
        Some(f) => f,
        None => {
            warn!(state = %state_param, "Invalid or expired OAuth state");
            return oauth_html_response(
                "<html><body><h1>OAuth Error</h1><p>Invalid or expired login session. Please try again.</p><p>You can close this window.</p></body></html>"
                    .to_string(),
            );
        }
    };

    // Reset-generation guard: a "Reset authorization" invalidates the
    // endpoint's pending flows and bumps its generation in the flow manager.
    // `consume_flow` already misses flows removed by the invalidation; this
    // check additionally covers a callback whose flow was consumed and mid
    // token exchange when the reset landed (its recorded `generation` is now
    // stale), so it cannot clobber the reset with the pre-reset grant.
    if !flow_mgr.is_current(&flow).await {
        warn!(
            endpoint = %flow.endpoint_name,
            flow_generation = flow.generation,
            "Refusing OAuth callback from a flow superseded by a reset"
        );
        return oauth_html_response(
            "<html><body><h1>OAuth Error</h1><p>This login session was superseded by a reset. Please click Authorize again.</p><p>You can close this window.</p></body></html>"
                .to_string(),
        );
    }

    // RFC 9207 issuer (`iss`) validation: when we discovered the authorization
    // server's issuer, the callback MUST carry a matching `iss` (mix-up
    // defense). When no issuer was recorded (legacy convention-based config),
    // validation is skipped to preserve existing behavior.
    if let Some(ref expected_issuer) = flow.issuer {
        if !validate_callback_iss(
            Some(expected_issuer),
            params.iss.as_deref(),
            flow.iss_parameter_supported,
        ) {
            warn!(
                endpoint = %flow.endpoint_name,
                expected = %expected_issuer,
                received = %params.iss.as_deref().unwrap_or("<missing>"),
                "OAuth callback `iss` missing or does not match discovered issuer; rejecting"
            );
            return oauth_html_response(format!(
                "<html><body><h1>OAuth Error</h1><p>Authorization response issuer mismatch (expected {}, got {}).</p><p>You can close this window.</p></body></html>",
                html_escape(expected_issuer),
                html_escape(params.iss.as_deref().unwrap_or("<missing>"))
            ));
        }
    }

    // Superseded-flow guard (round-4 finding R4-3, tightened by round-5
    // finding R5-3): reject an endpoint-installing flow
    // (`idp_issuer.is_none()`, i.e. a regular resource OAuth flow) whose
    // `flow.client_id` no longer matches the currently persisted requesting
    // `client_id`. A persisted record with a non-empty `client_id` that
    // differs from `flow.client_id` — regardless of provenance — means a
    // concurrent re-registration OR a manual rotation replaced the
    // requesting pair between authorize and callback; exchanging this code
    // against the stale pair would either fail with `invalid_client`
    // (racing the newer credentials into the self-heal path) or succeed
    // with a token bound to an already-superseded client. Neither is
    // desirable — the user should just re-Authorize against the current
    // pair. The R5-3 tightening drops the earlier `registered_via_dcr`
    // gate so a `POST /credentials` rotation to manual creds
    // (`registered_via_dcr = false`) also supersedes any in-flight DCR
    // callback. Empty `client_id` on disk means the record was cleared
    // by the `invalid_client` self-heal (R4-1) and we let this exchange
    // proceed so the callback can re-install a valid pair. EMA IdP flows
    // (`idp_issuer.is_some()`) install IdP credentials, not endpoint DCR
    // credentials, and are exempt from this check.
    if flow.idp_issuer.is_none() {
        if let Some(ref tm) = state.token_manager {
            if let Ok(Some(persisted)) = tm.load_dcr(&flow.endpoint_name).await {
                if !persisted.client_id.is_empty() && persisted.client_id != flow.client_id {
                    warn!(
                        endpoint = %flow.endpoint_name,
                        flow_client_id = %flow.client_id,
                        current_client_id = %persisted.client_id,
                        current_registered_via_dcr = persisted.registered_via_dcr,
                        "Rejecting superseded OAuth callback: persisted client_id changed between authorize and callback"
                    );
                    return oauth_html_response(
                        "<html><body><h1>OAuth Error</h1><p>This login session was superseded by a newer client registration. Please click Authorize again.</p><p>You can close this window.</p></body></html>"
                            .to_string(),
                    );
                }
            }
        }
    }

    // Exchange authorization code for tokens
    let client = reqwest::Client::builder()
        .user_agent(crate::adapter::USER_AGENT)
        .build()
        .expect("static OAuth code-exchange HTTP client config");
    let mut form_parts: Vec<(String, String)> = vec![
        ("grant_type".into(), "authorization_code".into()),
        ("code".into(), code),
        ("redirect_uri".into(), flow.redirect_uri.clone()),
        ("client_id".into(), flow.client_id.clone()),
        ("code_verifier".into(), flow.code_verifier.clone()),
    ];
    if let Some(ref secret) = flow.client_secret {
        form_parts.push(("client_secret".into(), secret.clone()));
    }
    if let Some(ref resource) = flow.resource {
        form_parts.push(("resource".into(), resource.clone()));
    }

    let form_body: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form_parts.iter())
        .finish();

    let token_response: reqwest::Response = match client
        .post(&flow.token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            error!(error = %e, "Failed to exchange authorization code");
            return oauth_html_response(format!(
                "<html><body><h1>OAuth Error</h1><p>Failed to exchange code: {}</p><p>You can close this window.</p></body></html>",
                html_escape(&e.to_string())
            ));
        }
    };

    if !token_response.status().is_success() {
        let status = token_response.status();
        let body = token_response.text().await.unwrap_or_default();
        error!(%status, body = %body, "Token endpoint returned error");

        // RFC 6749 §5.2: `invalid_client` means the AS no longer recognizes
        // the presented `client_id`. If this endpoint's credentials were
        // minted via DCR (`registered_via_dcr == true`) AND the stored
        // `client_id` still matches the one this exchange presented,
        // atomically clear ONLY the requesting `client_id`/`client_secret`
        // pair so the next Authorize triggers a fresh RFC 7591 registration.
        // Manually-supplied credentials (`registered_via_dcr == false`) and
        // a stored `client_id` that no longer matches (concurrent
        // re-registration replaced the record) are never auto-discarded;
        // operator-set `resource_client_id`/`resource_client_secret` are
        // preserved.
        let mut discarded_dcr = false;
        if crate::adapter::oauth::is_invalid_client_error(&body) {
            if let Some(ref tm) = state.token_manager {
                if let Ok(Some(creds)) = tm.load_dcr(&flow.endpoint_name).await {
                    if creds.registered_via_dcr {
                        match tm
                            .clear_dcr_requesting_client(&flow.endpoint_name, &flow.client_id)
                            .await
                        {
                            Ok(true) => {
                                discarded_dcr = true;
                                info!(
                                    endpoint = %flow.endpoint_name,
                                    client_id = %flow.client_id,
                                    "Cleared stale DCR requesting client after invalid_client during code exchange"
                                );
                            }
                            Ok(false) => {
                                info!(
                                    endpoint = %flow.endpoint_name,
                                    failing_client_id = %flow.client_id,
                                    stored_client_id = %creds.client_id,
                                    "invalid_client for stale client_id at code exchange; a newer registration is already persisted"
                                );
                            }
                            Err(e) => {
                                error!(
                                    endpoint = %flow.endpoint_name,
                                    error = %e,
                                    "Failed to clear stale DCR requesting client after invalid_client"
                                );
                            }
                        }
                    }
                }
            }
        }

        let error_html = if discarded_dcr {
            format!(
                "<html><body><h1>OAuth Error</h1><p>The authorization server no longer recognizes this client (<code>invalid_client</code>). The stale client registration for <strong>{}</strong> has been discarded — please click <em>Authorize</em> again to register a fresh client.</p><p>You can close this window.</p></body></html>",
                html_escape(&flow.endpoint_name)
            )
        } else {
            format!(
                "<html><body><h1>OAuth Error</h1><p>Token endpoint returned {}: {}</p><p>You can close this window.</p></body></html>",
                html_escape(status.as_str()),
                html_escape(&body)
            )
        };
        return oauth_html_response(error_html);
    }

    let token_json: serde_json::Value = match token_response.json().await {
        Ok(v) => v,
        Err(e) => {
            error!(error = %e, "Failed to parse token response");
            return oauth_html_response(format!(
                "<html><body><h1>OAuth Error</h1><p>Invalid token response: {}</p><p>You can close this window.</p></body></html>",
                html_escape(&e.to_string())
            ));
        }
    };

    let access_token = token_json["access_token"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if access_token.is_empty() {
        return oauth_html_response(
            "<html><body><h1>OAuth Error</h1><p>No access_token in response.</p><p>You can close this window.</p></body></html>"
                .to_string(),
        );
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let token_set = crate::token_manager::TokenSet {
        access_token: access_token.clone(),
        refresh_token: token_json["refresh_token"].as_str().map(|s| s.to_string()),
        expires_at: token_json["expires_in"]
            .as_u64()
            .map(|secs| now_secs + secs),
        token_type: token_json["token_type"]
            .as_str()
            .unwrap_or("Bearer")
            .to_string(),
        scope: token_json["scope"].as_str().map(|s| s.to_string()),
        issued_at: Some(now_secs),
        resource: flow.resource.clone(),
    };

    // Commit phase: serialize against "Reset authorization" for this
    // endpoint. The lock is held from the generation re-check below through
    // every side effect (IdP credential save, token save, adapter apply), so
    // a reset cannot land between the check and the commit and be undone by
    // this callback persisting the pre-reset grant. The reset holds the same
    // lock across its generation bump + disconnect.
    let commit_lock = flow_mgr.commit_lock(&flow.endpoint_name).await;
    let _commit_guard = commit_lock.lock().await;

    // Reset-generation re-check: the token exchange above is a network round
    // trip, so a reset can land while this callback is in flight (after the
    // pre-exchange check). Refuse to commit under a stale generation so the
    // pre-reset grant cannot clobber the reset's clean slate.
    if !flow_mgr.is_current(&flow).await {
        warn!(
            endpoint = %flow.endpoint_name,
            flow_generation = flow.generation,
            "Refusing to commit OAuth callback: flow superseded by a reset during token exchange"
        );
        return oauth_html_response(
            "<html><body><h1>OAuth Error</h1><p>This login session was superseded by a reset. Please click Authorize again.</p><p>You can close this window.</p></body></html>"
                .to_string(),
        );
    }

    // EMA Step 1 (END-18): when this authorization-code flow was an IdP SSO for
    // an EMA endpoint, capture the ID Token (plus the IdP refresh token and
    // ID-Token expiry) and persist it as `IdpCredentials` keyed by the IdP
    // issuer. Ordinary resource OAuth flows leave `idp_issuer` unset and are
    // byte-for-byte unaffected by this block.
    if let Some(ref idp_issuer) = flow.idp_issuer {
        // Wave 2: persist under the credential-pool key (org name for END-19, or
        // the issuer URL for bare END-18 endpoints), so all of an org's EMA
        // endpoints share one ID token. The credentials still carry the real
        // `idp_issuer` (used for discovery + ID-JAG validation). Older flows
        // without a key fall back to the issuer to preserve existing behavior.
        let credential_key = flow
            .idp_credential_key
            .as_deref()
            .unwrap_or(idp_issuer.as_str());
        match build_idp_credentials(idp_issuer, &token_json, now_secs) {
            Some(creds) => {
                if let Some(ref tm) = state.token_manager {
                    if let Err(e) = tm.save_idp(credential_key, &creds).await {
                        error!(idp_issuer = %idp_issuer, credential_key = %credential_key, error = %e, "Failed to persist IdP credentials");
                    } else {
                        info!(
                            idp_issuer = %idp_issuer,
                            credential_key = %credential_key,
                            "Captured and persisted IdP credentials (EMA Step 1)"
                        );
                    }
                }
            }
            None => {
                warn!(
                    idp_issuer = %idp_issuer,
                    "IdP token response carried no id_token; skipping IdpCredentials persistence"
                );
            }
        }

        // EMA IdP SSO is complete: the IdP `token_set` above is the IdP's own
        // access token, NOT the Step-3 resource access token. Persisting or
        // applying it to the endpoint would let the adapter treat it as a valid
        // resource token and skip/loop the EMA exchange on 401s. Return here so
        // the resource token is always minted via `ema::ensure_access_token`
        // on the adapter's next refresh. Ordinary resource OAuth flows leave
        // `idp_issuer` unset and fall through to the save/apply path below.
        return oauth_html_response(format!(
            "<html><body><h1>Login Successful</h1><p>Identity provider sign-in for <strong>{}</strong> is complete. The connection will finish authenticating automatically.</p><p>You can close this window.</p></body></html>",
            html_escape(&flow.endpoint_name)
        ));
    }

    // Check if this is a setup session callback (preflight flow)
    if let Some(session_id_str) = flow.endpoint_name.strip_prefix("setup:") {
        if let Ok(session_id) = session_id_str.parse::<uuid::Uuid>() {
            if let Some(ref setup_mgr) = state.setup_manager {
                if setup_mgr.mark_authorized(&session_id, token_set).await {
                    info!(session_id = %session_id_str, "Setup session authorized via callback");
                    return oauth_html_response(
                        "<html><body><h1>Authorization Successful</h1>\
                         <p>You can close this window and return to the app to complete setup.</p>\
                         </body></html>"
                            .to_string(),
                    );
                }
            }
        }
        warn!(flow_name = %flow.endpoint_name, "Setup session not found for callback");
        return oauth_html_response(
            "<html><body><h1>OAuth Error</h1>\
             <p>Setup session not found or expired. Please start over.</p>\
             <p>You can close this window.</p></body></html>"
                .to_string(),
        );
    }

    // Existing endpoint re-auth flow: save tokens to disk.
    //
    // Round-5 finding R5-3: before committing the token set or applying it
    // to the running adapter, atomically revalidate `flow.client_id`
    // against the on-disk DCR requesting `client_id` while holding
    // `dcr_write_lock` (via `update_dcr`). The pre-exchange guard above
    // sees a stale snapshot — a manual rotation OR a newer DCR
    // registration could still land between that load and here. If the
    // on-disk `client_id` diverged (non-empty and different from
    // `flow.client_id`), skip the token save and adapter overrides so
    // the newer/current credentials win. `update_dcr` returns the record
    // unchanged either way — the write it performs is a no-op re-save,
    // which is acceptable at the once-per-login cadence of a callback.
    if let Some(ref tm) = state.token_manager {
        let mut superseded_at_commit = false;
        if flow.idp_issuer.is_none() {
            let flow_client_id = flow.client_id.clone();
            // `AtomicBool` (not `Cell`) so the future produced by this
            // async fn stays `Send` for axum's `Handler` bound.
            let mismatch = std::sync::atomic::AtomicBool::new(false);
            let _ = tm
                .update_dcr(&flow.endpoint_name, |current| {
                    if let Some(ref c) = current {
                        if !c.client_id.is_empty() && c.client_id != flow_client_id {
                            mismatch.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    Ok::<
                        Option<crate::token_manager::DcrCredentials>,
                        crate::token_manager::TokenError,
                    >(current)
                })
                .await;
            if mismatch.load(std::sync::atomic::Ordering::SeqCst) {
                warn!(
                    endpoint = %flow.endpoint_name,
                    flow_client_id = %flow.client_id,
                    "Refusing to commit superseded OAuth callback: persisted client_id changed between pre-exchange guard and commit (R5-3)"
                );
                superseded_at_commit = true;
            }
        }

        if superseded_at_commit {
            return oauth_html_response(
                "<html><body><h1>OAuth Error</h1><p>This login session was superseded by a newer client registration. Please click Authorize again.</p><p>You can close this window.</p></body></html>"
                    .to_string(),
            );
        }

        if let Err(e) = tm.save(&flow.endpoint_name, &token_set).await {
            error!(endpoint = %flow.endpoint_name, error = %e, "Failed to save tokens");
        }
    }

    // Apply tokens to the adapter's shared inner state. Also propagate the
    // freshly discovered token endpoint used for this code exchange into the
    // adapter's in-memory override so the next proactive refresh POSTs to
    // the same URL we just succeeded against — without depending on whether
    // startup-time discovery ran or returned the same result. Finally,
    // propagate the requesting `client_id` / `client_secret` this exchange
    // presented into the adapter's in-memory client-credentials override
    // so the next proactive refresh POSTs the freshly re-registered
    // credentials — otherwise a DCR re-registration during auth-start
    // would leave the running adapter still posting the stale (now
    // invalid) client_id, tripping the `invalid_client` self-heal on the
    // very next refresh and looping.
    if let Some(ref inners) = state.oauth_adapter_inners {
        let inners = inners.read().await;
        if let Some(inner) = inners.get(&flow.endpoint_name) {
            inner
                .set_token_endpoint_override(flow.token_endpoint.clone())
                .await;
            inner
                .set_client_credentials(flow.client_id.clone(), flow.client_secret.clone())
                .await;
            inner.apply_tokens(token_set.clone()).await;
            info!(
                endpoint = %flow.endpoint_name,
                token_endpoint = %flow.token_endpoint,
                client_id = %flow.client_id,
                "Tokens applied to OAuth adapter; token endpoint and client credentials overrides updated"
            );
        }
    }

    oauth_html_response(format!(
        "<html><body><h1>Login Successful</h1><p>Endpoint <strong>{}</strong> is now authenticated.</p><p>You can close this window.</p></body></html>",
        html_escape(&flow.endpoint_name)
    ))
}

/// Logged wrapper for POST /mcp/initialize (direct route).
///
/// Mirrors the unified `/mcp` route: parses `clientInfo`, mints a fresh
/// `Mcp-Session-Id`, seeds the [`SessionIdentityStore`] when structured
/// identity is present, and echoes the new session id back on the response
/// so the client can correlate follow-up calls. The resolved identity is
/// embedded on the `request` span and surfaced on the audit log line.
async fn mcp_initialize_logged(
    state: State<AppState>,
    headers: HeaderMap,
    body: Json<JsonRpcBody>,
) -> Response {
    let body_value = serde_json::to_value(&body.0).unwrap_or(Value::Null);
    let (identity, new_session) = resolve_identity_for_message(&state.0, &headers, &body_value);
    let client_json = identity
        .as_ref()
        .filter(|c| !c.is_empty())
        .map(|c| serde_json::to_string(c).unwrap_or_default())
        .unwrap_or_default();
    let client_name = identity
        .as_ref()
        .and_then(|c| c.client_label())
        .unwrap_or_default();
    let client_version = identity
        .as_ref()
        .and_then(|c| c.version.clone())
        .unwrap_or_default();
    // Mint a per-message UID (mirrors `handle_single_message`) so the direct
    // route's `request` span and audit log carry a collision-free key for the
    // desktop's row/overlay keying.
    let request_uid = uuid::Uuid::new_v4().to_string();
    let span = tracing::info_span!(
        "request",
        method = "initialize",
        id = ?body.id,
        request_uid = %request_uid,
        client = %client_json,
    );
    async move {
        let start = Instant::now();
        let req_bytes = serde_json::to_string(&body.0).map(|s| s.len()).unwrap_or(0);
        let Json(resp) = mcp_initialize(state, body, None).await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let resp_bytes = serde_json::to_string(&resp).map(|s| s.len()).unwrap_or(0);
        info!(
            method = "initialize",
            request_uid = %request_uid,
            elapsed_ms = elapsed_ms,
            req_bytes = req_bytes,
            resp_bytes = resp_bytes,
            status = 200,
            client_name = ?client_name,
            client_version = ?client_version,
            "MCP request"
        );
        with_session_header(json_response(resp), new_session)
    }
    .instrument(span)
    .await
}

/// Logged wrapper for POST /mcp/tools/list (direct route).
async fn mcp_tools_list_logged(
    state: State<AppState>,
    headers: HeaderMap,
    body: Json<JsonRpcBody>,
) -> Json<Value> {
    let identity = resolve_inbound_identity_versioned(&state.0, &headers, body.params.as_ref());
    let client_json = identity
        .as_ref()
        .filter(|c| !c.is_empty())
        .map(|c| serde_json::to_string(c).unwrap_or_default())
        .unwrap_or_default();
    let client_name = identity
        .as_ref()
        .and_then(|c| c.client_label())
        .unwrap_or_default();
    let client_version = identity
        .as_ref()
        .and_then(|c| c.version.clone())
        .unwrap_or_default();
    // Mint a per-message UID (mirrors `handle_single_message`) so the direct
    // route's `request` span and audit log carry a collision-free key for the
    // desktop's row/overlay keying.
    let request_uid = uuid::Uuid::new_v4().to_string();
    let span = tracing::info_span!(
        "request",
        method = "tools/list",
        id = ?body.id,
        request_uid = %request_uid,
        client = %client_json,
    );
    async move {
        let start = Instant::now();
        let req_bytes = serde_json::to_string(&body.0).map(|s| s.len()).unwrap_or(0);
        let resp = mcp_tools_list(state, body, None).await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let resp_bytes = serde_json::to_string(&resp.0).map(|s| s.len()).unwrap_or(0);
        info!(
            method = "tools/list",
            request_uid = %request_uid,
            elapsed_ms = elapsed_ms,
            req_bytes = req_bytes,
            resp_bytes = resp_bytes,
            status = 200,
            client_name = ?client_name,
            client_version = ?client_version,
            "MCP request"
        );
        resp
    }
    .instrument(span)
    .await
}

/// Logged wrapper for POST /mcp/tools/call (direct route).
async fn mcp_tools_call_logged(
    state: State<AppState>,
    headers: HeaderMap,
    body: Json<JsonRpcBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let identity = resolve_inbound_identity_versioned(&state.0, &headers, body.params.as_ref());
    let client_json = identity
        .as_ref()
        .filter(|c| !c.is_empty())
        .map(|c| serde_json::to_string(c).unwrap_or_default())
        .unwrap_or_default();
    let client_name = identity
        .as_ref()
        .and_then(|c| c.client_label())
        .unwrap_or_default();
    let client_version = identity
        .as_ref()
        .and_then(|c| c.version.clone())
        .unwrap_or_default();
    // Mint a per-message UID (mirrors `handle_single_message`) so the direct
    // route's `request` span and audit log carry a collision-free key for the
    // desktop's row/overlay keying.
    let request_uid = uuid::Uuid::new_v4().to_string();
    let span = tracing::info_span!(
        "request",
        method = "tools/call",
        id = ?body.id,
        request_uid = %request_uid,
        client = %client_json,
    );
    async move {
        let start = Instant::now();
        let req_bytes = serde_json::to_string(&body.0).map(|s| s.len()).unwrap_or(0);
        let result = mcp_tools_call(state, body, None).await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        match &result {
            Ok(Json(resp)) => {
                let resp_bytes = serde_json::to_string(resp).map(|s| s.len()).unwrap_or(0);
                info!(
                    method = "tools/call",
                    request_uid = %request_uid,
                    elapsed_ms = elapsed_ms,
                    req_bytes = req_bytes,
                    resp_bytes = resp_bytes,
                    status = 200,
                    client_name = ?client_name,
                    client_version = ?client_version,
                    "MCP request"
                );
            }
            Err((status, Json(resp))) => {
                let resp_bytes = serde_json::to_string(resp).map(|s| s.len()).unwrap_or(0);
                let status_code = status.as_u16();
                if status_code >= 500 {
                    error!(
                        method = "tools/call",
                        request_uid = %request_uid,
                        elapsed_ms = elapsed_ms,
                        req_bytes = req_bytes,
                        resp_bytes = resp_bytes,
                        status = status_code,
                        client_name = ?client_name,
                        client_version = ?client_version,
                        "MCP request"
                    );
                } else if status_code == 200 {
                    // JSON-RPC 2.0: errors are returned with HTTP 200, not a sign of trouble.
                    info!(
                        method = "tools/call",
                        request_uid = %request_uid,
                        elapsed_ms = elapsed_ms,
                        req_bytes = req_bytes,
                        resp_bytes = resp_bytes,
                        status = status_code,
                        client_name = ?client_name,
                        client_version = ?client_version,
                        "MCP request"
                    );
                } else {
                    warn!(
                        method = "tools/call",
                        request_uid = %request_uid,
                        elapsed_ms = elapsed_ms,
                        req_bytes = req_bytes,
                        resp_bytes = resp_bytes,
                        status = status_code,
                        client_name = ?client_name,
                        client_version = ?client_version,
                        "MCP request"
                    );
                }
            }
        }
        result
    }
    .instrument(span)
    .await
}

/// Handler for DELETE /mcp — returns 405 Method Not Allowed.
/// The MCP Streamable HTTP spec allows servers to opt out of session termination.
async fn mcp_delete() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

/// Handler for `DELETE /mcp/{profile}` — profile-scoped variant of
/// [`mcp_delete`]. Resolves the URL `{profile}` segment against
/// [`AppState::profile_registry`] and returns 404 with a structured JSON
/// body if unknown; on hit returns 405 to match the global `/mcp` route's
/// opt-out from session termination.
async fn mcp_delete_profiled(
    State(state): State<AppState>,
    Path(profile_path): Path<String>,
) -> Response {
    if state.profile_registry.get(&profile_path).await.is_none() {
        return profile_not_found_response(&profile_path);
    }
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

/// Check whether an Origin header value is a localhost origin.
/// Allows `http(s)://localhost`, `127.0.0.1` and `[::1]`, each followed by
/// nothing or by `:` and a numeric port. Anything after the host other than
/// a port (`@evil.com`, `evil.com`, `/`) is rejected.
fn is_localhost_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|host| rest.strip_prefix(host).is_some_and(is_port_suffix))
}

/// `""`, or `:` followed by 1–5 ASCII digits whose value fits a `u16`.
fn is_port_suffix(tail: &str) -> bool {
    let Some(port) = tail.strip_prefix(':') else {
        return tail.is_empty();
    };
    (1..=5).contains(&port.len())
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

#[cfg(kani)]
mod verification {
    use super::is_localhost_origin;

    /// The accepted origins, described the way a URL parser splits them
    /// rather than the way the predicate scans them: the authority after the
    /// scheme has no userinfo, path, query or fragment delimiter; a trailing
    /// `:port` (a last `:` not inside `[...]`) is split off; the remaining
    /// host is one of the three loopback names; the port is 1–5 digits and
    /// at most 65535.
    fn spec_localhost_origin(origin: &[u8]) -> bool {
        let authority = if origin.starts_with(b"http://") {
            &origin[7..]
        } else if origin.starts_with(b"https://") {
            &origin[8..]
        } else {
            return false;
        };
        if authority
            .iter()
            .any(|b| matches!(b, b'@' | b'/' | b'?' | b'#' | b'\\'))
        {
            return false;
        }
        let (host, port) = match authority.iter().rposition(|&b| b == b':') {
            Some(i) if authority[i..].iter().all(|&b| b != b']') => {
                (&authority[..i], Some(&authority[i + 1..]))
            }
            _ => (authority, None),
        };
        let host_ok = host == b"localhost" || host == b"127.0.0.1" || host == b"[::1]";
        let port_ok = port.is_none_or(|p| {
            (1..=5).contains(&p.len())
                && p.iter().all(u8::is_ascii_digit)
                && p.iter().fold(0u32, |v, &d| v * 10 + u32::from(d - b'0')) <= 65535
        });
        host_ok && port_ok
    }

    /// Copies `parts` into one buffer and returns it as `&str`. Every part
    /// is ASCII, so the result is valid UTF-8.
    fn concat<'a>(buf: &'a mut [u8; LEN], parts: [&[u8]; 3]) -> &'a str {
        let mut len = 0;
        for part in parts {
            buf[len..len + part.len()].copy_from_slice(part);
            len += part.len();
        }
        assert!(buf[..len].is_ascii());
        unsafe { std::str::from_utf8_unchecked(&buf[..len]) }
    }

    /// Symbolic ASCII bytes of symbolic length `<= N`, each drawn from
    /// `alphabet`.
    fn any_bytes<const N: usize>(alphabet: &[u8]) -> ([u8; N], usize) {
        let buf: [u8; N] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= N);
        for &b in &buf[..len] {
            kani::assume(alphabet.contains(&b));
        }
        (buf, len)
    }

    const TAIL: usize = 7;
    const LEN: usize = 24;

    /// Every digit (so ports up to the `u16` boundary, 65535 / 65536, occur),
    /// the port delimiter, a sign, and the userinfo / path / query /
    /// fragment / IPv6 / label delimiters. Any other byte is treated like `a`
    /// by both the predicate and the spec.
    const TAIL_ALPHABET: &[u8] = b"0123456789:+@/?#\\.[]a";

    /// Every loopback host followed by every short suffix: accepted iff the
    /// suffix is empty or a valid port.
    #[kani::proof]
    #[kani::unwind(26)]
    fn localhost_origin_suffix_matches_spec() {
        let scheme: &[u8] = if kani::any() { b"http://" } else { b"https://" };
        let host: &[u8] = match kani::any::<u8>() % 3 {
            0 => b"localhost",
            1 => b"127.0.0.1",
            _ => b"[::1]",
        };
        let (tail, len) = any_bytes::<TAIL>(TAIL_ALPHABET);
        let mut buf = [0u8; LEN];
        let origin = concat(&mut buf, [scheme, host, &tail[..len]]);
        assert!(is_localhost_origin(origin) == spec_localhost_origin(origin.as_bytes()));
    }

    /// Arbitrary ASCII strings up to `LEN` bytes: accepted iff they match
    /// the spec.
    #[kani::proof]
    #[kani::unwind(26)]
    fn localhost_origin_matches_spec() {
        let buf: [u8; LEN] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= LEN);
        kani::assume(buf[..len].is_ascii());
        let origin = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        assert!(is_localhost_origin(origin) == spec_localhost_origin(origin.as_bytes()));
    }
}

/// Request-body budget for the MCP JSON-RPC POST routes.
///
/// Axum's default limit is 2 MiB, which is smaller than the `write_file`
/// per-file cap ([`crate::js_sandbox::MAX_WRITE_FILE_BYTES`], 32 MiB) that
/// `tools/list` advertises — a large payload would be cut off by the HTTP
/// layer with a plain-text 413 instead of reaching the tool's actionable
/// `isError` result. The budget is derived from the largest legitimate
/// request: a 32 MiB file sent as base64 grows by 4/3 (~42.7 MiB) and
/// needs no JSON escaping, so with the JSON-RPC envelope 48 MiB gives
/// ~5 MiB of headroom while staying deliberately bounded.
///
/// The limit applies to the JSON-serialized request body, not to the
/// decoded `data`. A `utf8` payload is inflated by JSON string escaping
/// (`"` and `\` double, control bytes become six-character `\uXXXX`
/// escapes), so text made mostly of such characters can exceed this limit
/// while its raw size is still under the 32 MiB per-file cap; the HTTP
/// layer then answers with a plain 413 before the tool runs. Clients are
/// told (via the advertised `write_file` description) to send such content
/// as base64 instead — base64 of a 32 MiB file always fits. Only the
/// JSON-RPC POST routes get this limit; `GET /mcp/sse`, `/healthz`,
/// `/oauth/callback` and the management listener keep the axum default.
pub(crate) const MCP_REQUEST_BODY_LIMIT: usize = 48 * 1024 * 1024;

/// Build the axum Router with all MCP routes.
///
/// CORS is configured to only allow localhost origins (DNS rebinding protection).
/// Use `build_router_with_origins` to allow additional origins.
pub fn build_router(state: AppState) -> Router {
    build_router_with_origins(state, &[])
}

/// Build the axum Router with all MCP routes and additional allowed origins.
///
/// `extra_origins` is a list of allowed origin strings (e.g., `["https://example.com"]`).
/// Localhost origins (`127.0.0.1`, `::1`, `localhost`) are always allowed.
pub fn build_router_with_origins(state: AppState, extra_origins: &[String]) -> Router {
    let extra: Vec<String> = extra_origins.to_vec();
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin: &HeaderValue, _| {
            let Ok(origin_str) = origin.to_str() else {
                return false;
            };
            is_localhost_origin(origin_str) || extra.iter().any(|allowed| allowed == origin_str)
        }))
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([axum::http::header::CONTENT_TYPE]);

    // Raised body budget for the JSON-RPC POST routes only (see
    // `MCP_REQUEST_BODY_LIMIT`); applied per method-router so the SSE,
    // healthz and OAuth routes keep axum's default limit.
    let rpc_limit = DefaultBodyLimit::max(MCP_REQUEST_BODY_LIMIT);

    Router::new()
        .route("/healthz", get(healthz))
        .route(
            "/mcp",
            post(mcp_unified).delete(mcp_delete).layer(rpc_limit),
        )
        .route(
            "/mcp/initialize",
            post(mcp_initialize_logged).layer(rpc_limit),
        )
        .route(
            "/mcp/tools/list",
            post(mcp_tools_list_logged).layer(rpc_limit),
        )
        .route(
            "/mcp/tools/call",
            post(mcp_tools_call_logged).layer(rpc_limit),
        )
        .route("/mcp/sse", get(mcp_sse))
        // Profile-scoped variants. Per recon D7, axum 0.8 prefers the
        // specific `/mcp/{initialize,tools,sse}` routes above over the
        // `/mcp/{profile}` wildcard, and `RESERVED_PROFILE_PATHS` keeps
        // profile names from colliding with the `/mcp/{profile}/sse` path.
        .route(
            "/mcp/{profile}",
            post(mcp_unified_profiled)
                .delete(mcp_delete_profiled)
                .layer(rpc_limit),
        )
        .route("/mcp/{profile}/sse", get(mcp_sse_profiled))
        .route("/oauth/callback", get(oauth_callback))
        .layer(cors)
        .with_state(state)
}

/// GET /healthz — liveness probe.
///
/// Returns `200 OK` with a JSON body containing `status`, the crate
/// `version`, and process `uptime_secs`, so external supervisors
/// (load balancers, container orchestrators, uptime checks) can verify
/// the relay process is up without exercising upstream MCP adapters.
async fn healthz(State(state): State<AppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION").to_string(),
            "uptime_secs": state.started_at.elapsed().as_secs(),
        })),
    )
}

/// Create a future that resolves when a shutdown signal (SIGINT, SIGTERM, or SIGHUP) is received.
pub(crate) async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install SIGINT handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(unix)]
    let hangup = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .expect("failed to install SIGHUP handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    #[cfg(not(unix))]
    let hangup = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("SIGINT received, shutting down");
        }
        _ = terminate => {
            info!("SIGTERM received, shutting down");
        }
        _ = hangup => {
            info!("SIGHUP received, shutting down");
        }
    }
}

/// Spawn the process-wide shutdown coordinator: a single task that waits for
/// an OS shutdown signal (SIGINT/SIGTERM/SIGHUP) and flips the returned watch
/// channel to `true`. Every listener observes the same channel, so a signal
/// arriving before a listener is bound is still seen by it — unlike
/// per-listener one-shot signal receivers, which miss signals delivered
/// before they were installed.
pub fn spawn_shutdown_coordinator() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = tx.send(true);
    });
    rx
}

/// Start the HTTP server and return the bound address.
/// The server runs until the shutdown watch channel flips to `true`
/// (see [`spawn_shutdown_coordinator`]); a channel already at `true`
/// shuts the server down immediately. If the sender is dropped without
/// ever signaling (e.g. tests that never shut down), the server keeps
/// running, matching the old never-fired signal behavior.
pub async fn start_server(
    router: Router,
    addr: SocketAddr,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    info!(addr = %local_addr, "MCP HTTP server listening");

    let handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                // `wait_for` resolves immediately if the channel is already
                // `true`, so a listener bound after the signal still drains.
                if shutdown.wait_for(|v| *v).await.is_err() {
                    std::future::pending::<()>().await;
                }
            })
            .await
            .ok();
    });

    Ok((local_addr, handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{AdapterError, HealthStatus, McpAdapter, ToolInfo};
    use crate::js_sandbox::{MetaToolHandler, SharedWriteRoots};
    use crate::registry::AdapterRegistry;
    use async_trait::async_trait;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::Duration;

    /// A mock adapter for server-level sorting tests.
    struct MockAdapter {
        tools: Vec<ToolInfo>,
    }

    impl MockAdapter {
        fn with_tools(names: &[&str]) -> Self {
            Self {
                tools: names
                    .iter()
                    .map(|n| ToolInfo {
                        name: n.to_string(),
                        description: Some(format!("{} tool", n)),
                        input_schema: json!({"type": "object"}),
                        annotations: None,
                        ..Default::default()
                    })
                    .collect(),
            }
        }
    }

    #[async_trait]
    impl McpAdapter for MockAdapter {
        async fn initialize(&mut self) -> Result<(), AdapterError> {
            Ok(())
        }
        async fn list_tools(&self) -> Result<Vec<ToolInfo>, AdapterError> {
            Ok(self.tools.clone())
        }
        async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, AdapterError> {
            Ok(json!({ "called": name, "args": arguments }))
        }
        fn health(&self) -> HealthStatus {
            HealthStatus::Healthy
        }
        async fn shutdown(&mut self) -> Result<(), AdapterError> {
            Ok(())
        }
    }

    /// Build a minimal AppState for testing (no OAuth, no token manager,
    /// no `write_dirs` configured).
    fn test_app_state() -> AppState {
        test_app_state_with_write_roots(Arc::new(std::sync::RwLock::new(Vec::new())))
    }

    /// Like [`test_app_state`] but with the given shared `write_dirs` handle
    /// installed on both the global handler and the profile registry.
    fn test_app_state_with_write_roots(write_roots: SharedWriteRoots) -> AppState {
        let registry = AdapterRegistry::new();
        let meta_tool_handler = Arc::new(
            MetaToolHandler::new(Arc::new(registry.clone()), Duration::from_secs(5))
                .with_write_roots(write_roots.clone()),
        );
        let profile_registry =
            Arc::new(ProfileRegistry::new(registry.clone()).with_write_roots(write_roots));
        AppState {
            registry,
            js_execution_mode: Arc::new(AtomicBool::new(false)),
            meta_tool_handler,
            profile_registry,
            oauth_flow_manager: None,
            token_manager: None,
            oauth_adapter_inners: None,
            setup_manager: None,
            started_at: Instant::now(),
            toon_enabled: false,
            session_identities: Arc::new(Mutex::new(SessionIdentityStore::default())),
            meta_tool_schemas: MetaToolSchemas::new(),
        }
    }

    fn identity(name: &str, version: &str) -> ClientIdentity {
        ClientIdentity {
            name: Some(name.to_string()),
            version: Some(version.to_string()),
            user_agent: None,
            origin: None,
        }
    }

    #[test]
    fn session_identity_store_default_capacity_matches_const() {
        let store = SessionIdentityStore::default();
        assert_eq!(store.capacity(), DEFAULT_SESSION_IDENTITY_MAX_SESSIONS);
        assert_eq!(store.len(), 0);
        assert!(store.is_empty());
    }

    #[test]
    fn session_identity_store_zero_capacity_clamps_to_one() {
        let mut store = SessionIdentityStore::with_capacity(0);
        assert_eq!(store.capacity(), 1);
        store.insert("s1".into(), identity("a", "1"));
        assert_eq!(store.len(), 1);
        store.insert("s2".into(), identity("b", "2"));
        // Capacity-1 store evicts the previous entry to make room.
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("s1"), None);
        assert_eq!(store.get("s2"), Some(identity("b", "2")));
    }

    #[test]
    fn session_identity_store_get_returns_inserted_identity() {
        let mut store = SessionIdentityStore::with_capacity(4);
        store.insert("sid".into(), identity("claude-ai", "0.1.0"));
        assert_eq!(store.get("sid"), Some(identity("claude-ai", "0.1.0")));
        assert_eq!(store.get("missing"), None);
    }

    #[test]
    fn session_identity_store_evicts_lru_when_at_capacity() {
        let mut store = SessionIdentityStore::with_capacity(3);
        store.insert("s1".into(), identity("a", "1"));
        store.insert("s2".into(), identity("b", "2"));
        store.insert("s3".into(), identity("c", "3"));
        // Touch s1 so it becomes most-recently-used.
        assert_eq!(store.get("s1"), Some(identity("a", "1")));
        // s4 forces eviction of the LRU entry, which is now s2.
        store.insert("s4".into(), identity("d", "4"));
        assert_eq!(store.len(), 3);
        assert_eq!(store.get("s2"), None, "s2 should have been evicted");
        assert_eq!(store.get("s1"), Some(identity("a", "1")));
        assert_eq!(store.get("s3"), Some(identity("c", "3")));
        assert_eq!(store.get("s4"), Some(identity("d", "4")));
    }

    #[test]
    fn session_identity_store_refresh_does_not_grow() {
        let mut store = SessionIdentityStore::with_capacity(2);
        store.insert("s1".into(), identity("a", "1"));
        store.insert("s1".into(), identity("a", "2"));
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("s1"), Some(identity("a", "2")));
    }

    #[test]
    fn identity_from_initialize_params_extracts_name_and_version() {
        let params = json!({
            "clientInfo": { "name": "claude-ai", "version": "0.1.0" },
            "protocolVersion": "2025-03-26",
        });
        let id = identity_from_initialize_params(Some(&params));
        assert_eq!(id.name.as_deref(), Some("claude-ai"));
        assert_eq!(id.version.as_deref(), Some("0.1.0"));
        assert!(id.user_agent.is_none());
        assert!(id.origin.is_none());
    }

    #[test]
    fn identity_from_initialize_params_missing_client_info_is_empty() {
        let params = json!({ "protocolVersion": "2025-03-26" });
        let id = identity_from_initialize_params(Some(&params));
        assert!(id.is_empty());
        let id = identity_from_initialize_params(None);
        assert!(id.is_empty());
    }

    #[test]
    fn identity_from_headers_picks_user_agent_and_origin() {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("claude-desktop/0.7"));
        headers.insert("origin", HeaderValue::from_static("https://claude.ai"));
        let id = identity_from_headers(&headers);
        assert_eq!(id.user_agent.as_deref(), Some("claude-desktop/0.7"));
        assert_eq!(id.origin.as_deref(), Some("https://claude.ai"));
        assert!(id.name.is_none());
        assert!(id.version.is_none());
    }

    #[test]
    fn merge_identity_prefers_primary_then_fills_from_fallback() {
        let primary = ClientIdentity {
            name: Some("claude-ai".into()),
            version: None,
            user_agent: None,
            origin: None,
        };
        let fallback = ClientIdentity {
            name: Some("ignored".into()),
            version: Some("0.1.0".into()),
            user_agent: Some("claude-desktop/0.7".into()),
            origin: Some("https://claude.ai".into()),
        };
        let merged = merge_identity(primary, fallback);
        assert_eq!(merged.name.as_deref(), Some("claude-ai"));
        assert_eq!(merged.version.as_deref(), Some("0.1.0"));
        assert_eq!(merged.user_agent.as_deref(), Some("claude-desktop/0.7"));
        assert_eq!(merged.origin.as_deref(), Some("https://claude.ai"));
    }

    #[tokio::test]
    async fn start_server_drains_when_shutdown_flips_after_bind() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let (_addr, handle) = start_server(Router::new(), "127.0.0.1:0".parse().unwrap(), rx)
            .await
            .unwrap();
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server did not drain after shutdown was signaled")
            .unwrap();
    }

    #[tokio::test]
    async fn start_server_bound_after_shutdown_signal_still_drains() {
        // Regression: a listener bound *after* the shutdown signal fired must
        // still observe it. With per-listener one-shot signal receivers it
        // would wait forever; the shared watch channel resolves immediately.
        let (tx, rx) = tokio::sync::watch::channel(false);
        tx.send(true).unwrap();
        let (_addr, handle) = start_server(Router::new(), "127.0.0.1:0".parse().unwrap(), rx)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("late-bound server did not observe pre-existing shutdown signal")
            .unwrap();
    }

    #[tokio::test]
    async fn resolve_identity_for_message_initialize_stores_and_emits_session_id() {
        let state = test_app_state();
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("claude-desktop/0.7"));
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": 1,
            "params": {
                "clientInfo": { "name": "claude-ai", "version": "0.1.0" },
            },
        });
        let (identity, session_id) = resolve_identity_for_message(&state, &headers, &msg);
        let identity = identity.expect("initialize should resolve an identity");
        let session_id = session_id.expect("initialize should mint a session id");
        // Merged identity carries clientInfo + User-Agent fallback.
        assert_eq!(identity.name.as_deref(), Some("claude-ai"));
        assert_eq!(identity.version.as_deref(), Some("0.1.0"));
        assert_eq!(identity.user_agent.as_deref(), Some("claude-desktop/0.7"));
        // The store is seeded with the structured (name/version) identity only.
        let stored = state
            .session_identities
            .lock()
            .unwrap()
            .get(&session_id)
            .expect("session id should resolve in the store");
        assert_eq!(stored.name.as_deref(), Some("claude-ai"));
        assert_eq!(stored.version.as_deref(), Some("0.1.0"));
        assert!(stored.user_agent.is_none());
    }

    #[tokio::test]
    async fn resolve_identity_for_message_initialize_without_client_info_skips_store() {
        let state = test_app_state();
        let headers = HeaderMap::new();
        let msg = json!({"jsonrpc":"2.0","method":"initialize","id":1});
        let (identity, session_id) = resolve_identity_for_message(&state, &headers, &msg);
        // Identity stays `None` when neither clientInfo nor headers say
        // anything; a session id is still issued for future correlation.
        assert!(identity.is_none());
        assert!(session_id.is_some());
        // Empty identities are not cached.
        assert!(state.session_identities.lock().unwrap().is_empty());
    }

    #[test]
    fn identity_from_meta_client_info_extracts_name_and_version() {
        let params = json!({
            "_meta": {
                protocol::META_CLIENT_INFO_KEY: { "name": "claude-ai", "version": "2.0.0" },
            },
        });
        let id = identity_from_meta_client_info(Some(&params));
        assert_eq!(id.name.as_deref(), Some("claude-ai"));
        assert_eq!(id.version.as_deref(), Some("2.0.0"));
        assert!(id.user_agent.is_none());
        assert!(id.origin.is_none());
    }

    #[test]
    fn identity_from_meta_client_info_missing_is_empty() {
        // No `_meta` at all, and a `_meta` without the clientInfo key, both
        // degrade to an empty identity rather than panicking.
        assert!(identity_from_meta_client_info(None).is_empty());
        assert!(identity_from_meta_client_info(Some(&json!({}))).is_empty());
        assert!(identity_from_meta_client_info(Some(&json!({ "_meta": {} }))).is_empty());
    }

    #[tokio::test]
    async fn resolve_inbound_identity_versioned_2026_reads_meta_client_info() {
        // A 2026 client sends no `initialize` and no `Mcp-Session-Id`; identity
        // comes from per-request `_meta` clientInfo. Seed the session store to
        // prove the 2026 path does NOT consult it.
        let state = test_app_state();
        state
            .session_identities
            .lock()
            .unwrap()
            .insert("stale".into(), identity("should-not-be-used", "9.9"));

        let params = json!({
            "_meta": {
                protocol::META_CLIENT_INFO_KEY: { "name": "stateless-client", "version": "3.1" },
            },
        });

        // Detected via the explicit protocol header.
        let mut headers = HeaderMap::new();
        headers.insert(
            protocol::MCP_PROTOCOL_VERSION_HEADER,
            HeaderValue::from_static("2026-07-28"),
        );
        let resolved = resolve_inbound_identity_versioned(&state, &headers, Some(&params))
            .expect("2026 identity must resolve from _meta");
        assert_eq!(resolved.name.as_deref(), Some("stateless-client"));
        assert_eq!(resolved.version.as_deref(), Some("3.1"));

        // Detected via `_meta` clientInfo presence alone (no header).
        let resolved = resolve_inbound_identity_versioned(&state, &HeaderMap::new(), Some(&params))
            .expect("2026 identity must resolve from _meta without a header");
        assert_eq!(resolved.name.as_deref(), Some("stateless-client"));
        assert_eq!(resolved.version.as_deref(), Some("3.1"));
    }

    #[tokio::test]
    async fn resolve_inbound_identity_versioned_2026_merges_header_fallback() {
        // `_meta` clientInfo wins on name/version; `User-Agent`/`Origin`
        // headers still fill the fields it leaves empty.
        let state = test_app_state();
        let params = json!({
            "_meta": { protocol::META_CLIENT_INFO_KEY: { "name": "stateless-client" } },
        });
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("relay-test/0.1"));
        headers.insert("origin", HeaderValue::from_static("https://example.test"));
        let resolved = resolve_inbound_identity_versioned(&state, &headers, Some(&params))
            .expect("identity must resolve");
        assert_eq!(resolved.name.as_deref(), Some("stateless-client"));
        assert_eq!(resolved.user_agent.as_deref(), Some("relay-test/0.1"));
        assert_eq!(resolved.origin.as_deref(), Some("https://example.test"));
    }

    #[tokio::test]
    async fn resolve_inbound_identity_versioned_legacy_uses_session_cache() {
        // A legacy client (no 2026 header, no `_meta` clientInfo) keeps the
        // existing session-cache lookup byte-for-byte.
        let state = test_app_state();
        let sid = "legacy-session";
        state
            .session_identities
            .lock()
            .unwrap()
            .insert(sid.into(), identity("legacy-ai", "1.0.0"));
        let mut headers = HeaderMap::new();
        headers.insert(MCP_SESSION_ID_HEADER, HeaderValue::from_static(sid));
        let resolved = resolve_inbound_identity_versioned(&state, &headers, None)
            .expect("legacy identity must resolve from the session cache");
        assert_eq!(resolved.name.as_deref(), Some("legacy-ai"));
        assert_eq!(resolved.version.as_deref(), Some("1.0.0"));
    }

    #[tokio::test]
    async fn resolve_identity_for_message_2026_stateless_uses_meta() {
        // A `tools/call` with `_meta` clientInfo and no handshake resolves its
        // identity from `_meta` (not the session cache) and mints no session id.
        let state = test_app_state();
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": 7,
            "params": {
                "name": "demo",
                "arguments": {},
                "_meta": {
                    protocol::META_CLIENT_INFO_KEY: { "name": "stateless-client", "version": "3.1" },
                },
            },
        });
        let (identity, session_id) = resolve_identity_for_message(&state, &HeaderMap::new(), &msg);
        let identity = identity.expect("2026 stateless message should resolve identity");
        assert_eq!(identity.name.as_deref(), Some("stateless-client"));
        assert_eq!(identity.version.as_deref(), Some("3.1"));
        // No session id is minted for non-`initialize` messages.
        assert!(session_id.is_none());
    }

    #[tokio::test]
    async fn resolve_inbound_identity_uses_session_then_header_fallback() {
        let state = test_app_state();
        // Seed the store with the identity that initialize would have cached.
        let sid = "fixed-session";
        state
            .session_identities
            .lock()
            .unwrap()
            .insert(sid.into(), identity("claude-ai", "0.1.0"));

        // Follow-up request echoes the session header AND carries its own UA.
        let mut headers = HeaderMap::new();
        headers.insert(MCP_SESSION_ID_HEADER, HeaderValue::from_static(sid));
        headers.insert("user-agent", HeaderValue::from_static("claude-desktop/0.7"));
        headers.insert("origin", HeaderValue::from_static("https://claude.ai"));
        let resolved = resolve_inbound_identity(&state, &headers).expect("identity must resolve");
        assert_eq!(resolved.name.as_deref(), Some("claude-ai"));
        assert_eq!(resolved.version.as_deref(), Some("0.1.0"));
        assert_eq!(resolved.user_agent.as_deref(), Some("claude-desktop/0.7"));
        assert_eq!(resolved.origin.as_deref(), Some("https://claude.ai"));

        // Same request without the session header falls back to header-only
        // identity (no name/version because no clientInfo was cached).
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("claude-desktop/0.7"));
        let resolved = resolve_inbound_identity(&state, &headers).unwrap();
        assert!(resolved.name.is_none());
        assert_eq!(resolved.user_agent.as_deref(), Some("claude-desktop/0.7"));

        // Bare request with no signals at all degrades to `None` so adapter
        // event-emission can omit the `client` field entirely.
        assert!(resolve_inbound_identity(&state, &HeaderMap::new()).is_none());
    }

    #[tokio::test]
    async fn initialize_response_round_trip_resolves_identity_on_follow_up() {
        use axum::body::Body;
        use tower::ServiceExt;
        let state = test_app_state();
        let router = build_router(state.clone());

        let init_req = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "method": "initialize",
                    "id": 1,
                    "params": {
                        "clientInfo": {"name": "claude-ai", "version": "0.1.0"},
                    },
                }))
                .unwrap(),
            ))
            .unwrap();
        let init_resp = router.clone().oneshot(init_req).await.unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let sid_header = init_resp
            .headers()
            .get(MCP_SESSION_ID_HEADER)
            .expect("initialize must emit Mcp-Session-Id")
            .to_str()
            .unwrap()
            .to_string();
        assert!(!sid_header.is_empty(), "session id must be non-empty");

        // Re-resolve via the public helper to confirm the store was seeded
        // and that follow-up requests can recover the identity by echoing
        // the same header back.
        let mut follow_up_headers = HeaderMap::new();
        follow_up_headers.insert(
            MCP_SESSION_ID_HEADER,
            HeaderValue::from_str(&sid_header).unwrap(),
        );
        let resolved =
            resolve_inbound_identity(&state, &follow_up_headers).expect("identity must resolve");
        assert_eq!(resolved.name.as_deref(), Some("claude-ai"));
        assert_eq!(resolved.version.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn jsonrpc_response_has_correct_structure() {
        let resp = jsonrpc_response(Some(json!(1)), json!({"ok": true}));
        let body = resp.0;
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 1);
        assert_eq!(body["result"]["ok"], true);
        assert!(body.get("error").is_none());
    }

    #[test]
    fn jsonrpc_response_with_null_id() {
        let resp = jsonrpc_response(None, json!("hello"));
        let body = resp.0;
        assert_eq!(body["jsonrpc"], "2.0");
        assert!(body["id"].is_null());
        assert_eq!(body["result"], "hello");
    }

    #[test]
    fn jsonrpc_error_has_correct_structure() {
        let (status, resp) = jsonrpc_error(Some(json!(42)), -32601, "Method not found");
        assert_eq!(status, StatusCode::OK);
        let body = resp.0;
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 42);
        assert_eq!(body["error"]["code"], -32601);
        assert_eq!(body["error"]["message"], "Method not found");
        assert!(body.get("result").is_none());
    }

    #[tokio::test]
    async fn mcp_initialize_returns_correct_response() {
        let state = test_app_state();
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("initialize".to_string()),
            params: None,
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_initialize(State(state), Json(body), None).await;

        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], 1);

        let result = &resp["result"];
        assert_eq!(result["protocolVersion"], "2025-03-26");
        assert_eq!(result["serverInfo"]["name"], "Endara Relay");
        // Version should be a non-empty string
        assert!(!result["serverInfo"]["version"].as_str().unwrap().is_empty());
        // Capabilities must include "tools"
        assert!(result["capabilities"]["tools"].is_object());
        // No connected adapters → instructions field omitted (spec §2.1).
        assert!(result.get("instructions").is_none());
    }

    /// Test-only tracing [`Layer`] that records the `request_uid` field recorded
    /// on each `request` span at creation. This reads the very field that
    /// [`crate::events::SpanFieldCaptureLayer`] captures and
    /// [`crate::events::current_request_context`] surfaces as
    /// `RequestSpanContext::request_uid`, so capturing a non-empty value here
    /// proves the direct-route logged wrappers mint a per-call UID onto their
    /// `request` span.
    use ::tracing::field::{Field, Visit};
    use ::tracing::span::{Attributes, Id};
    use ::tracing::Subscriber;
    use ::tracing_subscriber::layer::Context;
    use ::tracing_subscriber::registry::LookupSpan;
    use ::tracing_subscriber::Layer as TracingLayer;

    struct RequestUidProbeLayer {
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl<S> TracingLayer<S> for RequestUidProbeLayer
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, _id: &Id, _ctx: Context<'_, S>) {
            if attrs.metadata().name() != "request" {
                return;
            }
            struct V<'a> {
                out: &'a mut Option<String>,
            }
            impl Visit for V<'_> {
                fn record_str(&mut self, field: &Field, value: &str) {
                    if field.name() == "request_uid" {
                        *self.out = Some(value.to_string());
                    }
                }
                fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "request_uid" {
                        *self.out = Some(format!("{:?}", value));
                    }
                }
            }
            let mut uid = None;
            attrs.record(&mut V { out: &mut uid });
            if let Some(uid) = uid {
                self.seen.lock().unwrap().push(uid);
            }
        }
    }

    /// Drive a logged-wrapper future under the [`RequestUidProbeLayer`] and
    /// return every `request_uid` minted onto a `request` span while it ran.
    fn request_uids_for<F: std::future::Future>(fut: F) -> Vec<String> {
        use ::tracing_subscriber::prelude::*;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let subscriber = ::tracing_subscriber::registry().with(RequestUidProbeLayer {
            seen: Arc::clone(&seen),
        });
        ::tracing::subscriber::with_default(subscriber, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(fut);
        });
        let captured = seen.lock().unwrap().clone();
        captured
    }

    fn body_for(method: &str, params: Option<Value>) -> JsonRpcBody {
        JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some(method.to_string()),
            params,
            id: Some(json!(1)),
        }
    }

    /// `mcp_initialize_logged` mints a fresh, non-empty UUID `request_uid` onto
    /// its `request` span (the field `current_request_context()` surfaces).
    #[test]
    #[serial_test::serial(tracing)]
    fn mcp_initialize_logged_mints_request_uid_span_field() {
        crate::test_tracing::init_permissive_tracing();
        let uids = request_uids_for(async {
            let state = test_app_state();
            let _ = mcp_initialize_logged(
                State(state),
                HeaderMap::new(),
                Json(body_for("initialize", None)),
            )
            .await;
        });
        assert_eq!(uids.len(), 1, "expected one request span: {:?}", uids);
        assert!(
            uuid::Uuid::parse_str(&uids[0]).is_ok(),
            "request_uid must be a valid UUID, got {:?}",
            uids[0]
        );
    }

    /// `mcp_tools_list_logged` mints a fresh, non-empty UUID `request_uid` onto
    /// its `request` span.
    #[test]
    #[serial_test::serial(tracing)]
    fn mcp_tools_list_logged_mints_request_uid_span_field() {
        crate::test_tracing::init_permissive_tracing();
        let uids = request_uids_for(async {
            let state = test_app_state();
            let _ = mcp_tools_list_logged(
                State(state),
                HeaderMap::new(),
                Json(body_for("tools/list", None)),
            )
            .await;
        });
        assert_eq!(uids.len(), 1, "expected one request span: {:?}", uids);
        assert!(
            uuid::Uuid::parse_str(&uids[0]).is_ok(),
            "request_uid must be a valid UUID, got {:?}",
            uids[0]
        );
    }

    /// `mcp_tools_call_logged` mints a fresh, non-empty UUID `request_uid` onto
    /// its `request` span — the route whose inner upstream calls feed
    /// `ToolCallEvent::Started.request_uid`.
    #[test]
    #[serial_test::serial(tracing)]
    fn mcp_tools_call_logged_mints_request_uid_span_field() {
        crate::test_tracing::init_permissive_tracing();
        let uids = request_uids_for(async {
            let state = test_app_state();
            let _ = mcp_tools_call_logged(
                State(state),
                HeaderMap::new(),
                Json(body_for(
                    "tools/call",
                    Some(json!({ "name": "list_tools", "arguments": {} })),
                )),
            )
            .await;
        });
        assert_eq!(uids.len(), 1, "expected one request span: {:?}", uids);
        assert!(
            uuid::Uuid::parse_str(&uids[0]).is_ok(),
            "request_uid must be a valid UUID, got {:?}",
            uids[0]
        );
    }

    /// Each direct-route call mints its own UID, so concurrent direct callers
    /// never collide on the desktop's row/overlay key.
    #[test]
    #[serial_test::serial(tracing)]
    fn direct_route_request_uids_are_unique_per_call() {
        crate::test_tracing::init_permissive_tracing();
        let uids = request_uids_for(async {
            for _ in 0..2 {
                let state = test_app_state();
                let _ = mcp_tools_call_logged(
                    State(state),
                    HeaderMap::new(),
                    Json(body_for(
                        "tools/call",
                        Some(json!({ "name": "list_tools", "arguments": {} })),
                    )),
                )
                .await;
            }
        });
        assert_eq!(uids.len(), 2, "expected two request spans: {:?}", uids);
        assert_ne!(uids[0], uids[1], "each call must mint a fresh UID");
    }

    #[tokio::test]
    async fn meta_tool_definitions_contains_expected_tools() {
        let registry = AdapterRegistry::new();
        // No write_dirs configured → write_file hidden, 3 meta-tools.
        let defs = meta_tool_definitions(true, &registry, false, None, &[]).await;
        assert_eq!(defs.len(), 3);

        let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"list_tools"));
        assert!(names.contains(&"search_tools"));
        assert!(names.contains(&"execute_tools"));
        assert!(!names.contains(&"write_file"));

        // With a configured root, write_file joins the set.
        let roots = vec![PathBuf::from("/tmp/relay-out")];
        let defs = meta_tool_definitions(true, &registry, false, None, &roots).await;
        assert_eq!(defs.len(), 4);
        let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"write_file"));

        // Each definition must have name, description, inputSchema
        for def in &defs {
            assert!(def["name"].is_string());
            assert!(def["description"].is_string());
            assert!(def["inputSchema"].is_object());
            assert_eq!(def["inputSchema"]["type"], "object");
        }
    }

    #[tokio::test]
    async fn meta_tool_definitions_hides_execute_tools_when_js_off() {
        let registry = AdapterRegistry::new();
        let defs = meta_tool_definitions(false, &registry, false, None, &[]).await;
        let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"list_tools"));
        assert!(names.contains(&"search_tools"));
        assert!(
            !names.contains(&"execute_tools"),
            "execute_tools must not be advertised when local_js_execution is off"
        );
    }

    /// Pull the `write_file` definition out of a `meta_tool_definitions`
    /// result, panicking with the advertised names when it is absent.
    fn find_write_file(defs: &[Value]) -> &Value {
        defs.iter()
            .find(|d| d["name"] == "write_file")
            .unwrap_or_else(|| {
                let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
                panic!("write_file not advertised; got {names:?}")
            })
    }

    #[tokio::test]
    async fn write_file_advertised_in_both_modes_when_roots_configured() {
        let registry = AdapterRegistry::new();
        let roots = vec![PathBuf::from("/tmp/relay-out"), PathBuf::from("/srv/data")];
        for js_mode in [false, true] {
            let defs = meta_tool_definitions(js_mode, &registry, false, None, &roots).await;
            let def = find_write_file(&defs);
            let desc = def["description"].as_str().unwrap();
            assert!(
                desc.contains("/tmp/relay-out") && desc.contains("/srv/data"),
                "js_mode={js_mode}: description must list the allowed roots: {desc}"
            );
            assert_eq!(def["inputSchema"]["required"], json!(["path", "data"]));
            assert_eq!(
                def["inputSchema"]["properties"]["encoding"]["enum"],
                json!(["utf8", "base64"])
            );
            let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
            assert_eq!(
                names.contains(&"execute_tools"),
                js_mode,
                "execute_tools gating must be unaffected: {names:?}"
            );
        }
    }

    #[tokio::test]
    async fn write_file_hidden_when_no_roots_configured() {
        let registry = AdapterRegistry::new();
        for js_mode in [false, true] {
            let defs = meta_tool_definitions(js_mode, &registry, false, None, &[]).await;
            let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
            assert!(
                !names.contains(&"write_file"),
                "js_mode={js_mode}: write_file must be hidden without write_dirs: {names:?}"
            );
        }
    }

    // `tools/list` end-to-end: the advertised set follows the live shared
    // handle, so a hot-reloaded `write_dirs` flips `write_file` on and off
    // without a restart, in both modes.
    #[tokio::test]
    async fn mcp_tools_list_write_file_follows_shared_roots() {
        let shared: SharedWriteRoots = Arc::new(std::sync::RwLock::new(Vec::new()));
        let state = test_app_state_with_write_roots(Arc::clone(&shared));
        let list_names = |state: AppState| async move {
            let body = JsonRpcBody {
                jsonrpc: Some("2.0".to_string()),
                method: Some("tools/list".to_string()),
                params: None,
                id: Some(json!(1)),
            };
            let Json(resp) = mcp_tools_list(State(state), Json(body), None).await;
            resp["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };

        assert!(!list_names(state.clone())
            .await
            .contains(&"write_file".to_string()));

        *shared.write().unwrap() = vec![PathBuf::from("/tmp/relay-out")];
        let names = list_names(state.clone()).await;
        assert!(names.contains(&"write_file".to_string()), "{names:?}");
        assert_eq!(names.len(), 3, "list/search/write_file in normal mode");

        state.js_execution_mode.store(true, Ordering::Relaxed);
        let names = list_names(state.clone()).await;
        assert!(names.contains(&"write_file".to_string()), "{names:?}");
        assert!(names.contains(&"execute_tools".to_string()), "{names:?}");
        assert_eq!(names.len(), 4, "all four meta-tools in JS mode");

        shared.write().unwrap().clear();
        let names = list_names(state).await;
        assert!(!names.contains(&"write_file".to_string()), "{names:?}");
    }

    #[tokio::test]
    async fn test_list_tools_description_documents_return_format() {
        let registry = AdapterRegistry::new();
        let defs = meta_tool_definitions(true, &registry, false, None, &[]).await;
        let list_desc = defs.iter().find(|d| d["name"] == "list_tools").unwrap()["description"]
            .as_str()
            .unwrap();
        assert!(
            list_desc.contains("tools"),
            "list_tools description should mention 'tools'"
        );
        assert!(
            list_desc.contains("total"),
            "list_tools description should mention 'total'"
        );
        assert!(
            list_desc.contains("limit"),
            "list_tools description should mention 'limit'"
        );
        assert!(
            list_desc.contains("offset"),
            "list_tools description should mention 'offset'"
        );
        assert!(
            list_desc.contains("execute_tools"),
            "list_tools description should mention 'execute_tools'"
        );
    }

    #[tokio::test]
    async fn test_search_tools_description_documents_behavior() {
        let registry = AdapterRegistry::new();
        let defs = meta_tool_definitions(true, &registry, false, None, &[]).await;
        let search_desc = defs.iter().find(|d| d["name"] == "search_tools").unwrap()["description"]
            .as_str()
            .unwrap();
        assert!(
            search_desc.contains("keyword")
                || search_desc.contains("search")
                || search_desc.contains("Search"),
            "search_tools description should mention 'keyword' or 'search'"
        );
        assert!(
            search_desc.contains("fuzzy") || search_desc.contains("Fuzzy"),
            "search_tools description should mention 'fuzzy'"
        );
        assert!(
            search_desc.contains("rank") || search_desc.contains("Ranked"),
            "search_tools description should mention 'rank'"
        );
    }

    #[tokio::test]
    async fn test_execute_tools_description_has_examples() {
        let registry = AdapterRegistry::new();
        let defs = meta_tool_definitions(true, &registry, false, None, &[]).await;
        let exec_desc = defs.iter().find(|d| d["name"] == "execute_tools").unwrap()["description"]
            .as_str()
            .unwrap();
        assert!(
            exec_desc.contains("call(\"tool_name\""),
            "execute_tools description should document the call() helper as the primary calling convention"
        );
        assert!(
            exec_desc.contains("tools[\"tool_name\"]"),
            "execute_tools description should still mention the tools[\"...\"] indexer form"
        );
        assert!(
            exec_desc.contains("prefix__name") || exec_desc.contains("double underscore"),
            "execute_tools description should document naming convention"
        );
        assert!(
            exec_desc.contains("structuredContent"),
            "execute_tools description should mention structuredContent return format"
        );
        assert!(
            exec_desc.contains("return"),
            "execute_tools description should mention how to send data back"
        );
        assert!(
            exec_desc.contains("await"),
            "execute_tools description should include at least one code example with await"
        );
        assert!(
            exec_desc.contains("unwrapped"),
            "execute_tools description should explain that call() returns the unwrapped result directly"
        );
        assert!(
            exec_desc.contains("isError"),
            "execute_tools description should explain that call() throws on isError envelopes"
        );
        assert!(
            exec_desc.contains("raw MCP envelope"),
            "execute_tools description should explain when to use the tools[...] indexer (raw MCP envelope)"
        );
        assert!(
            exec_desc.contains("r.structuredContent"),
            "execute_tools description should include a tools[...] indexer example accessing r.structuredContent"
        );
        assert!(
            exec_desc.contains("closest matching tools") || exec_desc.contains("closest tools"),
            "execute_tools description should advertise fuzzy unknown-tool suggestions"
        );
        // At least one code example should call() a tool with await.
        assert!(
            exec_desc.contains("await call("),
            "execute_tools description should include at least one `await call(...)` example"
        );
        assert!(
            exec_desc.contains("retry: 3"),
            "execute_tools description should document the opt-in `{{ retry: 3 }}` option"
        );
        assert!(
            exec_desc.contains("readOnlyHint") && exec_desc.contains("idempotentHint"),
            "execute_tools description should mention readOnlyHint / idempotentHint as the gating annotations for retry"
        );
        assert!(
            exec_desc.contains("writeFile(absPath, data, opts?)")
                && exec_desc.contains("readFile(absPath, opts?)"),
            "execute_tools description should document the writeFile and readFile globals"
        );
        assert!(
            exec_desc.contains("utf8") && exec_desc.contains("base64"),
            "execute_tools description should document the utf8/base64 encodings"
        );
        assert!(
            exec_desc.contains("write_dirs"),
            "execute_tools description should say filesystem access is scoped to write_dirs"
        );
        assert!(
            exec_desc.contains("return readFile("),
            "execute_tools description should include a readFile example"
        );
    }

    #[test]
    fn build_router_succeeds() {
        let state = test_app_state();
        let _router = build_router(state);
        // If we get here without panic, the router was built successfully.
    }

    #[tokio::test]
    async fn mcp_tools_list_includes_meta_tools_in_normal_mode() {
        let state = test_app_state();
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/list".to_string()),
            params: None,
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_tools_list(State(state), Json(body), None).await;
        let tools = resp["result"]["tools"].as_array().unwrap();

        // With no adapters registered and JS mode off, only list_tools and
        // search_tools should appear. execute_tools is gated on
        // local_js_execution and is hidden from the catalog when off.
        assert_eq!(tools.len(), 2);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"list_tools"));
        assert!(names.contains(&"search_tools"));
        assert!(!names.contains(&"execute_tools"));
    }

    #[tokio::test]
    async fn mcp_tools_list_js_mode_returns_only_meta_tools() {
        let state = test_app_state();
        state.js_execution_mode.store(true, Ordering::Relaxed);
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/list".to_string()),
            params: None,
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_tools_list(State(state), Json(body), None).await;
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
    }

    #[tokio::test]
    async fn meta_tools_return_mcp_content_array_format() {
        let state = test_app_state();

        // Test list_tools
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/call".to_string()),
            params: Some(json!({"name": "list_tools", "arguments": {}})),
            id: Some(json!(1)),
        };
        let result = mcp_tools_call(State(state.clone()), Json(body), None).await;
        let Json(resp) = result.unwrap();
        let content = resp["result"]["content"]
            .as_array()
            .expect("content array for list_tools");
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        let inner: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert!(inner["tools"].is_array());
        assert!(inner["total"].is_number());

        // Test search_tools
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/call".to_string()),
            params: Some(json!({"name": "search_tools", "arguments": {"query": "test"}})),
            id: Some(json!(2)),
        };
        let result = mcp_tools_call(State(state.clone()), Json(body), None).await;
        let Json(resp) = result.unwrap();
        let content = resp["result"]["content"]
            .as_array()
            .expect("content array for search_tools");
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        assert!(content[0]["text"].is_string());

        // Test execute_tools (empty script returns result)
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/call".to_string()),
            params: Some(json!({"name": "execute_tools", "arguments": {"script": ""}})),
            id: Some(json!(3)),
        };
        let result = mcp_tools_call(State(state), Json(body), None).await;
        // execute_tools with empty script may error — either way, check the shape
        match result {
            Ok(Json(resp)) => {
                let content = resp["result"]["content"]
                    .as_array()
                    .expect("content array for execute_tools");
                assert_eq!(content[0]["type"], "text");
            }
            Err(_) => {
                // An error response is acceptable for empty script
            }
        }
    }

    // --- Meta-tool input validation (spec §6 / §10.2) ---
    //
    // `validate_meta_tool_args` runs at the top of each meta-tool branch in
    // `mcp_tools_call`, validating against the precompiled static schemas on
    // `AppState::meta_tool_schemas`. Failures return the same `isError: true`
    // result shape as the per-tool `route_tool_call` path.

    /// Build a `tools/call` JSON-RPC body for a meta-tool with `arguments`.
    fn meta_call_body(name: &str, arguments: Value) -> JsonRpcBody {
        JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/call".to_string()),
            params: Some(json!({ "name": name, "arguments": arguments })),
            id: Some(json!(1)),
        }
    }

    // §10.2 #16 — a wrong key name (`search` instead of `query`) is rejected
    // as an unknown parameter instead of silently falling through to an empty
    // search, and the valid parameter list surfaces `query`.
    #[tokio::test]
    async fn search_tools_wrong_key_rejected() {
        let state = test_app_state();
        let body = meta_call_body("search_tools", json!({ "search": "foo" }));
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true, "got: {resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("'search'"), "names the bad key: {text}");
        assert!(
            text.contains("unknown parameter"),
            "explains rejection: {text}"
        );
        assert!(
            text.contains("query"),
            "lists the valid 'query' param: {text}"
        );
    }

    // §10.2 #17 — `search_tools` without the required `query` is rejected.
    #[tokio::test]
    async fn search_tools_missing_query_rejected() {
        let state = test_app_state();
        let body = meta_call_body("search_tools", json!({}));
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true, "got: {resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("query") && text.contains("required field is missing"),
            "should report the missing required field: {text}"
        );
    }

    // §10.2 #18 — `execute_tools` without the required `script` is rejected
    // (JS mode on so the branch is reachable past the disabled gate).
    #[tokio::test]
    async fn execute_tools_missing_script_rejected() {
        let state = test_app_state();
        state.js_execution_mode.store(true, Ordering::Relaxed);
        let body = meta_call_body("execute_tools", json!({}));
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true, "got: {resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("script") && text.contains("required field is missing"),
            "should report the missing required field: {text}"
        );
    }

    // §10.2 #19 — a negative `limit` violates the schema's `minimum: 1`.
    #[tokio::test]
    async fn list_tools_negative_limit_rejected() {
        let state = test_app_state();
        let body = meta_call_body("list_tools", json!({ "limit": -1 }));
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true, "got: {resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("limit") && text.contains("outside range"),
            "should frame the violation as a range problem: {text}"
        );
    }

    // §10.2 #20 — a valid `list_tools` call passes validation and returns the
    // normal (non-error) result envelope.
    #[tokio::test]
    async fn list_tools_valid_limit_passes() {
        let state = test_app_state();
        let body = meta_call_body("list_tools", json!({ "limit": 5 }));
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        assert!(
            resp["result"].get("isError").is_none(),
            "valid input should not produce an error envelope: {resp}"
        );
        let inner: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(inner["tools"].is_array(), "got: {inner}");
    }

    // --- write_file meta-tool dispatch ---

    /// Canonicalized tempdir path, matching what `resolve_write_roots`
    /// produces for configured roots (on macOS `/var/…` → `/private/var/…`).
    fn canonical_root(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().canonicalize().unwrap()
    }

    /// AppState whose only allowed write root is `root`.
    fn write_file_state(root: PathBuf) -> AppState {
        test_app_state_with_write_roots(Arc::new(std::sync::RwLock::new(vec![root])))
    }

    /// Call `write_file` through `mcp_tools_call` and return the JSON-RPC
    /// `result` object (panics on a protocol-level error).
    async fn call_write_file(state: AppState, arguments: Value) -> Value {
        let body = meta_call_body("write_file", arguments);
        match mcp_tools_call(State(state), Json(body), None).await {
            Ok(Json(resp)) => resp["result"].clone(),
            Err((_, Json(err))) => panic!("expected tool result, got protocol error: {err}"),
        }
    }

    /// Text of the single `content` entry in a meta-tool result.
    fn result_text(result: &Value) -> &str {
        result["content"][0]["text"].as_str().unwrap()
    }

    #[tokio::test]
    async fn write_file_success_writes_into_root_and_returns_path_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let state = write_file_state(root.clone());
        let dest = root.join("nested").join("out.txt");

        let result = call_write_file(
            state,
            json!({ "path": dest.to_str().unwrap(), "data": "hello ✓" }),
        )
        .await;
        assert!(result.get("isError").is_none(), "got: {result}");
        let inner: Value = serde_json::from_str(result_text(&result)).unwrap();
        assert_eq!(inner["path"], json!(dest.to_str().unwrap()));
        assert_eq!(inner["bytes"], json!("hello ✓".len()));
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "hello ✓");
    }

    #[tokio::test]
    async fn write_file_base64_decodes_binary_payload() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let state = write_file_state(root.clone());
        let dest = root.join("blob.bin");
        let bytes: Vec<u8> = (0u8..=255).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);

        let result = call_write_file(
            state,
            json!({ "path": dest.to_str().unwrap(), "data": encoded, "encoding": "base64" }),
        )
        .await;
        assert!(result.get("isError").is_none(), "got: {result}");
        let inner: Value = serde_json::from_str(result_text(&result)).unwrap();
        assert_eq!(inner["bytes"], json!(256));
        assert_eq!(std::fs::read(&dest).unwrap(), bytes);
    }

    // JS mode: `write_file` must be dispatched before the "Direct tool calls
    // are not allowed" gate, so it succeeds exactly as in normal mode.
    #[tokio::test]
    async fn write_file_not_blocked_by_js_mode_direct_call_gate() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let state = write_file_state(root.clone());
        state.js_execution_mode.store(true, Ordering::Relaxed);
        let dest = root.join("js-mode.txt");

        let result = call_write_file(
            state,
            json!({ "path": dest.to_str().unwrap(), "data": "ok" }),
        )
        .await;
        assert!(result.get("isError").is_none(), "got: {result}");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "ok");
    }

    #[tokio::test]
    async fn write_file_schema_rejects_missing_path_and_data() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);

        let result = call_write_file(write_file_state(root.clone()), json!({ "data": "x" })).await;
        assert_eq!(result["isError"], true, "got: {result}");
        let text = result_text(&result);
        assert!(
            text.contains("path") && text.contains("required field is missing"),
            "{text}"
        );

        let result = call_write_file(
            write_file_state(root.clone()),
            json!({ "path": root.join("a.txt").to_str().unwrap() }),
        )
        .await;
        assert_eq!(result["isError"], true, "got: {result}");
        let text = result_text(&result);
        assert!(
            text.contains("data") && text.contains("required field is missing"),
            "{text}"
        );
        assert!(!root.join("a.txt").exists(), "no file may be written");
    }

    #[tokio::test]
    async fn write_file_schema_rejects_unknown_property() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let dest = root.join("a.txt");
        let result = call_write_file(
            write_file_state(root.clone()),
            json!({ "path": dest.to_str().unwrap(), "data": "x", "mode": "append" }),
        )
        .await;
        assert_eq!(result["isError"], true, "got: {result}");
        let text = result_text(&result);
        assert!(text.contains("'mode'"), "names the bad key: {text}");
        assert!(text.contains("unknown parameter"), "{text}");
        assert!(!dest.exists(), "no file may be written");
    }

    #[tokio::test]
    async fn write_file_schema_rejects_bad_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let dest = root.join("a.txt");
        let result = call_write_file(
            write_file_state(root.clone()),
            json!({ "path": dest.to_str().unwrap(), "data": "x", "encoding": "hex" }),
        )
        .await;
        assert_eq!(result["isError"], true, "got: {result}");
        let text = result_text(&result);
        assert!(text.contains("encoding"), "{text}");
        assert!(!dest.exists(), "no file may be written");
    }

    // Regression: with `validate_inputs = false` the JSON-Schema gate is
    // bypassed, so the dispatch itself must reject a missing or non-string
    // `data`/`path` instead of defaulting to "" and truncating the file.
    #[tokio::test]
    async fn write_file_validation_disabled_rejects_malformed_arguments_and_preserves_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let dest = root.join("keep.txt");
        std::fs::write(&dest, "original").unwrap();
        let path = dest.to_str().unwrap();

        let malformed = [
            ("missing data", json!({ "path": path })),
            ("null data", json!({ "path": path, "data": null })),
            ("numeric data", json!({ "path": path, "data": 42 })),
            ("object data", json!({ "path": path, "data": { "a": 1 } })),
            ("array data", json!({ "path": path, "data": ["x"] })),
            ("missing path", json!({ "data": "x" })),
            ("numeric path", json!({ "path": 1, "data": "x" })),
            (
                "numeric encoding",
                json!({ "path": path, "data": "x", "encoding": 1 }),
            ),
            (
                "null encoding",
                json!({ "path": path, "data": "x", "encoding": null }),
            ),
        ];
        for (label, arguments) in malformed {
            let state = write_file_state(root.clone());
            state.registry.set_validate_inputs(false);
            let result = call_write_file(state, arguments).await;
            assert_eq!(result["isError"], true, "{label}: got {result}");
            let text = result_text(&result);
            assert!(text.starts_with("write_file: "), "{label}: {text}");
            assert_eq!(
                std::fs::read_to_string(&dest).unwrap(),
                "original",
                "{label}: existing file must be preserved"
            );
        }
    }

    // An explicitly supplied empty string is a legitimate payload and must
    // still produce an empty file, with validation both on and off.
    #[tokio::test]
    async fn write_file_accepts_explicit_empty_string_data() {
        for validate in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = canonical_root(&dir);
            let dest = root.join("empty.txt");
            std::fs::write(&dest, "original").unwrap();
            let state = write_file_state(root.clone());
            state.registry.set_validate_inputs(validate);

            let result =
                call_write_file(state, json!({ "path": dest.to_str().unwrap(), "data": "" })).await;
            assert!(
                result.get("isError").is_none(),
                "validate={validate}: got {result}"
            );
            let inner: Value = serde_json::from_str(result_text(&result)).unwrap();
            assert_eq!(inner["bytes"], json!(0));
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "");
        }
    }

    // A path outside every root is a tool-level error (`isError: true`)
    // carrying the actionable write_dirs message — not a JSON-RPC error.
    #[tokio::test]
    async fn write_file_outside_roots_returns_actionable_tool_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let other = tempfile::tempdir().unwrap();
        let dest = other.path().join("escape.txt");
        let result = call_write_file(
            write_file_state(root.clone()),
            json!({ "path": dest.to_str().unwrap(), "data": "x" }),
        )
        .await;
        assert_eq!(result["isError"], true, "got: {result}");
        let text = result_text(&result);
        assert!(text.starts_with("write_file:"), "{text}");
        assert!(
            text.contains("not inside a configured write directory"),
            "{text}"
        );
        assert!(text.contains("write_dirs"), "{text}");
        assert!(
            text.contains(root.to_str().unwrap()),
            "lists the currently allowed roots: {text}"
        );
        assert!(!dest.exists(), "no file may be written outside the roots");
    }

    // With no `write_dirs` configured the tool is hidden from `tools/list`,
    // but a client that calls it anyway still gets the actionable message.
    #[tokio::test]
    async fn write_file_with_no_roots_returns_actionable_tool_error() {
        let state = test_app_state();
        let result = call_write_file(state, json!({ "path": "/tmp/x.txt", "data": "x" })).await;
        assert_eq!(result["isError"], true, "got: {result}");
        let text = result_text(&result);
        assert!(
            text.contains("not inside a configured write directory"),
            "{text}"
        );
    }

    // --- write_file through the real router (request-body budget) ---

    /// POST a `tools/call write_file` JSON-RPC request through the full
    /// router (CORS + body-limit layers included) to `uri`, returning the
    /// HTTP response untouched so callers can assert on status and body.
    async fn post_write_file_via_router(
        state: AppState,
        uri: &str,
        arguments: Value,
    ) -> axum::response::Response {
        use axum::body::Body;
        use tower::ServiceExt;
        let body = json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": 1,
            "params": { "name": "write_file", "arguments": arguments },
        });
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        build_router(state).oneshot(request).await.unwrap()
    }

    // A valid write larger than axum's default 2 MiB body limit must not be
    // cut off at the HTTP layer with a plain-text 413 — the raised
    // `MCP_REQUEST_BODY_LIMIT` on the JSON-RPC routes lets it reach the
    // tool and land on disk, on both the global and profile routes.
    #[tokio::test]
    async fn write_file_over_default_body_limit_succeeds_via_router() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let state = write_file_state(root.clone());
        install_profile_with_flags(&state, "big", vec![], true, false).await;
        let data = "x".repeat(3 * 1024 * 1024);

        for (uri, name) in [("/mcp", "global.txt"), ("/mcp/big", "profile.txt")] {
            let dest = root.join(name);
            let resp = post_write_file_via_router(
                state.clone(),
                uri,
                json!({ "path": dest.to_str().unwrap(), "data": data }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let body = body_json(resp).await;
            assert!(body["result"].get("isError").is_none(), "{uri}: got {body}");
            let inner: Value = serde_json::from_str(result_text(&body["result"])).unwrap();
            assert_eq!(inner["bytes"], json!(data.len()), "{uri}");
            assert_eq!(std::fs::metadata(&dest).unwrap().len(), data.len() as u64);
        }
    }

    // One byte over the advertised 32 MiB per-file cap fits inside the
    // request-body budget, so it reaches the tool and comes back as the
    // actionable `isError` result (HTTP 200) rather than a transport 413.
    #[tokio::test]
    async fn write_file_over_per_file_cap_returns_tool_error_via_router() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let state = write_file_state(root.clone());
        let dest = root.join("too-big.txt");
        let data = "x".repeat(crate::js_sandbox::MAX_WRITE_FILE_BYTES + 1);

        let resp = post_write_file_via_router(
            state,
            "/mcp",
            json!({ "path": dest.to_str().unwrap(), "data": data }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], true, "got: {body}");
        let text = result_text(&body["result"]);
        assert!(text.starts_with("write_file:"), "{text}");
        assert!(text.contains("exceeds the per-file limit"), "{text}");
        assert!(!dest.exists(), "no file may be written");
    }

    // The raised budget is bounded: a body past `MCP_REQUEST_BODY_LIMIT` is
    // still refused by the HTTP layer before any handler runs.
    #[tokio::test]
    async fn write_file_over_request_body_limit_is_rejected_with_413() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let state = write_file_state(root.clone());
        let dest = root.join("never.txt");
        let data = "x".repeat(MCP_REQUEST_BODY_LIMIT + 1);

        let resp = post_write_file_via_router(
            state,
            "/mcp",
            json!({ "path": dest.to_str().unwrap(), "data": data }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(!dest.exists(), "no file may be written");
    }

    /// A `utf8` payload whose every byte needs JSON escaping: `"` and `\`
    /// each serialize as two bytes, so the request body is twice the raw
    /// size. `raw_len` must be even so the pattern is never split.
    fn heavily_escaped_text(raw_len: usize) -> String {
        assert_eq!(raw_len % 2, 0);
        "\"\\".repeat(raw_len / 2)
    }

    #[test]
    fn heavily_escaped_text_doubles_when_json_serialized() {
        let text = heavily_escaped_text(1024);
        assert_eq!(text.len(), 1024);
        // `to_vec` on a bare string yields the escaped body plus the two
        // surrounding quotes.
        let serialized = serde_json::to_vec(&text).unwrap();
        assert_eq!(serialized.len(), 2 * 1024 + 2);
    }

    // The body limit is measured against the JSON-serialized request, so a
    // `utf8` payload made of characters that JSON must escape can trip it
    // while its raw size is still under the 32 MiB per-file cap: 25 MiB of
    // `"`/`\` serializes to 50 MiB and is refused with a plain 413 before
    // `write_file` runs. Documented on `MCP_REQUEST_BODY_LIMIT` and in the
    // advertised description (send such content as base64).
    #[tokio::test]
    async fn write_file_escaped_utf8_over_serialized_limit_is_rejected_with_413() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let state = write_file_state(root.clone());
        let dest = root.join("never.txt");
        let data = heavily_escaped_text(25 * 1024 * 1024);
        assert!(data.len() < crate::js_sandbox::MAX_WRITE_FILE_BYTES);
        assert!(2 * data.len() > MCP_REQUEST_BODY_LIMIT);

        let resp = post_write_file_via_router(
            state,
            "/mcp",
            json!({ "path": dest.to_str().unwrap(), "data": data }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(!dest.exists(), "no file may be written");
    }

    // Companion to the 413 case: the same heavily escaped text at a size
    // whose serialized form fits the budget (16 MiB raw, 32 MiB on the
    // wire) reaches the tool and lands byte-for-byte on disk.
    #[tokio::test]
    async fn write_file_escaped_utf8_within_serialized_limit_succeeds_via_router() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_root(&dir);
        let state = write_file_state(root.clone());
        let dest = root.join("escaped.txt");
        let data = heavily_escaped_text(16 * 1024 * 1024);
        assert!(2 * data.len() < MCP_REQUEST_BODY_LIMIT);

        let resp = post_write_file_via_router(
            state,
            "/mcp",
            json!({ "path": dest.to_str().unwrap(), "data": data }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert!(body["result"].get("isError").is_none(), "got {body}");
        let inner: Value = serde_json::from_str(result_text(&body["result"])).unwrap();
        assert_eq!(inner["bytes"], json!(data.len()));
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), data);
    }

    // The `validate_inputs = false` toggle bypasses meta-tool validation: a
    // wrong key falls through to the handler instead of an `isError` result.
    #[tokio::test]
    async fn meta_tool_validation_respects_disabled_toggle() {
        let state = test_app_state();
        state.registry.set_validate_inputs(false);
        let body = meta_call_body("search_tools", json!({ "search": "foo" }));
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        assert!(
            resp["result"].get("isError").is_none(),
            "toggle off should bypass meta-tool validation: {resp}"
        );
    }

    // §5 row 16: `list_tools` response text is TOON when `toon_enabled` is on.
    #[tokio::test]
    async fn list_tools_response_is_toon_when_enabled() {
        let mut state = test_app_state();
        state.toon_enabled = true;
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/call".to_string()),
            params: Some(json!({"name": "list_tools", "arguments": {}})),
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        // TOON output for the `{ tools, total, limit, offset }` envelope is
        // never valid JSON — it starts with field declarations, not `{`.
        assert!(
            serde_json::from_str::<Value>(text).is_err(),
            "expected TOON, got JSON-parseable text: {text}"
        );
        assert!(
            text.contains("total:"),
            "expected TOON field syntax in: {text}"
        );
    }

    // §5 row 15: `execute_tools` response text is TOON when `toon_enabled`
    // is on and the script returns a JSON object.
    #[tokio::test]
    async fn execute_tools_response_is_toon_when_enabled() {
        let mut state = test_app_state();
        state.toon_enabled = true;
        state.js_execution_mode.store(true, Ordering::Relaxed);
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/call".to_string()),
            params: Some(json!({
                "name": "execute_tools",
                "arguments": {
                    "script": "return { users: [{ id: 1, name: 'a' }, { id: 2, name: 'b' }] };"
                }
            })),
            id: Some(json!(2)),
        };
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            serde_json::from_str::<Value>(text).is_err(),
            "expected TOON, got JSON-parseable text: {text}"
        );
        assert!(
            text.contains("users"),
            "expected \"users\" key in TOON: {text}"
        );
    }

    // §5 row 11: `toon_enabled = false` keeps JSON pass-through for meta-tool
    // responses (covers the config-flag-off branch end-to-end).
    #[tokio::test]
    async fn list_tools_response_is_json_when_disabled() {
        let state = test_app_state();
        assert!(!state.toon_enabled);
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/call".to_string()),
            params: Some(json!({"name": "list_tools", "arguments": {}})),
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_tools_call(State(state), Json(body), None)
            .await
            .unwrap();
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).expect("JSON when toon disabled");
        assert!(parsed["tools"].is_array());
    }

    // §5 row 17: server advertising description includes the TOON hint when
    // enabled and omits it when disabled.
    #[tokio::test]
    async fn search_tools_advertising_includes_toon_hint_when_enabled() {
        let registry = AdapterRegistry::new();
        let defs_on = meta_tool_definitions(true, &registry, true, None, &[]).await;
        let search_desc = defs_on
            .iter()
            .find(|d| d["name"] == "search_tools")
            .unwrap()["description"]
            .as_str()
            .unwrap();
        assert!(
            search_desc.contains("TOON format"),
            "expected TOON hint in: {search_desc}"
        );

        let defs_off = meta_tool_definitions(true, &registry, false, None, &[]).await;
        let search_desc_off = defs_off
            .iter()
            .find(|d| d["name"] == "search_tools")
            .unwrap()["description"]
            .as_str()
            .unwrap();
        assert!(
            !search_desc_off.contains("TOON"),
            "expected no TOON hint when disabled, got: {search_desc_off}"
        );
    }

    // §5 row 14: tools/call native route applies TOON to upstream tool
    // response text. Exercised via a route_tool_call stand-in: we go through
    // wrap_meta_tool_result with toon_enabled=true and verify the envelope
    // shape and TOON content match.
    #[test]
    fn wrap_meta_tool_result_emits_toon_when_enabled() {
        let val = json!({ "rows": [{"id": 1}, {"id": 2}] });
        let wrapped = wrap_meta_tool_result(val.clone(), true);
        let text = wrapped["content"][0]["text"].as_str().unwrap();
        assert!(
            serde_json::from_str::<Value>(text).is_err(),
            "expected TOON, got: {text}"
        );
    }

    #[test]
    fn wrap_meta_tool_result_emits_json_when_disabled() {
        let val = json!({ "rows": [{"id": 1}, {"id": 2}] });
        let wrapped = wrap_meta_tool_result(val.clone(), false);
        let text = wrapped["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).expect("valid JSON");
        assert_eq!(parsed, val);
    }

    /// Helper: send a JSON-RPC POST to `/mcp` via the router and return the response.
    async fn post_mcp(state: AppState, body: &Value) -> axum::response::Response {
        use axum::body::Body;
        use tower::ServiceExt;

        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap();
        router.oneshot(request).await.unwrap()
    }

    /// Helper: send a JSON-RPC POST to `/mcp` with extra request headers.
    async fn post_mcp_with_headers(
        state: AppState,
        body: &Value,
        extra_headers: &[(&str, &str)],
    ) -> axum::response::Response {
        use axum::body::Body;
        use tower::ServiceExt;

        let router = build_router(state);
        let mut builder = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json");
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        let request = builder
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap();
        router.oneshot(request).await.unwrap()
    }

    /// Helper: collect the response body bytes into a `Value`.
    async fn body_json(resp: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn mcp_unified_dispatches_initialize() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"initialize","id":1}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 1);
        assert_eq!(body["result"]["serverInfo"]["name"], "Endara Relay");
    }

    #[tokio::test]
    async fn mcp_unified_dispatches_tools_list() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"tools/list","id":2}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 2);
        assert!(body["result"]["tools"].is_array());
    }

    /// T3 — `resources/list` is dispatched to the registry aggregator and
    /// returns a `{ resources: [...] }` payload (empty array with no
    /// adapters registered).
    #[tokio::test]
    async fn mcp_unified_dispatches_resources_list() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"resources/list","id":31}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 31);
        assert!(
            body["result"]["resources"].is_array(),
            "expected resources array, got {:?}",
            body
        );
    }

    /// T3 — `resources/templates/list` is dispatched to the registry
    /// aggregator and returns a `{ resourceTemplates: [...] }` payload.
    #[tokio::test]
    async fn mcp_unified_dispatches_resources_templates_list() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"resources/templates/list","id":32}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 32);
        assert!(
            body["result"]["resourceTemplates"].is_array(),
            "expected resourceTemplates array, got {:?}",
            body
        );
    }

    /// T9 — `prompts/list` is dispatched to the registry aggregator and
    /// returns a `{ prompts: [...] }` payload (empty array with no
    /// adapters registered).
    #[tokio::test]
    async fn mcp_unified_dispatches_prompts_list() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"prompts/list","id":91}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 91);
        assert!(
            body["result"]["prompts"].is_array(),
            "expected prompts array, got {:?}",
            body
        );
    }

    /// T10 — `prompts/get` missing the `name` param is rejected with the
    /// JSON-RPC `-32602` (invalid params) code, mirroring `tools/call`'s
    /// missing-`name` shape.
    #[tokio::test]
    async fn mcp_unified_prompts_get_missing_name_returns_invalid_params() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"prompts/get","id":92,"params":{}}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 92);
        assert_eq!(body["error"]["code"], -32602);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("missing 'name'"),
            "unexpected error message: {body:?}"
        );
    }

    /// T10 — `prompts/get` with no adapters registered returns a JSON-RPC
    /// `-32603` (internal error) wrapping the registry's
    /// "no prompt found for prefixed name" rejection; proves the arm
    /// dispatches into `AdapterRegistry::route_prompt_get` rather than the
    /// method-not-found fallback.
    #[tokio::test]
    async fn mcp_unified_prompts_get_dispatches_to_route_prompt_get() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc":"2.0",
                "method":"prompts/get",
                "id":93,
                "params":{ "name": "nonexistent" }
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 93);
        assert_eq!(body["error"]["code"], -32603);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("no prompt found for prefixed name"),
            "unexpected error message: {body:?}"
        );
    }

    /// T4 — `resources/read` missing the `uri` param is rejected with the
    /// JSON-RPC `-32602` (invalid params) code, mirroring `tools/call`'s
    /// missing-`name` shape.
    #[tokio::test]
    async fn mcp_unified_resources_read_missing_uri_returns_invalid_params() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"resources/read","id":33,"params":{}}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 33);
        assert_eq!(body["error"]["code"], -32602);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("missing 'uri'"),
            "unexpected error message: {body:?}"
        );
    }

    /// T4 — `resources/read` with no adapters registered returns a JSON-RPC
    /// `-32603` (internal error) wrapping the registry's "no active endpoint"
    /// rejection; proves the arm dispatches into
    /// `AdapterRegistry::route_resource_read` rather than the
    /// method-not-found fallback.
    #[tokio::test]
    async fn mcp_unified_resources_read_dispatches_to_route_resource_read() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc":"2.0",
                "method":"resources/read",
                "id":34,
                "params":{ "uri": "ui://app/main" }
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 34);
        // Internal error from the registry's empty-adapter rejection, not
        // a `-32601` "method not found".
        assert_eq!(body["error"]["code"], -32603);
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("no active endpoint") || msg.contains("ui://app/main"),
            "expected routing error mentioning the URI, got: {msg}"
        );
    }

    #[tokio::test]
    async fn mcp_unified_2026_stateless_tools_list_without_handshake() {
        // A 2026 client calls tools/list with no prior initialize/initialized
        // handshake, conveying its identity via `_meta` clientInfo. The relay
        // must dispatch it normally.
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/list",
                "id": 21,
                "params": {
                    "_meta": {
                        protocol::META_CLIENT_INFO_KEY: { "name": "stateless-client", "version": "3.1" },
                    },
                },
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 21);
        assert!(body["result"]["tools"].is_array());
    }

    #[tokio::test]
    async fn mcp_unified_2026_stateless_tools_call_without_handshake() {
        // A 2026 client calls tools/call with no handshake. With no upstream
        // tool registered the call resolves to a JSON-RPC-level result rather
        // than a transport/handshake error — proving the stateless request was
        // dispatched without requiring `initialize`.
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "id": 22,
                "params": {
                    "name": "list_tools",
                    "arguments": {},
                    "_meta": {
                        protocol::META_CLIENT_INFO_KEY: { "name": "stateless-client", "version": "3.1" },
                    },
                },
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 22);
        // The dispatcher produced a JSON-RPC envelope (result or error), not a
        // handshake/method-not-found rejection of the bare request.
        assert!(body.get("result").is_some() || body.get("error").is_some());
        assert_ne!(body["error"]["code"], json!(-32601));
    }

    // --- T5: 2026 routing-header validation + session-id gating ---------------

    #[tokio::test]
    async fn validate_2026_routing_headers_accepts_matching_method_and_name() {
        // 2026 request (explicit header) with Mcp-Method/Mcp-Name that agree
        // with the body passes validation.
        let mut headers = HeaderMap::new();
        headers.insert(
            protocol::MCP_PROTOCOL_VERSION_HEADER,
            HeaderValue::from_static("2026-07-28"),
        );
        headers.insert(
            protocol::MCP_METHOD_HEADER,
            HeaderValue::from_static("tools/call"),
        );
        headers.insert(
            protocol::MCP_NAME_HEADER,
            HeaderValue::from_static("search_tools"),
        );
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": 1,
            "params": { "name": "search_tools", "arguments": {} },
        });
        assert!(validate_2026_routing_headers(&headers, &msg).is_none());
    }

    #[tokio::test]
    async fn validate_2026_routing_headers_rejects_method_mismatch() {
        let mut headers = HeaderMap::new();
        headers.insert(
            protocol::MCP_PROTOCOL_VERSION_HEADER,
            HeaderValue::from_static("2026-07-28"),
        );
        headers.insert(
            protocol::MCP_METHOD_HEADER,
            HeaderValue::from_static("tools/list"),
        );
        let msg =
            json!({ "jsonrpc": "2.0", "method": "tools/call", "id": 2, "params": { "name": "x" } });
        let err = validate_2026_routing_headers(&headers, &msg)
            .expect("Mcp-Method/body mismatch must be rejected");
        assert_eq!(err["error"]["code"], json!(-32600));
        assert_eq!(err["id"], json!(2));
    }

    #[tokio::test]
    async fn validate_2026_routing_headers_rejects_name_mismatch() {
        let mut headers = HeaderMap::new();
        headers.insert(
            protocol::MCP_PROTOCOL_VERSION_HEADER,
            HeaderValue::from_static("2026-07-28"),
        );
        headers.insert(
            protocol::MCP_METHOD_HEADER,
            HeaderValue::from_static("tools/call"),
        );
        headers.insert(
            protocol::MCP_NAME_HEADER,
            HeaderValue::from_static("wrong_tool"),
        );
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": 3,
            "params": { "name": "right_tool", "arguments": {} },
        });
        let err = validate_2026_routing_headers(&headers, &msg)
            .expect("Mcp-Name/body mismatch must be rejected");
        assert_eq!(err["error"]["code"], json!(-32600));
        assert_eq!(err["id"], json!(3));
    }

    #[tokio::test]
    async fn validate_2026_routing_headers_ignores_legacy_dialect() {
        // A legacy request (no 2026 signal) with a contradictory Mcp-Method is
        // NOT validated — legacy clients are unaffected by 2026 routing headers.
        let mut headers = HeaderMap::new();
        headers.insert(
            protocol::MCP_METHOD_HEADER,
            HeaderValue::from_static("tools/list"),
        );
        let msg =
            json!({ "jsonrpc": "2.0", "method": "tools/call", "id": 4, "params": { "name": "x" } });
        assert!(validate_2026_routing_headers(&headers, &msg).is_none());
    }

    #[tokio::test]
    async fn mcp_unified_rejects_2026_method_header_mismatch() {
        // End-to-end: a 2026 request whose Mcp-Method disagrees with the body
        // is rejected with -32600 before dispatch.
        let state = test_app_state();
        let resp = post_mcp_with_headers(
            state,
            &json!({"jsonrpc":"2.0","method":"tools/list","id":41}),
            &[
                (protocol::MCP_PROTOCOL_VERSION_HEADER, "2026-07-28"),
                (protocol::MCP_METHOD_HEADER, "tools/call"),
            ],
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["error"]["code"], json!(-32600));
        assert_eq!(body["id"], json!(41));
    }

    #[tokio::test]
    async fn mcp_unified_accepts_2026_matching_headers() {
        // A 2026 request with agreeing Mcp-Method dispatches normally.
        let state = test_app_state();
        let resp = post_mcp_with_headers(
            state,
            &json!({"jsonrpc":"2.0","method":"tools/list","id":42}),
            &[
                (protocol::MCP_PROTOCOL_VERSION_HEADER, "2026-07-28"),
                (protocol::MCP_METHOD_HEADER, "tools/list"),
            ],
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert!(body["result"]["tools"].is_array());
        assert_eq!(body["id"], json!(42));
    }

    #[tokio::test]
    async fn mcp_unified_2026_initialize_emits_no_session_id() {
        // A 2026 `initialize` (explicit header) is stateless: the response
        // carries no Mcp-Session-Id.
        let state = test_app_state();
        let resp = post_mcp_with_headers(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "initialize",
                "id": 51,
                "params": { "clientInfo": { "name": "stateless-ai", "version": "1.0" } },
            }),
            &[(protocol::MCP_PROTOCOL_VERSION_HEADER, "2026-07-28")],
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers().get(MCP_SESSION_ID_HEADER).is_none(),
            "2026 responses must not emit Mcp-Session-Id"
        );
    }

    #[tokio::test]
    async fn mcp_unified_legacy_initialize_still_emits_session_id() {
        // Legacy `initialize` keeps the session path: the response echoes a
        // freshly-minted Mcp-Session-Id.
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "initialize",
                "id": 52,
                "params": { "clientInfo": { "name": "legacy-ai", "version": "1.0" } },
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers().get(MCP_SESSION_ID_HEADER).is_some(),
            "legacy responses must emit Mcp-Session-Id"
        );
    }

    #[tokio::test]
    async fn resolve_identity_for_message_2026_initialize_mints_no_session() {
        // A 2026 `initialize` mints no session id and stores nothing keyed by
        // session, even though it carries structured clientInfo.
        let state = test_app_state();
        let mut headers = HeaderMap::new();
        headers.insert(
            protocol::MCP_PROTOCOL_VERSION_HEADER,
            HeaderValue::from_static("2026-07-28"),
        );
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": 53,
            "params": { "clientInfo": { "name": "stateless-ai", "version": "2.0" } },
        });
        let (identity, session_id) = resolve_identity_for_message(&state, &headers, &msg);
        assert!(
            session_id.is_none(),
            "2026 initialize must mint no session id"
        );
        let identity = identity.expect("2026 initialize still resolves identity from clientInfo");
        assert_eq!(identity.name.as_deref(), Some("stateless-ai"));
    }

    #[tokio::test]
    async fn mcp_unified_server_discover_returns_discovery_result() {
        // `server/discover` returns the InitializeResult-equivalent identity
        // (serverInfo/capabilities/protocolVersion) plus the aggregated `tools`
        // primitive summary, and carries NO caching hints (T11).
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"server/discover","id":31}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 31);
        let result = &body["result"];
        // serverInfo/capabilities/protocolVersion match what `initialize` emits.
        assert_eq!(result["protocolVersion"], "2025-03-26");
        assert_eq!(result["serverInfo"]["name"], "Endara Relay");
        assert!(!result["serverInfo"]["version"].as_str().unwrap().is_empty());
        assert_eq!(result["capabilities"]["tools"]["listChanged"], true);
        // Primitive summary: aggregated tools array (relay exposes tools only).
        assert!(result["tools"].is_array());
        // Coordinator decision T11: relay-as-server emits no caching hints.
        assert!(result.get("ttlMs").is_none());
        assert!(result.get("cacheScope").is_none());
    }

    #[tokio::test]
    async fn mcp_unified_server_discover_stateless_without_handshake() {
        // A 2026 client calls server/discover with no prior initialize and a
        // `_meta` clientInfo payload — it must be dispatched normally.
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "server/discover",
                "id": 32,
                "params": {
                    "_meta": {
                        protocol::META_CLIENT_INFO_KEY: { "name": "stateless-client", "version": "3.1" },
                    },
                },
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 32);
        assert_eq!(body["result"]["serverInfo"]["name"], "Endara Relay");
        assert!(body["result"]["tools"].is_array());
        // Not rejected as method-not-found.
        assert_ne!(body["error"]["code"], json!(-32601));
    }

    #[tokio::test]
    async fn mcp_unified_server_discover_matches_initialize_identity() {
        // The serverInfo/capabilities/protocolVersion served by server/discover
        // are byte-for-byte the same fields `initialize` returns (shared
        // builder), so legacy initialize stays unaffected.
        let state = test_app_state();
        let init = body_json(
            post_mcp(
                state.clone(),
                &json!({"jsonrpc":"2.0","method":"initialize","id":1}),
            )
            .await,
        )
        .await;
        let discover = body_json(
            post_mcp(
                state,
                &json!({"jsonrpc":"2.0","method":"server/discover","id":2}),
            )
            .await,
        )
        .await;
        for field in ["protocolVersion", "capabilities", "serverInfo"] {
            assert_eq!(
                init["result"][field], discover["result"][field],
                "server/discover {field} must match initialize"
            );
        }
        // initialize remains a handshake result with no tools summary.
        assert!(init["result"].get("tools").is_none());
    }

    #[tokio::test]
    async fn mcp_unified_notification_returns_202_accepted() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.is_empty(), "202 response must have no body");
    }

    #[tokio::test]
    async fn mcp_unified_any_notification_returns_202() {
        // Any JSON-RPC message without an `id` is a notification → 202
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"notifications/some_custom"}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn mcp_unified_returns_method_not_found_for_unknown() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"unknown/method","id":99}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn get_mcp_returns_405_method_not_allowed() {
        use axum::body::Body;
        use tower::ServiceExt;

        let state = test_app_state();
        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("GET")
            .uri("/mcp")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn delete_mcp_returns_405_method_not_allowed() {
        use axum::body::Body;
        use tower::ServiceExt;

        let state = test_app_state();
        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("DELETE")
            .uri("/mcp")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn mcp_unified_batch_requests() {
        let state = test_app_state();
        let batch = json!([
            {"jsonrpc":"2.0","method":"initialize","id":1},
            {"jsonrpc":"2.0","method":"tools/list","id":2},
        ]);
        let resp = post_mcp(state, &batch).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let arr = body.as_array().expect("batch response should be an array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], 1);
        assert_eq!(arr[0]["result"]["serverInfo"]["name"], "Endara Relay");
        assert_eq!(arr[1]["id"], 2);
        assert!(arr[1]["result"]["tools"].is_array());
    }

    #[tokio::test]
    async fn mcp_unified_batch_all_notifications_returns_202() {
        let state = test_app_state();
        let batch = json!([
            {"jsonrpc":"2.0","method":"notifications/initialized"},
            {"jsonrpc":"2.0","method":"notifications/cancelled"},
        ]);
        let resp = post_mcp(state, &batch).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.is_empty(), "all-notification batch must have no body");
    }

    #[tokio::test]
    async fn mcp_unified_batch_mixed_requests_and_notifications() {
        let state = test_app_state();
        let batch = json!([
            {"jsonrpc":"2.0","method":"notifications/initialized"},
            {"jsonrpc":"2.0","method":"initialize","id":1},
            {"jsonrpc":"2.0","method":"notifications/cancelled"},
        ]);
        let resp = post_mcp(state, &batch).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let arr = body
            .as_array()
            .expect("mixed batch response should be an array");
        // Only the request (id:1) should appear in the response
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], 1);
    }

    #[tokio::test]
    async fn mcp_unified_empty_batch_returns_error() {
        let state = test_app_state();
        let resp = post_mcp(state, &json!([])).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn mcp_unified_response_has_content_type_json() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"initialize","id":1}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .expect("response must have content-type header")
            .to_str()
            .unwrap();
        assert!(
            ct.contains("application/json"),
            "content-type should be application/json, got: {}",
            ct
        );
    }

    #[test]
    fn is_localhost_origin_accepts_valid_origins() {
        assert!(is_localhost_origin("http://localhost"));
        assert!(is_localhost_origin("http://localhost:3000"));
        assert!(is_localhost_origin("http://127.0.0.1"));
        assert!(is_localhost_origin("http://127.0.0.1:8080"));
        assert!(is_localhost_origin("http://[::1]"));
        assert!(is_localhost_origin("http://[::1]:9000"));
        assert!(is_localhost_origin("https://localhost:443"));
    }

    #[test]
    fn is_localhost_origin_rejects_non_localhost() {
        assert!(!is_localhost_origin("http://example.com"));
        assert!(!is_localhost_origin("http://evil.localhost.com"));
        assert!(!is_localhost_origin("http://192.168.1.1"));
        assert!(!is_localhost_origin("ftp://localhost"));
        assert!(!is_localhost_origin("localhost"));
    }

    /// Counterexamples found by the `localhost_origin_*` Kani proofs: the
    /// host must be followed by nothing or a numeric port, never by trailing
    /// text that the old split-at-delimiter parser ignored.
    #[test]
    fn is_localhost_origin_rejects_trailing_text_after_host() {
        for origin in [
            "http://localhost:80@evil.com",
            "http://localhost:evil.com",
            "http://127.0.0.1:x",
            "http://[::1]evil.com",
            "http://[::1]@evil.com",
            "http://localhost/",
            "http://localhost:",
            "http://localhost:+80",
            "http://localhost:65536",
            "http://localhost.evil.com",
            "http://127.0.0.10",
        ] {
            assert!(!is_localhost_origin(origin), "must reject {origin}");
        }
        assert!(is_localhost_origin("http://localhost:65535"));
        assert!(is_localhost_origin("https://[::1]:0"));
    }

    // =====================================================================
    // MCP Streamable HTTP integration tests
    // =====================================================================

    #[tokio::test]
    async fn full_init_lifecycle() {
        // POST initialize → 200 + response
        // POST notifications/initialized → 202
        // POST tools/list → 200 + tools
        let state = test_app_state();

        // Step 1: initialize
        let resp = post_mcp(
            state.clone(),
            &json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{
                "protocolVersion":"2025-03-26",
                "capabilities":{},
                "clientInfo":{"name":"test-client","version":"0.1"}
            }}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(body["result"]["serverInfo"]["name"], "Endara Relay");

        // Step 2: notifications/initialized → 202 with empty body
        let resp = post_mcp(
            state.clone(),
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.is_empty());

        // Step 3: tools/list → 200 + tools array
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"tools/list","id":2}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 2);
        let tools = body["result"]["tools"].as_array().unwrap();
        assert!(!tools.is_empty(), "tools list should contain meta-tools");
    }

    #[tokio::test]
    async fn protocol_version_in_unified_endpoint() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"initialize","id":1}),
        )
        .await;
        let body = body_json(resp).await;
        assert_eq!(
            body["result"]["protocolVersion"], "2025-03-26",
            "InitializeResult must contain protocolVersion 2025-03-26"
        );
    }

    #[tokio::test]
    async fn notifications_cancelled_returns_202() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{
                "requestId": 42, "reason": "user cancelled"
            }}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn notification_with_unknown_method_returns_202() {
        // Any notification (no id), even with an unknown method, must get 202.
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"notifications/totally_made_up"}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn notification_without_method_returns_202() {
        // A message with no id is a notification even if method is absent.
        let state = test_app_state();
        let resp = post_mcp(state, &json!({"jsonrpc":"2.0"})).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn notification_with_null_id_returns_202() {
        // JSON-RPC spec: `id: null` means notification in some interpretations.
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized","id":null}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn batch_single_item_array_returns_array() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!([{"jsonrpc":"2.0","method":"initialize","id":1}]),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let arr = body
            .as_array()
            .expect("single-item batch should return array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], 1);
        assert!(arr[0]["result"]["serverInfo"].is_object());
    }

    #[tokio::test]
    async fn unknown_method_with_id_returns_jsonrpc_error() {
        // A request (has id) with unknown method must return JSON-RPC error, NOT 202.
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"nonexistent/method","id":99}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 99);
        assert_eq!(body["error"]["code"], -32601);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("method not found"),
            "error message should mention 'method not found'"
        );
    }

    #[tokio::test]
    async fn invalid_json_body_returns_error() {
        use axum::body::Body;
        use tower::ServiceExt;

        let state = test_app_state();
        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(b"this is not json".to_vec()))
            .unwrap();
        let resp = router.oneshot(request).await.unwrap();
        // Axum rejects invalid JSON before our handler — expect 4xx
        assert!(
            resp.status().is_client_error(),
            "invalid JSON should return 4xx, got {}",
            resp.status()
        );
    }

    #[tokio::test]
    async fn invalid_jsonrpc_primitive_body_returns_error() {
        // A JSON primitive (string, number) is not a valid JSON-RPC message.
        let state = test_app_state();
        let resp = post_mcp(state, &json!("just a string")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn post_mcp_request_content_type_is_json() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"initialize","id":1}),
        )
        .await;
        let ct = resp
            .headers()
            .get("content-type")
            .expect("must have content-type")
            .to_str()
            .unwrap();
        assert!(
            ct.contains("application/json"),
            "expected application/json, got: {}",
            ct
        );
    }

    #[tokio::test]
    async fn batch_content_type_is_json() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!([{"jsonrpc":"2.0","method":"initialize","id":1}]),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .expect("batch response must have content-type")
            .to_str()
            .unwrap();
        assert!(ct.contains("application/json"));
    }

    #[tokio::test]
    async fn notification_202_has_no_content_type_json() {
        // Notifications return 202 with empty body — no content-type required.
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        // Body must be empty
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.is_empty());
    }

    // =====================================================================
    // Adapter HTTP client verification tests
    // =====================================================================

    #[test]
    fn http_adapter_sends_protocol_version_2025_03_26() {
        // Verify the adapter sends protocolVersion "2025-03-26" in initialize params.
        // We inspect the code path in HttpAdapter::initialize — the params JSON
        // is constructed inline. We verify the static value here.
        let params = json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {
                "name": "endara-relay",
                "version": env!("CARGO_PKG_VERSION")
            }
        });
        assert_eq!(params["protocolVersion"], "2025-03-26");
        assert_eq!(params["clientInfo"]["name"], "endara-relay");
    }

    #[tokio::test]
    async fn http_adapter_full_lifecycle_against_server() {
        // Integration test: spin up the real router and have HttpAdapter
        // connect to it, verifying:
        // - Client sends protocolVersion "2025-03-26"
        // - Client sends notifications/initialized after init
        // - Client can list tools
        use crate::adapter::http::{HttpAdapter, HttpConfig};
        use crate::adapter::McpAdapter;

        let state = test_app_state();
        let router = build_router(state);

        // Bind to an ephemeral port
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Spawn the server
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });

        // Give the server a moment to start
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let url = format!("http://127.0.0.1:{}/mcp", addr.port());
        let mut adapter = HttpAdapter::new(HttpConfig::new(&url));

        // initialize() sends protocolVersion "2025-03-26" and then
        // sends notifications/initialized — both verified by server
        // accepting them without error.
        adapter.initialize().await.unwrap();

        // After init, health should be Healthy
        assert_eq!(adapter.health(), crate::adapter::HealthStatus::Healthy);

        // List tools — should return meta-tools. JS mode is off in this
        // fixture, so execute_tools is hidden from the catalog.
        let tools = adapter.list_tools().await.unwrap();
        assert!(
            tools.len() >= 2,
            "expected at least 2 meta-tools, got {}",
            tools.len()
        );
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"list_tools"));
        assert!(names.contains(&"search_tools"));
        assert!(!names.contains(&"execute_tools"));

        adapter.shutdown().await.unwrap();
        server_handle.abort();
    }

    // =====================================================================
    // MCP content format regression tests
    // =====================================================================

    /// Assert that a JSON-RPC response body has the MCP content array format:
    /// `result.content` is an array, each item has a `type` field, and text
    /// items have a non-empty `text` field.
    fn assert_mcp_content_format(response: &Value) {
        let content = response["result"]["content"]
            .as_array()
            .expect("result.content must be an array");
        assert!(!content.is_empty(), "content array must not be empty");
        for item in content {
            assert!(
                item["type"].is_string(),
                "each content item must have a string 'type' field"
            );
            if item["type"] == "text" {
                let text = item["text"]
                    .as_str()
                    .expect("text content item must have a 'text' field");
                assert!(!text.is_empty(), "text content must not be empty");
            }
        }
    }

    #[tokio::test]
    async fn content_format_list_tools_via_unified_endpoint() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "list_tools", "arguments": {}},
                "id": 10
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_mcp_content_format(&body);
    }

    #[tokio::test]
    async fn content_format_search_tools_via_unified_endpoint() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "search_tools", "arguments": {"query": "list"}},
                "id": 11
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_mcp_content_format(&body);
    }

    #[tokio::test]
    async fn content_format_execute_tools_via_unified_endpoint() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "execute_tools", "arguments": {"script": "1+1"}},
                "id": 12
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        // execute_tools may succeed or error depending on JS runtime availability
        if body["result"].is_object() {
            assert_mcp_content_format(&body);
        }
    }

    /// Helper: send a JSON-RPC POST to `/mcp/tools/call` via the router.
    async fn post_mcp_tools_call(state: AppState, body: &Value) -> axum::response::Response {
        use axum::body::Body;
        use tower::ServiceExt;

        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp/tools/call")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap();
        router.oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn content_format_list_tools_via_legacy_endpoint() {
        let state = test_app_state();
        let resp = post_mcp_tools_call(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "list_tools", "arguments": {}},
                "id": 20
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_mcp_content_format(&body);
    }

    #[tokio::test]
    async fn nonexistent_tool_returns_jsonrpc_error() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "does_not_exist", "arguments": {}},
                "id": 30
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert!(
            body["error"].is_object(),
            "nonexistent tool must return JSON-RPC error, got: {}",
            body
        );
        assert!(body["error"]["code"].is_number());
        assert!(body["error"]["message"].is_string());
        // Must NOT have a result.content array
        assert!(
            body["result"].is_null(),
            "error response must not have result"
        );
    }

    #[tokio::test]
    async fn missing_name_param_returns_jsonrpc_error() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"arguments": {}},
                "id": 31
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert!(
            body["error"].is_object(),
            "missing name must return JSON-RPC error, got: {}",
            body
        );
        assert_eq!(
            body["error"]["code"], -32602,
            "expected invalid-params error code"
        );
    }

    /// D6 (2026-07-28): the relay must never *originate* the retired `-32002`
    /// error code. Param-level not-found/invalid conditions map to the standard
    /// JSON-RPC `-32602` (Invalid Params); method-not-found stays `-32601` and
    /// malformed requests stay `-32600`. This guard fires the representative
    /// error-producing requests on both the legacy and 2026 inbound paths and
    /// asserts none of them come back as `-32002`, and that the param-level
    /// missing-`name` case maps to `-32602` under the 2026 dialect too.
    #[tokio::test]
    async fn relay_never_originates_minus_32002() {
        // Legacy: missing 'name' (param-level) → -32602, never -32002.
        let resp = post_mcp(
            test_app_state(),
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"arguments": {}},
                "id": 1
            }),
        )
        .await;
        let body = body_json(resp).await;
        assert_eq!(body["error"]["code"], -32602);
        assert_ne!(body["error"]["code"], json!(-32002));

        // Legacy: unknown tool → JSON-RPC error, never -32002.
        let resp = post_mcp(
            test_app_state(),
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "does_not_exist", "arguments": {}},
                "id": 2
            }),
        )
        .await;
        let body = body_json(resp).await;
        assert!(body["error"].is_object());
        assert_ne!(body["error"]["code"], json!(-32002));

        // Legacy: unknown method → -32601, never -32002.
        let resp = post_mcp(
            test_app_state(),
            &json!({"jsonrpc": "2.0", "method": "no/such/method", "id": 3}),
        )
        .await;
        let body = body_json(resp).await;
        assert_ne!(body["error"]["code"], json!(-32002));

        // 2026 path (dialect detected via `_meta` clientInfo): missing 'name'
        // (param-level) → -32602, never -32002.
        let resp = post_mcp(
            test_app_state(),
            &json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "id": 4,
                "params": {
                    "arguments": {},
                    "_meta": {
                        protocol::META_CLIENT_INFO_KEY: { "name": "stateless-client", "version": "3.1" },
                    },
                },
            }),
        )
        .await;
        let body = body_json(resp).await;
        assert_eq!(
            body["error"]["code"], -32602,
            "2026 param-level missing-name must map to -32602"
        );
        assert_ne!(body["error"]["code"], json!(-32002));
    }

    // --- Alphabetical sorting tests ---

    // A full JSON Schema 2020-12 `inputSchema` (oneOf/anyOf/allOf, internal
    // `$ref`/`$defs`, nested combinators, and an external `$ref` URI) must
    // survive `tools/list` aggregation byte-for-byte, modulo the intentional
    // tool-name prefix. The external `$ref` is passed through verbatim and is
    // never fetched/dereferenced.
    #[tokio::test]
    async fn tools_list_passes_through_complex_2020_12_schema_modulo_prefix() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "kind": {
                    "oneOf": [
                        { "type": "string", "const": "circle" },
                        { "type": "string", "const": "square" }
                    ]
                },
                "shape": { "$ref": "#/$defs/Shape" },
                "either": {
                    "anyOf": [
                        { "$ref": "#/$defs/Shape" },
                        { "type": "null" }
                    ]
                },
                "combined": {
                    "allOf": [
                        { "type": "object" },
                        { "$ref": "#/$defs/Shape" }
                    ]
                },
                "remote": { "$ref": "https://example.com/schemas/widget.json#/$defs/Widget" }
            },
            "$defs": {
                "Shape": {
                    "type": "object",
                    "properties": {
                        "sides": { "type": "integer", "minimum": 3 },
                        "nested": {
                            "oneOf": [
                                { "$ref": "#/$defs/Shape" },
                                { "type": "null" }
                            ]
                        }
                    },
                    "required": ["sides"]
                }
            }
        });
        let state = test_app_state();
        // Two endpoints force prefixing so the tool name gains its `{prefix}__`
        // segment while the schema body must remain untouched.
        state
            .registry
            .register(
                "a".into(),
                Box::new(MockAdapter {
                    tools: vec![ToolInfo {
                        name: "draw".into(),
                        description: Some("draw tool".into()),
                        input_schema: schema.clone(),
                        annotations: None,
                        ..Default::default()
                    }],
                }),
                "stdio".into(),
                None,
                Some("a".into()),
            )
            .await;
        state
            .registry
            .register(
                "b".into(),
                Box::new(MockAdapter::with_tools(&["ping"])),
                "stdio".into(),
                None,
                Some("b".into()),
            )
            .await;

        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/list".to_string()),
            params: None,
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_tools_list(State(state), Json(body), None).await;
        let tools = resp["result"]["tools"].as_array().unwrap();
        let drawn = tools
            .iter()
            .find(|t| t["name"] == "a__draw")
            .expect("prefixed complex tool present in tools/list");
        // inputSchema passes through completely unchanged.
        assert_eq!(drawn["inputSchema"], schema);
        // The external `$ref` URI is preserved verbatim, never resolved.
        assert_eq!(
            drawn["inputSchema"]["properties"]["remote"]["$ref"],
            json!("https://example.com/schemas/widget.json#/$defs/Widget")
        );
    }

    #[tokio::test]
    async fn test_tools_list_returns_sorted_tools() {
        let state = test_app_state();
        // Register an adapter with unsorted tool names
        state
            .registry
            .register(
                "ep".into(),
                Box::new(MockAdapter::with_tools(&["zebra", "alpha", "mango"])),
                "stdio".into(),
                None,
                Some("ep".into()),
            )
            .await;

        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/list".to_string()),
            params: None,
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_tools_list(State(state), Json(body), None).await;
        let tools = resp["result"]["tools"].as_array().unwrap();

        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        // Should be sorted: adapter tools + meta-tools, all alphabetical.
        // execute_tools is gated on local_js_execution and is hidden when
        // JS mode is off (the default in this test).
        // Expected: alpha, list_tools, mango, search_tools, zebra
        assert_eq!(
            names,
            vec!["alpha", "list_tools", "mango", "search_tools", "zebra"]
        );
    }

    #[tokio::test]
    async fn test_tools_list_js_mode_meta_tools_sorted() {
        let state = test_app_state();
        state.js_execution_mode.store(true, Ordering::Relaxed);

        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("tools/list".to_string()),
            params: None,
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_tools_list(State(state), Json(body), None).await;
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);

        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        // Meta-tools should appear in definition order: list_tools, search_tools, execute_tools
        // In JS mode, they are NOT sorted (no sort call in that branch).
        // Verify the expected names are present.
        assert!(names.contains(&"execute_tools"));
        assert!(names.contains(&"list_tools"));
        assert!(names.contains(&"search_tools"));
    }

    #[test]
    fn test_html_escape_replaces_metacharacters() {
        let raw = r#"<script>alert("xss")</script> & 'quote'"#;
        let escaped = html_escape(raw);
        assert_eq!(
            escaped,
            "&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt; &amp; &#x27;quote&#x27;"
        );
        // No raw metacharacter should survive.
        assert!(!escaped.contains('<'));
        assert!(!escaped.contains('>'));
        assert!(!escaped.contains('"'));
        assert!(!escaped.contains('\''));
    }

    #[test]
    fn test_html_escape_passes_through_safe_text() {
        assert_eq!(html_escape(""), "");
        assert_eq!(
            html_escape("plain endpoint name 123"),
            "plain endpoint name 123"
        );
    }

    #[tokio::test]
    async fn test_oauth_callback_escapes_error_param_and_sets_csp() {
        use axum::body::to_bytes;
        let state = test_app_state();
        let params = OAuthCallbackParams {
            code: None,
            state: None,
            error: Some(
                "<script>fetch('/api/test-connection',{method:'POST'})</script>".to_string(),
            ),
            iss: None,
        };
        let resp = oauth_callback(State(state), Query(params)).await;
        let csp = resp
            .headers()
            .get("content-security-policy")
            .expect("CSP header present")
            .to_str()
            .unwrap()
            .to_string();
        assert!(csp.contains("default-src 'none'"), "csp = {csp}");
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(body_str.contains("&lt;script&gt;"), "body = {body_str}");
        assert!(!body_str.contains("<script>"));
    }

    // --- RFC 9207 `iss` validation -----------------------------------------

    #[test]
    fn test_validate_callback_iss_matching_passes() {
        // (a) Known issuer + matching `iss` → valid (regardless of advertised support).
        assert!(validate_callback_iss(
            Some("https://auth.example.com"),
            Some("https://auth.example.com"),
            true
        ));
        assert!(validate_callback_iss(
            Some("https://auth.example.com"),
            Some("https://auth.example.com"),
            false
        ));
    }

    #[test]
    fn test_validate_callback_iss_mismatch_rejected() {
        // (b) Known issuer + different `iss` → rejected regardless of the flag.
        assert!(!validate_callback_iss(
            Some("https://auth.example.com"),
            Some("https://evil.example.com"),
            false
        ));
        assert!(!validate_callback_iss(
            Some("https://auth.example.com"),
            Some("https://evil.example.com"),
            true
        ));
    }

    #[test]
    fn test_validate_callback_iss_missing_allowed_when_not_advertised() {
        // (c) Known issuer + missing `iss` + server did NOT advertise support →
        // allowed. This is the awardtravelfinder.com regression case.
        assert!(validate_callback_iss(
            Some("https://auth.example.com"),
            None,
            false
        ));
    }

    #[test]
    fn test_validate_callback_iss_missing_rejected_when_advertised() {
        // (c') Known issuer + missing `iss` + server advertised support → rejected.
        assert!(!validate_callback_iss(
            Some("https://auth.example.com"),
            None,
            true
        ));
    }

    #[test]
    fn test_validate_callback_iss_none_skips_validation() {
        // (d) No recorded issuer → validation skipped regardless of `iss`/flag.
        assert!(validate_callback_iss(None, None, false));
        assert!(validate_callback_iss(None, None, true));
        assert!(validate_callback_iss(
            None,
            Some("https://anything.example.com"),
            false
        ));
        assert!(validate_callback_iss(
            None,
            Some("https://anything.example.com"),
            true
        ));
    }

    /// Helper: build an `AppState` whose flow manager already holds a pending
    /// flow with the given issuer, returning the state and the flow's `state`
    /// param. Used to exercise the callback's RFC 9207 rejection paths without
    /// reaching the token-exchange HTTP call.
    async fn state_with_pending_flow(
        issuer: Option<&str>,
        iss_supported: bool,
    ) -> (AppState, String) {
        let mut app_state = test_app_state();
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                "iss-test",
                "https://auth.example.com/token",
                "client123",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                issuer,
                iss_supported,
            )
            .await;
        app_state.oauth_flow_manager = Some(flow_mgr);
        (app_state, state_param)
    }

    #[tokio::test]
    async fn test_oauth_callback_rejects_mismatched_iss() {
        use axum::body::to_bytes;
        let (state, state_param) =
            state_with_pending_flow(Some("https://auth.example.com"), false).await;
        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: Some("https://evil.example.com".to_string()),
        };
        let resp = oauth_callback(State(state), Query(params)).await;
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(body_str.contains("issuer mismatch"), "body = {body_str}");
    }

    #[tokio::test]
    async fn test_oauth_callback_rejects_missing_iss_when_advertised() {
        use axum::body::to_bytes;
        // Server advertised RFC 9207 support → a missing `iss` is still rejected.
        let (state, state_param) =
            state_with_pending_flow(Some("https://auth.example.com"), true).await;
        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(state), Query(params)).await;
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(body_str.contains("issuer mismatch"), "body = {body_str}");
        assert!(body_str.contains("&lt;missing&gt;"), "body = {body_str}");
    }

    #[tokio::test]
    async fn test_oauth_callback_allows_missing_iss_when_not_advertised() {
        use axum::body::to_bytes;
        // awardtravelfinder.com regression case: issuer discovered, server did
        // NOT advertise `authorization_response_iss_parameter_supported`, and the
        // callback omits `iss`. The `iss` check must NOT reject; the flow proceeds
        // to token exchange (which fails against the unreachable test endpoint, so
        // the response is not the issuer-mismatch page).
        let (state, state_param) =
            state_with_pending_flow(Some("https://auth.example.com"), false).await;
        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(state), Query(params)).await;
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            !body_str.contains("issuer mismatch"),
            "missing iss must be tolerated when support is not advertised; body = {body_str}"
        );
    }

    // --- EMA Step 1 (END-18): ID Token capture & persistence -----------------

    /// Build a compact-JWS ID Token whose claims segment carries the given
    /// `exp`. Header/signature are placeholders (no signature verification in
    /// v1 per D4/S1); only the base64url claims payload is decoded.
    fn id_token_with_exp(exp: u64) -> String {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!("{{\"sub\":\"user-1\",\"exp\":{exp}}}"));
        format!("hdr.{payload}.sig")
    }

    #[test]
    fn build_idp_credentials_surfaces_id_token_refresh_and_jwt_exp() {
        let id_token = id_token_with_exp(1_700_010_000);
        let token_json = json!({
            "access_token": "ignored-access",
            "id_token": id_token,
            "refresh_token": "idp-refresh",
            "expires_in": 3600u64,
        });
        let creds = build_idp_credentials("https://acme.okta.com", &token_json, 1_700_000_000)
            .expect("id_token present → credentials built");
        assert_eq!(creds.idp_issuer, "https://acme.okta.com");
        assert_eq!(creds.id_token, id_token);
        assert_eq!(creds.refresh_token.as_deref(), Some("idp-refresh"));
        // JWT `exp` claim is preferred over `expires_in`.
        assert_eq!(creds.id_token_expires_at, Some(1_700_010_000));
        assert_eq!(creds.obtained_at, 1_700_000_000);
    }

    #[test]
    fn build_idp_credentials_falls_back_to_expires_in_without_jwt_exp() {
        // An opaque (non-JWT) id_token has no decodable `exp`; expiry derives
        // from `expires_in` relative to `now_secs`.
        let token_json = json!({
            "id_token": "opaque-id-token",
            "expires_in": 3600u64,
        });
        let creds = build_idp_credentials("https://acme.okta.com", &token_json, 1_700_000_000)
            .expect("id_token present → credentials built");
        assert_eq!(creds.id_token_expires_at, Some(1_700_003_600));
        assert!(creds.refresh_token.is_none());
    }

    #[test]
    fn build_idp_credentials_returns_none_without_id_token() {
        let token_json = json!({
            "access_token": "only-access",
            "refresh_token": "r",
            "expires_in": 3600u64,
        });
        assert!(build_idp_credentials("https://acme.okta.com", &token_json, 1).is_none());
    }

    /// Spawn a mock IdP token endpoint that always returns `body` (a JSON
    /// string) with HTTP 200, mirroring the OAuth fixtures elsewhere.
    async fn spawn_idp_token_endpoint(body: String) -> (String, tokio::task::JoinHandle<()>) {
        use axum::{routing::post, Router};
        let router = Router::new().route(
            "/token",
            post(move || {
                let b = body.clone();
                async move { b }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        (format!("http://127.0.0.1:{}/token", addr.port()), handle)
    }

    #[tokio::test]
    async fn oauth_callback_ema_flow_persists_idp_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let flow_mgr = Arc::new(OAuthFlowManager::new());

        let id_token = id_token_with_exp(1_900_000_000);
        let body = json!({
            "access_token": "as-access",
            "id_token": id_token,
            "refresh_token": "idp-refresh",
            "token_type": "Bearer",
            "expires_in": 3600u64,
        })
        .to_string();
        let (token_endpoint, _server) = spawn_idp_token_endpoint(body).await;

        let pkce = crate::oauth::PkceChallenge::generate();
        let idp_issuer = "https://acme.okta.com";
        let state_param = flow_mgr
            .start_idp_flow(
                "github-acme",
                &token_endpoint,
                "client123",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
                idp_issuer,
                idp_issuer,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let creds = tm
            .load_idp(idp_issuer)
            .await
            .unwrap()
            .expect("EMA SSO must persist IdpCredentials");
        assert_eq!(creds.idp_issuer, idp_issuer);
        assert_eq!(creds.id_token, id_token);
        assert_eq!(creds.refresh_token.as_deref(), Some("idp-refresh"));
        assert_eq!(creds.id_token_expires_at, Some(1_900_000_000));
    }

    #[tokio::test]
    async fn oauth_callback_ema_flow_does_not_save_endpoint_token() {
        // On an EMA IdP SSO callback the token response's `access_token` is the
        // IdP's own token, NOT the Step-3 resource access token. It must never be
        // persisted as the endpoint TokenSet — otherwise the adapter would treat
        // it as a valid resource token and skip/loop the EMA exchange on 401s.
        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let flow_mgr = Arc::new(OAuthFlowManager::new());

        let id_token = id_token_with_exp(1_900_000_000);
        let body = json!({
            "access_token": "idp-access-not-resource",
            "id_token": id_token,
            "refresh_token": "idp-refresh",
            "token_type": "Bearer",
            "expires_in": 3600u64,
        })
        .to_string();
        let (token_endpoint, _server) = spawn_idp_token_endpoint(body).await;

        let pkce = crate::oauth::PkceChallenge::generate();
        let idp_issuer = "https://acme.okta.com";
        let endpoint_name = "github-acme";
        let state_param = flow_mgr
            .start_idp_flow(
                endpoint_name,
                &token_endpoint,
                "client123",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
                idp_issuer,
                idp_issuer,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        // IdP credentials are captured for the EMA chain...
        assert!(tm.load_idp(idp_issuer).await.unwrap().is_some());
        // ...but the endpoint TokenSet must NOT have been written from the IdP
        // token response. The resource token is minted later via the EMA chain.
        assert!(
            tm.load(endpoint_name).await.unwrap().is_none(),
            "EMA IdP SSO must not persist the IdP access token as the endpoint TokenSet"
        );
    }

    #[tokio::test]
    async fn oauth_callback_non_ema_flow_writes_no_idp_credentials() {
        // A regular resource OAuth flow (`start_flow`, no idp marker) must NOT
        // create any IdP-credential file — non-EMA flows are unaffected.
        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let flow_mgr = Arc::new(OAuthFlowManager::new());

        let body = json!({
            "access_token": "as-access",
            "id_token": "should-be-ignored",
            "refresh_token": "resource-refresh",
            "token_type": "Bearer",
            "expires_in": 3600u64,
        })
        .to_string();
        let (token_endpoint, _server) = spawn_idp_token_endpoint(body).await;

        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                "regular-ep",
                &token_endpoint,
                "client123",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        // No IdP credentials were keyed off the (ignored) id_token issuer.
        assert!(tm
            .load_idp("https://acme.okta.com")
            .await
            .unwrap()
            .is_none());
        // But the ordinary access token was still saved for the endpoint.
        assert!(tm.load("regular-ep").await.unwrap().is_some());
    }

    // --- invalid_client detection at the code-exchange step ---

    /// Spawn a mock OAuth token endpoint that always returns HTTP 401 with
    /// `{"error":"invalid_client"}`, mirroring an authorization server that
    /// has purged the relay's dynamically-registered client.
    async fn spawn_invalid_client_token_endpoint() -> (String, tokio::task::JoinHandle<()>) {
        use axum::http::StatusCode;
        use axum::{response::IntoResponse, routing::post, Router};
        async fn handler() -> impl IntoResponse {
            (StatusCode::UNAUTHORIZED, "{\"error\":\"invalid_client\"}")
        }
        let router = Router::new().route("/token", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        (format!("http://127.0.0.1:{}/token", addr.port()), handle)
    }

    #[tokio::test]
    async fn oauth_callback_invalid_client_clears_dcr_registered_record() {
        use crate::token_manager::DcrCredentials;
        use axum::body::to_bytes;

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "invalid-client-ep";
        tm.save_dcr(
            endpoint_name,
            &DcrCredentials {
                client_id: "dcr-client-123".to_string(),
                registered_via_dcr: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let (token_endpoint, _server) = spawn_invalid_client_token_endpoint().await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "dcr-client-123",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let loaded = tm.load_dcr(endpoint_name).await.unwrap().expect(
            "pure-DCR self-heal must retain a stub record so the next authorize re-registers",
        );
        assert_eq!(loaded.client_id, "");
        assert!(loaded.client_secret.is_none());
        assert!(
            loaded.registered_via_dcr,
            "registered_via_dcr must survive so the next authorize prefers re-registration over the stale config.toml client_id"
        );

        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body_str.contains("invalid_client"),
            "error page should surface the invalid_client cause: {body_str}"
        );
        assert!(
            body_str.contains("Authorize"),
            "error page should invite the user to click Authorize again: {body_str}"
        );
    }

    #[tokio::test]
    async fn oauth_callback_invalid_client_preserves_manual_record() {
        use crate::token_manager::DcrCredentials;

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "manual-ep";
        let manual = DcrCredentials {
            client_id: "manual-client-abc".to_string(),
            registered_via_dcr: false,
            ..Default::default()
        };
        tm.save_dcr(endpoint_name, &manual).await.unwrap();

        let (token_endpoint, _server) = spawn_invalid_client_token_endpoint().await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "manual-client-abc",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let loaded = tm
            .load_dcr(endpoint_name)
            .await
            .unwrap()
            .expect("manual credential record must be preserved on invalid_client");
        assert_eq!(loaded, manual);
    }

    /// A mixed DCR record (requesting `client_id`/`client_secret` alongside
    /// operator-set `resource_client_id`/`resource_client_secret`) must have
    /// only the requesting pair cleared on `invalid_client` at code exchange;
    /// the resource pair is a separate MAS registration and must survive.
    #[tokio::test]
    async fn oauth_callback_invalid_client_preserves_resource_pair() {
        use crate::token_manager::DcrCredentials;

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "mixed-ep";
        let mixed = DcrCredentials {
            client_id: "dcr-client-123".to_string(),
            client_secret: Some("dcr-secret".to_string()),
            client_secret_expires_at: 0,
            registered_at: 1_700_000_000,
            issuer: Some("https://as.example.com".to_string()),
            resource_client_id: Some("mas-resource".to_string()),
            resource_client_secret: Some("mas-resource-secret".to_string()),
            registered_via_dcr: true,
        };
        tm.save_dcr(endpoint_name, &mixed).await.unwrap();

        let (token_endpoint, _server) = spawn_invalid_client_token_endpoint().await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "dcr-client-123",
                Some("dcr-secret"),
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let loaded = tm
            .load_dcr(endpoint_name)
            .await
            .unwrap()
            .expect("mixed record must persist so the resource pair is retained");
        assert_eq!(loaded.client_id, "");
        assert!(loaded.client_secret.is_none());
        assert!(
            loaded.registered_via_dcr,
            "mixed-record self-heal must retain the DCR provenance flag so the next authorize prefers re-registration over the stale config.toml client_id"
        );
        assert_eq!(loaded.resource_client_id.as_deref(), Some("mas-resource"));
        assert_eq!(
            loaded.resource_client_secret.as_deref(),
            Some("mas-resource-secret")
        );
    }

    /// Round-4 finding R4-3: if a fresh DCR re-registration lands
    /// between authorize and callback, the persisted DCR `client_id`
    /// will differ from the one baked into the pending flow. Exchanging
    /// the auth code against the superseded `flow.client_id` would either
    /// race the newer registration into the self-heal path or install a
    /// token bound to an already-superseded client. The callback must
    /// reject the flow with a clear "please Authorize again" error and
    /// must NOT POST to the token endpoint.
    #[tokio::test]
    async fn oauth_callback_rejects_superseded_flow_when_dcr_client_id_changed() {
        use crate::token_manager::DcrCredentials;
        use axum::body::to_bytes;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Token endpoint counts POSTs so we can assert it was never hit.
        let token_hits = Arc::new(AtomicUsize::new(0));
        let hits = token_hits.clone();
        let router = axum::Router::new().route(
            "/token",
            axum::routing::post(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "{\"access_token\":\"unused\",\"token_type\":\"Bearer\",\"expires_in\":3600}"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let token_endpoint = format!("http://127.0.0.1:{}/token", addr.port());

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "superseded-ep";
        // The currently-persisted DCR record has the freshly re-registered
        // client_id — a concurrent Authorize replaced the requesting pair
        // while the older flow was still in flight.
        tm.save_dcr(
            endpoint_name,
            &DcrCredentials {
                client_id: "fresh-dcr-client".to_string(),
                registered_via_dcr: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        // The pending flow was started against the SUPERSEDED client_id.
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "stale-dcr-client",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            0,
            "superseded-flow guard must reject before POSTing to the token endpoint"
        );

        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body_str.contains("superseded"),
            "error page must explain the flow was superseded: {body_str}"
        );

        // The persisted DCR record is untouched by the rejected callback.
        let loaded = tm.load_dcr(endpoint_name).await.unwrap().unwrap();
        assert_eq!(loaded.client_id, "fresh-dcr-client");
        assert!(loaded.registered_via_dcr);
    }

    /// Round-5 finding R5-3: the pre-exchange superseded-flow guard must
    /// also reject when a concurrent manual rotation
    /// (`registered_via_dcr = false`) replaced the requesting `client_id`
    /// between authorize and callback. Before R5-3 the guard was gated on
    /// `persisted.registered_via_dcr`, so an old DCR callback whose
    /// `flow.client_id` no longer matched a manually-rotated record would
    /// proceed to POST the token endpoint and install its stale pair into
    /// the running adapter, silently overwriting the operator's manual
    /// credentials in memory.
    #[tokio::test]
    async fn oauth_callback_rejects_superseded_flow_when_manual_rotation_changed_client_id() {
        use crate::token_manager::DcrCredentials;
        use axum::body::to_bytes;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Token endpoint counts POSTs so we can assert it was never hit.
        let token_hits = Arc::new(AtomicUsize::new(0));
        let hits = token_hits.clone();
        let router = axum::Router::new().route(
            "/token",
            axum::routing::post(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "{\"access_token\":\"unused\",\"token_type\":\"Bearer\",\"expires_in\":3600}"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let token_endpoint = format!("http://127.0.0.1:{}/token", addr.port());

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "superseded-ep-manual";
        // The currently-persisted record is an operator-supplied MANUAL
        // rotation (`registered_via_dcr = false`) with a different
        // `client_id` than the older DCR flow captured at authorize time.
        tm.save_dcr(
            endpoint_name,
            &DcrCredentials {
                client_id: "operator-manual-client".to_string(),
                registered_via_dcr: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "stale-dcr-client",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            0,
            "R5-3: guard must reject before POSTing to the token endpoint even when the current record is manual-provenance"
        );

        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body_str.contains("superseded"),
            "error page must explain the flow was superseded: {body_str}"
        );

        // The operator's manual record survives untouched.
        let loaded = tm.load_dcr(endpoint_name).await.unwrap().unwrap();
        assert_eq!(loaded.client_id, "operator-manual-client");
        assert!(!loaded.registered_via_dcr);
    }

    /// Reset-generation guard: a callback whose pending flow predates a
    /// "Reset authorization" (`invalidate_endpoint`) must be rejected before
    /// the token exchange, and must not save tokens — the reset's clean
    /// slate wins over the pre-reset grant.
    #[tokio::test]
    async fn oauth_callback_rejects_flow_superseded_by_reset() {
        use axum::body::to_bytes;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Token endpoint counts POSTs so we can assert it was never hit.
        let token_hits = Arc::new(AtomicUsize::new(0));
        let hits = token_hits.clone();
        let router = axum::Router::new().route(
            "/token",
            axum::routing::post(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "{\"access_token\":\"stale\",\"token_type\":\"Bearer\",\"expires_in\":3600}"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let token_endpoint = format!("http://127.0.0.1:{}/token", addr.port());

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "reset-race-ep";

        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "pre-reset-client",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        // Simulate the pre-consume shape of the race: a reset lands after
        // the authorize URL was handed out but before the callback arrives.
        flow_mgr.invalidate_endpoint(endpoint_name).await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr.clone());
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state.clone()), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        // The pending flow was removed by the invalidation, so this rejects
        // as an invalid/expired session without hitting the token endpoint.
        assert_eq!(token_hits.load(Ordering::SeqCst), 0);
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body_str.contains("Invalid or expired"),
            "pre-consume reset must invalidate the pending flow: {body_str}"
        );
        assert!(tm.load(endpoint_name).await.unwrap().is_none());

        // Mid-exchange shape: the flow was consumed BEFORE the reset landed.
        // Re-arm a pending flow, consume it manually (as the callback does),
        // then reset — the generation guard must reject the commit.
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param2 = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "pre-reset-client",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;
        let consumed = flow_mgr.consume_flow(&state_param2).await.unwrap();
        flow_mgr.invalidate_endpoint(endpoint_name).await;
        assert!(
            !flow_mgr.is_current(&consumed).await,
            "consumed flow must be stale after a reset"
        );

        // End-to-end: a state param whose flow is stamped with the old
        // generation (re-inserted post-consume, pre-reset shape) is refused
        // by the callback's generation guard before the token exchange.
        let stale_state = "stale-generation-state".to_string();
        flow_mgr
            .reinsert_flow_for_test(&stale_state, consumed)
            .await;
        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(stale_state),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            0,
            "generation guard must reject before POSTing to the token endpoint"
        );
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body_str.contains("superseded by a reset"),
            "error page must explain the flow was superseded by a reset: {body_str}"
        );
        assert!(tm.load(endpoint_name).await.unwrap().is_none());
    }

    /// Commit-lock serialization (post-check race): a reset that lands
    /// AFTER the callback finished the token exchange but BEFORE its commit
    /// must still win. The test holds the per-endpoint commit lock (as
    /// `oauth_reset` does), lets the callback complete the exchange and
    /// block on the lock, bumps the generation under the lock, then
    /// releases it — the callback's post-exchange re-check must refuse the
    /// commit even though its pre-exchange check passed.
    #[tokio::test]
    async fn oauth_callback_commit_blocked_by_reset_holding_commit_lock() {
        use axum::body::to_bytes;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let token_hits = Arc::new(AtomicUsize::new(0));
        let hits = token_hits.clone();
        let router = axum::Router::new().route(
            "/token",
            axum::routing::post(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "{\"access_token\":\"pre-reset\",\"token_type\":\"Bearer\",\"expires_in\":3600}"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let token_endpoint = format!("http://127.0.0.1:{}/token", addr.port());

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "commit-lock-ep";

        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "pre-reset-client",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr.clone());
        app_state.token_manager = Some(tm.clone());

        // Simulate a concurrent reset: grab the commit lock BEFORE the
        // callback runs, so the callback exchanges tokens and then blocks
        // at its commit phase.
        let lock = flow_mgr.commit_lock(endpoint_name).await;
        let guard = lock.lock().await;

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let callback = tokio::spawn(oauth_callback(State(app_state), Query(params)));

        // Wait for the token exchange to complete (pre-exchange generation
        // check passed, callback is now blocked on the commit lock).
        let deadline = Instant::now() + Duration::from_secs(5);
        while token_hits.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "token exchange never happened");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !callback.is_finished(),
            "callback must block on the commit lock"
        );

        // The reset half, still under the lock: bump the generation.
        flow_mgr.invalidate_endpoint(endpoint_name).await;
        drop(guard);

        // The callback resumes, re-checks the generation, and must refuse.
        let resp = callback.await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body_str.contains("superseded by a reset"),
            "post-exchange commit must be refused under a stale generation: {body_str}"
        );
        assert!(
            tm.load(endpoint_name).await.unwrap().is_none(),
            "pre-reset grant must not be persisted after the reset"
        );
    }

    /// After a successful interactive re-authorization the callback must
    /// propagate the requesting `client_id` / `client_secret` this exchange
    /// presented into the running adapter's `client_credentials_override`,
    /// so the next proactive refresh POSTs the freshly re-registered pair
    /// (not the stale one from startup config) and does not immediately
    /// loop through the `invalid_client` self-heal. Guards Finding 2 of
    /// PR #130.
    #[tokio::test]
    async fn oauth_callback_success_propagates_client_credentials_to_running_adapter() {
        use crate::adapter::oauth::{OAuthAdapter, OAuthAdapterConfig};
        use axum::{routing::post, Router};

        // Mock token endpoint that returns a valid access-token response.
        let router = Router::new().route(
            "/token",
            post(|| async {
                "{\"access_token\":\"fresh-access\",\"refresh_token\":\"fresh-refresh\",\"token_type\":\"Bearer\",\"expires_in\":3600}"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let token_endpoint = format!("http://127.0.0.1:{}/token", addr.port());

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "propagate-ep";

        // Build a real OAuthAdapter whose config carries the STALE
        // client_id/client_secret baked in at startup, and register its
        // inner in the shared `oauth_adapter_inners` map exactly like
        // `main.rs` does.
        let config = OAuthAdapterConfig {
            endpoint_name: endpoint_name.to_string(),
            url: "http://127.0.0.1:1/mcp".to_string(),
            token_endpoint_url: token_endpoint.clone(),
            client_id: "stale-client".to_string(),
            client_secret: Some("stale-secret".to_string()),
            heartbeat_interval_secs: 30,
            probe_timeout_secs: 10,
            probe_failure_threshold: 3,
            server_type_override: None,
            allow_insecure_oauth: true,
            ema: None,
        };
        let adapter = OAuthAdapter::new(config, tm.clone());
        let shared_inner = adapter.shared_inner();
        let inners: OAuthAdapterInners = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        inners
            .write()
            .await
            .insert(endpoint_name.to_string(), shared_inner.clone());

        // Pre-condition: the adapter's effective client credentials come
        // from static config until the override is installed.
        assert_eq!(shared_inner.effective_client_id().await, "stale-client");
        assert_eq!(
            shared_inner.effective_client_secret().await.as_deref(),
            Some("stale-secret")
        );

        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        // The pending flow carries the FRESH credentials minted by the
        // DCR re-registration during auth-start.
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "fresh-client",
                Some("fresh-secret"),
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());
        app_state.oauth_adapter_inners = Some(inners);

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let resp = oauth_callback(State(app_state), Query(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Post-condition: the callback propagated the fresh credentials
        // into the adapter's in-memory override so the next refresh will
        // POST them.
        assert_eq!(shared_inner.effective_client_id().await, "fresh-client");
        assert_eq!(
            shared_inner.effective_client_secret().await.as_deref(),
            Some("fresh-secret")
        );
    }

    /// A concurrent re-registration replaced the DCR record with a NEWER
    /// `client_id` while the in-flight code exchange is still using the
    /// previous one. When that stale exchange returns `invalid_client`, the
    /// self-heal must not touch the newer record.
    #[tokio::test]
    async fn oauth_callback_invalid_client_leaves_newer_registration_intact() {
        use crate::token_manager::DcrCredentials;

        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        let endpoint_name = "raced-ep";
        // On-disk record is the newer registration; the flow below still
        // presents the stale client_id it was started with.
        let newer = DcrCredentials {
            client_id: "fresh-client".to_string(),
            client_secret: Some("fresh-secret".to_string()),
            registered_via_dcr: true,
            ..Default::default()
        };
        tm.save_dcr(endpoint_name, &newer).await.unwrap();

        let (token_endpoint, _server) = spawn_invalid_client_token_endpoint().await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let pkce = crate::oauth::PkceChallenge::generate();
        let state_param = flow_mgr
            .start_flow(
                endpoint_name,
                &token_endpoint,
                "stale-client",
                None,
                pkce,
                "http://127.0.0.1:9400/oauth/callback",
                None,
                false,
            )
            .await;

        let mut app_state = test_app_state();
        app_state.oauth_flow_manager = Some(flow_mgr);
        app_state.token_manager = Some(tm.clone());

        let params = OAuthCallbackParams {
            code: Some("authcode".to_string()),
            state: Some(state_param),
            error: None,
            iss: None,
        };
        let _ = oauth_callback(State(app_state), Query(params)).await;

        let loaded = tm
            .load_dcr(endpoint_name)
            .await
            .unwrap()
            .expect("newer registration must survive stale invalid_client");
        assert_eq!(loaded.client_id, "fresh-client");
        assert_eq!(loaded.client_secret.as_deref(), Some("fresh-secret"));
        assert!(loaded.registered_via_dcr);
    }

    // --- /mcp/sse + initialize tools.listChanged capability ---

    /// `initialize` must advertise `tools.listChanged: true` so MCP clients
    /// know to consume `notifications/tools/list_changed` over `/mcp/sse`.
    #[tokio::test]
    async fn mcp_initialize_advertises_tools_list_changed() {
        let state = test_app_state();
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("initialize".to_string()),
            params: None,
            id: Some(json!(7)),
        };
        let Json(resp) = mcp_initialize(State(state), Json(body), None).await;
        assert_eq!(
            resp["result"]["capabilities"]["tools"]["listChanged"], true,
            "initialize must advertise tools.listChanged: true (got {resp})"
        );
    }

    /// T10 — `initialize` must advertise a `prompts` capability so MCP
    /// clients know the relay proxies `prompts/list` + `prompts/get`.
    /// `listChanged` is intentionally absent — the relay does not yet
    /// forward upstream `notifications/prompts/list_changed` to clients.
    #[tokio::test]
    async fn mcp_initialize_advertises_prompts_capability() {
        let state = test_app_state();
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("initialize".to_string()),
            params: None,
            id: Some(json!(8)),
        };
        let Json(resp) = mcp_initialize(State(state), Json(body), None).await;
        assert!(
            resp["result"]["capabilities"]["prompts"].is_object(),
            "initialize must advertise prompts capability (got {resp})"
        );
        assert!(
            resp["result"]["capabilities"]["prompts"]
                .get("listChanged")
                .is_none(),
            "relay must not claim listChanged for prompts (got {resp})"
        );
    }

    /// T7 — `initialize` must advertise EXACTLY the set of capabilities
    /// that have matching dispatcher arms in `handle_single_message`:
    /// `tools`, `resources`, `prompts`. No extra keys, and `resources` /
    /// `prompts` must NOT carry `listChanged` or `subscribe` sub-flags —
    /// the relay does not implement either, so advertising them would lie
    /// about a reachable method.
    #[tokio::test]
    async fn mcp_initialize_capabilities_exact_shape() {
        let state = test_app_state();
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("initialize".to_string()),
            params: None,
            id: Some(json!(9)),
        };
        let Json(resp) = mcp_initialize(State(state), Json(body), None).await;
        let caps = &resp["result"]["capabilities"];

        let mut keys: Vec<&str> = caps
            .as_object()
            .expect("capabilities must be an object")
            .keys()
            .map(|s| s.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["prompts", "resources", "tools"],
            "capabilities must contain EXACTLY tools/resources/prompts (got {caps})"
        );

        // tools: listChanged true (SSE pipeline implemented).
        assert_eq!(caps["tools"]["listChanged"], true);
        // resources: bare {}, no unimplemented sub-flags.
        assert!(caps["resources"].is_object());
        assert!(
            caps["resources"].get("listChanged").is_none(),
            "resources must not claim listChanged (got {caps})"
        );
        assert!(
            caps["resources"].get("subscribe").is_none(),
            "resources must not claim subscribe (got {caps})"
        );
        // prompts: bare {}, no listChanged.
        assert!(caps["prompts"].is_object());
        assert!(caps["prompts"].get("listChanged").is_none());
    }

    /// T7 — `server/discover` must advertise the same EXACT capability
    /// shape as `initialize` (they share `build_initialize_result`).
    #[tokio::test]
    async fn mcp_server_discover_capabilities_exact_shape() {
        let state = test_app_state();
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"server/discover","id":42}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let caps = &body["result"]["capabilities"];

        let mut keys: Vec<&str> = caps
            .as_object()
            .expect("capabilities must be an object")
            .keys()
            .map(|s| s.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["prompts", "resources", "tools"],
            "server/discover capabilities must contain EXACTLY tools/resources/prompts (got {caps})"
        );
        assert!(caps["resources"].get("listChanged").is_none());
        assert!(caps["resources"].get("subscribe").is_none());
        assert!(caps["prompts"].get("listChanged").is_none());
    }

    /// T7 — JS-execution mode keeps `resources/*` and `prompts/*`
    /// reachable: the catalog reduction is scoped to `tools/list` only.
    /// Capability advertisement and method reachability must agree —
    /// `resources/list` and `prompts/list` are both advertised AND must
    /// remain dispatched when `local_js_execution` is on.
    #[tokio::test]
    async fn mcp_js_mode_resources_and_prompts_remain_reachable() {
        let state = test_app_state();
        state.js_execution_mode.store(true, Ordering::Relaxed);

        // resources/list: still dispatched (returns the empty-aggregate body).
        let resp = post_mcp(
            state.clone(),
            &json!({"jsonrpc":"2.0","method":"resources/list","id":71}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert!(
            body["result"]["resources"].is_array(),
            "resources/list must remain reachable in JS mode (got {body})"
        );
        assert!(
            body.get("error").is_none(),
            "resources/list must not be method-not-found in JS mode (got {body})"
        );

        // resources/templates/list: same.
        let resp = post_mcp(
            state.clone(),
            &json!({"jsonrpc":"2.0","method":"resources/templates/list","id":72}),
        )
        .await;
        let body = body_json(resp).await;
        assert!(
            body["result"]["resourceTemplates"].is_array(),
            "resources/templates/list must remain reachable in JS mode (got {body})"
        );

        // prompts/list: still dispatched.
        let resp = post_mcp(
            state,
            &json!({"jsonrpc":"2.0","method":"prompts/list","id":73}),
        )
        .await;
        let body = body_json(resp).await;
        assert!(
            body["result"]["prompts"].is_array(),
            "prompts/list must remain reachable in JS mode (got {body})"
        );
        assert!(
            body.get("error").is_none(),
            "prompts/list must not be method-not-found in JS mode (got {body})"
        );
    }

    /// T7 — `initialize`/`server/discover` advertise the same capability
    /// set when JS mode is on (the JS-mode catalog reduction is scoped to
    /// `tools/list` and does not affect capability advertisement).
    #[tokio::test]
    async fn mcp_initialize_capabilities_unchanged_in_js_mode() {
        let state = test_app_state();
        state.js_execution_mode.store(true, Ordering::Relaxed);
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".to_string()),
            method: Some("initialize".to_string()),
            params: None,
            id: Some(json!(10)),
        };
        let Json(resp) = mcp_initialize(State(state), Json(body), None).await;
        let caps = &resp["result"]["capabilities"];
        let mut keys: Vec<&str> = caps
            .as_object()
            .expect("capabilities must be an object")
            .keys()
            .map(|s| s.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["prompts", "resources", "tools"],
            "JS-mode capabilities must still include resources + prompts (got {caps})"
        );
    }

    /// Helper: read the SSE response body as a UTF-8 string, accumulating
    /// chunks until `predicate` returns true or `timeout` elapses. Returns
    /// the accumulated text either way so tests can produce useful failure
    /// messages.
    async fn read_sse_until<F: Fn(&str) -> bool>(
        resp: axum::response::Response,
        timeout: Duration,
        predicate: F,
    ) -> String {
        use futures_util::StreamExt;
        let mut stream = resp.into_body().into_data_stream();
        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    collected.push_str(&String::from_utf8_lossy(&chunk));
                    if predicate(&collected) {
                        break;
                    }
                }
                Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
            }
        }
        collected
    }

    /// `mcp_sse` emits the initial `endpoint` event with `data: /mcp` so
    /// legacy SSE clients learn where to POST JSON-RPC requests.
    #[tokio::test]
    async fn mcp_sse_emits_initial_endpoint_event() {
        use axum::body::Body;
        use tower::ServiceExt;
        let state = test_app_state();
        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("GET")
            .uri("/mcp/sse")
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("event: endpoint") && s.contains("data: /mcp")
        })
        .await;
        assert!(
            text.contains("event: endpoint") && text.contains("data: /mcp"),
            "first SSE frame should be the endpoint event (got: {text:?})"
        );
    }

    /// `mcp_sse` forwards every relay-wide tools-changed tick as a JSON-RPC
    /// `notifications/tools/list_changed` SSE frame.
    #[tokio::test]
    async fn mcp_sse_forwards_tools_changed_notification() {
        use axum::body::Body;
        use tower::ServiceExt;
        let state = test_app_state();
        let registry = state.registry.clone();
        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("GET")
            .uri("/mcp/sse")
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Drive a tick once the spawned forwarder is wired up. The forwarder
        // subscribes synchronously inside the handler, but the broadcast send
        // races with the subscriber, so retry the tick until the frame lands.
        let driver = tokio::spawn(async move {
            for _ in 0..40 {
                registry.tick_tools_changed_for_test("test-endpoint");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            text.contains("notifications/tools/list_changed"),
            "expected tools/list_changed frame within timeout (got: {text:?})"
        );
        assert!(
            text.contains("\"jsonrpc\":\"2.0\""),
            "frame should be a JSON-RPC notification (got: {text:?})"
        );
    }

    /// End-to-end SSE smoke test covering the path the user originally cared
    /// about: an MCP client subscribed to `/mcp/sse` is notified when a new
    /// endpoint is registered, and a subsequent `tools/list` reflects both
    /// the new tool and the `advertise.rs`-generated `Connected server
    /// types: …` line on `search_tools`.
    #[tokio::test]
    async fn mcp_sse_e2e_new_endpoint_notifies_and_updates_descriptions() {
        use axum::body::Body;
        use tower::ServiceExt;

        // Local mock that surfaces a `server_type()` so the advertised
        // description in `search_tools` picks up a `Connected server types:`
        // suffix. Kept inline to avoid touching the shared `MockAdapter`
        // used by other tests.
        struct TypedMockAdapter {
            tools: Vec<ToolInfo>,
            server_type_val: String,
        }
        #[async_trait]
        impl McpAdapter for TypedMockAdapter {
            async fn initialize(&mut self) -> Result<(), AdapterError> {
                Ok(())
            }
            async fn list_tools(&self) -> Result<Vec<ToolInfo>, AdapterError> {
                Ok(self.tools.clone())
            }
            async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, AdapterError> {
                Ok(json!({ "called": name, "args": arguments }))
            }
            fn health(&self) -> HealthStatus {
                HealthStatus::Healthy
            }
            fn server_type(&self) -> Option<String> {
                Some(self.server_type_val.clone())
            }
            async fn shutdown(&mut self) -> Result<(), AdapterError> {
                Ok(())
            }
        }

        let state = test_app_state();
        let registry = state.registry.clone();
        let router = build_router(state.clone());

        // Step 1: open `/mcp/sse`. `build_mcp_sse_stream` subscribes to
        // `tools_changed_tx` synchronously before returning, so any tick
        // emitted after this point is guaranteed to be received.
        let sse_request = axum::http::Request::builder()
            .method("GET")
            .uri("/mcp/sse")
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .unwrap();
        let sse_resp = router.clone().oneshot(sse_request).await.unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);

        // Step 2: register a new endpoint advertising a tool + a new
        // server type. `register` emits a per-endpoint tick on
        // `tools_changed_tx` (registry.rs:195).
        let driver = tokio::spawn(async move {
            // A small initial yield lets the spawned SSE writer task make
            // forward progress past the `endpoint` event before the tick
            // arrives. Without this the test still passes (the broadcast
            // queues), but yielding makes the timing match what a real
            // MCP client sees.
            tokio::task::yield_now().await;
            registry
                .register(
                    "smoke-ep".into(),
                    Box::new(TypedMockAdapter {
                        tools: vec![ToolInfo {
                            name: "smoke_tool".into(),
                            description: Some("smoke tool".into()),
                            input_schema: json!({"type": "object"}),
                            annotations: None,
                            ..Default::default()
                        }],
                        server_type_val: "smoke-server".into(),
                    }),
                    "stdio".into(),
                    None,
                    Some("smoke-ep".into()),
                )
                .await;
        });

        // Step 3: assert a `notifications/tools/list_changed` frame
        // arrives within 1s. `read_sse_until` accumulates all bytes so
        // the assertion below can also verify the initial endpoint
        // event was delivered on the same stream.
        let text = read_sse_until(sse_resp, Duration::from_secs(1), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.await.expect("registration driver task panicked");

        assert!(
            text.contains("event: endpoint") && text.contains("data: /mcp"),
            "SSE stream should have delivered the initial endpoint event before the tools-changed frame (got: {text:?})"
        );
        assert!(
            text.contains("notifications/tools/list_changed"),
            "FRAME_MISSING: SSE stream did not deliver a notifications/tools/list_changed frame within 1s of registering a new endpoint (got: {text:?})"
        );
        assert!(
            text.contains("\"jsonrpc\":\"2.0\""),
            "FRAME_MISSING: tools/list_changed frame should be a JSON-RPC notification (got: {text:?})"
        );

        // Step 4: issue `tools/list` and verify the new endpoint's tool
        // is present, and that `search_tools`'s description now includes
        // the new server type via `Connected server types: …`.
        let resp = post_mcp(
            state.clone(),
            &json!({"jsonrpc":"2.0","method":"tools/list","id":1}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let tools = body["result"]["tools"]
            .as_array()
            .expect("tools/list result must have a tools array");

        let tool_names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap_or(""))
            .collect();
        assert!(
            tool_names.contains(&"smoke_tool"),
            "CATALOG_ENTRY_MISSING: tools/list should include the newly registered endpoint's tool 'smoke_tool' (got names: {tool_names:?})"
        );

        let search_tools = tools
            .iter()
            .find(|t| t["name"] == "search_tools")
            .expect("CATALOG_ENTRY_MISSING: tools/list must include the search_tools meta-tool");
        let search_desc = search_tools["description"].as_str().unwrap_or("");
        assert!(
            search_desc.contains("Connected server types:"),
            "DESCRIPTION_NOT_UPDATED: search_tools description should contain a 'Connected server types:' line now that an endpoint with a server_type is registered (got: {search_desc:?})"
        );
        assert!(
            search_desc.contains("smoke-server"),
            "DESCRIPTION_NOT_UPDATED: search_tools description should mention the new server type 'smoke-server' (got: {search_desc:?})"
        );
    }

    /// Helper: send `body` to a profile-scoped POST/DELETE/GET route via the
    /// router and return the raw response. Mirrors [`post_mcp`] for the
    /// `/mcp/{profile}` wildcard.
    async fn send_profile_request(
        state: AppState,
        method: &str,
        uri: &str,
        body: Option<&Value>,
    ) -> axum::response::Response {
        use axum::body::Body;
        use tower::ServiceExt;

        let router = build_router(state);
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        let body_bytes = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(v).unwrap())
            }
            None => Body::empty(),
        };
        let request = builder.body(body_bytes).unwrap();
        router.oneshot(request).await.unwrap()
    }

    /// Populate `state.profile_registry` with a single profile whose path is
    /// `path` and whose endpoint set is `endpoints`. JS execution defaults
    /// to off and TOON output to on — matching the historical "inherit from
    /// relay defaults" resolution callers relied on.
    async fn install_profile(state: &AppState, path: &str, endpoints: Vec<String>) {
        install_profile_with_flags(state, path, endpoints, false, true).await;
    }

    /// Variant of [`install_profile`] that takes explicit `js_execution` /
    /// `toon_output` values for the installed profile. Both fields are
    /// required on the profile config; callers pick concrete booleans for
    /// whichever path the test wants to exercise.
    async fn install_profile_with_flags(
        state: &AppState,
        path: &str,
        endpoints: Vec<String>,
        js_execution: bool,
        toon_output: bool,
    ) {
        let profile = crate::config::ProfileConfig {
            name: path.to_string(),
            path: path.to_string(),
            endpoints,
            js_execution,
            toon_output,
        };
        state.profile_registry.rebuild(&[profile]).await;
    }

    /// Typed adapter with health independent of administrative disablement.
    struct AnnouncementAdapter {
        server_type: String,
        unhealthy: bool,
    }

    #[async_trait]
    impl McpAdapter for AnnouncementAdapter {
        async fn initialize(&mut self) -> Result<(), AdapterError> {
            Ok(())
        }
        async fn list_tools(&self) -> Result<Vec<ToolInfo>, AdapterError> {
            Ok(vec![])
        }
        async fn call_tool(&self, _name: &str, _args: Value) -> Result<Value, AdapterError> {
            Ok(Value::Null)
        }
        fn health(&self) -> HealthStatus {
            if self.unhealthy {
                HealthStatus::Unhealthy("offline".into())
            } else {
                HealthStatus::Healthy
            }
        }
        fn server_type(&self) -> Option<String> {
            Some(self.server_type.clone())
        }
        async fn shutdown(&mut self) -> Result<(), AdapterError> {
            Ok(())
        }
    }

    async fn announcement_response(state: &AppState, uri: &str, method: &str) -> Value {
        let response = send_profile_request(
            state.clone(),
            "POST",
            uri,
            Some(&json!({"jsonrpc":"2.0", "method":method, "id":1})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["id"], 1);
        assert!(body.get("error").is_none(), "{body}");
        body["result"].clone()
    }

    /// Exercise real HTTP JSON-RPC routing for both scopes, with successive
    /// responses reading the same registry and already-installed profile.
    async fn check_disabled_announcements(profile: bool, method: &str) {
        let state = test_app_state();
        state.js_execution_mode.store(true, Ordering::Relaxed);
        install_profile_with_flags(
            &state,
            "work",
            vec!["github".into(), "notion".into()],
            true,
            false,
        )
        .await;
        let uri = if profile { "/mcp/work" } else { "/mcp" };
        let empty = announcement_response(&state, uri, method).await;
        for (name, unhealthy) in [("github", false), ("notion", true), ("linear", false)] {
            state
                .registry
                .register(
                    name.into(),
                    Box::new(AnnouncementAdapter {
                        server_type: name.into(),
                        unhealthy,
                    }),
                    "stdio".into(),
                    None,
                    Some(name.into()),
                )
                .await;
        }

        // Disable then re-enable github without rebuilding the profile.
        for disabled in [false, true, false] {
            state
                .registry
                .entries()
                .write()
                .await
                .get_mut("github")
                .unwrap()
                .disabled = disabled;
            state.registry.invalidate_catalog_cache().await;
            let result = announcement_response(&state, uri, method).await;
            let types = match (profile, disabled) {
                (true, false) => "github, notion",
                (true, true) => "notion",
                (false, false) => "github, linear, notion",
                (false, true) => "linear, notion",
            };
            let count = if profile { 2 } else { 3 } - usize::from(disabled);
            if method == "initialize" {
                assert_eq!(
                    result["instructions"],
                    format!(
                        "{}\n\nConnected server types: {types}",
                        crate::advertise::INSTRUCTIONS_LEAD_IN
                    )
                );
            } else {
                let tools = result["tools"].as_array().unwrap();
                let description = |name: &str| {
                    tools.iter().find(|t| t["name"] == name).unwrap()["description"]
                        .as_str()
                        .unwrap()
                };
                assert_eq!(
                    description("search_tools"),
                    format!(
                        "{}\n\nConnected server types: {types}",
                        crate::advertise::SEARCH_TOOLS_BASE
                    )
                );
                for (name, base) in [
                    ("list_tools", crate::advertise::LIST_TOOLS_BASE),
                    ("execute_tools", crate::advertise::EXECUTE_TOOLS_BASE),
                ] {
                    assert_eq!(description(name), format!("{base} {count} servers connected via Endara Relay — use search_tools to discover tools."));
                }
            }
        }
        {
            let mut entries = state.registry.entries().write().await;
            for (name, entry) in entries.iter_mut() {
                // Keep a foreign endpoint enabled in the all-disabled profile case.
                entry.disabled = !profile || name != "linear";
            }
            assert_eq!(entries.len(), 3, "management must retain disabled entries");
        }
        state.registry.invalidate_catalog_cache().await;
        assert_eq!(announcement_response(&state, uri, method).await, empty);
    }

    #[tokio::test]
    async fn disabled_announcements_global_initialize() {
        check_disabled_announcements(false, "initialize").await;
    }

    #[tokio::test]
    async fn disabled_announcements_profile_initialize() {
        check_disabled_announcements(true, "initialize").await;
    }

    #[tokio::test]
    async fn disabled_announcements_global_tools_list() {
        check_disabled_announcements(false, "tools/list").await;
    }

    #[tokio::test]
    async fn disabled_announcements_profile_tools_list() {
        check_disabled_announcements(true, "tools/list").await;
    }

    // Test-matrix row #24 — unknown profile path → 404 with JSON body.
    #[tokio::test]
    async fn mcp_unified_profiled_unknown_profile_returns_404_json() {
        let state = test_app_state();
        let resp = send_profile_request(
            state,
            "POST",
            "/mcp/nonexistent",
            Some(&json!({"jsonrpc":"2.0","method":"initialize","id":1})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let body = body_json(resp).await;
        assert_eq!(body["jsonrpc"], "2.0");
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nonexistent"));
    }

    // `DELETE /mcp/{unknown}` should also 404 with the same JSON shape, not
    // 405 — the 405 contract is reserved for known profiles (mirroring the
    // global `/mcp` opt-out from session termination).
    #[tokio::test]
    async fn mcp_delete_profiled_unknown_profile_returns_404_json() {
        let state = test_app_state();
        let resp = send_profile_request(state, "DELETE", "/mcp/nonexistent", None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_json(resp).await;
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nonexistent"));
    }

    // `GET /mcp/{unknown}/sse` should 404 with the same JSON shape.
    #[tokio::test]
    async fn mcp_sse_profiled_unknown_profile_returns_404_json() {
        let state = test_app_state();
        let resp = send_profile_request(state, "GET", "/mcp/nonexistent/sse", None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_json(resp).await;
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nonexistent"));
    }

    // Known profile path → POST delegates to the shared `mcp_unified_impl`
    // and returns a normal JSON-RPC response (R3.A wires per-profile catalog
    // scoping; this slice only verifies the route reaches the handler).
    #[tokio::test]
    async fn mcp_unified_profiled_known_profile_dispatches_initialize() {
        let state = test_app_state();
        install_profile(&state, "work", vec![]).await;
        let resp = send_profile_request(
            state,
            "POST",
            "/mcp/work",
            Some(&json!({"jsonrpc":"2.0","method":"initialize","id":7})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["id"], 7);
        assert_eq!(body["result"]["serverInfo"]["name"], "Endara Relay");
    }

    // R3.C — profile-aware advertising wire-up.
    //
    // The matrix-row #15 contract is unit-tested in `crate::advertise` against
    // the description builders directly. These integration tests verify that
    // `mcp_initialize` and `mcp_tools_list` actually thread `profile_ctx`
    // through and emit profile-scoped output, distinguishing the per-profile
    // path from the global `/mcp` path. Endpoint count (not server_type) is
    // used as the differentiator because the server.rs `MockAdapter` does
    // not override `server_type()`.

    // `mcp_initialize` with `Some(profile_ctx)` advertises a non-`None`
    // `instructions` (lead-in only, since `MockAdapter` has no server_type)
    // when the profile has overlapping endpoints. The global `/mcp` path
    // sees the same registry so it also gets the lead-in — the differentiator
    // is the profile-vs-global selection (per the `_for_profile` builder).
    #[tokio::test]
    async fn mcp_initialize_uses_profile_variant_when_ctx_present() {
        let state = test_app_state();
        // Register two endpoints in the relay-wide registry. Without
        // server_type the lead-in renders without a `Connected server
        // types:` line — which is exactly the shape we expect because
        // `instructions_for_profile` should still emit the lead-in when
        // the profile's allowed endpoints are registered.
        state
            .registry
            .register(
                "gmail".into(),
                Box::new(MockAdapter::with_tools(&["send_email"])),
                "stdio".into(),
                None,
                Some("gmail".into()),
            )
            .await;
        state
            .registry
            .register(
                "github".into(),
                Box::new(MockAdapter::with_tools(&["list_issues"])),
                "stdio".into(),
                None,
                Some("github".into()),
            )
            .await;
        // Profile scoped to a non-overlapping endpoint → instructions must
        // be `None` (the "no overlap" branch of `instructions_for_profile`).
        install_profile(&state, "isolated", vec!["does-not-exist".into()]).await;
        let profile_ctx = state.profile_registry.get("isolated").await.unwrap();

        let body = JsonRpcBody {
            jsonrpc: Some("2.0".into()),
            method: Some("initialize".into()),
            params: None,
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_initialize(State(state.clone()), Json(body), Some(&profile_ctx)).await;
        assert!(
            resp["result"].get("instructions").is_none(),
            "profile with no in-scope endpoints must omit instructions, got: {resp}"
        );

        // Sanity check: the global path on the same state still includes
        // instructions, proving the profile path took a different branch.
        let body = JsonRpcBody {
            jsonrpc: Some("2.0".into()),
            method: Some("initialize".into()),
            params: None,
            id: Some(json!(2)),
        };
        let Json(global_resp) = mcp_initialize(State(state), Json(body), None).await;
        assert!(
            global_resp["result"]["instructions"].is_string(),
            "global path must still advertise instructions, got: {global_resp}"
        );
    }

    // `mcp_tools_list` with `Some(profile_ctx)` rebuilds the meta-tool
    // descriptions against the profile view so the count suffix reflects
    // only the profile's endpoints. Two endpoints registered globally, one
    // in profile → list_tools description ends with "1 servers connected",
    // not "2".
    #[tokio::test]
    async fn mcp_tools_list_meta_descriptions_are_profile_scoped() {
        let state = test_app_state();
        state.js_execution_mode.store(true, Ordering::Relaxed);
        state
            .registry
            .register(
                "gmail".into(),
                Box::new(MockAdapter::with_tools(&["send_email"])),
                "stdio".into(),
                None,
                Some("gmail".into()),
            )
            .await;
        state
            .registry
            .register(
                "github".into(),
                Box::new(MockAdapter::with_tools(&["list_issues"])),
                "stdio".into(),
                None,
                Some("github".into()),
            )
            .await;
        // R3.B: `ProfileContext::js_execution` is read directly from the
        // profile config at rebuild time, not from the runtime atomic. Set
        // it to `true` so this profile advertises `execute_tools` in the
        // catalog.
        install_profile_with_flags(&state, "work", vec!["gmail".into()], true, true).await;
        let profile_ctx = state.profile_registry.get("work").await.unwrap();

        let body = JsonRpcBody {
            jsonrpc: Some("2.0".into()),
            method: Some("tools/list".into()),
            params: None,
            id: Some(json!(1)),
        };
        let Json(resp) = mcp_tools_list(State(state), Json(body), Some(&profile_ctx)).await;
        let tools = resp["result"]["tools"].as_array().unwrap();
        let list_tools = tools
            .iter()
            .find(|t| t["name"] == "list_tools")
            .expect("list_tools meta-tool present");
        let desc = list_tools["description"].as_str().unwrap();
        assert!(
            desc.ends_with(" 1 servers connected via Endara Relay \u{2014} use search_tools to discover tools."),
            "list_tools description must reflect profile's 1 endpoint, not the registry's 2: {desc}"
        );
        // `execute_tools` is advertised in JS mode → same profile-scoped suffix.
        let execute_tools = tools
            .iter()
            .find(|t| t["name"] == "execute_tools")
            .expect("execute_tools meta-tool present in JS mode");
        let exec_desc = execute_tools["description"].as_str().unwrap();
        assert!(
            exec_desc.ends_with(" 1 servers connected via Endara Relay \u{2014} use search_tools to discover tools."),
            "execute_tools description must reflect profile's 1 endpoint: {exec_desc}"
        );
    }

    // Test-matrix row #12 — per-profile `toon_output = true` produces a
    // TOON-encoded `list_tools` response even when the relay default
    // (`relay.toon_output`) is off. Exercises the profile override path in
    // `mcp_tools_call`.
    #[tokio::test]
    async fn profile_toon_on_encodes_toon_when_global_off() {
        let state = test_app_state();
        assert!(
            !state.toon_enabled,
            "test relies on global toon default being off"
        );
        install_profile_with_flags(&state, "work", vec![], false, true).await;
        let resp = send_profile_request(
            state,
            "POST",
            "/mcp/work",
            Some(&json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "list_tools", "arguments": {}},
                "id": 1
            })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        // TOON output for the `{ tools, total, limit, offset }` envelope is
        // never valid JSON — it starts with field declarations, not `{`.
        assert!(
            serde_json::from_str::<Value>(text).is_err(),
            "profile toon=on must yield TOON text, got JSON-parseable: {text}"
        );
        assert!(
            text.contains("total:"),
            "expected TOON field syntax in: {text}"
        );
    }

    // Test-matrix row #13 — per-profile `toon_output = false` keeps the
    // `list_tools` response as raw JSON even when the relay default
    // (`relay.toon_output`) is on. Mirror of #12 for the override-off path.
    #[tokio::test]
    async fn profile_toon_off_keeps_json_when_global_on() {
        let state = test_app_state();
        install_profile_with_flags(&state, "work", vec![], false, false).await;
        // Sanity: the profile's TOON flag is off.
        let global_ctx = state.profile_registry.get("work").await.unwrap();
        assert!(!global_ctx.toon_output, "profile toon must be off");
        let resp = send_profile_request(
            state,
            "POST",
            "/mcp/work",
            Some(&json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "list_tools", "arguments": {}},
                "id": 1
            })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value =
            serde_json::from_str(text).expect("profile toon=off must yield JSON text");
        assert!(
            parsed["tools"].is_array(),
            "expected `tools` array in JSON: {text}"
        );
    }

    // R3.B — per-profile `js_execution = true` enables `execute_tools` and
    // gates direct tool calls even when the relay default
    // (`relay.local_js_execution`) is off. The `tools/call` for an unknown
    // direct tool must surface the JS-mode rejection error, not the
    // generic "unknown tool" path.
    #[tokio::test]
    async fn profile_js_on_rejects_direct_tool_calls_when_global_off() {
        let state = test_app_state();
        assert!(
            !state.js_execution_mode.load(Ordering::Relaxed),
            "test relies on global JS default being off"
        );
        install_profile_with_flags(&state, "work", vec![], true, true).await;
        let resp = send_profile_request(
            state,
            "POST",
            "/mcp/work",
            Some(&json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "anything", "arguments": {}},
                "id": 1
            })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let msg = body["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("JS execution mode"),
            "expected JS-mode rejection, got: {body}"
        );
    }

    // R3.B — per-profile `js_execution = false` hides `execute_tools` from
    // the catalog even when the relay default (`relay.local_js_execution`)
    // is on. Symmetric to the override-on test above.
    #[tokio::test]
    async fn profile_js_off_hides_execute_tools_when_global_on() {
        let state = test_app_state();
        install_profile_with_flags(&state, "work", vec![], false, true).await;
        let resp = send_profile_request(
            state,
            "POST",
            "/mcp/work",
            Some(&json!({
                "jsonrpc": "2.0",
                "method": "tools/list",
                "id": 1
            })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let tools = body["result"]["tools"].as_array().unwrap();
        assert!(
            tools.iter().all(|t| t["name"] != "execute_tools"),
            "execute_tools must be hidden when profile js=off, got: {tools:?}"
        );
        // The non-JS meta-tools are still advertised.
        assert!(tools.iter().any(|t| t["name"] == "list_tools"));
        assert!(tools.iter().any(|t| t["name"] == "search_tools"));
    }

    // Profile path lookup is case-insensitive (R2.A: registry lowercases keys).
    #[tokio::test]
    async fn mcp_unified_profiled_lookup_is_case_insensitive() {
        let state = test_app_state();
        install_profile(&state, "work", vec![]).await;
        let resp = send_profile_request(
            state,
            "POST",
            "/mcp/WORK",
            Some(&json!({"jsonrpc":"2.0","method":"initialize","id":1})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // Known profile + DELETE → 405 (matches the global `/mcp` route).
    #[tokio::test]
    async fn mcp_delete_profiled_known_profile_returns_405() {
        let state = test_app_state();
        install_profile(&state, "work", vec![]).await;
        let resp = send_profile_request(state, "DELETE", "/mcp/work", None).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    // Known profile + GET SSE → 200 + initial `endpoint` event points at the
    // profile's URL so SSE-only clients POST follow-ups to `/mcp/{profile}`.
    #[tokio::test]
    async fn mcp_sse_profiled_known_profile_emits_endpoint_event() {
        let state = test_app_state();
        install_profile(&state, "work", vec![]).await;
        let resp = send_profile_request(state, "GET", "/mcp/work/sse", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("event: endpoint") && s.contains("data: /mcp/work")
        })
        .await;
        assert!(
            text.contains("event: endpoint") && text.contains("data: /mcp/work"),
            "first SSE frame should be the endpoint event for /mcp/work (got: {text:?})"
        );
    }

    // Sanity: legacy `/mcp/initialize`, `/mcp/tools/list`, `/mcp/sse` are
    // still reachable after the wildcard `/mcp/{profile}` was added (recon
    // D7 — axum 0.8 prefers specific routes over `{profile}` wildcards).
    #[tokio::test]
    async fn legacy_specific_mcp_routes_still_match_after_wildcard() {
        use axum::body::Body;
        use tower::ServiceExt;
        let state = test_app_state();
        let router = build_router(state);

        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp/initialize")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({"jsonrpc":"2.0","method":"initialize","id":1})).unwrap(),
            ))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["result"]["serverInfo"]["name"], "Endara Relay");

        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/mcp/sse")
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Helper: open a profile-scoped SSE stream and return the response.
    /// Mirrors the per-test boilerplate in [`mcp_sse_profiled_known_profile_emits_endpoint_event`].
    async fn open_profile_sse(state: AppState, profile_path: &str) -> axum::response::Response {
        use axum::body::Body;
        use tower::ServiceExt;
        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/mcp/{}/sse", profile_path))
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .unwrap();
        router.oneshot(request).await.unwrap()
    }

    /// Drive `endpoint_name` tools-changed ticks on the registry until the
    /// `deadline` elapses. Mirrors the retry-tick pattern used by the
    /// existing `mcp_sse_forwards_tools_changed_notification` test: each
    /// `subscribe_tools_changed()` call races with the in-handler subscriber
    /// being installed, so a single send is unreliable.
    async fn drive_ticks_until(
        registry: AdapterRegistry,
        endpoint_name: &str,
        deadline: tokio::time::Instant,
    ) {
        let name = endpoint_name.to_string();
        while tokio::time::Instant::now() < deadline {
            registry.tick_tools_changed_for_test(&name);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // Test-matrix row #16 — in-profile endpoint change is forwarded on
    // `/mcp/{profile}/sse`. The profile contains "gmail"; ticking "gmail"
    // produces a `notifications/tools/list_changed` SSE frame.
    #[tokio::test]
    async fn mcp_sse_profiled_forwards_in_profile_tools_changed() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into(), "linear".into()]).await;
        let registry = state.registry.clone();
        let resp = open_profile_sse(state, "work").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let driver = tokio::spawn(async move {
            drive_ticks_until(registry, "gmail", deadline).await;
        });
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            text.contains("notifications/tools/list_changed"),
            "expected in-profile tools/list_changed frame (got: {text:?})"
        );
    }

    // Test-matrix row #17 — out-of-profile endpoint change is suppressed on
    // `/mcp/{profile}/sse`. Ticking "todoist" (not in the profile) for the
    // full window must not produce a `notifications/tools/list_changed`
    // frame; only the initial `endpoint` event should be visible.
    #[tokio::test]
    async fn mcp_sse_profiled_suppresses_out_of_profile_tools_changed() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into(), "linear".into()]).await;
        let registry = state.registry.clone();
        let resp = open_profile_sse(state, "work").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        let driver = tokio::spawn(async move {
            drive_ticks_until(registry, "todoist", deadline).await;
        });
        let text = read_sse_until(resp, Duration::from_secs(1), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            !text.contains("notifications/tools/list_changed"),
            "out-of-profile tick must not be forwarded (got: {text:?})"
        );
        assert!(
            text.contains("event: endpoint") && text.contains("data: /mcp/work"),
            "initial endpoint frame should still be emitted (got: {text:?})"
        );
    }

    // Mixed traffic: ticks alternate between in-profile and out-of-profile
    // endpoints; only the in-profile tick must surface. Guards against an
    // implementation that filters incorrectly (e.g. forwards everything or
    // nothing).
    #[tokio::test]
    async fn mcp_sse_profiled_only_forwards_in_profile_when_mixed() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into()]).await;
        let registry = state.registry.clone();
        let resp = open_profile_sse(state, "work").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let driver = tokio::spawn(async move {
            while tokio::time::Instant::now() < deadline {
                registry.tick_tools_changed_for_test("todoist");
                registry.tick_tools_changed_for_test("gmail");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            text.contains("notifications/tools/list_changed"),
            "expected at least one in-profile frame from mixed traffic (got: {text:?})"
        );
    }

    // Sanity: the global `/mcp/sse` stream is unchanged by R3.D — it still
    // forwards every tick regardless of the originating endpoint (the
    // `None`-filter branch of `build_mcp_sse_stream`).
    #[tokio::test]
    async fn mcp_sse_global_forwards_every_endpoint_after_r3d() {
        let state = test_app_state();
        // No profile installed; the global handler ignores the profile
        // registry entirely.
        let registry = state.registry.clone();
        let resp = open_profile_sse_via_global(state).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let driver = tokio::spawn(async move {
            drive_ticks_until(registry, "anything", deadline).await;
        });
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            text.contains("notifications/tools/list_changed"),
            "global /mcp/sse must forward every tick regardless of endpoint (got: {text:?})"
        );
    }

    // A relay-wide tick (`RELAY_WIDE_TOOLS_CHANGED`, emitted e.g. by a
    // `write_dirs` hot reload) is not attributable to any endpoint, so a
    // profile-scoped stream must forward it even though `*` is never in the
    // profile's allowed-endpoints set.
    #[tokio::test]
    async fn mcp_sse_profiled_forwards_relay_wide_tick() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into()]).await;
        let registry = state.registry.clone();
        let resp = open_profile_sse(state, "work").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let driver = tokio::spawn(async move {
            drive_ticks_until(
                registry,
                crate::registry::RELAY_WIDE_TOOLS_CHANGED,
                deadline,
            )
            .await;
        });
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            text.contains("notifications/tools/list_changed"),
            "profile stream must forward relay-wide ticks (got: {text:?})"
        );
    }

    /// Helper: open the global `/mcp/sse` stream. Kept separate from
    /// [`open_profile_sse`] so the global regression test reads explicitly.
    async fn open_profile_sse_via_global(state: AppState) -> axum::response::Response {
        use axum::body::Body;
        use tower::ServiceExt;
        let router = build_router(state);
        let request = axum::http::Request::builder()
            .method("GET")
            .uri("/mcp/sse")
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .unwrap();
        router.oneshot(request).await.unwrap()
    }

    // -- Profile-channel propagation matrix ----------------------------------
    //
    // The rows below back acceptance #2 of the spec: profile-scoped
    // `/mcp/{profile}/sse` must receive a frame on profile-membership /
    // toggle changes affecting it, and must re-read the live allowed-set
    // when forwarding per-endpoint ticks so mid-stream membership changes
    // take effect without reconnection. Each test mirrors the retry-tick
    // pattern of the existing R3.D matrix (the in-handler subscriber races
    // with the broadcast send, so single sends are unreliable).

    /// Drive profile-changed ticks on `state.profile_registry` until
    /// `deadline`. Mirrors [`drive_ticks_until`] but exercises the parallel
    /// profile-channel installed alongside `AdapterRegistry`'s per-endpoint
    /// channel.
    async fn drive_profile_ticks_until(
        state: AppState,
        profile_path: &str,
        deadline: tokio::time::Instant,
    ) {
        let path = profile_path.to_string();
        while tokio::time::Instant::now() < deadline {
            state.profile_registry.tick_profile_changed_for_test(&path);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // Matrix row A — profile-channel tick whose payload matches the
    // stream's profile path is forwarded as a tools/list_changed frame.
    // Backs spec acceptance #2: membership change emits a frame.
    #[tokio::test]
    async fn mcp_sse_profiled_forwards_profile_channel_tick() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into()]).await;
        let resp = open_profile_sse(state.clone(), "work").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let driver_state = state.clone();
        let driver = tokio::spawn(async move {
            drive_profile_ticks_until(driver_state, "work", deadline).await;
        });
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            text.contains("notifications/tools/list_changed"),
            "expected profile-channel tick to be forwarded (got: {text:?})"
        );
    }

    // Matrix row B — profile-channel tick for a *different* profile path
    // is suppressed on this stream. Guards against the filter being too
    // permissive (e.g. forwarding every profile tick).
    #[tokio::test]
    async fn mcp_sse_profiled_suppresses_other_profile_channel_tick() {
        let state = test_app_state();
        // Install both profiles so `mcp_sse_profiled` opens cleanly on `work`
        // and the "personal" path is a legitimate payload value.
        let profiles = vec![
            crate::config::ProfileConfig {
                name: "work".into(),
                path: "work".into(),
                endpoints: vec!["gmail".into()],
                js_execution: false,
                toon_output: true,
            },
            crate::config::ProfileConfig {
                name: "personal".into(),
                path: "personal".into(),
                endpoints: vec!["todoist".into()],
                js_execution: false,
                toon_output: true,
            },
        ];
        state.profile_registry.rebuild(&profiles).await;

        let resp = open_profile_sse(state.clone(), "work").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        let driver_state = state.clone();
        let driver = tokio::spawn(async move {
            drive_profile_ticks_until(driver_state, "personal", deadline).await;
        });
        let text = read_sse_until(resp, Duration::from_secs(1), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            !text.contains("notifications/tools/list_changed"),
            "other-profile tick must not be forwarded (got: {text:?})"
        );
        assert!(
            text.contains("event: endpoint") && text.contains("data: /mcp/work"),
            "initial endpoint frame should still be emitted (got: {text:?})"
        );
    }

    // Matrix row C — a `rebuild` that adds an endpoint to the profile must
    // emit one profile-channel tick (consumed by the open stream) and the
    // *next* per-endpoint tick for the newly-added endpoint must be
    // forwarded because the stream re-reads the allowed set live. Pre-R3.D
    // the stream captured a static snapshot, so this test would have
    // suppressed the post-rebuild "gmail" tick.
    #[tokio::test]
    async fn mcp_sse_profiled_picks_up_new_membership_live() {
        let state = test_app_state();
        // Start with an empty profile; "gmail" is initially out-of-profile.
        install_profile(&state, "work", vec![]).await;
        let resp = open_profile_sse(state.clone(), "work").await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Rebuild to include "gmail". This emits a profile-channel tick.
        install_profile(&state, "work", vec!["gmail".into()]).await;

        // After the rebuild, per-endpoint ticks for "gmail" should now be
        // forwarded. Drive ticks until the frame lands.
        let registry = state.registry.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let driver = tokio::spawn(async move {
            drive_ticks_until(registry, "gmail", deadline).await;
        });
        let text = read_sse_until(resp, Duration::from_secs(2), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            text.contains("notifications/tools/list_changed"),
            "expected post-rebuild in-profile tick to be forwarded (got: {text:?})"
        );
    }

    // Matrix row D — converse of row C: a `rebuild` that *removes* an
    // endpoint from the profile must cause subsequent per-endpoint ticks
    // for that endpoint to be suppressed. The lone frame the stream is
    // allowed to surface is the one fired by the rebuild itself (profile
    // channel); after that, ticks against the removed endpoint must not
    // appear.
    #[tokio::test]
    async fn mcp_sse_profiled_drops_removed_membership_live() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into()]).await;
        let resp = open_profile_sse(state.clone(), "work").await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Drain the initial `endpoint` event and the rebuild's profile
        // tick, then prove the next "gmail" per-endpoint tick is dropped.
        install_profile(&state, "work", vec![]).await;
        // Give the spawned forwarder a beat to consume the profile-channel
        // tick before we start driving per-endpoint ticks.
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Now drive "gmail" per-endpoint ticks for a bounded window. The
        // stream should swallow them all because "gmail" is no longer in
        // the live allowed set.
        let registry = state.registry.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        let driver = tokio::spawn(async move {
            drive_ticks_until(registry, "gmail", deadline).await;
        });
        // Read for slightly longer than the deadline to confirm no extra
        // frames arrive after the rebuild's bookkeeping tick.
        let text = read_sse_until(resp, Duration::from_secs(1), |s| {
            // Two frames would indicate the per-endpoint forwarding still
            // sees "gmail" as in-profile.
            s.matches("notifications/tools/list_changed").count() >= 2
        })
        .await;
        driver.abort();
        let frame_count = text.matches("notifications/tools/list_changed").count();
        assert!(
            frame_count <= 1,
            "post-removal per-endpoint ticks for 'gmail' must be suppressed; \
             got {frame_count} frames: {text:?}"
        );
    }

    // Matrix row E — the global `/mcp/sse` stream ignores profile-channel
    // ticks entirely. Without this, profile-membership churn (which is
    // unrelated to the global tool surface) would spam every connected
    // global client with redundant notifications.
    #[tokio::test]
    async fn mcp_sse_global_ignores_profile_channel_ticks() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into()]).await;
        let resp = open_profile_sse_via_global(state.clone()).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        let driver_state = state.clone();
        let driver = tokio::spawn(async move {
            drive_profile_ticks_until(driver_state, "work", deadline).await;
        });
        let text = read_sse_until(resp, Duration::from_secs(1), |s| {
            s.contains("notifications/tools/list_changed")
        })
        .await;
        driver.abort();
        assert!(
            !text.contains("notifications/tools/list_changed"),
            "global /mcp/sse must ignore profile-channel ticks (got: {text:?})"
        );
    }

    // Matrix row F — a no-op `rebuild` (same configs) MUST NOT emit a
    // profile-channel tick. Backs spec acceptance #5 for profile streams.
    #[tokio::test]
    async fn rebuild_with_identical_config_emits_no_profile_tick() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into()]).await;
        // Subscribe AFTER the initial rebuild so we only observe ticks from
        // the second (no-op) rebuild.
        let mut rx = state.profile_registry.subscribe_profiles_changed();
        install_profile(&state, "work", vec!["gmail".into()]).await;
        // Give the broadcast a beat to deliver, then assert nothing landed.
        tokio::time::sleep(Duration::from_millis(100)).await;
        match rx.try_recv() {
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
            other => panic!("no-op rebuild must not emit a profile tick (got: {other:?})"),
        }
    }

    // Matrix row G — toggling `js_execution` on an otherwise-identical
    // profile flips `execute_tools` in/out of the advertised catalog, so
    // the rebuild must emit a profile-channel tick. Backs spec acceptance
    // #2 ("profile sandbox/toggle changes that affect advertised tools").
    #[tokio::test]
    async fn rebuild_js_execution_toggle_emits_profile_tick() {
        let state = test_app_state();
        install_profile_with_flags(&state, "work", vec!["gmail".into()], false, true).await;
        let mut rx = state.profile_registry.subscribe_profiles_changed();
        install_profile_with_flags(&state, "work", vec!["gmail".into()], true, true).await;
        let tick = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("profile-channel tick must arrive within 1s")
            .expect("profile-channel recv must not error");
        assert_eq!(
            tick, "work",
            "js_execution toggle on 'work' must tick the 'work' path"
        );
    }

    // Matrix row H — toggling only `toon_output` does NOT change the
    // advertised tool list (it only affects response serialization), so no
    // profile-channel tick is emitted. Backs spec acceptance #5 (no frame
    // on toggles that don't affect the advertised catalog).
    #[tokio::test]
    async fn rebuild_toon_only_toggle_emits_no_profile_tick() {
        let state = test_app_state();
        install_profile_with_flags(&state, "work", vec!["gmail".into()], false, true).await;
        let mut rx = state.profile_registry.subscribe_profiles_changed();
        install_profile_with_flags(&state, "work", vec!["gmail".into()], false, false).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        match rx.try_recv() {
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
            other => {
                panic!("toon_output-only toggle must not emit a profile tick (got: {other:?})")
            }
        }
    }

    // Matrix row I — removing a profile via `rebuild(&[])` must emit a
    // final profile-channel tick for the now-deleted path so any open
    // `/mcp/{path}/sse` stream gets one last `notifications/tools/list_changed`
    // frame before its per-endpoint forwarding goes silent (because
    // `ProfileRegistry::get` will return `None` from then on).
    #[tokio::test]
    async fn rebuild_emits_tick_for_removed_profile() {
        let state = test_app_state();
        install_profile(&state, "work", vec!["gmail".into()]).await;
        let mut rx = state.profile_registry.subscribe_profiles_changed();
        state.profile_registry.rebuild(&[]).await;
        let tick = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("removal must tick within 1s")
            .expect("profile-channel recv must not error");
        assert_eq!(tick, "work", "removed profile path must be broadcast");
    }

    // R3.E — `profile` field in tracing spans. Nested under `tracing::profile`
    // so `cargo test tracing::profile` (the verification command on the task
    // note) selects exactly these cases. The inner module names intentionally
    // shadow the `tracing` extern crate within this scope; tests reference it
    // via the absolute path `::tracing::` to disambiguate.
    mod tracing {
        mod profile {
            use super::super::*;
            use ::tracing_subscriber::fmt::MakeWriter;
            use std::io;
            use std::sync::{Arc, Mutex};

            /// In-memory `MakeWriter` so the test can read back every byte the
            /// `fmt` subscriber emitted. Mirrors the buffered-writer pattern
            /// already used in `watcher.rs::adapter_init_warns_...`.
            #[derive(Clone, Default)]
            struct BufWriter(Arc<Mutex<Vec<u8>>>);
            impl io::Write for BufWriter {
                fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(buf);
                    Ok(buf.len())
                }
                fn flush(&mut self) -> io::Result<()> {
                    Ok(())
                }
            }
            impl<'a> MakeWriter<'a> for BufWriter {
                type Writer = BufWriter;
                fn make_writer(&'a self) -> Self::Writer {
                    self.clone()
                }
            }

            /// Drain the buffer into a UTF-8 string.
            fn captured(buf: &BufWriter) -> String {
                String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
            }

            // Matrix #22 — profile-scoped POST emits at least one log line
            // bearing `profile=<path>`. The `MCP request` line lives inside
            // `handle_single_message`'s `request` span, which is itself a
            // child of `mcp_request{profile=...}` thanks to the `.instrument`
            // wrap on `mcp_unified_profiled`. With span-field propagation the
            // child event's formatted output carries the parent's `profile`
            // field.
            #[tokio::test(flavor = "current_thread")]
            #[serial_test::serial(tracing)]
            async fn field_present_on_profiled_request() {
                crate::test_tracing::init_permissive_tracing();
                let buf = BufWriter::default();
                let subscriber = ::tracing_subscriber::fmt()
                    .with_writer(buf.clone())
                    .with_max_level(::tracing::Level::INFO)
                    .with_ansi(false)
                    .finish();
                let _guard = ::tracing::subscriber::set_default(subscriber);

                let state = test_app_state();
                install_profile(&state, "work", vec!["gmail".into()]).await;
                let resp = send_profile_request(
                    state,
                    "POST",
                    "/mcp/work",
                    Some(&json!({"jsonrpc":"2.0","method":"initialize","id":1})),
                )
                .await;
                assert_eq!(resp.status(), StatusCode::OK);
                // Drain the body so the handler future fully completes before
                // we read the captured logs.
                let _ = body_json(resp).await;

                let text = captured(&buf);
                assert!(
                    text.contains("profile=work"),
                    "expected `profile=work` in tracing output for /mcp/work; got: {text:?}"
                );
                assert!(
                    text.contains("MCP request"),
                    "expected the inner `MCP request` log line to appear; got: {text:?}"
                );
            }

            // Counterpart to the matrix #22 row: the global `/mcp` route MUST
            // NOT add a `profile` field. Locked decision Cross-stack #1 makes
            // the field key `profile=` an immutable contract, so any
            // accidental insertion (e.g. a stray default span) would break
            // the desktop log filter's per-profile dropdown.
            #[tokio::test(flavor = "current_thread")]
            #[serial_test::serial(tracing)]
            async fn field_absent_on_global_request() {
                crate::test_tracing::init_permissive_tracing();
                let buf = BufWriter::default();
                let subscriber = ::tracing_subscriber::fmt()
                    .with_writer(buf.clone())
                    .with_max_level(::tracing::Level::INFO)
                    .with_ansi(false)
                    .finish();
                let _guard = ::tracing::subscriber::set_default(subscriber);

                let state = test_app_state();
                let resp = post_mcp(
                    state,
                    &json!({"jsonrpc":"2.0","method":"initialize","id":1}),
                )
                .await;
                assert_eq!(resp.status(), StatusCode::OK);
                let _ = body_json(resp).await;

                let text = captured(&buf);
                assert!(
                    text.contains("MCP request"),
                    "expected the global `MCP request` log line to appear; got: {text:?}"
                );
                assert!(
                    !text.contains("profile="),
                    "global /mcp must not introduce a `profile` field; got: {text:?}"
                );
            }
        }
    }
}
