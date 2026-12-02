//! 硬盘健康采集：内核 sysfs 信号 + md 坏块 + 可选 smartmontools SMART。
//!
//! RAIDman 不内建 SMART 协议栈（那需要 SG_IO/NVMe ioctl 与厂商属性表），而是
//! 在系统装有 smartctl 时委托它读取 JSON；没装时只给出内核层结论，并把
//! "无法采集" 显式区分于 "采集通过"，避免把缺依赖显示成健康。

use crate::discovery::{parent_disk_name, read_trim};
use crate::model::{DiskHealth, DiskInfo, Severity};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// 单盘 SMART 采集上限；控制器挂死时 smartctl 会一直不返回。
const SMART_TIMEOUT: Duration = Duration::from_secs(8);

/// 采集器只从系统固定路径取，且文件名必须是 smartctl：本项目的兼容入口
/// （raidman / raidman-mdadm）会回调自身逻辑，绝不能作为委托目标。
const SMARTCTL_CANDIDATES: &[&str] = &[
    "/usr/sbin/smartctl",
    "/usr/bin/smartctl",
    "/sbin/smartctl",
    "/bin/smartctl",
];

/// smartctl JSON 里我们关心的字段；缺字段保持 None，不猜测。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SmartFacts {
    state: Option<String>,
    passed: Option<bool>,
    temperature_celsius: Option<i32>,
    power_on_hours: Option<u64>,
    reallocated_sectors: Option<u64>,
    pending_sectors: Option<u64>,
    uncorrectable_sectors: Option<u64>,
    wear_used_percent: Option<u8>,
    note: Option<String>,
}

/// 判断候选路径能不能当采集器：必须是普通可执行文件、文件名为
/// smartctl，且不是当前进程（否则委托会回到自己的兼容入口）。
fn acceptable_smartctl(path: &Path, current: Option<&Path>) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    if path.file_name().and_then(|name| name.to_str()) != Some("smartctl") {
        return false;
    }
    current
        != Some(
            path.canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .as_path(),
        )
}

/// 返回可执行的 smartctl 路径。RAIDMAN_SMARTCTL 用于容器/Nix 等非标准安装位置；
/// 不论来源都要求文件名是 smartctl 且不是当前进程自身，否则委托会变成
/// 回调自己的兼容入口（自我递归 fork）。
pub fn find_smartctl() -> Option<PathBuf> {
    let current = std::env::current_exe()
        .ok()
        .map(|path| path.canonicalize().unwrap_or(path));
    let mut paths: Vec<PathBuf> = Vec::with_capacity(SMARTCTL_CANDIDATES.len() + 1);
    if let Some(configured) = std::env::var_os("RAIDMAN_SMARTCTL").map(PathBuf::from) {
        paths.push(configured);
    }
    paths.extend(SMARTCTL_CANDIDATES.iter().map(PathBuf::from));
    paths
        .into_iter()
        .find(|path| acceptable_smartctl(path, current.as_deref()))
}

/// /sys/block/md*/md/dev-*/bad-blocks 累加到成员所属整盘。
/// 目录名按 `dev-` 前缀解析（分区盘会把坏块上卷到父盘）。
fn read_md_bad_blocks() -> HashMap<String, u64> {
    let mut counts: HashMap<String, u64> = HashMap::new();
    let Ok(entries) = fs::read_dir("/sys/block") else {
        return counts;
    };
    for entry in entries.flatten() {
        let md_dir = entry.path().join("md");
        let Ok(devices) = fs::read_dir(&md_dir) else {
            continue;
        };
        for device in devices.flatten() {
            let Some(name) = device.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(member) = name.strip_prefix("dev-") else {
                continue;
            };
            let Ok(text) = fs::read_to_string(device.path().join("bad-blocks")) else {
                continue;
            };
            let total: u64 = text
                .lines()
                .filter_map(|line| {
                    line.split_whitespace()
                        .nth(1)
                        .and_then(|tail| tail.parse::<u64>().ok())
                })
                .sum();
            if total == 0 {
                continue;
            }
            let disk = parent_disk_name(member).unwrap_or(member).to_string();
            *counts.entry(disk).or_insert(0) += total;
        }
    }
    counts
}

