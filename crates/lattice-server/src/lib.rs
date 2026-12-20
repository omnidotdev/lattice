mod apq;
pub mod contracts;
mod cors;
mod csrf;
mod graphql;
mod limits;
mod mcp;
pub mod middleware;
mod playground;
mod rate_limit;
mod state;
mod subscriptions;

use axum::{
    Json, Router,
    extract::{State, WebSocketUpgrade},
    response::Response,
    routing::{get, post},
};

pub use state::{AppState, SharedState};

/// Handle WebSocket upgrade for GraphQL subscriptions.
async fn ws_upgrade(ws: WebSocketUpgrade, State(shared): State<SharedState>) -> Response {
    let state = shared.load_full();
    ws.protocols(["graphql-transport-ws"])
        .on_upgrade(move |socket| subscriptions::handle_socket(socket, state))
}

/// Liveness probe. Returns 200 while the process is serving requests. Mounted
/// outside the auth and rate-limit stack so orchestrator health checks never
/// require credentials or consume a rate-limit budget.
async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

/// Mount MCP routes if enabled in config.
fn mount_mcp(app: Router<SharedState>, state: &SharedState) -> Router<SharedState> {
    let Some(mcp_config) = &state.load().config.mcp else {
        return app;
    };

    if !mcp_config.enabled {
        return app;
    }

    let path = mcp_config.path.clone();
    tracing::info!(path = %path, "MCP server enabled");
    app.merge(Router::new().nest(&path, mcp::router()))
}

/// Mount the Prometheus `/metrics` endpoint if enabled in config.
fn mount_metrics(app: Router<SharedState>, state: &SharedState) -> Router<SharedState> {
    let enabled = state
        .load()
        .config
        .telemetry
        .as_ref()
        .and_then(|t| t.prometheus.as_ref())
        .is_some_and(|p| p.enabled);

    if !enabled {
        return app;
    }

    let prom = state
        .load()
        .config
        .telemetry
        .as_ref()
        .and_then(|t| t.prometheus.clone())
        .expect("checked above");

    lattice_telemetry::prometheus::install();
    tracing::info!(path = %prom.path, "prometheus metrics enabled");
    app.route(&prom.path, get(lattice_telemetry::prometheus::metrics_handler))
}

/// Build the axum router with all routes.
pub fn router(state: SharedState) -> Router {
    let mut app = Router::new().route("/graphql", post(graphql::handle).get(ws_upgrade));

    // Serve GraphiQL when playground is enabled (default: true).
    if state.load().config.server.playground.unwrap_or(true) {
        app = app.route("/", get(playground::graphiql));
    }

    // Apply CSRF protection (innermost — runs first on requests).
    app = app.layer(axum::middleware::from_fn_with_state(state.clone(), csrf::csrf));

    // Apply body size limits.
    app = app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        limits::body_size_limit,
    ));

    // Apply auth + rate-limit middleware.
    app = app
        .layer(axum::middleware::from_fn_with_state(state.clone(), middleware::auth))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            rate_limit::rate_limit,
        ));

    // Mount health + optional routes outside the auth/rate-limit stack.
    app = app.route("/health", get(health));
    app = mount_mcp(app, &state);
    app = mount_metrics(app, &state);

    // Apply CORS layer (outermost — wraps all routes including MCP and metrics).
    if let Some(cors_config) = &state.load().config.cors {
        tracing::info!("CORS protection enabled");
        app = app.layer(cors::build_cors_layer(cors_config));
    }

    app.with_state(state)
}

