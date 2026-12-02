use chrono::{DateTime, Utc};
use raidman_core::{
    BackendKind, DiskHealth, PartitionService, RaidBackend, RaidService, SlotResolver,
};
use serde::Serialize;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::auth::AuthConfig;

#[derive(Debug, Clone, Serialize)]
pub struct AuditEvent {
    pub timestamp: DateTime<Utc>,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub success: bool,
}

#[derive(Clone)]
pub struct AppState {
    pub backend: Arc<dyn RaidBackend>,
    pub service: RaidService,
    pub partitions: PartitionService,
    pub slots: Arc<Mutex<SlotResolver>>,
    pub admin_user: String,
    pub admin_hash: String,
    pub auth: AuthConfig,
    pub mutation_lock: Arc<Mutex<()>>,
    pub audit: Arc<Mutex<VecDeque<AuditEvent>>>,
    pub backend_kind: BackendKind,
    pub web_root: PathBuf,
    pub cors_origins: Vec<axum::http::HeaderValue>,
    /// 硬盘健康快照缓存（采集时刻, 结果）：SMART 是秒级外部调用，
    /// 不能跟着页面轮询每次都打一遍。
    pub disk_health: Arc<Mutex<Option<(std::time::Instant, Vec<DiskHealth>)>>>,
}

impl AppState {
    pub async fn audit(&self, actor: &str, action: &str, target: &str, success: bool) {
        let mut events = self.audit.lock().await;
        events.push_front(AuditEvent {
            timestamp: Utc::now(),
            actor: actor.to_string(),
            action: action.to_string(),
            target: target.to_string(),
            success,
        });
        while events.len() > 200 {
            events.pop_back();
        }
    }

    pub fn service(&self) -> &RaidService {
        &self.service
    }
}
