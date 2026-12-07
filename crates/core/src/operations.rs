use crate::backend::{CommandOutput, CommandRequest, RaidBackend};
use crate::error::{RaidError, Result};
use crate::model::{
    Diagnostic, InspectionArray, InspectionReport, InspectionSummary, MigrationPlan, PartitionPlan,
    PartitionSpec, PlannedPartition, RaidArray, RecoveryPlan, Severity,
};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 同步停滞检测的单阵列记录：当前百分比与首次观测到该百分比的时刻。
#[derive(Debug, Clone)]
struct SyncWatchdogEntry {
    percent: f64,
    since: Instant,
}

/// 同步停滞判定阈值：同一百分比持续超过该时长即产出 SYNC_STALLED。
pub const SYNC_STALL_THRESHOLD: Duration = Duration::from_secs(900);

#[derive(Clone)]
pub struct RaidService {
    backend: Arc<dyn RaidBackend>,
    sync_watchdog: Arc<Mutex<BTreeMap<String, SyncWatchdogEntry>>>,
    sync_stall_threshold: Duration,
}

impl RaidService {
    pub fn new(backend: Arc<dyn RaidBackend>) -> Self {
        Self::with_sync_stall_threshold(backend, SYNC_STALL_THRESHOLD)
    }

    pub fn with_sync_stall_threshold(backend: Arc<dyn RaidBackend>, threshold: Duration) -> Self {
        Self {
            backend,
            sync_watchdog: Arc::new(Mutex::new(BTreeMap::new())),
            sync_stall_threshold: threshold,
        }
    }

    pub fn backend(&self) -> Arc<dyn RaidBackend> {
        self.backend.clone()
    }

    pub async fn execute(&self, request: CommandRequest) -> Result<CommandOutput> {
        self.backend.execute(&request).await
    }

    pub async fn find_array(&self, selector: &str) -> Result<RaidArray> {
        self.backend
            .arrays()
            .await?
            .into_iter()
            .find(|array| {
                array.path == selector
                    || array.name == selector
                    || array.uuid == selector
                    || std::path::Path::new(&array.path)
                        .file_name()
                        .and_then(|name| name.to_str())
                        == Some(selector)
            })
            .ok_or_else(|| RaidError::NotFound(format!("未找到阵列: {selector}")))
    }

    pub async fn diagnose(&self, selector: &str) -> Result<(RaidArray, Vec<Diagnostic>)> {
        let array = self.find_array(selector).await?;
        let mut diagnostics = analyze_array(&array);
        if let Some(stalled) = self.record_sync_progress(&array) {
            diagnostics.push(sync_stall_diagnostic(&array, stalled));
        }
        if let Some(trend) = record_sync_speed_diagnostic(&array) {
            diagnostics.push(trend);
        }
        Ok((array, diagnostics))
    }

    /// 批量健康巡检：一次采集全部阵列诊断与硬盘健康，汇总成可导出的报告，
    /// 供 cron/监控对接；判定与 diagnose 共用同一套代码（含跳进程的停滞检测）。
    pub async fn inspect(&self) -> Result<InspectionReport> {
        let arrays = self.backend.arrays().await?;
        let mut inspected = Vec::with_capacity(arrays.len());
        let mut summary = InspectionSummary::default();
        // 本轮仍在同步的阵列，用于巡检后回收失效的停滞记录。
        let mut syncing = BTreeSet::new();
        for array in &arrays {
            let mut diagnostics = analyze_array(array);
            if let Some(stalled) = self.record_sync_progress(array) {
                diagnostics.push(sync_stall_diagnostic(array, stalled));
            }
            if let Some(trend) = record_sync_speed_diagnostic(array) {
                diagnostics.push(trend);
            }
            let severity = diagnostics
                .iter()
                .map(|item| item.severity)
                .max()
                .unwrap_or_default();
            let mut recommendations: Vec<String> = Vec::new();
            for item in &diagnostics {
                for text in &item.recommendations {
                    if !recommendations.contains(text) {
                        recommendations.push(text.clone());
                    }
                }
            }
            summary.arrays += 1;
            match severity {
                Severity::Critical => summary.critical += 1,
                Severity::Warning => summary.warnings += 1,
                Severity::Info => summary.healthy += 1,
            }
            if array.is_degraded() {
                summary.degraded += 1;
            }
            if array.is_syncing() {
                summary.syncing += 1;
                syncing.insert(array.path.clone());
            }
            if diagnostics.iter().any(|item| item.code == "SYNC_STALLED") {
                summary.stalled += 1;
            }
            inspected.push(InspectionArray {
                path: array.path.clone(),
                name: array.name.clone(),
                level: array.level.clone(),
                state: array.state.clone(),
                uuid: array.uuid.clone(),
                // 首选 sysfs raid_disks（含缺失槽位）；仿真数据没这个字段时
                // 按成员槽位上限推算（spare 无槽位）。
                raid_disks: array
                    .raid_disks
                    .map(|disks| disks as usize)
                    .unwrap_or_else(|| {
                        array
                            .members
                            .iter()
                            .filter_map(|member| member.slot)
                            .max()
                            .map_or_else(|| array.members.len(), |slot| slot as usize + 1)
                    }),
                active_members: array.active_members(),
                degraded: array.degraded,
                sync_action: array.sync_action.clone(),
                sync_completed: array.sync_completed,
                sync_eta_secs: array.sync_eta_secs(),
                mismatch_count: array.mismatch_count,
                severity,
                findings: diagnostics.iter().map(|item| item.code.clone()).collect(),
                recommendations,
            });
        }
        let disks = self.backend.disk_health().await?;
        // 巡检能看到全部阵列，顺手清掉已消失/已同步结束阵列的遗留记录：否则
        // 一次断电或阵列下线后，旧记录会让后续查询一直误报停滞。
        self.prune_sync_records(&syncing);
        // 速率序列与停滞记录同生命周期：同步结束或阵列下线后就再无意义。
        prune_speed_histories_at(&sync_speed_path(), &syncing);

        summary.disks = disks.len();
        summary.unhealthy_disks = disks
            .iter()
            .filter(|disk| disk.status != Severity::Info)
            .count();
        Ok(InspectionReport {
            // 秒级精度：报告要落到文件名和 cron 日志里，纳秒串只会干扰 grep。
            generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            backend: self.backend.name().to_string(),
            summary,
            arrays: inspected,
            disks,
        })
    }

    // 同步停滞检测：同步中的阵列百分比连续超过阈值未推进时返回停滞时长；
    // 同步结束/空闲即清空记录。
    fn record_sync_progress(&self, array: &RaidArray) -> Option<Duration> {
        let mut watchdog = self.sync_watchdog.lock().expect("同步看门狗互斥锁");
        let (memory_stalled, entry) = evaluate_sync_stall(
            watchdog.remove(&array.path),
            array.is_syncing(),
            array.sync_completed,
            Instant::now(),
            self.sync_stall_threshold,
        );
        if let Some(entry) = entry {
            watchdog.insert(array.path.clone(), entry);
        }
        drop(watchdog);
        // 磁盘记录与进程内记录取更大的停滞时长：服务常驻时两者一致，CLI 单次
        // 查询只能靠文件累积历史。
        let disk_stalled = self.record_sync_progress_disk(array);
        memory_stalled.max(disk_stalled)
    }

