use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiskInfo {
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub dev_id: Option<String>,
    #[serde(default)]
    pub serial: Option<String>,
    #[serde(default)]
    pub wwn: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    /// /dev/disk/by-path 形式的控制器路径标识；在缺少 by-id 的机器上
    /// （virtio、精简 udev 环境）是唯一能跨设备名变化保持稳定的身份来源。
    #[serde(default)]
    pub by_path: Option<String>,
    /// sysfs 顶层 vendor；PCI 裸厂商号（如 0x1af4）会翻成可读名，SCSI/SATA 保持文本原样。
    #[serde(default)]
    pub vendor: Option<String>,
    /// queue/rotational：true 机械盘、false 固态、None 表示内核未提供。
    #[serde(default)]
    pub rotational: Option<bool>,
    /// removable：USB/U 盘一类可移动介质，适合在选盘时提示用户慎用。
    #[serde(default)]
    pub removable: bool,
    /// 该盘自身或其任一分区已被 /proc/mounts 引用；已挂载的盘不能拿来做 RAID 成员。
    #[serde(default)]
    pub mounted: bool,
    /// 整盘已作为哪个阵列的成员（如 md0）；分区成员记在 PartitionInfo::member_of 上。
    #[serde(default)]
    pub member_of: Option<String>,
    #[serde(default)]
    pub slot: Option<String>,
    #[serde(default)]
    pub partitions: Vec<PartitionInfo>,
    #[serde(default)]
    pub healthy: bool,
}

impl DiskInfo {
    pub fn stable_key(&self) -> String {
        self.wwn
            .clone()
            .or_else(|| self.serial.clone())
            .or_else(|| self.uuid.clone())
            .or_else(|| self.by_path.clone())
            .or_else(|| self.dev_id.clone())
            .unwrap_or_else(|| format!("unknown:{}", self.name))
    }

    /// 介质类型，供 Web/CLI 展示；内核未暴露 rotational 时返回 unknown。
    pub fn media(&self) -> &'static str {
        match self.rotational {
            Some(true) => "hdd",
            Some(false) => "ssd",
            None => "unknown",
        }
    }

    /// loop 设备是镜像文件，不是物理盘，没有 SMART 语义。
    pub fn is_virtual(&self) -> bool {
        self.transport.as_deref() == Some("loop") || self.name.starts_with("loop")
    }
}

/// 单盘健康快照：内核可见信号（device/state、md bad-blocks）一定给出，
/// SMART 指标取决于系统里是否有 smartmontools 以及盘本身是否支持。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskHealth {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub transport: Option<String>,
    /// /sys/block/<dev>/device/state，如 running/offline/linked；虚拟盘常缺失。
    #[serde(default)]
    pub kernel_state: Option<String>,
    /// 内核层是否认为盘在线（state==running 或内核无 state 时跟随 DiskInfo::healthy）。
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub member_of: Option<String>,
    /// 实际使用的 SMART 采集器绝对路径；None 表示系统未安装 smartmontools。
    #[serde(default)]
    pub collector: Option<String>,
    /// 该盘是否尝试过 SMART 采集（loop 等虚拟盘为 false）。
    #[serde(default)]
    pub smart_attempted: bool,
    /// smartctl 返回的 smart_status.state：PASSED/FAILED/NOT-SUPPORTED…
    #[serde(default)]
    pub smart_state: Option<String>,
    #[serde(default)]
    pub smart_passed: Option<bool>,
    #[serde(default)]
    pub temperature_celsius: Option<i32>,
    #[serde(default)]
    pub power_on_hours: Option<u64>,
    /// ATA id 5 Reallocated_Sector_Ct。
    #[serde(default)]
    pub reallocated_sectors: Option<u64>,
    /// ATA id 197 Current_Pending_Sector（或 NVMe 的退化等价项）。
    #[serde(default)]
    pub pending_sectors: Option<u64>,
    /// ATA id 198 Offline_Uncorrectable / NVMe media_errors。
    #[serde(default)]
    pub uncorrectable_sectors: Option<u64>,
    /// 已消耗的寿命百分比：NVMe percentage_used 或 SSD 寿命属性换算。
    #[serde(default)]
    pub wear_used_percent: Option<u8>,
    /// 阵列成员目录 bad-blocks 累加的内核已知坏块数。
    #[serde(default)]
    pub bad_blocks: u64,
    /// 综合结论；Info 表示没有需要处理的问题（不代表做过 SMART）。
    #[serde(default = "default_severity")]
    pub status: Severity,
    #[serde(default)]
    pub issues: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub collected_at: Option<DateTime<Utc>>,
}

