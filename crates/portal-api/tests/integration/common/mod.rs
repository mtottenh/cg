//! Test helpers for API integration tests.

pub mod agent;
pub mod minio;
pub mod ws;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use portal_api::adapters::{EvidenceStorageBackend, S3EvidenceStorageAdapter};
use portal_api::app::create_app;
use portal_api::routes::rate_limit::RateLimit;
use portal_api::state::AppState;
use portal_api::steam_openid::SteamOpenIdVerifier;
use portal_api::steam_workshop::WorkshopMetadataProvider;
use portal_db::DbPool;
use portal_test::database::TestDb;
use serde::de::DeserializeOwned;
use std::net::SocketAddr;
use std::sync::Arc;
use tower::util::ServiceExt;

/// Test application wrapper.
pub struct TestApp {
    pub app: Router,
    pub db: TestDb,
    /// Bound address when server is started for WebSocket tests.
    server_addr: Option<SocketAddr>,
}

impl TestApp {
    /// Wrap the app so every request carries a `ConnectInfo<SocketAddr>`
    /// extension. Production gets this from
    /// `into_make_service_with_connect_info` in portal-app; the `oneshot`
    /// path used by these tests has no TCP peer, so without it the
    /// `tower_governor` rate limiter on `/auth/*` 500s with
    /// "Unable To Extract Key!" on every request.
    fn with_connect_info(app: Router) -> Router {
        app.layer(axum::Extension(axum::extract::ConnectInfo(
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )))
    }

    /// Credential-endpoint limit for tests: suites register and log in far
    /// more users per address than the production 1 req/s allows.
    const TEST_LOGIN_LIMIT: RateLimit = RateLimit {
        burst: 10_000,
        per_second: 1_000.0,
    };

    /// The application router for `state`, with the generous test login
    /// limit unless the state already carries one.
    fn build_app(mut state: AppState) -> Router {
        state
            .auth_login_limit_override
            .get_or_insert(Self::TEST_LOGIN_LIMIT);
        Self::with_connect_info(create_app(state))
    }

    /// Like [`TestApp::new`], with the production login/register limit
    /// (env or default) instead of the generous test one.
    pub async fn new_with_production_login_limit() -> Self {
        Self::init_tracing();

        let db = TestDb::new().await;
        let mut state = AppState::new(db.pool.clone(), "test-jwt-secret").await;
        state.auth_login_limit_override = Some(portal_api::routes::auth::login_limit_from_env());
        let app = Self::build_app(state);

        Self {
            app,
            db,
            server_addr: None,
        }
    }

