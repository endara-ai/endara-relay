//! Integration test: POST /api/oauth/setup advanced fields.
//!
//! Exercises the path where the caller provides explicit `client_id` /
//! `client_secret` in the setup request, which should bypass DCR entirely.

mod common;

use endara_relay::config::{Config, EndpointConfig, ObservabilityConfig, RelayConfig, Transport};
use endara_relay::management::{management_routes, ManagementState};
use endara_relay::oauth::{OAuthFlowManager, OAuthSetupManager};
use endara_relay::registry::AdapterRegistry;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use common::mock_oauth_server::MockOAuthServer;

fn empty_config() -> Config {
    Config {
        relay: RelayConfig {
            machine_name: "test-machine".to_string(),
            local_js_execution: None,
            token_dir: None,
            allow_insecure_oauth: Some(true),
            toon_output: None,
            startup_init_timeout_secs: None,
            session_identity_max_sessions: None,
            validate_inputs: None,
            observability: ObservabilityConfig::default(),
            log_retention_days: None,
            write_dirs: None,
            listen_ips: None,
        },
        endpoints: vec![EndpointConfig {
            name: "echo".to_string(),
            description: None,
            tool_prefix: None,
            transport: Transport::Stdio,
            command: Some("echo".to_string()),
            args: Some(vec!["hello".to_string()]),
            url: None,
            env: None,
            headers: None,
            disabled: false,
            disabled_tools: Vec::new(),
            oauth_server_url: None,
            client_id: None,
            client_secret: None,
            scopes: None,
            token_endpoint: None,
            server_type_override: None,
            isolation: None,
            container_image: None,
            mounts: None,
            auth: None,
        }],
        profiles: None,
        organizations: Vec::new(),
    }
}

async fn start_setup_server() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let registry = Arc::new(AdapterRegistry::new());
    let state = ManagementState {
        registry,
        config: Arc::new(RwLock::new(empty_config())),
        start_time: Instant::now(),
        config_path: None,
        oauth_flow_manager: Some(Arc::new(OAuthFlowManager::new())),
        relay_port: 9400,
        oauth_adapter_inners: None,
        token_manager: None,
        setup_manager: Some(Arc::new(OAuthSetupManager::new())),
        profile_registry: None,
        event_bus: None,
    };

    let app = management_routes(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    (addr, handle)
}

#[tokio::test]
async fn oauth_setup_with_client_id_skips_dcr() {
    let mock = MockOAuthServer::start().await;
    let (addr, _handle) = start_setup_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("http://{}/api/oauth/setup", addr))
        .json(&json!({
            "name": "manual-creds",
            "url": mock.base_url(),
            "client_id": "user-supplied-client",
            "client_secret": "user-supplied-secret",
            "scopes": ["read", "write"],
        }))
        .send()
        .await
        .expect("setup request failed");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();

    assert_eq!(body["status"], "awaiting_auth");
    assert!(body["session_id"].as_str().is_some());
    let authorize_url = body["authorize_url"]
        .as_str()
        .expect("authorize_url present");
    assert!(authorize_url.contains("client_id=user-supplied-client"));
    assert!(authorize_url.contains("response_type=code"));
    assert!(authorize_url.contains("code_challenge_method=S256"));
    // Scopes were forwarded (form-urlencoded: spaces become '+')
    assert!(authorize_url.contains("scope=read+write"));
    assert_eq!(body["dcr_error"], Value::Null);
    assert_eq!(body["discovery"]["dcr_used"], false);

    // DCR endpoint must not have been called when client_id is supplied.
    let register_calls = mock.requests_to("/register").await;
    assert!(
        register_calls.is_empty(),
        "expected DCR /register to be skipped, got {} calls",
        register_calls.len()
    );
}

#[tokio::test]
async fn oauth_setup_without_client_id_still_uses_dcr() {
    let mock = MockOAuthServer::start().await;
    let (addr, _handle) = start_setup_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("http://{}/api/oauth/setup", addr))
        .json(&json!({
            "name": "auto-dcr",
            "url": mock.base_url(),
        }))
        .send()
        .await
        .expect("setup request failed");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "awaiting_auth");
    assert_eq!(body["discovery"]["dcr_used"], true);

    // DCR /register should have been called exactly once
    let register_calls = mock.requests_to("/register").await;
    assert_eq!(register_calls.len(), 1);
}

fn authorize_scope(authorize_url: &str) -> Option<String> {
    url::Url::parse(authorize_url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "scope")
        .map(|(_, v)| v.into_owned())
}

/// No scopes configured: the authorize URL requests the resource's
/// advertised `scopes_supported` (MCP scope selection), and the session
/// keeps no user scopes so commit does not pin the defaults into config.
#[tokio::test]
async fn oauth_setup_without_scopes_requests_resource_scopes() {
    let mock = MockOAuthServer::start().await;
    let (addr, _handle) = start_setup_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("http://{}/api/oauth/setup", addr))
        .json(&json!({ "name": "no-scopes", "url": mock.base_url() }))
        .send()
        .await
        .expect("setup request failed");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let authorize_url = body["authorize_url"].as_str().expect("authorize_url");
    assert_eq!(
        authorize_scope(authorize_url).as_deref(),
        Some("mcp:read mcp:write")
    );
}