    fn record_sync_progress_disk(&self, array: &RaidArray) -> Option<Duration> {
        let path = sync_watchdog_path();
        let mut records = read_sync_records(&path);
        let (stalled, record) = evaluate_sync_stall_record(
            records.get(&array.path).copied(),
            array.is_syncing(),
            array.sync_completed,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_secs() as i64)
                .unwrap_or_default(),
            self.sync_stall_threshold,
        );
        match record {
            Some(record) => {
                records.insert(array.path.clone(), record);
            }
            None => {
                records.remove(&array.path);
            }
        }
        write_sync_records(&path, &records);
        stalled
    }

    /// 只保留仍在同步的阵列记录，其余（阵列已下线或同步已结束）从文件里抹掉。
    fn prune_sync_records(&self, syncing: &BTreeSet<String>) {
        prune_sync_records_at(&sync_watchdog_path(), syncing);
    }

    pub async fn recovery_plan(
        &self,
        selector: &str,
        replacement: Option<&str>,
        verify_only: bool,
    ) -> Result<RecoveryPlan> {
        let array = self.find_array(selector).await?;
        let raid0 = matches!(array.level.as_str(), "raid0" | "0" | "linear");
        let degraded = array.is_degraded();
        let feasible = !(raid0 && degraded) && !array.members.is_empty();
        let mut commands = Vec::new();
        let mut warnings = Vec::new();

        if feasible {
            let active = array.is_active();
            if !active {
                let members: Vec<String> = array
                    .members
                    .iter()
                    .filter(|member| member.state != "faulty" && member.state != "removed")
                    .map(|member| member_path(&member.device))
                    .collect();
                let mut assemble = vec!["--assemble".into(), "--run".into(), array.path.clone()];
                assemble.extend(members);
                commands.push(assemble);
            }
            if verify_only || !degraded {
                commands.push(vec!["--action=check".into(), array.path.clone()]);
            } else if let Some(replacement) = replacement {
                commands.push(vec![
                    "--manage".into(),
                    array.path.clone(),
                    "--add".into(),
                    replacement.into(),
                ]);
                commands.push(vec!["--wait".into(), array.path.clone()]);
                commands.push(vec!["--action=check".into(), array.path.clone()]);
            } else {
                warnings.push("未提供替代盘；只能装配并读取现有数据，不能重建冗余。".into());
            }
        }

        let reason = if !feasible && raid0 && degraded {
            "RAID0/linear 无冗余，成员缺失后无法仅靠阵列恢复数据。".into()
        } else if !feasible {
            "没有可用成员，无法形成恢复计划。".into()
        } else if degraded {
            "阵列可降级读取，提供健康替代盘后可重建丢失成员。".into()
        } else {
            "阵列健康；计划仅执行一致性校验。".into()
        };

        if feasible && degraded {
            warnings
                .push("恢复操作可能引起长时间 I/O；执行前应备份关键数据并监控磁盘 SMART。".into());
        }

        Ok(RecoveryPlan {
            array: array.path.clone(),
            feasible,
            reason,
            commands,
            verification: vec![
                format!("raidman-mdadm --detail {}", array.path),
                format!("raidman-mdadm --action=check {}", array.path),
                "检查阵列状态为 clean、degraded 为 0、sync_completed 为 100%。".into(),
            ],
            warnings,
        })
    }

    pub async fn execute_recovery(&self, plan: &RecoveryPlan) -> Result<Vec<CommandOutput>> {
        if !plan.feasible {
            return Err(RaidError::Validation(plan.reason.clone()));
        }
        execute_plan(self.backend.as_ref(), &plan.commands).await
    }

    pub async fn migration_plan(
        &self,
        selector: &str,
        target_level: &str,
        additional_disks: &[String],
        backup_file: Option<&str>,
    ) -> Result<MigrationPlan> {
        let array = self.find_array(selector).await?;
        let current_level = normalize_level(&array.level);
        let target = normalize_level(target_level);
        let current = array.active_members().max(1);
        let level_change = current_level != target;
        let minimum = match target {
            "raid1" => 2,
            "raid4" | "raid5" => 3,
            "raid6" => 4,
            "raid0" => 1,
            _ => {
                return Err(RaidError::Validation(format!(
                    "不支持的迁移目标: {target_level}"
                )))
            }
        };
        let required = match (current_level, target) {
            ("raid0", "raid4" | "raid5") | ("raid5", "raid6") => {
                current.saturating_add(1).max(minimum)
            }
            ("raid4", "raid5") | ("raid5", "raid4") => current.max(minimum),
            ("raid4", "raid4") | ("raid5", "raid5") | ("raid6", "raid6")
                if !additional_disks.is_empty() =>
            {
                current.saturating_add(additional_disks.len())
            }
            _ => current.max(minimum),
        };
        let additions = required.saturating_sub(current);
        let supported_shape = match (current_level, target) {
            ("raid4", "raid5") | ("raid5", "raid4") | ("raid5", "raid6") => true,
            ("raid4", "raid4") | ("raid5", "raid5") | ("raid6", "raid6") => additions > 0,
            _ => false,
        };
        let reshape_required = level_change || additions > 0;

        let reason = if array.is_degraded() {
            Some("降级阵列必须先完成重建，禁止在线迁移。".into())
        } else if !array.is_active() {
            Some("阵列当前不是活动状态，必须先装配并完成同步。".into())
        } else if !supported_shape {
            if level_change {
                Some(format!(
                    "Linux md 驱动不支持从 {} 在线重塑为 {}；工具不会执行必然失败的命令。请采用离线复制迁移。",
                    array.level, target_level
                ))
            } else {
                Some("当前参数没有可执行的在线扩容操作。".into())
            }
        } else if additions > additional_disks.len() {
            Some(format!(
                "目标 {target_level} 还需要 {additions} 块磁盘，当前仅提供 {} 块。",
                additional_disks.len()
            ))
        } else if reshape_required && backup_file.is_none() {
            Some("RAID 级别或形状迁移必须提供位于阵列之外的 --backup-file 元数据检查点。".into())
        } else {
            None
        };
        let feasible = reason.is_none();
        let mut commands = Vec::new();
        if feasible {
            let mut grow = vec![
                "--grow".into(),
                array.path.clone(),
                "--level".into(),
                target.into(),
                "--raid-devices".into(),
                required.to_string(),
            ];
            if let Some(backup) = backup_file {
                grow.push("--backup-file".into());
                grow.push(backup.into());
            }
            if additions > 0 {
                grow.push("--add".into());
                grow.extend(additional_disks.iter().take(additions).cloned());
            }
            commands.push(grow);
            commands.push(vec!["--wait".into(), array.path.clone()]);
            commands.push(vec!["--action=check".into(), array.path.clone()]);
        }
        let mut warnings = vec![
            "级别或形状迁移会创建元数据检查点；执行前仍必须准备阵列之外的独立数据备份。".into(),
            "--backup-file 检查点不是完整数据备份，也不能用于自动回滚。".into(),
            "Linux md 仅支持特定级别转换；不支持的组合应采用离线复制迁移。".into(),
            "迁移失败时本工具不自动执行回滚，应从独立数据备份恢复。".into(),
        ];
        if backup_file.is_none() {
            warnings.push("未指定 --backup-file；级别/形状迁移将被拒绝。".into());
        }

        Ok(MigrationPlan {
            array: array.path,
            from_level: array.level.clone(),
            to_level: target_level.into(),
            feasible,
            reason: reason.unwrap_or_else(|| {
                format!(
                    "可在线扩容或执行受支持的级别重塑：{} → {}。",
                    current_level, target
                )
            }),
            commands,
            backup_required: reshape_required,
            rollback: Vec::new(),
            warnings,
        })
    }

    pub async fn execute_migration(&self, plan: &MigrationPlan) -> Result<Vec<CommandOutput>> {
        if !plan.feasible {
            return Err(RaidError::Validation(plan.reason.clone()));
        }
        execute_plan(self.backend.as_ref(), &plan.commands).await
    }
}

fn member_path(device: &str) -> String {
    if device.starts_with("/dev/") || device.starts_with('/') {
        device.to_string()
    } else {
        format!("/dev/{device}")
    }
}

fn normalize_level(level: &str) -> &str {
    match level {
        "0" => "raid0",
        "1" => "raid1",
        "4" => "raid4",
        "5" => "raid5",
        "6" => "raid6",
        "10" => "raid10",
        other => other,
    }
}

fn is_redundant_level(level: &str) -> bool {
    matches!(
        normalize_level(&level.to_ascii_lowercase()),
        "raid1" | "raid4" | "raid5" | "raid6" | "raid10"
    )
}

