mod api;
mod auth;
mod error;
mod state;

pub use auth::{AuthConfig, Claims};
pub use error::{ApiError, ApiResult};
pub use state::{AppState, AuditEvent};

use axum::http::{HeaderName, HeaderValue, Method};
use axum::routing::{get, post};
use axum::{middleware, Router};
use raidman_core::{BackendKind, PartitionService, RaidService, SlotResolver};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub backend_kind: BackendKind,
    pub slot_registry: PathBuf,
    pub web_root: PathBuf,
    pub admin_user: String,
    pub admin_password: String,
    pub auth: AuthConfig,
    pub cors_origin: String,
    pub bcrypt_cost: u32,
}

impl ServerConfig {
    pub fn from_env() -> Result<Self, anyhow::Error> {
        let bind = std::env::var("RAIDMAN_BIND")
            .unwrap_or_else(|_| "127.0.0.1:8787".into())
            .parse()?;
        let admin_password = std::env::var("RAIDMAN_ADMIN_PASSWORD")
            .map_err(|_| anyhow::anyhow!("必须设置 RAIDMAN_ADMIN_PASSWORD 才能启动 Web 服务"))?;
        if admin_password.len() < 12 {
            anyhow::bail!("RAIDMAN_ADMIN_PASSWORD 至少需要 12 个字符");
        }
        let auth = match std::env::var("RAIDMAN_JWT_SECRET") {
            Ok(secret) if secret.len() >= 32 => AuthConfig::new(secret),
            Ok(_) => anyhow::bail!("RAIDMAN_JWT_SECRET 至少需要 32 个字符"),
            Err(_) => AuthConfig::default(),
        };
        Ok(Self {
            bind,
            backend_kind: BackendKind::from_env(),
            slot_registry: std::env::var_os("RAIDMAN_SLOT_REGISTRY")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/var/lib/raidman/slots.json")),
            web_root: std::env::var_os("RAIDMAN_WEB_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("web/dist")),
            admin_user: std::env::var("RAIDMAN_ADMIN_USER").unwrap_or_else(|_| "admin".into()),
            admin_password,
            auth,
            cors_origin: std::env::var("RAIDMAN_CORS_ORIGIN")
                .unwrap_or_else(|_| "http://localhost:5173,http://127.0.0.1:5173".into()),
            bcrypt_cost: std::env::var("RAIDMAN_BCRYPT_COST")
                .unwrap_or_else(|_| "12".into())
                .parse::<u32>()?
                .clamp(4, 16),
        })
    }

    #[cfg(test)]
    pub fn for_test(backend_kind: BackendKind) -> Self {
        Self {
            bind: "127.0.0.1:0".parse().unwrap(),
            backend_kind,
            slot_registry: PathBuf::from("unused-slots.json"),
            web_root: PathBuf::from("nonexistent-web-dist"),
            admin_user: "admin".into(),
            admin_password: "test-password-123".into(),
            auth: AuthConfig::new("test-secret-that-is-longer-than-thirty-two-bytes"),
            cors_origin: "http://localhost:5173".into(),
            bcrypt_cost: 4,
        }
    }

    pub async fn state(&self) -> Result<AppState, anyhow::Error> {
        let backend = self.backend_kind.build();
        let slots = SlotResolver::new(&self.slot_registry)?;
        let admin_hash = bcrypt::hash(&self.admin_password, self.bcrypt_cost)?;
        Ok(AppState {
            service: RaidService::new(backend.clone()),
            partitions: PartitionService::new(backend.clone()),
            backend,
            slots: Arc::new(Mutex::new(slots)),
            admin_user: self.admin_user.clone(),
            admin_hash,
            auth: self.auth.clone(),
            mutation_lock: Arc::new(Mutex::new(())),
            audit: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            backend_kind: self.backend_kind,
            web_root: self.web_root.clone(),
            cors_origins: self
                .cors_origin
                .split(',')
                .filter_map(|origin| HeaderValue::from_str(origin.trim()).ok())
                .collect(),
            disk_health: Arc::new(Mutex::new(None)),
        })
    }
}

pub fn app(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(state.cors_origins.clone()))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            HeaderName::from_static("authorization"),
            HeaderName::from_static("content-type"),
        ]);

    let public = Router::new()
        .route("/health", get(api::health))
        .route("/api/auth/login", post(api::login));

    let protected = Router::new()
        .route("/api/auth/me", get(api::me))
        .route("/api/auth/logout", post(api::logout))
        .route("/api/capabilities", get(api::capabilities))
        .route("/api/arrays", get(api::arrays))
        .route("/api/arrays/{name}", get(api::array_detail))
        .route(
            "/api/arrays/{name}/diagnostics",
            get(api::array_diagnostics),
        )
        .route("/api/diagnostics", get(api::diagnostics))
        .route("/api/report", get(api::inspection_report))
        .route("/api/disks", get(api::disks))
        .route("/api/disks/health", get(api::disk_health))
        .route("/api/arrays/create", post(api::create_array))
        .route("/api/arrays/assemble", post(api::assemble_array))
        .route("/api/arrays/build", post(api::build_array))
        .route("/api/arrays/{name}/examine", get(api::examine))
        .route("/api/arrays/{name}/stop", post(api::stop_array))
        .route("/api/arrays/{name}/manage", post(api::manage_array))
        .route("/api/arrays/{name}/grow", post(api::grow_array))
        .route("/api/mdadm/execute", post(api::raw_execute))
        .route("/api/slots", get(api::slot_mappings))
        .route("/api/slots/reconcile", post(api::slot_reconcile))
        .route("/api/slots/bind", post(api::slot_bind))
        .route("/api/slots/resolve", get(api::slot_resolve))
        .route("/api/partitions/plan", post(api::partition_plan))
        .route("/api/partitions/apply", post(api::partition_apply))
        .route("/api/recovery/plan", post(api::recovery_plan))
        .route("/api/recovery/execute", post(api::execute_recovery))
        .route("/api/migrations/plan", post(api::migration_plan))
        .route("/api/migrations/execute", post(api::execute_migration))
        .route("/api/audit", get(api::audit))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            api::require_auth,
        ));

    let web_root = state.web_root.clone();
    let web = ServeDir::new(web_root.clone()).fallback(ServeFile::new(web_root.join("index.html")));
    Router::new()
        .merge(public)
        .merge(protected)
        .fallback_service(web)
        .layer(cors)
        .with_state(state)
}

pub async fn serve(config: ServerConfig) -> Result<(), anyhow::Error> {
    let state = config.state().await?;
    let app = app(state);
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    tracing::info!("RAIDman Web API 监听 {}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}