fn default_severity() -> Severity {
    Severity::Info
}

impl DiskHealth {
    /// 采集器不可用时给 UI 一句话解释，避免把“没装工具”显示成“盘是好的”。
    pub fn smart_label(&self) -> &'static str {
        if self.smart_passed == Some(true) {
            return "passed";
        }
        if self.smart_passed == Some(false) {
            return "failed";
        }
        match self.smart_state.as_deref() {
            Some("NOT-SUPPORTED") | Some("UNKNOWN") => "unsupported",
            _ if self.collector.is_none() => "no-collector",
            _ if !self.smart_attempted => "skipped",
            _ => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PartitionInfo {
    pub number: u32,
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub part_type: Option<String>,
    #[serde(default)]
    pub member_of: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArrayMember {
    pub device: String,
    #[serde(default)]
    pub slot: Option<u32>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RaidArray {
    pub name: String,
    pub path: String,
    pub uuid: String,
    pub level: String,
    pub state: String,
    #[serde(default)]
    pub degraded: u32,
    /// /sys/block/<md>/md/raid_disks：设计成员数（含已缺失的盘），
    /// 与 degraded 一起才能算出“几个槽位还缺”；sysfs 不可读时为 None。
    #[serde(default)]
    pub raid_disks: Option<u32>,
    #[serde(default)]
    pub members: Vec<ArrayMember>,
    #[serde(default)]
    pub chunk_size: Option<u64>,
    #[serde(default)]
    pub metadata: String,
    /// 同步进度百分比（0..=100），与 /proc/mdstat 的百分比同语义；
    /// 无同步动作或 sysfs 不可读时为 None/100.0。
    #[serde(default)]
    pub sync_completed: Option<f64>,
    /// /sys/block/<md>/md/sync_action：idle|repair|resync|check|recover|reshape|frozen
    #[serde(default)]
    pub sync_action: Option<String>,
    /// /sys/block/<md>/md/sync_speed，单位 KiB/s
    #[serde(default)]
    pub sync_speed_kib: Option<u64>,
    /// sync_completed 分母（阵列需同步的总扇区数），用于 ETA 换算
    #[serde(default)]
    pub sync_total_sectors: Option<u64>,
    /// /sys/block/<md>/md/mismatch_cnt，仅冗余级别有意义
    #[serde(default)]
    pub mismatch_count: Option<u64>,
}

impl RaidArray {
    pub fn active_members(&self) -> usize {
        self.members
            .iter()
            .filter(|member| {
                member.role != "spare" && member.state != "faulty" && member.state != "removed"
            })
            .count()
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded > 0 || self.state.to_ascii_lowercase().contains("degraded")
    }

    pub fn is_active(&self) -> bool {
        let state = self.state.to_ascii_lowercase();
        !state.is_empty()
            && !state
                .split(',')
                .any(|part| matches!(part.trim(), "inactive" | "unknown"))
    }

    /// 是否处于会改变数据布局的同步动作（含 check/repair 的一致性扫描）。
    pub fn is_syncing(&self) -> bool {
        matches!(
            self.sync_action.as_deref(),
            Some("recover") | Some("resync") | Some("reshape") | Some("check") | Some("repair")
        )
    }

    /// 用内核报告的 sync_speed 估算剩余秒数；缺少速度、总容量或已按时完成时返回 None。
    pub fn sync_eta_secs(&self) -> Option<u64> {
        let percent = self.sync_completed?;
        let speed = self.sync_speed_kib.filter(|speed| *speed > 0)?;
        let total_sectors = self.sync_total_sectors?;
        if !((0.0..100.0).contains(&percent)) || total_sectors == 0 {
            return None;
        }
        // sync_completed 是百分比，按总扇区换算出剩余待同步的 KiB
        let remaining_sectors = total_sectors as f64 * (100.0 - percent) / 100.0;
        let remaining_kib = remaining_sectors * 512.0 / 1024.0;
        Some((remaining_kib / speed as f64).max(0.0) as u64)
    }
}

/// 批量巡检中的单个阵列结论：只保留监控/报表需要的判定字段。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InspectionArray {
    pub path: String,
    pub name: String,
    pub level: String,
    pub state: String,
    pub uuid: String,
    pub raid_disks: usize,
    pub active_members: usize,
    pub degraded: u32,
    pub sync_action: Option<String>,
    pub sync_completed: Option<f64>,
    pub sync_eta_secs: Option<u64>,
    pub mismatch_count: Option<u64>,
    pub severity: Severity,
    /// 命中的诊断码（DEGRADED/SYNC_STALLED/MISMATCH_COUNT …）。
    pub findings: Vec<String>,
    pub recommendations: Vec<String>,
}

/// 巡检汇总计数，便于脚本直接取用而不遍历明细。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectionSummary {
    pub arrays: usize,
    pub healthy: usize,
    pub degraded: usize,
    pub syncing: usize,
    pub stalled: usize,
    pub critical: usize,
    pub warnings: usize,
    pub disks: usize,
    pub unhealthy_disks: usize,
}

/// 一次采集完成的全量巡检报告：阵列诊断 + 硬盘健康 + 汇总。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InspectionReport {
    pub generated_at: String,
    pub backend: String,
    pub summary: InspectionSummary,
    pub arrays: Vec<InspectionArray>,
    pub disks: Vec<DiskHealth>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Diagnostic {
    pub array: String,
    pub severity: Severity,
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub recommendations: Vec<String>,
}

/// 严重优先，同级别下盘体硬件问题优先于阵列逻辑问题：换盘不做，
/// 重建/恢复类建议只是循环失败。
pub fn diagnostic_priority(diagnostic: &Diagnostic) -> (std::cmp::Reverse<Severity>, u8) {
    let disk = diagnostic.code.starts_with("DISK_");
    (std::cmp::Reverse(diagnostic.severity), u8::from(!disk))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlotBinding {
    pub identity: String,
    pub serial: Option<String>,
    pub wwn: Option<String>,
    pub slot: String,
    pub last_path: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MappingStatus {
    Unchanged,
    PathChanged,
    SlotChanged,
    New,
    Missing,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlotMapping {
    pub identity: String,
    pub slot: String,
    pub previous_path: Option<String>,
    pub current_path: Option<String>,
    pub status: MappingStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotRegistry {
    #[serde(default = "default_registry_version")]
    pub version: u32,
    #[serde(default)]
    pub bindings: BTreeMap<String, SlotBinding>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

fn default_registry_version() -> u32 {
    1
}

impl Default for SlotRegistry {
    fn default() -> Self {
        Self {
            version: 1,
            bindings: BTreeMap::new(),
            updated_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionSpec {
    pub disk: String,
    pub label: String,
    pub size_mib: u64,
    #[serde(default = "default_partition_type")]
    pub type_code: String,
    #[serde(default)]
    pub fs_type: Option<String>,
}

fn default_partition_type() -> String {
    "0xFD00".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlannedPartition {
    pub disk: String,
    pub number: u32,
    pub device: String,
    pub label: String,
    pub start_mib: u64,
    pub size_mib: u64,
    pub type_code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionPlan {
    pub partitions: Vec<PlannedPartition>,
    pub commands: Vec<Vec<String>>,
    pub destructive: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryPlan {
    pub array: String,
    pub feasible: bool,
    pub reason: String,
    pub commands: Vec<Vec<String>>,
    pub verification: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationPlan {
    pub array: String,
    pub from_level: String,
    pub to_level: String,
    pub feasible: bool,
    pub reason: String,
    pub commands: Vec<Vec<String>>,
    pub backup_required: bool,
    pub rollback: Vec<Vec<String>>,
    pub warnings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn array_with_state(state: &str) -> RaidArray {
        RaidArray {
            name: "md0".into(),
            path: "/dev/md0".into(),
            uuid: String::new(),
            level: "raid1".into(),
            state: state.into(),
            metadata: "1.2".into(),
            ..Default::default()
        }
    }

    #[test]
    fn recognizes_active_and_inactive_kernel_states() {
        for state in [
            "active",
            "active, degraded",
            "write-pending, degraded",
            "read-only",
            "clean",
        ] {
            assert!(array_with_state(state).is_active(), "{state}");
        }
        for state in ["inactive", "inactive, degraded", "unknown", ""] {
            assert!(!array_with_state(state).is_active(), "{state}");
        }
    }
}