pub fn analyze_array(array: &RaidArray) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let state = array.state.to_ascii_lowercase();
    if array.members.is_empty() {
        diagnostics.push(Diagnostic {
            array: array.path.clone(),
            severity: Severity::Critical,
            code: "NO_MEMBERS".into(),
            message: "阵列没有可用成员。".into(),
            evidence: vec![format!("state={}", array.state)],
            recommendations: vec!["立即停止写入，检查设备链路和 md 元数据。".into()],
        });
    }
    if array.is_degraded() {
        let failed: Vec<String> = array
            .members
            .iter()
            .filter(|member| member.state == "faulty" || member.state == "removed")
            .map(|member| member.device.clone())
            .collect();
        diagnostics.push(Diagnostic {
            array: array.path.clone(),
            severity: Severity::Critical,
            code: "DEGRADED".into(),
            message: format!(
                "阵列降级 {} 个成员，存在数据丢失风险。",
                array.degraded.max(1)
            ),
            evidence: if failed.is_empty() {
                vec![
                    format!("state={}", array.state),
                    format!("degraded={}", array.degraded),
                ]
            } else {
                failed
                    .iter()
                    .map(|device| format!("故障盘: {device}"))
                    .collect()
            },
            recommendations: vec![
                "备份可读取的数据，检查故障盘日志和 SMART。".into(),
                "使用同容量或更大健康盘执行 --add 重建。".into(),
                "重建完成后执行 raidman-mdadm --action=check。".into(),
            ],
        });
    }
    // 同步进行中：包括进度未知（内核报 DELAYED 暂停、或 check/repair 无进度行）的情形
    let syncing = array.is_syncing();
    let progress = array.sync_completed.filter(|progress| *progress < 100.0);
    if progress.is_some() || (syncing && array.sync_completed.is_none()) {
        let percent_text = progress
            .map(|progress| format!("当前进度 {progress:.1}%"))
            .unwrap_or_else(|| "进度暂不可用".to_string());
        let mut evidence = progress
            .map(|progress| vec![format!("sync_completed={progress:.1}")])
            .unwrap_or_default();
        if let Some(action) = &array.sync_action {
            evidence.push(format!("sync_action={action}"));
        }
        if let Some(speed) = array.sync_speed_kib {
            evidence.push(format!("sync_speed_kib={speed}"));
        }
        let eta_text = array
            .sync_eta_secs()
            .map(|eta| {
                evidence.push(format!("eta_secs={eta}"));
                format!("，预计剩余约 {}", format_duration(eta))
            })
            .unwrap_or_default();
        diagnostics.push(Diagnostic {
            array: array.path.clone(),
            severity: Severity::Warning,
            code: "SYNC_IN_PROGRESS".into(),
            message: format!("阵列正在同步/重塑，{percent_text}{eta_text}。"),
            evidence,
            recommendations: vec!["避免高负载写入并持续观察，直到状态变为 clean。".into()],
        });
    }
    // 一致性计数不为零：只有冗余级别才有意义，提示低负载时段 repair
    if let Some(count) = array.mismatch_count {
        if count > 0 && is_redundant_level(&array.level) {
            diagnostics.push(Diagnostic {
                array: array.path.clone(),
                severity: Severity::Warning,
                code: "MISMATCH_COUNT".into(),
                message: format!(
                    "一致性计数不为零（{count}），镜像/校验块与数据可能存在静默不一致。"
                ),
                evidence: vec![
                    format!("mismatch_cnt={count}"),
                    format!("level={}", array.level),
                ],
                recommendations: vec![
                    "在低负载时段执行 --action=repair 修复并重读计数。".into(),
                    "若修复后计数仍持续增长，优先检查线缆/内存并备份数据。".into(),
                ],
            });
        }
    }
    if state.contains("fail") || state.contains("inactive") {
        diagnostics.push(Diagnostic {
            array: array.path.clone(),
            severity: Severity::Critical,
            code: "ARRAY_INACTIVE".into(),
            message: "阵列处于失效或非活动状态。".into(),
            evidence: vec![format!("state={}", array.state)],
            recommendations: vec!["不要重复 --create；先 --assemble，必要时使用 --scan。".into()],
        });
    }
    if diagnostics.is_empty() {
        diagnostics.push(Diagnostic {
            array: array.path.clone(),
            severity: Severity::Info,
            code: "HEALTHY".into(),
            message: "未发现降级、故障成员或同步异常。".into(),
            evidence: vec![
                format!("level={}", array.level),
                format!("state={}", array.state),
            ],
            recommendations: vec!["保持定期一致性检查与配置备份。".into()],
        });
    }
    diagnostics
}

// 纯判定：同步中的阵列百分比未变时累计停滞时长；进度变化或非同步态则重建/清空记录。
// 返回 (停滞时长, 本轮应写入的记录)。
fn evaluate_sync_stall(
    previous: Option<SyncWatchdogEntry>,
    syncing: bool,
    percent: Option<f64>,
    now: Instant,
    threshold: Duration,
) -> (Option<Duration>, Option<SyncWatchdogEntry>) {
    if !syncing {
        return (None, None);
    }
    let percent = percent.unwrap_or(0.0);
    match previous {
        Some(entry) if entry.percent == percent => {
            let elapsed = now.duration_since(entry.since);
            ((elapsed >= threshold).then_some(elapsed), Some(entry))
        }
        _ => (
            None,
            Some(SyncWatchdogEntry {
                percent,
                since: now,
            }),
        ),
    }
}

// 磁盘版停滞记录：与进程内 watchdog 同一判定，但用墙钟秒以便跳进程、跳主机重启
// 之后仍可比较。
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct SyncStallRecord {
    percent: f64,
    since_unix: i64,
}

fn evaluate_sync_stall_record(
    previous: Option<SyncStallRecord>,
    syncing: bool,
    percent: Option<f64>,
    now_unix: i64,
    threshold: Duration,
) -> (Option<Duration>, Option<SyncStallRecord>) {
    if !syncing {
        return (None, None);
    }
    let percent = percent.unwrap_or(0.0);
    match previous {
        Some(record) if record.percent == percent => {
            let elapsed = now_unix.saturating_sub(record.since_unix).max(0) as u64;
            (
                (elapsed >= threshold.as_secs()).then_some(Duration::from_secs(elapsed)),
                Some(record),
            )
        }
        _ => (
            None,
            Some(SyncStallRecord {
                percent,
                since_unix: now_unix,
            }),
        ),
    }
}

// 记录文件默认放在服务状态目录下（root 运维场景）；该目录不存在时退回按 uid
// 隔离的 /tmp 路径，保证普通用户执行 CLI 时也能累积历史。
fn sync_watchdog_path() -> PathBuf {
    if let Some(path) = std::env::var_os("RAIDMAN_SYNC_WATCHDOG_STATE") {
        return PathBuf::from(path);
    }
    let persistent = PathBuf::from("/var/lib/raidman/sync-watchdog.json");
    if persistent.parent().is_some_and(|dir| dir.is_dir()) {
        return persistent;
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/raidman-sync-watchdog-{uid}.json"))
}

fn read_sync_records(path: &Path) -> BTreeMap<String, SyncStallRecord> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

// 写入失败（目录不存在、权限不足）静默忽略：停滞检测退化回仅进程内记录，
// 不能把可观测性增强变成诊断命令本身的新错误。
fn write_sync_records(path: &Path, records: &BTreeMap<String, SyncStallRecord>) {
    let Ok(bytes) = serde_json::to_vec_pretty(records) else {
        return;
    };
    let temporary = path.with_extension("json.tmp");
    let _ = std::fs::write(&temporary, bytes);
    let _ = std::fs::rename(&temporary, path);
}

// 回收失效记录：只保留 syncing 集合里的阵列。路径参数化便于单测，也让
// 巡检（能看全部阵列）可以一次性清理掉已下线阵列的残留。
fn prune_sync_records_at(path: &Path, syncing: &BTreeSet<String>) -> usize {
    let mut records = read_sync_records(path);
    let before = records.len();
    records.retain(|key, _| syncing.contains(key));
    if records.len() != before {
        write_sync_records(path, &records);
    }
    before - records.len()
}

/// 同步速率的一个采样点：墙钟秒 + 内核 `md/sync_speed`（KiB/s）。用墙钟是为了
/// 让 cron 里的多次 `raidman diagnose`（每次都是新进程）能拼出同一条时间序列。
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct SyncSpeedSample {
    at_unix: i64,
    speed_kib: u64,
}

/// 趋势判定的最小样本数与最小时间跨度：单点抖动（内核刚起同步时速度爬坡）不足以
/// 说明问题，两个点也不足以区分“慢”与“正在变慢”。
pub const SYNC_SPEED_MIN_SAMPLES: usize = 3;
pub const SYNC_SPEED_MIN_WINDOW_SECS: i64 = 60;
/// 每个阵列最多留多少个采样点，防止状态文件无界增长。
pub const SYNC_SPEED_MAX_SAMPLES: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SyncSpeedTrend {
    Accelerating,
    Steady,
    Decelerating,
}

impl SyncSpeedTrend {
    pub fn label(self) -> &'static str {
        match self {
            Self::Accelerating => "加速",
            Self::Steady => "平稳",
            Self::Decelerating => "减速",
        }
    }
}

