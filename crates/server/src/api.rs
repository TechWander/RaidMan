use axum::extract::{Extension, Path, Query, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::Json;
use raidman_core::{CommandOutput, CommandRequest, PartitionSpec, RaidArray, SlotMapping};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::auth::Claims;
use crate::error::{validation, ApiError, ApiResult};
use crate::state::AppState;

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
}

pub async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

pub async fn require_auth(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let token = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| ApiError::unauthorized("需要 Bearer JWT 认证"))?;
    let claims = state.auth.verify(token)?;
    request.extensions_mut().insert(claims);
    Ok(next.run(request).await)
}

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: i64,
    pub user: UserInfo,
}

#[derive(Debug, Serialize)]
pub struct UserInfo {
    pub username: String,
    pub role: &'static str,
}

pub async fn login(
    State(state): State<AppState>,
    Json(request): Json<LoginRequest>,
) -> ApiResult<Json<LoginResponse>> {
    let password_valid = bcrypt::verify(&request.password, &state.admin_hash)
        .map_err(|error| ApiError::internal(format!("密码校验失败: {error}")))?;
    if request.username != state.admin_user || !password_valid {
        state.audit(&request.username, "login", "web", false).await;
        return Err(ApiError::unauthorized("用户名或密码错误"));
    }
    let token = state.auth.issue(&state.admin_user, "administrator")?;
    state.audit(&state.admin_user, "login", "web", true).await;
    Ok(Json(LoginResponse {
        access_token: token,
        token_type: "bearer",
        expires_in: state.auth.ttl_seconds,
        user: UserInfo {
            username: state.admin_user,
            role: "administrator",
        },
    }))
}

pub async fn me(Extension(claims): Extension<Claims>) -> Json<UserInfo> {
    Json(UserInfo {
        username: claims.sub,
        role: "administrator",
    })
}