fn raw_number(entry: &serde_json::Value) -> Option<u64> {
    if let Some(value) = entry
        .get("raw")
        .and_then(|raw| raw.get("value"))
        .and_then(|v| v.as_u64())
    {
        return Some(value);
    }
    entry.get("raw_value").and_then(|raw| match raw {
        serde_json::Value::Number(number) => number.as_u64(),
        text => text
            .as_str()
            .and_then(|value| value.replace(',', "").parse::<u64>().ok()),
    })
}

fn attribute<'a>(
    table: &'a [serde_json::Value],
    id: u64,
    name: &str,
) -> Option<&'a serde_json::Value> {
    table.iter().find(|entry| {
        entry.get("id").and_then(|value| value.as_u64()) == Some(id)
            || entry.get("name").and_then(|value| value.as_str()) == Some(name)
    })
}

fn push_u8(value: f64) -> Option<u8> {
    Some(value.clamp(0.0, 255.0) as u8)
}

/// smartctl 把失败原因放在 `smartctl.messages[]`（7.x 的对象数组）或顶层
/// message/error；这段文本就是"为什么没采到 SMART"的唯一线索，必须留下。
fn smartctl_messages(value: &serde_json::Value) -> Option<String> {
    let mut collected: Vec<String> = Vec::new();
    let containers = [
        value.get("smartctl").and_then(|item| item.get("messages")),
        value.get("messages"),
    ];
    for container in containers.into_iter().flatten() {
        if let Some(items) = container.as_array() {
            for item in items {
                match item.as_str().map(str::to_string).or_else(|| {
                    item.get("string")
                        .and_then(|text| text.as_str())
                        .map(str::to_string)
                }) {
                    Some(text) => collected.push(text),
                    None => {}
                }
            }
        }
    }
    for key in ["message", "error"] {
        if let Some(text) = value.get(key).and_then(|item| item.as_str()) {
            collected.push(text.to_string());
        }
    }
    (!collected.is_empty()).then(|| collected.join("; "))
}

/// 把 SATA/SAS/NVMe 的 smartctl JSON 归一到 SmartFacts。
pub(crate) fn parse_smart_json(value: &serde_json::Value) -> SmartFacts {
    let mut facts = SmartFacts::default();
    let status = value.get("smart_status");
    facts.state = status
        .and_then(|item| item.get("state"))
        .and_then(|item| item.as_str())
        .map(str::to_string);
    facts.passed = status
        .and_then(|item| item.get("passed"))
        .and_then(|item| item.as_bool());
    if facts.passed.is_none() {
        // 老版 smartctl 只有 status:"OK"。
        facts.passed = status
            .and_then(|item| item.get("status"))
            .and_then(|item| item.as_str())
            .map(|state| state.eq_ignore_ascii_case("ok"));
    }
    let temperature = value.get("temperature");
    facts.temperature_celsius = temperature
        .and_then(|item| item.get("celsius"))
        .and_then(|item| item.as_i64())
        .or_else(|| {
            temperature
                .and_then(|item| item.get("current"))
                .and_then(|item| item.as_i64())
        })
        .map(|value| value as i32);
    facts.power_on_hours = value
        .get("power_on_time")
        .and_then(|item| item.get("hours"))
        .and_then(|item| item.as_u64());

    if let Some(log) = value.get("nvme_smart_health_information_log") {
        facts.wear_used_percent = log
            .get("percentage_used")
            .and_then(|item| item.as_f64())
            .and_then(push_u8);
        facts.uncorrectable_sectors = log.get("media_errors").and_then(|item| item.as_u64());
        facts.pending_sectors = log
            .get("num_error_log_entries")
            .and_then(|item| item.as_u64())
            .or(facts.uncorrectable_sectors);
        if facts.power_on_hours.is_none() {
            facts.power_on_hours = log.get("power_on_hours").and_then(|item| item.as_u64());
        }
        if facts.temperature_celsius.is_none() {
            facts.temperature_celsius = log
                .get("temperature")
                .and_then(|item| item.as_i64())
                .map(|value| value as i32);
        }
    }

    let empty = Vec::new();
    let table = value
        .get("ata_smart_attributes")
        .and_then(|item| item.get("table"))
        .and_then(|item| item.as_array())
        .unwrap_or(&empty);
    facts.reallocated_sectors = attribute(table, 5, "Reallocated_Sector_Ct").and_then(raw_number);
    facts.pending_sectors = attribute(table, 197, "Current_Pending_Sector")
        .and_then(raw_number)
        .or(facts.pending_sectors);
    facts.uncorrectable_sectors = attribute(table, 198, "Offline_Uncorrectable")
        .and_then(raw_number)
        .or(facts.uncorrectable_sectors);
    if facts.wear_used_percent.is_none() {
        // SSD_Life_Left / Percent_Lifetime_Used 语义不同：前者是剩余，后者已用。
        if let Some(entry) = attribute(table, 202, "Percent_Lifetime_Used")
            .or_else(|| attribute(table, 231, "SSD_Life_Left"))
        {
            if let Some(raw) = raw_number(entry) {
                facts.wear_used_percent = Some(
                    if entry
                        .get("name")
                        .and_then(|name| name.as_str())
                        .is_some_and(|name| name == "SSD_Life_Left")
                    {
                        (100i64 - raw.min(100) as i64).clamp(0, 100) as u8
                    } else {
                        raw.min(255) as u8
                    },
                );
            }
        }
    }

    if facts.state.is_none() && facts.passed.is_none() {
        facts.note = smartctl_messages(value);
    }
    facts
}

