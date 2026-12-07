use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::error::{RaidError, Result};
use crate::model::{ArrayMember, DiskHealth, DiskInfo, RaidArray, Severity};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

impl CommandOutput {
    pub fn success(stdout: impl Into<String>) -> Self {
        Self {
            stdout: stdout.into(),
            stderr: String::new(),
            exit_code: 0,
        }
    }

    pub fn ensure_success(&self) -> Result<()> {
        if self.exit_code == 0 {
            Ok(())
        } else {
            Err(RaidError::Command {
                code: self.exit_code,
                stderr: self.stderr.trim().to_string(),
            })
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandRequest {
    pub args: Vec<String>,
    #[serde(default)]
    pub stdin: Option<String>,
}

impl CommandRequest {
    pub fn new(args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            args: args.into_iter().map(Into::into).collect(),
            stdin: None,
        }
    }
}

#[async_trait]
pub trait RaidBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn execute(&self, request: &CommandRequest) -> Result<CommandOutput>;

    async fn arrays(&self) -> Result<Vec<RaidArray>>;

    async fn disks(&self) -> Result<Vec<DiskInfo>>;

    /// 硬盘健康快照：内核层信号始终给出，SMART 指标在系统装有 smartctl
    /// 且盘支持时补充；不能用“默认健康”冒充采集结果。
    async fn disk_health(&self) -> Result<Vec<DiskHealth>>;
}

#[derive(Debug, Clone, Default)]
pub struct SystemBackend {}

impl SystemBackend {
    pub fn new() -> Self {
        Self {}
    }

    pub fn from_env() -> Self {
        Self::default()
    }
}

#[async_trait]
impl RaidBackend for SystemBackend {
    fn name(&self) -> &'static str {
        "system"
    }

    async fn execute(&self, request: &CommandRequest) -> Result<CommandOutput> {
        if request.args.iter().any(|arg| arg.contains('\0')) {
            return Err(RaidError::Validation("参数不能包含 NUL 字符".into()));
        }
        let request = request.clone();
        tokio::task::spawn_blocking(move || crate::native::execute(&request))
            .await
            .map_err(|error| RaidError::Backend(format!("原生 RAID 执行任务失败: {error}")))?
    }

    async fn arrays(&self) -> Result<Vec<RaidArray>> {
        Ok(crate::discovery::discover_arrays())
    }

    async fn disks(&self) -> Result<Vec<DiskInfo>> {
        Ok(crate::discovery::discover_disks())
    }