/// 前半段均值与后半段均值比较，±40% 以内算平稳：loop/机械盘在同步过程中的瞬时
/// 速度波动经常超过 20%，阈值再低就会把正常抖动报成趋势。
/// 返回 (趋势, 前半均值, 后半均值)，样本不足时 None。
fn evaluate_sync_speed_trend(samples: &[SyncSpeedSample]) -> Option<(SyncSpeedTrend, u64, u64)> {
    if samples.len() < SYNC_SPEED_MIN_SAMPLES {
        return None;
    }
    let (first, last) = (samples.first()?, samples.last()?);
    if last.at_unix - first.at_unix < SYNC_SPEED_MIN_WINDOW_SECS {
        return None;
    }
    let mid = samples.len() / 2;
    let average = |range: &[SyncSpeedSample]| -> u64 {
        let sum: u64 = range.iter().map(|sample| sample.speed_kib).sum();
        sum / range.len() as u64
    };
    let early = average(&samples[..mid]);
    let late = average(&samples[mid..]);
    let trend = if late * 5 < early * 3 {
        SyncSpeedTrend::Decelerating
    } else if late * 5 > early * 8 {
        SyncSpeedTrend::Accelerating
    } else {
        SyncSpeedTrend::Steady
    };
    Some((trend, early, late))
}

/// 追加一次采样：同一秒的重复观测覆盖旧值（CLI 与常驻 monitor 可能同时写），
/// 速度未知（内核尚未报出）时只回读历史、不写点，返回截至本轮的完整序列。
fn append_speed_sample(
    mut history: Vec<SyncSpeedSample>,
    now_unix: i64,
    speed_kib: Option<u64>,
) -> Vec<SyncSpeedSample> {
    if let Some(speed) = speed_kib {
        history.retain(|sample| sample.at_unix != now_unix);
        history.push(SyncSpeedSample {
            at_unix: now_unix,
            speed_kib: speed,
        });
        history.sort_by_key(|sample| sample.at_unix);
        let overflow = history.len().saturating_sub(SYNC_SPEED_MAX_SAMPLES);
        history.drain(0..overflow);
    }
    history
}

// 速率历史与停滞记录分文件存放：两者的生命周期不同（停滞记录按百分比重建即失效，
// 速率序列要跨过进度推进一直留着），混在一个结构里会让 f4 的判定被牵连。
fn sync_speed_path() -> PathBuf {
    if let Some(path) = std::env::var_os("RAIDMAN_SYNC_SPEED_STATE") {
        return PathBuf::from(path);
    }
    let uid = unsafe { libc::getuid() };
    if Path::new("/var/lib/raidman").is_dir() {
        return PathBuf::from("/var/lib/raidman/sync-speed.json");
    }
    PathBuf::from(format!("/tmp/raidman-sync-speed-{uid}.json"))
}

fn read_speed_histories(path: &Path) -> BTreeMap<String, Vec<SyncSpeedSample>> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_speed_histories(path: &Path, histories: &BTreeMap<String, Vec<SyncSpeedSample>>) {
    let Ok(bytes) = serde_json::to_vec_pretty(histories) else {
        return;
    };
    let temporary = path.with_extension("json.tmp");
    let _ = std::fs::write(&temporary, bytes);
    let _ = std::fs::rename(&temporary, path);
}

fn prune_speed_histories_at(path: &Path, syncing: &BTreeSet<String>) -> usize {
    let mut histories = read_speed_histories(path);
    let before = histories.len();
    histories.retain(|key, _| syncing.contains(key));
    if histories.len() != before {
        write_speed_histories(path, &histories);
    }
    before - histories.len()
}

/// 速率趋势诊断：只在同步中采样，样本不足时静默返回 None（不制造噪音）。
/// 减速单独给 Warning——它是“还没停滞但正在变慢”的早期信号，比 SYNC_STALLED 早得多。
fn record_sync_speed_diagnostic(array: &RaidArray) -> Option<Diagnostic> {
    let path = sync_speed_path();
    let mut histories = read_speed_histories(&path);
    if !array.is_syncing() {
        if histories.remove(&array.path).is_some() {
            write_speed_histories(&path, &histories);
        }
        return None;
    }
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or_default();
    let history = append_speed_sample(
        histories.get(&array.path).cloned().unwrap_or_default(),
        now_unix,
        array.sync_speed_kib,
    );
    let samples = history.len();
    let window = history
        .last()
        .zip(history.first())
        .map(|(last, first)| last.at_unix - first.at_unix)
        .unwrap_or_default();
    histories.insert(array.path.clone(), history.clone());
    write_speed_histories(&path, &histories);
    let (trend, early, late) = evaluate_sync_speed_trend(&history)?;
    let mut evidence = vec![
        format!("samples={samples}"),
        format!("window_secs={window}"),
        format!("early_avg_kib={early}"),
        format!("late_avg_kib={late}"),
    ];
    if let Some(action) = &array.sync_action {
        evidence.push(format!("sync_action={action}"));
    }
    if let (Some(total), Some(percent)) = (array.sync_total_sectors, array.sync_completed) {
        evidence.push(format!("sync_completed={percent:.1}"));
        evidence.push(format!("sync_total_sectors={total}"));
    }
    Some(Diagnostic {
        array: array.path.clone(),
        severity: if trend == SyncSpeedTrend::Decelerating {
            Severity::Warning
        } else {
            Severity::Info
        },
        code: "SYNC_SPEED_TREND".into(),
        message: match trend {
            SyncSpeedTrend::Decelerating => format!(
                "同步速率趋势为减速：前半段均值 {early} KiB/s，后半段 {late} KiB/s（{samples} 个样本/{window}s）。"
            ),
            other => format!(
                "同步速率趋势为{}：前半段均值 {early} KiB/s，后半段 {late} KiB/s（{samples} 个样本/{window}s）。",
                other.label()
            ),
        },
        evidence,
        recommendations: if trend == SyncSpeedTrend::Decelerating {
            vec![
                "用 `raidman health` 比对成员盘，先排除慢盘或 SMART 退化。".into(),
                "确认同步时段是否有并发备份/校验任务抢占带宽。".into(),
            ]
        } else {
            vec!["无需干预，保持到同步结束再复查。".into()]
        },
    })
}

// 停滞诊断：进度冻结说明可能存在 I/O 饥饿、慢盘或内核问题，需要人工介入。
fn sync_stall_diagnostic(array: &RaidArray, stalled: Duration) -> Diagnostic {
    let progress = array.sync_completed.unwrap_or(0.0);
    let mut evidence = vec![
        format!("stalled_secs={}", stalled.as_secs()),
        format!("sync_completed={progress:.1}"),
    ];
    if let Some(action) = &array.sync_action {
        evidence.push(format!("sync_action={action}"));
    }
    if let Some(speed) = array.sync_speed_kib {
        evidence.push(format!("sync_speed_kib={speed}"));
    }
    Diagnostic {
        array: array.path.clone(),
        severity: Severity::Critical,
        code: "SYNC_STALLED".into(),
        message: format!(
            "同步停滞 {} 分钟，进度停留在 {:.1}%，可能存在写入负载饥饿或内核问题。",
            stalled.as_secs() / 60,
            progress
        ),
        evidence,
        recommendations: vec![
            "检查阵列 I/O 与成员盘 SMART，确认是否有慢速盘拖慢同步。".into(),
            "必要时暂停其它写入负载；如长期无推进，评估更换成员盘。".into(),
        ],
    }
}

fn format_duration(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes >= 60 {
        format!("{} 小时 {} 分钟", minutes / 60, minutes % 60)
    } else if minutes > 0 {
        format!("{minutes} 分钟")
    } else {
        format!("{seconds} 秒")
    }
}

async fn execute_plan(
    backend: &dyn RaidBackend,
    commands: &[Vec<String>],
) -> Result<Vec<CommandOutput>> {
    let mut outputs = Vec::new();
    for args in commands {
        let output = backend.execute(&CommandRequest::new(args.clone())).await?;
        output.ensure_success()?;
        outputs.push(output);
    }
    Ok(outputs)
}