/// 采集单个盘；返回 (facts, 失败原因)。JSON 解析失败时保留原始告警文本。
async fn query_smartctl(program: &Path, device: &str) -> (SmartFacts, Option<String>) {
    let child = tokio::process::Command::new(program)
        .arg("-x")
        .arg("-j")
        .arg(device)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(SMART_TIMEOUT, child).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return (
                SmartFacts::default(),
                Some(format!("无法执行 {}：{error}", program.display())),
            )
        }
        Err(_) => {
            return (
                SmartFacts::default(),
                Some(format!("SMART 采集超时（>{}s）", SMART_TIMEOUT.as_secs())),
            )
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let parsed = serde_json::from_str::<serde_json::Value>(&stdout).ok();
    if let Some(value) = parsed {
        let mut facts = parse_smart_json(&value);
        if facts.state.is_none() && facts.passed.is_none() && facts.note.is_none() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            facts.note = Some(if stderr.is_empty() {
                "smartctl 未返回 SMART 状态".to_string()
            } else {
                stderr.lines().next().unwrap_or_default().to_string()
            });
        }
        return (facts, None);
    }
    let detail = String::from_utf8_lossy(&output.stderr)
        .trim()
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    (
        SmartFacts::default(),
        Some(if detail.is_empty() {
            format!(
                "smartctl 输出不是 JSON（退出码 {}）",
                output.status.code().unwrap_or(-1)
            )
        } else {
            detail
        }),
    )
}