#[cfg(test)]
#[allow(clippy::significant_drop_tightening)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;
    use arc_swap::ArcSwap;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use lattice_rate_limit::{RateLimitError, RateLimitResult, RateLimiter};
    use tower::ServiceExt;

    /// Per-key window state for the in-memory rate limiter.
    struct WindowState {
        count: u64,
        window_start: u64,
    }

    /// In-memory rate limiter for testing purposes.
    struct InMemoryRateLimiter {
        store: Mutex<HashMap<String, WindowState>>,
    }

    impl InMemoryRateLimiter {
        fn new() -> Self {
            Self {
                store: Mutex::new(HashMap::new()),
            }
        }

        fn now_secs() -> u64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock before UNIX epoch")
                .as_secs()
        }
    }

    impl RateLimiter for InMemoryRateLimiter {
        fn check(
            &self,
            key: &str,
            max_requests: u64,
            window_seconds: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<RateLimitResult, RateLimitError>> + Send + '_>>
        {
            let key = key.to_owned();

            Box::pin(async move {
                let mut store = self.store.lock().map_err(|e| RateLimitError::Backend(e.to_string()))?;

                let now = Self::now_secs();
                let window_start = now - (now % window_seconds);

                let state = store
                    .entry(key)
                    .or_insert_with(|| WindowState { count: 0, window_start });

                if state.window_start != window_start {
                    state.count = 0;
                    state.window_start = window_start;
                }

                state.count += 1;

                let allowed = state.count <= max_requests;
                let remaining = if allowed { max_requests - state.count } else { 0 };
                let reset_after = window_seconds - (now - window_start);

                Ok(RateLimitResult {
                    allowed,
                    limit: max_requests,
                    remaining,
                    reset_after,
                })
            })
        }
    }

    fn test_config() -> lattice_config::Config {
        serde_yaml::from_str(
            r#"
server:
  listen: "0.0.0.0:4000"
supergraph:
  path: ./supergraph.graphql
"#,
        )
        .unwrap()
    }

    fn test_state() -> SharedState {
        std::sync::Arc::new(ArcSwap::from(std::sync::Arc::new(AppState::new(test_config(), None))))
    }

    #[tokio::test]
    async fn graphql_endpoint_accepts_post() {
        let app = router(test_state());
        let body = serde_json::json!({ "query": "{ __typename }" });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn graphql_endpoint_returns_json() {
        let app = router(test_state());
        let body = serde_json::json!({ "query": "{ __typename }" });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let content_type = response.headers().get("content-type").unwrap().to_str().unwrap();
        assert!(content_type.contains("application/json"));
    }

    #[tokio::test]
    async fn returns_error_without_supergraph() {
        let app = router(test_state());
        let body = serde_json::json!({ "query": "{ me { id } }" });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["errors"].is_array());
    }

    #[tokio::test]
    async fn health_endpoint_returns_ok_without_auth() {
        // Default-deny auth: /health must still answer 200 (mounted outside the
        // auth stack) so orchestrator probes work without credentials.
        let config: lattice_config::Config = serde_yaml::from_str(
            r#"
server:
  listen: "0.0.0.0:4000"
supergraph:
  path: ./supergraph.graphql
auth:
  default: deny
  api_keys:
    header_name: X-API-Key
    keys:
      - name: test-key
        value: secret-123
"#,
        )
        .unwrap();
        let state: SharedState = std::sync::Arc::new(ArcSwap::from(std::sync::Arc::new(AppState::new(config, None))));
        let app = router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
    }

    #[tokio::test]
    async fn apq_registers_with_body_then_serves_by_hash_alone() {
        let config: lattice_config::Config = serde_yaml::from_str(
            r#"
server:
  listen: "0.0.0.0:4000"
supergraph:
  path: ./supergraph.graphql
persisted_queries:
  enabled: true
"#,
        )
        .unwrap();
        let state: SharedState = std::sync::Arc::new(ArcSwap::from(std::sync::Arc::new(AppState::new(config, None))));
        let app = router(state);

        let query = "{ __typename }";
        let hash = crate::apq::sha256_hex(query);

        let post = |body: serde_json::Value| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/graphql")
                            .header("content-type", "application/json")
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                (status, json)
            }
        };

        // 1. Hash only, never registered -> PersistedQueryNotFound (HTTP 200).
        let (status, json) = post(serde_json::json!({
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } }
        }))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["errors"][0]["message"], "PersistedQueryNotFound");

        // 2. Register by sending the body alongside the matching hash.
        let (status, json) = post(serde_json::json!({
            "query": query,
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } }
        }))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(json["errors"][0]["message"], "PersistedQueryNotFound");

        // 3. Hash alone now resolves to the registered operation.
        let (status, json) = post(serde_json::json!({
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } }
        }))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(json["errors"][0]["message"], "PersistedQueryNotFound");
    }

    #[tokio::test]
    async fn apq_rejects_body_that_does_not_match_hash() {
        let config: lattice_config::Config = serde_yaml::from_str(
            r#"
server:
  listen: "0.0.0.0:4000"
supergraph:
  path: ./supergraph.graphql
persisted_queries:
  enabled: true
"#,
        )
        .unwrap();
        let state: SharedState = std::sync::Arc::new(ArcSwap::from(std::sync::Arc::new(AppState::new(config, None))));
        let app = router(state);

        // Body does not hash to the claimed value -> rejected, not stored.
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "query": "{ __typename }",
                            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": "deadbeef" } }
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["errors"][0]["extensions"]["code"], "PERSISTED_QUERY_INVALID");
    }

    #[tokio::test]
    async fn serves_graphiql_playground() {
        let state = test_state();
        let app = router(state);

        let response = app
            .oneshot(Request::builder().method("GET").uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response.headers().get("content-type").unwrap().to_str().unwrap();
        assert!(content_type.contains("text/html"));

        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("GraphiQL"));
    }

    #[tokio::test]
    async fn api_key_auth_passes() {
        let config: lattice_config::Config = serde_yaml::from_str(
            r#"
server:
  listen: "0.0.0.0:4000"
supergraph:
  path: ./supergraph.graphql
auth:
  default: deny
  api_keys:
    header_name: X-API-Key
    keys:
      - name: test-key
        value: secret-123
        claims:
          role: admin
"#,
        )
        .unwrap();

        let state = AppState::new(config, None);
        let state: SharedState = std::sync::Arc::new(ArcSwap::from(std::sync::Arc::new(state)));
        let app = router(state);

        let body = serde_json::json!({ "query": "{ __typename }" });

        // Without API key -> 401.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // With API key -> 200.
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header("content-type", "application/json")
                    .header("X-API-Key", "secret-123")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn auth_default_anonymous_passes_without_credentials() {
        let config: lattice_config::Config = serde_yaml::from_str(
            r#"
server:
  listen: "0.0.0.0:4000"
supergraph:
  path: ./supergraph.graphql
auth:
  default: anonymous
  providers:
    - jwks_url: https://example.com/.well-known/jwks.json
"#,
        )
        .unwrap();

        let state = AppState::new(config, None);
        let state: SharedState = std::sync::Arc::new(ArcSwap::from(std::sync::Arc::new(state)));
        let app = router(state);

        let body = serde_json::json!({ "query": "{ __typename }" });
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rate_limit_returns_429() {
        let limiter = std::sync::Arc::new(InMemoryRateLimiter::new());

        let mut state = AppState::new(test_config(), None);
        state.rate_limiter = Some(limiter);
        state.rate_limit_defaults = Some((1, 60));
        let state: SharedState = std::sync::Arc::new(ArcSwap::from(std::sync::Arc::new(state)));
        let app = router(state);

        let body = serde_json::json!({ "query": "{ __typename }" });
        let make_request = || {
            Request::builder()
                .method("POST")
                .uri("/graphql")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap()
        };

        // First request succeeds.
        let resp = app.clone().oneshot(make_request()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Second request is rate limited.
        let resp = app.oneshot(make_request()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    /// Router allowing one request per client, with `client_ip` settings
    /// given as YAML under `server` (empty for the default)
    fn limited_app(client_ip_yaml: &str) -> Router {
        let config: lattice_config::Config = serde_yaml::from_str(&format!(
            "server:\n  listen: \"0.0.0.0:4000\"\n{client_ip_yaml}supergraph:\n  path: ./supergraph.graphql\n"
        ))
        .unwrap();

        let mut state = AppState::new(config, None);
        state.rate_limiter = Some(std::sync::Arc::new(InMemoryRateLimiter::new()));
        state.rate_limit_defaults = Some((1, 3600));
        router(std::sync::Arc::new(ArcSwap::from(std::sync::Arc::new(state))))
    }

    /// Send one GraphQL request from `peer` with an optional `x-forwarded-for`
    async fn status_for(app: &Router, peer: &str, forwarded_for: Option<&str>) -> StatusCode {
        let body = serde_json::json!({ "query": "{ __typename }" });
        let mut builder = Request::builder()
            .method("POST")
            .uri("/graphql")
            .header("content-type", "application/json")
            .extension(axum::extract::ConnectInfo(
                peer.parse::<std::net::SocketAddr>().unwrap(),
            ));
        if let Some(value) = forwarded_for {
            builder = builder.header("x-forwarded-for", value);
        }
        let request = builder.body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap();

        app.clone().oneshot(request).await.unwrap().status()
    }

    const EDGE: &str = "10.0.0.2:41000";

    #[tokio::test]
    async fn rate_limit_spoofed_leading_entry_cannot_rotate_key() {
        let app = limited_app("");

        assert_eq!(status_for(&app, EDGE, Some("203.0.113.7")).await, StatusCode::OK);
        assert_eq!(
            status_for(&app, EDGE, Some("1.2.3.4, 203.0.113.7")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_for(&app, EDGE, Some("5.6.7.8, 203.0.113.7")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn rate_limit_spoofed_leading_entry_cannot_rotate_key_at_configured_hops() {
        let app = limited_app("  client_ip:\n    trusted_hops: 2\n");

        assert_eq!(
            status_for(&app, EDGE, Some("203.0.113.7, 10.0.0.9")).await,
            StatusCode::OK
        );
        assert_eq!(
            status_for(&app, EDGE, Some("1.2.3.4, 203.0.113.7, 10.0.0.9")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn rate_limit_separates_clients_behind_one_proxy() {
        let app = limited_app("");

        assert_eq!(status_for(&app, EDGE, Some("203.0.113.7")).await, StatusCode::OK);
        assert_eq!(status_for(&app, EDGE, Some("203.0.113.8")).await, StatusCode::OK);
        assert_eq!(
            status_for(&app, EDGE, Some("203.0.113.7")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn rate_limit_zero_hops_keys_on_socket_peer() {
        let app = limited_app("  client_ip:\n    trusted_hops: 0\n");

        assert_eq!(
            status_for(&app, "198.51.100.1:5000", Some("203.0.113.7")).await,
            StatusCode::OK
        );
        assert_eq!(
            status_for(&app, "198.51.100.1:5001", Some("203.0.113.8")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_for(&app, "198.51.100.2:5000", Some("203.0.113.7")).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn rate_limit_missing_or_malformed_header_keys_on_socket_peer() {
        let app = limited_app("");

        assert_eq!(status_for(&app, "198.51.100.1:5000", None).await, StatusCode::OK);
        assert_eq!(status_for(&app, "198.51.100.2:5000", None).await, StatusCode::OK);
        assert_eq!(
            status_for(&app, "198.51.100.1:5001", Some("not-an-ip")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_for(&app, "198.51.100.3:5000", Some("not-an-ip")).await,
            StatusCode::OK
        );
        assert_eq!(status_for(&app, "198.51.100.4:5000", Some("")).await, StatusCode::OK);
    }

    // DEFAULT HAZARD: exposed directly (no proxy), the default 1 hop trusts a
    // client-written right-most entry, so a client rotates its key at will
    #[tokio::test]
    async fn review_direct_exposure_default_cannot_rotate_key() {
        let app = limited_app("");
        let client = "198.51.100.1:5000";

        assert_eq!(status_for(&app, client, Some("1.1.1.1")).await, StatusCode::OK);
        assert_eq!(
            status_for(&app, client, Some("1.1.1.2")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    // BUG 2 end to end: a client behind one proxy escapes its own bucket by
    // prepending a non-UTF-8 entry the proxy passes through
    #[tokio::test]
    async fn review_non_utf8_prefix_cannot_escape_bucket() {
        let app = limited_app("");

        assert_eq!(status_for(&app, EDGE, Some("203.0.113.7")).await, StatusCode::OK);
        let body = serde_json::json!({ "query": "{ __typename }" });
        let request = Request::builder()
            .method("POST")
            .uri("/graphql")
            .header("content-type", "application/json")
            .header(
                "x-forwarded-for",
                axum::http::HeaderValue::from_bytes(b"\xff, 203.0.113.7").unwrap(),
            )
            .extension(axum::extract::ConnectInfo(
                EDGE.parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    // BUG 1 end to end: one IPv6 /64 rotates through addresses, directly exposed
    #[tokio::test]
    async fn review_ipv6_slash64_cannot_rotate_key() {
        let app = limited_app("  client_ip:\n    trusted_hops: 0\n");

        assert_eq!(
            status_for(&app, "[2001:db8:abcd:12::1]:5000", None).await,
            StatusCode::OK
        );
        assert_eq!(
            status_for(&app, "[2001:db8:abcd:12::2]:5000", None).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    // REVIEW 2: unset hops, no HTTP proxy, but the socket peer is private
    // because an L4 hop rewrote the source (k8s Service SNAT, docker-proxy,
    // a TCP load balancer on a private network). The default cannot tell this
    // from an HTTP proxy, so the client's own entry is trusted and can rotate.
    // The startup warning covers it, and an explicit `trusted_hops: 0` closes
    // it
    #[tokio::test]
    async fn review2_unset_hops_behind_snat_needs_explicit_config() {
        let snat = "10.0.0.5:30000";

        let unset = limited_app("");
        assert_eq!(status_for(&unset, snat, Some("1.1.1.1")).await, StatusCode::OK);
        assert_eq!(status_for(&unset, snat, Some("1.1.1.2")).await, StatusCode::OK);

        let explicit = limited_app("  client_ip:\n    trusted_hops: 0\n");
        assert_eq!(status_for(&explicit, snat, Some("1.1.1.1")).await, StatusCode::OK);
        assert_eq!(
            status_for(&explicit, snat, Some("1.1.1.2")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn review2_unset_hops_warning_points_at_explicit_config() {
        let warning = crate::rate_limit::UNSET_HOPS_WARNING;
        for phrase in [
            "trusted_hops",
            "Kubernetes Service",
            "NAT",
            "0 when no such proxy exists",
        ] {
            assert!(warning.contains(phrase), "warning does not mention {phrase}");
        }
    }

    #[tokio::test]
    async fn contracts_config_builds_registry() {
        let config: lattice_config::Config = serde_yaml::from_str(
            r#"
server:
  listen: "0.0.0.0:4000"
supergraph:
  path: ./supergraph.graphql
contracts:
  default: full
  variants:
    public:
      exclude:
        - internal
"#,
        )
        .unwrap();

        // Need a valid supergraph SDL with tags to build the registry.
        let sdl = r#"
            schema
                @link(url: "https://specs.apollo.dev/link/v1.0")
                @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            {
                query: Query
            }

            directive @tag(name: String!) repeatable on FIELD_DEFINITION | OBJECT
            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
            directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            scalar join__FieldSet
            scalar link__Import
            enum link__Purpose { SECURITY EXECUTION }
            enum join__Graph {
                USERS @join__graph(name: "users", url: "http://users:3000/graphql")
            }

            type Query @join__type(graph: USERS) {
                me: User @join__field(graph: USERS)
            }

            type User @join__type(graph: USERS, key: "id") {
                id: ID!
                name: String
                email: String @tag(name: "internal")
            }
        "#;

        let state = AppState::new(config, Some(sdl));
        assert!(state.contract_registry.is_some());
        let registry = state.contract_registry.as_ref().unwrap();
        assert!(registry.get("full").is_some());
        assert!(registry.get("public").is_some());
    }
}