pub async fn logout(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<Value>> {
    state.audit(&claims.sub, "logout", "web", true).await;
    Ok(Json(json!({ "message": "已退出登录；请在客户端丢弃 JWT" })))
}

#[derive(Debug, Serialize)]
pub struct Capabilities {
    pub backend: &'static str,
    pub execution_backend: &'static str,
    pub features: BTreeMap<&'static str, bool>,
    pub api_version: &'static str,
}

pub async fn capabilities(State(state): State<AppState>) -> Json<Capabilities> {
    Json(Capabilities {
        backend: state.backend.name(),
        execution_backend: "linux-md-ioctl",
        features: BTreeMap::from([
            ("native_md_ioctl", true),
            ("native_superblock_v1_2", true),
            ("mdadm_compatible_cli", true),
            ("web_management", true),
            ("jwt_authentication", true),
            ("partition_members", true),
            ("slot_identity_mapping", true),
            ("diagnostics", true),
            ("recovery", true),
            ("online_migration", true),
            // SMART 采集依赖系统的 smartmontools，未安装时仍提供内核层健康信号。
            ("disk_smart_health", raidman_core::find_smartctl().is_some()),
        ]),
        api_version: "v1",
    })
}

pub async fn arrays(State(state): State<AppState>) -> ApiResult<Json<Vec<RaidArray>>> {
    Ok(Json(state.backend.arrays().await?))
}

pub async fn array_detail(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<RaidArray>> {
    Ok(Json(state.service().find_array(&name).await?))
}

#[derive(Debug, Serialize)]
pub struct DiagnosticsResponse {
    pub array: RaidArray,
    pub diagnostics: Vec<raidman_core::Diagnostic>,
}

pub async fn array_diagnostics(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<DiagnosticsResponse>> {
    let (array, diagnostics) = state.service().diagnose(&name).await?;
    Ok(Json(DiagnosticsResponse { array, diagnostics }))
}

pub async fn diagnostics(
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<raidman_core::Diagnostic>>> {
    let mut result = Vec::new();
    for array in state.backend.arrays().await? {
        result.extend(raidman_core::analyze_array(&array));
    }
    // 盘级健康并入诊断流，但只并“有问题”的盘，避免正常盘淹没阵列告警。
    for health in cached_disk_health(&state).await {
        if health.status == raidman_core::Severity::Info {
            continue;
        }
        result.push(raidman_core::Diagnostic {
            array: health.path.clone(),
            severity: health.status,
            code: disk_health_code(&health).to_string(),
            message: health.issues.join(" "),
            evidence: health.evidence.clone(),
            recommendations: disk_health_recommendations(&health),
        });
    }
    // 盘体硬件问题排在阵列问题之前：不换盘时重建/恢复建议只会循环失败。
    result.sort_by_key(raidman_core::diagnostic_priority);
    Ok(Json(result))
}

/// 取首个命中问题作为诊断码，便于前端/UI 按码定位与排序。
fn disk_health_code(health: &raidman_core::DiskHealth) -> &'static str {
    if health.smart_passed == Some(false) {
        "DISK_SMART_FAILED"
    } else if health.pending_sectors.is_some_and(|value| value > 0)
        || health.uncorrectable_sectors.is_some_and(|value| value > 0)
    {
        "DISK_MEDIA_ERROR"
    } else if health.reallocated_sectors.is_some_and(|value| value > 0) {
        "DISK_REALLOCATING"
    } else if health.wear_used_percent.is_some_and(|value| value >= 80) {
        "DISK_WEAR_LIMIT"
    } else if health.temperature_celsius.is_some_and(|value| value >= 60) {
        "DISK_OVERTEMP"
    } else if health.bad_blocks > 0 {
        "DISK_BAD_BLOCKS"
    } else if !health.online {
        "DISK_OFFLINE"
    } else {
        "DISK_HEALTH_WARNING"
    }
}

fn disk_health_recommendations(health: &raidman_core::DiskHealth) -> Vec<String> {
    let mut list = Vec::new();
    if health.smart_passed == Some(false)
        || health.pending_sectors.is_some_and(|value| value > 0)
        || health.uncorrectable_sectors.is_some_and(|value| value > 0)
        || health.wear_used_percent.is_some_and(|value| value >= 80)
    {
        // 没加入任何阵列的盘（热备、数据盘）提“备份所在阵列”无法执行，
        // 得改成直接备份该盘数据。
        match health.member_of.as_deref() {
            Some(array) => list.push(format!(
                "先备份 {array} 的数据，换下 {name} 后用 raidman recovery 重建。",
                name = health.name
            )),
            None => list.push(format!(
                "{} 未加入阵列，先备份盘上数据再规划更换。",
                health.name
            )),
        }
    }
    if health.bad_blocks > 0 || health.reallocated_sectors.is_some_and(|value| value > 0) {
        list.push("对受影响阵列执行 --action=check，观察坏块是否继续增长。".to_string());
    }
    if health.temperature_celsius.is_some_and(|value| value >= 60) {
        list.push("检查盘位风道、背板与机柜进风温度。".to_string());
    }
    if !health.online {
        list.push("确认盘体在位、线缆与控制器正常；必要时重新插拔后扫描。".to_string());
    }
    if health.collector.is_none() {
        list.push("安装 smartmontools 可以获得 SMART 属性级的健康结论。".to_string());
    }
    list
}

/// SMART 是外部命令，秒级开销；页面轮询不能每次都重跑一遍。
const DISK_HEALTH_TTL: std::time::Duration = std::time::Duration::from_secs(120);

/// 只读缓存，缺缓存时后台补采。总览/诊断页每 10s 轮询，不能让
/// 它们排在 smartctl 后面；盘有问题最多晚一轮出现在诊断里。
async fn cached_disk_health(state: &AppState) -> Vec<raidman_core::DiskHealth> {
    let previous = {
        let mut cache = state.disk_health.lock().await;
        if let Some((fetched_at, health)) = cache.as_ref() {
            if fetched_at.elapsed() < DISK_HEALTH_TTL {
                return health.clone();
            }
        }
        let previous = cache
            .as_ref()
            .map(|(_, health)| health.clone())
            .unwrap_or_default();
        // 先用当前时刻占位，避免后台采集完成前又被下一轮轮询触发。
        *cache = Some((std::time::Instant::now(), previous.clone()));
        previous
    };
    let backend = state.backend.clone();
    let cache = state.disk_health.clone();
    tokio::spawn(async move {
        if let Ok(health) = backend.disk_health().await {
            *cache.lock().await = Some((std::time::Instant::now(), health));
        }
    });
    previous
}

async fn disk_health_snapshot(
    state: &AppState,
    refresh: bool,
) -> ApiResult<Vec<raidman_core::DiskHealth>> {
    let mut cache = state.disk_health.lock().await;
    if !refresh {
        if let Some((fetched_at, health)) = cache.as_ref() {
            if fetched_at.elapsed() < DISK_HEALTH_TTL {
                return Ok(health.clone());
            }
        }
    }
    let health = state.backend.disk_health().await?;
    *cache = Some((std::time::Instant::now(), health.clone()));
    Ok(health)
}

#[derive(Debug, Deserialize)]
pub struct DiskHealthQuery {
    /// 强刷标记。写成字符串是因为查询串里"1"不是合法的 bool，
    /// 而 curl/前端习惯用 ?refresh=1；axum 直接报 400 会很难诊断。
    #[serde(default)]
    refresh: Option<String>,
}

fn truthy(value: &Option<String>) -> bool {
    matches!(
        value.as_deref().map(str::to_ascii_lowercase).as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

pub async fn disk_health(
    State(state): State<AppState>,
    Query(query): Query<DiskHealthQuery>,
) -> ApiResult<Json<Vec<raidman_core::DiskHealth>>> {
    Ok(Json(
        disk_health_snapshot(&state, truthy(&query.refresh)).await?,
    ))
}

/// 批量健康巡检报告：一次返回全部阵列诊断、硬盘健康与汇总计数，
/// 供外部监控、报表导出或 cron 定时采集使用。
pub async fn inspection_report(
    State(state): State<AppState>,
) -> ApiResult<Json<raidman_core::InspectionReport>> {
    Ok(Json(state.service().inspect().await?))
}

pub async fn disks(State(state): State<AppState>) -> ApiResult<Json<Vec<raidman_core::DiskInfo>>> {
    Ok(Json(state.backend.disks().await?))
}

#[derive(Debug, Deserialize)]
pub struct CreateArrayRequest {
    pub array: String,
    pub level: String,
    pub devices: Vec<String>,
    #[serde(default)]
    pub chunk_size: Option<String>,
    #[serde(default)]
    pub layout: Option<String>,
    #[serde(default = "default_metadata")]
    pub metadata: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub bitmap: Option<String>,
    #[serde(default)]
    pub assume_clean: bool,
    #[serde(default = "default_true")]
    pub run: bool,
    #[serde(default)]
    pub force: bool,
}

fn default_metadata() -> String {
    "1.2".into()
}

fn default_true() -> bool {
    true
}

pub async fn create_array(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<CreateArrayRequest>,
) -> ApiResult<Json<CommandOutput>> {
    if request.devices.is_empty() {
        return Err(validation("成员设备不能为空"));
    }
    let mut args = vec![
        "--create".into(),
        request.array.clone(),
        "--level".into(),
        request.level,
        "--raid-devices".into(),
        request.devices.len().to_string(),
        "--metadata".into(),
        request.metadata,
    ];
    push_option(&mut args, "--chunk", request.chunk_size);
    push_option(&mut args, "--layout", request.layout);
    push_option(&mut args, "--name", request.name);
    push_option(&mut args, "--bitmap", request.bitmap);
    if request.assume_clean {
        args.push("--assume-clean".into());
    }
    if request.run {
        args.push("--run".into());
    }
    if request.force {
        args.push("--force".into());
    }
    args.extend(request.devices);
    mutate(&state, &claims, "create", &request.array, args)
        .await
        .map(Json)
}

#[derive(Debug, Deserialize)]
pub struct AssembleArrayRequest {
    #[serde(default)]
    pub array: Option<String>,
    #[serde(default)]
    pub devices: Vec<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub scan: bool,
    #[serde(default)]
    pub run: bool,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub readonly: bool,
}

pub async fn assemble_array(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<AssembleArrayRequest>,
) -> ApiResult<Json<CommandOutput>> {
    let target = request.array.clone().unwrap_or_else(|| "scan".into());
    let mut args = vec!["--assemble".into()];
    if let Some(array) = request.array {
        args.push(array);
    }
    if request.scan {
        args.push("--scan".into());
    }
    push_option(&mut args, "--uuid", request.uuid);
    if request.run {
        args.push("--run".into());
    }
    if request.force {
        args.push("--force".into());
    }
    if request.readonly {
        args.push("--readonly".into());
    }
    args.extend(request.devices);
    mutate(&state, &claims, "assemble", &target, args)
        .await
        .map(Json)
}

#[derive(Debug, Deserialize)]
pub struct BuildArrayRequest {
    pub array: String,
    pub level: String,
    pub devices: Vec<String>,
    #[serde(default)]
    pub chunk_size: Option<String>,
    #[serde(default = "default_true")]
    pub run: bool,
    #[serde(default)]
    pub force: bool,
}

pub async fn build_array(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<BuildArrayRequest>,
) -> ApiResult<Json<CommandOutput>> {
    if request.devices.is_empty() {
        return Err(validation("成员设备不能为空"));
    }
    let mut args = vec![
        "--build".into(),
        request.array.clone(),
        "--level".into(),
        request.level,
        "--raid-devices".into(),
        request.devices.len().to_string(),
    ];
    push_option(&mut args, "--chunk", request.chunk_size);
    if request.run {
        args.push("--run".into());
    }
    if request.force {
        args.push("--force".into());
    }
    args.extend(request.devices);
    mutate(&state, &claims, "build", &request.array, args)
        .await
        .map(Json)
}

#[derive(Debug, Deserialize)]
pub struct ExamineQuery {
    #[serde(default)]
    pub device: Option<String>,
}

pub async fn examine(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(query): Query<ExamineQuery>,
) -> ApiResult<Json<CommandOutput>> {
    let device = if let Some(device) = query.device {
        device
    } else {
        let array = state.service().find_array(&name).await?;
        array
            .members
            .first()
            .map(|member| member.device.clone())
            .ok_or_else(|| crate::error::not_found("阵列没有可检查的成员设备"))?
    };
    let device_path = if device.starts_with('/') {
        device
    } else {
        format!("/dev/{device}")
    };
    let output = state
        .service()
        .execute(CommandRequest::new(["--examine", &device_path]))
        .await?;
    Ok(Json(output))
}

#[derive(Debug, Deserialize)]
pub struct StopRequest {
    #[serde(default)]
    pub force: bool,
}

pub async fn stop_array(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(name): Path<String>,
    Json(request): Json<StopRequest>,
) -> ApiResult<Json<CommandOutput>> {
    let array = state.service().find_array(&name).await?;
    let mut args = vec!["--stop".into(), array.path.clone()];
    if request.force {
        args.push("--force".into());
    }
    mutate(&state, &claims, "stop", &array.path, args)
        .await
        .map(Json)
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManageAction {
    Add,
    Remove,
    Fail,
    Replace,
    ReAdd,
    Readonly,
    Readwrite,
}

#[derive(Debug, Deserialize)]
pub struct ManageRequest {
    pub action: ManageAction,
    #[serde(default)]
    pub device: Option<String>,
    #[serde(default)]
    pub replacement: Option<String>,
}

pub async fn manage_array(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(name): Path<String>,
    Json(request): Json<ManageRequest>,
) -> ApiResult<Json<CommandOutput>> {
    let flag = match request.action {
        ManageAction::Add => "--add",
        ManageAction::Remove => "--remove",
        ManageAction::Fail => "--fail",
        ManageAction::Replace => "--replace",
        ManageAction::ReAdd => "--re-add",
        ManageAction::Readonly => "--readonly",
        ManageAction::Readwrite => "--readwrite",
    };
    let array = state.service().find_array(&name).await?;
    let mut args = vec!["--manage".into(), array.path.clone(), flag.into()];
    if matches!(request.action, ManageAction::Replace) {
        let replacement = request
            .replacement
            .ok_or_else(|| validation("替换操作需要 replacement 磁盘"))?;
        if let Some(device) = request.device {
            args.push(device);
        }
        args.push("--with".into());
        args.push(replacement);
    } else if let Some(device) = request.device {
        args.push(device);
    }
    mutate(&state, &claims, "manage", &array.path, args)
        .await
        .map(Json)
}

#[derive(Debug, Deserialize)]
pub struct GrowRequest {
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub level: Option<String>,
    #[serde(default)]
    pub raid_devices: Option<u32>,
    #[serde(default)]
    pub chunk_size: Option<String>,
    #[serde(default)]
    pub layout: Option<String>,
    #[serde(default)]
    pub bitmap: Option<String>,
    #[serde(default)]
    pub backup_file: Option<String>,
    #[serde(default)]
    pub devices: Vec<String>,
    #[serde(default)]
    pub continue_reshape: bool,
    #[serde(default)]
    pub assume_clean: bool,
}

pub async fn grow_array(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(name): Path<String>,
    Json(request): Json<GrowRequest>,
) -> ApiResult<Json<CommandOutput>> {
    let array = state.service().find_array(&name).await?;
    let mut args = vec!["--grow".into(), array.path.clone()];
    push_option(&mut args, "--size", request.size);
    push_option(&mut args, "--level", request.level);
    if let Some(devices) = request.raid_devices {
        args.push("--raid-devices".into());
        args.push(devices.to_string());
    }
    push_option(&mut args, "--chunk", request.chunk_size);
    push_option(&mut args, "--layout", request.layout);
    push_option(&mut args, "--bitmap", request.bitmap);
    push_option(&mut args, "--backup-file", request.backup_file);
    if request.continue_reshape {
        args.push("--continue".into());
    }
    if request.assume_clean {
        args.push("--assume-clean".into());
    }
    if !request.devices.is_empty() {
        args.push("--add".into());
        args.extend(request.devices);
    }
    mutate(&state, &claims, "grow", &array.path, args)
        .await
        .map(Json)
}

#[derive(Debug, Deserialize)]
pub struct RawExecuteRequest {
    pub args: Vec<String>,
}

pub async fn raw_execute(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<RawExecuteRequest>,
) -> ApiResult<Json<CommandOutput>> {
    if request.args.iter().any(|argument| argument.contains('\0')) {
        return Err(validation("参数不能包含 NUL 字符"));
    }
    mutate(&state, &claims, "raw", "mdadm", request.args)
        .await
        .map(Json)
}

#[derive(Debug, Deserialize)]
pub struct SlotBindRequest {
    pub selector: String,
    pub slot: String,
}

pub async fn slot_mappings(State(state): State<AppState>) -> ApiResult<Json<Vec<SlotMapping>>> {
    let disks = state.backend.disks().await?;
    Ok(Json(state.slots.lock().await.reconcile(&disks)))
}

pub async fn slot_reconcile(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<Vec<SlotMapping>>> {
    let disks = state.backend.disks().await?;
    let mappings = state.slots.lock().await.apply_reconciliation(&disks)?;
    state
        .audit(&claims.sub, "slot-reconcile", "disks", true)
        .await;
    Ok(Json(mappings))
}

pub async fn slot_bind(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<SlotBindRequest>,
) -> ApiResult<Json<Value>> {
    if request.slot.trim().is_empty() {
        return Err(validation("盘位名称不能为空"));
    }
    let disks = state.backend.disks().await?;
    let disk = state
        .slots
        .lock()
        .await
        .resolve(&request.selector, &disks)?;
    state
        .slots
        .lock()
        .await
        .bind_and_save(&disk, &request.slot)?;
    state
        .audit(&claims.sub, "slot-bind", &disk.stable_key(), true)
        .await;
    Ok(Json(
        json!({ "identity": disk.stable_key(), "path": disk.path, "slot": request.slot }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct SelectorQuery {
    pub selector: String,
}

pub async fn slot_resolve(
    State(state): State<AppState>,
    Query(query): Query<SelectorQuery>,
) -> ApiResult<Json<raidman_core::DiskInfo>> {
    let disks = state.backend.disks().await?;
    Ok(Json(
        state.slots.lock().await.resolve(&query.selector, &disks)?,
    ))
}

pub async fn partition_plan(
    State(state): State<AppState>,
    Json(specs): Json<Vec<PartitionSpec>>,
) -> ApiResult<Json<raidman_core::PartitionPlan>> {
    Ok(Json(state.partitions.plan(&specs).await?))
}

#[derive(Debug, Deserialize)]
pub struct PartitionApplyRequest {
    pub specs: Vec<PartitionSpec>,
    #[serde(default)]
    pub confirm_destructive: bool,
    #[serde(default)]
    pub wipe_signatures: bool,
}

pub async fn partition_apply(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<PartitionApplyRequest>,
) -> ApiResult<Json<Vec<CommandOutput>>> {
    let _guard = state.mutation_lock.lock().await;
    let result = state
        .partitions
        .apply(
            &request.specs,
            request.confirm_destructive,
            request.wipe_signatures,
        )
        .await;
    state
        .audit(&claims.sub, "partition-apply", "disks", result.is_ok())
        .await;
    Ok(Json(result?))
}

#[derive(Debug, Deserialize)]
pub struct RecoveryPlanRequest {
    pub array: String,
    #[serde(default)]
    pub replacement: Option<String>,
    #[serde(default)]
    pub verify_only: bool,
}

pub async fn recovery_plan(
    State(state): State<AppState>,
    Json(request): Json<RecoveryPlanRequest>,
) -> ApiResult<Json<raidman_core::RecoveryPlan>> {
    Ok(Json(
        state
            .service()
            .recovery_plan(
                &request.array,
                request.replacement.as_deref(),
                request.verify_only,
            )
            .await?,
    ))
}

pub async fn execute_recovery(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<RecoveryPlanRequest>,
) -> ApiResult<Json<Vec<CommandOutput>>> {
    let plan = state
        .service()
        .recovery_plan(
            &request.array,
            request.replacement.as_deref(),
            request.verify_only,
        )
        .await?;
    let target = plan.array.clone();
    let _guard = state.mutation_lock.lock().await;
    let result = state.service().execute_recovery(&plan).await;
    state
        .audit(&claims.sub, "recovery", &target, result.is_ok())
        .await;
    Ok(Json(result?))
}

#[derive(Debug, Deserialize)]
pub struct MigrationPlanRequest {
    pub array: String,
    pub target_level: String,
    #[serde(default)]
    pub additional_disks: Vec<String>,
    #[serde(default)]
    pub backup_file: Option<String>,
}

pub async fn migration_plan(
    State(state): State<AppState>,
    Json(request): Json<MigrationPlanRequest>,
) -> ApiResult<Json<raidman_core::MigrationPlan>> {
    Ok(Json(
        state
            .service()
            .migration_plan(
                &request.array,
                &request.target_level,
                &request.additional_disks,
                request.backup_file.as_deref(),
            )
            .await?,
    ))
}

pub async fn execute_migration(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<MigrationPlanRequest>,
) -> ApiResult<Json<Vec<CommandOutput>>> {
    let plan = state
        .service()
        .migration_plan(
            &request.array,
            &request.target_level,
            &request.additional_disks,
            request.backup_file.as_deref(),
        )
        .await?;
    let target = plan.array.clone();
    let _guard = state.mutation_lock.lock().await;
    let result = state.service().execute_migration(&plan).await;
    state
        .audit(&claims.sub, "migration", &target, result.is_ok())
        .await;
    Ok(Json(result?))
}

pub async fn audit(State(state): State<AppState>) -> Json<Vec<crate::AuditEvent>> {
    Json(state.audit.lock().await.iter().cloned().collect())
}

fn push_option(args: &mut Vec<String>, name: &str, value: Option<String>) {
    if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
        args.push(name.into());
        args.push(value);
    }
}

async fn mutate(
    state: &AppState,
    claims: &Claims,
    action: &str,
    target: &str,
    args: Vec<String>,
) -> ApiResult<CommandOutput> {
    let actor = claims.sub.clone();
    let _guard = state.mutation_lock.lock().await;
    let result = state.service().execute(CommandRequest::new(args)).await;
    let success = result.as_ref().is_ok_and(|output| output.exit_code == 0);
    state.audit(&actor, action, target, success).await;
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Request as HttpRequest;
    use axum::http::StatusCode;
    use axum::Router;
    use raidman_core::BackendKind;
    use tower::ServiceExt;

    async fn setup() -> (Router, ServerFixture) {
        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::ServerConfig::for_test(BackendKind::Simulation);
        config.slot_registry = directory.path().join("slots.json");
        let state = config.state().await.unwrap();
        let fixture = ServerFixture { directory };
        (crate::app(state), fixture)
    }

    struct ServerFixture {
        #[allow(dead_code)]
        directory: tempfile::TempDir,
    }

    async fn body(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn authentication_is_required_and_login_enables_mutations() {
        let (app, _fixture) = setup().await;
        let unauthorized = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/arrays")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let invalid = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"username":"admin","password":"wrong"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);

        let login = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"username":"admin","password":"test-password-123"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let login_json = body(login).await;
        let token = login_json["access_token"].as_str().unwrap();

        let create = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/arrays/create")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"array":"/dev/md0","level":"raid1","devices":["/dev/sda","/dev/sdb"],"run":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            create.status(),
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&to_bytes(create.into_body(), 4096).await.unwrap())
        );

        let arrays = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/arrays")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(arrays.status(), StatusCode::OK);
        let arrays_json = body(arrays).await;
        assert_eq!(arrays_json.as_array().unwrap().len(), 1);
    }

    /// 用预置阵列与硬盘健康数据搭一个可请求的 app，验证采集->诊断合并->路由。
    async fn seeded_health_app(
        arrays: Vec<raidman_core::RaidArray>,
        health: Vec<raidman_core::DiskHealth>,
    ) -> (Router, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::ServerConfig::for_test(BackendKind::Simulation);
        config.slot_registry = directory.path().join("slots.json");
        let state = config.state().await.unwrap();
        let backend = std::sync::Arc::new(raidman_core::SimulationBackend::in_memory());
        backend
            .seed(raidman_core::SimulationState {
                arrays,
                health,
                ..Default::default()
            })
            .await;
        let state = AppState {
            // service/partitions 必须复用同一个 backend 实例，否则预置数据对
            // RaidService 路径（diagnose/report）不可见，与真实运行期不一致。
            service: raidman_core::RaidService::new(backend.clone()),
            partitions: raidman_core::PartitionService::new(backend.clone()),
            backend,
            ..state
        };
        (crate::app(state), directory)
    }

    async fn login_token(app: &Router) -> String {
        let login = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"username":"admin","password":"test-password-123"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        body(login).await["access_token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn disk_recommendations_distinguish_member_and_standby_disks() {
        let mut spare = raidman_core::DiskHealth {
            name: "sdc".into(),
            path: "/dev/sdc".into(),
            collector: Some("/usr/sbin/smartctl".into()),
            smart_attempted: true,
            smart_passed: Some(false),
            ..Default::default()
        };
        raidman_core::evaluate_disk_health(&mut spare);
        let free = disk_health_recommendations(&spare);
        assert!(
            free.iter().any(|item| item.contains("未加入阵列")),
            "空闲盘不能提“备份所在阵列”：{free:?}"
        );

        let mut member = spare.clone();
        member.member_of = Some("md0".into());
        let bound = disk_health_recommendations(&member);
        assert!(
            bound
                .iter()
                .any(|item| item.contains("md0") && item.contains("recovery")),
            "成员盘应指到具体阵列：{bound:?}"
        );
    }

    #[tokio::test]
    async fn disk_health_endpoint_feeds_diagnostics() {
        let mut failing = raidman_core::DiskHealth {
            name: "sdb".into(),
            path: "/dev/sdb".into(),
            kernel_state: Some("running".into()),
            online: true,
            collector: Some("/usr/sbin/smartctl".into()),
            smart_attempted: true,
            smart_state: Some("FAILED".into()),
            smart_passed: Some(false),
            pending_sectors: Some(12),
            ..Default::default()
        };
        raidman_core::evaluate_disk_health(&mut failing);
        assert_eq!(failing.status, raidman_core::Severity::Critical);

        let (app, _fixture) = seeded_health_app(
            vec![raidman_core::RaidArray {
                name: "md0".into(),
                path: "/dev/md0".into(),
                level: "raid1".into(),
                state: "active".into(),
                ..Default::default()
            }],
            vec![failing],
        )
        .await;
        let token = login_token(&app).await;

        let response = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/disks/health?refresh=1")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let health = body(response).await;
        assert_eq!(health.as_array().unwrap().len(), 1);
        assert_eq!(health[0]["status"], "critical");
        assert_eq!(health[0]["name"], "sdb");

        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/diagnostics")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let diagnostics = body(response).await;
        let codes: Vec<&str> = diagnostics
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["code"].as_str())
            .collect();
        assert!(
            codes.contains(&"DISK_SMART_FAILED"),
            "盘级 SMART 故障应并进诊断：{codes:?}"
        );
        assert_eq!(
            codes.first().copied(),
            Some("DISK_SMART_FAILED"),
            "盘体硬件问题应排在阵列条目之前：{codes:?}"
        );
    }

    #[tokio::test]
    async fn raw_endpoint_preserves_native_argument_passthrough() {
        let (app, _fixture) = setup().await;
        let login = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"username":"admin","password":"test-password-123"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let token = body(login).await["access_token"]
            .as_str()
            .unwrap()
            .to_string();
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/mdadm/execute")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"args":["--help"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// 巡检报告端点：一次返回阵列汇总、逐阵列结论与盘健康，供 cron/监控采集。
    #[tokio::test]
    async fn inspection_report_aggregates_arrays_and_disks() {
        let degraded = raidman_core::RaidArray {
            name: "md0".into(),
            path: "/dev/md0".into(),
            uuid: "deadbeef:cafe1234:00000000:00000000".into(),
            level: "raid1".into(),
            state: "clean".into(),
            degraded: 1,
            members: vec![raidman_core::ArrayMember {
                device: "/dev/sdb1".into(),
                slot: Some(1),
                state: "in_sync".into(),
                role: "primary".into(),
            }],
            ..Default::default()
        };
        let mut failing = raidman_core::DiskHealth {
            name: "sda".into(),
            path: "/dev/sda".into(),
            collector: Some("/usr/sbin/smartctl".into()),
            smart_attempted: true,
            smart_passed: Some(false),
            pending_sectors: Some(9),
            ..Default::default()
        };
        raidman_core::evaluate_disk_health(&mut failing);
        let (app, _fixture) =
            seeded_health_app(vec![degraded], vec![failing, healthy_disk()]).await;

        // 报告包含阵列与盘明细，必须走鉴权。
        let unauthorized = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/report")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let token = login_token(&app).await;
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/report")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let report = body(response).await;
        assert_eq!(report["backend"], "simulation");
        assert!(
            report["generated_at"]
                .as_str()
                .is_some_and(|stamp| stamp.contains('T')),
            "时间戳应为 RFC3339：{}",
            report["generated_at"]
        );
        let summary = &report["summary"];
        assert_eq!(summary["arrays"], 1);
        assert_eq!(summary["degraded"], 1);
        assert_eq!(summary["critical"], 1);
        assert_eq!(summary["healthy"], 0);
        assert_eq!(summary["disks"], 2);
        assert_eq!(summary["unhealthy_disks"], 1);
        let array = &report["arrays"][0];
        assert_eq!(array["name"], "md0");
        assert_eq!(array["raid_disks"], 2);
        assert_eq!(array["severity"], "critical");
        assert!(
            array["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|code| code == "DEGRADED"),
            "降级结论要出现在报告里：{}",
            array["findings"]
        );
        assert!(
            !array["recommendations"].as_array().unwrap().is_empty(),
            "报告要给出可执行建议"
        );
        assert_eq!(report["disks"][0]["status"], "critical");
    }

    fn healthy_disk() -> raidman_core::DiskHealth {
        let mut disk = raidman_core::DiskHealth {
            name: "sdb".into(),
            path: "/dev/sdb".into(),
            kernel_state: Some("running".into()),
            online: true,
            collector: Some("/usr/sbin/smartctl".into()),
            smart_attempted: true,
            smart_passed: Some(true),
            ..Default::default()
        };
        raidman_core::evaluate_disk_health(&mut disk);
        disk
    }
}