/// 依据阈值把采集到的原始指标折算成结论与待办说明。
pub fn evaluate_disk_health(health: &mut DiskHealth) {
    let mut status = Severity::Info;
    let mut issues = Vec::new();
    let mut evidence = Vec::new();
    // 采集阶段已写入的 smartctl 失败原因要带过来：evidence 会被下面的列表整体替换，
    // 丢掉它就没人知道“为什么没有 SMART 结论”。
    let carried: Vec<String> = health
        .evidence
        .iter()
        .filter(|item| item.starts_with("smart_note="))
        .cloned()
        .collect();

    if let Some(state) = &health.kernel_state {
        evidence.push(format!("kernel_state={state}"));
        if state != "running" {
            status = status.max(Severity::Critical);
            issues.push(format!("内核设备状态为 {state}，该盘可能已掉线或不可用。"));
        }
    } else if !health.online {
        status = status.max(Severity::Critical);
        issues.push("内核未把该盘标记为可用（device/state 缺失且 healthy=false）。".to_string());
    }

    if let Some(state) = &health.smart_state {
        evidence.push(format!("smart_status={state}"));
    }
    if health.smart_passed == Some(false) {
        status = status.max(Severity::Critical);
        issues.push("SMART 自检未通过，盘已进入厂商故障判定，应尽快备份并更换。".to_string());
    }
    if let Some(value) = health.pending_sectors.filter(|value| *value > 0) {
        status = status.max(Severity::Critical);
        issues.push(format!(
            "存在 {value} 个待映射扇区（Current_Pending_Sector），读写已出现介质错误。"
        ));
    }
    if let Some(value) = health.uncorrectable_sectors.filter(|value| *value > 0) {
        status = status.max(Severity::Critical);
        issues.push(format!(
            "{value} 个扇区无法修复（Offline_Uncorrectable/media errors），数据完整性风险。"
        ));
    }
    if let Some(value) = health.reallocated_sectors.filter(|value| *value > 0) {
        status = status.max(Severity::Warning);
        issues.push(format!("已重映射扇区 {value} 个，介质开始出现退化。"));
    }
    if let Some(value) = health.wear_used_percent {
        evidence.push(format!("wear_used_percent={value}"));
        if value >= 95 {
            status = status.max(Severity::Critical);
            issues.push(format!("闪存寿命已消耗 {value}%，接近设计寿命上限。"));
        } else if value >= 80 {
            status = status.max(Severity::Warning);
            issues.push(format!("闪存寿命已消耗 {value}%，建议准备替换盘。"));
        }
    }
    if let Some(value) = health.temperature_celsius {
        evidence.push(format!("temperature_celsius={value}"));
        if value >= 70 {
            status = status.max(Severity::Critical);
            issues.push(format!("盘温 {value}°C，超出长期工作温度区间。"));
        } else if value >= 60 {
            status = status.max(Severity::Warning);
            issues.push(format!("盘温 {value}°C，需要检查风道与环境散热。"));
        }
    }
    if health.bad_blocks > 0 {
        status = status.max(Severity::Warning);
        issues.push(format!(
            "内核 md 已记录 {} 个坏块，阵列会用替代扇区绕开它们。",
            health.bad_blocks
        ));
    }

    match (health.smart_attempted, health.collector.as_deref()) {
        (true, Some(collector)) => evidence.push(format!("collector={collector}")),
        // 只有手动构造或将来跳过特定盘时才会走到这里（有采集器却没采）。
        (false, Some(_)) => evidence.push("smart=skipped（虚拟盘不做 SMART）".to_string()),
        (_, None) => {
            evidence.push("collector=none（未安装 smartmontools，仅内核信号）".to_string())
        }
    }
    if let Some(power_on_hours) = health.power_on_hours {
        evidence.push(format!("power_on_hours={power_on_hours}"));
    }
    if let Some(reallocated) = health.reallocated_sectors {
        evidence.push(format!("reallocated_sectors={reallocated}"));
    }
    if let Some(pending) = health.pending_sectors {
        evidence.push(format!("pending_sectors={pending}"));
    }
    evidence.extend(carried);

    health.status = status;
    health.issues = issues;
    health.evidence = evidence;
}

