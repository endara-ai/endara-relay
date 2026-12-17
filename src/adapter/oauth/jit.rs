//! Just-in-time (JIT) OAuth interception for plain HTTP MCP endpoints.
//!
//! When an upstream MCP server gates a tool call behind OAuth and signals it
//! with a hard `HTTP 401` + `WWW-Authenticate: Bearer ...` (RFC 6750 / 9728),
//! the relay must NOT forward that challenge downstream. Instead it becomes the
//! OAuth client: it discovers the authorization server (RFC 9728 → 8414),
//! dynamically registers a client (RFC 7591) and composes a PKCE authorize URL
//! pointing back at the relay's loopback callback.
//!
//! This module is the DETECTION + self-initiation half of Wave 2 Path B. It
//! deliberately triggers ONLY on a hard 401 + `WWW-Authenticate`; 200-`isError`
//! tool results are passed through unchanged (see [`should_intercept_outcome`]).
//!
//! Surfacing the produced `authorize_url` to a headless client and retrying the
//! tool call after the loopback callback completes builds on this module:
//! [`surface_authorize_url`] formats the actionable downstream tool result and
//! [`JitInterceptor::current_bearer`] supplies the persisted bearer for the
//! authenticated retry (wired into the live call path in
//! [`crate::adapter::http::HttpAdapter`]).

use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};
use url::Url;

use super::state::OAuthState;
use crate::adapter::AdapterError;
use crate::oauth::client::{self, ClientRegistration, ResolvedClient};
use crate::oauth::dcr::{self, ClientRegistrationResponse};
use crate::oauth::discovery::{self, DiscoveryError, DiscoveryResult};
use crate::oauth::{OAuthFlowManager, PkceChallenge};
use crate::token_manager::{
    dcr_issuer_allows_reuse, merge_scopes, DcrCredentials, TokenError, TokenManager,
};
use serde_json::{json, Value};

/// A parsed `WWW-Authenticate: Bearer ...` challenge.
#[derive(Debug, Clone, PartialEq)]
pub struct BearerChallenge {
    pub realm: Option<String>,
    /// RFC 9728 `resource_metadata` URL pointing at the protected-resource doc.
    pub resource_metadata: Option<String>,
    /// RFC 6750 §3 `scope`: the scopes the server needs for this request.
    pub scope: Option<String>,
}

/// Parse a `WWW-Authenticate` header value, returning `Some` only for a
/// `Bearer` challenge (the only scheme the relay self-initiates on). Quoted
/// `auth-param` values are unquoted and may contain commas; for a repeated
/// param the first value wins. Only the first challenge in the value is read.
pub fn parse_bearer_challenge(header: &str) -> Option<BearerChallenge> {
    let trimmed = header.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bearer") {
        return None;
    }
    let rest = &trimmed[6..];
    // The scheme must be delimited by whitespace (or be the whole value), so
    // that e.g. "BearerToken" is not mistaken for the Bearer scheme.
    if let Some(c) = rest.chars().next() {
        if !c.is_whitespace() {
            return None;
        }
    }
    let mut realm = None;
    let mut resource_metadata = None;
    let mut scope = None;
    for part in split_unquoted_commas(rest) {
        let part = part.trim();
        // A token followed by whitespace (`Bearer realm=...`) or a bare token
        // (`Basic`) starts the next challenge; its params are not ours.
        let key = part.split_once('=').map_or(part, |(k, _)| k).trim();
        if key.contains(char::is_whitespace) || (!part.contains('=') && !part.is_empty()) {
            break;
        }
        if let Some((k, v)) = part.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').to_string();
            let slot = match key.as_str() {
                "realm" => &mut realm,
                "resource_metadata" => &mut resource_metadata,
                "scope" => &mut scope,
                _ => continue,
            };
            slot.get_or_insert(val);
        }
    }
    Some(BearerChallenge {
        realm,
        resource_metadata,
        scope,
    })
}

/// Split `auth-param`s on commas that are outside double quotes.
fn split_unquoted_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// The 401-only interception policy: a tool-call outcome is intercepted ONLY
/// when it is a hard `HTTP 401`. Everything else — including a 200 JSON-RPC
/// result carrying `isError: true` (which surfaces as `Ok(_)`) — is passed
/// through unchanged. This is the deliberate "no 200-`isError` body sniffing"
/// rule from the spec.
pub fn should_intercept_outcome(result: &Result<Value, AdapterError>) -> bool {
    matches!(result, Err(AdapterError::HttpError { status: 401, .. }))
}