#[derive(Clone)]
pub struct PartitionService {
    backend: Arc<dyn RaidBackend>,
}

impl PartitionService {
    pub fn new(backend: Arc<dyn RaidBackend>) -> Self {
        Self { backend }
    }

    pub async fn plan(&self, specs: &[PartitionSpec]) -> Result<PartitionPlan> {
        if specs.is_empty() {
            return Err(RaidError::Validation("分区计划不能为空".into()));
        }
        let disks = self.backend.disks().await?;
        let max_part = loop_max_part();
        let mut grouped: BTreeMap<String, Vec<&PartitionSpec>> = BTreeMap::new();
        let mut labels = BTreeSet::new();
        for spec in specs {
            if spec.size_mib == 0 || spec.label.trim().is_empty() {
                return Err(RaidError::Validation("分区大小和标签不能为空".into()));
            }
            if !labels.insert(spec.label.clone()) {
                return Err(RaidError::Validation(format!(
                    "分区标签重复: {}",
                    spec.label
                )));
            }
            let normalized_type = normalized_type_code(&spec.type_code);
            if !["FD00", "A19E", "E6D6"].contains(&normalized_type.as_str()) {
                return Err(RaidError::Validation(
                    "仅允许 Linux RAID (0xFD00) 或 RAID 自动检测分区类型".into(),
                ));
            }
            grouped.entry(spec.disk.clone()).or_default().push(spec);
        }

        let mut partitions = Vec::new();
        let mut commands = Vec::new();
        let mut warnings = vec![
            "应用计划会重写指定磁盘的分区表，执行前必须备份并确认设备身份。".into(),
            "跨物理磁盘选取不同分区创建 RAID 时，建议容量一致并开启定期检查。".into(),
        ];
        for (selector, mut disk_specs) in grouped {
            let disk = disks
                .iter()
                .find(|disk| {
                    disk.path == selector || disk.name == selector || disk.stable_key() == selector
                })
                .ok_or_else(|| RaidError::NotFound(format!("未找到磁盘: {selector}")))?;
            let capacity_mib = disk.size_bytes / (1024 * 1024);
            let requested: u64 = disk_specs.iter().map(|spec| spec.size_mib).sum();
            if requested.saturating_add(1) > capacity_mib {
                return Err(RaidError::Validation(format!(
                    "{} 请求 {requested} MiB，超过可用容量 {capacity_mib} MiB",
                    disk.path
                )));
            }
            if !disk.partitions.is_empty() {
                warnings.push(format!(
                    "{} 已有 {} 个分区，应用将覆盖其分区表。",
                    disk.path,
                    disk.partitions.len()
                ));
            }
            disk_specs.sort_by_key(|spec| spec.label.clone());
            let use_kpartx = loop_requires_kpartx(&disk.name, max_part.as_deref());
            let mut filesystem_commands = Vec::new();
            let mut cursor = 1;
            for (index, spec) in disk_specs.iter().enumerate() {
                let number = index as u32 + 1;
                let device = partition_device(&disk.name, number, use_kpartx);
                partitions.push(PlannedPartition {
                    disk: disk.path.clone(),
                    number,
                    device: device.clone(),
                    label: spec.label.clone(),
                    start_mib: cursor,
                    size_mib: spec.size_mib,
                    type_code: spec.type_code.clone(),
                });
                if let Some(fs_type) = &spec.fs_type {
                    let program = match fs_type.as_str() {
                        "ext4" => Some("mkfs.ext4"),
                        "xfs" => Some("mkfs.xfs"),
                        "btrfs" => Some("mkfs.btrfs"),
                        _ => None,
                    }
                    .ok_or_else(|| RaidError::Validation(format!("不支持的文件系统: {fs_type}")))?;
                    filesystem_commands.push(vec![program.into(), "-F".into(), device]);
                }
                cursor += spec.size_mib;
            }
            if use_kpartx {
                for (index, spec) in disk_specs.iter().enumerate() {
                    let number = index as u32 + 1;
                    commands.push(vec![
                        "sgdisk".into(),
                        "--clear".into(),
                        format!("--new={number}:2048:+{}M", spec.size_mib),
                        format!(
                            "--typecode={number}:{}",
                            normalized_type_code(&spec.type_code)
                        ),
                        format!("--change-name={number}:{}", spec.label.replace('\n', " ")),
                        disk.path.clone(),
                    ]);
                }
                commands.push(vec!["kpartx".into(), "-a".into(), disk.path.clone()]);
            } else {
                commands.push(vec!["sfdisk".into(), disk.path.clone()]);
                commands.push(vec!["partprobe".into(), disk.path.clone()]);
            }
            commands.extend(filesystem_commands);
        }
        Ok(PartitionPlan {
            partitions,
            commands,
            destructive: true,
            warnings,
        })
    }

    pub async fn apply(
        &self,
        specs: &[PartitionSpec],
        confirm_destructive: bool,
        wipe_signatures: bool,
    ) -> Result<Vec<CommandOutput>> {
        if !confirm_destructive {
            return Err(RaidError::Validation("必须显式确认破坏性分区操作".into()));
        }
        let plan = self.plan(specs).await?;
        if self.backend.name() == "simulation" {
            return Ok(plan
                .commands
                .iter()
                .map(|command| {
                    CommandOutput::success(format!("[simulation] {}\n", command.join(" ")))
                })
                .collect());
        }
        let max_part = loop_max_part();
        let mut grouped: BTreeMap<String, Vec<&PartitionSpec>> = BTreeMap::new();
        for spec in specs {
            grouped.entry(spec.disk.clone()).or_default().push(spec);
        }
        let mut outputs = Vec::new();
        for (selector, mut disk_specs) in grouped {
            let disk = self
                .backend
                .disks()
                .await?
                .into_iter()
                .find(|disk| {
                    disk.path == selector || disk.name == selector || disk.stable_key() == selector
                })
                .ok_or_else(|| RaidError::NotFound(format!("未找到磁盘: {selector}")))?;
            ensure_disk_not_mounted(&disk)?;
            if wipe_signatures {
                let output = run_system(vec![
                    "wipefs".into(),
                    "-a".into(),
                    "-f".into(),
                    disk.path.clone(),
                ])
                .await?;
                output.ensure_success()?;
                outputs.push(output);
            }
            disk_specs.sort_by_key(|spec| spec.label.clone());
            let use_kpartx = loop_requires_kpartx(&disk.name, max_part.as_deref());
            if use_kpartx {
                for (index, spec) in disk_specs.iter().enumerate() {
                    let number = index as u32 + 1;
                    let output = run_system(vec![
                        "sgdisk".into(),
                        "--clear".into(),
                        format!("--new={number}:2048:+{}M", spec.size_mib),
                        format!(
                            "--typecode={number}:{}",
                            normalized_type_code(&spec.type_code)
                        ),
                        format!("--change-name={number}:{}", spec.label.replace('\n', " ")),
                        disk.path.clone(),
                    ])
                    .await?;
                    output.ensure_success()?;
                    outputs.push(output);
                }
                let output =
                    run_system(vec!["kpartx".into(), "-a".into(), disk.path.clone()]).await?;
                output.ensure_success()?;
                outputs.push(output);
            } else {
                let script = sfdisk_script(&disk_specs)?;
                let output = run_system_with_stdin(
                    vec!["sfdisk".into(), "--force".into(), disk.path.clone()],
                    script,
                )
                .await?;
                output.ensure_success()?;
                outputs.push(output);
                let output = run_system(vec!["partprobe".into(), disk.path.clone()]).await?;
                output.ensure_success()?;
                outputs.push(output);
            }
            let devices: Vec<String> = plan
                .partitions
                .iter()
                .filter(|partition| partition.disk == disk.path)
                .map(|partition| partition.device.clone())
                .collect();
            wait_for_block_devices(&devices).await?;
        }
        for command in plan
            .commands
            .iter()
            .filter(|command| command[0].starts_with("mkfs."))
        {
            let output = run_system(command.clone()).await?;
            output.ensure_success()?;
            outputs.push(output);
        }
        Ok(outputs)
    }
}