    async fn disk_health(&self) -> Result<Vec<DiskHealth>> {
        let disks = tokio::task::spawn_blocking(crate::discovery::discover_disks)
            .await
            .map_err(|error| RaidError::Backend(format!("硬盘健康扫描任务失败: {error}")))?;
        Ok(crate::health::collect_disk_health(&disks).await)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SimulationState {
    #[serde(default)]
    pub arrays: Vec<RaidArray>,
    #[serde(default)]
    pub disks: Vec<DiskInfo>,
    /// 预设的硬盘健康结论；为空时由 disks 推导（仅内核层信号）。
    #[serde(default)]
    pub health: Vec<DiskHealth>,
    #[serde(default)]
    pub commands: Vec<CommandRequest>,
}

pub struct SimulationBackend {
    state_path: Option<PathBuf>,
    state: tokio::sync::Mutex<SimulationState>,
}

impl SimulationBackend {
    pub fn in_memory() -> Self {
        Self {
            state_path: None,
            state: tokio::sync::Mutex::new(SimulationState::default()),
        }
    }

    pub fn persistent(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let state = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            state_path: Some(path),
            state: tokio::sync::Mutex::new(state),
        }
    }

    pub async fn seed(&self, state: SimulationState) {
        *self.state.lock().await = state;
    }

    async fn persist(&self, state: &SimulationState) -> Result<()> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(RaidError::Io)?;
        }
        let temporary = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(state).map_err(RaidError::Serialization)?;
        tokio::fs::write(&temporary, bytes)
            .await
            .map_err(RaidError::Io)?;
        tokio::fs::rename(temporary, path)
            .await
            .map_err(RaidError::Io)?;
        Ok(())
    }

    fn simulated_execute(
        state: &mut SimulationState,
        request: &CommandRequest,
    ) -> Result<CommandOutput> {
        use crate::cli::{MdCommand, Mode};

        let parsed = MdCommand::parse(&request.args)?;
        let output = match parsed.mode {
            Some(Mode::Create | Mode::Build) => {
                let array = parsed
                    .array()
                    .ok_or_else(|| RaidError::Validation("--create/--build 需要阵列设备".into()))?
                    .to_string();
                let default_name = Path::new(&array)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("local")
                    .to_string();
                let name = parsed.option("--name").unwrap_or(&default_name).to_string();
                let uuid = format!(
                    "00000000:00000000:00000000:0000{:04x}",
                    state.arrays.len() + 1
                );
                let members = parsed
                    .member_devices()
                    .iter()
                    .enumerate()
                    .map(|(slot, device)| ArrayMember {
                        device: device.to_string(),
                        slot: Some(slot as u32),
                        state: "in_sync".into(),
                        role: "active".into(),
                    })
                    .collect();
                let level = parsed.option("--level").unwrap_or("raid1").to_string();
                let metadata = parsed
                    .option("--metadata")
                    .unwrap_or(if parsed.mode == Some(Mode::Build) {
                        "external"
                    } else {
                        "1.2"
                    })
                    .into();
                state.arrays.push(RaidArray {
                    name: name.clone(),
                    path: array.clone(),
                    uuid,
                    level,
                    state: "active".into(),
                    degraded: 0,
                    members,
                    chunk_size: parsed.option("--chunk").and_then(|v| v.parse().ok()),
                    metadata,
                    sync_completed: Some(100.0),
                    ..Default::default()
                });
                // 句子取自上游 Create.c:1313 的 pr_info("array %s started.\n")，行首因此
                // 用编译期常量 Name="mdadm"（mdadm.c:41）；只有候选自造的句子才打 raidman-mdadm: 。
                CommandOutput::success(format!("mdadm: array {array} started.\n"))
            }
            Some(Mode::Detail) => {
                let array = parsed.array().unwrap_or_default();
                let found = state
                    .arrays
                    .iter()
                    .find(|item| item.path == array || item.name == array)
                    .ok_or_else(|| RaidError::Command {
                        code: 1,
                        stderr: format!("No such md device: {array}"),
                    })?;
                CommandOutput::success(format_array_detail(found))
            }
            Some(Mode::Manage) => {
                let array = parsed.array().unwrap_or_default();
                let found = state
                    .arrays
                    .iter_mut()
                    .find(|item| item.path == array || item.name == array)
                    .ok_or_else(|| RaidError::Command {
                        code: 1,
                        stderr: format!("No such md device: {array}"),
                    })?;
                let device = parsed.member_devices().first().cloned().unwrap_or_default();
                if parsed.is_flag("--add") {
                    let slot = found.members.len() as u32;
                    found.members.push(ArrayMember {
                        device: device.to_string(),
                        slot: Some(slot),
                        state: "spare".into(),
                        role: "spare".into(),
                    });
                    found.degraded = found.degraded.saturating_sub(1);
                } else if parsed.is_flag("--remove") {
                    let removed = found
                        .members
                        .iter()
                        .find(|member| member.device == device)
                        .cloned();
                    found.members.retain(|member| member.device != device);
                    if let Some(member) = removed {
                        if member.role != "spare"
                            && member.state != "faulty"
                            && member.state != "removed"
                        {
                            found.degraded = found.degraded.max(1);
                        }
                    }
                } else if parsed.is_flag("--fail") {
                    if let Some(member) = found
                        .members
                        .iter_mut()
                        .find(|member| member.device == device)
                    {
                        member.state = "faulty".into();
                    }
                    found.degraded = found.degraded.max(1);
                }
                CommandOutput::success(format!(
                    "raidman-mdadm: management operation completed for {}\n",
                    found.path
                ))
            }
            Some(Mode::Grow) => {
                let array = parsed.array().unwrap_or_default();
                let found = state
                    .arrays
                    .iter_mut()
                    .find(|item| item.path == array || item.name == array)
                    .ok_or_else(|| RaidError::Command {
                        code: 1,
                        stderr: format!("No such md device: {array}"),
                    })?;
                if let Some(level) = parsed.option("--level") {
                    found.level = level.to_string();
                }
                if let Some(devices) = parsed
                    .option("--raid-devices")
                    .and_then(|v| v.parse::<usize>().ok())
                {
                    for device in parsed.member_devices() {
                        if !found.members.iter().any(|member| member.device == device) {
                            found.members.push(ArrayMember {
                                device: device.to_string(),
                                slot: Some(found.members.len() as u32),
                                state: "spare".into(),
                                role: "spare".into(),
                            });
                        }
                    }
                    while found.members.len() < devices {
                        let device = format!("new-member-{}", found.members.len());
                        found.members.push(ArrayMember {
                            device,
                            slot: Some(found.members.len() as u32),
                            state: "spare".into(),
                            role: "spare".into(),
                        });
                    }
                    let promote_spares = found.members.len() <= devices;
                    for member in &mut found.members {
                        if member.role != "spare" || promote_spares {
                            member.role = "active".into();
                            if member.state == "spare" {
                                member.state = "in_sync".into();
                            }
                        }
                    }
                }
                found.degraded = 0;
                CommandOutput::success(format!("raidman-mdadm: array {} grown.\n", found.path))
            }
            Some(Mode::Stop) => {
                let array = parsed.array().unwrap_or_default();
                let found = state
                    .arrays
                    .iter_mut()
                    .find(|item| item.path == array || item.name == array)
                    .filter(|item| item.is_active())
                    .ok_or_else(|| RaidError::Command {
                        code: 1,
                        stderr: format!("No such md device: {array}"),
                    })?;
                found.state = "inactive".into();
                CommandOutput::success(format!("mdadm: stopped {array}\n"))
            }
            Some(Mode::Assemble) => {
                let array = parsed.array().unwrap_or_default();
                if let Some(found) = state
                    .arrays
                    .iter_mut()
                    .find(|item| item.path == array || item.name == array)
                {
                    found.state = "active".into();
                    CommandOutput::success(format!(
                        "raidman-mdadm: array {} assembled.\n",
                        found.path
                    ))
                } else {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: format!("raidman-mdadm: cannot assemble {array}: no devices found"),
                    });
                }
            }
            Some(Mode::Examine) => {
                let device = parsed.devices.first().cloned().unwrap_or_default();
                let array = state
                    .arrays
                    .iter()
                    .find(|array| array.members.iter().any(|member| member.device == device));
                match array {
                    Some(array) => CommandOutput::success(format!(
                        "{}:\n          Magic : a92b4efc\n        Version : 1.2\n    Feature Map : 0.1\n     Array UUID : {}\n           Name : {}\n         Level : {}\n",
                        if device.starts_with('/') { device.to_string() } else { format!("/dev/{device}") },
                        array.uuid, array.name, array.level
                    )),
                    None => {
                        return Err(RaidError::Command {
                            code: 1,
                            stderr: format!("No md superblock detected on {device}"),
                        })
                    }
                }
            }
            Some(Mode::Query) => {
                let array = parsed.array().unwrap_or_default();
                if state
                    .arrays
                    .iter()
                    .any(|item| (item.path == array || item.name == array) && item.is_active())
                {
                    CommandOutput::success(format!("{array}: active\n"))
                } else {
                    CommandOutput {
                        stdout: String::new(),
                        stderr: format!("mdadm: {array} does not appear to be active.\n"),
                        exit_code: 1,
                    }
                }
            }
            _ => CommandOutput::success(String::new()),
        };
        output.ensure_success()?;
        Ok(output)
    }
}