/// Build the downstream-facing tool result that surfaces an `authorize_url` to
/// a headless client.
///
/// Returns an MCP `CallToolResult`-shaped value with `isError: true` so the
/// model/CLI sees an actionable "open this to sign in" instruction instead of a
/// protocol-level failure. The same URL is surfaced regardless of how it is
/// opened (desktop auto-open vs a printed line). The raw upstream `401` /
/// `WWW-Authenticate` challenge is deliberately NOT included — downstream
/// clients must never see the upstream credential challenge.
pub fn surface_authorize_url(authorize_url: &str) -> Value {
    let text = format!(
        "Sign-in required to use this tool. Open the following URL in a browser to authorize, \
         then retry the tool call:\n\n{}",
        authorize_url
    );
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

/// Build the downstream-facing tool result for when a sign-in is required but
/// the relay could not start the OAuth flow (e.g. discovery or DCR failed).
///
/// Like [`surface_authorize_url`], this returns an MCP `CallToolResult`-shaped
/// value with `isError: true` carrying an actionable, sanitized message. The
/// raw upstream `401` status and `WWW-Authenticate` challenge are deliberately
/// NOT included — downstream clients must never see the upstream credential
/// challenge. The underlying error is logged server-side (see
/// [`crate::adapter::http::HttpAdapter`]) rather than surfaced here.
pub fn surface_oauth_unavailable() -> Value {
    let text = "Sign-in is required to use this tool, but the sign-in flow could not be started \
         right now. Please retry in a moment; if the problem persists, contact the server \
         administrator.";
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

/// Errors raised while self-initiating the OAuth flow.
#[derive(Debug, thiserror::Error)]
pub enum JitError {
    #[error("WWW-Authenticate is not a Bearer challenge")]
    NotABearerChallenge,

    #[error("OAuth discovery failed: {0}")]
    Discovery(#[from] DiscoveryError),

    #[error("Dynamic client registration failed: {0}")]
    Dcr(#[from] dcr::DcrError),

    #[error("no client credentials: server does not support DCR and none are stored")]
    NoClientCredentials,
}

/// Self-initiation engine for a single endpoint. Holds the relay loopback port
/// and shared OAuth machinery so that [`JitInterceptor::intercept`] can run the
/// full discovery → DCR → authorize-URL flow without the desktop.
pub struct JitInterceptor {
    relay_port: u16,
    flow_manager: Arc<OAuthFlowManager>,
    token_manager: Option<Arc<TokenManager>>,
    allow_insecure_oauth: bool,
    state: RwLock<OAuthState>,
    authorize_url: RwLock<Option<String>>,
}

impl JitInterceptor {
    /// Construct a new interceptor.
    #[allow(dead_code)] // wired into the live call path by follow-up task 098e0e03
    pub fn new(
        relay_port: u16,
        flow_manager: Arc<OAuthFlowManager>,
        token_manager: Option<Arc<TokenManager>>,
        allow_insecure_oauth: bool,
    ) -> Self {
        Self {
            relay_port,
            flow_manager,
            token_manager,
            allow_insecure_oauth,
            state: RwLock::new(OAuthState::Disconnected),
            authorize_url: RwLock::new(None),
        }
    }

    /// Current lifecycle state. Becomes [`OAuthState::NeedsLogin`] after a
    /// successful intercept. SEAM (098e0e03): the follow-up reads this.
    #[allow(dead_code)]
    pub async fn state(&self) -> OAuthState {
        self.state.read().await.clone()
    }

    /// The authorize URL produced by the most recent successful intercept.
    /// SEAM (098e0e03): the follow-up surfaces this to the client + retries.
    #[allow(dead_code)]
    pub async fn pending_authorize_url(&self) -> Option<String> {
        self.authorize_url.read().await.clone()
    }

    /// The retry-after-sign-in seam: load the currently stored bearer access
    /// token for `endpoint_name`, if a valid (unexpired) one has been persisted.
    ///
    /// After the human completes the loopback `/oauth/callback`, the callback
    /// handler exchanges the code for tokens and saves them to disk via the
    /// shared [`TokenManager`] keyed by the endpoint name. A subsequent retry of
    /// the same tool call then picks the token up here and injects it as a
    /// `Bearer` header (see `HttpAdapter::send_request`), so the call succeeds
    /// without re-triggering the JIT flow. Returns `None` when no token manager
    /// is attached, no token is stored, or the stored token has expired.
    pub async fn current_bearer(&self, endpoint_name: &str) -> Option<String> {
        let tm = self.token_manager.as_ref()?;
        let tokens = tm.load(endpoint_name).await.ok().flatten()?;
        if !tokens.is_valid() {
            return None;
        }
        Some(tokens.access_token)
    }

    /// Self-initiate the OAuth flow for a gated 401.
    ///
    /// Runs RFC 9728 → 8414 discovery against the resource (preferring the
    /// `resource_metadata` origin from the challenge), dynamically registers a
    /// client (RFC 7591) when needed, composes a PKCE authorize URL with the
    /// relay loopback `redirect_uri`, and registers the pending flow so the
    /// `/oauth/callback` handler can complete the exchange. On success the
    /// interceptor transitions to [`OAuthState::NeedsLogin`] and stores the
    /// authorize URL; the URL is also returned for convenience.
    pub async fn intercept(
        &self,
        resource_url: &str,
        www_authenticate: &str,
        endpoint_name: &str,
    ) -> Result<String, JitError> {
        let challenge =
            parse_bearer_challenge(www_authenticate).ok_or(JitError::NotABearerChallenge)?;

        // Prefer the RFC 9728 `resource_metadata` URL from the challenge and
        // honor its FULL path: per RFC 9728 the protected-resource metadata may
        // live at a path-based location (e.g.
        // `…/.well-known/oauth-protected-resource/<resource-path>`), so we fetch
        // the exact document the server pointed us at rather than re-deriving
        // the conventional well-known location from its origin. Fall back to the
        // resource (endpoint) URL when the challenge carries no parseable
        // `resource_metadata`.
        let metadata_url = challenge
            .resource_metadata
            .as_deref()
            .filter(|m| Url::parse(m).is_ok());

        let disc = match metadata_url {
            Some(m) => {
                discovery::discover_oauth_server_from_metadata(
                    m,
                    resource_url,
                    self.allow_insecure_oauth,
                )
                .await?
            }
            None => {
                discovery::discover_oauth_server(resource_url, self.allow_insecure_oauth).await?
            }
        };

        let redirect_uri = format!("http://127.0.0.1:{}/oauth/callback", self.relay_port);

        let resolved = self
            .resolve_client(&disc, &redirect_uri, endpoint_name)
            .await?;
        let client_id = resolved.client_id;
        let client_secret = resolved.client_secret;
        let client_registration = resolved.registration;

        let pkce = PkceChallenge::generate();
        let code_challenge = pkce.code_challenge.clone();
        let state_param = self
            .flow_manager
            .start_flow(
                endpoint_name,
                &disc.token_endpoint,
                &client_id,
                client_secret.as_deref(),
                pkce,
                &redirect_uri,
                Some(&disc.issuer),
                disc.authorization_response_iss_parameter_supported,
            )
            .await;
        self.flow_manager
            .attach_resource(&state_param, disc.resource.as_deref())
            .await;

        // Choose the query separator based on whether the discovered
        // authorization endpoint already carries a query string; appending a
        // bare `?` to an endpoint that already has one would yield a malformed
        // double-`?` URL. Subsequent params (including `&scope=`) always use `&`
        // because at least one query param is present after this point.
        let sep = if disc.authorization_endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        let mut authorize_url = format!(
            "{}{}response_type=code&client_id={}&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256",
            disc.authorization_endpoint,
            sep,
            urlencoding(&client_id),
            urlencoding(&redirect_uri),
            urlencoding(&state_param),
            urlencoding(&code_challenge),
        );
        // Google needs `access_type=offline` for a refresh token (shared
        // helper); a JIT-initiated Google grant is access-token-only
        // without it.
        crate::oauth::append_google_authorize_params(
            &mut authorize_url,
            &disc.authorization_endpoint,
        );
        crate::oauth::append_resource_param(&mut authorize_url, disc.resource.as_deref());
        // Scope accumulation for step-up authorization: when this endpoint
        // already has a persisted token with a granted scope, request the
        // UNION of previously-granted scopes and the scopes we'd request today
        // so the user never silently loses access they already granted.
        let prior_scope = if let Some(ref tm) = self.token_manager {
            tm.load(endpoint_name)
                .await
                .ok()
                .flatten()
                .and_then(|t| t.scope)
        } else {
            None
        };
        // MCP scope selection: the challenge's `scope`, else the resource's
        // advertised `scopes_supported`. Both are auto-discovered (not user-
        // configured), so also include `offline_access` when advertised by the AS.
        let base_scope = match challenge.scope.as_deref().map(str::trim) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => disc.resource_scopes.join(" "),
        };
        let requested_scope =
            crate::token_manager::with_offline_access(&base_scope, &disc.scopes_supported);
        let merged_scope = merge_scopes(prior_scope.as_deref(), &requested_scope);
        if !merged_scope.is_empty() {
            authorize_url.push_str(&format!("&scope={}", urlencoding(&merged_scope)));
        }

        info!(
            endpoint = %endpoint_name,
            client_registration = client_registration.as_str(),
            "JIT OAuth self-initiated on upstream 401; authorize URL composed"
        );
        *self.state.write().await = OAuthState::NeedsLogin;
        *self.authorize_url.write().await = Some(authorize_url.clone());
        Ok(authorize_url)
    }

    /// Resolve client credentials for the flow following the shared fallback
    /// chain **pre-registered → CIMD → DCR** (JIT never supplies a manual
    /// client_id). Pre-registered creds are reused only when issuer-bound to the
    /// current AS; when the AS advertises a Client ID Metadata Document, the
    /// relay authenticates as a zero-config public client (no secret, no DCR).
    /// Freshly resolved DCR/CIMD credentials are persisted when a token manager
    /// is available so future refresh / re-auth can find them.
    async fn resolve_client(
        &self,
        disc: &DiscoveryResult,
        redirect_uri: &str,
        endpoint_name: &str,
    ) -> Result<ResolvedClient, JitError> {
        // Pre-registered (issuer-bound) stored credentials, validated for reuse.
        //
        // The issuer-mismatch discard only fires for DCR-provenanced records
        // (`registered_via_dcr == true`). Manually-supplied credentials and
        // legacy files (which deserialize with `registered_via_dcr = false`)
        // are reused unconditionally — auto-discarding them and re-registering
        // would break the "manual credentials survive" promise.
        //
        // A DCR-provenanced record with an empty `client_id` is a
        // post-self-heal tombstone left by `clear_dcr_requesting_client`
        // (issuer cleared, resource pair possibly preserved). Its
        // `issuer == None` would satisfy `dcr_issuer_allows_reuse`, but
        // the empty id is not a usable requesting client — treat it as
        // absent so JIT falls through to CIMD / fresh DCR registration.
        let preregistered = if let Some(ref tm) = self.token_manager {
            match tm.load_dcr(endpoint_name).await {
                Ok(Some(creds)) => {
                    let issuer_allows_reuse = dcr_issuer_allows_reuse(
                        creds.issuer.as_deref(),
                        Some(disc.issuer.as_str()),
                    );
                    let is_dcr_tombstone = creds.registered_via_dcr && creds.client_id.is_empty();
                    if is_dcr_tombstone {
                        info!(
                            endpoint = %endpoint_name,
                            "DCR post-self-heal tombstone detected; falling through to CIMD/DCR"
                        );
                        None
                    } else if !creds.registered_via_dcr || issuer_allows_reuse {
                        Some((creds.client_id, creds.client_secret))
                    } else {
                        info!(
                            endpoint = %endpoint_name,
                            stored_issuer = ?creds.issuer,
                            current_issuer = %disc.issuer,
                            "DCR credential issuer changed; discarding stored credentials and re-registering"
                        );
                        None
                    }
                }
                _ => None,
            }
        } else {
            None
        };

        let allow_insecure = self.allow_insecure_oauth;
        let resolved = client::resolve_client(
            client::ClientInputs {
                explicit_manual: None,
                preregistered,
                cimd_supported: disc.client_id_metadata_document_supported,
                registration_endpoint: disc.registration_endpoint.clone(),
            },
            |reg_endpoint| async move {
                let resp: ClientRegistrationResponse = dcr::register_client(
                    &reg_endpoint,
                    redirect_uri,
                    endpoint_name,
                    allow_insecure,
                )
                .await?;
                Ok::<_, dcr::DcrError>(client::DcrOutcome {
                    client_id: resp.client_id,
                    client_secret: resp.client_secret,
                    client_secret_expires_at: resp.client_secret_expires_at,
                })
            },
        )
        .await
        .map_err(|e| match e {
            client::ClientResolveError::Dcr(e) => JitError::Dcr(e),
            client::ClientResolveError::NoCredentials => JitError::NoClientCredentials,
        })?;

        // Persist freshly-resolved credentials (DCR or CIMD) so future refresh /
        // re-auth can find the client_id. Pre-registered creds are already
        // stored; CIMD persists the constant client_id as a public client.
        //
        // Use `update_dcr` (compare-and-update under the DCR write lock) so a
        // concurrent `POST /credentials` write that landed between our
        // `load_dcr` above and this persist survives, and so any resource_*
        // pair (operator-set MAS registration; distinct from the requesting
        // client) already on disk — including one carried by a post-self-heal
        // tombstone we just resolved through — is preserved. Round-4
        // finding R4-2.
        if matches!(
            resolved.registration,
            ClientRegistration::Dcr | ClientRegistration::Cimd
        ) {
            if let Some(ref tm) = self.token_manager {
                let new_client_id = resolved.client_id.clone();
                let new_client_secret = resolved.client_secret.clone();
                let expires_at = resolved.client_secret_expires_at;
                let bind_issuer = disc.issuer.clone();
                let is_dcr = matches!(resolved.registration, ClientRegistration::Dcr);
                let update_res: Result<Option<DcrCredentials>, TokenError> = tm
                    .update_dcr(endpoint_name, |current| {
                        let (resource_client_id, resource_client_secret) = current
                            .map(|c| (c.resource_client_id, c.resource_client_secret))
                            .unwrap_or_default();
                        Ok(Some(DcrCredentials {
                            client_id: new_client_id.clone(),
                            client_secret: new_client_secret.clone(),
                            client_secret_expires_at: expires_at,
                            registered_at: now_secs(),
                            issuer: Some(bind_issuer.clone()),
                            resource_client_id,
                            resource_client_secret,
                            // Only true DCR (RFC 7591) counts as DCR
                            // provenance; CIMD-resolved clients are never
                            // auto-discarded.
                            registered_via_dcr: is_dcr,
                        }))
                    })
                    .await;
                if let Err(e) = update_res {
                    warn!(error = %e, "failed to persist JIT client credentials");
                }
            }
        }

        Ok(resolved)
    }
}

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // --- parse_bearer_challenge ---

    #[test]
    fn parse_bearer_with_realm_and_resource_metadata() {
        let h = r#"Bearer realm="FlightPoints", resource_metadata="https://mcpv1.flightpoints.com/.well-known/oauth-protected-resource""#;
        let c = parse_bearer_challenge(h).unwrap();
        assert_eq!(c.realm.as_deref(), Some("FlightPoints"));
        assert_eq!(
            c.resource_metadata.as_deref(),
            Some("https://mcpv1.flightpoints.com/.well-known/oauth-protected-resource")
        );
    }

    #[test]
    fn parse_bearer_scope() {
        let c = parse_bearer_challenge(
            r#"Bearer error="insufficient_scope", scope="files:read files:write", resource_metadata="https://x/m""#,
        )
        .unwrap();
        assert_eq!(c.scope.as_deref(), Some("files:read files:write"));
        assert_eq!(c.resource_metadata.as_deref(), Some("https://x/m"));
        assert!(parse_bearer_challenge("Bearer").unwrap().scope.is_none());
    }

    #[test]
    fn parse_bearer_quoted_commas_stay_in_value() {
        let c = parse_bearer_challenge(
            r#"Bearer scope="read,write", error_description="see https://x/doc?a=1, resource_metadata=https://evil/m""#,
        )
        .unwrap();
        assert_eq!(c.scope.as_deref(), Some("read,write"));
        assert!(c.resource_metadata.is_none());
    }

    #[test]
    fn parse_bearer_duplicate_params_first_wins() {
        let c = parse_bearer_challenge(r#"Bearer scope="a", scope="b""#).unwrap();
        assert_eq!(c.scope.as_deref(), Some("a"));
    }

    #[test]
    fn parse_bearer_stops_at_next_challenge() {
        let c = parse_bearer_challenge(
            r#"Bearer resource_metadata="https://example.test/a", Bearer realm="b", scope="b:admin""#,
        )
        .unwrap();
        assert_eq!(
            c.resource_metadata.as_deref(),
            Some("https://example.test/a")
        );
        assert!(c.realm.is_none());
        assert!(c.scope.is_none());

        let c =
            parse_bearer_challenge(r#"Bearer scope="a", DPoP algs="ES256", scope="b""#).unwrap();
        assert_eq!(c.scope.as_deref(), Some("a"));
    }

    #[test]
    fn parse_bearer_scheme_only() {
        let c = parse_bearer_challenge("Bearer").unwrap();
        assert!(c.realm.is_none());
        assert!(c.resource_metadata.is_none());
    }

    #[test]
    fn parse_bearer_case_insensitive() {
        let c = parse_bearer_challenge(
            "bearer resource_metadata=https://x/.well-known/oauth-protected-resource",
        )
        .unwrap();
        assert_eq!(
            c.resource_metadata.as_deref(),
            Some("https://x/.well-known/oauth-protected-resource")
        );
    }

    #[test]
    fn parse_rejects_non_bearer() {
        assert!(parse_bearer_challenge("Basic realm=\"x\"").is_none());
        // A token that merely starts with "Bearer" but isn't the scheme.
        assert!(parse_bearer_challenge("BearerToken foo=bar").is_none());
        assert!(parse_bearer_challenge("").is_none());
    }

    // --- should_intercept_outcome: the 401-only policy ---

    #[test]
    fn intercept_only_on_http_401() {
        assert!(should_intercept_outcome(&Err(AdapterError::HttpError {
            status: 401,
            body: String::new(),
        })));
        assert!(!should_intercept_outcome(&Err(AdapterError::HttpError {
            status: 403,
            body: String::new(),
        })));
    }

    /// A 200 JSON-RPC result carrying `isError: true` surfaces as `Ok(_)` and
    /// MUST be passed through unchanged (NOT intercepted) — the deliberate
    /// 401-only policy with no 200-`isError` body sniffing.
    #[test]
    fn two_hundred_is_error_is_not_intercepted() {
        let ok = Ok(json!({
            "isError": true,
            "content": [{ "type": "text", "text": "Sign in required… sign in via OAuth" }]
        }));
        assert!(!should_intercept_outcome(&ok));
    }

    // --- surface_oauth_unavailable: sanitized failure surface ---

    /// The sign-in-unavailable surface must be an actionable `isError: true`
    /// tool result that NEVER leaks the raw upstream `401` status or the
    /// `WWW-Authenticate` challenge text downstream.
    #[test]
    fn surface_oauth_unavailable_is_sanitized() {
        let v = surface_oauth_unavailable();
        assert_eq!(v["isError"], json!(true));
        let text = v["content"][0]["text"]
            .as_str()
            .expect("text content present");
        let lower = text.to_ascii_lowercase();
        assert!(!text.contains("401"), "must not leak status code: {}", text);
        assert!(
            !lower.contains("www-authenticate"),
            "must not leak challenge header: {}",
            text
        );
        assert!(
            lower.contains("sign-in") || lower.contains("sign in"),
            "should be actionable: {}",
            text
        );
    }

    // --- self-initiation engine integration ---

    /// Spawn an axum fixture on `127.0.0.1:0` advertising full standard OAuth:
    /// RFC 9728 protected-resource metadata, RFC 8414 AS metadata (S256), and
    /// an RFC 7591 registration endpoint that — like Flightpoints — returns a
    /// `client_secret` even though `none` was requested.
    async fn spawn_oauth_fixture() -> (String, tokio::task::JoinHandle<()>) {
        use axum::extract::State;
        use axum::routing::{get, post};
        use axum::{Json, Router};

        async fn protected_resource(State(base): State<String>) -> Json<Value> {
            Json(json!({
                "resource": base,
                "authorization_servers": [base],
                "bearer_methods_supported": ["header"],
                "scopes_supported": ["prm:read", "prm:write"],
            }))
        }
        async fn auth_server(State(base): State<String>) -> Json<Value> {
            Json(json!({
                "issuer": base,
                "authorization_endpoint": format!("{}/authorize", base),
                "token_endpoint": format!("{}/token", base),
                "registration_endpoint": format!("{}/register", base),
                "code_challenge_methods_supported": ["S256"],
                "scopes_supported": ["read", "write"],
            }))
        }
        async fn register() -> Json<Value> {
            Json(json!({
                "client_id": "jit-client-123",
                "client_secret": "jit-secret-456",
                "client_secret_expires_at": 0,
            }))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let router = Router::new()
            .route(
                "/.well-known/oauth-protected-resource",
                get(protected_resource),
            )
            .route("/.well-known/oauth-authorization-server", get(auth_server))
            .route("/register", post(register))
            .with_state(base.clone());
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        (base, handle)
    }

    #[tokio::test]
    async fn intercept_401_transitions_to_needs_login_and_produces_authorize_url() {
        let (base, server) = spawn_oauth_fixture().await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        // allow_insecure_oauth=true so the loopback fixture passes the SSRF guard.
        let interceptor = JitInterceptor::new(9400, flow_mgr.clone(), None, true);

        // Precondition: not yet in NeedsLogin.
        assert_ne!(interceptor.state().await, OAuthState::NeedsLogin);

        let www_authenticate = format!(
            "Bearer realm=\"Test\", resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            base
        );
        let resource_url = format!("{}/mcp", base);
        let authorize_url = interceptor
            .intercept(&resource_url, &www_authenticate, "flightpoints")
            .await
            .expect("intercept should self-initiate the OAuth flow");

        // Transitioned to NeedsLogin and stored the URL (the follow-up seam).
        assert_eq!(interceptor.state().await, OAuthState::NeedsLogin);
        assert_eq!(
            interceptor.pending_authorize_url().await.as_deref(),
            Some(authorize_url.as_str())
        );

        // The authorize URL targets the discovered endpoint and carries PKCE.
        assert!(
            authorize_url.starts_with(&format!("{}/authorize?", base)),
            "got: {}",
            authorize_url
        );
        let url = Url::parse(&authorize_url).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            q.get("client_id").map(String::as_str),
            Some("jit-client-123")
        );
        assert_eq!(
            q.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            q.get("redirect_uri").map(String::as_str),
            Some("http://127.0.0.1:9400/oauth/callback")
        );
        assert!(q.contains_key("code_challenge"));
        assert_eq!(
            q.get("resource"),
            Some(&base),
            "RFC 8707 resource from RFC 9728 metadata"
        );
        let state_param = q.get("state").expect("state param present").clone();

        // The pending flow carries the DCR-issued client_secret (honored even
        // though `none` was requested) and the discovered token endpoint.
        let flow = flow_mgr
            .consume_flow(&state_param)
            .await
            .expect("pending flow registered");
        assert_eq!(flow.endpoint_name, "flightpoints");
        assert_eq!(flow.client_id, "jit-client-123");
        assert_eq!(flow.client_secret.as_deref(), Some("jit-secret-456"));
        assert_eq!(flow.token_endpoint, format!("{}/token", base));
        assert_eq!(flow.redirect_uri, "http://127.0.0.1:9400/oauth/callback");
        assert_eq!(flow.resource.as_deref(), Some(base.as_str()));

        server.abort();
    }

    #[tokio::test]
    async fn intercept_rejects_non_bearer_challenge() {
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let interceptor = JitInterceptor::new(9400, flow_mgr, None, true);
        let err = interceptor
            .intercept("http://127.0.0.1:1/mcp", "Basic realm=\"x\"", "ep")
            .await
            .unwrap_err();
        assert!(matches!(err, JitError::NotABearerChallenge));
    }

    /// Spawn an OAuth fixture that additionally serves RFC 9728
    /// protected-resource metadata at a PATH-based well-known location
    /// (`/.well-known/oauth-protected-resource/{*tail}`) and lets the AS
    /// `authorization_endpoint` optionally carry a pre-existing query string.
    async fn spawn_oauth_fixture_ex(
        authorize_query: Option<&'static str>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::extract::State;
        use axum::routing::{get, post};
        use axum::{Json, Router};

        #[derive(Clone)]
        struct Cfg {
            base: String,
            authorize_query: Option<&'static str>,
        }

        async fn protected_resource(State(cfg): State<Cfg>) -> Json<Value> {
            Json(json!({
                "resource": cfg.base,
                "authorization_servers": [cfg.base],
                "bearer_methods_supported": ["header"],
                "scopes_supported": ["prm:read", "prm:write"],
            }))
        }
        async fn auth_server(State(cfg): State<Cfg>) -> Json<Value> {
            let authorization_endpoint = match cfg.authorize_query {
                Some(q) => format!("{}/authorize?{}", cfg.base, q),
                None => format!("{}/authorize", cfg.base),
            };
            Json(json!({
                "issuer": cfg.base,
                "authorization_endpoint": authorization_endpoint,
                "token_endpoint": format!("{}/token", cfg.base),
                "registration_endpoint": format!("{}/register", cfg.base),
                "code_challenge_methods_supported": ["S256"],
                "scopes_supported": ["read", "write"],
            }))
        }
        async fn register() -> Json<Value> {
            Json(json!({
                "client_id": "jit-client-123",
                "client_secret": "jit-secret-456",
                "client_secret_expires_at": 0,
            }))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let cfg = Cfg {
            base: base.clone(),
            authorize_query,
        };
        let router = Router::new()
            .route(
                "/.well-known/oauth-protected-resource",
                get(protected_resource),
            )
            .route(
                "/.well-known/oauth-protected-resource/{*tail}",
                get(protected_resource),
            )
            .route("/.well-known/oauth-authorization-server", get(auth_server))
            .route("/register", post(register))
            .with_state(cfg);
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        (base, handle)
    }

    /// Finding 2 (RFC 9728 path): when the challenge supplies a PATH-based
    /// `resource_metadata` URL, discovery must fetch that EXACT document — not
    /// the origin-rooted well-known location (which the fixture does NOT serve
    /// at root for this path), so honoring the path is what makes it succeed.
    #[tokio::test]
    async fn intercept_honors_path_based_resource_metadata() {
        let (base, server) = spawn_oauth_fixture_ex(None).await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let interceptor = JitInterceptor::new(9400, flow_mgr.clone(), None, true);

        let metadata_url = format!("{}/.well-known/oauth-protected-resource/tenant-a", base);
        let www_authenticate = format!("Bearer resource_metadata=\"{}\"", metadata_url);
        let resource_url = format!("{}/mcp", base);

        let authorize_url = interceptor
            .intercept(&resource_url, &www_authenticate, "tenant-a")
            .await
            .expect("intercept should honor the path-based resource_metadata URL");

        assert!(
            authorize_url.starts_with(&format!("{}/authorize?", base)),
            "got: {}",
            authorize_url
        );
        assert_eq!(interceptor.state().await, OAuthState::NeedsLogin);

        server.abort();
    }

    async fn intercept_scope(www_authenticate_extra: &str) -> Option<String> {
        let (base, server) = spawn_oauth_fixture().await;
        let interceptor = JitInterceptor::new(9400, Arc::new(OAuthFlowManager::new()), None, true);
        let www_authenticate = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"{}",
            base, www_authenticate_extra
        );
        let authorize_url = interceptor
            .intercept(&format!("{}/mcp", base), &www_authenticate, "ep")
            .await
            .expect("intercept should self-initiate the OAuth flow");
        server.abort();
        Url::parse(&authorize_url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "scope")
            .map(|(_, v)| v.into_owned())
    }

    /// MCP scope selection, step 1: the challenge's `scope` wins.
    #[tokio::test]
    async fn intercept_requests_challenge_scope_first() {
        assert_eq!(
            intercept_scope(", scope=\"files:read\"").await.as_deref(),
            Some("files:read")
        );
    }

    /// MCP scope selection, step 2: the resource's `scopes_supported`, never
    /// the authorization server's broader list.
    #[tokio::test]
    async fn intercept_falls_back_to_resource_scopes_not_as_scopes() {
        assert_eq!(
            intercept_scope("").await.as_deref(),
            Some("prm:read prm:write")
        );
    }

    async fn intercept_scope_with_metadata(
        www_authenticate_extra: &str,
        prm_scopes: Vec<&'static str>,
        as_scopes: Vec<&'static str>,
    ) -> Option<String> {
        use axum::routing::{get, post};
        use axum::{Json, Router};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let base_prm = base.clone();
        let base_as = base.clone();
        let router = Router::new()
            .route(
                "/.well-known/oauth-protected-resource",
                get(move || {
                    let base = base_prm.clone();
                    let prm_scopes = prm_scopes.clone();
                    async move {
                        let mut doc = json!({
                            "resource": base,
                            "authorization_servers": [base],
                            "bearer_methods_supported": ["header"],
                        });
                        if !prm_scopes.is_empty() {
                            doc["scopes_supported"] = json!(prm_scopes);
                        }
                        Json(doc)
                    }
                }),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(move || {
                    let base = base_as.clone();
                    let as_scopes = as_scopes.clone();
                    async move {
                        Json(json!({
                            "issuer": base,
                            "authorization_endpoint": format!("{}/authorize", base),
                            "token_endpoint": format!("{}/token", base),
                            "registration_endpoint": format!("{}/register", base),
                            "code_challenge_methods_supported": ["S256"],
                            "scopes_supported": as_scopes,
                        }))
                    }
                }),
            )
            .route(
                "/register",
                post(|| async {
                    Json(json!({
                        "client_id": "jit-client-123",
                        "client_secret_expires_at": 0,
                    }))
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let interceptor = JitInterceptor::new(9400, Arc::new(OAuthFlowManager::new()), None, true);
        let www_authenticate = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"{}",
            base, www_authenticate_extra
        );
        let authorize_url = interceptor
            .intercept(&format!("{}/mcp", base), &www_authenticate, "ep")
            .await
            .expect("intercept should self-initiate the OAuth flow");
        server.abort();
        Url::parse(&authorize_url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "scope")
            .map(|(_, v)| v.into_owned())
    }

    /// JIT challenge and PRM scopes are both auto-discovered: append
    /// `offline_access` when the AS advertises it, but never into an empty scope.
    #[tokio::test]
    async fn intercept_appends_offline_access_when_as_advertises_it() {
        assert_eq!(
            intercept_scope_with_metadata(
                "",
                vec!["openid"],
                vec!["openid", "email", "offline_access"],
            )
            .await
            .as_deref(),
            Some("openid offline_access")
        );
        assert_eq!(
            intercept_scope_with_metadata(
                ", scope=\"files:read\"",
                vec!["openid"],
                vec!["openid", "offline_access"],
            )
            .await
            .as_deref(),
            Some("files:read offline_access")
        );
        assert_eq!(
            intercept_scope_with_metadata("", vec![], vec!["openid", "offline_access"]).await,
            None
        );
    }

    /// Finding 3 (authorize-URL query separator): when the discovered
    /// `authorization_endpoint` already contains a `?query`, the composed
    /// authorize URL must remain valid — exactly one `?`, the pre-existing
    /// param preserved, and all PKCE params present.
    #[tokio::test]
    async fn intercept_authorize_endpoint_with_existing_query_stays_valid() {
        let (base, server) = spawn_oauth_fixture_ex(Some("audience=test-aud")).await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let interceptor = JitInterceptor::new(9400, flow_mgr.clone(), None, true);

        let www_authenticate = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            base
        );
        let resource_url = format!("{}/mcp", base);

        let authorize_url = interceptor
            .intercept(&resource_url, &www_authenticate, "ep")
            .await
            .expect("intercept should self-initiate the OAuth flow");

        assert_eq!(
            authorize_url.matches('?').count(),
            1,
            "exactly one '?' expected, got: {}",
            authorize_url
        );
        let url = Url::parse(&authorize_url).expect("authorize URL must be parseable");
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q.get("audience").map(String::as_str), Some("test-aud"));
        assert_eq!(q.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            q.get("client_id").map(String::as_str),
            Some("jit-client-123")
        );
        assert_eq!(
            q.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(q.contains_key("code_challenge"));
        assert!(q.contains_key("scope"));

        server.abort();
    }

    /// Spawn an OAuth fixture whose AS advertises a Client ID Metadata Document
    /// (`client_id_metadata_document_supported: true`) and serves NO
    /// registration endpoint — so any DCR attempt would 404. This makes the
    /// CIMD path the only way to succeed.
    async fn spawn_oauth_fixture_cimd() -> (String, tokio::task::JoinHandle<()>) {
        use axum::extract::State;
        use axum::routing::get;
        use axum::{Json, Router};

        async fn protected_resource(State(base): State<String>) -> Json<Value> {
            Json(json!({
                "resource": base,
                "authorization_servers": [base],
                "bearer_methods_supported": ["header"],
            }))
        }
        async fn auth_server(State(base): State<String>) -> Json<Value> {
            Json(json!({
                "issuer": base,
                "authorization_endpoint": format!("{}/authorize", base),
                "token_endpoint": format!("{}/token", base),
                "code_challenge_methods_supported": ["S256"],
                "scopes_supported": ["read", "write"],
                "client_id_metadata_document_supported": true,
            }))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let router = Router::new()
            .route(
                "/.well-known/oauth-protected-resource",
                get(protected_resource),
            )
            .route("/.well-known/oauth-authorization-server", get(auth_server))
            .with_state(base.clone());
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        (base, handle)
    }

    /// When the AS advertises CIMD and there is no pre-registered client, the
    /// authorize URL's `client_id` is the Endara CIMD URL — no DCR is attempted
    /// (the fixture serves no `/register`), and the pending flow carries no
    /// client_secret (public client).
    /// R3-2: a post-self-heal DCR tombstone (`registered_via_dcr = true`,
    /// `client_id = ""`, `issuer = None`) must NOT be reused as
    /// pre-registered credentials — JIT must fall through to fresh DCR
    /// registration and the resulting authorize URL must carry the newly
    /// minted client_id, not an empty one.
    #[tokio::test]
    async fn intercept_falls_through_to_dcr_when_stored_creds_are_tombstone() {
        let (base, server) = spawn_oauth_fixture().await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        // Seed the post-self-heal tombstone shape that
        // `clear_dcr_requesting_client` leaves on disk.
        let tombstone = DcrCredentials {
            client_id: String::new(),
            client_secret: None,
            client_secret_expires_at: 0,
            registered_at: 0,
            issuer: None,
            resource_client_id: None,
            resource_client_secret: None,
            registered_via_dcr: true,
        };
        tm.save_dcr("tombstone-ep", &tombstone).await.unwrap();

        let interceptor = JitInterceptor::new(9400, flow_mgr.clone(), Some(tm.clone()), true);

        let www_authenticate = format!(
            "Bearer realm=\"Test\", resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            base
        );
        let resource_url = format!("{}/mcp", base);
        let authorize_url = interceptor
            .intercept(&resource_url, &www_authenticate, "tombstone-ep")
            .await
            .expect("intercept should fall through to fresh DCR registration");

        let url = Url::parse(&authorize_url).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            q.get("client_id").map(String::as_str),
            Some("jit-client-123"),
            "tombstone must be treated as absent; fresh DCR client_id must appear in the authorize URL"
        );
        // And the DCR file has been rewritten with the fresh id.
        let stored = tm.load_dcr("tombstone-ep").await.unwrap().unwrap();
        assert_eq!(stored.client_id, "jit-client-123");
        assert!(stored.registered_via_dcr);

        server.abort();
    }

    /// Round-4 finding R4-2: a JIT-driven fresh DCR persist on top of a
    /// post-self-heal tombstone that already carries an operator-set
    /// `resource_client_id`/`resource_client_secret` pair must PRESERVE the
    /// resource pair on the freshly-written record (via `update_dcr`),
    /// exactly like the interactive re-registration path in `management.rs`.
    #[tokio::test]
    async fn intercept_dcr_persist_preserves_resource_pair_on_tombstone() {
        let (base, server) = spawn_oauth_fixture().await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TokenManager::new(tmp.path().to_path_buf()));
        // Post-self-heal tombstone that ALSO carries an operator-set MAS
        // resource pair — a distinct registration that must survive the
        // fresh DCR persist.
        let tombstone = DcrCredentials {
            client_id: String::new(),
            client_secret: None,
            client_secret_expires_at: 0,
            registered_at: 0,
            issuer: None,
            resource_client_id: Some("mas-resource-client".to_string()),
            resource_client_secret: Some("mas-resource-secret".to_string()),
            registered_via_dcr: true,
        };
        tm.save_dcr("tombstone-mixed-ep", &tombstone).await.unwrap();

        let interceptor = JitInterceptor::new(9400, flow_mgr.clone(), Some(tm.clone()), true);
        let www_authenticate = format!(
            "Bearer realm=\"Test\", resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            base
        );
        let resource_url = format!("{}/mcp", base);
        let _ = interceptor
            .intercept(&resource_url, &www_authenticate, "tombstone-mixed-ep")
            .await
            .expect("intercept should fall through to fresh DCR registration");

        let stored = tm.load_dcr("tombstone-mixed-ep").await.unwrap().unwrap();
        assert_eq!(stored.client_id, "jit-client-123");
        assert!(stored.registered_via_dcr);
        assert_eq!(
            stored.resource_client_id.as_deref(),
            Some("mas-resource-client"),
            "operator-set MAS resource pair must survive JIT fresh-DCR persist"
        );
        assert_eq!(
            stored.resource_client_secret.as_deref(),
            Some("mas-resource-secret")
        );

        server.abort();
    }

    #[tokio::test]
    async fn intercept_uses_cimd_client_id_when_advertised() {
        let (base, server) = spawn_oauth_fixture_cimd().await;
        let flow_mgr = Arc::new(OAuthFlowManager::new());
        let interceptor = JitInterceptor::new(9400, flow_mgr.clone(), None, true);

        let www_authenticate = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            base
        );
        let resource_url = format!("{}/mcp", base);

        let authorize_url = interceptor
            .intercept(&resource_url, &www_authenticate, "cimd-ep")
            .await
            .expect("intercept should self-initiate via CIMD");

        assert_eq!(interceptor.state().await, OAuthState::NeedsLogin);

        let url = Url::parse(&authorize_url).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            q.get("client_id").map(String::as_str),
            Some(client::ENDARA_CLIENT_METADATA_URL)
        );
        // The URL-encoded CIMD URL must appear verbatim in the raw query string.
        assert!(
            authorize_url
                .contains("client_id=https%3A%2F%2Fwww.endara.ai%2Foauth%2Fclient-metadata.json"),
            "got: {}",
            authorize_url
        );

        let state_param = q.get("state").expect("state param present").clone();
        let flow = flow_mgr
            .consume_flow(&state_param)
            .await
            .expect("pending flow registered");
        assert_eq!(flow.client_id, client::ENDARA_CLIENT_METADATA_URL);
        assert!(flow.client_secret.is_none(), "CIMD is a public client");

        server.abort();
    }
}