fn ensure_disk_not_mounted(disk: &crate::model::DiskInfo) -> Result<()> {
    let mounts = std::fs::read_to_string("/proc/mounts")?;
    let mounted = mounts.lines().any(|line| {
        line.split_whitespace().next().is_some_and(|source| {
            source == disk.path
                || source.starts_with(&format!("/dev/mapper/{}p", disk.name))
                || disk
                    .partitions
                    .iter()
                    .any(|partition| partition.path == source)
        })
    });
    if mounted {
        return Err(RaidError::Validation(format!(
            "{} 或其分区仍在挂载状态",
            disk.path
        )));
    }
    Ok(())
}

fn sfdisk_script(specs: &[&PartitionSpec]) -> Result<String> {
    let mut script = String::from("label: gpt\nunit: sectors\n\n");
    let mut start_sector = 2048u64;
    for spec in specs {
        let sectors = spec
            .size_mib
            .checked_mul(2048)
            .ok_or_else(|| RaidError::Validation("分区大小溢出".into()))?;
        script.push_str(&format!(
            "start={start_sector}, size={sectors}, type={}, name=\"{}\"\n",
            normalized_type_code(&spec.type_code),
            spec.label.replace('"', "").replace('\n', " ")
        ));
        start_sector += sectors;
    }
    Ok(script)
}

fn normalized_type_code(value: &str) -> String {
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value)
        .to_ascii_uppercase()
}

fn loop_max_part() -> Option<String> {
    std::fs::read_to_string("/sys/module/loop/parameters/max_part")
        .ok()
        .map(|value| value.trim().to_string())
}

fn loop_requires_kpartx(disk_name: &str, max_part: Option<&str>) -> bool {
    disk_name.starts_with("loop") && max_part == Some("0")
}

fn partition_device(disk_name: &str, number: u32, use_kpartx: bool) -> String {
    if use_kpartx {
        format!("/dev/mapper/{disk_name}p{number}")
    } else {
        partition_path(disk_name, number)
    }
}