fn format_array_detail(array: &RaidArray) -> String {
    use std::fmt::Write;
    let mut output = String::new();
    writeln!(output, "/dev/{}:", array.name).ok();
    writeln!(output, "           Version : 1.2").ok();
    writeln!(output, "     Creation Time : unknown").ok();
    writeln!(output, "        Raid Level : {}", array.level).ok();
    writeln!(output, "        Array Size : unknown").ok();
    writeln!(output, "     Raid Devices : {}", array.members.len()).ok();
    writeln!(output, "           State : {}", array.state).ok();
    writeln!(output, "          UUID : {}", array.uuid).ok();
    writeln!(output, "        Devices :").ok();
    for member in &array.members {
        writeln!(
            output,
            "    {:>8}  {}  {}",
            member
                .slot
                .map(|slot| slot.to_string())
                .unwrap_or_else(|| "-".into()),
            member.device,
            member.state
        )
        .ok();
    }
    output
}

#[async_trait]
impl RaidBackend for SimulationBackend {
    fn name(&self) -> &'static str {
        "simulation"
    }

    async fn execute(&self, request: &CommandRequest) -> Result<CommandOutput> {
        let mut state = self.state.lock().await;
        state.commands.push(request.clone());
        let output = Self::simulated_execute(&mut state, request)?;
        self.persist(&state).await?;
        Ok(output)
    }

    async fn arrays(&self) -> Result<Vec<RaidArray>> {
        Ok(self
            .state
            .lock()
            .await
            .arrays
            .iter()
            .filter(|array| array.is_active())
            .cloned()
            .collect())
    }

    async fn disks(&self) -> Result<Vec<DiskInfo>> {
        Ok(self.state.lock().await.disks.clone())
    }

    async fn disk_health(&self) -> Result<Vec<DiskHealth>> {
        let state = self.state.lock().await;
        if !state.health.is_empty() {
            return Ok(state.health.clone());
        }
        // 未预设时从盘列表推导：模拟环境没有 smartctl 语义，只给在线/离线结论。
        Ok(state
            .disks
            .iter()
            .filter(|disk| !disk.is_virtual())
            .map(|disk| {
                let mut health = DiskHealth {
                    name: disk.name.clone(),
                    path: disk.path.clone(),
                    transport: disk.transport.clone(),
                    kernel_state: Some(if disk.healthy {
                        "running".into()
                    } else {
                        "offline".into()
                    }),
                    online: disk.healthy,
                    member_of: disk.member_of.clone(),
                    collector: None,
                    smart_attempted: false,
                    smart_state: None,
                    smart_passed: None,
                    temperature_celsius: None,
                    power_on_hours: None,
                    reallocated_sectors: None,
                    pending_sectors: None,
                    uncorrectable_sectors: None,
                    wear_used_percent: None,
                    bad_blocks: 0,
                    status: Severity::Info,
                    issues: Vec::new(),
                    evidence: Vec::new(),
                    collected_at: Some(chrono::Utc::now()),
                };
                crate::health::evaluate_disk_health(&mut health);
                health
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn system_backend_uses_native_executor() {
        let backend = SystemBackend::new();
        let output = backend
            .execute(&CommandRequest::new(["--version"]))
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0);
        // mdadm.c:124-128 的 -V 走的是 fputs(Version, stderr)，--version 同源。
        assert!(output.stderr.contains("Linux md ioctl backend"));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    System,
    Simulation,
}

impl BackendKind {
    pub fn from_env() -> Self {
        let configured = std::env::var("RAIDMAN_BACKEND")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let simulate = std::env::var("RAIDMAN_SIMULATE").is_ok_and(|value| value == "1");
        match configured.as_str() {
            "simulation" | "sim" | "mock" => Self::Simulation,
            _ if simulate => Self::Simulation,
            _ => Self::System,
        }
    }

    pub fn build(self) -> std::sync::Arc<dyn RaidBackend> {
        match self {
            Self::System => std::sync::Arc::new(SystemBackend::from_env()),
            Self::Simulation => {
                let path = std::env::var_os("RAIDMAN_STATE_FILE").map(PathBuf::from);
                match path {
                    Some(path) => std::sync::Arc::new(SimulationBackend::persistent(path)),
                    None => std::sync::Arc::new(SimulationBackend::in_memory()),
                }
            }
        }
    }
}