/// Manual-credentials follow-up: the second authorize URL also falls back to
/// the resource's advertised scopes.
#[tokio::test]
async fn oauth_setup_credentials_without_scopes_requests_resource_scopes() {
    let mock = MockOAuthServer::start().await;
    mock.set_dcr_response(common::mock_oauth_server::DcrResponseMode::Error(
        axum::http::StatusCode::BAD_REQUEST,
        "registration disabled".into(),
    ))
    .await;
    let (addr, _handle) = start_setup_server().await;
    let client = reqwest::Client::new();

    let body: Value = client
        .post(format!("http://{}/api/oauth/setup", addr))
        .json(&json!({ "name": "manual-later", "url": mock.base_url() }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let setup_id: uuid::Uuid = body["session_id"]
        .as_str()
        .expect("session_id")
        .parse()
        .expect("valid setup UUID");

    let resp = client
        .post(format!(
            "http://{}/api/oauth/setup/{}/credentials",
            addr, setup_id
        ))
        .json(&json!({ "client_id": "manual-cid" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let authorize_url = body["authorize_url"].as_str().expect("authorize_url");
    assert_eq!(
        authorize_scope(authorize_url).as_deref(),
        Some("mcp:read mcp:write")
    );
}

/// Auto-discovered scopes append `offline_access` when the AS advertises it
/// (e.g. Vercel / Granola split metadata: PRM lists `openid`, AS lists `offline_access`).
#[tokio::test]
async fn oauth_setup_appends_offline_access_when_as_advertises_it() {
    let mock = MockOAuthServer::start().await;
    mock.set_prm_scopes(vec!["openid".into()]).await;
    mock.set_as_scopes(vec![
        "openid".into(),
        "email".into(),
        "offline_access".into(),
    ])
    .await;
    let (addr, _handle) = start_setup_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("http://{}/api/oauth/setup", addr))
        .json(&json!({ "name": "vercel-style", "url": mock.base_url() }))
        .send()
        .await
        .expect("setup request failed");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let authorize_url = body["authorize_url"].as_str().expect("authorize_url");
    assert_eq!(
        authorize_scope(authorize_url).as_deref(),
        Some("openid offline_access")
    );
}

/// Explicitly configured scopes are sent verbatim even when the AS advertises `offline_access`.
#[tokio::test]
async fn oauth_setup_configured_scopes_do_not_append_offline_access() {
    let mock = MockOAuthServer::start().await;
    mock.set_prm_scopes(vec!["openid".into()]).await;
    mock.set_as_scopes(vec!["openid".into(), "offline_access".into()])
        .await;
    let (addr, _handle) = start_setup_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("http://{}/api/oauth/setup", addr))
        .json(&json!({
            "name": "explicit-scopes",
            "url": mock.base_url(),
            "scopes": ["openid"],
        }))
        .send()
        .await
        .expect("setup request failed");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let authorize_url = body["authorize_url"].as_str().expect("authorize_url");
    assert_eq!(authorize_scope(authorize_url).as_deref(), Some("openid"));
}

/// Empty PRM scopes must keep `scope` omitted even when the AS advertises `offline_access`.
#[tokio::test]
async fn oauth_setup_empty_prm_scopes_omits_scope_even_with_as_offline_access() {
    let mock = MockOAuthServer::start().await;
    mock.set_prm_scopes(Vec::new()).await;
    mock.set_as_scopes(vec!["openid".into(), "offline_access".into()])
        .await;
    let (addr, _handle) = start_setup_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("http://{}/api/oauth/setup", addr))
        .json(&json!({ "name": "empty-prm", "url": mock.base_url() }))
        .send()
        .await
        .expect("setup request failed");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let authorize_url = body["authorize_url"].as_str().expect("authorize_url");
    assert_eq!(authorize_scope(authorize_url), None);
}

/// Manual-credentials follow-up preserves AS `scopes_supported` on the session
/// and appends `offline_access` for auto-discovered scopes.
#[tokio::test]
async fn oauth_setup_credentials_appends_offline_access_when_as_advertises_it() {
    let mock = MockOAuthServer::start().await;
    mock.set_prm_scopes(vec!["openid".into()]).await;
    mock.set_as_scopes(vec!["openid".into(), "offline_access".into()])
        .await;
    mock.set_dcr_response(common::mock_oauth_server::DcrResponseMode::Error(
        axum::http::StatusCode::BAD_REQUEST,
        "registration disabled".into(),
    ))
    .await;
    let (addr, _handle) = start_setup_server().await;
    let client = reqwest::Client::new();

    let body: Value = client
        .post(format!("http://{}/api/oauth/setup", addr))
        .json(&json!({ "name": "manual-offline", "url": mock.base_url() }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let setup_id: uuid::Uuid = body["session_id"]
        .as_str()
        .expect("session_id")
        .parse()
        .expect("valid setup UUID");

    let resp = client
        .post(format!(
            "http://{}/api/oauth/setup/{}/credentials",
            addr, setup_id
        ))
        .json(&json!({ "client_id": "manual-cid" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let authorize_url = body["authorize_url"].as_str().expect("authorize_url");
    assert_eq!(
        authorize_scope(authorize_url).as_deref(),
        Some("openid offline_access")
    );
}