async fn wait_for_block_devices(devices: &[String]) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut missing = Vec::new();
        for device in devices {
            let ready = tokio::fs::metadata(device)
                .await
                .is_ok_and(|metadata| metadata.file_type().is_block_device());
            if !ready {
                missing.push(device.as_str());
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(RaidError::Validation(format!(
                "分区设备节点未在 30 秒内出现: {}",
                missing.join(", ")
            )));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

pub fn partition_path(disk_name: &str, number: u32) -> String {
    let suffix = if disk_name
        .chars()
        .last()
        .is_some_and(|character| character.is_ascii_digit())
    {
        format!("p{number}")
    } else {
        number.to_string()
    };
    format!("/dev/{disk_name}{suffix}")
}

async fn run_system(args: Vec<String>) -> Result<CommandOutput> {
    run_system_with_stdin(args, String::new()).await
}

async fn run_system_with_stdin(args: Vec<String>, stdin: String) -> Result<CommandOutput> {
    let program = args
        .first()
        .ok_or_else(|| RaidError::Validation("命令不能为空".into()))?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(&args[1..])
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|source| RaidError::Spawn {
        program: program.clone(),
        source,
    })?;
    if let Some(mut input) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        input
            .write_all(stdin.as_bytes())
            .await
            .map_err(RaidError::Io)?;
    }
    let output = child.wait_with_output().await.map_err(RaidError::Io)?;
    Ok(CommandOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code().unwrap_or(-1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ArrayMember;

    fn array() -> RaidArray {
        RaidArray {
            name: "md0".into(),
            path: "/dev/md0".into(),
            uuid: "test".into(),
            level: "raid1".into(),
            state: "active, degraded".into(),
            degraded: 1,
            raid_disks: Some(2),
            members: vec![
                ArrayMember {
                    device: "sda".into(),
                    slot: Some(0),
                    state: "in_sync".into(),
                    role: "active".into(),
                },
                ArrayMember {
                    device: "sdb".into(),
                    slot: Some(1),
                    state: "faulty".into(),
                    role: "active".into(),
                },
            ],
            chunk_size: None,
            metadata: "1.2".into(),
            sync_completed: Some(100.0),
            sync_action: None,
            sync_speed_kib: None,
            sync_total_sectors: None,
            mismatch_count: None,
        }
    }

    #[test]
    fn diagnosis_locates_failed_member() {
        let diagnostics = analyze_array(&array());
        assert!(diagnostics
            .iter()
            .any(|item| item.code == "DEGRADED" && item.severity == Severity::Critical));
        assert!(diagnostics
            .iter()
            .flat_map(|item| &item.evidence)
            .any(|item| item.contains("sdb")));
    }

    /// 巡检报告要把阵列结论、盘健康与汇总计数算到一处，CLI 和 API 共用。
    #[tokio::test]
    async fn inspection_report_aggregates_findings_and_counts() {
        let backend = std::sync::Arc::new(crate::SimulationBackend::in_memory());
        let mut disk = crate::DiskHealth {
            name: "sda".into(),
            path: "/dev/sda".into(),
            kernel_state: Some("running".into()),
            online: true,
            ..Default::default()
        };
        crate::evaluate_disk_health(&mut disk);
        backend
            .seed(crate::SimulationState {
                arrays: vec![array()],
                health: vec![disk],
                ..Default::default()
            })
            .await;
        let service = RaidService::new(backend.clone());
        let report = service.inspect().await.expect("巡检报告应可生成");
        assert_eq!(report.backend, "simulation");
        assert_eq!(report.summary.arrays, 1);
        assert_eq!(report.summary.critical, 1);
        assert_eq!(report.summary.degraded, 1);
        assert_eq!(report.summary.stalled, 0);
        assert_eq!(report.summary.disks, 1);
        assert_eq!(report.summary.unhealthy_disks, 0);
        let item = &report.arrays[0];
        assert_eq!(item.raid_disks, 2);
        assert_eq!(item.active_members, 1);
        assert!(
            item.findings.iter().any(|code| code == "DEGRADED"),
            "报告需带结论编码：{:?}",
            item.findings
        );
        assert!(!item.recommendations.is_empty(), "报告需带修复建议");
    }

    #[tokio::test]
    async fn failed_member_is_located_and_array_name_selector_works() {
        let backend = std::sync::Arc::new(crate::SimulationBackend::in_memory());
        let service = RaidService::new(backend.clone());
        backend
            .execute(&CommandRequest::new([
                "--create",
                "/dev/md0",
                "--level",
                "raid1",
                "--raid-devices",
                "2",
                "/dev/sda",
                "/dev/sdb",
            ]))
            .await
            .unwrap();
        backend
            .execute(&CommandRequest::new([
                "--manage", "/dev/md0", "--fail", "/dev/sdb",
            ]))
            .await
            .unwrap();
        let (array, diagnostics) = service.diagnose("md0").await.unwrap();
        assert_eq!(array.path, "/dev/md0");
        assert!(diagnostics.iter().any(|item| {
            item.code == "DEGRADED"
                && item
                    .evidence
                    .iter()
                    .any(|evidence| evidence.contains("/dev/sdb"))
        }));
    }

    #[test]
    fn partition_names_match_kernel_convention() {
        assert_eq!(partition_path("sda", 2), "/dev/sda2");
        assert_eq!(partition_path("nvme0n1", 2), "/dev/nvme0n1p2");
        assert_eq!(partition_device("loop0", 1, true), "/dev/mapper/loop0p1");
    }

    #[test]
    fn partition_tool_selection_only_maps_loop_without_partition_support() {
        assert!(loop_requires_kpartx("loop0", Some("0")));
        assert!(!loop_requires_kpartx("loop0", Some("8")));
        assert!(!loop_requires_kpartx("sda", Some("0")));
    }

    #[test]
    fn sfdisk_script_is_one_mib_aligned_and_uses_linux_raid_type() {
        let first = PartitionSpec {
            disk: "/dev/sda".into(),
            label: "data-a".into(),
            size_mib: 1,
            type_code: "0xFD00".into(),
            fs_type: None,
        };
        let second = PartitionSpec {
            disk: "/dev/sda".into(),
            label: "data-b".into(),
            size_mib: 2,
            type_code: "FD00".into(),
            fs_type: None,
        };
        let script = sfdisk_script(&[&first, &second]).unwrap();
        assert!(script.contains("start=2048, size=2048, type=FD00, name=\"data-a\""));
        assert!(script.contains("start=4096, size=4096, type=FD00, name=\"data-b\""));
    }

    #[tokio::test]
    async fn migration_rejects_unsupported_raid1_to_raid5() {
        let backend = std::sync::Arc::new(crate::SimulationBackend::in_memory());
        let service = RaidService::new(backend.clone());
        backend
            .execute(&CommandRequest::new([
                "--create",
                "/dev/md0",
                "--level",
                "raid1",
                "--raid-devices",
                "2",
                "/dev/sda",
                "/dev/sdb",
            ]))
            .await
            .unwrap();
        let plan = service
            .migration_plan(
                "/dev/md0",
                "raid5",
                &["/dev/sdc".into()],
                Some("/tmp/backup"),
            )
            .await
            .unwrap();
        assert!(!plan.feasible);
        assert!(plan.commands.is_empty());
        assert!(plan.reason.contains("不支持"));
    }

    #[tokio::test]
    async fn migration_rejects_unsupported_raid0_to_raid5() {
        let backend = std::sync::Arc::new(crate::SimulationBackend::in_memory());
        let service = RaidService::new(backend.clone());
        backend
            .execute(&CommandRequest::new([
                "--create",
                "/dev/md0",
                "--level",
                "raid0",
                "--raid-devices",
                "3",
                "/dev/sda",
                "/dev/sdb",
                "/dev/sdc",
            ]))
            .await
            .unwrap();
        for target in ["raid4", "raid5"] {
            let plan = service
                .migration_plan(
                    "/dev/md0",
                    target,
                    &["/dev/sdd".into()],
                    Some("/tmp/backup"),
                )
                .await
                .unwrap();
            assert!(!plan.feasible);
            assert!(plan.commands.is_empty());
            assert!(plan.reason.contains("不支持"));
        }
    }

    #[tokio::test]
    async fn migration_plans_same_level_growth_with_added_disks() {
        let backend = std::sync::Arc::new(crate::SimulationBackend::in_memory());
        let service = RaidService::new(backend.clone());
        backend
            .execute(&CommandRequest::new([
                "--create",
                "/dev/md0",
                "--level",
                "raid5",
                "--raid-devices",
                "3",
                "/dev/sda",
                "/dev/sdb",
                "/dev/sdc",
            ]))
            .await
            .unwrap();
        let plan = service
            .migration_plan(
                "/dev/md0",
                "raid5",
                &["/dev/sdd".into()],
                Some("/tmp/backup"),
            )
            .await
            .unwrap();
        assert!(plan.feasible);
        assert_eq!(plan.commands[0][5], "4");
        assert!(plan.commands[0].contains(&"/dev/sdd".into()));
    }

    #[tokio::test]
    async fn migration_rejects_raid6_to_raid5() {
        let backend = std::sync::Arc::new(crate::SimulationBackend::in_memory());
        let service = RaidService::new(backend.clone());
        backend
            .execute(&CommandRequest::new([
                "--create",
                "/dev/md0",
                "--level",
                "raid6",
                "--raid-devices",
                "4",
                "/dev/sda",
                "/dev/sdb",
                "/dev/sdc",
                "/dev/sdd",
            ]))
            .await
            .unwrap();
        let plan = service
            .migration_plan("/dev/md0", "raid5", &[], Some("/tmp/backup"))
            .await
            .unwrap();
        assert!(!plan.feasible);
        assert!(plan.commands.is_empty());
        assert!(plan.reason.contains("不支持"));
    }

    #[test]
    fn mismatch_count_warns_only_for_redundant_levels() {
        let mut redundant = array();
        redundant.state = "active, clean".into();
        redundant.degraded = 0;
        redundant.mismatch_count = Some(8);
        let diagnostics = analyze_array(&redundant);
        let mismatch = diagnostics
            .iter()
            .find(|item| item.code == "MISMATCH_COUNT")
            .expect("raid1 非零计数应告警");
        assert_eq!(mismatch.severity, Severity::Warning);
        assert!(mismatch
            .recommendations
            .iter()
            .any(|item| item.contains("--action=repair")));

        let mut linear = array();
        linear.state = "active, clean".into();
        linear.degraded = 0;
        linear.level = "linear".into();
        linear.mismatch_count = Some(8);
        assert!(!analyze_array(&linear)
            .iter()
            .any(|item| item.code == "MISMATCH_COUNT"));

        let mut zero = array();
        zero.state = "active, clean".into();
        zero.degraded = 0;
        zero.mismatch_count = Some(0);
        assert!(!analyze_array(&zero)
            .iter()
            .any(|item| item.code == "MISMATCH_COUNT"));
    }

    #[test]
    fn sync_stall_requires_progress_frozen_beyond_threshold() {
        let now = Instant::now();
        let threshold = Duration::from_secs(900);
        // 首轮观测：只建立记录不报停滞
        let (stalled, entry) = evaluate_sync_stall(None, true, Some(40.0), now, threshold);
        assert!(stalled.is_none());
        let entry = entry.expect("首轮应建立记录");
        // 800s 后进度未动：未到阈值
        let (stalled, _) = evaluate_sync_stall(
            Some(entry.clone()),
            true,
            Some(40.0),
            now + Duration::from_secs(800),
            threshold,
        );
        assert!(stalled.is_none());
        // 1000s 后仍未动：停滞
        let (stalled, _) = evaluate_sync_stall(
            Some(entry),
            true,
            Some(40.0),
            now + Duration::from_secs(1000),
            threshold,
        );
        assert_eq!(stalled, Some(Duration::from_secs(1000)));
    }

    #[test]
    fn sync_stall_resets_on_progress_or_idle() {
        let now = Instant::now();
        let threshold = Duration::from_secs(900);
        let entry = SyncWatchdogEntry {
            percent: 40.0,
            since: now - Duration::from_secs(2000),
        };
        // 进度推进：重建记录且不报停滞
        let (stalled, entry) = evaluate_sync_stall(Some(entry), true, Some(41.0), now, threshold);
        assert!(stalled.is_none());
        let entry = entry.expect("推进后应重建记录");
        assert_eq!(entry.percent, 41.0);
        // 阵列空闲：记录清空
        let (stalled, entry) = evaluate_sync_stall(Some(entry), false, Some(100.0), now, threshold);
        assert!(stalled.is_none());
        assert!(entry.is_none(), "空闲后应清空记录");
    }

    #[test]
    fn persisted_sync_stall_spans_process_boundaries() {
        let threshold = Duration::from_secs(900);
        let base = 1_700_000_000;
        // 新进程首次观测：内存 watchdog 为空，文件记录提供历史。
        let (stalled, record) = evaluate_sync_stall_record(None, true, Some(40.0), base, threshold);
        assert!(stalled.is_none());
        let record = record.expect("首次观测应建立记录");
        // 下一次 CLI 调用（1000s 后）仍卡在同一个百分比：报停滞。
        let (stalled, _) =
            evaluate_sync_stall_record(Some(record), true, Some(40.0), base + 1000, threshold);
        assert_eq!(stalled, Some(Duration::from_secs(1000)));
        // 进度推进：重建记录。
        let (stalled, record) =
            evaluate_sync_stall_record(Some(record), true, Some(41.0), base + 1000, threshold);
        assert!(stalled.is_none());
        assert_eq!(record.map(|entry| entry.percent), Some(41.0));
        // 同步结束：记录清空。
        let (stalled, record) =
            evaluate_sync_stall_record(record, false, Some(100.0), base + 2000, threshold);
        assert!(stalled.is_none());
        assert!(record.is_none());
    }

    #[test]
    fn sync_watchdog_records_round_trip_through_file() {
        let directory =
            std::env::temp_dir().join(format!("raidman-watchdog-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("创建测试目录");
        let path = directory.join("sync-watchdog.json");
        let mut records = BTreeMap::new();
        records.insert(
            "/dev/md127".to_string(),
            SyncStallRecord {
                percent: 40.0,
                since_unix: 1_700_000_000,
            },
        );
        write_sync_records(&path, &records);
        assert_eq!(read_sync_records(&path), records);
        // 同步结束的阵列从表中移除后应能读回空集。
        records.remove("/dev/md127");
        write_sync_records(&path, &records);
        assert!(read_sync_records(&path).is_empty());
        // 文件损坏时退回空表，不能让可观测性增强变成新的错误源。
        std::fs::write(&path, b"not-json").expect("写入损坏内容");
        assert!(read_sync_records(&path).is_empty());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn sync_speed_trend_needs_samples_and_window() {
        let samples = |speeds: &[u64], step: i64| -> Vec<SyncSpeedSample> {
            speeds
                .iter()
                .enumerate()
                .map(|(index, speed)| SyncSpeedSample {
                    at_unix: 1_700_000_000 + index as i64 * step,
                    speed_kib: *speed,
                })
                .collect()
        };
        // 不足 3 个样本不下结论
        assert!(evaluate_sync_speed_trend(&samples(&[4000, 1000], 120)).is_none());
        // 有 3 个样本但跨度不足 60s：还处在刚起步的爬坡阶段，不算趋势
        assert!(evaluate_sync_speed_trend(&samples(&[4000, 2000, 1000], 20)).is_none());
        assert!(evaluate_sync_speed_trend(&[]).is_none());
    }

    #[test]
    fn sync_speed_trend_separates_deceleration_from_normal_jitter() {
        let build = |speeds: &[u64]| -> Vec<SyncSpeedSample> {
            speeds
                .iter()
                .enumerate()
                .map(|(index, speed)| SyncSpeedSample {
                    at_unix: 1_700_000_000 + index as i64 * 60,
                    speed_kib: *speed,
                })
                .collect()
        };
        // 前半均值 4000、后半 1000：减速（早期信号，比 SYNC_STALLED 的 15 分钟阈值有用得多）
        let (trend, early, late) =
            evaluate_sync_speed_trend(&build(&[4000, 4000, 1000, 1000])).expect("应能判定");
        assert_eq!(trend, SyncSpeedTrend::Decelerating);
        assert_eq!((early, late), (4000, 1000));
        // ±20% 抖动仍算平稳，不能把正常波动报成问题
        assert_eq!(
            evaluate_sync_speed_trend(&build(&[4000, 3600, 3400, 3800])).map(|(trend, _, _)| trend),
            Some(SyncSpeedTrend::Steady)
        );
        // 爬坡阶段（刚开始同步速度递增）算加速，不是告警
        assert_eq!(
            evaluate_sync_speed_trend(&build(&[1000, 1200, 4000, 5000])).map(|(trend, _, _)| trend),
            Some(SyncSpeedTrend::Accelerating)
        );
    }

    #[test]
    fn speed_samples_replace_same_second_and_stay_capped() {
        let base = 1_700_000_000;
        // 同一秒重复观测（CLI 与常驻 monitor 并发）覆盖而不是累加
        let history = append_speed_sample(Vec::new(), base, Some(4000));
        let history = append_speed_sample(history, base, Some(3000));
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].speed_kib, 3000);
        // 内核尚未报出速度时只回读历史，不写伪样本
        let history = append_speed_sample(history, base + 60, None);
        assert_eq!(history.len(), 1);
        // 旧样本在前，超出上限时淘汰最早的
        let mut history = Vec::new();
        for index in 0..(SYNC_SPEED_MAX_SAMPLES as i64 + 5) {
            history = append_speed_sample(history, base + index * 60, Some(1000));
        }
        assert_eq!(history.len(), SYNC_SPEED_MAX_SAMPLES);
        assert_eq!(history.first().expect("非空").at_unix, base + 5 * 60);
    }

    #[test]
    fn speed_history_round_trips_and_prunes() {
        let directory = std::env::temp_dir().join(format!("raidman-speed-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("创建测试目录");
        let path = directory.join("sync-speed.json");
        let samples = vec![SyncSpeedSample {
            at_unix: 1_700_000_000,
            speed_kib: 4000,
        }];
        write_speed_histories(
            &path,
            &BTreeMap::from([
                ("/dev/md0".to_string(), samples.clone()),
                ("/dev/md9".to_string(), samples.clone()),
            ]),
        );
        let syncing = BTreeSet::from(["/dev/md0".to_string()]);
        assert_eq!(prune_speed_histories_at(&path, &syncing), 1);
        let left = read_speed_histories(&path);
        assert_eq!(
            left.keys().cloned().collect::<Vec<_>>(),
            vec!["/dev/md0".to_string()]
        );
        assert_eq!(left["/dev/md0"], samples);
        // 文件损坏时退回空表，不能把可观测性增强变成新的错误源
        std::fs::write(&path, b"not-json").expect("写入损坏内容");
        assert!(read_speed_histories(&path).is_empty());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn prune_sync_records_keeps_only_still_syncing_arrays() {
        let directory =
            std::env::temp_dir().join(format!("raidman-watchdog-prune-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("创建测试目录");
        let path = directory.join("sync-watchdog.json");
        let record = SyncStallRecord {
            percent: 12.5,
            since_unix: 1_700_000_000,
        };
        write_sync_records(
            &path,
            &BTreeMap::from([
                ("/dev/md0".to_string(), record),
                ("/dev/md9".to_string(), record),
            ]),
        );
        // 阵列已下线的残留记录必须被回收，否则后续查询会永久误报停滞。
        let syncing = BTreeSet::from(["/dev/md0".to_string()]);
        assert_eq!(prune_sync_records_at(&path, &syncing), 1);
        let left = read_sync_records(&path);
        assert_eq!(
            left.keys().cloned().collect::<Vec<_>>(),
            vec!["/dev/md0".to_string()]
        );
        // 无需变更时不重写文件，避免把 mtime 变成噪声。
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok();
        assert_eq!(prune_sync_records_at(&path, &syncing), 0);
        assert_eq!(
            std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok(),
            modified
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn sync_in_progress_diagnostic_reports_action_speed_and_eta() {
        let mut array = array();
        array.sync_completed = Some(37.5);
        array.sync_action = Some("recover".into());
        array.sync_speed_kib = Some(8000);
        array.sync_total_sectors = Some(1_048_576);
        let diagnostics = analyze_array(&array);
        let diagnostic = diagnostics
            .iter()
            .find(|d| d.code == "SYNC_IN_PROGRESS")
            .expect("应有同步诊断");
        assert!(
            diagnostic.message.contains("37.5%"),
            "{}",
            diagnostic.message
        );
        assert!(diagnostic
            .evidence
            .iter()
            .any(|line| line.contains("sync_action=recover")));
        assert!(diagnostic
            .evidence
            .iter()
            .any(|line| line.contains("sync_speed_kib=8000")));
        assert!(diagnostic
            .evidence
            .iter()
            .any(|line| line.contains("eta_secs=")));
    }

    #[test]
    fn sync_in_progress_covers_unknown_progress_while_syncing() {
        // DELAYED/无进度行时也要提示同步进行中，且不带误导性百分比
        let mut array = array();
        array.sync_completed = None;
        array.sync_action = Some("resync".into());
        let diagnostics = analyze_array(&array);
        let diagnostic = diagnostics
            .iter()
            .find(|d| d.code == "SYNC_IN_PROGRESS")
            .expect("DELAYED 也应有同步诊断");
        assert!(
            diagnostic.message.contains("进度暂不可用"),
            "{}",
            diagnostic.message
        );
    }

    #[tokio::test]
    async fn migration_adds_devices_without_resume_flag() {
        let backend = std::sync::Arc::new(crate::SimulationBackend::in_memory());
        let service = RaidService::new(backend.clone());
        backend
            .execute(&CommandRequest::new([
                "--create",
                "/dev/md0",
                "--level",
                "raid5",
                "--raid-devices",
                "3",
                "/dev/sda",
                "/dev/sdb",
                "/dev/sdc",
            ]))
            .await
            .unwrap();
        let plan = service
            .migration_plan(
                "/dev/md0",
                "raid6",
                &["/dev/sdd".into()],
                Some("/tmp/backup"),
            )
            .await
            .unwrap();
        assert!(plan.feasible);
        assert_eq!(plan.commands[0][0], "--grow");
        assert_eq!(plan.commands[0][1], "/dev/md0");
        assert!(!plan.commands[0].contains(&"--array".into()));
        assert!(plan.commands[0].contains(&"--add".into()));
        assert!(!plan.commands[0].contains(&"--continue".into()));
        service.execute_migration(&plan).await.unwrap();
        let array = service.find_array("/dev/md0").await.unwrap();
        assert_eq!(array.level, "raid6");
        assert_eq!(array.active_members(), 4);
    }
}