/// 汇总所有非虚拟盘的健康状态；smartctl 缺失时仍返回内核层结论。
pub async fn collect_disk_health(disks: &[DiskInfo]) -> Vec<DiskHealth> {
    let collector = find_smartctl();
    let bad_blocks = tokio::task::spawn_blocking(read_md_bad_blocks)
        .await
        .unwrap_or_default();
    let mut results = Vec::new();
    for disk in disks {
        if disk.is_virtual() {
            continue;
        }
        let kernel_state = read_trim(format!("/sys/block/{}/device/state", disk.name));
        let mut health = DiskHealth {
            name: disk.name.clone(),
            path: disk.path.clone(),
            transport: disk.transport.clone(),
            online: disk.healthy,
            member_of: disk.member_of.clone(),
            bad_blocks: bad_blocks.get(&disk.name).copied().unwrap_or(0),
            collector: collector.as_ref().map(|path| path.display().to_string()),
            smart_attempted: collector.is_some(),
            collected_at: Some(chrono::Utc::now()),
            // 其余字段默认 None/false，由内核与 SMART 采集填充。
            kernel_state,
            smart_state: None,
            smart_passed: None,
            temperature_celsius: None,
            power_on_hours: None,
            reallocated_sectors: None,
            pending_sectors: None,
            uncorrectable_sectors: None,
            wear_used_percent: None,
            status: Severity::Info,
            issues: Vec::new(),
            evidence: Vec::new(),
        };
        // state 文件缺失的盘（部分 virtio/多路径）以 DiskInfo::healthy 为准。
        if let Some(state) = health.kernel_state.clone() {
            health.online = state == "running";
        }
        if let Some(program) = &collector {
            let (facts, failure) = query_smartctl(program, &disk.path).await;
            health.smart_state = facts.state;
            health.smart_passed = facts.passed;
            health.temperature_celsius = facts.temperature_celsius;
            health.power_on_hours = facts.power_on_hours;
            health.reallocated_sectors = facts.reallocated_sectors;
            health.pending_sectors = facts.pending_sectors;
            health.uncorrectable_sectors = facts.uncorrectable_sectors;
            health.wear_used_percent = facts.wear_used_percent;
            if let Some(note) = failure.or(facts.note) {
                health.evidence.push(format!("smart_note={note}"));
            }
        }
        evaluate_disk_health(&mut health);
        results.push(health);
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base(name: &str) -> DiskHealth {
        DiskHealth {
            name: name.into(),
            path: format!("/dev/{name}"),
            transport: Some("sata".into()),
            kernel_state: Some("running".into()),
            online: true,
            member_of: None,
            collector: Some("/usr/sbin/smartctl".into()),
            smart_attempted: true,
            smart_state: Some("PASSED".into()),
            smart_passed: Some(true),
            temperature_celsius: None,
            power_on_hours: Some(1000),
            reallocated_sectors: Some(0),
            pending_sectors: Some(0),
            uncorrectable_sectors: Some(0),
            wear_used_percent: None,
            bad_blocks: 0,
            status: Severity::Info,
            issues: Vec::new(),
            evidence: Vec::new(),
            collected_at: None,
        }
    }

    #[test]
    fn collector_must_be_executable_named_smartctl() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let named = directory.path().join("smartctl");
        fs::write(&named, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&named, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(acceptable_smartctl(&named, None));

        // 名字不对（例如指回 mdadm 兼容入口）一律拒绝。
        let renamed = directory.path().join("raidman-mdadm");
        fs::write(&renamed, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&renamed, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!acceptable_smartctl(&renamed, None));

        // 不可执行、不存在、指向自身都要拒绝。
        let plain = directory.path().join("sub");
        fs::create_dir(&plain).unwrap();
        let unexecutable = plain.join("smartctl");
        fs::write(&unexecutable, "x").unwrap();
        fs::set_permissions(&unexecutable, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!acceptable_smartctl(&unexecutable, None));
        assert!(!acceptable_smartctl(
            &directory.path().join("missing"),
            None
        ));
        let canonical = named.canonicalize().unwrap();
        assert!(!acceptable_smartctl(&named, Some(&canonical)));
    }

    #[test]
    fn parses_sata_attribute_table() {
        let value = json!({
            "smart_status": {"passed": true, "state": "PASSED"},
            "temperature": {"current": 41},
            "power_on_time": {"hours": 18342},
            "ata_smart_attributes": {"table": [
                {"id": 5, "name": "Reallocated_Sector_Ct", "raw": {"value": 7}},
                {"id": 197, "name": "Current_Pending_Sector", "raw_value": "3"},
                {"id": 198, "name": "Offline_Uncorrectable", "raw_value": "0"},
                {"id": 231, "name": "SSD_Life_Left", "raw": {"value": 88}}
            ]}
        });
        let facts = parse_smart_json(&value);
        assert_eq!(facts.state.as_deref(), Some("PASSED"));
        assert_eq!(facts.passed, Some(true));
        assert_eq!(facts.temperature_celsius, Some(41));
        assert_eq!(facts.power_on_hours, Some(18342));
        assert_eq!(facts.reallocated_sectors, Some(7));
        assert_eq!(facts.pending_sectors, Some(3));
        assert_eq!(facts.uncorrectable_sectors, Some(0));
        assert_eq!(facts.wear_used_percent, Some(12));
    }

    #[test]
    fn parses_nvme_log_and_unsupported_status() {
        let nvme = parse_smart_json(&json!({
            "smart_status": {"state": "PASSED"},
            "nvme_smart_health_information_log": {
                "percentage_used": 27, "media_errors": 0, "power_on_hours": 512, "temperature": 44
            }
        }));
        assert_eq!(nvme.passed, None);
        assert_eq!(nvme.wear_used_percent, Some(27));
        assert_eq!(nvme.power_on_hours, Some(512));
        assert_eq!(nvme.temperature_celsius, Some(44));
        assert_eq!(nvme.uncorrectable_sectors, Some(0));

        let unsupported = parse_smart_json(&json!({"message": "Unable to detect device type"}));
        assert_eq!(unsupported.passed, None);
        assert_eq!(
            unsupported.note.as_deref(),
            Some("Unable to detect device type")
        );

        // smartctl 7.4 把错误装在 smartctl.messages[] 对象数组里，也必须采到。
        let nested = parse_smart_json(&json!({
            "smartctl": {"version": [7,4], "messages": [
                {"string": "/dev/vda: Unable to detect device type", "severity": "error"}
            ], "exit_status": 1}
        }));
        assert_eq!(
            nested.note.as_deref(),
            Some("/dev/vda: Unable to detect device type")
        );
    }

    #[test]
    fn smart_note_survives_evaluation() {
        // 采集器可用但盘不支持：evidence 整体重建时不能丢掉失败原因，
        // 否则 UI 只能显示“SMART 未返回结论”。
        let mut health = base("vda");
        health.smart_state = None;
        health.smart_passed = None;
        health
            .evidence
            .push("smart_note=/dev/vda: Unable to detect device type".into());
        evaluate_disk_health(&mut health);
        assert_eq!(health.status, Severity::Info);
        assert_eq!(health.smart_label(), "unknown");
        assert!(health
            .evidence
            .iter()
            .any(|item| item == "smart_note=/dev/vda: Unable to detect device type"));
    }

    #[test]
    fn smart_failure_and_pending_sectors_are_critical() {
        let mut health = base("sda");
        health.smart_passed = Some(false);
        evaluate_disk_health(&mut health);
        assert_eq!(health.status, Severity::Critical);
        assert!(health.issues.iter().any(|issue| issue.contains("SMART")));

        let mut health = base("sdb");
        health.pending_sectors = Some(4);
        evaluate_disk_health(&mut health);
        assert_eq!(health.status, Severity::Critical);

        let mut health = base("sdc");
        health.reallocated_sectors = Some(2);
        evaluate_disk_health(&mut health);
        assert_eq!(health.status, Severity::Warning);
    }

    #[test]
    fn degraded_array_and_failing_disk_order_disk_first() {
        use crate::model::{ArrayMember, Diagnostic, RaidArray};
        let array = RaidArray {
            name: "md0".into(),
            path: "/dev/md0".into(),
            level: "raid5".into(),
            state: "degraded".into(),
            degraded: 1,
            members: vec![
                ArrayMember {
                    device: "/dev/sda".into(),
                    slot: Some(0),
                    state: "in_sync".into(),
                    role: "online".into(),
                },
                ArrayMember {
                    device: "/dev/sdb".into(),
                    slot: Some(1),
                    state: "faulty".into(),
                    role: "failed".into(),
                },
            ],
            ..Default::default()
        };
        let mut health = base("sdb");
        health.smart_passed = Some(false);
        health.smart_state = Some("FAILED".into());
        evaluate_disk_health(&mut health);

        let mut items = crate::analyze_array(&array);
        assert!(
            items.iter().any(
                |item| item.code.starts_with("DEGRADED") || item.severity == Severity::Critical
            ),
            "降级+故障成员应产生阵列诊断：{:?}",
            items
                .iter()
                .map(|item| item.code.clone())
                .collect::<Vec<_>>()
        );
        items.push(Diagnostic {
            array: health.path.clone(),
            severity: health.status,
            code: "DISK_SMART_FAILED".into(),
            message: health.issues.join(" "),
            evidence: health.evidence.clone(),
            recommendations: Vec::new(),
        });
        items.sort_by_key(crate::diagnostic_priority);
        assert_eq!(items[0].code, "DISK_SMART_FAILED");
        assert!(items
            .iter()
            .skip(1)
            .any(|item| !item.code.starts_with("DISK_")));
    }

    #[test]
    fn offline_state_and_missing_collector_are_reported() {
        let mut health = base("sdd");
        health.kernel_state = Some("offline".into());
        evaluate_disk_health(&mut health);
        assert_eq!(health.status, Severity::Critical);
        assert!(health
            .evidence
            .iter()
            .any(|item| item == "kernel_state=offline"));

        // 没装 smartmontools：结论仍是 Info，但不能伪装成"SMART 通过"。
        let mut health = base("sde");
        health.collector = None;
        health.smart_attempted = false;
        health.smart_state = None;
        health.smart_passed = None;
        health.reallocated_sectors = None;
        health.pending_sectors = None;
        health.uncorrectable_sectors = None;
        evaluate_disk_health(&mut health);
        assert_eq!(health.status, Severity::Info);
        assert!(health.issues.is_empty());
        // 缺采集器要能说清是"没工具"，不是"采过了没问题"。
        assert_eq!(health.smart_label(), "no-collector");
        assert!(health
            .evidence
            .iter()
            .any(|item| item.starts_with("collector=none")));
    }
}