    /// Initialize tracing (once per process).
    fn init_tracing() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
                )
                .with_test_writer()
                .init();
        });
    }

    /// Create a new test application with an isolated database.
    pub async fn new() -> Self {
        Self::init_tracing();

        let db = TestDb::new().await;
        // Fixtures catalog demos into "test-bucket"; admit it so the
        // explorer allowlist does not 404 every download in tests.
        let state = AppState::new(db.pool.clone(), "test-jwt-secret")
            .await
            .with_demo_bucket_allowlist(vec!["test-bucket".to_string()]);
        let app = Self::build_app(state);

        Self {
            app,
            db,
            server_addr: None,
        }
    }

    /// Like [`TestApp::new`], but the agent WebSocket accepts the
    /// `x-dev-server-id` header in place of a client certificate, so a
    /// scripted [`agent::FakeAgent`] can connect.
    pub async fn new_with_agent_dev_auth() -> Self {
        Self::init_tracing();

        let db = TestDb::new().await;
        let mut state = AppState::new(db.pool.clone(), "test-jwt-secret").await;
        state.agent_insecure_dev_auth = true;
        let app = Self::build_app(state);

        Self {
            app,
            db,
            server_addr: None,
        }
    }

    /// Like [`TestApp::new_with_agent_dev_auth`], with the game-server
    /// integration switched on (`PORTAL_GAMESERVER_ENABLED`), so a test can
    /// take a match through server assignment against a
    /// [`agent::FakeAgent`].
    pub async fn new_with_gameserver() -> Self {
        Self::init_tracing();

        let db = TestDb::new().await;
        let mut state = AppState::new(db.pool.clone(), "test-jwt-secret").await;
        state.agent_insecure_dev_auth = true;
        state.gameserver_enabled = true;
        let app = Self::build_app(state);

        Self {
            app,
            db,
            server_addr: None,
        }
    }

    /// Like [`TestApp::new_with_agent_dev_auth`], and also hands back the
    /// application's own state — the one whose agent manager holds the
    /// [`agent::FakeAgent`] connections — so a test can drive a lifecycle
    /// pass that talks to a connected agent.
    pub async fn new_with_agent_dev_auth_and_state() -> (Self, AppState) {
        Self::init_tracing();

        let db = TestDb::new().await;
        let mut state = AppState::new(db.pool.clone(), "test-jwt-secret").await;
        state.agent_insecure_dev_auth = true;
        let app = Self::build_app(state.clone());

        (
            Self {
                app,
                db,
                server_addr: None,
            },
            state,
        )
    }

    /// [`TestApp::new_with_gameserver`] that also hands back the app's own
    /// state (the one holding the [`agent::FakeAgent`] connections).
    pub async fn new_with_gameserver_and_state() -> (Self, AppState) {
        Self::init_tracing();

        let db = TestDb::new().await;
        let mut state = AppState::new(db.pool.clone(), "test-jwt-secret").await;
        state.agent_insecure_dev_auth = true;
        state.gameserver_enabled = true;
        let app = Self::build_app(state.clone());

        (
            Self {
                app,
                db,
                server_addr: None,
            },
            state,
        )
    }

    /// Create a test application with an injected Steam OpenID verifier
    /// double, so the Steam sign-in callback can be exercised without
    /// network access.
    pub async fn new_with_steam_verifier(verifier: Arc<dyn SteamOpenIdVerifier>) -> Self {
        Self::init_tracing();

        let db = TestDb::new().await;
        let state = AppState::new(db.pool.clone(), "test-jwt-secret")
            .await
            .with_steam_verifier(verifier);
        let app = Self::build_app(state);

        Self {
            app,
            db,
            server_addr: None,
        }
    }

    /// Create a test application with an injected Steam Workshop metadata
    /// double, so the workshop lookup endpoint can be exercised without
    /// network access.
    pub async fn new_with_workshop_metadata(provider: Arc<dyn WorkshopMetadataProvider>) -> Self {
        Self::init_tracing();

        let db = TestDb::new().await;
        let state = AppState::new(db.pool.clone(), "test-jwt-secret")
            .await
            .with_workshop_metadata(provider);
        let app = Self::build_app(state);

        Self {
            app,
            db,
            server_addr: None,
        }
    }

    /// Create a test application whose CS2 demo-stats client points at a
    /// local mock server (e.g. `http://127.0.0.1:PORT`), bypassing the
    /// https/non-private-host validation applied to the real env var.
    pub async fn new_with_demo_service(demo_service_url: &str) -> Self {
        Self::init_tracing();

        let db = TestDb::new().await;
        let state = AppState::new(db.pool.clone(), "test-jwt-secret")
            .await
            .with_cs2_demo_url_unchecked(demo_service_url.to_string());
        let app = Self::build_app(state);

        Self {
            app,
            db,
            server_addr: None,
        }
    }

    /// Create a new test application with S3 evidence storage backed by MinIO.
    ///
    /// `minio_endpoint` — e.g. `http://127.0.0.1:32768`
    /// `bucket` — the S3 bucket name for evidence (must be pre-created)
    pub async fn new_with_s3(minio_endpoint: &str, bucket: &str) -> Self {
        Self::init_tracing();

        // Build S3 SDK config with static credentials for MinIO
        let creds =
            aws_sdk_s3::config::Credentials::new("minioadmin", "minioadmin", None, None, "test");
        let sdk_config = aws_config::from_env()
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .endpoint_url(minio_endpoint)
            .credentials_provider(creds)
            .load()
            .await;

        let adapter = S3EvidenceStorageAdapter::from_sdk_config(
            &sdk_config,
            bucket,
            format!("{minio_endpoint}/{bucket}"),
            true, // force_path_style for MinIO
        );
        let storage = EvidenceStorageBackend::S3(adapter);

        let db = TestDb::new().await;
        let state = AppState::new(db.pool.clone(), "test-jwt-secret")
            .await
            .with_evidence_storage(storage, bucket.to_string());
        let app = Self::build_app(state);

        Self {
            app,
            db,
            server_addr: None,
        }
    }

    /// Start the server on a random port and return the bound address.
    ///
    /// This is required for WebSocket tests since they need a real TCP connection.
    pub async fn start_server(&mut self) -> SocketAddr {
        if let Some(addr) = self.server_addr {
            return addr;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind to address");
        let addr = listener.local_addr().expect("Failed to get local address");

        let app = self.app.clone();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        self.server_addr = Some(addr);
        addr
    }

    /// Get the database pool.
    pub fn pool(&self) -> &DbPool {
        &self.db.pool
    }

    /// Make a GET request.
    pub async fn get(&self, uri: &str) -> TestResponse {
        self.request(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Make an authenticated GET request.
    pub async fn get_auth(&self, uri: &str) -> TestResponse {
        self.request(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("Authorization", "Bearer dev-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Make a POST request with JSON body (with auth).
    pub async fn post_json<T: serde::Serialize>(&self, uri: &str, body: &T) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("Content-Type", "application/json")
                .header("Authorization", "Bearer dev-token")
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// POST raw bytes with custom headers (MatchZy demo/backup uploads).
    /// Returns just the status.
    pub async fn post_bytes_with_headers(
        &self,
        uri: &str,
        body: Vec<u8>,
        headers: &[(&str, &str)],
    ) -> axum::http::StatusCode {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Content-Type", "application/octet-stream");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        self.request(builder.body(Body::from(body)).unwrap())
            .await
            .status
    }

    /// GET with an explicit bearer token (machine-facing endpoints).
    pub async fn get_with_bearer(&self, uri: &str, token: &str) -> TestResponse {
        self.request(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Make a POST request with JSON body and one custom header (no auth) —
    /// the MatchZy webhook shape (single bearer header pair).
    pub async fn post_json_with_header<T: serde::Serialize>(
        &self,
        uri: &str,
        body: &T,
        header_name: &str,
        header_value: &str,
    ) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("Content-Type", "application/json")
                .header(header_name, header_value)
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// Make a POST request with JSON body (without auth).
    pub async fn post_json_no_auth<T: serde::Serialize>(
        &self,
        uri: &str,
        body: &T,
    ) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("Content-Type", "application/json")
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// Make a PATCH request with JSON body.
    pub async fn patch_json<T: serde::Serialize>(&self, uri: &str, body: &T) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("PATCH")
                .uri(uri)
                .header("Content-Type", "application/json")
                .header("Authorization", "Bearer dev-token")
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// Make a DELETE request.
    pub async fn delete_auth(&self, uri: &str) -> TestResponse {
        self.request(
            Request::builder()
                .method("DELETE")
                .uri(uri)
                .header("Authorization", "Bearer dev-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Make a GET request with a specific token.
    pub async fn get_with_token(&self, uri: &str, token: &str) -> TestResponse {
        self.request(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Make a POST request with JSON body and a specific token.
    pub async fn post_json_with_token<T: serde::Serialize>(
        &self,
        uri: &str,
        body: &T,
        token: &str,
    ) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// Make a PATCH request with JSON body and a specific token.
    pub async fn patch_json_with_token<T: serde::Serialize>(
        &self,
        uri: &str,
        body: &T,
        token: &str,
    ) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("PATCH")
                .uri(uri)
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// Make a PATCH request with JSON body (without auth).
    pub async fn patch_json_no_auth<T: serde::Serialize>(
        &self,
        uri: &str,
        body: &T,
    ) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("PATCH")
                .uri(uri)
                .header("Content-Type", "application/json")
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// Make a PUT request with JSON body (with auth).
    pub async fn put_json<T: serde::Serialize>(&self, uri: &str, body: &T) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("PUT")
                .uri(uri)
                .header("Content-Type", "application/json")
                .header("Authorization", "Bearer dev-token")
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// Make a PUT request with JSON body and a specific token.
    pub async fn put_json_with_token<T: serde::Serialize>(
        &self,
        uri: &str,
        body: &T,
        token: &str,
    ) -> TestResponse {
        let json = serde_json::to_string(body).unwrap();
        self.request(
            Request::builder()
                .method("PUT")
                .uri(uri)
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::from(json))
                .unwrap(),
        )
        .await
    }

    /// Make a POST request (with auth, no body).
    pub async fn post_auth(&self, uri: &str) -> TestResponse {
        self.request(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("Authorization", "Bearer dev-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Make a POST request with a specific token (no body).
    pub async fn post_with_token(&self, uri: &str, token: &str) -> TestResponse {
        self.request(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Make a DELETE request with a specific token.
    pub async fn delete_with_token(&self, uri: &str, token: &str) -> TestResponse {
        self.request(
            Request::builder()
                .method("DELETE")
                .uri(uri)
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Make a POST request with multipart form data (with dev-token auth).
    pub async fn post_multipart_auth(
        &self,
        uri: &str,
        field_name: &str,
        file_name: &str,
        content_type: &str,
        data: &[u8],
    ) -> TestResponse {
        self.post_multipart_with_token(uri, field_name, file_name, content_type, data, "dev-token")
            .await
    }

    /// Make a POST request with multipart form data and a specific token.
    pub async fn post_multipart_with_token(
        &self,
        uri: &str,
        field_name: &str,
        file_name: &str,
        content_type: &str,
        data: &[u8],
        token: &str,
    ) -> TestResponse {
        let boundary = "----TestBoundary7MA4YWxkTrZu0gW";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{field_name}\"; filename=\"{file_name}\"\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
        body.extend_from_slice(data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        self.request(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    }

    /// Make a raw request.
    async fn request(&self, request: Request<Body>) -> TestResponse {
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("request failed");

        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();

        TestResponse {
            status,
            headers,
            body: body.to_vec(),
        }
    }
}

/// Test response wrapper.
pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl TestResponse {
    /// Get a response header value as a string (None if absent).
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(std::string::ToString::to_string)
    }

    /// Get the response body as a string.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }

    /// Parse the response body as JSON.
    pub fn json<T: DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body).expect("failed to parse JSON response")
    }

    /// Assert the response status.
    pub fn assert_status(&self, expected: StatusCode) {
        assert_eq!(
            self.status,
            expected,
            "Expected status {}, got {}. Body: {}",
            expected,
            self.status,
            self.text()
        );
    }
}
