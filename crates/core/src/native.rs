use crate::backend::{CommandOutput, CommandRequest};
use crate::cli::{DeviceOperation, MdCommand, Mode};
use crate::discovery::discover_arrays;
use crate::error::{RaidError, Result};
use crate::md_ioctl::{
    add_new_disk, bitmap_file, block_size_sectors, ensure_md_device, ensure_reshape_stripe_cache,
    get_array_info, get_disk_info, hot_remove_disk, md_sysfs, open_block, open_block_readonly,
    open_block_readonly_direct, open_block_readonly_exclusive, read_sysfs, restart_array_rw,
    run_array, set_array_info, set_array_info_full, set_disk_faulty, stop_array, write_sysfs,
    write_sysfs_path, write_sysfs_retry, ArrayInfo, DeviceNumber, DiskInfo as KernelDiskInfo,
    DISK_ACTIVE, DISK_FAILFAST, DISK_FAULTY, DISK_JOURNAL, DISK_REMOVED, DISK_SYNC,
    DISK_WRITEMOSTLY, LEVEL_LINEAR, LEVEL_MULTIPATH, SB_BITMAP_PRESENT, SB_CLEAN, SB_CLUSTERED,
};
use crate::superblock::{
    choose_bm_space, format_time, format_uuid, homehost, human_size, human_size_brief, layout_name,
    layout_text, level_name, level_number, local_host_note, parse_uuid, NewMember, Super0,
    Superblock, MD_SB_MAGIC, ROLE_FAULTY, ROLE_SPARE,
};
use serde::{Deserialize, Serialize};
use std::alloc::{alloc, dealloc, Layout};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const USAGE: &str = r#"Usage: raidman-mdadm [mode] <raiddevice> [options] <component-devices>

Modes:
  -C, --create              create a new array with persistent metadata
  -B, --build               build an array without metadata
  -A, --assemble            assemble a previously created array
  --manage                  manage an array (add/remove/fail/replace)
  -G, --grow                grow/reshape an array
  -E, --examine             examine metadata on component devices
  -D, --detail              print details of an active array
  -Q, --query               query whether a device is an active array
  --stop                    stop an active array
  --wait                    wait for resync/recovery to complete
  --action=check            start/stop a consistency check
  --monitor                 report md state changes (EVENT lines)
  --zero-superblock         erase a persistent md superblock

This implementation uses Linux md ioctls, sysfs and its own v1.2 metadata codec.
It does not execute or require the mdadm program.
"#;

#[derive(Debug)]
struct OpenMember {
    slot: usize,
    path: PathBuf,
    file: File,
    numbers: DeviceNumber,
    sectors: u64,
}

#[derive(Debug, Clone)]
struct KernelMember {
    disk: KernelDiskInfo,
    path: Option<PathBuf>,
    sysfs: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default)]
struct MemberFlags {
    writemostly: Option<bool>,
    failfast: Option<bool>,
}

impl MemberFlags {
    fn from_flags(flags: &BTreeSet<String>) -> Self {
        Self {
            writemostly: if flags.contains("--writemostly") {
                Some(true)
            } else if flags.contains("--readwrite") {
                Some(false)
            } else {
                None
            },
            failfast: if flags.contains("--failfast") {
                Some(true)
            } else if flags.contains("--nofailfast") {
                Some(false)
            } else {
                None
            },
        }
    }

    fn apply_devflags(self, current: u8) -> u8 {
        let mut value = current;
        if self.writemostly == Some(true) {
            value |= 0b01;
        } else if self.writemostly == Some(false) {
            value &= !0b01;
        }
        if self.failfast == Some(true) {
            value |= 0b10;
        } else if self.failfast == Some(false) {
            value &= !0b10;
        }
        value
    }

    fn apply_state(self, current: i32) -> i32 {
        let mut value = current;
        if let Some(writemostly) = self.writemostly {
            value = if writemostly {
                value | DISK_WRITEMOSTLY
            } else {
                value & !DISK_WRITEMOSTLY
            };
        }
        if let Some(failfast) = self.failfast {
            value = if failfast {
                value | DISK_FAILFAST
            } else {
                value & !DISK_FAILFAST
            };
        }
        value
    }

    fn is_empty(self) -> bool {
        self.writemostly.is_none() && self.failfast.is_none()
    }
}

#[derive(Debug, Clone)]
struct ReaddPlan {
    path: PathBuf,
    superblock: Superblock,
    disk: KernelDiskInfo,
    remove_faulty: bool,
}

#[derive(Debug, Clone)]
struct SparePlan {
    path: PathBuf,
    superblock: Superblock,
    previous: Option<Superblock>,
    disk: KernelDiskInfo,
}

const CHECKPOINT_MAGIC: &str = "RAIDMAN-RESHAPE-CHECKPOINT";
const CHECKPOINT_VERSION: u32 = 1;
const RESHAPE_MONITOR_ENV: &str = "RAIDMAN_INTERNAL_RESHAPE_MONITOR";
const BACKUP_SUPERBLOCK_BYTES: usize = 512;
const BACKUP_DATA_OFFSET: u64 = 4096;

#[derive(Debug, Clone)]
struct BackupSuperblock {
    bytes: [u8; BACKUP_SUPERBLOCK_BYTES],
}

impl BackupSuperblock {
    fn new(array_uuid: [u8; 16], backup_blocks: u64) -> Self {
        let mut bytes = [0u8; BACKUP_SUPERBLOCK_BYTES];
        bytes[..16].copy_from_slice(b"md_backup_data-1");
        bytes[16..32].copy_from_slice(&array_uuid);
        bytes[32..40]
            .copy_from_slice(&(chrono::Utc::now().timestamp().max(0) as u64).to_le_bytes());
        bytes[40..48].copy_from_slice(&8u64.to_le_bytes());
        bytes[72..80].copy_from_slice(&backup_blocks.to_le_bytes());
        Self { bytes }
    }

    fn part(&self, part: usize) -> (u64, u64) {
        let start = if part == 0 { 48 } else { 80 };
        let length = if part == 0 { 56 } else { 88 };
        (
            u64::from_le_bytes(self.bytes[start..start + 8].try_into().unwrap()),
            u64::from_le_bytes(self.bytes[length..length + 8].try_into().unwrap()),
        )
    }

    fn set_part(&mut self, part: usize, array_start: u64, length: u64) {
        if part == 1 {
            self.bytes[15] = b'2';
            self.bytes[80..88].copy_from_slice(&array_start.to_le_bytes());
            self.bytes[88..96].copy_from_slice(&length.to_le_bytes());
        } else {
            self.bytes[48..56].copy_from_slice(&array_start.to_le_bytes());
            self.bytes[56..64].copy_from_slice(&length.to_le_bytes());
        }
        self.refresh_checksums();
    }

    fn clear_part(&mut self, part: usize) {
        self.set_part(part, 0, 0);
    }

    fn refresh_checksums(&mut self) {
        self.bytes[32..40]
            .copy_from_slice(&(chrono::Utc::now().timestamp().max(0) as u64).to_le_bytes());
        self.bytes[64..68].fill(0);
        self.bytes[96..100].fill(0);
        let checksum = backup_checksum(&self.bytes[..64]);
        self.bytes[64..68].copy_from_slice(&checksum.to_le_bytes());
        if self.bytes[15] == b'2' {
            let checksum = backup_checksum(&self.bytes[..96]);
            self.bytes[96..100].copy_from_slice(&checksum.to_le_bytes());
        }
    }

    fn write_to(&self, file: &mut File) -> Result<()> {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&self.bytes)?;
        file.sync_all()?;
        Ok(())
    }
}

fn backup_checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |checksum, byte| {
        (checksum << 3).wrapping_add(u32::from(*byte))
    })
}

fn reshape_checkpoint_path(backup_path: &Path) -> PathBuf {
    let mut path = backup_path.as_os_str().to_os_string();
    path.push(".raidman-checkpoint.json");
    PathBuf::from(path)
}

#[derive(Debug, Serialize, Deserialize)]
struct ReshapeCheckpoint {
    magic: String,
    version: u32,
    kind: String,
    data_backup: bool,
    created_at: u64,
    array: String,
    array_uuid: String,
    level: i32,
    layout: u32,
    chunk_size_sectors: u32,
    raid_disks: u32,
    component_size_sectors: u64,
    members: Vec<CheckpointMember>,
    // grow 完成 monitor 几何计算后回写，供中断后 --continue 重建 monitor；
    // 旧版检查点无此字段，反序列化时为 None。
    #[serde(default)]
    checkpoint_monitor: Option<ReshapeMonitor>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CheckpointMember {
    device: String,
    major: u32,
    minor: u32,
    kernel_number: i32,
    raid_disk: i32,
    state: i32,
    device_uuid: String,
    super_offset: u64,
    events: u64,
    data_size_sectors: u64,
    superblock_hex: String,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}

#[cfg(test)]
fn hex_decode(value: &str) -> Result<Vec<u8>> {
    if value.len() % 2 != 0 {
        return Err(RaidError::Validation("检查点十六进制数据长度无效".into()));
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    for index in (0..value.len()).step_by(2) {
        let byte = u8::from_str_radix(&value[index..index + 2], 16)
            .map_err(|_| RaidError::Validation("检查点包含无效十六进制数据".into()))?;
        bytes.push(byte);
    }
    Ok(bytes)
}

fn write_reshape_checkpoint(
    path: &Path,
    array: &Path,
    array_file: &File,
    info: &ArrayInfo,
    members: &[KernelMember],
    checkpoint_monitor: Option<&ReshapeMonitor>,
) -> Result<()> {
    if members.is_empty() {
        return Err(RaidError::Validation(
            "无法为没有成员的阵列创建检查点".into(),
        ));
    }
    let base = array_base_superblock(members)?;
    let mut records = Vec::with_capacity(members.len());
    let mut forbidden_devices = vec![array_file.metadata()?.rdev()];
    for member in members {
        let member_path = member.path.as_ref().ok_or_else(|| {
            RaidError::Validation("无法解析阵列成员路径，不能创建安全检查点".into())
        })?;
        let canonical = fs::canonicalize(member_path).map_err(RaidError::Io)?;
        forbidden_devices.push(fs::metadata(&canonical)?.rdev());
        let superblock = Superblock::read(&canonical)?;
        if !superblock.checksum_valid() || superblock.major_version != 1 {
            return Err(RaidError::Validation(format!(
                "成员 {} 的超级块校验失败",
                canonical.display()
            )));
        }
        if superblock.array_uuid != base.array_uuid {
            return Err(RaidError::Validation(format!(
                "成员 {} 的阵列 UUID 不一致",
                canonical.display()
            )));
        }
        records.push(CheckpointMember {
            device: canonical.display().to_string(),
            major: member.disk.major.max(0) as u32,
            minor: member.disk.minor.max(0) as u32,
            kernel_number: member.disk.number,
            raid_disk: member.disk.raid_disk,
            state: member.disk.state,
            device_uuid: superblock.device_uuid_string(),
            super_offset: superblock.super_offset,
            events: superblock.events,
            data_size_sectors: superblock.data_size,
            superblock_hex: hex_encode(superblock.raw_bytes()),
        });
    }
    let checkpoint = ReshapeCheckpoint {
        magic: CHECKPOINT_MAGIC.into(),
        version: CHECKPOINT_VERSION,
        kind: "pre-reshape-metadata".into(),
        data_backup: false,
        created_at: chrono::Utc::now().timestamp().max(0) as u64,
        array: array.display().to_string(),
        array_uuid: base.uuid_string(),
        level: info.level,
        layout: info.layout.max(0) as u32,
        chunk_size_sectors: info.chunk_size_sectors(),
        raid_disks: info.raid_disks.max(0) as u32,
        component_size_sectors: info.size.max(0) as u64 * 2,
        members: records,
        checkpoint_monitor: checkpoint_monitor.cloned(),
    };
    write_checkpoint_file(path, &forbidden_devices, &checkpoint)
}

fn write_checkpoint_file(
    path: &Path,
    forbidden_devices: &[u64],
    checkpoint: &ReshapeCheckpoint,
) -> Result<()> {
    if path.file_name().is_none() {
        return Err(RaidError::Validation("备份检查点路径无效".into()));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|error| {
        RaidError::Validation(format!(
            "无法解析备份检查点目录 {}: {error}",
            parent.display()
        ))
    })?;
    let parent_metadata = fs::metadata(&parent).map_err(RaidError::Io)?;
    if !parent_metadata.is_dir() {
        return Err(RaidError::Validation(
            "备份检查点路径的父目录不是目录".into(),
        ));
    }
    if forbidden_devices.contains(&parent_metadata.dev()) {
        return Err(RaidError::Validation(
            "备份检查点必须位于阵列及其成员设备之外".into(),
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| {
            RaidError::Validation(format!("无法创建备份检查点 {}: {error}", path.display()))
        })?;
    let result: Result<()> = (|| {
        // 先序列化到内存再单次 write：serde 的流式 writer 会产生大量小块写，
        // 并发的 reshape monitor 或测试快照可能读到半截 JSON。
        let mut payload =
            serde_json::to_vec_pretty(checkpoint).map_err(RaidError::Serialization)?;
        payload.push(b'\n');
        file.write_all(&payload).map_err(RaidError::Io)?;
        file.sync_all().map_err(RaidError::Io)?;
        if let Ok(directory) = File::open(&parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn prepare_reshape_backup_file(
    path: &Path,
    array_file: &File,
    members: &[KernelMember],
    backup_blocks: u64,
) -> Result<()> {
    if path.file_name().is_none() {
        return Err(RaidError::Validation("备份文件路径无效".into()));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|error| {
        RaidError::Validation(format!(
            "无法解析备份文件目录 {}: {error}",
            parent.display()
        ))
    })?;
    let parent_metadata = fs::metadata(&parent).map_err(RaidError::Io)?;
    if !parent_metadata.is_dir() {
        return Err(RaidError::Validation("备份文件的父目录不是目录".into()));
    }
    let mut forbidden_devices = vec![array_file.metadata()?.rdev()];
    for member in members {
        let member_path = member.path.as_ref().ok_or_else(|| {
            RaidError::Validation("无法解析阵列成员路径，不能创建安全备份".into())
        })?;
        forbidden_devices.push(fs::metadata(member_path)?.rdev());
    }
    if forbidden_devices.contains(&parent_metadata.dev()) {
        return Err(RaidError::Validation(
            "备份文件必须位于阵列及其成员设备之外".into(),
        ));
    }
    let size = backup_blocks
        .checked_add(8)
        .and_then(|blocks| blocks.checked_mul(512))
        .ok_or_else(|| RaidError::Validation("备份文件大小超出支持范围".into()))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| {
            RaidError::Validation(format!("无法创建备份文件 {}: {error}", path.display()))
        })?;
    let result = (|| -> Result<()> {
        file.set_len(size)?;
        file.sync_all()?;
        if let Ok(directory) = File::open(&parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

pub fn maybe_run_reshape_monitor() -> Option<i32> {
    let payload = std::env::var_os(RESHAPE_MONITOR_ENV)?;
    std::env::remove_var(RESHAPE_MONITOR_ENV);
    let result = payload
        .into_string()
        .map_err(|_| RaidError::Validation("reshape monitor 参数不是有效 UTF-8".into()))
        .and_then(|payload| {
            let monitor: ReshapeMonitor = serde_json::from_str(&payload)?;
            run_reshape_monitor(monitor)
        });
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("raidman-mdadm: reshape monitor: {error}");
            1
        }
    })
}

pub fn execute(request: &CommandRequest) -> Result<CommandOutput> {
    execute_args(&request.args)
}

pub fn execute_args(args: &[String]) -> Result<CommandOutput> {
    if args.iter().any(|argument| argument.contains('\0')) {
        return Err(RaidError::Usage("参数不能包含 NUL 字符".into()));
    }
    if args.is_empty() {
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr: format!("{USAGE}\n"),
            exit_code: 1,
        });
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h" | "--help-options") {
        return Ok(CommandOutput::success(USAGE));
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--version" | "-V") {
        return Ok(CommandOutput::success(format!(
            "raidman-mdadm - RAIDman native {} (Linux md ioctl backend)\n",
            env!("CARGO_PKG_VERSION")
        )));
    }
    if args
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        return Ok(CommandOutput::success(USAGE));
    }

    let command = MdCommand::parse(args)?;
    command.validate()?;
    let output = match command.mode {
        Some(Mode::Create | Mode::Build) => create(&command)?,
        Some(Mode::Assemble | Mode::Incremental) => assemble(&command)?,
        Some(Mode::Examine) => examine(&command)?,
        Some(Mode::Detail) => detail(&command)?,
        Some(Mode::Query) => query(&command)?,
        Some(Mode::Stop) => stop(&command)?,
        Some(Mode::Manage) => manage(&command)?,
        Some(Mode::Grow) => grow(&command)?,
        Some(Mode::Wait | Mode::WaitClean) => wait(&command)?,
        Some(Mode::Action) => action(&command)?,
        Some(Mode::ZeroSuperblock) => zero_superblock(&command)?,
        Some(Mode::Monitor) => monitor(&command)?,
        Some(Mode::Misc) => return Err(RaidError::Usage("不支持的 misc 操作".into())),
        None => {
            if command.is_flag("--zero-superblock") {
                zero_superblock(&command)?
            } else {
                return Err(RaidError::Usage("未指定操作模式".into()));
            }
        }
    };
    Ok(output)
}

fn success(message: impl Into<String>) -> CommandOutput {
    CommandOutput {
        stdout: String::new(),
        stderr: format!("raidman-mdadm: {}\n", message.into()),
        exit_code: 0,
    }
}

fn device_path(value: &str) -> PathBuf {
    if value.contains('/') {
        PathBuf::from(value)
    } else {
        PathBuf::from(format!("/dev/{value}"))
    }
}

// --monitor：轮询 /proc/mdstat，复刻上游 mdadm 4.3 Monitor.c 的状态机、事件名与文案。
// 与上游差异：不实现真实邮件投递（--mail 只登记地址并按 is_email_event 提示），
// 也不解析 mdadm.conf 的 ARRAY 段，因此不会因 spare-disks/spare-group 触发
// SparesMissing/MoveSpare。事件文本写 stderr（4.3 用 pr_err），其余出口与上游一致。
const MONITOR_DEFAULT_DELAY: u32 = 60;
const MONITOR_DEFAULT_INCREMENT: u32 = 20;
// 上游 mdstat.h 的 RESYNC_* 哨兵：事件判定条件依赖“负数=未同步、-5=未知”这套编码。
const RESYNC_NONE: i32 = -1;
const RESYNC_DELAYED: i32 = -2;
const RESYNC_PENDING: i32 = -3;
const RESYNC_REMOTE: i32 = -4;
const RESYNC_UNKNOWN: i32 = -5;
// 上游在每轮 delay 内 poll /proc/mdstat（POLLPRI）即时感知状态变化，亚秒级完成的
// recovery 也不会漏报；本实现以固定小步长轮询文本变化达到等效行为。
const MONITOR_TICK_MS: u64 = 200;
// 上游 scan 模式自动纳管的阵列连续失败（err > 5）后被移出监控列表。
const MONITOR_AUTO_DROP_ERR: i32 = 5;
const MDMON_DIR: &str = "/run/mdadm";
const AUTOREBUILD_PID_PATH: &str = "/run/mdadm/autorebuild.pid";
// 上游 mdadm.h 的 MAX_DISKS，槽位枚举上界。
const MONITOR_MAX_DISKS: i32 = 4096;

fn monitor(command: &MdCommand) -> Result<CommandOutput> {
    // 配置文件受 --config 控制；MAILADDR/MAILFROM/PROGRAM 均从其中取默认值。
    let config = command.option("--config").map(str::to_string);
    // 上游 --mail 只登记收件地址，send_event_email 经 popen("/usr/lib/sendmail -t")
    // 真实投递；命令行缺省时回退到配置文件的 MAILADDR 行（上游 conf_get_mailaddr()）。
    let mailaddr = command
        .option("--mail")
        .map(str::to_string)
        .or_else(|| config_mailaddr(config.as_deref()));
    // 上游在选项解析阶段就拒绝越界的 --delay/--increment，并以退出码 2 结束。
    let delay = match monitor_number(command.option("--delay")) {
        Some(value) if value >= 1 => value,
        Some(_) => {
            return Err(monitor_usage_error(&format!(
                "mdadm: invalid delay: {}",
                command.option("--delay").unwrap_or_default()
            )))
        }
        // 上游此处还会回退到 mdadm.conf 的 MONITORDELAY，本实现固定 60s。
        None => MONITOR_DEFAULT_DELAY,
    };
    let increment =
        match monitor_number(command.option("--increment")) {
            Some(value) if (1..=99).contains(&value) => value,
            Some(_) => return Err(monitor_usage_error(
                "mdadm: please specify positive integer between 1 and 99 as rebuild increments.",
            )),
            None => MONITOR_DEFAULT_INCREMENT,
        };
    let scan = command.is_flag("--scan");
    // 上游 is_mddev() 过滤：非 md 设备直接丢弃，事件消息里使用命令行原样设备名。
    let explicit: Vec<String> = command
        .devices
        .iter()
        .filter(|device| md_name(&device_path(device)).is_ok())
        .cloned()
        .collect();
    if explicit.is_empty() && !scan {
        return Err(monitor_error(
            "mdadm: Cannot monitor: need --scan or at least one device",
        ));
    }
    if scan && !explicit.is_empty() {
        return Err(monitor_error(
            "mdadm: Devices list and --scan option cannot be combined - not monitoring.",
        ));
    }
    let pid_file = command.option("--pid-file").map(str::to_string);
    if pid_file.is_some() && !command.is_flag("--daemonise") {
        return Err(monitor_error(
            "mdadm: Cannot write a pid file when not in daemon mode",
        ));
    }
    // 上游：--program 缺省时回退到 mdadm.conf 的 PROGRAM；MAILFROM 无条件读取，
    // 作为投递邮件时 From 头的默认值（conf_get_mailfrom()）。
    let program = command
        .option("--program")
        .or(command.option("--alert"))
        .map(str::to_string)
        .or_else(|| config_alert_program(config.as_deref()));
    let mailfrom = config_mail_from(config.as_deref());
    let syslog = command.is_flag("--syslog");
    // 上游 --scan 必须至少有一个告警出口（mail/program/syslog）；此处 mail/program
    // 已包含配置文件回退，不再单独查配置文件。
    if scan && mailaddr.is_none() && program.is_none() && !syslog {
        return Err(monitor_error(
            "mdadm: No mail address or alert command - not monitoring.",
        ));
    }
    // 上游 Monitor() 启动阶段 gethostname 失败直接拒绝监控（Subject 头需要主机名）。
    let hostname = gethostname_text();
    if hostname.is_none() {
        return Err(monitor_error("mdadm: Cannot get hostname."));
    }
    let reporter = MonitorReporter::new(mailaddr, mailfrom, hostname.unwrap(), program, syslog);
    // 上游 --oneshot 隐含 --no-sharing（spare_sharing=0）：共用 spare 迁移关闭时，
    // 既不检查也不占用 autorebuild.pid（上游 Monitor() 的 share 形参）。
    let oneshot = command.is_flag("--oneshot");
    let share = !oneshot && !command.is_flag("--no-sharing");
    if share {
        check_autorebuild_sharer(scan)?;
    }
    if command.is_flag("--daemonise") {
        daemonise_monitor(pid_file.as_deref())?;
    }
    if share {
        write_autorebuild_pid()?;
    }
    let test = command.is_flag("--test");
    let increment = increment as i32;
    let mut tracks: BTreeMap<String, MonitorTrack> = BTreeMap::new();
    // 上游 statelist 初值：非 scan 只有命令行设备；scan 只有 mdadm.conf 的 ARRAY 段
    // （本实现不解析 ARRAY 段），其余阵列在轮询中由 mdstat 自动补入。
    if !scan {
        for devname in &explicit {
            // 上游对每个显式设备先 open_mddev(dev, 1)：打不开（无权限/不存在）
            // 打印 error opening 并跳过该设备，不进轮询，因此不会把打不开的设备
            // 误报成 DeviceDisappeared；全部失败时由循环的 stopping 出口收尾。
            if let Err(error) = File::open(devname) {
                eprintln!("mdadm: error opening {devname}: {}", os_error_text(&error));
                continue;
            }
            tracks.insert(devname.clone(), MonitorTrack::new(devname.clone(), false));
        }
    }
    let mut first_round = true;
    loop {
        // 上游 info.test 在每轮末尾清零，因此只首轮发 TestMessage。
        let emit_test = test && first_round;
        first_round = false;
        let text = mdstat_text();
        let mdstat = mdstat_entries(&text);
        let (events, matched) = monitor_round(&mdstat, &mut tracks, increment, emit_test);
        for event in &events {
            reporter.report(event);
        }
        // 上游对自动纳管且持续失败的阵列退出监控列表。
        tracks.retain(|_, track| !(track.from_auto && track.err > MONITOR_AUTO_DROP_ERR));
        let (added, added_events) = if scan {
            add_monitored_arrays(&mdstat, &mut tracks, &matched, emit_test)
        } else {
            (false, Vec::new())
        };
        for event in &added_events {
            reporter.report(event);
        }
        // 上游：发现新阵列时立刻重扫，否则在 !anyredundant 时结束监控。
        if added {
            continue;
        }
        if oneshot {
            break;
        }
        if !tracks.values().any(|track| track.err == 0) {
            eprintln!("mdadm: No array with redundancy detected, stopping");
            break;
        }
        // 满一个 delay 周期前，若 mdstat 文本发生变化则立即进入下一轮事件判定。
        let total = Duration::from_secs(u64::from(delay));
        let tick = Duration::from_millis(MONITOR_TICK_MS);
        let mut waited = Duration::ZERO;
        while waited < total {
            let step = tick.min(total - waited);
            std::thread::sleep(step);
            waited += step;
            if mdstat_text() != text {
                break;
            }
        }
    }
    if let Some(path) = pid_file {
        // 上游退出时删除 --pid-file。
        let _ = fs::remove_file(path);
    }
    Ok(monitor_output())
}

// 上游 pr_err()：monitor 的致命错误统一带 "mdadm: " 前缀写 stderr。
fn monitor_error(message: &str) -> RaidError {
    RaidError::Command {
        code: 1,
        stderr: message.to_string(),
    }
}

// 取纯 strerror 文案（"Permission denied"），去掉 Rust Display 的 "(os error N)" 后缀。
fn os_error_text(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.rfind(" (os error") {
        Some(index) => text[..index].to_string(),
        None => text,
    }
}

// 上游 mdadm.c 选项解析阶段的用法错误（--delay/--increment 越界等）直接 exit(2)，
// 区别于 Monitor() 内部校验失败的 rv=1。
fn monitor_usage_error(message: &str) -> RaidError {
    RaidError::Command {
        code: 2,
        stderr: message.to_string(),
    }
}

fn monitor_number(value: Option<&str>) -> Option<u32> {
    value.and_then(|value| value.parse::<u32>().ok())
}

// 上游 conf_get_mailaddr()：配置文件的 MAILADDR 行是 --mail 的默认值。
fn config_mailaddr(config: Option<&str>) -> Option<String> {
    config_keyword_value(config, "MAILADDR")
}

// 上游 conf_get_mailfrom()：配置文件的 MAILFROM 行作为邮件 From 头默认值。
fn config_mail_from(config: Option<&str>) -> Option<String> {
    config_keyword_value(config, "MAILFROM")
}

// 上游 conf_get_program()：配置文件的 PROGRAM 行是 --program 的默认值。
fn config_alert_program(config: Option<&str>) -> Option<String> {
    config_keyword_value(config, "PROGRAM")
}

// 取指定关键字的行内值（关键字与值以空白分隔；上游 match 关键字大小写不敏感）。
fn config_keyword_value(config: Option<&str>, keyword: &str) -> Option<String> {
    config_lines(config).iter().find_map(|line| {
        line.split_once(char::is_whitespace)
            .and_then(|(head, value)| {
                (head.eq_ignore_ascii_case(keyword) && !value.trim().is_empty())
                    .then(|| value.trim().to_string())
            })
    })
}

// 上游 --scan 装配把配置文件 ARRAY 行的 devices= 并入候选清单（config.c 的
// match_conf_content 路径）：显式列出的成员可能位于常规扫描范围之外；返回
// 全部 ARRAY 行的逗号分隔路径并集，不存在的路径由调用方按扫描语义忽略。
fn config_array_member_devices(config: Option<&str>) -> Vec<PathBuf> {
    let mut devices = Vec::new();
    for line in config_lines(config) {
        let Some((keyword, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("ARRAY") {
            continue;
        }
        for token in rest.split_whitespace() {
            let Some(value) = token
                .split_once('=')
                .filter(|(field, _)| field.eq_ignore_ascii_case("devices"))
                .map(|(_, value)| value)
            else {
                continue;
            };
            devices.extend(
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from),
            );
        }
    }
    devices
}

// 上游 conf_init_file()：--config 指定唯一文件；否则取第一个存在的默认路径
// （/etc/mdadm.conf 在前，/etc/mdadm/mdadm.conf 在后）。返回未注释的非空行。
fn config_lines(config: Option<&str>) -> Vec<String> {
    let path = match config {
        Some(file) => PathBuf::from(file),
        None => match ["/etc/mdadm.conf", "/etc/mdadm/mdadm.conf"]
            .into_iter()
            .find(|path| Path::new(path).exists())
        {
            Some(path) => PathBuf::from(path),
            None => return Vec::new(),
        },
    };
    fs::read_to_string(&path)
        .map(|text| {
            text.lines()
                .map(str::trim_start)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

// 上游 check_one_sharer()：scan 模式只允许一个 autorebuild 持有者，非 scan 只告警。
// 与上游的差异：/run/mdadm 目录不存在时上游直接报错退出（打包时由 udev 规则创建），
// 本实现选择容忍并在 write_autorebuild_pid() 里按需创建，避免裸机/容器环境无法启动监控。
fn check_autorebuild_sharer(scan: bool) -> Result<()> {
    if fs::metadata(MDMON_DIR)
        .map(|meta| !meta.is_dir())
        .unwrap_or(false)
    {
        return Err(monitor_error(&format!(
            "mdadm: {MDMON_DIR} is not a regular directory."
        )));
    }
    let path = Path::new(AUTOREBUILD_PID_PATH);
    // 上游：access(F_OK) 失败直接放过；存在但不是普通文件（如目录）则退出。
    match fs::metadata(path) {
        Err(_) => return Ok(()),
        Ok(meta) if !meta.is_file() => {
            return Err(monitor_error(&format!(
                "mdadm: {AUTOREBUILD_PID_PATH} is not a regular file."
            )))
        }
        Ok(_) => {}
    }
    let text = fs::read_to_string(path).map_err(|error| {
        monitor_error(&format!(
            "mdadm: Cannot open {AUTOREBUILD_PID_PATH} file.: {error}"
        ))
    })?;
    let Some(pid) = monitor_number(text.trim().split_whitespace().next()) else {
        return Err(monitor_error(&format!(
            "mdadm: Cannot read pid from {AUTOREBUILD_PID_PATH} file."
        )));
    };
    let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
        // 上游：pid 已消失或 /proc/<pid>/comm 读不到时只记 dprintf，继续运行
        return Ok(());
    };
    if !comm.trim().starts_with("mdadm") && !comm.trim().starts_with("raidman-mdadm") {
        return Ok(());
    }
    if scan {
        return Err(monitor_error(
            "mdadm: Only one autorebuild process allowed in scan mode, aborting",
        ));
    }
    eprintln!("mdadm: Warning: One autorebuild process already running.");
    Ok(())
}

// 上游 write_autorebuild_pid()：目录权限 0700，pid 文件权限 0700。
fn write_autorebuild_pid() -> Result<()> {
    match fs::create_dir_all(MDMON_DIR) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(monitor_error(&format!("mdadm: {error}: {MDMON_DIR}"))),
    }
    if !fs::metadata(MDMON_DIR)
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
    {
        return Err(monitor_error(&format!(
            "mdadm: {MDMON_DIR} is not a regular directory."
        )));
    }
    fs::write(AUTOREBUILD_PID_PATH, format!("{}\n", std::process::id())).map_err(|error| {
        monitor_error(&format!(
            "mdadm: Error opening {AUTOREBUILD_PID_PATH} file.: {error}"
        ))
    })
}

fn mdstat_text() -> String {
    fs::read_to_string("/proc/mdstat").unwrap_or_default()
}

fn monitor_output() -> CommandOutput {
    CommandOutput {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: 0,
    }
}

/// /proc/mdstat 的一个阵列条目；上游 check_array() 只用到 level、同步百分比和 [UU] 图案，
/// 成员状态一律走 GET_DISK_INFO ioctl，因此这里不保留成员列表。
#[derive(Debug, Clone, PartialEq, Eq)]
struct MdstatArray {
    name: String,
    level: String,
    action: Option<String>,
    // 上游 mdstat_ent.percent：RESYNC_* 哨兵或 0..=100 的整数进度。
    percent: i32,
    // mdstat 的 [UU]/[U_] 图案，上游用它判定“首次看到就是降级”的阵列。
    pattern: Option<String>,
}

impl MdstatArray {
    // 上游 DegradedArray 的条件是 st->utime == 0 且 mdstat 图案里有 '_'。
    fn degraded_pattern(&self) -> bool {
        self.pattern
            .as_deref()
            .map_or(false, |pattern| pattern.contains('_'))
    }

    // 上游 add_new_arrays() 只排除 raid0/linear，其余级别（含 multipath）都纳入监控。
    fn skippable_level(&self) -> bool {
        matches!(self.level.as_str(), "raid0" | "linear")
    }
}

fn mdstat_entries(text: &str) -> BTreeMap<String, MdstatArray> {
    parse_mdstat(text)
        .into_iter()
        .map(|array| (array.name.clone(), array))
        .collect()
}

fn is_md_device_name(name: &str) -> bool {
    name.starts_with("md")
        && name.len() > 2
        && name[2..]
            .chars()
            .all(|character| character.is_ascii_digit())
}

fn mdstat_level(token: &str) -> Option<String> {
    match token {
        "raid0" | "raid1" | "raid4" | "raid5" | "raid6" | "raid10" | "linear" | "multipath"
        | "faulty" => Some(token.to_string()),
        _ => None,
    }
}

fn parse_mdstat(text: &str) -> Vec<MdstatArray> {
    let mut arrays: Vec<MdstatArray> = Vec::new();
    for line in text.lines() {
        if let Some((head, rest)) = line.split_once(" : ") {
            let name = head.trim().to_string();
            if !is_md_device_name(&name) {
                continue;
            }
            arrays.push(MdstatArray {
                name,
                level: String::new(),
                action: None,
                percent: RESYNC_NONE,
                pattern: None,
            });
            let array = arrays.last_mut().expect("刚插入的阵列一定存在");
            for token in rest.split_whitespace() {
                if array.level.is_empty() {
                    if let Some(level) = mdstat_level(token) {
                        array.level = level;
                    }
                }
            }
            continue;
        }
        let Some(array) = arrays.last_mut() else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.contains(" blocks ") {
            // 上游 mdstat_read() 只把 [UU_] 形态的图案交给 monitor 使用。
            for token in trimmed.split_whitespace() {
                let Some(inner) = token
                    .strip_prefix('[')
                    .and_then(|value| value.strip_suffix(']'))
                else {
                    continue;
                };
                if inner.chars().all(|flag| matches!(flag, 'U' | '_')) && array.pattern.is_none() {
                    array.pattern = Some(inner.to_string());
                }
            }
        } else if let Some((action, percent)) = parse_mdstat_sync_line(trimmed) {
            array.action = Some(action);
            array.percent = percent;
        }
    }
    arrays
}

// 解析 "recovery =  9.7% (6336/654720) finish=…" 与 "resync=DELAYED" 两种形态。
// 进度条 "[===>....]" 里也有 '='，因此只认内核的同步动作词。
const MD_SYNC_ACTIONS: [&str; 6] = ["recovery", "resync", "reshape", "check", "repair", "sync"];

fn parse_mdstat_sync_line(line: &str) -> Option<(String, i32)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for (index, token) in tokens.iter().enumerate() {
        let action = token.split('=').next().unwrap_or(token);
        if !MD_SYNC_ACTIONS.contains(&action) {
            continue;
        }
        let value = &token[action.len()..];
        if let Some(value) = value.strip_prefix('=') {
            return Some((action.to_string(), mdstat_sync_percent(value)));
        }
        let rest = &tokens[index + 1..];
        let marker = rest.first().copied().unwrap_or_default();
        if !marker.starts_with('=') {
            return Some((action.to_string(), RESYNC_NONE));
        }
        // 内核写成 "recovery =  9.7% (6336/654720) finish=…" 或 "resync = DELAYED"，
        // 等号可能与值分开，也可能与值紧贴。
        let value = match marker.strip_prefix('=') {
            Some(tight) if !tight.is_empty() => tight,
            _ => rest.get(1).copied().unwrap_or_default(),
        };
        return Some((action.to_string(), mdstat_sync_percent(value)));
    }
    None
}

// 与上游 mdstat_parse() 一致：整数化百分比，DELAYED/PENDING/REMOTE 用哨兵值。
fn mdstat_sync_percent(value: &str) -> i32 {
    let value = value.trim().trim_end_matches('%');
    match value {
        "DELAYED" => RESYNC_DELAYED,
        "PENDING" => RESYNC_PENDING,
        "REMOTE" => RESYNC_REMOTE,
        _ => value
            .split('.')
            .next()
            .and_then(|number| number.parse::<i32>().ok())
            .filter(|percent| (0..=100).contains(percent))
            .unwrap_or(RESYNC_NONE),
    }
}

/// 上游 struct state：单个被监控阵列的跨轮快照。
#[derive(Debug)]
struct MonitorTrack {
    // st->devname：事件消息里原样输出的设备路径（命令行给定，或 --scan 时的 /dev/<devnm>）
    devname: String,
    // st->devnm：首轮成功打开设备后由块设备号反查，用来匹配 mdstat 条目
    devnm: Option<String>,
    // st->from_auto：--scan 期间从 mdstat 自动纳管的条目
    from_auto: bool,
    // st->err：本轮观测失败计数，>0 时不产生成员事件也不计入 anyredundant
    err: i32,
    // st->utime：上游用它区分“首次观测”与“状态无变化”
    utime: u32,
    // st->percent：上一轮的 mdstat 同步百分比（RESYNC_* 哨兵或 0..=100）
    percent: i32,
    working: i32,
    spare: i32,
    failed: i32,
    // st->expected_spares 只可能来自 mdadm.conf 的 ARRAY spare-disks，本实现不解析该段
    expected_spares: i32,
    // st->devstate[]/st->devid[]：槽位号 -> 成员状态与设备路径
    disks: BTreeMap<i32, MonitorDisk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitorDisk {
    // MD_DISK_* 位图（DISK_FAULTY / DISK_SYNC / DISK_REMOVED）
    state: i32,
    // 上游存 dev_t，解析失败时为 NULL；这里用 None 表示同样的语义
    device: Option<String>,
}

impl MonitorTrack {
    // 上游 xcalloc 后只填 devname/devnm/percent/from_auto/err，其余字段保持 0。
    fn new(devname: String, from_auto: bool) -> Self {
        Self {
            devname,
            devnm: None,
            from_auto,
            // 自动纳管的条目以 err=1 起步，下一轮成功观测才转成 NewArray
            err: i32::from(from_auto),
            utime: 0,
            percent: RESYNC_UNKNOWN,
            working: 0,
            spare: 0,
            failed: 0,
            expected_spares: -1,
            disks: BTreeMap::new(),
        }
    }
}

/// 上游 struct event_data：事件名 + md 设备 + 可选的组件设备/附加说明。
#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitorEvent {
    name: String,
    dev: String,
    disc: Option<String>,
    description: Option<String>,
}

impl MonitorEvent {
    fn new(name: &str, dev: &str) -> Self {
        Self {
            name: name.to_string(),
            dev: dev.to_string(),
            disc: None,
            description: None,
        }
    }

    fn with_disc(name: &str, dev: &str, disc: Option<String>) -> Self {
        Self {
            disc,
            ..Self::new(name, dev)
        }
    }

    fn wrong_level(dev: &str) -> Self {
        Self {
            description: Some("Wrong-Level".into()),
            ..Self::new("DeviceDisappeared", dev)
        }
    }

    // 上游 sprint_event_message()：BASE [+ ", component device %s"] [+ ": %s"]。
    fn message(&self) -> String {
        let mut message = format!("{} event detected on md device {}", self.name, self.dev);
        if let Some(disc) = &self.disc {
            let _ = write!(message, ", component device {disc}");
        }
        if let Some(description) = &self.description {
            let _ = write!(message, ": {description}");
        }
        message
    }
}

// 上游主循环里对 statelist 的整轮扫描；返回本轮事件与被 mdstat 认领的阵列名集合
// （对应上游把已匹配的 mdstat 条目 devnm 清零，避免 --scan 重复纳管）。
fn monitor_round(
    mdstat: &BTreeMap<String, MdstatArray>,
    tracks: &mut BTreeMap<String, MonitorTrack>,
    increment: i32,
    test: bool,
) -> (Vec<MonitorEvent>, BTreeSet<String>) {
    let mut events = Vec::new();
    let mut matched = BTreeSet::new();
    // 上游按 statelist 链入顺序遍历，这里按设备名排序保证输出顺序稳定
    let names = tracks.keys().cloned().collect::<Vec<_>>();
    for name in names {
        let Some(track) = tracks.get_mut(&name) else {
            continue;
        };
        check_monitored_array(track, mdstat, &mut matched, increment, test, &mut events);
    }
    (events, matched)
}

// 上游 check_array()：先取回本轮观测（I/O），再交给纯函数做事件判定，
// 这样 4.3 的全部判定分支可以脱离 root 环境和真实阵列单测。
fn check_monitored_array(
    track: &mut MonitorTrack,
    mdstat: &BTreeMap<String, MdstatArray>,
    matched: &mut BTreeSet<String>,
    increment: i32,
    test: bool,
    events: &mut Vec<MonitorEvent>,
) {
    let observed = observe_monitored_array(track, mdstat, matched);
    monitor_transitions(track, &observed, increment, test, events);
}

/// 一轮观测到的阵列事实，与上游 check_array() 从 ioctl/sysfs/mdstat 取到的数据一一对应。
#[derive(Debug, Clone)]
struct MonitorObservation {
    // 上游 goto disappeared：设备节点打不开、array_state 非活动或 sysfs 读不到
    unavailable: bool,
    // 上游 !mse：阵列不在 mdstat 里，只累加 err 不发事件
    absent: bool,
    // sra->array.level，0(raid0)/-1(linear、容器) 时上游按 Wrong-Level 处理
    level: i32,
    // array.utime，external 阵列恒 0 时上游用 utime+1 制造差异
    utime: u32,
    working: i32,
    spare: i32,
    failed: i32,
    // mdstat_ent.percent
    percent: i32,
    // mdstat 的 [UU_] 图案是否含 '_'
    degraded_pattern: bool,
    // 仅冗余级别读取（上游的 GET_MISMATCH）
    mismatch: Option<i32>,
    // disks_info[]：槽位号 -> 成员状态与设备路径
    disks: BTreeMap<i32, MonitorDisk>,
}

impl MonitorObservation {
    // 观测失败时的初值：上游在这种情况直接走 disappeared 分支
    fn missing() -> Self {
        Self {
            unavailable: true,
            absent: false,
            level: -1,
            utime: 0,
            working: 0,
            spare: 0,
            failed: 0,
            percent: RESYNC_NONE,
            degraded_pattern: false,
            mismatch: None,
            disks: BTreeMap::new(),
        }
    }

    // 设备能打开但 mdstat 里没有对应条目
    fn absent() -> Self {
        Self {
            unavailable: false,
            absent: true,
            ..Self::missing()
        }
    }
}

fn observe_monitored_array(
    track: &mut MonitorTrack,
    mdstat: &BTreeMap<String, MdstatArray>,
    matched: &mut BTreeSet<String>,
) -> MonitorObservation {
    let Ok(file) = open_block_readonly(&device_path(&track.devname)) else {
        return MonitorObservation::missing();
    };
    if track.devnm.is_none() {
        track.devnm = block_dev_name(&file);
    }
    let Some(devnm) = track.devnm.clone() else {
        return MonitorObservation::absent();
    };
    let Some(entry) = mdstat.get(&devnm) else {
        return MonitorObservation::absent();
    };
    matched.insert(devnm.clone());
    // 下面的任一读取失败都让上游跳到 disappeared，unavailable 保持 true
    let mut observed = MonitorObservation {
        percent: entry.percent,
        degraded_pattern: entry.degraded_pattern(),
        ..MonitorObservation::missing()
    };
    if !monitor_array_active(&file, &devnm) {
        return observed;
    }
    let Ok(info) = get_array_info(&file) else {
        return observed;
    };
    // 上游 sysfs_read(GET_LEVEL|GET_DISKS|GET_DEVS|GET_STATE) 失败同样按消失处理
    let Some(raw_level) = read_sysfs(&devnm, "level") else {
        return observed;
    };
    observed.unavailable = false;
    observed.level = level_number(&raw_level).unwrap_or(-1);
    observed.utime = info.utime;
    observed.working = info.working_disks;
    observed.spare = info.spare_disks;
    observed.failed = info.failed_disks;
    observed.disks = monitor_disks(&file, info.nr_disks);
    if observed.level > 0 {
        observed.mismatch =
            read_sysfs(&devnm, "mismatch_cnt").and_then(|value| value.trim().parse::<i32>().ok());
    }
    observed
}

// 上游 check_array() 的事件判定：顺序与条件严格对齐 4.3，包括“状态无变化”的快速返回。
#[allow(clippy::too_many_arguments)]
fn monitor_transitions(
    track: &mut MonitorTrack,
    observed: &MonitorObservation,
    increment: i32,
    test: bool,
    events: &mut Vec<MonitorEvent>,
) {
    // 上游 info.test：首轮对每个被监控阵列各发一条 TestMessage
    if test {
        events.push(MonitorEvent::new("TestMessage", &track.devname));
    }
    if observed.unavailable {
        monitor_disappeared(track, events);
        return;
    }
    if observed.absent {
        track.err += 1;
        return;
    }
    // sra->array.level：raid0 为 0，linear/容器(none) 为 -1，两者都不做故障监控
    if observed.level == 0 || observed.level == -1 {
        if track.err == 0 {
            events.push(MonitorEvent::wrong_level(&track.devname));
        }
        track.err += 1;
        return;
    }
    let mut new_array = false;
    if track.err > 0 {
        // 上游：先前报错的位置又出现了可用阵列，按 NewArray 重建基线
        track.err = 0;
        track.percent = RESYNC_NONE;
        new_array = true;
        events.push(MonitorEvent::new("NewArray", &track.devname));
    }
    // external 阵列的 GET_ARRAY_INFO 不更新 utime，上游用 +1 强制制造差异
    let utime = if observed.utime == 0 {
        track.utime + 1
    } else {
        observed.utime
    };
    if track.utime == utime
        && track.failed == observed.failed
        && track.working == observed.working
        && track.spare == observed.spare
        && observed.percent == track.percent
    {
        // 上游 goto out：与上轮完全一致，不重复产生事件
        return;
    }
    if track.utime == 0 && observed.degraded_pattern {
        events.push(MonitorEvent::new("DegradedArray", &track.devname));
    }
    if track.utime == 0 && track.expected_spares > 0 && observed.spare < track.expected_spares {
        events.push(MonitorEvent::new("SparesMissing", &track.devname));
    }
    if track.percent < 0 && track.percent != RESYNC_UNKNOWN && observed.percent >= 0 {
        events.push(MonitorEvent::new("RebuildStarted", &track.devname));
    }
    if track.percent >= 0
        && observed.percent >= 0
        && observed.percent / increment > track.percent / increment
    {
        // 上游以整除分桶判定越阶，事件名用真实百分比补零到两位
        let name = if observed.percent / increment == 0 {
            "RebuildStarted".to_string()
        } else {
            format!("Rebuild{:02}", observed.percent)
        };
        events.push(MonitorEvent::new(&name, &track.devname));
    }
    if observed.percent == RESYNC_NONE && track.percent >= 0 {
        // 同步刚结束：冗余级别把 mismatch_cnt 作为 disc 传出（上游预置前导空格）
        let disc = (observed.level > 0)
            .then_some(observed.mismatch)
            .flatten()
            .filter(|count| *count > 0)
            .map(|count| {
                format!(
                    " mismatches found: {count} (on raid level {})",
                    observed.level
                )
            });
        events.push(MonitorEvent::with_disc(
            "RebuildFinished",
            &track.devname,
            disc,
        ));
    }
    track.percent = observed.percent;
    let last_slot = observed
        .disks
        .keys()
        .chain(track.disks.keys())
        .max()
        .copied()
        .unwrap_or(-1);
    let mut slot = 0;
    while slot <= last_slot {
        let previous = track.disks.get(&slot);
        let previous_state = previous.map(|disk| disk.state).unwrap_or(0);
        let previous_device = previous.and_then(|disk| disk.device.clone());
        let current = observed.disks.get(&slot);
        // 上游对读不到的槽位使用 (1 << MD_DISK_REMOVED)，设备号为 0
        let (state, device) = match current {
            Some(disk) => (disk.state, disk.device.clone()),
            None => (DISK_REMOVED, None),
        };
        // 上游：新设备号为 0 时 dv 回退到上一轮记录的设备
        let reported = device.clone().or_else(|| previous_device.clone());
        let change = state ^ previous_state;
        if track.utime != 0 && change != 0 && track.err == 0 && !new_array {
            if (previous_state & change) & DISK_SYNC != 0 {
                events.push(MonitorEvent::with_disc("Fail", &track.devname, reported));
            } else if state & DISK_FAULTY != 0
                && current.is_some()
                && previous_device.is_some()
                && previous_device == device
            {
                events.push(MonitorEvent::with_disc(
                    "FailSpare",
                    &track.devname,
                    reported,
                ));
            } else if (state & change) & DISK_SYNC != 0 {
                events.push(MonitorEvent::with_disc(
                    "SpareActive",
                    &track.devname,
                    reported,
                ));
            }
        }
        track.disks.insert(slot, MonitorDisk { state, device });
        slot += 1;
    }
    track.working = observed.working;
    track.spare = observed.spare;
    track.failed = observed.failed;
    track.utime = utime;
    track.err = 0;
}

// 上游 disappeared 分支：仅在首次失败时报 DeviceDisappeared，随后靠 err 抑制。
fn monitor_disappeared(track: &mut MonitorTrack, events: &mut Vec<MonitorEvent>) {
    if track.err == 0 {
        events.push(MonitorEvent::new("DeviceDisappeared", &track.devname));
    }
    track.err += 1;
}

// 上游 disks_info[]：按槽位号逐个 GET_DISK_INFO，直到取满 nr_disks 个有设备号的
// 槽位或扫完 MAX_DISKS；取不到设备号的槽位不入表，后续按 REMOVED 处理。
fn monitor_disks(file: &File, nr_disks: i32) -> BTreeMap<i32, MonitorDisk> {
    let mut disks = BTreeMap::new();
    let mut remaining = nr_disks.max(0);
    let mut slot = 0;
    while slot < MONITOR_MAX_DISKS && remaining > 0 {
        if let Ok(disk) = get_disk_info(file, slot) {
            if disk.major != 0 || disk.minor != 0 {
                remaining -= 1;
                disks.insert(
                    slot,
                    MonitorDisk {
                        state: disk.state,
                        device: block_dev_path(disk.major, disk.minor),
                    },
                );
            }
        }
        slot += 1;
    }
    disks
}

// 上游 md_array_is_active()：sysfs array_state 只排除 clear/inactive/unknown 三态，
// 其余（含 write-pending）都算活动阵列；读不到才退回 GET_ARRAY_INFO。
// fail 瞬间内核会把 array_state 短暂置为 write-pending，漏掉这个状态会把
// 正在发生成员故障的阵列误判为消失，从而永远报不出 Fail 事件。
fn monitor_array_active(file: &File, devnm: &str) -> bool {
    match read_sysfs(devnm, "array_state") {
        Some(state) => upstream_array_state_active(state.trim()),
        None => get_array_info(file).is_ok(),
    }
}

// 上游 mapping_t array_state：排除式判定（与 md_array_is_active 完全同语义）——
// 只有 clear/inactive/未知算不活动，其余历史/新增内核状态（write-pending、idle、
// active-idle、bad-block 等）都算活动。正向白名单会漏掉内核变体，VM 实测中
// 空闲阵列报 "idle" 导致误报 DeviceDisappeared，故必须用排除式。
fn upstream_array_state_active(state: &str) -> bool {
    !matches!(state, "clear" | "inactive" | "unknown" | "")
}

// 上游 add_new_arrays()：把 mdstat 里尚未纳管的非 raid0/linear 阵列加入监控列表。
fn add_monitored_arrays(
    mdstat: &BTreeMap<String, MdstatArray>,
    tracks: &mut BTreeMap<String, MonitorTrack>,
    matched: &BTreeSet<String>,
    test: bool,
) -> (bool, Vec<MonitorEvent>) {
    let mut events = Vec::new();
    let mut found = false;
    for array in mdstat.values() {
        if array.skippable_level()
            || matched.contains(&array.name)
            || tracks
                .values()
                .any(|track| track.devnm.as_deref() == Some(array.name.as_str()))
        {
            continue;
        }
        let devname = format!("/dev/{}", array.name);
        // 上游打不开设备或取不到 array info 时静默丢弃该候选
        let Ok(file) = open_block_readonly(Path::new(&devname)) else {
            continue;
        };
        if get_array_info(&file).is_err() {
            continue;
        }
        let mut track = MonitorTrack::new(devname, true);
        // 上游对新纳管条目置 err=1/percent=RESYNC_UNKNOWN，下一轮成功观测时报 NewArray
        track.err = 1;
        track.devnm = Some(array.name.clone());
        if test {
            events.push(MonitorEvent::new("TestMessage", &track.devname));
        }
        found = true;
        tracks.insert(track.devname.clone(), track);
    }
    (found, events)
}

// 上游 fd2devnm()：由块设备号反查真实阵列名，使 /dev/md0 软链接也能对上 mdstat 条目。
fn block_dev_name(file: &File) -> Option<String> {
    let number = DeviceNumber::from_rdev(file.metadata().ok()?.rdev()).ok()?;
    block_dev_label(number.major, number.minor)
}

fn block_dev_label(major: u32, minor: u32) -> Option<String> {
    let target = fs::read_link(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    let label = target.file_name()?.to_str()?.to_string();
    (!label.is_empty()).then_some(label)
}

fn block_dev_path(major: i32, minor: i32) -> Option<String> {
    block_dev_label(major.max(0) as u32, minor.max(0) as u32).map(|label| format!("/dev/{label}"))
}
// 事件输出：上游 alert() 无条件 pr_err() 写 stderr，再按需投递邮件、调用 program、写 syslog。
struct MonitorReporter {
    mailaddr: Option<String>,
    mailfrom: Option<String>,
    hostname: String,
    program: Option<String>,
    syslog: Option<RawFd>,
}

impl MonitorReporter {
    // syslog 连不上时与上游 openlog() 一样静默降级，不影响 stderr/program 输出。
    fn new(
        mailaddr: Option<String>,
        mailfrom: Option<String>,
        hostname: String,
        program: Option<String>,
        syslog: bool,
    ) -> Self {
        Self {
            mailaddr,
            mailfrom,
            hostname,
            program,
            syslog: if syslog {
                open_syslog_socket().ok()
            } else {
                None
            },
        }
    }

    fn report(&self, event: &MonitorEvent) {
        eprintln!("mdadm: {}", event.message());
        // 上游 is_email_event() 只对这五类事件投递邮件。
        if self.mailaddr.is_some() && is_email_event(&event.name) {
            self.send_event_email(event);
        }
        if let Some(program) = &self.program {
            run_monitor_program(program, event);
        }
        if let Some(socket) = self.syslog {
            send_syslog_message(socket, event);
        }
    }

    // 上游 send_event_email()：popen(Sendmail, "w") 真实投递。Debian/Ubuntu 包
    // Makefile 把 Sendmail 定义为 "/usr/sbin/sendmail -t"（VM 实测 argv 只有 -t）。
    // popen 经 shell 执行：sendmail 缺失时 shell 自己往继承的 stderr 写 not found，
    // popen 本身仍成功；只有 fork 失败才打印下面的文案。
    fn send_event_email(&self, event: &MonitorEvent) {
        let mut child = match Command::new("/bin/sh")
            .arg("-c")
            .arg("/usr/sbin/sendmail -t")
            .stdin(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            // 上游 popen 返回 NULL（fork 失败）时的同一文案。
            Err(_) => {
                eprintln!("mdadm: Cannot open pipe stream for sendmail.");
                return;
            }
        };
        let mail = build_event_mail(
            self.mailaddr.as_deref().unwrap_or_default(),
            self.mailfrom.as_deref(),
            &self.hostname,
            event,
            &fs::read_to_string("/proc/mdstat"),
        );
        let Some(mut stdin) = child.stdin.take() else {
            return;
        };
        // 写入遇 EPIPE（收件端提前退出）时上游 fprintf 同样静默失败，忽略即可；
        // 随后关闭管道（等价 pclose 的 EOF+等待）并忽略退出码。
        let _ = stdin.write_all(mail.as_bytes());
        drop(stdin);
        let _ = child.wait();
    }
}

// 上游邮件正文格式：From（MAILFROM 缺省 "mdadm monitoring <root@主机名>"，
// Ubuntu 实测带主机名后缀）、To、Subject "<事件> event on <md设备>:<主机名>"、
// 固定首行说明、事件消息、最后附 /proc/mdstat 全文；打开失败时打印错误后仍投递已写部分。
fn build_event_mail(
    mailaddr: &str,
    mailfrom: Option<&str>,
    hostname: &str,
    event: &MonitorEvent,
    mdstat: &std::result::Result<String, std::io::Error>,
) -> String {
    let mut mail = format!(
        "From: {}\nTo: {mailaddr}\nSubject: {} event on {}:{hostname}\n\n",
        mailfrom.unwrap_or(&format!("mdadm monitoring <root@{hostname}>")),
        event.name,
        event.dev,
    );
    mail.push_str("This is an automatically generated mail message.\n");
    mail.push_str(&format!("{}\n", event.message()));
    match mdstat {
        Ok(text) => {
            mail.push_str("The /proc/mdstat file currently contains the following:\n\n");
            mail.push_str(text);
        }
        Err(_) => eprintln!("mdadm: Cannot open /proc/mdstat"),
    }
    mail
}

// 上游 s_gethostname()：取 NUL 结尾的主机名；失败返回 None 触发监控启动拒绝。
fn gethostname_text() -> Option<String> {
    let mut buffer = [0u8; 256];
    let written = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if written != 0 {
        return None;
    }
    let end = buffer
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

// 上游 is_email_event()：Fail/FailSpare/DegradedArray/SparesMissing/TestMessage。
fn is_email_event(name: &str) -> bool {
    matches!(
        name,
        "Fail" | "FailSpare" | "DegradedArray" | "SparesMissing" | "TestMessage"
    )
}

// 上游 execute_alert_cmd()：execl(program, program, event_name, dev, disc, NULL)
// 并 waitpid 阻塞等待；disc 为 NULL 时只传两个参数。
fn run_monitor_program(program: &str, event: &MonitorEvent) {
    let mut command = Command::new(program);
    // 上游 fork()+execl() 不重定向任何流：告警程序继承 monitor 的 stdin/stdout/stderr
    // （mailmsg 一类脚本会从 stdin 读邮件正文），这里不再置 Stdio::null()。
    command.arg(&event.name).arg(&event.dev);
    if let Some(disc) = &event.disc {
        command.arg(disc);
    }
    // exec 失败时上游子进程直接 exit(2)，监控继续，这里同样忽略错误。
    let _ = command.status();
}

fn daemonise_monitor(pid_file: Option<&str>) -> Result<()> {
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(RaidError::Validation("无法进入后台运行".into()));
    }
    if pid > 0 {
        match pid_file {
            Some(path) => fs::write(path, format!("{pid}\n")).map_err(RaidError::Io)?,
            None => println!("{pid}"),
        }
        std::process::exit(0);
    }
    unsafe {
        libc::setsid();
    }
    // 与上游一致：守护进程必须把 0/1/2 重定向到 /dev/null，否则调用方
    // （shell 命令替换、systemd ExecStart 等）会因管道未关闭而一直等待。
    let null = fs::File::open("/dev/null").map_err(|error| {
        RaidError::Validation(format!("无法打开 /dev/null 以进入后台：{error}"))
    })?;
    for descriptor in 0..3 {
        if unsafe { libc::dup2(null.as_raw_fd(), descriptor) } < 0 {
            return Err(RaidError::Validation("无法重定位标准输入输出".into()));
        }
    }
    drop(null);
    Ok(())
}

fn open_syslog_socket() -> Result<RawFd> {
    let socket = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if socket < 0 {
        return Err(RaidError::Validation("无法创建 syslog 套接字".into()));
    }
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path = b"/dev/log\0";
    let Some(slot) = address.sun_path.get_mut(..path.len()) else {
        unsafe { libc::close(socket) };
        return Err(RaidError::Validation("syslog 路径过长".into()));
    };
    for (index, byte) in path.iter().enumerate() {
        slot[index] = *byte as libc::c_char;
    }
    let length = std::mem::size_of::<libc::sa_family_t>() + path.len();
    let connected = unsafe {
        libc::connect(
            socket,
            &address as *const libc::sockaddr_un as *const libc::sockaddr,
            length as libc::socklen_t,
        )
    };
    if connected != 0 {
        unsafe { libc::close(socket) };
        return Err(RaidError::Validation("无法连接 /dev/log".into()));
    }
    Ok(socket)
}

// 上游 get_syslog_event_priority() 按 enum 顺序分段定优先级：
// SpareActive/NewArray/MoveSpare/TestMessage → LOG_INFO(6)；
// RebuildStarted/RebuildNN/RebuildFinished/SparesMissing → LOG_WARNING(4)；
// DeviceDisappeared/Fail/FailSpare/DegradedArray → LOG_CRIT(2)。
fn syslog_priority(event: &str) -> u32 {
    let level = match event {
        "SpareActive" | "NewArray" | "MoveSpare" | "TestMessage" => 6,
        "DeviceDisappeared" | "Fail" | "FailSpare" | "DegradedArray" => 2,
        _ => 4,
    };
    // LOG_DAEMON 设施（3）。
    3 * 8 + level
}

// 上游 openlog(Name, LOG_PID, LOG_DAEMON) + syslog(priority, "%s\n", message)，
// 文本与 stderr 一致（同样包含 component device / 附加说明）。
fn syslog_message(event: &MonitorEvent) -> String {
    format!(
        "<{}>mdadm[{}]: {}\n",
        syslog_priority(&event.name),
        std::process::id(),
        event.message()
    )
}

fn send_syslog_message(socket: RawFd, event: &MonitorEvent) {
    let message = syslog_message(event);
    unsafe {
        libc::write(
            socket,
            message.as_ptr() as *const libc::c_void,
            message.len(),
        );
    }
}

fn parse_sysfs_device_number(value: &str) -> Option<DeviceNumber> {
    let (major, minor) = value.split_once(':')?;
    Some(DeviceNumber {
        major: major.parse().ok()?,
        minor: minor.parse().ok()?,
    })
}

fn array_path(command: &MdCommand) -> Result<PathBuf> {
    let value = command
        .array()
        .ok_or_else(|| RaidError::Usage("操作需要指定阵列设备".into()))?;
    Ok(device_path(value))
}

// 对已打开的文件描述符尝试非阻塞独占咨询锁；被其他进程持有时返回 EWOULDBLOCK。
fn try_exclusive_flock(file: &File) -> std::io::Result<()> {
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

// 跨进程咨询锁：以阵列 sysfs 目录为锁目标（同 inode 上 flock 互斥）。
// 两个进程不论用 /dev/md127 还是软链接引用同一阵列，都会被同一把锁串行化，
// 避免并发 grow/stop/manage 交叉修改 sysfs 与 ioctl 序列。进程退出（含被 kill）
// 时内核自动释放，不会留下陈旧锁文件。
struct ArrayLock {
    fd: RawFd,
}

impl ArrayLock {
    fn acquire(array: &Path, holder: &str) -> Result<Self> {
        let name = md_name(array)?;
        let path = md_sysfs(&name);
        let file = OpenOptions::new().read(true).open(&path).map_err(|error| {
            RaidError::Validation(format!("无法打开阵列锁目录 {}: {error}", path.display()))
        })?;
        if let Err(error) = try_exclusive_flock(&file) {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("raidman-mdadm: 阵列 {name} 正被其他操作持有（{holder}）: {error}"),
            });
        }
        Ok(Self {
            fd: file.into_raw_fd(),
        })
    }
}

impl Drop for ArrayLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.fd, libc::LOCK_UN);
            drop(File::from_raw_fd(self.fd));
        }
    }
}

fn md_name(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            // md 设备名必须至少带一位数字（内核不会有裸 "md"）
            name.len() > 2
                && name.starts_with("md")
                && name[2..]
                    .chars()
                    .all(|character| character.is_ascii_digit())
        })
        .map(str::to_string)
        .ok_or_else(|| RaidError::Validation(format!("无效的 md 阵列路径: {}", path.display())))
}

fn md_array_is_active(name: &str) -> bool {
    read_sysfs(name, "array_state")
        .as_deref()
        .is_some_and(|state| !matches!(state, "clear" | "inactive"))
}

fn default_array_label(name: &str) -> String {
    // 上游 Create 用 conf_get_homehost()（mdadm.conf 的 HOMEHOST= 或截掉域名的
    // gethostname），detail/examine 再据此判断名字是否只在本地有意义。
    let minor = name.strip_prefix("md").unwrap_or(name);
    format!("{}:{minor}", homehost())
}

/// 上游 Detail/Query 的容量口径：Array Size 直接取 md 节点的块设备大小（内核已按
/// 级别与数据盘比例算好），不需要再按成员数量与级别反推。
fn md_size_bytes(file: &File) -> u64 {
    block_size_sectors(file)
        .map(|sectors| sectors.saturating_mul(512))
        .unwrap_or(0)
}

/// sysfs 里 dev-loopNN 成员目录的内核枚举顺序。上游 --examine --export 的
/// MD_DEVICE_* 键名直接用该目录名、输出顺序也用 readdir 顺序，因此候选同样按
/// readdir 顺序返回，不做排序。
fn sysfs_dev_members(name: &str) -> Vec<(String, Option<PathBuf>, i32)> {
    let directory = Path::new("/sys/block").join(name).join("md");
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut members = Vec::new();
    for entry in entries.flatten() {
        let sys_name = entry.file_name().to_string_lossy().into_owned();
        if !sys_name.starts_with("dev-") {
            continue;
        }
        // 上游 sysfs_get_memberrs 会跳过已经 offline 的成员块设备。
        let offline = fs::read_to_string(entry.path().join("block/device/state"))
            .map(|state| state.starts_with("offline"))
            .unwrap_or(false);
        if offline {
            continue;
        }
        let slot = fs::read_to_string(entry.path().join("slot"))
            .ok()
            .and_then(|value| value.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        let path = fs::canonicalize(entry.path().join("block"))
            .ok()
            .and_then(|target| target.file_name().map(|file| Path::new("/dev").join(file)))
            .filter(|path| path.exists());
        members.push((sys_name, path, slot));
    }
    members
}

fn parse_count(value: Option<&str>, option: &str) -> Result<Option<u32>> {
    value
        .map(|value| {
            value
                .parse::<u32>()
                .ok()
                .filter(|count| *count > 0)
                .ok_or_else(|| RaidError::Validation(format!("{option} 必须为正整数")))
        })
        .transpose()
}

// 对齐上游 util.c:351 parse_size()：注释原文是 “Without a suffix, K is assumed. Number
// returned is in sectors (half-K)”，即纯数字和显式 `K` 都是 KiB，折算成扇区要乘 2；只有
// 显式 `s` 才是 512 字节扇区。VM parity 实测 `--chunk 64` 上游得到 64K，若把无后缀当成
// 扇区就会减半成 32K，并连带 `Need to backup …` 行一起偏小。
fn parse_size_sectors(value: &str) -> Result<u64> {
    let text = value.trim();
    let split = text
        .char_indices()
        .find(|(_, character)| !character.is_ascii_digit())
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(split);
    let number = number
        .parse::<u64>()
        .map_err(|_| RaidError::Validation(format!("无效的大小: {value}")))?;
    let multiplier = match suffix.to_ascii_lowercase().as_str() {
        "" | "k" | "kb" | "kib" => 2,
        "s" | "sec" | "sector" | "sectors" => 1,
        "m" | "mb" | "mib" => 2048,
        "g" | "gb" | "gib" => 2048 * 1024,
        "t" | "tb" | "tib" => 2048 * 1024 * 1024,
        _ => return Err(RaidError::Validation(format!("无效的大小单位: {value}"))),
    };
    number
        .checked_mul(multiplier)
        .ok_or_else(|| RaidError::Validation(format!("大小溢出: {value}")))
}

fn parse_chunk(value: Option<&str>, level: i32) -> Result<u32> {
    let sectors = match value {
        Some(value) => parse_size_sectors(value)?,
        None if matches!(level, 0 | 4 | 5 | 6 | 10) => 1024,
        None => return Ok(0),
    };
    if sectors == 0 || sectors > i32::MAX as u64 / 512 || !sectors.is_power_of_two() {
        return Err(RaidError::Validation(
            "chunk 必须是 2 的幂且不能为零".into(),
        ));
    }
    Ok(sectors as u32)
}

fn parse_raid10_layout(value: &str) -> Result<u32> {
    let normalized = value.to_ascii_lowercase().replace('_', "-");
    let (mode, copies) = match normalized.as_str() {
        "near" => ('n', 2),
        "far" => ('f', 2),
        "offset" => ('o', 2),
        _ => {
            let mut characters = normalized.chars();
            let mode = characters
                .next()
                .ok_or_else(|| RaidError::Validation(format!("不支持的布局: {value}")))?;
            if !matches!(mode, 'n' | 'f' | 'o') {
                return Err(RaidError::Validation(format!("不支持的布局: {value}")));
            }
            let copies = characters.as_str().parse::<u32>().map_err(|_| {
                RaidError::Validation(format!(
                    "RAID10 layout 必须为 near、far、offset 或 n/f/o 后跟副本数: {value}"
                ))
            })?;
            (mode, copies)
        }
    };
    if !(1..=200).contains(&copies) {
        return Err(RaidError::Validation(format!(
            "RAID10 副本数必须介于 1 和 200 之间: {value}"
        )));
    }
    Ok(match mode {
        'n' => 0x100 + copies,
        'f' => 1 + (copies << 8),
        'o' => 0x10000 + (copies << 8) + 1,
        _ => unreachable!(),
    })
}

fn validate_raid10_layout(layout: u32, raid_disks: u32) -> Result<()> {
    let near_copies = layout & 0xff;
    let far_copies = (layout >> 8) & 0xff;
    let copies = near_copies.saturating_mul(far_copies);
    if layout >> 19 != 0 || !(2..=raid_disks).contains(&copies) {
        return Err(RaidError::Validation(format!(
            "RAID10 layout 0x{layout:x} 无效：near/far 副本数的乘积必须介于 2 和 {raid_disks} 之间"
        )));
    }
    Ok(())
}

fn parse_layout(level: i32, value: Option<&str>) -> Result<u32> {
    let default = match level {
        0 => 1,
        4 => 0,
        5 | 6 => 2,
        10 => 0x102,
        _ => 0,
    };
    let Some(value) = value else {
        return Ok(default);
    };
    if let Ok(number) = value.parse::<u32>() {
        return Ok(number);
    }
    if level == 10 {
        return parse_raid10_layout(value);
    }
    let normalized = value.to_ascii_lowercase().replace('_', "-");
    let layout = match (level, normalized.as_str()) {
        (0, "dangerous") => 0,
        (0, "original") => 1,
        (0, "alternate") => 2,
        (4 | 5, "left-asymmetric") => 0,
        (4 | 5, "right-asymmetric") => 1,
        (4 | 5, "left-symmetric") => 2,
        (4 | 5, "right-symmetric") => 3,
        (4 | 5, "parity-first") => 4,
        (4 | 5, "parity-last") => 5,
        (6, "left-asymmetric" | "left-asymmetric-6") => 0,
        (6, "right-asymmetric" | "right-asymmetric-6") => 1,
        (6, "left-symmetric" | "left-symmetric-6") => 2,
        (6, "right-symmetric" | "right-symmetric-6") => 3,
        (6, "parity-first" | "parity-first-6") => 4,
        (6, "parity-last" | "parity-last-6") => 5,
        _ => return Err(RaidError::Validation(format!("不支持的布局: {value}"))),
    };
    Ok(layout)
}

fn default_data_offset(device_sectors: u64, chunk_size_sectors: u32) -> u64 {
    const ONE_MIB_SECTORS: u64 = 2048;
    let bitmap_space = choose_bm_space(device_sectors);
    let mut headroom: u64 = 128 * 1024 * 2;
    let chunk_limit = u64::from(chunk_size_sectors).saturating_mul(2);
    while headroom.saturating_mul(1024) > device_sectors
        && (chunk_size_sectors == 0 || headroom / 2 >= chunk_limit)
    {
        headroom /= 2;
    }
    let offset = 24 + bitmap_space + headroom;
    offset.saturating_add(ONE_MIB_SECTORS - 1) / ONE_MIB_SECTORS * ONE_MIB_SECTORS
}

/// 上游 util.c check_raid()：成员盘上读得到 md 超级块时按 pr_err + cont_err 打两行，
/// 第二行固定七个空格前缀；libc ctime() 自带换行，所以这里补在行尾。
fn raid_member_warning(path: &Path, superblock: &Superblock) -> String {
    format!(
        "mdadm: {} appears to be part of a raid array:\n       {}\n",
        path.display(),
        raid_member_note(superblock),
    )
}

/// check_raid() 第二行的正文，拒绝覆盖时也用同一组信息提示用户。
fn raid_member_note(superblock: &Superblock) -> String {
    format!(
        "level={} devices={} ctime={}",
        superblock.level_name(),
        superblock.raid_disks,
        format_time(superblock.ctime),
    )
}

/// 上游 Create.c:950：把每个成员盘扣除 data_offset 后的空闲空间换算成 KB（有 chunk 时按
/// chunk 对齐），取第一个达到最大值的设备；level > 0 且该最大值比阵列尺寸大 1% 以上才提示。
fn largest_drive_warning(
    members: &[(PathBuf, u64)],
    data_offset: u64,
    chunk_sectors: u32,
    level: i32,
    size_sectors: u64,
) -> Option<String> {
    if level <= 0 {
        return None;
    }
    let chunk_kb = u64::from(chunk_sectors) / 2;
    let mut largest: Option<(&PathBuf, u64)> = None;
    for (path, sectors) in members {
        let mut free = sectors.saturating_sub(data_offset) / 2;
        if chunk_kb > 1 {
            free &= !(chunk_kb - 1);
        }
        if largest.map_or(true, |(_, best)| free > best) {
            largest = Some((path, free));
        }
    }
    let (path, maxsize) = largest?;
    let size = size_sectors / 2;
    if maxsize.saturating_sub(size).saturating_mul(100) > maxsize {
        return Some(format!(
            "mdadm: largest drive ({}) exceeds size ({size}K) by more than 1%\n",
            path.display()
        ));
    }
    None
}

fn create(command: &MdCommand) -> Result<CommandOutput> {
    let array = array_path(command)?;
    let name = md_name(&array)?;
    // 目标 md 节点已活动时先拒绝；存在时以 sysfs 目录为锁对象，防并发 create/grow
    if md_sysfs(&name).exists() {
        let _lock = ArrayLock::acquire(&array, "create")?;
    }
    let persistent = command.mode == Some(Mode::Create);
    let assume_clean = command.is_flag("--assume-clean");
    let metadata = command.option("--metadata").unwrap_or("1.2");
    if persistent && !matches!(metadata, "1.2" | "1.20") {
        return Err(RaidError::Unsupported(
            "原生后端目前仅支持 1.2 持久超级块".into(),
        ));
    }
    let level_text = command.option("--level").unwrap_or("raid1");
    let level = level_number(level_text)
        .ok_or_else(|| RaidError::Validation(format!("不支持的 RAID 级别: {level_text}")))?;
    let minimum = match level {
        4 | 5 => 3,
        6 => 4,
        1 => 2,
        10 => 2,
        _ => 1,
    };
    let device_names = command.member_devices();
    let total_slots = device_names.len();
    let raid_disks = parse_count(command.option("--raid-devices"), "--raid-devices")?
        .unwrap_or(total_slots as u32);
    if raid_disks as usize > total_slots {
        return Err(RaidError::Validation(
            "--raid-devices 大于成员槽位数量".into(),
        ));
    }
    let spare_devices = command
        .option("--spare-devices")
        .map(|value| {
            value
                .parse::<u32>()
                .map_err(|_| RaidError::Validation("--spare-devices 必须为非负整数".into()))
        })
        .transpose()?
        .unwrap_or(total_slots as u32 - raid_disks);
    if raid_disks as usize + spare_devices as usize != total_slots {
        return Err(RaidError::Validation(
            "--raid-devices 加 --spare-devices 必须与成员槽位数量一致".into(),
        ));
    }
    if raid_disks < minimum {
        return Err(RaidError::Validation(format!(
            "{level_text} 至少需要 {minimum} 个活动设备"
        )));
    }
    if level == 10 && raid_disks % 2 != 0 {
        return Err(RaidError::Validation("RAID10 活动设备数必须为偶数".into()));
    }

    let layout = parse_layout(level, command.option("--layout"))?;
    if level == 10 {
        validate_raid10_layout(layout, raid_disks)?;
    }
    let chunk_size = parse_chunk(command.option("--chunk"), level)?;
    let requested_data_offset = command
        .option("--data-offset")
        .map(parse_size_sectors)
        .transpose()?;
    if requested_data_offset.is_some_and(|offset| offset < 24) {
        return Err(RaidError::Validation(
            "data-offset 至少需要 24 个扇区".into(),
        ));
    }
    let initial_recovery = persistent
        && !assume_clean
        && !command.is_flag("--force")
        && matches!(level, 4 | 5)
        && !device_names
            .iter()
            .take(raid_disks as usize)
            .any(|value| value.eq_ignore_ascii_case("missing"));
    let mut opened = BTreeMap::new();
    let mut members = Vec::with_capacity(total_slots);
    let mut warnings = Vec::new();
    for (slot, value) in device_names.iter().enumerate() {
        let recovery_spare = initial_recovery
            && !value.eq_ignore_ascii_case("missing")
            && slot + 1 == raid_disks as usize;
        let role = if recovery_spare {
            Some(ROLE_SPARE)
        } else if (slot as u32) < raid_disks {
            Some(slot as u16)
        } else {
            Some(ROLE_SPARE)
        };
        let member_flags = MemberFlags {
            writemostly: command
                .device_has_flag(value, "--writemostly")
                .then_some(true),
            failfast: command.device_has_flag(value, "--failfast").then_some(true),
        };
        members.push(NewMember {
            dev_number: if recovery_spare {
                total_slots as u32
            } else {
                slot as u32
            },
            role,
            device_uuid: *uuid::Uuid::new_v4().as_bytes(),
            devflags: member_flags.apply_devflags(0),
        });
        if value.eq_ignore_ascii_case("missing") {
            continue;
        }
        let path = device_path(value);
        let file = open_block(&path, true)?;
        let numbers = DeviceNumber::from_path(&path)?;
        let sectors = block_size_sectors(&file)?;
        // 上游 Create.c 在成员循环里逐设备 check_raid()，--force 只相当于跳过确认，告警照旧；
        // 本实现在拒绝覆盖时把同样的信息并入错误，所以只在真正继续时才输出两行告警。
        let existing = persistent
            .then(|| Superblock::read_from_file(&file, &path).ok())
            .flatten();
        if let Some(superblock) = existing {
            if !command.is_flag("--force") {
                return Err(RaidError::Validation(format!(
                    "{} 已有 md 超级块（{}）；如需覆盖请使用 --force",
                    path.display(),
                    raid_member_note(&superblock),
                )));
            }
            // 上游 Create.c:848：--run 且 --quiet 时连 check_raid() 告警都跳过。
            if advisory_visible(command) {
                warnings.push(raid_member_warning(&path, &superblock));
            }
        }
        opened.insert(
            slot,
            OpenMember {
                slot,
                path,
                file,
                numbers,
                sectors,
            },
        );
    }
    let smallest = opened
        .values()
        .map(|member| member.sectors)
        .min()
        .unwrap_or_default();
    let data_offset = requested_data_offset.unwrap_or_else(|| {
        opened
            .values()
            .next()
            .map(|member| default_data_offset(member.sectors, chunk_size))
            .unwrap_or(2048)
    });
    for member in opened.values() {
        if member.sectors <= data_offset {
            return Err(RaidError::Validation(format!(
                "{} 容量不足",
                member.path.display()
            )));
        }
    }
    let size = command
        .option("--size")
        .map(parse_size_sectors)
        .transpose()?
        .unwrap_or(smallest.saturating_sub(data_offset));
    if size == 0 || size > smallest.saturating_sub(data_offset) {
        return Err(RaidError::Validation(
            "请求的阵列容量超过最小成员可用空间".into(),
        ));
    }
    // 上游 Create.c:951/958 的大磁盘告警同样受 “runstop != 1 || verbose >= 0” 约束。
    if let Some(warning) = persistent
        .then(|| {
            largest_drive_warning(
                &opened
                    .values()
                    .map(|member| (member.path.clone(), member.sectors))
                    .collect::<Vec<_>>(),
                data_offset,
                chunk_size,
                level,
                size,
            )
        })
        .flatten()
        .filter(|_| advisory_visible(command))
    {
        warnings.push(warning);
    }
    let array_uuid = command
        .option("--uuid")
        .map(parse_uuid)
        .transpose()?
        .unwrap_or_else(|| *uuid::Uuid::new_v4().as_bytes());
    let array_label = command
        .option("--name")
        .map(str::to_string)
        .unwrap_or_else(|| default_array_label(&name));
    let base = Superblock::create(
        array_uuid,
        array_label,
        level,
        layout,
        size,
        chunk_size,
        raid_disks,
        total_slots,
        data_offset,
        &members,
    );
    let mut written = Vec::new();
    if command.is_flag("--test") {
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr: format!("{}raidman-mdadm: create test passed\n", warnings.concat()),
            exit_code: 0,
        });
    }
    for member in opened.values() {
        if persistent {
            let definition = &members[member.slot];
            let superblock = base.for_device(definition, member.sectors, base.events);
            superblock.write_to_file(&member.file)?;
            written.push((member.path.clone(), superblock.super_offset));
        }
    }

    let device_members: Vec<_> = opened
        .into_values()
        .map(|member| (member.slot, member.numbers))
        .collect();
    let nr_disks = device_members.len() as i32;
    let missing = total_slots - device_members.len();

    let array_path = ensure_md_device(&array)?;
    let file = open_block(&array_path, false)?;
    let result = (|| -> Result<()> {
        if persistent {
            set_array_info(&file, 1, 2)?;
        } else {
            set_array_info_full(
                &file,
                ArrayInfo {
                    major_version: 0,
                    minor_version: 0,
                    level,
                    size: size.min(i32::MAX as u64) as i32,
                    nr_disks,
                    raid_disks: raid_disks as i32,
                    not_persistent: 1,
                    layout: layout as i32,
                    chunk_size: chunk_size.saturating_mul(512) as i32,
                    ..ArrayInfo::default()
                },
            )?;
        }
        for (slot, numbers) in device_members {
            let role = members[slot].role.unwrap_or(ROLE_SPARE);
            let mut state = if role < raid_disks as u16 {
                DISK_ACTIVE | DISK_SYNC
            } else {
                0
            };
            let devflags = members[slot].devflags;
            if devflags & 0x01 != 0 {
                state |= DISK_WRITEMOSTLY;
            }
            if devflags & 0x02 != 0 {
                state |= DISK_FAILFAST;
            }
            add_new_disk(
                &file,
                KernelDiskInfo {
                    number: members[slot].dev_number as i32,
                    major: numbers.major as i32,
                    minor: numbers.minor as i32,
                    raid_disk: if role < raid_disks as u16 {
                        role as i32
                    } else {
                        -1
                    },
                    state,
                },
            )?;
        }
        if command.is_flag("--run") || missing == 0 {
            if command.is_flag("--readonly") {
                write_sysfs(&name, "array_state", "readonly")?;
            } else {
                run_array(&file)?;
                let _ = restart_array_rw(&file);
                if !persistent && !assume_clean && matches!(level, 1 | 4 | 5 | 6 | 10) {
                    write_sysfs(&name, "sync_action", "frozen")?;
                    write_sysfs(&name, "resync_start", "0")?;
                    write_sysfs(&name, "sync_action", "idle")?;
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = stop_array(&file, false);
        for (path, offset) in written {
            if let Ok(file) = open_block(&path, true) {
                let _ = Superblock::zero_from_file(&file, offset);
            }
        }
        return Err(error);
    }
    // 上游 Create.c:1313 用 pr_info 打印（stdout），Build.c:194 用 pr_err（stderr）且文案不同；
    // 两处都在 `c->verbose >= 0` 门槛内，--quiet 时整行不输出。
    let message = format!("mdadm: array {} ", array.display());
    let announce = verbosity(command) >= 0;
    Ok(CommandOutput {
        stdout: if persistent && announce {
            format!("{message}started.\n")
        } else {
            String::new()
        },
        stderr: if persistent {
            warnings.concat()
        } else if announce {
            format!("{message}built and started.\n{}", warnings.concat())
        } else {
            warnings.concat()
        },
        exit_code: 0,
    })
}

fn scan_devices() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/block") else {
        return paths;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("md")
            || name.starts_with("sr")
            || name.starts_with("ram")
            || name.starts_with("zram")
        {
            continue;
        }
        let path = PathBuf::from("/dev").join(&name);
        if path.exists() {
            paths.push(path);
        }
    }
    paths.sort();
    paths
}

#[derive(Clone)]
struct AssemblyMember {
    path: PathBuf,
    superblock: Superblock,
}

struct AssemblyPlan {
    array: PathBuf,
    members: Vec<AssemblyMember>,
    // --no-degraded 命中降级阵列时只为设备挂上成员而不 RUN_ARRAY。
    start: bool,
    // 启动判定与提示文本要用的在役数、设计盘数与备盘数。
    available: usize,
    raid_disks: u32,
    spares: usize,
}

/// 上游 enough() 的分级下限：raid1 一块就能读写，raid4/5 少一块校验盘、
/// raid6 少两块，raid10 折半，raid0/linear 必须齐全。
fn minimum_operable(level: i32, raid_disks: u32) -> usize {
    let disks = raid_disks as usize;
    match level {
        1 => 1,
        4 | 5 => disks.saturating_sub(1).max(1),
        6 => disks.saturating_sub(2).max(1),
        10 => disks / 2,
        _ => disks,
    }
}

fn select_assembly_members(
    mut members: Vec<AssemblyMember>,
    force: bool,
) -> Result<Vec<AssemblyMember>> {
    if members.is_empty() {
        return Err(RaidError::Validation("阵列没有可用的超级块".into()));
    }
    members.sort_by(|left, right| {
        right
            .superblock
            .events
            .cmp(&left.superblock.events)
            .then_with(|| left.path.cmp(&right.path))
    });
    if !force {
        let latest = members[0].superblock.events;
        members.retain(|member| member.superblock.events == latest);
    }

    let mut selected = Vec::new();
    let mut device_numbers: BTreeMap<u32, u64> = BTreeMap::new();
    let mut roles: BTreeMap<u16, (u64, PathBuf)> = BTreeMap::new();
    for member in members {
        let events = member.superblock.events;
        if let Some(selected_events) = device_numbers.get(&member.superblock.dev_number) {
            if *selected_events == events {
                return Err(RaidError::Validation(format!(
                    "{} 与其他成员的 dev_number {} 相同且事件数相同",
                    member.path.display(),
                    member.superblock.dev_number
                )));
            }
            continue;
        }
        device_numbers.insert(member.superblock.dev_number, events);

        let role = member.superblock.role();
        if role < member.superblock.raid_disks as u16 {
            if let Some((selected_events, selected_path)) = roles.get(&role) {
                if *selected_events == events {
                    return Err(RaidError::Validation(format!(
                        "{} 与 {} 争用 raid role {role} 且事件数相同",
                        member.path.display(),
                        selected_path.display()
                    )));
                }
                continue;
            }
            roles.insert(role, (events, member.path.clone()));
        }
        selected.push(member);
    }
    selected.sort_by(|left, right| {
        left.superblock
            .role()
            .cmp(&right.superblock.role())
            .then_with(|| left.superblock.dev_number.cmp(&right.superblock.dev_number))
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(selected)
}

fn validate_assembly_geometry(members: &[AssemblyMember]) -> Result<()> {
    let base = &members[0].superblock;
    if base.raid_disks == 0 {
        return Err(RaidError::InvalidSuperblock(
            "超级块中的 raid-devices 无效".into(),
        ));
    }
    if members.iter().any(|member| {
        member.superblock.level != base.level
            || member.superblock.layout != base.layout
            || member.superblock.size != base.size
            || member.superblock.chunksize != base.chunksize
            || member.superblock.raid_disks != base.raid_disks
            || member.superblock.data_offset != base.data_offset
    }) {
        return Err(RaidError::Validation(
            "成员超级块的阵列几何信息不一致".into(),
        ));
    }
    Ok(())
}

fn validate_assembly_roles(members: &[AssemblyMember]) -> Result<()> {
    let base = &members[0].superblock;
    let roles: BTreeSet<u16> = members
        .iter()
        .map(|member| member.superblock.role())
        .filter(|role| *role < base.raid_disks as u16)
        .collect();
    let enough = match base.level {
        0 | LEVEL_LINEAR | LEVEL_MULTIPATH => roles.len() as u32 == base.raid_disks,
        1 => !roles.is_empty(),
        4 | 5 => roles.len() as u32 >= base.raid_disks.saturating_sub(1),
        6 => roles.len() as u32 >= base.raid_disks.saturating_sub(2),
        10 => {
            let copies = ((base.layout & 0xff).max(1) as u32)
                .saturating_mul(((base.layout >> 8) & 0xff).max(1));
            let groups = base.raid_disks / copies.max(1);
            groups > 0
                && (0..groups).all(|group| {
                    (group * copies..(group + 1) * copies)
                        .any(|role| roles.contains(&(role as u16)))
                })
        }
        _ => false,
    };
    if !enough {
        return Err(RaidError::Validation(format!(
            "{} 可用成员不足，无法装配 raid-devices={}（找到 {} 个活动 role）",
            level_name(base.level),
            base.raid_disks,
            roles.len()
        )));
    }
    Ok(())
}

fn preferred_md_array_path(name: &str, occupied: &BTreeSet<String>) -> Option<PathBuf> {
    let minor_text = name
        .strip_prefix("md")
        .or_else(|| name.rsplit_once(':').map(|(_, minor)| minor));
    let minor = minor_text?.parse::<u8>().ok()?;
    let name = format!("md{minor}");
    if occupied.contains(&name) || md_array_is_active(&name) {
        return None;
    }
    Some(PathBuf::from(format!("/dev/{name}")))
}

fn next_md_array_path(occupied: &BTreeSet<String>) -> Result<PathBuf> {
    for minor in (0..=255).rev() {
        let name = format!("md{minor}");
        if !occupied.contains(&name) && !md_array_is_active(&name) {
            let device = PathBuf::from(format!("/dev/{name}"));
            if !device.exists()
                || fs::metadata(&device)
                    .is_ok_and(|metadata| metadata.file_type().is_block_device())
            {
                return Ok(device);
            }
        }
    }
    Err(RaidError::Validation("没有可用的 md 次设备号".into()))
}

fn assemble(command: &MdCommand) -> Result<CommandOutput> {
    let scan = command.is_flag("--scan");
    let incremental = command.mode == Some(Mode::Incremental);
    let scanning = scan || incremental;
    let force = command.is_flag("--force");
    let dry_run = command.is_flag("--test");
    let run = command.is_flag("--run") || scanning;
    let no_degraded = command.is_flag("--no-degraded");
    // 上游 Assemble.c：--no-degraded 只用于约束 --scan 的自动启动，单独使用直接拒绝。
    if no_degraded && !scanning {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: --no-degraded not meaningful without a --scan assembly.".into(),
        });
    }
    let readonly = command.is_flag("--readonly");
    if readonly && !run {
        return Err(RaidError::Usage(
            "--readonly 需要同时使用 --run 或 --scan".into(),
        ));
    }

    let requested_array = command.array().map(device_path);
    if scan && requested_array.is_some() {
        return Err(RaidError::Usage("--scan 不能与显式阵列设备路径组合".into()));
    }
    let mut candidates = if scanning || command.member_devices().is_empty() {
        let mut discovered = scan_devices();
        // 上游 --scan 装配把 mdadm.conf ARRAY 行的 devices= 并入候选清单：显式
        // 列出的成员可能位于常规扫描范围之外；不存在的路径按扫描语义忽略，
        // 重复路径由后续 canonicalize 去重处理。
        if scanning {
            discovered.extend(config_array_member_devices(command.option("--config")));
        }
        discovered
    } else {
        command
            .member_devices()
            .iter()
            .map(|value| device_path(value))
            .collect()
    };
    if let Some(array) = &requested_array {
        candidates.retain(|candidate| candidate != array);
    }

    let mut groups: BTreeMap<[u8; 16], Vec<AssemblyMember>> = BTreeMap::new();
    let mut seen_paths = BTreeSet::new();
    for path in candidates {
        let identity = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen_paths.insert(identity) {
            if !scanning {
                return Err(RaidError::Validation(format!(
                    "成员设备重复: {}",
                    path.display()
                )));
            }
            continue;
        }
        match Superblock::read(&path) {
            Ok(superblock) if superblock.checksum_valid() => {
                let group = groups.entry(superblock.array_uuid).or_default();
                // kpartx 映射与内核分区节点可能指向同一成员，扫描时按设备 UUID 去重。
                if scanning
                    && group.iter().any(|member: &AssemblyMember| {
                        member.superblock.device_uuid == superblock.device_uuid
                    })
                {
                    continue;
                }
                group.push(AssemblyMember { path, superblock });
            }
            Ok(_) => {
                if !scanning {
                    return Err(RaidError::InvalidSuperblock(format!(
                        "{} 的超级块校验失败",
                        path.display()
                    )));
                }
            }
            Err(error) => {
                if !scanning {
                    return Err(error);
                }
            }
        }
    }
    if groups.is_empty() {
        return Err(RaidError::Command {
            code: 1,
            stderr: "raidman-mdadm: no devices found for assembly".into(),
        });
    }

    let requested_uuid = command.option("--uuid").map(parse_uuid).transpose()?;
    if let Some(uuid) = requested_uuid {
        groups.retain(|candidate, _| *candidate == uuid);
        if groups.is_empty() {
            return Err(RaidError::Command {
                code: 1,
                stderr: "raidman-mdadm: no matching superblocks found".into(),
            });
        }
    } else if !scanning && groups.len() != 1 {
        return Err(RaidError::Validation(
            "指定设备属于多个阵列；请使用 --uuid 或 --scan".into(),
        ));
    }

    let active_arrays = discover_arrays();
    let mut occupied: BTreeSet<String> = active_arrays
        .iter()
        .map(|array| array.name.clone())
        .collect();
    let mut plans = Vec::new();
    let mut already_active = 0usize;
    for (array_uuid, members) in groups {
        if let Some(existing) = active_arrays
            .iter()
            .find(|array| parse_uuid(&array.uuid).ok() == Some(array_uuid))
        {
            if scanning {
                already_active += 1;
                continue;
            }
            return Err(RaidError::ArrayActive(existing.path.clone()));
        }
        let members = select_assembly_members(members, force)?;
        validate_assembly_geometry(&members)?;
        validate_assembly_roles(&members)?;

        let array = if let Some(array) = &requested_array {
            let name = md_name(array)?;
            if occupied.contains(&name) || md_array_is_active(&name) {
                return Err(RaidError::ArrayActive(format!(
                    "目标阵列设备 {} 已被占用",
                    array.display()
                )));
            }
            array.clone()
        } else if let Some(array) = members
            .first()
            .and_then(|member| preferred_md_array_path(&member.superblock.name, &occupied))
        {
            array
        } else {
            next_md_array_path(&occupied)?
        };
        let name = md_name(&array)?;
        occupied.insert(name);
        for member in &members {
            DeviceNumber::from_path(&member.path)?;
        }
        // --no-degraded：可用角色数少于 raid_disks 即降级，只装配不启动。
        let raid_disks = members
            .first()
            .map_or(0, |member| member.superblock.raid_disks);
        let available = members
            .iter()
            .filter(|member| member.superblock.role() < raid_disks as u16)
            .count();
        // 上游 Assemble.c 把 --no-degraded 存成 runstop=-1，只在“在役盘不够
        // 超级块里的 working_disks”或“低于该级别最低冗余”时拒绝启动：先
        // --fail/--remove 过一块盘的 raid1 仍会被 --scan 启动。
        let expected = members
            .iter()
            .map(|member| member.superblock.working_disks())
            .max()
            .unwrap_or(0);
        let level = members.first().map_or(-1, |member| member.superblock.level);
        let spares = members
            .iter()
            .filter(|member| {
                let role = member.superblock.role();
                role >= raid_disks as u16 && role != ROLE_FAULTY
            })
            .count();
        let start = !no_degraded
            || (available >= expected && available >= minimum_operable(level, raid_disks));
        plans.push(AssemblyPlan {
            array,
            members,
            start,
            available,
            raid_disks,
            spares,
        });
    }

    if plans.is_empty() {
        return Ok(success(format!("{already_active} 个阵列已经处于活动状态")));
    }
    if dry_run {
        return Ok(success(format!(
            "assembly test passed for {} array(s)",
            plans.len()
        )));
    }

    let mut configured = Vec::new();
    let mut messages = Vec::new();
    let result = (|| -> Result<()> {
        for plan in plans {
            let start = run && plan.start;
            // 下面会消费掉 plan.members，先把提示需要的计数取出来。
            let available = plan.available;
            let raid_disks = plan.raid_disks;
            let spares = plan.spares;
            let array = ensure_md_device(&plan.array)?;
            let name = md_name(&array)?;
            let file = open_block(&array, false)?;
            set_array_info(&file, 1, 2)?;
            for member in plan.members {
                let sb = member.superblock;
                let role = sb.role();
                let mut state = if role < sb.raid_disks as u16 {
                    DISK_ACTIVE | DISK_SYNC
                } else if role == ROLE_FAULTY {
                    DISK_FAULTY
                } else {
                    0
                };
                if sb.devflags & 0x01 != 0 {
                    state |= DISK_WRITEMOSTLY;
                }
                if sb.devflags & 0x02 != 0 {
                    state |= DISK_FAILFAST;
                }
                let numbers = DeviceNumber::from_path(&member.path)?;
                add_new_disk(
                    &file,
                    KernelDiskInfo {
                        number: sb.dev_number as i32,
                        major: numbers.major as i32,
                        minor: numbers.minor as i32,
                        raid_disk: if role < sb.raid_disks as u16 {
                            role as i32
                        } else {
                            -1
                        },
                        state,
                    },
                )?;
            }
            if start {
                if readonly {
                    write_sysfs(&name, "array_state", "readonly")?;
                }
                run_array(&file)?;
                if !readonly {
                    let _ = restart_array_rw(&file);
                }
            }
            configured.push(array.clone());
            // 上游 Assemble.c:1213 的 “has been started with N drives.” 受 `verbose >= 0`
            // 门槛；而 --no-degraded 的 “but not started.” 分支（Assemble.c:1304）不受约束。
            let line = if start {
                // 上游 Assemble.c:1214-1230：“/dev/md124 has been started with 2 drives.”，
                // 降级时补 (out of N)，有备盘时补 and N spare(s)。
                let mut line = format!(
                    "mdadm: {} has been started with {} drive{}",
                    array.display(),
                    available,
                    if available == 1 { "" } else { "s" }
                );
                if available < raid_disks as usize {
                    let _ = write!(line, " (out of {raid_disks})");
                }
                if spares > 0 {
                    let _ = write!(
                        line,
                        " and {} spare{}",
                        spares,
                        if spares == 1 { "" } else { "s" }
                    );
                }
                line.push_str(".\n");
                line
            } else {
                // 上游原文：“assembled from N drive(s) (out of M), but not started.”
                let plural = if available == 1 { "" } else { "s" };
                format!(
                    "mdadm: {} assembled from {} drive{} (out of {}), but not started.\n",
                    array.display(),
                    available,
                    plural,
                    raid_disks
                )
            };
            if !start || verbosity(command) >= 0 {
                messages.push(line);
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        for array in configured {
            if let Ok(file) = open_block(&array, false) {
                let _ = stop_array(&file, false);
            }
        }
        return Err(error);
    }
    Ok(CommandOutput {
        stdout: String::new(),
        stderr: messages.concat(),
        exit_code: 0,
    })
}

/// 上游 mdadm.c 的 verbose 计数：短选项按字符逐个累加（-vv 即为 2），长选项按出现次数。
/// --scan 只有在 verbose < 2 时才隐式启用 --brief（mdadm.c:1376）。
fn verbose_level(command: &MdCommand) -> u32 {
    let mut level = 0u32;
    for argument in &command.raw {
        if argument == "--" {
            break;
        }
        if let Some(long) = argument.strip_prefix("--") {
            if long.split('=').next() == Some("verbose") {
                level += 1;
            }
        } else if argument.starts_with('-') && argument.len() > 1 {
            level += argument.chars().filter(|char| *char == 'v').count() as u32;
        }
    }
    level
}

/// 上游 mdadm.c:1376：--scan 且 verbose < 2 时隐含 --brief，所以 --examine --scan
/// 和 --detail --scan 默认输出的是 mdadm.conf 的 ARRAY 行而不是完整 dump；
/// --assemble 完全不读 c.brief，因此不受该推论影响。
fn brief_requested(command: &MdCommand) -> bool {
    command.is_flag("--brief") || (command.is_flag("--scan") && verbose_level(command) < 2)
}

/// 上游 mdadm.c 的 --quiet/-q 计数：与 -v 一样逐个累加，最终 c.verbose 可以为负。
fn quiet_level(command: &MdCommand) -> u32 {
    let mut level = 0u32;
    for argument in &command.raw {
        if argument == "--" {
            break;
        }
        if let Some(long) = argument.strip_prefix("--") {
            if long.split('=').next() == Some("quiet") {
                level += 1;
            }
        } else if argument.starts_with('-') && argument.len() > 1 {
            level += argument.chars().filter(|char| *char == 'q').count() as u32;
        }
    }
    level
}

/// 上游把 -v 与 -q 合成单一 verbosity：Create/Build/Assemble/Manage/Grow 的常规提示
/// （“array … started.”、“added …”、“level of … changed”、各类告警）统一门槛为
/// `c->verbose >= 0`，额外细节为 `> 0`；因此 --quiet 会把这些提示行整体压掉。
fn verbosity(command: &MdCommand) -> i32 {
    verbose_level(command) as i32 - quiet_level(command) as i32
}

/// 上游 “runstop != 1 || verbose >= 0” 的门槛：--run 搭配 --quiet 时连 check_raid()
/// 和大磁盘告警都整段跳过（Create.c:848/951/958）。
fn advisory_visible(command: &MdCommand) -> bool {
    !command.is_flag("--run") || verbosity(command) >= 0
}

fn examine(command: &MdCommand) -> Result<CommandOutput> {
    let scanning = command.is_flag("--scan");
    let devices: Vec<PathBuf> = if scanning {
        scan_devices()
    } else {
        command
            .member_devices()
            .iter()
            .map(|value| device_path(value))
            .collect()
    };
    if brief_requested(command) {
        return examine_brief(&devices, scanning, verbosity(command) > 0);
    }
    let mut output = String::new();
    let mut errors = String::new();
    for path in devices {
        match Superblock::read(&path) {
            Ok(superblock) => {
                if command.is_flag("--export") {
                    output.push_str(&superblock.examine_export_output());
                } else {
                    output.push_str(&superblock.examine_output(&path)?);
                }
            }
            // 1.x 读不到时再试 0.90：上游 Examine() 通过 super_by_fd() 遍历所有
            // supertype，0.90 阵列同样能完整输出。
            Err(_) => match Super0::read(&path) {
                Ok(superblock) => {
                    if command.is_flag("--export") {
                        output.push_str(&superblock.examine_export_output());
                    } else {
                        output.push_str(&superblock.format_examine(&path));
                    }
                }
                Err(_) if command.is_flag("--scan") => continue,
                // 上游 Examine() 逐设备处理：打不开和读不到超级块都只记错并继续输出
                // 其它设备，最后以退出码 1 结束，不会中断整批检查。
                Err(_) => {
                    errors.push_str(&format!("mdadm: {reason}\n", reason = examine_error(&path)));
                }
            },
        }
    }
    Ok(CommandOutput {
        stdout: output,
        exit_code: if errors.is_empty() { 0 } else { 1 },
        stderr: errors,
    })
}

/// 上游 Examine() 对单设备失败的两种文案：设备打不开 vs 读不到有效超级块。
fn examine_error(path: &Path) -> String {
    match fs::metadata(path) {
        Err(error) => format!(
            "cannot open {}: {}",
            path.display(),
            error.to_string().replace(
                "No such file or directory (os error 2)",
                "No such file or directory"
            )
        ),
        Ok(_) => format!("No md superblock detected on {}.", path.display()),
    }
}

// 上游 Examine() 的 brief 模式：同一阵列（array_uuid 相同）的多个设备聚合成一行，
// 无超级块或超级块无效时完全静默且不置错（只有设备打不开才报 cannot open）；
// 聚合链表为头插，因此输出顺序与发现顺序相反。
fn examine_brief(devices: &[PathBuf], scanning: bool, verbose: bool) -> Result<CommandOutput> {
    let mut groups: Vec<BriefExamineGroup> = Vec::new();
    for path in devices {
        if fs::metadata(path).is_err() && !scanning {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: cannot open {}: No such file or directory",
                    path.display()
                ),
            });
        }
        let Ok(superblock) = Superblock::read(path) else {
            continue;
        };
        let spare = usize::from(superblock.role() >= superblock.raid_disks as u16);
        match groups
            .iter_mut()
            .find(|group| group.superblock.array_uuid == superblock.array_uuid)
        {
            Some(group) => {
                group.spares += spare;
                group.devices.push(path.display().to_string());
            }
            None => groups.push(BriefExamineGroup {
                superblock,
                spares: spare,
                devices: vec![path.display().to_string()],
            }),
        }
    }
    let mut output = String::new();
    for group in groups.into_iter().rev() {
        output.push_str(&brief_examine_line(&group, verbose));
    }
    Ok(CommandOutput::success(output))
}

fn kernel_members(file: &File, name: &str) -> Vec<KernelMember> {
    let mut paths: BTreeMap<(u32, u32), (Option<PathBuf>, Option<PathBuf>)> = BTreeMap::new();
    let directory = Path::new("/sys/block").join(name).join("md");
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if !file_name.starts_with("dev-") {
                continue;
            }
            let target = fs::canonicalize(entry.path().join("block")).ok();
            let numbers = fs::read_to_string(entry.path().join("dev"))
                .ok()
                .and_then(|value| parse_sysfs_device_number(value.trim()))
                .or_else(|| {
                    entry
                        .file_name()
                        .to_str()
                        .and_then(|name| name.strip_prefix("dev-"))
                        .and_then(parse_sysfs_device_number)
                })
                .or_else(|| {
                    target
                        .as_ref()
                        .and_then(|target| fs::read_to_string(target.join("dev")).ok())
                        .and_then(|value| parse_sysfs_device_number(value.trim()))
                })
                .or_else(|| {
                    target
                        .as_ref()
                        .and_then(|target| target.file_name())
                        .and_then(|name| name.to_str())
                        .and_then(|name| {
                            DeviceNumber::from_path(&Path::new("/dev").join(name)).ok()
                        })
                });
            let Some(numbers) = numbers.filter(|numbers| numbers.major != 0 || numbers.minor != 0)
            else {
                continue;
            };
            let path = target
                .as_ref()
                .and_then(|target| target.file_name())
                .and_then(|name| name.to_str())
                .map(|name| PathBuf::from("/dev").join(name))
                .filter(|path| path.exists());
            paths.insert((numbers.major, numbers.minor), (path, Some(entry.path())));
        }
    }
    let mut members = Vec::new();
    // 早停护栏：sysfs 的 dev-* 目录与 GET_DISK_INFO 枚举的是同一组已挂载 rdev，所以
    // “已找到的成员数量等于 sysfs 成员数量且每个都能匹配”时剩余槽位必然为空。
    // 空槽位的 GET_DISK_INFO 返回 EINVAL，VM 实测 1024 次全量探测要 14ms，而 grow 会
    // 调用两次（初始几何 + 加盘后），是 rgrow 相对上游 0.07s 的主要残余开销。
    // sysfs 枚举为空、或出现匹配不上的成员时退回全量扫描，行为保持不变。
    // 快照竞态（先读 sysfs 再扫槽位）与上游 sysfs_read(GET_DEVS) 同等：同进程的加盘
    // 走 manage/grow 共用的 ArrayLock，第三方工具在 grow 期间改几何不在保证范围。
    let expected = paths.len();
    let mut unmatched = false;
    let mut number = 0;
    while number < 1024 {
        number += 1;
        let Ok(disk) = get_disk_info(file, number - 1) else {
            continue;
        };
        if disk.major == 0 && disk.minor == 0 {
            continue;
        }
        let (path, sysfs) = paths
            .get(&(disk.major as u32, disk.minor as u32))
            .cloned()
            .unwrap_or((None, None));
        unmatched |= sysfs.is_none();
        members.push(KernelMember { disk, path, sysfs });
        if slot_scan_can_stop_early(expected, unmatched, members.len()) {
            break;
        }
    }
    members.sort_by_key(|member| (member.disk.raid_disk, member.disk.number));
    members
}

// 槽位扫描的早停判定：只有 sysfs 给出了非空成员数、逐个都能对上、且数量已齐时才停。
// 任一条件不满足就退回 0..1024 全量扫描，保持原行为。
fn slot_scan_can_stop_early(expected: usize, unmatched: bool, found: usize) -> bool {
    expected > 0 && !unmatched && found == expected
}

fn available_raid_roles(info: &ArrayInfo, members: &[KernelMember]) -> BTreeSet<i32> {
    members
        .iter()
        .filter(|member| {
            member.disk.state & (DISK_ACTIVE | DISK_SYNC) == (DISK_ACTIVE | DISK_SYNC)
                && member.disk.state & DISK_FAULTY == 0
                && member.disk.raid_disk >= 0
                && member.disk.raid_disk < info.raid_disks
        })
        .map(|member| member.disk.raid_disk)
        .collect()
}

fn array_has_enough_members(info: &ArrayInfo, members: &[KernelMember]) -> bool {
    let raid_disks = info.raid_disks.max(0) as u32;
    if raid_disks == 0 {
        return true;
    }
    let available = available_raid_roles(info, members);
    let enough = match info.level {
        0 | LEVEL_LINEAR | LEVEL_MULTIPATH => available.len() as u32 == raid_disks,
        1 => !available.is_empty(),
        4 | 5 => available.len() as u32 >= raid_disks.saturating_sub(1),
        6 => available.len() as u32 >= raid_disks.saturating_sub(2),
        10 => {
            let copies = ((info.layout.max(0) as u32 & 0xff).max(1)
                * ((info.layout.max(0) as u32 >> 8) & 0xff).max(1))
            .max(1);
            let groups = raid_disks / copies;
            let ready_groups = (0..groups)
                .filter(|group| {
                    (group * copies..(group + 1) * copies)
                        .any(|role| available.contains(&(role as i32)))
                })
                .count() as u32;
            ready_groups == groups
        }
        _ => available.len() as u32 == raid_disks,
    };
    enough
}

fn detail_health_code(info: &ArrayInfo, members: &[KernelMember]) -> i32 {
    let available = available_raid_roles(info, members);
    let complete = (0..info.raid_disks.max(0)).all(|role| available.contains(&role));
    if complete {
        0
    } else if array_has_enough_members(info, members) {
        1
    } else {
        2
    }
}

// 上游 Detail.c 的两组 sync_action 文案：状态行后缀与进度行标题同序。
const SYNC_LABELS: [&str; 4] = ["Rebuild", "Resync", "Reshape", "Check"];
const SYNC_SUFFIX: [&str; 4] = [", recovering", ", resyncing", ", reshaping", ", checking"];

fn detail_state(info: &ArrayInfo, name: &str, health: i32, sync: SyncProgress) -> String {
    // 上游 arrayst：MD_SB_CLEAN 置位时非 raid0/linear 直接写 "clean"，其余情况写
    // "active"；只有 raid0/linear 才去 sysfs 取 array_state 文本。
    let mut state = if info.state & SB_CLEAN != 0 {
        if info.level == 0 || info.level == LEVEL_LINEAR {
            read_sysfs(name, "array_state")
                .unwrap_or_else(|| "active".into())
                .split_whitespace()
                .next()
                .unwrap_or("active")
                .to_string()
        } else {
            "clean".to_string()
        }
    } else {
        "active".to_string()
    };
    if health == 2 {
        state.push_str(", FAILED");
    } else if health == 1 {
        state.push_str(", degraded");
    }
    // 上游只看 mdstat 的同步条目：条目不存在或没有同步时都不加后缀。
    if let Some(index) = sync.action() {
        state.push_str(SYNC_SUFFIX[index]);
    }
    match sync {
        SyncProgress::Delayed(_) => state.push_str(" (DELAYED)"),
        SyncProgress::Pending(_) => state.push_str(" (PENDING)"),
        SyncProgress::Remote(_) => state.push_str(" (REMOTE)"),
        _ => {}
    }
    state
}

fn detail_bitmap(file: &File, name: &str, info: &ArrayInfo) -> Option<String> {
    // 上游 Detail.c 的顺序：先 GET_BITMAP_FILE 拿外部位图路径，再按 array.state 的
    // CLUSTERED / BITMAP_PRESENT 位打印 Internal(Clustered)/Internal。sysfs
    // bitmap/location 对内部位图会返回“+8”“-16”这类偏移值（内核 6.x/7.x 实测），
    // 直接当文案打印就与上游不一致，因此只在上游认识的词上做兜底判定。
    if let Some(path) = bitmap_file(file) {
        return Some(path);
    }
    if info.state & SB_CLUSTERED != 0 {
        return Some("Internal(Clustered)".into());
    }
    if info.state & SB_BITMAP_PRESENT != 0 {
        return Some("Internal".into());
    }
    match read_sysfs(name, "bitmap/location")
        .unwrap_or_default()
        .as_str()
    {
        "none" | "" | "file" | "external" => None,
        "internal" => Some("Internal".into()),
        other => {
            let numeric = other
                .trim_start_matches(['+', '-'])
                .chars()
                .all(|character| character.is_ascii_digit());
            numeric.then(|| "Internal".to_string())
        }
    }
}

/// 上游 mdstat_read() 给出的同步进度：resync 索引与 Detail.c 的 sync_action[] 同序
/// （0=rebuild/recovery/repair、1=resync、2=reshape、3=check），百分比取整数部分；
/// PENDING/DELAYED/REMOTE 只影响 State 行后缀而不打印进度行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncProgress {
    Idle,
    Pending(usize),
    Delayed(usize),
    Remote(usize),
    Running(usize, i64),
}

impl SyncProgress {
    fn action(self) -> Option<usize> {
        match self {
            SyncProgress::Running(index, _) => Some(index),
            SyncProgress::Pending(index) => Some(index),
            SyncProgress::Delayed(index) => Some(index),
            SyncProgress::Remote(index) => Some(index),
            SyncProgress::Idle => None,
        }
    }

    fn percent(self) -> i64 {
        match self {
            SyncProgress::Running(_, percent) => percent,
            _ => -1,
        }
    }
}

fn mdstat_sync(devnm: &str) -> SyncProgress {
    let Ok(text) = fs::read_to_string("/proc/mdstat") else {
        return SyncProgress::Idle;
    };
    let mut entry: Vec<&str> = Vec::new();
    for line in text.lines() {
        if entry.is_empty() {
            if let Some(rest) = line.strip_prefix(devnm) {
                if rest.starts_with(" :") {
                    entry.push(line);
                }
            }
            continue;
        }
        if line.starts_with(' ') {
            entry.push(line);
        } else {
            break;
        }
    }
    let mut index = 0;
    for line in entry {
        let mut seen = false;
        for word in line.split_whitespace() {
            let word = word.trim_start_matches(['[', ']']);
            let head = word.split('=').next().unwrap_or(word);
            let found = match head {
                "rebuild" | "recover" | "recovery" | "repair" => 0,
                "resync" => 1,
                "reshape" => 2,
                "check" => 3,
                _ => continue,
            };
            index = found;
            seen = true;
            match word.split('=').nth(1) {
                Some("DELAYED") => return SyncProgress::Delayed(index),
                Some("PENDING") => return SyncProgress::Pending(index),
                Some("REMOTE") => return SyncProgress::Remote(index),
                _ => {}
            }
        }
        if !seen {
            continue;
        }
        for word in line.split_whitespace() {
            if !word.ends_with('%') || !word.starts_with(char::is_numeric) {
                continue;
            }
            // 上游是 atoi(eq+1)/atoi(w)：小数部分直接截断。
            let integer: String = word.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(percent) = integer.parse::<i64>() {
                return SyncProgress::Running(index, percent);
            }
        }
    }
    SyncProgress::Idle
}

fn export_device_key(sys_name: &str) -> String {
    sys_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// 上游 sysfs.c 对 metadata_version 的解析结果（sra->array.major_version + text_version）：
/// "none"/"unknown" 表示 --build 出来的非持久阵列（major=-1、文本为空），
/// "external:xxx" 取后缀作为文本版本，其余按 "%d.%d" 读取主版本号。
/// Detail.c 的 Version / Preferred Minor / Persistence / MD_METADATA 四处都以此为准，
/// 而不是 GET_ARRAY_INFO 的 ioctl 值。
fn parse_metadata_version(value: &str) -> (i32, String) {
    let value = value.trim();
    if value == "none" || value == "unknown" {
        return (-1, String::new());
    }
    if let Some(rest) = value.strip_prefix("external:") {
        return (-1, rest.to_string());
    }
    let major = value
        .split('.')
        .next()
        .unwrap_or_default()
        .parse::<i32>()
        .unwrap_or(-1);
    (major, value.to_string())
}

fn format_detail_export(
    name: &str,
    info: &ArrayInfo,
    superblock: Option<&Superblock>,
    super0: Option<&Super0>,
) -> String {
    let mut output = String::new();
    use std::fmt::Write;
    // 上游 Detail.c 的 export 分支：没有超级块时不输出 MD_UUID/MD_NAME，成员清单
    // 用 sysfs 的 dev-* 目录名做键名（MD_DEVICE_dev_loop13_*）。
    writeln!(output, "MD_LEVEL={}", level_name(info.level)).ok();
    let devices = if info.raid_disks > 0 {
        info.raid_disks
    } else {
        info.nr_disks.max(0)
    };
    writeln!(output, "MD_DEVICES={devices}").ok();
    let sra = read_sysfs(name, "metadata_version").map(|value| parse_metadata_version(&value));
    match &sra {
        Some((major, text)) if *major < 0 => writeln!(output, "MD_METADATA={text}").ok(),
        _ => writeln!(
            output,
            "MD_METADATA={}.{}",
            info.major_version, info.minor_version
        )
        .ok(),
    };
    if let Some(superblock) = superblock {
        writeln!(output, "MD_UUID={}", superblock.uuid_string()).ok();
        let len = superblock
            .name
            .find(['\n', '\0'])
            .unwrap_or(superblock.name.len());
        if len > 0 {
            writeln!(output, "MD_NAME={}", &superblock.name[..len]).ok();
        }
    } else if let Some(super0) = super0 {
        // super0 没有 export_detail_super，上游对 0.90 只输出 MD_UUID，不带 MD_NAME。
        writeln!(output, "MD_UUID={}", super0.uuid_string()).ok();
    }
    for (sys_name, path, slot) in sysfs_dev_members(name) {
        let key = export_device_key(&sys_name);
        let role = if slot >= 0 {
            slot.to_string()
        } else {
            "spare".to_string()
        };
        writeln!(output, "MD_DEVICE_{key}_ROLE={role}").ok();
        if let Some(path) = path {
            writeln!(output, "MD_DEVICE_{key}_DEV={}", path.display()).ok();
        }
    }
    output
}

/// 上游 Detail.c 的成员状态词：逐个位判断、逐个词输出，每个词自带前导空格；
/// raid10 near 布局且能整除时追加 set-X；全零状态才判为 spare/rebuilding。
fn member_state_words(disk: &KernelDiskInfo, raid_disks: i32, level: i32, layout: i32) -> String {
    let mut words = String::new();
    if disk.state & DISK_FAULTY != 0 {
        words.push_str(" faulty");
    }
    if disk.state & DISK_ACTIVE != 0 {
        words.push_str(" active");
    }
    if disk.state & DISK_SYNC != 0 {
        words.push_str(" sync");
        if level == 10 && (layout & !0x1FFFF) == 0 {
            let copies = (layout & 0xff) * ((layout >> 8) & 0xff);
            if copies > 0 && copies <= 26 && ((layout >> 8) & 0xff) == 1 && raid_disks % copies == 0
            {
                let set = disk.raid_disk.rem_euclid(copies);
                words.push_str(&format!(" set-{}", (b'A' + set as u8) as char));
            }
        }
    }
    if disk.state & DISK_REMOVED != 0 {
        words.push_str(" removed");
    }
    if disk.state & DISK_WRITEMOSTLY != 0 {
        words.push_str(" writemostly");
    }
    if disk.state & DISK_FAILFAST != 0 {
        words.push_str(" failfast");
    }
    if disk.state & DISK_JOURNAL != 0 {
        words.push_str(" journal");
    }
    if disk.state & (DISK_ACTIVE | DISK_SYNC | DISK_REMOVED | DISK_FAULTY | DISK_JOURNAL) == 0 {
        words.push_str(" spare");
        if disk.raid_disk >= 0 && disk.raid_disk < raid_disks {
            words.push_str(" rebuilding");
        }
    }
    words
}

/// 上游 Detail.c 的 disks[] 表：每个 raid_disk 占两个槽（主用/替换），空槽保留
/// REMOVED 哨兵以输出 removed 行，其余成员（spare/journal）按 ioctl 编号顺序追加。
fn detail_disk_slots(
    info: &ArrayInfo,
    members: &[KernelMember],
) -> Vec<(KernelDiskInfo, Option<PathBuf>)> {
    let raid_disks = info.raid_disks.max(0) as usize;
    let mut rows: Vec<(KernelDiskInfo, Option<PathBuf>)> = (0..raid_disks * 2)
        .map(|index| {
            (
                KernelDiskInfo {
                    number: -1,
                    major: 0,
                    minor: 0,
                    raid_disk: (index / 2) as i32,
                    state: DISK_REMOVED,
                },
                None,
            )
        })
        .collect();
    let mut ordered: Vec<&KernelMember> = members.iter().collect();
    ordered.sort_by_key(|member| member.disk.number);
    for member in ordered {
        let disk = member.disk;
        let journal = disk.state & DISK_JOURNAL != 0;
        let slot = if !journal && disk.raid_disk >= 0 && disk.raid_disk < info.raid_disks {
            let primary = (disk.raid_disk as usize) * 2;
            if rows[primary].0.state == DISK_REMOVED {
                Some(primary)
            } else if rows[primary + 1].0.state == DISK_REMOVED {
                Some(primary + 1)
            } else {
                None
            }
        } else {
            None
        };
        match slot {
            Some(index) => rows[index] = (disk, member.path.clone()),
            None => rows.push((disk, member.path.clone())),
        }
    }
    rows
}

fn write_detail_member(
    output: &mut String,
    disk: &KernelDiskInfo,
    path: Option<&Path>,
    info: &ArrayInfo,
) {
    use std::fmt::Write;
    let raid_disks = info.raid_disks.max(0);
    // 四种前缀变体都是 39 列宽，状态词各自带前导空格，设备名再跟三个空格。
    let mut line = if disk.number < 0 && disk.raid_disk < 0 {
        format!(
            "       -   {:>5}    {:>5}        -     ",
            disk.major, disk.minor
        )
    } else if disk.raid_disk < 0 || disk.state & DISK_JOURNAL != 0 {
        format!(
            "   {:>5}   {:>5}    {:>5}        -     ",
            disk.number, disk.major, disk.minor
        )
    } else if disk.number < 0 {
        format!(
            "       -   {:>5}    {:>5}    {:>5}     ",
            disk.major, disk.minor, disk.raid_disk
        )
    } else {
        format!(
            "   {:>5}   {:>5}    {:>5}    {:>5}     ",
            disk.number, disk.major, disk.minor, disk.raid_disk
        )
    };
    line.push_str(&member_state_words(
        disk,
        raid_disks,
        info.level,
        info.layout.max(0),
    ));
    match path {
        Some(path) => {
            let _ = write!(line, "   {}", path.display());
        }
        None if disk.major != 0 || disk.minor != 0 => line.push_str("   missing"),
        None => {}
    }
    line.push('\n');
    output.push_str(&line);
}

fn format_detail(path: &Path, export: bool, brief: bool, verbose: bool) -> Result<(String, i32)> {
    let name = md_name(path)?;
    let file = open_block_readonly(path)?;
    let info = get_array_info(&file)?;
    let members = kernel_members(&file, &name);
    let member_superblock = members.iter().find_map(|member| {
        member
            .path
            .as_ref()
            .and_then(|path| Superblock::read(path).ok())
    });
    // 1.x 超级块读不到时再试 0.90：上游 super_by_fd() 按 metadata_version 选中
    // super0 后从首个在役成员盘加载，detail 的 UUID/Events 都来自盘上超级块。
    let member_super0 = if member_superblock.is_none() {
        members.iter().find_map(|member| {
            member
                .path
                .as_ref()
                .and_then(|path| Super0::read(path).ok())
        })
    } else {
        None
    };
    let health = detail_health_code(&info, &members);
    let uuid = member_superblock
        .as_ref()
        .map(Superblock::uuid_string)
        .or_else(|| member_super0.as_ref().map(Super0::uuid_string))
        .or_else(|| {
            read_sysfs(&name, "uuid")
                .and_then(|value| parse_uuid(&value).ok())
                .map(|bytes| format_uuid(&bytes))
        })
        .unwrap_or_default();
    if export {
        return Ok((
            format_detail_export(
                &name,
                &info,
                member_superblock.as_ref(),
                member_super0.as_ref(),
            ),
            health,
        ));
    }
    if brief {
        let spares = members
            .iter()
            .filter(|member| member.disk.state == 0)
            .count();
        let devices: Vec<String> = members
            .iter()
            .filter_map(|member| member.path.as_ref().map(|path| path.display().to_string()))
            .collect();
        let inactive = detail_state_is_inactive(read_sysfs(&name, "array_state").as_deref());
        return Ok((
            brief_detail_line(
                inactive,
                &path.display().to_string(),
                &info,
                &devices,
                spares,
                &uuid,
                verbose,
            ),
            health,
        ));
    }
    let bitmap = detail_bitmap(&file, &name, &info);
    let sync = mdstat_sync(&name);
    let array_bytes = md_size_bytes(&file);
    let state = detail_state(&info, &name, health, sync);
    let mut output = String::new();
    use std::fmt::Write;
    // 上游 Detail.c 的 Version/Preferred Minor/Persistence 均以 sysfs metadata_version
    // 为准：--build 的非持久阵列该文件内容为 "none"，于是版本号留空、后两行整体省略。
    let sra = read_sysfs(&name, "metadata_version").map(|value| parse_metadata_version(&value));
    let sra_major = sra.as_ref().map_or(info.major_version, |(major, _)| *major);
    writeln!(output, "{}:", path.display()).ok();
    match &sra {
        Some((major, text)) if *major < 0 => writeln!(output, "           Version : {text}").ok(),
        _ => writeln!(
            output,
            "           Version : {}.{}",
            info.major_version, info.minor_version
        )
        .ok(),
    };
    // Creation/Update Time 上游取 GET_ARRAY_INFO 的内核时间戳，为 0 时整行省略。
    if info.ctime != 0 {
        writeln!(
            output,
            "     Creation Time : {}",
            format_time(info.ctime as u64)
        )
        .ok();
    }
    writeln!(output, "        Raid Level : {}", level_name(info.level)).ok();
    if array_bytes != 0 {
        writeln!(
            output,
            "        Array Size : {}{}",
            array_bytes / 1024,
            human_size(array_bytes as i64)
        )
        .ok();
    }
    if info.level >= 1 {
        // 非 0.90 且阵列超出 ioctl 32 位 size 能表达的范围（或内核没填 size）时，
        // 上游改用 sysfs component_size（KB）；否则直接用 ioctl 的每成员可用 KB。
        let component = if info.major_version != 0 && (array_bytes >= 0xFFFF_FFFF || info.size == 0)
        {
            read_sysfs(&name, "component_size")
                .and_then(|value| value.trim().parse::<i64>().ok())
                .filter(|kib| *kib > 0)
        } else {
            Some(info.size as i64)
        };
        match component {
            Some(kib) => writeln!(
                output,
                "     Used Dev Size : {kib}{}",
                human_size(kib.saturating_mul(1024))
            )
            .ok(),
            None => writeln!(output, "     Used Dev Size : unknown").ok(),
        };
    }
    if info.raid_disks > 0 {
        writeln!(output, "      Raid Devices : {}", info.raid_disks).ok();
    }
    writeln!(output, "     Total Devices : {}", info.nr_disks.max(0)).ok();
    if sra_major == 0 {
        writeln!(output, "   Preferred Minor : {}", info.md_minor).ok();
    }
    if sra.is_none() || sra_major >= 0 {
        writeln!(
            output,
            "       Persistence : Superblock is {}persistent",
            if info.not_persistent != 0 { "not " } else { "" }
        )
        .ok();
    }
    writeln!(output).ok();
    if let Some(bitmap) = bitmap {
        writeln!(output, "     Intent Bitmap : {bitmap}\n").ok();
    }
    if info.utime != 0 {
        writeln!(
            output,
            "       Update Time : {}",
            format_time(info.utime as u64)
        )
        .ok();
    }
    if info.raid_disks > 0 {
        // 块设备大小读不到说明阵列尚未启动，上游追加 ", Not Started"。
        let not_started = if array_bytes == 0 {
            ", Not Started"
        } else {
            ""
        };
        writeln!(output, "             State : {state}{not_started} ").ok();
        writeln!(output, "    Active Devices : {}", info.active_disks.max(0)).ok();
        if info.working_disks > 0 {
            writeln!(output, "   Working Devices : {}", info.working_disks).ok();
        }
        writeln!(output, "    Failed Devices : {}", info.failed_disks.max(0)).ok();
        // 上游 external 阵列（metadata=imsm/ddf 容器，major=-1 minor=-2）没有
        // Spare Devices 行；标签本身是 5 空格，与其它统计行的 6 空格不同。
        if !(info.major_version == -1 && info.minor_version == -2) {
            writeln!(output, "     Spare Devices : {}", info.spare_disks.max(0)).ok();
        }
    }
    writeln!(output).ok();
    if matches!(info.level, 5 | 6) || (info.level == 0 && info.layout != 0) || info.level == 10 {
        write!(output, "            Layout :").ok();
        output.push_str(&layout_text(info.level, info.layout.max(0) as u32));
        writeln!(output).ok();
    }
    match info.level {
        0 | 4 | 5 | 6 | 10 => {
            if info.chunk_size > 0 {
                writeln!(output, "        Chunk Size : {}K\n", info.chunk_size / 1024).ok();
            }
        }
        LEVEL_LINEAR => {
            writeln!(output, "          Rounding : {}K\n", info.chunk_size / 1024).ok();
        }
        _ => {}
    }
    if info.raid_disks > 0 {
        if let Some(policy) = read_sysfs(&name, "consistency_policy") {
            writeln!(output, "Consistency Policy : {policy}\n").ok();
        }
    }
    if sync.percent() >= 0 {
        let index = sync.action().unwrap_or(0);
        writeln!(
            output,
            "    {:>7} Status : {}% complete",
            SYNC_LABELS[index],
            sync.percent()
        )
        .ok();
    }
    if let Some(sb) = member_superblock.as_ref().filter(|sb| sb.reshape_active()) {
        if sb.delta_disks != 0 {
            writeln!(
                output,
                "     Delta Devices : {}, ({}->{})",
                sb.delta_disks,
                info.raid_disks - sb.delta_disks,
                info.raid_disks
            )
            .ok();
        }
        if sb.new_level != info.level {
            writeln!(output, "         New Level : {}", level_name(sb.new_level)).ok();
        }
        if sb.new_level != info.level || sb.new_layout != info.layout.max(0) as u32 {
            if matches!(sb.new_level, 5 | 6) {
                writeln!(
                    output,
                    "        New Layout : {}",
                    layout_name(sb.new_level, sb.new_layout)
                )
                .ok();
            }
            if sb.new_level == 10 {
                // 上游 New Layout 对 raid10 无条件打全 near/far 两项。
                writeln!(
                    output,
                    "        New Layout : near={}, {}={}",
                    sb.new_layout & 255,
                    if sb.new_layout & 0x10000 != 0 {
                        "offset"
                    } else {
                        "far"
                    },
                    (sb.new_layout >> 8) & 255
                )
                .ok();
            }
        }
        // 超级块的 new_chunk 是扇区，ioctl 的 chunk_size 是字节，上游换算后比较。
        if sb.new_chunk as i64 * 512 != info.chunk_size as i64 {
            writeln!(output, "     New Chunksize : {}K", sb.new_chunk / 2).ok();
        }
        writeln!(output).ok();
    } else if sync.percent() >= 0 {
        writeln!(output).ok();
    }
    if let Some(sb) = &member_superblock {
        // detail_super1：Name 取超级块前 32 字节，homehost 前缀一致时追加本地提示。
        let name_text: String = sb.name.chars().take(32).collect();
        write!(output, "              Name : {name_text}").ok();
        output.push_str(&local_host_note(&sb.name));
        writeln!(output, "\n              UUID : {}", sb.uuid_string()).ok();
        writeln!(output, "            Events : {}\n", sb.events).ok();
    } else if let Some(super0) = &member_super0 {
        // 上游 detail_super0：0.90 没有 Name 行，Events 是“hi.lo”两个 u32。
        output.push_str(&super0.detail_text());
    }
    if info.raid_disks > 0 {
        writeln!(output, "    Number   Major   Minor   RaidDevice State").ok();
    } else {
        writeln!(output, "    Number   Major   Minor   RaidDevice").ok();
    }
    let slots = detail_disk_slots(&info, &members);
    let raid_slots = info.raid_disks.max(0) as usize * 2;
    for (index, (disk, path)) in slots.iter().enumerate() {
        if disk.major == 0 && disk.minor == 0 {
            // 空槽：raid_disk 槽位对里的偶数槽要保留成 removed 行，其余跳过。
            if index >= raid_slots || index % 2 == 1 {
                continue;
            }
        }
        if index == raid_slots {
            writeln!(output).ok();
        }
        write_detail_member(&mut output, disk, path.as_deref(), &info);
    }
    Ok((output, health))
}

// 上游 Detail.c 的 --brief 分支：输出可直接写入 mdadm.conf 的 ARRAY 行。设备名沿用
// 调用方给出的路径；非活动阵列关键字改为 INACTIVE-ARRAY；metadata 取 GET_ARRAY_INFO
// 的版本号；spares 按内核 disk.state==0 的成员数统计；UUID 由成员超级块给出
// （brief_detail_super1x）。-v 追加 level=/num-devices= 与换行后的 devices= 清单，
// 其中 devices 上游先 qsort 再输出。
fn brief_detail_line(
    inactive: bool,
    dev: &str,
    info: &ArrayInfo,
    devices: &[String],
    spares: usize,
    uuid: &str,
    verbose: bool,
) -> String {
    use std::fmt::Write;
    let mut line = String::new();
    let keyword = if inactive { "INACTIVE-ARRAY" } else { "ARRAY" };
    let _ = write!(line, "{keyword} {dev}");
    if verbose {
        if info.raid_disks > 0 {
            let _ = write!(
                line,
                " level={} num-devices={}",
                level_name(info.level),
                info.raid_disks
            );
        } else {
            let _ = write!(line, " num-devices={}", info.nr_disks.max(0));
        }
    }
    let _ = write!(
        line,
        " metadata={}.{}",
        info.major_version, info.minor_version
    );
    if spares > 0 && info.raid_disks > 0 {
        let _ = write!(line, " spares={spares}");
    }
    if !uuid.is_empty() {
        let _ = write!(line, " UUID={uuid}");
    }
    if verbose && !devices.is_empty() {
        let mut sorted = devices.to_vec();
        sorted.sort();
        let _ = write!(line, "\n   devices={}", sorted.join(","));
    }
    line.push('\n');
    line
}

// 上游 md_array_is_active() 的等价判定：只有明确的活动/只读/待启动状态不算
// inactive；读不到状态（设备已消失）同样按 inactive 处理。
fn detail_state_is_inactive(state: Option<&str>) -> bool {
    !matches!(
        state,
        Some("clean") | Some("active-idle") | Some("active") | Some("readonly") | Some("clear")
    )
}

// 上游 Examine.c 的 brief 聚合单元：同一 array_uuid 的设备合并成一行 ARRAY，
// 非 sync 成员计入 spares，devices 保留发现顺序。
#[derive(Debug, Clone)]
struct BriefExamineGroup {
    superblock: Superblock,
    spares: usize,
    devices: Vec<String>,
}

// 上游 brief_examine_super1 的 set_name 取名规则：冒号后的阵列名优先，无冒号时
// 用整个名字；空名字返回 None（该行就不出现 /dev/md/... 段）。
fn examine_array_name(name: &str) -> Option<&str> {
    name.split_once(':')
        .map(|(_, tail)| tail)
        .or((!name.is_empty()).then_some(name))
        .filter(|value| !value.is_empty())
}

// 上游按 super_offset 判定元数据版本（与 Superblock::metadata_version() 对 0 的
// 处理不同：1.1 的超级块就在 0 扇区）。
fn metadata_version_from_offset(offset: u64) -> &'static str {
    if offset <= 4 {
        "1.1"
    } else if offset <= 8 {
        "1.2"
    } else {
        "1.0"
    }
}

// 上游 brief_examine_super1 + Examine() 的拼接顺序：“ARRAY ” + 可选
// “/dev/md/<name> ”（自带尾随空格）+ “ metadata=X.Y ”（也自带尾随空格），
// 因此默认形态是 “ARRAY /dev/md/100  metadata=1.2 UUID=…”（两个空格）。
// spares 与 devices 另起一行以三个空格缩进，且两者同行。
fn format_brief_examine(
    array_name: Option<&str>,
    metadata: &str,
    level: i32,
    raid_disks: u32,
    uuid: &str,
    spares: usize,
    devices: &[String],
    verbose: bool,
) -> String {
    use std::fmt::Write;
    let mut line = String::from("ARRAY ");
    if let Some(name) = array_name {
        let _ = write!(line, "/dev/md/{name} ");
    }
    if verbose && level >= 0 {
        let _ = write!(line, " level={}", level_name(level));
    }
    let _ = write!(line, " metadata={metadata} ");
    if verbose {
        let _ = write!(line, "num-devices={raid_disks} ");
    }
    let mut output = format!("{line}UUID={uuid}\n");
    let mut extra = String::new();
    if spares > 0 {
        let _ = write!(extra, "   spares={spares}");
    }
    if verbose {
        let _ = write!(extra, "   devices={}", devices.join(","));
    }
    if !extra.is_empty() {
        output.push_str(&extra);
        output.push('\n');
    }
    output
}

fn brief_examine_line(group: &BriefExamineGroup, verbose: bool) -> String {
    let superblock = &group.superblock;
    format_brief_examine(
        examine_array_name(&superblock.name),
        metadata_version_from_offset(superblock.super_offset),
        superblock.level,
        superblock.raid_disks,
        &superblock.uuid_string(),
        group.spares,
        &group.devices,
        verbose,
    )
}

fn detail_error_output(error: RaidError, test: bool) -> CommandOutput {
    let stderr = match &error {
        RaidError::Command { stderr, .. } if !stderr.is_empty() => stderr.clone(),
        _ => format!("raidman-mdadm: {error}"),
    };
    CommandOutput {
        stdout: String::new(),
        stderr: format!("{stderr}\n"),
        exit_code: if test { 4 } else { 1 },
    }
}

fn detail(command: &MdCommand) -> Result<CommandOutput> {
    let export = command.is_flag("--export");
    let test = command.is_flag("--test");
    // --brief 优先于常规输出（上游 Detail.c 的 if (c->brief) 分支）；
    // 上游 mdadm.c:1376 还会在 --scan 且 verbose < 2 时隐含 --brief。
    let scanning = command.is_flag("--scan");
    let brief = brief_requested(command);
    // 上游 Detail.c:369/796 的 level=/devices= 附加字段门槛是 verbose > 0，-q 可以抵消。
    let verbose = verbosity(command) > 0;
    if scanning || command.array().is_none() {
        let arrays = discover_arrays();
        if arrays.is_empty() {
            return Ok(CommandOutput {
                stdout: String::new(),
                stderr: "raidman-mdadm: no arrays found\n".into(),
                exit_code: 1,
            });
        }
        let mut output = String::new();
        let mut errors = String::new();
        let mut health = 0;
        for array in arrays {
            match format_detail(Path::new(&array.path), export, brief, verbose) {
                Ok((text, code)) => {
                    output.push_str(&text);
                    health = health.max(code);
                }
                Err(error) => {
                    let failed = detail_error_output(error, test);
                    errors.push_str(&failed.stderr);
                    if !test {
                        return Err(RaidError::Command {
                            code: failed.exit_code,
                            stderr: failed.stderr.trim().to_string(),
                        });
                    }
                    health = 4;
                }
            }
        }
        return Ok(CommandOutput {
            stdout: output,
            stderr: errors,
            exit_code: if test { health } else { 0 },
        });
    }
    let path = array_path(command)?;
    match format_detail(&path, export, brief, verbose) {
        Ok((output, health)) => Ok(CommandOutput {
            stdout: output,
            stderr: String::new(),
            exit_code: if test { health } else { 0 },
        }),
        Err(error) if test => Ok(detail_error_output(error, true)),
        Err(error) => Err(error),
    }
}

fn query(command: &MdCommand) -> Result<CommandOutput> {
    let array = array_path(command)?;
    let md_device = md_name(&array).is_ok();
    match open_block_readonly(&array).and_then(|file| get_array_info(&file).map(|_| ())) {
        Ok(()) => {
            let file = open_block_readonly(&array)?;
            let info = get_array_info(&file)?;
            Ok(CommandOutput {
                stdout: format!(
                    "{}: {} {} {} devices, {} spare{}. Use mdadm --detail for more detail.\n",
                    array.display(),
                    human_size_brief(md_size_bytes(&file) as i64, false),
                    level_name(info.level),
                    info.raid_disks.max(0),
                    info.spare_disks.max(0),
                    if info.spare_disks == 1 { "" } else { "s" }
                ),
                stderr: String::new(),
                exit_code: 0,
            })
        }
        Err(RaidError::NotBlockDevice(_)) | Err(_) if !md_device => {
            // 上游 Query 的第二行：设备自身能读到超级块时追加成员归属描述。候选不读
            // mdadm.conf 的 ARRAY 映射表，与没有映射条目时的上游一致输出 inactive/array。
            let member_line = Superblock::read(&array)
                .ok()
                .filter(|superblock| superblock.checksum_valid())
                .map(|superblock| {
                    format!(
                        "{}: device {} in {} device inactive {} array.  Use mdadm --examine for more detail.\n",
                        array.display(),
                        superblock.dev_number,
                        superblock.raid_disks,
                        level_name(superblock.level),
                    )
                })
                .unwrap_or_default();
            Ok(CommandOutput {
                stdout: format!("{}: is not an md array\n{member_line}", array.display()),
                stderr: String::new(),
                exit_code: 0,
            })
        }
        Err(_) => Ok(CommandOutput {
            stdout: String::new(),
            stderr: format!(
                "raidman-mdadm: {} does not appear to be active\n",
                array.display()
            ),
            exit_code: 1,
        }),
    }
}

fn stop(command: &MdCommand) -> Result<CommandOutput> {
    let array = array_path(command)?;
    // 上游 Manage 的 stop 先 open_mddev：设备不存在时打印 error opening 并以
    // 退出码 1 结束，不会创建设备节点/槽位。候选以 sysfs 槽位预判，避免打开
    // 不存在设备触发内核 md 槽位自动创建，文案与退出码与上游一致。
    let name = md_name(&array)?;
    if !Path::new(&md_sysfs(&name)).exists() {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: error opening {}: No such file or directory",
                array.display()
            ),
        });
    }
    let _lock = ArrayLock::acquire(&array, "stop")?;
    let file = open_block_readonly_exclusive(&array)?;
    stop_array(&file, false)?;
    // 上游 Manage.c:471-472 的 “stopped %s” 也在 verbose >= 0 门槛内，--quiet 时静默。
    Ok(if verbosity(command) >= 0 {
        success(format!("stopped {}", array.display()))
    } else {
        CommandOutput::success(String::new())
    })
}

fn find_member(members: &[KernelMember], selector: &str) -> Result<KernelMember> {
    let path = device_path(selector);
    let numbers = DeviceNumber::from_path(&path).ok();
    let mut matches = members.iter().filter(|member| {
        member.path.as_ref() == Some(&path)
            || member
                .path
                .as_ref()
                .and_then(|path| path.file_name())
                .and_then(|name| name.to_str())
                == Some(
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(""),
                )
            || numbers.is_some_and(|numbers| {
                member.disk.major == numbers.major as i32
                    && member.disk.minor == numbers.minor as i32
            })
    });
    let member = matches
        .next()
        .cloned()
        .ok_or_else(|| RaidError::Validation(format!("设备不是阵列成员: {selector}")))?;
    if matches.next().is_some() {
        return Err(RaidError::Validation(format!(
            "设备选择器匹配到多个成员: {selector}"
        )));
    }
    Ok(member)
}

fn array_base_superblock(members: &[KernelMember]) -> Result<Superblock> {
    let mut best: Option<Superblock> = None;
    for member in members {
        if let Some(path) = &member.path {
            if let Ok(sb) = Superblock::read(path) {
                if sb.checksum_valid()
                    && best
                        .as_ref()
                        .is_none_or(|current| sb.events > current.events)
                {
                    best = Some(sb);
                }
            }
        }
    }
    best.ok_or_else(|| RaidError::Validation("阵列没有可用的 1.2 持久超级块".into()))
}

fn member_numbers(member: &KernelMember) -> DeviceNumber {
    DeviceNumber {
        major: member.disk.major as u32,
        minor: member.disk.minor as u32,
    }
}

fn ensure_redundant_array(info: &ArrayInfo) -> Result<()> {
    if matches!(info.level, 0 | LEVEL_LINEAR | LEVEL_MULTIPATH) {
        return Err(RaidError::Validation(format!(
            "{} 不支持成员管理操作",
            level_name(info.level)
        )));
    }
    Ok(())
}

fn validate_member_flags(info: &ArrayInfo, flags: MemberFlags) -> Result<()> {
    if flags.writemostly.is_some() && info.level != 1 {
        return Err(RaidError::Validation(
            "--writemostly 和 --readwrite 成员标志仅适用于 RAID1".into(),
        ));
    }
    if flags.failfast.is_some() && !matches!(info.level, 1 | 10) {
        return Err(RaidError::Validation(
            "--failfast 成员标志仅适用于 RAID1 和 RAID10".into(),
        ));
    }
    Ok(())
}

fn validate_member_capacity(path: &Path, sectors: u64, base: &Superblock) -> Result<()> {
    let required = base.size.saturating_add(base.data_offset);
    if sectors < required {
        return Err(RaidError::Validation(format!(
            "{} 容量不足：至少需要 {} 扇区，实际 {} 扇区",
            path.display(),
            required,
            sectors
        )));
    }
    Ok(())
}

fn next_member_number(
    members: &[KernelMember],
    number_start: u32,
    preferred: Option<u32>,
) -> Result<u32> {
    let used: BTreeSet<u32> = members
        .iter()
        .map(|member| member.disk.number as u32)
        .collect();
    if let Some(number) = preferred.filter(|number| *number < 1920 && !used.contains(number)) {
        return Ok(number);
    }
    if number_start >= 1920 {
        return Err(RaidError::Validation("没有可用的超级块设备编号".into()));
    }
    (number_start..1920)
        .find(|number| !used.contains(number))
        .ok_or_else(|| RaidError::Validation("没有可用的超级块设备编号".into()))
}

fn prepare_spare(
    path: &Path,
    members: &[KernelMember],
    base: &Superblock,
    number_start: u32,
    role: Option<u16>,
    flags: MemberFlags,
    force: bool,
) -> Result<Option<SparePlan>> {
    let target_file = open_block_readonly(path)?;
    let numbers = DeviceNumber::from_path(path)?;
    if members
        .iter()
        .any(|member| member_numbers(member) == numbers)
    {
        return Ok(None);
    }
    let sectors = block_size_sectors(&target_file)?;
    validate_member_capacity(path, sectors, base)?;
    let existing = Superblock::read_optional_from_file(&target_file)?;
    if let Some(superblock) = &existing {
        if !superblock.checksum_valid() {
            return Err(RaidError::Validation(format!(
                "{} 的超级块校验失败",
                path.display()
            )));
        }
        if !force
            && (superblock.array_uuid != base.array_uuid
                || superblock.device_uuid.iter().all(|byte| *byte == 0))
        {
            return Err(RaidError::Validation(format!(
                "{} 已有其他阵列的超级块",
                path.display()
            )));
        }
    }
    let same_array = existing
        .as_ref()
        .filter(|superblock| superblock.array_uuid == base.array_uuid);
    let preferred = same_array.map(|superblock| superblock.dev_number);
    let dev_number = next_member_number(members, number_start, preferred)?;
    let definition = NewMember {
        dev_number,
        role: Some(role.unwrap_or(ROLE_SPARE)),
        device_uuid: existing
            .as_ref()
            .map(|superblock| superblock.device_uuid)
            .unwrap_or_else(|| *uuid::Uuid::new_v4().as_bytes()),
        devflags: flags.apply_devflags(existing.as_ref().map(|sb| sb.devflags).unwrap_or_default()),
    };
    let events = same_array.map(|superblock| superblock.events).unwrap_or(0);
    let mut superblock = base.for_device(&definition, sectors, events);
    if superblock.max_dev <= dev_number {
        superblock.max_dev = dev_number + 1;
        superblock
            .roles
            .resize(superblock.max_dev as usize, ROLE_SPARE);
    }
    superblock.roles[dev_number as usize] = definition.role.unwrap_or(ROLE_SPARE);
    superblock.refresh_checksum();
    let active = role.is_some_and(|role| role < base.raid_disks as u16);
    let disk = KernelDiskInfo {
        number: dev_number as i32,
        major: numbers.major as i32,
        minor: numbers.minor as i32,
        raid_disk: role
            .filter(|role| *role < base.raid_disks as u16)
            .map(|role| role as i32)
            .unwrap_or(-1),
        state: flags.apply_state(if active { DISK_ACTIVE | DISK_SYNC } else { 0 }),
    };
    Ok(Some(SparePlan {
        path: path.to_path_buf(),
        superblock,
        previous: existing,
        disk,
    }))
}

fn execute_spare(array_file: &File, plan: &SparePlan) -> Result<()> {
    let target_file = open_block(&plan.path, true)?;
    let numbers = DeviceNumber::from_path(&plan.path)?;
    if numbers.major != plan.disk.major as u32 || numbers.minor != plan.disk.minor as u32 {
        return Err(RaidError::Validation(format!(
            "设备在添加前发生变化: {}",
            plan.path.display()
        )));
    }
    plan.superblock.write_to_file(&target_file)?;
    drop(target_file);
    if let Err(error) = add_new_disk(array_file, plan.disk) {
        if let Ok(file) = open_block(&plan.path, false) {
            if let Some(previous) = &plan.previous {
                let _ = previous.write_to_file(&file);
            } else {
                drop(file);
                let _ = Superblock::zero(&plan.path);
            }
        }
        return Err(error);
    }
    Ok(())
}

fn prepare_readd(
    path: &Path,
    members: &[KernelMember],
    base: &Superblock,
    flags: MemberFlags,
) -> Result<Option<ReaddPlan>> {
    let target_file = open_block_readonly(path)?;
    let numbers = DeviceNumber::from_path(path)?;
    let sectors = block_size_sectors(&target_file)?;
    let Some(superblock) = Superblock::read_optional_from_file(&target_file)? else {
        return Ok(None);
    };
    if !superblock.checksum_valid() {
        return Err(RaidError::Validation(format!(
            "{} 的超级块校验失败",
            path.display()
        )));
    }
    if superblock.array_uuid != base.array_uuid
        || superblock.device_uuid.iter().all(|byte| *byte == 0)
    {
        return Ok(None);
    }
    let role = superblock
        .roles
        .get(superblock.dev_number as usize)
        .copied()
        .filter(|role| *role < base.raid_disks as u16);
    let Some(role) = role else {
        return Ok(None);
    };
    validate_member_capacity(path, sectors, base)?;
    let current = members
        .iter()
        .find(|member| member_numbers(member) == numbers);
    let remove_faulty = current.is_some_and(|member| member.disk.state & DISK_FAULTY != 0);
    if current.is_some() && !remove_faulty {
        return Ok(None);
    }
    if members.iter().any(|member| {
        member_numbers(member) != numbers && member.disk.number == superblock.dev_number as i32
    }) {
        return Ok(None);
    }
    if members
        .iter()
        .any(|member| member_numbers(member) != numbers && member.disk.raid_disk == role as i32)
    {
        return Ok(None);
    }
    let mut superblock = superblock;
    superblock.devflags = flags.apply_devflags(superblock.devflags);
    superblock.events = superblock.events.max(base.events);
    superblock.resync_offset = 0;
    superblock.recovery_offset = 0;
    superblock.refresh_checksum();
    let disk = KernelDiskInfo {
        number: superblock.dev_number as i32,
        major: numbers.major as i32,
        minor: numbers.minor as i32,
        raid_disk: role as i32,
        state: flags.apply_state(DISK_ACTIVE),
    };
    Ok(Some(ReaddPlan {
        path: path.to_path_buf(),
        superblock,
        disk,
        remove_faulty,
    }))
}

fn execute_readd(array_file: &File, plan: &ReaddPlan) -> Result<()> {
    if plan.remove_faulty {
        hot_remove_disk(
            array_file,
            DeviceNumber {
                major: plan.disk.major as u32,
                minor: plan.disk.minor as u32,
            },
        )?;
    }
    let target_file = open_block(&plan.path, true)?;
    let numbers = DeviceNumber::from_path(&plan.path)?;
    if numbers.major != plan.disk.major as u32 || numbers.minor != plan.disk.minor as u32 {
        return Err(RaidError::Validation(format!(
            "设备在重新添加前发生变化: {}",
            plan.path.display()
        )));
    }
    plan.superblock.write_to_file(&target_file)?;
    drop(target_file);
    add_new_disk(array_file, plan.disk)?;
    Ok(())
}

fn push_planned_member(members: &mut Vec<KernelMember>, path: &Path, disk: KernelDiskInfo) {
    members.retain(|member| {
        member_numbers(member).major != disk.major as u32
            || member_numbers(member).minor != disk.minor as u32
    });
    members.push(KernelMember {
        disk,
        path: Some(path.to_path_buf()),
        sysfs: None,
    });
    members.sort_by_key(|member| (member.disk.raid_disk, member.disk.number));
}

fn manage_add(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    value: &str,
    flags: MemberFlags,
    force: bool,
    spare_only: bool,
    dry_run: bool,
) -> Result<bool> {
    ensure_redundant_array(info)?;
    validate_member_flags(info, flags)?;
    let path = device_path(value);
    let base = array_base_superblock(members)?;
    if !spare_only {
        if let Some(plan) = prepare_readd(&path, members, &base, flags)? {
            if dry_run {
                push_planned_member(members, &plan.path, plan.disk);
            } else {
                execute_readd(array_file, &plan)?;
            }
            return Ok(true);
        }
    }
    let plan = prepare_spare(&path, members, &base, base.raid_disks, None, flags, force)?;
    match plan {
        Some(plan) => {
            if dry_run {
                push_planned_member(members, &plan.path, plan.disk);
            } else {
                execute_spare(array_file, &plan)?;
            }
            Ok(true)
        }
        None if dry_run => Ok(false),
        None => Err(RaidError::Validation(format!(
            "设备已经是阵列成员: {value}"
        ))),
    }
}

fn manage_readd(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    array: &Path,
    value: &str,
    flags: MemberFlags,
    dry_run: bool,
) -> Result<bool> {
    ensure_redundant_array(info)?;
    validate_member_flags(info, flags)?;
    let path = device_path(value);
    let base = array_base_superblock(members)?;
    let Some(plan) = prepare_readd(&path, members, &base, flags)? else {
        if dry_run {
            return Ok(false);
        }
        // 上游 Manage.c:824（disposition 'A'，设备已是正常成员）：退出码 1。
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: --re-add for {} to {} is not possible",
                path.display(),
                array.display()
            ),
        });
    };
    if dry_run {
        push_planned_member(members, &plan.path, plan.disk);
    } else {
        execute_readd(array_file, &plan)?;
    }
    Ok(true)
}

fn manage_fail(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    selector: &str,
    dry_run: bool,
) -> Result<bool> {
    ensure_redundant_array(info)?;
    let member = find_member(members, selector)?;
    if member.disk.state & DISK_FAULTY != 0 {
        return Ok(false);
    }
    if member.disk.state & DISK_ACTIVE != 0 {
        let mut simulated = members.clone();
        if let Some(candidate) = simulated
            .iter_mut()
            .find(|candidate| member_numbers(candidate) == member_numbers(&member))
        {
            candidate.disk.state =
                (candidate.disk.state & !(DISK_ACTIVE | DISK_SYNC)) | DISK_FAULTY;
        }
        if !array_has_enough_members(info, &simulated) {
            return Err(RaidError::Validation(format!(
                "拒绝将 {selector} 标记为故障：这会使阵列不可用"
            )));
        }
    }
    if dry_run {
        if let Some(candidate) = members
            .iter_mut()
            .find(|candidate| member_numbers(candidate) == member_numbers(&member))
        {
            candidate.disk.state =
                (candidate.disk.state & !(DISK_ACTIVE | DISK_SYNC)) | DISK_FAULTY;
        }
    } else {
        set_disk_faulty(array_file, member_numbers(&member))?;
    }
    Ok(true)
}

fn manage_remove(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    selector: &str,
    dry_run: bool,
) -> Result<bool> {
    ensure_redundant_array(info)?;
    let member = find_member(members, selector)?;
    if member.disk.state & DISK_ACTIVE != 0 && member.disk.state & DISK_FAULTY == 0 {
        // 上游 Manage.c:1151：活动成员直接 HOT_REMOVE_DISK 会被内核以 EBUSY 拒绝。
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: hot remove failed for {selector}: Device or resource busy"),
        });
    }
    let numbers = member_numbers(&member);
    if dry_run {
        members.retain(|member| member_numbers(member) != numbers);
    } else {
        hot_remove_disk(array_file, numbers)?;
    }
    Ok(true)
}

fn manage_member_flags(
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    selector: &str,
    flags: MemberFlags,
    dry_run: bool,
) -> Result<bool> {
    validate_member_flags(info, flags)?;
    let member = find_member(members, selector)?;
    let desired = flags.apply_state(member.disk.state);
    if desired == member.disk.state {
        return Ok(false);
    }
    let path = member
        .path
        .clone()
        .ok_or_else(|| RaidError::Validation("无法解析阵列成员路径".into()))?;
    let base = array_base_superblock(members)?;
    if dry_run {
        if let Some(candidate) = members
            .iter_mut()
            .find(|candidate| member_numbers(candidate) == member_numbers(&member))
        {
            candidate.disk.state = desired;
        }
        return Ok(true);
    }
    let sysfs = member
        .sysfs
        .clone()
        .ok_or_else(|| RaidError::Validation("无法定位成员 sysfs 状态文件".into()))?;
    if let Some(writemostly) = flags.writemostly {
        let value = if writemostly {
            "writemostly"
        } else {
            "-writemostly"
        };
        fs::write(sysfs.join("state"), value).map_err(|error| RaidError::Command {
            code: 1,
            stderr: format!("raidman-mdadm: 更新 {} 写策略失败: {error}", path.display()),
        })?;
    }
    if let Some(failfast) = flags.failfast {
        let value = if failfast { "failfast" } else { "-failfast" };
        fs::write(sysfs.join("state"), value).map_err(|error| RaidError::Command {
            code: 1,
            stderr: format!(
                "raidman-mdadm: 更新 {} failfast 标志失败: {error}",
                path.display()
            ),
        })?;
    }
    let file = open_block(&path, false)?;
    let mut superblock = Superblock::read_from_file(&file, &path)?;
    if superblock.array_uuid != base.array_uuid {
        return Err(RaidError::Validation(format!(
            "{} 的超级块不属于当前阵列",
            path.display()
        )));
    }
    superblock.devflags = flags.apply_devflags(superblock.devflags);
    superblock.refresh_checksum();
    superblock.write_to_file(&file)?;
    Ok(true)
}

fn manage_replace(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    selector: &str,
    replacement: &str,
    flags: MemberFlags,
    force: bool,
    dry_run: bool,
) -> Result<bool> {
    ensure_redundant_array(info)?;
    validate_member_flags(info, flags)?;
    let member = find_member(members, selector)?;
    if member.disk.raid_disk < 0 || member.disk.raid_disk >= info.raid_disks {
        return Err(RaidError::Validation(
            "--replace 只能替换活动或故障成员".into(),
        ));
    }
    let replacement_path = device_path(replacement);
    let replacement_numbers = DeviceNumber::from_path(&replacement_path)?;
    if replacement_numbers == member_numbers(&member) {
        return Err(RaidError::Validation("替代设备不能与被替换设备相同".into()));
    }
    let mut simulated = members.clone();
    if let Some(candidate) = simulated
        .iter_mut()
        .find(|candidate| member_numbers(candidate) == member_numbers(&member))
    {
        candidate.disk.state = (candidate.disk.state & !(DISK_ACTIVE | DISK_SYNC)) | DISK_FAULTY;
    }
    if member.disk.state & DISK_ACTIVE != 0
        && member.disk.state & DISK_FAULTY == 0
        && !array_has_enough_members(info, &simulated)
    {
        return Err(RaidError::Validation(format!(
            "拒绝替换 {selector}：这会使阵列不可用"
        )));
    }
    let base = array_base_superblock(members)?;
    let role = Some(member.disk.raid_disk as u16);
    let plan = prepare_spare(
        &replacement_path,
        members,
        &base,
        base.raid_disks,
        role,
        flags,
        force,
    )?
    .ok_or_else(|| RaidError::Validation(format!("替代设备已经是阵列成员: {replacement}")))?;
    if dry_run {
        let numbers = member_numbers(&member);
        members.retain(|member| member_numbers(member) != numbers);
        push_planned_member(members, &plan.path, plan.disk);
    } else {
        if member.disk.state & DISK_ACTIVE != 0 && member.disk.state & DISK_FAULTY == 0 {
            set_disk_faulty(array_file, member_numbers(&member))?;
        }
        hot_remove_disk(array_file, member_numbers(&member))?;
        execute_spare(array_file, &plan)?;
    }
    Ok(true)
}

fn apply_manage_operation(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    array: &Path,
    operation: &DeviceOperation,
    force: bool,
    dry_run: bool,
) -> Result<bool> {
    let mut flags = MemberFlags::from_flags(&operation.flags);
    if operation.action.as_deref() == Some("--readwrite") && flags.is_empty() {
        flags.writemostly = Some(false);
    }
    match operation.action.as_deref() {
        Some("--add") => manage_add(
            array_file,
            members,
            info,
            &operation.device,
            flags,
            force,
            false,
            dry_run,
        ),
        Some("--add-spare") => manage_add(
            array_file,
            members,
            info,
            &operation.device,
            flags,
            force,
            true,
            dry_run,
        ),
        Some("--re-add") => manage_readd(
            array_file,
            members,
            info,
            array,
            &operation.device,
            flags,
            dry_run,
        ),
        Some("--fail") => manage_fail(array_file, members, info, &operation.device, dry_run),
        Some("--remove") => manage_remove(array_file, members, info, &operation.device, dry_run),
        Some("--replace") => Err(RaidError::Validation("--replace 需要 --with".into())),
        Some("--readwrite") | None if !flags.is_empty() => {
            manage_member_flags(members, info, &operation.device, flags, dry_run)
        }
        Some("--readonly") => Err(RaidError::Validation(
            "阵列 --readonly 模式不能指定成员设备".into(),
        )),
        Some("--zero-superblock") => {
            let path = device_path(&operation.device);
            if dry_run {
                Ok(Superblock::read(&path).is_ok())
            } else {
                Superblock::zero(&path)?;
                Ok(true)
            }
        }
        Some(action) => Err(RaidError::Validation(format!("不支持的管理操作: {action}"))),
        None => Err(RaidError::Validation("成员设备需要指定管理操作".into())),
    }
}

/// 上游 Manage.c 的完成提示：Manage_add 1052、Manage_re_add 683、hot_remove 1176、
/// SetSbs/--fail 1683、Manage_with 1276；其余动作（成员标志等）沿用通用文案。
fn manage_message(
    action: Option<&str>,
    device: &str,
    replacement: Option<&str>,
    array: &Path,
    slot: Option<i32>,
) -> String {
    let path = device_path(device).display().to_string();
    let array = array.display().to_string();
    match action {
        Some("--add") | Some("--add-spare") => format!("added {path}"),
        Some("--re-add") => format!("re-added {path}"),
        Some("--remove") => format!("hot removed {path} from {array}"),
        Some("--fail") => format!("set {path} faulty in {array}"),
        Some("--replace") => match (replacement, slot) {
            (Some(replacement), Some(slot)) => {
                let replacement = device_path(replacement).display().to_string();
                format!("Marked {replacement} in {array} as replacement for device {slot}")
            }
            _ => format!("replaced {path} in {array}"),
        },
        Some(action) => format!("{} {path}", action.trim_start_matches("--")),
        None => format!("updated flags on {path}"),
    }
}

fn manage(command: &MdCommand) -> Result<CommandOutput> {
    let array = array_path(command)?;
    let name = md_name(&array)?;
    let _lock = ArrayLock::acquire(&array, "manage")?;
    let file = open_block(&array, false)?;
    let info = get_array_info(&file)?;
    let dry_run = command.is_flag("--test");
    let mut members = kernel_members(&file, &name);

    if command.device_operations.is_empty() {
        let state = read_sysfs(&name, "array_state").unwrap_or_default();
        if dry_run && !command.is_flag("--readonly") && !command.is_flag("--readwrite") {
            return Ok(CommandOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            });
        }
        if command.is_flag("--readonly") {
            if dry_run {
                return Ok(CommandOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                });
            }
            if state != "readonly" {
                write_sysfs(&name, "array_state", "readonly")?;
            }
            return Ok(success("array marked readonly"));
        }
        if command.is_flag("--readwrite") {
            if dry_run {
                return Ok(CommandOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                });
            }
            if state != "active" {
                restart_array_rw(&file)?;
                write_sysfs(&name, "array_state", "active")?;
            }
            return Ok(success("array marked readwrite"));
        }
        return Err(RaidError::Validation("管理操作需要成员设备".into()));
    }

    let mut messages = Vec::new();
    for operation in &command.device_operations {
        // 上游文案要引用设备在阵列里的槽位，操作后就不一定能查到了，先取出来。
        let slot = find_member(&members, &operation.device)
            .ok()
            .map(|member| member.disk.raid_disk);
        let mut replacement = None;
        let operation_changed = if operation.action.as_deref() == Some("--replace") {
            let with = command
                .option("--with")
                .ok_or_else(|| RaidError::Validation("--replace 需要 --with".into()))?;
            replacement = Some(with);
            manage_replace(
                &file,
                &mut members,
                &info,
                &operation.device,
                with,
                MemberFlags::from_flags(&operation.flags),
                command.is_flag("--force"),
                dry_run,
            )?
        } else {
            apply_manage_operation(
                &file,
                &mut members,
                &info,
                &array,
                operation,
                command.is_flag("--force"),
                dry_run,
            )?
        };
        // 上游 Manage.c:682/1051/1175/1682 的完成提示都在 verbose >= 0 门槛内。
        if operation_changed && !dry_run && verbosity(command) >= 0 {
            messages.push(manage_message(
                operation.action.as_deref(),
                &operation.device,
                replacement,
                &array,
                slot,
            ));
        }
        if !dry_run {
            members = kernel_members(&file, &name);
        }
    }
    if dry_run {
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        });
    }
    if messages.is_empty() {
        Ok(CommandOutput::success(String::new()))
    } else {
        let stderr = messages
            .iter()
            .map(|message| format!("raidman-mdadm: {message}\n"))
            .collect();
        Ok(CommandOutput {
            stdout: String::new(),
            stderr,
            exit_code: 0,
        })
    }
}

fn wait_for_idle(name: &str, stable_for: Duration) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(600);
    // 轮询间隔随稳定窗口缩放：稳定窗只是给“刚结束的同步会不会反弹”留的确认时间，
    // 固定 250ms 步进会让本来就空闲的 grow/--wait 白付近 1s 墙钟（VM 实测
    // grow 1.10s vs 上游 0.08s）。
    let poll = (stable_for / 4).clamp(Duration::from_millis(20), Duration::from_millis(250));
    let mut idle_since = None;
    loop {
        let action = read_sysfs(name, "sync_action").unwrap_or_else(|| "idle".into());
        if matches!(action.as_str(), "idle" | "none") {
            let since = idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= stable_for {
                return Ok(());
            }
        } else {
            idle_since = None;
        }
        if Instant::now() >= deadline {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("raidman-mdadm: 等待同步超时: {action}"),
            });
        }
        std::thread::sleep(poll);
    }
}

fn wait(command: &MdCommand) -> Result<CommandOutput> {
    let array = array_path(command)?;
    let name = md_name(&array)?;
    let _file = open_block_readonly(&array)?;
    let idle = |action: &str| matches!(action, "idle" | "none");
    let initial = read_sysfs(&name, "sync_action").unwrap_or_else(|| "idle".into());
    if idle(&initial) {
        // 上游两个 wait 入口对空闲阵列都不睡固定窗口：Wait()（Monitor.c:1279）只补读
        // 一次 sync_action 覆盖“flag 位还没落到 mdstat”的毫秒级空窗，然后按“无事可等”退 1；
        // WaitClean()（Monitor.c:1387）因为内部元数据由内核负责写回 clean 直接返回 0。
        // 候选此前统一先睡 4×50ms，VM 实测空闲 --wait 207ms / 上游 3ms。
        if command.mode != Some(Mode::Wait) {
            return Ok(CommandOutput::success(String::new()));
        }
        let confirm = read_sysfs(&name, "sync_action").unwrap_or_else(|| "idle".into());
        if idle(&confirm) {
            return Ok(CommandOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 1,
            });
        }
    }
    wait_for_idle(&name, Duration::from_millis(50))?;
    Ok(CommandOutput {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: 0,
    })
}

/// grow 冻结前的静默确认：sync_action 读到 idle 且没有遗留 reshape 位置就认为阵列静默，
/// 直接进入 freeze；确实有同步在跑（或 reshape 未收尾）时才进入 50ms 稳定窗口。
/// 上游 Grow.c 在此不做任何等待，靠 freeze_array + 重试护栏处理并发；候选固定睡
/// 50ms 会让每次 grow 白付近 60ms 墙钟（VM 实测 rgrow 0.17s / 上游 0.09s）。
/// 真有并发同步时，后续的几何写入会以内核错误失败并由 grow 的回滚恢复原状。
fn ensure_quiescent(name: &str) -> Result<()> {
    let action = read_sysfs(name, "sync_action").unwrap_or_else(|| "idle".into());
    let reshape = read_sysfs(name, "reshape_position").unwrap_or_else(|| "none".into());
    if matches!(action.as_str(), "idle" | "none") && reshape.trim() == "none" {
        return Ok(());
    }
    wait_for_idle(name, Duration::from_millis(50))
}

fn action(command: &MdCommand) -> Result<CommandOutput> {
    let array = array_path(command)?;
    let name = md_name(&array)?;
    let requested = command
        .option("--action")
        .ok_or_else(|| RaidError::Validation("--action 缺少值".into()))?;
    let action = match requested {
        "check" => "check",
        "repair" => "repair",
        "idle" | "abort" => "idle",
        _ => {
            return Err(RaidError::Validation(format!(
                "不支持的 action: {requested}"
            )))
        }
    };
    write_sysfs(&name, "sync_action", action)?;
    // 上游 SetAction() 完全静默，只有 --verbose 时才给一条回显，否则脚本无法区分“没生效”。
    if verbosity(command) > 0 {
        return Ok(success(format!("sync_action={action}")));
    }
    Ok(CommandOutput {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: 0,
    })
}

fn zero_superblock(command: &MdCommand) -> Result<CommandOutput> {
    if command.member_devices().is_empty() {
        return Err(RaidError::Validation(
            "--zero-superblock 需要成员设备".into(),
        ));
    }
    let mut notes = Vec::new();
    for value in command.member_devices() {
        let path = device_path(value);
        // 上游 zero-superblock 用普通 O_RDWR 打开（无 O_EXCL）：成员可能仍被
        // dm/loop holder（kpartx 分区映射）引用，VM 实测上游此时照样擦除成功；
        // 排他打开会把这种场景误报成 EBUSY。
        let file = open_block(&path, false)?;
        match Superblock::read_optional_from_file(&file)? {
            Some(superblock) => Superblock::zero_from_file(&file, superblock.super_offset)?,
            None => {
                if command.is_flag("--force") {
                    Superblock::zero_from_file(&file, 8)?;
                }
                notes.push(format!(
                    "raidman-mdadm: Unrecognised md component device - {}\n",
                    path.display()
                ));
            }
        }
    }
    Ok(CommandOutput {
        stdout: String::new(),
        stderr: notes.concat(),
        exit_code: 0,
    })
}

fn map_raid5_layout_to_raid6(layout: u32) -> Result<u32> {
    match layout {
        0..=5 => Ok(layout),
        _ => Err(RaidError::Validation(
            "无法映射当前 RAID5 布局到 RAID6".into(),
        )),
    }
}

fn freeze_array(name: &str) -> Result<()> {
    if read_sysfs(name, "array_state").as_deref() == Some("read-auto") {
        write_sysfs(name, "array_state", "clean")?;
    }
    write_sysfs(name, "sync_action", "frozen")
}

fn unfreeze_array(name: &str) -> Result<()> {
    if read_sysfs(name, "sync_action").as_deref() == Some("frozen") {
        write_sysfs(name, "sync_action", "idle")?;
    }
    Ok(())
}

const PERSISTENT_METADATA_HEADER_BYTES: usize = 512;

#[derive(Debug, Clone, Copy)]
struct PersistentMetadataHeader {
    array_uuid: [u8; 16],
    device_uuid: [u8; 16],
    dev_number: u32,
    events: u64,
    resync_offset: u64,
}

impl PersistentMetadataHeader {
    fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 216 {
            return Err(RaidError::InvalidSuperblock(
                "持久元数据头部长度不足".into(),
            ));
        }
        if u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != MD_SB_MAGIC
            || u32::from_le_bytes(bytes[4..8].try_into().unwrap()) != 1
        {
            return Err(RaidError::InvalidSuperblock(
                "持久元数据头部不是有效的 v1 超级块".into(),
            ));
        }
        Ok(Self {
            array_uuid: bytes[16..32].try_into().unwrap(),
            device_uuid: bytes[168..184].try_into().unwrap(),
            dev_number: u32::from_le_bytes(bytes[160..164].try_into().unwrap()),
            events: u64::from_le_bytes(bytes[200..208].try_into().unwrap()),
            resync_offset: u64::from_le_bytes(bytes[208..216].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone)]
struct CleanMetadataBoundary {
    path: PathBuf,
    super_offset: u64,
    array_uuid: [u8; 16],
    device_uuid: [u8; 16],
    dev_number: u32,
    events: u64,
}

fn read_persistent_metadata_header(
    path: &Path,
    super_offset: u64,
) -> Result<PersistentMetadataHeader> {
    let file = open_block_readonly_direct(path)?;
    let offset = super_offset
        .checked_mul(512)
        .ok_or_else(|| RaidError::Validation("持久元数据偏移超出支持范围".into()))?;
    let layout = Layout::from_size_align(PERSISTENT_METADATA_HEADER_BYTES, 4096)
        .map_err(|_| RaidError::Validation("无法分配持久元数据读取缓冲区".into()))?;
    let pointer = unsafe { alloc(layout) };
    if pointer.is_null() {
        return Err(RaidError::Io(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "无法分配持久元数据读取缓冲区",
        )));
    }
    let bytes =
        unsafe { std::slice::from_raw_parts_mut(pointer, PERSISTENT_METADATA_HEADER_BYTES) };
    let result = (|| {
        file.read_exact_at(bytes, offset)?;
        PersistentMetadataHeader::parse(bytes)
    })();
    unsafe { dealloc(pointer, layout) };
    result
}

fn capture_clean_metadata_boundaries(
    members: &[KernelMember],
    base: &Superblock,
    raid_disks: i32,
) -> Result<Vec<CleanMetadataBoundary>> {
    let mut boundaries = Vec::new();
    for member in members {
        if member.disk.raid_disk < 0 || member.disk.raid_disk >= raid_disks {
            continue;
        }
        let path = member
            .path
            .as_ref()
            .ok_or_else(|| RaidError::Validation("无法解析活动成员，不能同步持久元数据".into()))?;
        let superblock = Superblock::read(path)?;
        if superblock.array_uuid != base.array_uuid {
            return Err(RaidError::Validation(format!(
                "成员 {} 的阵列 UUID 不一致",
                path.display()
            )));
        }
        let header = read_persistent_metadata_header(path, superblock.super_offset)?;
        if header.array_uuid != base.array_uuid
            || header.device_uuid != superblock.device_uuid
            || header.dev_number != superblock.dev_number
        {
            return Err(RaidError::Validation(format!(
                "成员 {} 的持久元数据身份发生变化",
                path.display()
            )));
        }
        boundaries.push(CleanMetadataBoundary {
            path: path.clone(),
            super_offset: superblock.super_offset,
            array_uuid: header.array_uuid,
            device_uuid: header.device_uuid,
            dev_number: header.dev_number,
            events: header.events,
        });
    }
    if boundaries.is_empty() {
        return Err(RaidError::Validation("阵列没有可同步的活动成员".into()));
    }
    Ok(boundaries)
}

fn wait_for_clean_metadata_after_add(boundaries: &[CleanMetadataBoundary]) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_error = None;
    loop {
        let mut complete = true;
        let mut events = None;
        for boundary in boundaries {
            match read_persistent_metadata_header(&boundary.path, boundary.super_offset) {
                Ok(header)
                    if header.array_uuid == boundary.array_uuid
                        && header.device_uuid == boundary.device_uuid
                        && header.dev_number == boundary.dev_number
                        && header.events > boundary.events
                        && header.resync_offset == u64::MAX =>
                {
                    if events.is_some_and(|previous| previous != header.events) {
                        complete = false;
                        break;
                    }
                    events = Some(header.events);
                }
                Ok(_) => {
                    complete = false;
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                    complete = false;
                    break;
                }
            }
        }
        if complete && events.is_some() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let detail = last_error
                .map(|error| format!(": {error}"))
                .unwrap_or_default();
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("raidman-mdadm: 新增成员后的 clean 元数据写入超时{detail}"),
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn level_data_disks(level: i32, raid_disks: u32) -> u32 {
    match level {
        4 | 5 => raid_disks.saturating_sub(1),
        6 => raid_disks.saturating_sub(2),
        _ => raid_disks,
    }
}

fn gcd_u64(mut left: u64, mut right: u64) -> u64 {
    while right != 0 {
        let remainder = left % right;
        left = right;
        right = remainder;
    }
    left
}

fn reshape_suspend_hi(
    component_sectors: u64,
    before_level: i32,
    before_disks: u32,
    after_level: i32,
    after_disks: u32,
    current_chunk: u32,
    target_chunk: u32,
) -> Option<u64> {
    let before_data = level_data_disks(before_level, before_disks);
    let after_data = level_data_disks(after_level, after_disks);
    if before_data == 0 || after_data < before_data || current_chunk == 0 || target_chunk == 0 {
        return None;
    }
    if before_data == after_data {
        return component_sectors.checked_mul(u64::from(before_data));
    }
    let old_stripe = u64::from(current_chunk).checked_mul(u64::from(before_data))?;
    let new_stripe = u64::from(target_chunk).checked_mul(u64::from(after_data))?;
    let divisor = gcd_u64(old_stripe, new_stripe);
    u64::from(current_chunk)
        .checked_mul(u64::from(target_chunk))?
        .checked_mul(u64::from(before_data))?
        .checked_mul(u64::from(after_data))?
        .checked_div(divisor)
}

fn reshape_backup_blocks(
    component_sectors: u64,
    current_chunk: u32,
    target_chunk: u32,
    before_data: u32,
    after_data: u32,
) -> Option<u64> {
    if before_data == 0 || after_data == 0 || current_chunk == 0 || target_chunk == 0 {
        return None;
    }
    let old_stripe = u64::from(current_chunk).checked_mul(u64::from(before_data))?;
    let new_stripe = u64::from(target_chunk).checked_mul(u64::from(after_data))?;
    let divisor = gcd_u64(old_stripe, new_stripe);
    let mut blocks = u64::from(current_chunk)
        .checked_mul(u64::from(target_chunk))?
        .checked_mul(u64::from(before_data))?
        .checked_mul(u64::from(after_data))?
        .checked_div(divisor)?;
    if before_data == after_data {
        while blocks.checked_mul(32)? < component_sectors && blocks < 16 * 1024 * 2 {
            blocks = blocks.checked_mul(2)?;
        }
    }
    if blocks >= component_sectors / 2 {
        None
    } else {
        Some(blocks)
    }
}

fn geo_map(block: i32, stripe: u64, raid_disks: u32, level: i32, mut layout: u32) -> Option<usize> {
    if level == 0 || level == 4 {
        layout = 0;
    }
    let mut disks = raid_disks as i32;
    let pd;
    let mapped = match level * 100 + layout as i32 {
        0 | 400 | 505 => {
            if block == -1 {
                return Some((disks - 1) as usize);
            }
            block
        }
        500 => {
            pd = (disks - 1) - (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block >= pd {
                block + 1
            } else {
                block
            }
        }
        501 => {
            pd = (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block >= pd {
                block + 1
            } else {
                block
            }
        }
        502 => {
            pd = (disks - 1) - (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            ((pd + 1 + block) % disks) as i32
        }
        503 => {
            pd = (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            (pd + 1 + block) % disks
        }
        504 => block + 1,
        605 => {
            if block == -2 {
                return Some((disks - 1) as usize);
            }
            if block == -1 {
                return Some((disks - 2) as usize);
            }
            block
        }
        616 => {
            if block == -2 {
                return Some((disks - 1) as usize);
            }
            disks -= 1;
            pd = (disks - 1) - (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block >= pd {
                block + 1
            } else {
                block
            }
        }
        617 => {
            if block == -2 {
                return Some((disks - 1) as usize);
            }
            disks -= 1;
            pd = (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block >= pd {
                block + 1
            } else {
                block
            }
        }
        618 => {
            if block == -2 {
                return Some((disks - 1) as usize);
            }
            disks -= 1;
            pd = (disks - 1) - (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            (pd + 1 + block) % disks
        }
        619 => {
            if block == -2 {
                return Some((disks - 1) as usize);
            }
            disks -= 1;
            pd = (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            (pd + 1 + block) % disks
        }
        620 => {
            if block == -2 {
                return Some((disks - 1) as usize);
            }
            block + 1
        }
        604 => {
            if block == -1 {
                return Some(0);
            }
            if block == -2 {
                return Some(1);
            }
            block + 2
        }
        600 => {
            pd = disks - 1 - (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block == -2 {
                return Some(((pd + 1) % disks) as usize);
            }
            if pd == disks - 1 {
                block + 1
            } else if block >= pd {
                block + 2
            } else {
                block
            }
        }
        601 | 608 => {
            pd = (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block == -2 {
                return Some(((pd + 1) % disks) as usize);
            }
            if pd == disks - 1 {
                block + 1
            } else if block >= pd {
                block + 2
            } else {
                block
            }
        }
        602 => {
            pd = disks - 1 - (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block == -2 {
                return Some(((pd + 1) % disks) as usize);
            }
            (pd + 2 + block) % disks
        }
        603 => {
            pd = (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block == -2 {
                return Some(((pd + 1) % disks) as usize);
            }
            (pd + 2 + block) % disks
        }
        609 => {
            pd = disks - 1 - ((stripe + 1) % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block == -2 {
                return Some(((pd + 1) % disks) as usize);
            }
            if pd == disks - 1 {
                block + 1
            } else if block >= pd {
                block + 2
            } else {
                block
            }
        }
        610 => {
            pd = disks - 1 - (stripe % disks as u64) as i32;
            if block == -1 {
                return Some(pd as usize);
            }
            if block == -2 {
                return Some(((pd + disks - 1) % disks) as usize);
            }
            (pd + 1 + block) % disks
        }
        _ => return None,
    };
    (mapped >= 0).then_some(mapped as usize)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReshapeMember {
    path: PathBuf,
    role: u16,
    data_offset: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReshapeMonitor {
    name: String,
    sysfs_dev: u64,
    sysfs_ino: u64,
    backup_file: PathBuf,
    checkpoint_file: Option<PathBuf>,
    array_uuid: [u8; 16],
    before_level: i32,
    before_layout: u32,
    // 目标级别：形状迁移时与 before_level 相同，但必须持久化以免续跑时歧义。
    after_level: i32,
    before_disks: u32,
    before_data: u32,
    after_disks: u32,
    after_data: u32,
    current_chunk: u32,
    target_chunk: u32,
    component_size: u64,
    backup_blocks: u64,
    suspend_limit: u64,
    members: Vec<ReshapeMember>,
    // true 表示从磁盘上的中断现场恢复：保留备份文件已有槽位，不重置头部。
    #[serde(default)]
    restore_backup: bool,
}

fn build_reshape_monitor(
    name: &str,
    array_uuid: [u8; 16],
    before_level: i32,
    before_layout: u32,
    before_disks: u32,
    after_level: i32,
    after_disks: u32,
    current_chunk: u32,
    target_chunk: u32,
    members: &[KernelMember],
    backup_file: &Path,
    checkpoint_file: Option<&Path>,
) -> Result<ReshapeMonitor> {
    if !matches!(before_level, 4 | 5 | 6) {
        return Err(RaidError::Validation(format!(
            "{} 暂不支持 critical-section 备份",
            level_name(before_level)
        )));
    }
    let before_data = level_data_disks(before_level, before_disks);
    let after_data = level_data_disks(after_level, after_disks);
    if after_data < before_data {
        return Err(RaidError::Validation(
            "暂不支持减少数据盘数的 reshape 备份".into(),
        ));
    }
    let component_size = read_sysfs(name, "component_size")
        .and_then(|value| value.parse::<u64>().ok())
        .map(|kib| kib.saturating_mul(2))
        .filter(|sectors| *sectors != 0)
        .ok_or_else(|| RaidError::Validation("无法确定组件容量，不能创建 reshape 备份".into()))?;
    let backup_blocks = reshape_backup_blocks(
        component_size,
        current_chunk,
        target_chunk,
        before_data,
        after_data,
    )
    .ok_or_else(|| RaidError::Validation("无法计算 reshape critical-section 大小".into()))?;
    let suspend_limit = reshape_suspend_hi(
        component_size,
        before_level,
        before_disks,
        after_level,
        after_disks,
        current_chunk,
        target_chunk,
    )
    .ok_or_else(|| RaidError::Validation("无法计算 reshape suspend 范围".into()))?;
    let mut captured = Vec::new();
    for member in members {
        if member.disk.raid_disk < 0 || member.disk.raid_disk >= before_disks as i32 {
            continue;
        }
        let path = member
            .path
            .as_ref()
            .ok_or_else(|| RaidError::Validation("无法解析 reshape 成员路径".into()))?;
        let superblock = Superblock::read(path)?;
        if superblock.array_uuid != array_uuid {
            return Err(RaidError::Validation(format!(
                "成员 {} 的阵列 UUID 不一致",
                path.display()
            )));
        }
        captured.push(ReshapeMember {
            path: path.clone(),
            role: member.disk.raid_disk as u16,
            data_offset: superblock.data_offset,
        });
    }
    captured.sort_by_key(|member| member.role);
    if captured.len() != before_disks as usize
        || captured
            .iter()
            .enumerate()
            .any(|(index, member)| member.role as usize != index)
    {
        return Err(RaidError::Validation(
            "reshape 备份无法覆盖全部旧阵列角色".into(),
        ));
    }
    let sysfs_metadata = fs::metadata(md_sysfs(name))?;
    Ok(ReshapeMonitor {
        name: name.to_string(),
        sysfs_dev: sysfs_metadata.dev(),
        sysfs_ino: sysfs_metadata.ino(),
        backup_file: backup_file.to_path_buf(),
        checkpoint_file: checkpoint_file.map(Path::to_path_buf),
        array_uuid,
        before_level,
        before_layout,
        after_level,
        before_disks,
        before_data,
        after_disks,
        after_data,
        current_chunk,
        target_chunk,
        component_size,
        backup_blocks,
        suspend_limit,
        members: captured,
        restore_backup: false,
    })
}

fn reshape_monitor_matches(monitor: &ReshapeMonitor) -> bool {
    // 只比较 sysfs 目录身份；避免在 reshape 活跃时反复 O_DIRECT 读取成员超级块。
    fs::metadata(md_sysfs(&monitor.name))
        .map(|metadata| metadata.dev() == monitor.sysfs_dev && metadata.ino() == monitor.sysfs_ino)
        .unwrap_or(false)
}

fn finish_reshape_monitor(
    name: &str,
    suspend_lo: &mut File,
    suspend_hi: &mut File,
    sync_min: &mut File,
) {
    let _ = suspend_lo.write_all(i64::MAX.to_string().as_bytes());
    let _ = suspend_hi.write_all(b"0");
    let _ = suspend_lo.write_all(b"0");
    let _ = sync_min.write_all(b"0");
    // 无论成功还是失败都解除同步上限：monitor 退出后若残留 sync_max，
    // 后续恢复线程会永久停在暂停窗口边界（与上游 Grow.c 退出前写 max 一致）。
    let _ = write_sysfs(name, "sync_max", "max");
}

fn read_reshape_action(file: &mut File) -> Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut action = String::new();
    file.read_to_string(&mut action)?;
    Ok(action.trim().to_string())
}

fn read_reshape_completed(file: &mut File) -> Result<Option<u64>> {
    file.seek(SeekFrom::Start(0))?;
    let mut completed = String::new();
    file.read_to_string(&mut completed)?;
    let completed = completed.trim();
    if completed.is_empty() || completed == "none" {
        return Ok(None);
    }
    Ok(completed
        .split_whitespace()
        .next()
        .and_then(|value| value.parse().ok()))
}

fn read_reshape_position(name: &str) -> Result<Option<u64>> {
    Ok(read_sysfs(name, "reshape_position").and_then(|value| value.trim().parse::<u64>().ok()))
}

fn try_write_sync_max(name: &str, value: u64) -> Result<()> {
    let path = md_sysfs(name).join("sync_max");
    let mut file = OpenOptions::new().write(true).open(path)?;
    match file.write_all(value.to_string().as_bytes()) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::EBUSY) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn wait_for_reshape_change(file: &mut File) -> Result<()> {
    let mut descriptors = unsafe {
        let mut descriptors = std::mem::zeroed();
        libc::FD_ZERO(&mut descriptors);
        libc::FD_SET(file.as_raw_fd(), &mut descriptors);
        descriptors
    };
    let timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: 10_000_000,
    };
    let ready = unsafe {
        libc::pselect(
            file.as_raw_fd() + 1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptors,
            &timeout,
            std::ptr::null(),
        )
    };
    if ready < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
    if ready > 0 {
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

fn backup_reshape_data(
    monitor: &ReshapeMonitor,
    sources: &mut [Option<File>],
    array_start: u64,
    length_sectors: u64,
    destination: &mut File,
    destination_offset: u64,
) -> Result<()> {
    let chunk_bytes = usize::try_from(
        u64::from(monitor.current_chunk)
            .checked_mul(512)
            .ok_or_else(|| RaidError::Validation("reshape chunk 大小超出支持范围".into()))?,
    )
    .map_err(|_| RaidError::Validation("reshape chunk 大小超出支持范围".into()))?;
    let layout = Layout::from_size_align(chunk_bytes, 4096)
        .map_err(|_| RaidError::Validation("无法分配 reshape 数据读取缓冲区".into()))?;
    let pointer = unsafe { alloc(layout) };
    if pointer.is_null() {
        return Err(RaidError::Io(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "无法分配 reshape 数据读取缓冲区",
        )));
    }
    let buffer = unsafe { std::slice::from_raw_parts_mut(pointer, chunk_bytes) };
    let result = (|| -> Result<()> {
        let stripe_sectors = u64::from(monitor.current_chunk)
            .checked_mul(u64::from(monitor.before_data))
            .ok_or_else(|| RaidError::Validation("reshape stripe 大小超出支持范围".into()))?;
        if stripe_sectors == 0
            || length_sectors % stripe_sectors != 0
            || array_start % stripe_sectors != 0
        {
            return Err(RaidError::Validation(
                "reshape 备份区域未按旧 stripe 对齐".into(),
            ));
        }
        let stripes = length_sectors / stripe_sectors;
        let first_stripe = array_start / stripe_sectors;
        destination.seek(SeekFrom::Start(destination_offset))?;
        for stripe in 0..stripes {
            for logical_disk in 0..monitor.before_data {
                let disk = geo_map(
                    logical_disk as i32,
                    first_stripe + stripe,
                    monitor.before_disks,
                    monitor.before_level,
                    monitor.before_layout,
                )
                .ok_or_else(|| RaidError::Validation("无法映射 reshape 旧布局数据盘".into()))?;
                let source = sources[disk].as_mut().ok_or_else(|| {
                    RaidError::Validation(format!("reshape 备份设备 role {disk} 不可用"))
                })?;
                let member = monitor.members.get(disk).ok_or_else(|| {
                    RaidError::Validation(format!("reshape 备份缺少 role {disk} 元数据"))
                })?;
                let sector = member
                    .data_offset
                    .checked_add(
                        (first_stripe + stripe).saturating_mul(u64::from(monitor.current_chunk)),
                    )
                    .ok_or_else(|| RaidError::Validation("reshape 备份偏移超出支持范围".into()))?;
                let offset = sector
                    .checked_mul(512)
                    .ok_or_else(|| RaidError::Validation("reshape 备份偏移超出支持范围".into()))?;
                source.read_exact_at(buffer, offset)?;
                destination.write_all(buffer)?;
            }
        }
        Ok(())
    })();
    unsafe { dealloc(pointer, layout) };
    result
}

fn write_backup_part(
    monitor: &ReshapeMonitor,
    backup: &mut BackupSuperblock,
    part: usize,
    array_start: u64,
    length_sectors: u64,
    sources: &mut [Option<File>],
    destination: &mut File,
) -> Result<()> {
    let destination_offset = if part == 0 {
        BACKUP_DATA_OFFSET
    } else {
        BACKUP_DATA_OFFSET
            .checked_add(
                monitor
                    .backup_blocks
                    .checked_mul(512)
                    .ok_or_else(|| RaidError::Validation("reshape 备份偏移超出支持范围".into()))?,
            )
            .ok_or_else(|| RaidError::Validation("reshape 备份偏移超出支持范围".into()))?
    };
    backup_reshape_data(
        monitor,
        sources,
        array_start,
        length_sectors,
        destination,
        destination_offset,
    )?;
    backup.set_part(part, array_start, length_sectors);
    backup.write_to(destination)
}

fn advance_reshape(
    monitor: &ReshapeMonitor,
    action_file: &mut File,
    completed_file: &mut File,
    suspend_lo: &mut File,
    suspend_hi: &mut File,
    backup_point: u64,
    wait_point: u64,
    suspend_point: &mut u64,
    progress: &mut u64,
) -> Result<bool> {
    let old_progress = *progress;
    let array_size = monitor
        .component_size
        .checked_mul(u64::from(monitor.before_data))
        .ok_or_else(|| RaidError::Validation("reshape 阵列容量超出支持范围".into()))?;
    let need_backup = if monitor.before_data == monitor.after_data {
        array_size
    } else {
        monitor.backup_blocks
    };
    let advancing = monitor.after_data >= monitor.before_data;
    if advancing {
        if old_progress <= *suspend_point {
            suspend_lo.write_all(old_progress.to_string().as_bytes())?;
        }
    } else if old_progress >= *suspend_point {
        suspend_hi.write_all(old_progress.to_string().as_bytes())?;
    }
    let read_offset = old_progress / u64::from(monitor.before_data);
    let write_offset = old_progress / u64::from(monitor.after_data);
    let write_range = u64::from(monitor.target_chunk);
    let progressed = read_offset
        .checked_mul(u64::from(monitor.after_data))
        .ok_or_else(|| RaidError::Validation("reshape 进度超出支持范围".into()))?;
    let mut max_progress = if read_offset < write_offset + write_range {
        backup_point
    } else {
        progressed
    };
    let mut target = 64u64
        .saturating_mul(1024)
        .saturating_mul(2)
        .saturating_mul(u64::from(monitor.before_data.min(monitor.after_data)))
        / monitor.backup_blocks;
    target = target.max(2).saturating_mul(monitor.backup_blocks);
    if need_backup > old_progress && *suspend_point < old_progress.saturating_add(target) {
        *suspend_point = if need_backup < suspend_point.saturating_add(2 * target) {
            need_backup
        } else if suspend_point.saturating_add(2 * target) < array_size {
            suspend_point.saturating_add(2 * target)
        } else {
            array_size
        };
        *suspend_point = (*suspend_point).min(monitor.suspend_limit);
        suspend_hi.write_all(suspend_point.to_string().as_bytes())?;
        max_progress = max_progress.min(*suspend_point);
    }
    max_progress /= u64::from(monitor.after_data);
    max_progress /= u64::from(monitor.target_chunk);
    max_progress *= u64::from(monitor.target_chunk);
    max_progress /= u64::from(monitor.current_chunk);
    max_progress *= u64::from(monitor.current_chunk);
    max_progress = max_progress.min(monitor.component_size);
    let wait_point = wait_point / u64::from(monitor.after_data);
    try_write_sync_max(&monitor.name, max_progress)?;

    let mut completed = read_reshape_completed(completed_file)?;
    if completed.is_none() {
        if matches!(read_reshape_action(action_file)?.as_str(), "idle" | "none") {
            return Ok(false);
        }
        return Err(RaidError::Validation(
            "reshape 尚未完成，但 sync_completed 不可用".into(),
        ));
    }
    while completed.unwrap() < max_progress && completed.unwrap() < wait_point {
        if !read_reshape_action(action_file)?.starts_with("reshape") {
            break;
        }
        wait_for_reshape_change(completed_file)?;
        completed = read_reshape_completed(completed_file)?;
        if completed.is_none() {
            break;
        }
    }
    let completed = match completed {
        Some(completed) => completed,
        None => {
            if matches!(read_reshape_action(action_file)?.as_str(), "idle" | "none") {
                return Ok(false);
            }
            return Err(RaidError::Validation("reshape 同步进度变为不可用".into()));
        }
    };
    if completed == 0 && matches!(read_reshape_action(action_file)?.as_str(), "idle" | "none") {
        if let Some(position) = read_reshape_position(&monitor.name)? {
            *progress = position;
            return Ok(need_backup > old_progress);
        }
        return Ok(false);
    }
    let completed = completed / u64::from(monitor.target_chunk) * u64::from(monitor.target_chunk);
    *progress = completed
        .checked_mul(u64::from(monitor.after_data))
        .ok_or_else(|| RaidError::Validation("reshape 同步进度超出支持范围".into()))?;
    Ok(need_backup > old_progress)
}

fn wait_for_reshape_start(action_file: &mut File, completed_file: &mut File) -> Result<bool> {
    loop {
        let action = read_reshape_action(action_file)?;
        if matches!(action.as_str(), "idle" | "none") {
            return Ok(false);
        }
        if action.starts_with("reshape") && read_reshape_completed(completed_file)?.is_some() {
            return Ok(true);
        }

        // 与上游 reshape_array() 一样，先通过 mdstat/sync_completed 确认
        // reshape 线程已经启动，再进入 critical-section 协调。过早写
        // suspend_hi 会与内核线程初始化竞争，并在后段丢失恢复计数。
        let mut exceptions = unsafe {
            let mut descriptors = std::mem::zeroed();
            libc::FD_ZERO(&mut descriptors);
            libc::FD_SET(completed_file.as_raw_fd(), &mut descriptors);
            descriptors
        };
        let timeout = libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        let ready = unsafe {
            libc::pselect(
                completed_file.as_raw_fd() + 1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut exceptions,
                &timeout,
                std::ptr::null(),
            )
        };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
}

fn run_reshape_monitor(monitor: ReshapeMonitor) -> Result<()> {
    // monitor 子进程自行以只读方式打开成员：fd 数字依赖进程 fd 表，
    // 无法跨越 fork+exec 由 JSON payload 传递（否则会被 serde skip 反序
    // 列化丢弃或 CLOEXEC 关闭）；自开同时覆盖首次启动与 --continue 重生。
    let mut sources: Vec<Option<File>> = (0..monitor.before_disks as usize).map(|_| None).collect();
    for member in &monitor.members {
        sources[member.role as usize] = Some(open_block_readonly(&member.path)?);
    }
    if !md_sysfs(&monitor.name).exists() || !reshape_monitor_matches(&monitor) {
        return Ok(());
    }
    if matches!(
        read_sysfs(&monitor.name, "sync_action").as_deref(),
        Some("idle" | "none")
    ) {
        return Ok(());
    }
    // 以检查点边车文件为 flock 目标：同一恢复现场只允许一个 monitor，
    // monitor 被 kill 时内核自动释放，--continue 可重新获锁接管。
    let monitor_lock = monitor
        .checkpoint_file
        .as_ref()
        .and_then(|path| OpenOptions::new().append(true).open(path).ok());
    if let Some(file) = &monitor_lock {
        if try_exclusive_flock(file).is_err() {
            eprintln!(
                "raidman-mdadm: reshape monitor: 已有 monitor 正在处理 {}，本进程退出",
                monitor.backup_file.display()
            );
            return Ok(());
        }
    }
    let sysfs = md_sysfs(&monitor.name);
    let action_path = sysfs.join("sync_action");
    let mut action_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&action_path)
        .or_else(|_| OpenOptions::new().read(true).open(&action_path))?;
    let mut completed_file = OpenOptions::new()
        .read(true)
        .open(sysfs.join("sync_completed"))?;
    let mut suspend_lo = OpenOptions::new()
        .write(true)
        .open(sysfs.join("suspend_lo"))?;
    let mut suspend_hi = OpenOptions::new()
        .write(true)
        .open(sysfs.join("suspend_hi"))?;
    let mut sync_min = OpenOptions::new()
        .write(true)
        .open(sysfs.join("sync_min"))?;
    if !wait_for_reshape_start(&mut action_file, &mut completed_file)?
        || !reshape_monitor_matches(&monitor)
    {
        return Ok(());
    }

    let mut destination = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&monitor.backup_file)?;
    let mut backup = if monitor.restore_backup {
        // 恢复模式：保留磁盘上已有的 critical-section 槽位，不重置头部；
        // 新 monitor 从内核当前位置继续，旧槽位会在进度越过后被例行清除。
        let mut bytes = [0u8; BACKUP_SUPERBLOCK_BYTES];
        destination.seek(SeekFrom::Start(0))?;
        destination.read_exact(&mut bytes)?;
        BackupSuperblock { bytes }
    } else {
        let backup = BackupSuperblock::new(monitor.array_uuid, monitor.backup_blocks);
        backup.write_to(&mut destination)?;
        backup
    };
    let chunk = u64::from(monitor.current_chunk);
    let before_data = u64::from(monitor.before_data);
    let stripes = monitor.backup_blocks / chunk / before_data;
    if stripes == 0 {
        return Err(RaidError::Validation(
            "reshape critical-section 备份不足一个旧 stripe".into(),
        ));
    }
    let array_size = monitor
        .component_size
        .checked_mul(u64::from(monitor.after_data))
        .ok_or_else(|| RaidError::Validation("reshape 阵列容量超出支持范围".into()))?;
    let mut backup_point = 0u64;
    let mut suspend_point = 0u64;
    let mut progress = 0u64;
    let mut part = 0usize;
    let mut last_advanced = Instant::now();
    let mut last_progress = 0u64;
    let mut stall_warned_at = Duration::ZERO;

    let result = (|| -> Result<()> {
        loop {
            if !md_sysfs(&monitor.name).exists() || !reshape_monitor_matches(&monitor) {
                return Ok(());
            }
            let (part_start, part_length) = backup.part(part);
            let wait_point = if part_length > 0 {
                part_start.saturating_add(part_length)
            } else {
                array_size
            };
            let need_backup = advance_reshape(
                &monitor,
                &mut action_file,
                &mut completed_file,
                &mut suspend_lo,
                &mut suspend_hi,
                backup_point,
                wait_point,
                &mut suspend_point,
                &mut progress,
            )?;

            // 停滞可观测性：内核 reshape 进度长时间零推进（例如命中
            // recovery_active 泄漏死锁）时输出告警，便于运维及时发现。
            if progress != last_progress {
                last_progress = progress;
                last_advanced = Instant::now();
                stall_warned_at = Duration::ZERO;
            } else {
                let stalled = last_advanced.elapsed();
                if stalled >= Duration::from_secs(600)
                    && stalled - stall_warned_at >= Duration::from_secs(300)
                {
                    stall_warned_at = stalled;
                    eprintln!(
                        "raidman-mdadm: reshape monitor: {} 进度在 {} 秒内停留在 {} 扇区",
                        monitor.name,
                        stalled.as_secs(),
                        progress
                    );
                }
            }

            for index in 0..2 {
                let (start, length) = backup.part(index);
                if length > 0 && progress >= start.saturating_add(length) {
                    backup.clear_part(index);
                    backup.write_to(&mut destination)?;
                }
            }

            if !need_backup {
                if matches!(
                    read_reshape_action(&mut action_file)?.as_str(),
                    "idle" | "none"
                ) {
                    return Ok(());
                }
                write_sysfs(&monitor.name, "sync_max", "max")?;
                return Ok(());
            }

            // 上方已对 !need_backup 提前返回，这里必然处于备份阶段
            loop {
                if backup.part(part).1 != 0 {
                    break;
                }
                let offset = backup_point / before_data;
                let mut actual_stripes = stripes;
                if offset >= monitor.component_size {
                    break;
                }
                let available = (monitor.component_size - offset) / chunk;
                actual_stripes = actual_stripes.min(available);
                let suspended = suspend_point / before_data;
                if offset.saturating_add(actual_stripes.saturating_mul(chunk)) > suspended {
                    break;
                }
                if actual_stripes == 0 {
                    break;
                }
                let array_start = offset
                    .checked_mul(before_data)
                    .ok_or_else(|| RaidError::Validation("reshape 备份偏移超出支持范围".into()))?;
                let length = actual_stripes
                    .checked_mul(chunk)
                    .and_then(|value| value.checked_mul(before_data))
                    .ok_or_else(|| RaidError::Validation("reshape 备份长度超出支持范围".into()))?;
                write_backup_part(
                    &monitor,
                    &mut backup,
                    part,
                    array_start,
                    length,
                    &mut sources,
                    &mut destination,
                )?;
                part ^= 1;
                backup_point = backup_point
                    .checked_add(length)
                    .ok_or_else(|| RaidError::Validation("reshape 备份进度超出支持范围".into()))?;
            }
        }
    })();

    if result.is_err() {
        let _ = write_sysfs(&monitor.name, "sync_max", "max");
        let _ = write_sysfs(&monitor.name, "sync_action", "idle");
    }
    finish_reshape_monitor(
        &monitor.name,
        &mut suspend_lo,
        &mut suspend_hi,
        &mut sync_min,
    );
    if result.is_ok() {
        let _ = fs::remove_file(&monitor.backup_file);
        // 上游 Grow.c:3590：reshape 成功后连 /run/mdadm 下的备份登记软链一起删除。
        let _ = fs::remove_file(backup_link_path(&monitor.name));
    }
    result
}

fn spawn_reshape_monitor(monitor: &ReshapeMonitor) -> Result<()> {
    // 预检成员在 reshape 开始前可读（fail-fast）；真正的备份读取由
    // monitor 子进程自行打开成员文件完成，不再跨越进程传递 fd。
    let mut files = Vec::with_capacity(monitor.members.len());
    for member in &monitor.members {
        files.push(open_block_readonly(&member.path)?);
    }
    drop(files);
    let executable = std::env::current_exe()?;
    let payload = serde_json::to_string(monitor)?;
    let mut command = Command::new(executable);
    command
        .env(RESHAPE_MONITOR_ENV, payload)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .process_group(0);
    command.spawn().map_err(|source| RaidError::Spawn {
        program: "reshape monitor".into(),
        source,
    })?;
    Ok(())
}

fn start_reshape(
    name: &str,
    before_level: i32,
    before_disks: u32,
    after_level: i32,
    after_disks: u32,
    monitor: ReshapeMonitor,
) -> Result<()> {
    let before_data = level_data_disks(before_level, before_disks);
    let after_data = level_data_disks(after_level, after_disks);
    if after_data == 0 {
        return Err(RaidError::Validation("目标阵列没有数据设备".into()));
    }
    let component_sectors = read_sysfs(name, "component_size")
        .and_then(|value| value.parse::<u64>().ok())
        .map(|kib| kib.saturating_mul(2))
        .unwrap_or(0);
    if component_sectors == 0 {
        return Err(RaidError::Validation(
            "无法确定组件容量，不能启动 reshape monitor".into(),
        ));
    }
    let progress = if after_data < before_data {
        component_sectors.saturating_mul(u64::from(after_data))
    } else {
        0
    };
    if after_data < before_data {
        write_sysfs(name, "reshape_direction", "backwards")?;
    }
    write_sysfs(name, "suspend_lo", i64::MAX.to_string())?;
    write_sysfs(name, "suspend_hi", progress.to_string())?;
    write_sysfs(name, "suspend_lo", progress.to_string())?;
    let sync_min = if before_data <= after_data {
        progress / u64::from(after_data)
    } else {
        component_sectors
            .saturating_mul(u64::from(after_data))
            .saturating_sub(progress)
            / u64::from(after_data)
    };
    // Adding a member can briefly leave MD_RECOVERY_RUNNING set even after
    // the array has been frozen.  Retry the same checkpoint write instead of
    // turning that transient kernel state into a failed grow.
    write_sysfs_retry(name, "sync_min", sync_min.to_string(), 5)?;
    // 与上游 start_reshape() 一致：在启动 reshape 前解除同步上限。
    // monitor 只负责后续 critical-section 协调，不通过 0→max 窗口改变
    // 内核恢复计数器的启动时序。
    write_sysfs_retry(name, "sync_max", "max", 5)?;
    write_sysfs_retry(name, "sync_action", "reshape", 5)?;
    if let Err(error) = spawn_reshape_monitor(&monitor) {
        let _ = write_sysfs(name, "sync_max", "max");
        let _ = write_sysfs(name, "sync_action", "idle");
        return Err(error);
    }
    Ok(())
}

fn takeover_target_disks(current_level: i32, target_level: i32, current_disks: u32) -> Result<u32> {
    let target = match (current_level, target_level) {
        (5, 6) => current_disks.checked_add(1),
        (4, 5) | (5, 4) => Some(current_disks),
        _ => None,
    };
    target.ok_or_else(|| {
        RaidError::Validation(format!(
            "不支持在线塑造 {} → {}",
            level_name(current_level),
            level_name(target_level)
        ))
    })
}

fn supports_component_resize(level: i32) -> bool {
    matches!(level, 1 | 4 | 5 | 6 | 10)
}

// 上游 Grow.c 的 --grow --array-size：只写 sysfs array_size（单位 KiB），
// 成功时不输出任何内容；越界与非法值分别见下面的两处报错。
fn grow_array_size(name: &str, value: &str) -> Result<()> {
    let size = parse_array_size(value)?;
    // 上游先按成员容量算上限，超了直接报 too large（退出码 1），
    // 不让内核的 EINVAL 泄成 “写入 sysfs 失败” 噪音。
    if let (Ok(requested), Some(limit)) = (size.parse::<u64>(), array_size_limit(name)) {
        if requested > limit {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: --array-size setting is too large.".into(),
            });
        }
    }
    write_sysfs(name, "array_size", size)
}

/// component_size（KiB）× 数据盘数：与内核算出的默认呈现容量一致，
/// 用作 --array-size 的上限。sysfs 读不到时返回 None，交给内核校验。
fn array_size_limit(name: &str) -> Option<u64> {
    let component = read_sysfs(name, "component_size")?
        .trim()
        .parse::<u64>()
        .ok()?;
    let level = read_sysfs(name, "level").unwrap_or_default();
    let disks = read_sysfs(name, "raid_disks")?.trim().parse::<u64>().ok()?;
    let factor = match level.trim() {
        "raid4" | "raid5" => disks.saturating_sub(1),
        "raid6" => disks.saturating_sub(2),
        "raid10" => disks / 2,
        _ => 1,
    };
    component.checked_mul(factor.max(1))
}

// 上游 Parse.c 的 --array-size 取值（单位 KiB）：strtoull(base=0) + 后缀
// k/m/g 换算、s 按 512B 扇区折半；`max` 写成内核的 "default"；0 与
// 其余后缀（实测 4b、min、bogus）按同一文案以退出码 2 拒绝。
fn parse_array_size(value: &str) -> Result<String> {
    let text = value.trim();
    if text.eq_ignore_ascii_case("max") {
        return Ok("default".to_string());
    }
    let (digits, suffix) = match text.chars().last() {
        Some(last) if !last.is_ascii_digit() => {
            (text[..text.len() - last.len_utf8()].to_string(), last)
        }
        _ => (text.to_string(), '0'),
    };
    let number = match digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => digits.parse::<u64>().ok(),
    };
    let kib = match (number, suffix) {
        (Some(number), '0') | (Some(number), 'k') | (Some(number), 'K') => Some(number),
        (Some(number), 'm') | (Some(number), 'M') => number.checked_mul(1024),
        (Some(number), 'g') | (Some(number), 'G') => number.checked_mul(1024 * 1024),
        (Some(number), 's') | (Some(number), 'S') => Some(number / 2),
        _ => None,
    };
    match kib {
        Some(size) if size > 0 => Ok(size.to_string()),
        _ => Err(RaidError::Command {
            code: 2,
            stderr: format!("mdadm: invalid array size: {value}"),
        }),
    }
}

/// 可被 reshape 直接顶替的备用盘：内核磁盘表里还没有目标角色（raid_disk < 0）
/// 且未被标 faulty/removed 的成员。上游 --grow 就是靠它们凑满目标盘数。
fn reshape_usable_spares(members: &[KernelMember]) -> usize {
    members
        .iter()
        .filter(|member| {
            member.disk.raid_disk < 0 && member.disk.state & (DISK_FAULTY | DISK_REMOVED) == 0
        })
        .count()
}

/// 上游 mdadm 的 MAP_DIR：reshape 期间的备份登记目录。
const RUN_MDADM_DIR: &str = "/run/mdadm";

/// 不给 --backup-file 时的默认备份位置：对齐上游使用 /run/mdadm，目录不可建时
/// 退回 /tmp，路径带上 pid 避免与上一次中断的残留碰撞。
fn default_reshape_backup_path(name: &str) -> PathBuf {
    let dir = if std::fs::create_dir_all(RUN_MDADM_DIR).is_ok() {
        RUN_MDADM_DIR
    } else {
        "/tmp"
    };
    PathBuf::from(dir).join(format!("mdadm-grow-{name}.{}.backup", std::process::id()))
}

/// 上游 Grow.c make_backup()：/run/mdadm 下按阵列名固定命名的备份登记软链，
/// 中断后 --assemble / --grow --continue（含上游 mdadm）都靠它找回 critical section。
fn backup_link_path(name: &str) -> PathBuf {
    PathBuf::from(RUN_MDADM_DIR).join(format!("backup_file-{name}"))
}

/// 上游 Grow.c:1196：备份文件本身不在 /run/mdadm 下时登记一个软链，登记失败
/// 只报错不中止 reshape（上游同样继续）。
fn record_backup_link(name: &str, backup: &Path) -> Option<String> {
    if backup.starts_with(RUN_MDADM_DIR) {
        return None;
    }
    let _ = fs::create_dir_all(RUN_MDADM_DIR);
    std::os::unix::fs::symlink(backup, backup_link_path(name))
        .err()
        .map(|error| {
            format!(
                "mdadm: Recording backup file in {RUN_MDADM_DIR} failed: {}\n",
                os_error_text(&error)
            )
        })
}

fn grow(command: &MdCommand) -> Result<CommandOutput> {
    let array = array_path(command)?;
    let name = md_name(&array)?;
    let _lock = ArrayLock::acquire(&array, "grow")?;
    let file = open_block(&array, false)?;
    let info = get_array_info(&file)?;
    if info.major_version == 0 {
        return Err(RaidError::Validation(
            "无持久超级块的阵列暂不支持 grow".into(),
        ));
    }
    let mut members = kernel_members(&file, &name);
    let old_disks = info.raid_disks as u32;
    let target_level = command
        .option("--level")
        .map(|value| {
            level_number(value)
                .ok_or_else(|| RaidError::Validation(format!("不支持的 RAID 级别: {value}")))
        })
        .transpose()?
        .unwrap_or(info.level);
    let additions = command.member_devices();
    // 上游 mdadm --grow 会把阵列里已有的 spare 算进目标盘数（先 --add 一块备用盘
    // 再 raid5→raid6 是最常见用法），这里用同一个口径放宽“必须显式给设备”的要求。
    let spares = reshape_usable_spares(&members);
    let level_change = target_level != info.level;
    let target_disks = if let Some(value) = command.option("--raid-devices") {
        parse_count(Some(value), "--raid-devices")?
            .ok_or_else(|| RaidError::Validation("--raid-devices 必须为正整数".into()))?
    } else if level_change {
        takeover_target_disks(info.level, target_level, old_disks)?
    } else {
        old_disks.saturating_add(additions.len() as u32)
    };
    let shape_change = !level_change
        && (target_disks != old_disks
            || command.option("--chunk").is_some()
            || command.option("--layout").is_some());
    if target_disks < old_disks {
        return Err(RaidError::Validation(format!(
            "不支持在线塑造 {} → {}：不能减少 raid-devices",
            level_name(info.level),
            level_name(target_level)
        )));
    }

    if command.is_flag("--continue") {
        return grow_continue(&array, &name, command);
    }
    // --array-size 只调整阵列对上层呈现的容量（写 sysfs array_size），不改变成员
    // 几何，因此单独处理；与形状/级别/容量变更组合仍未实现。
    if let Some(value) = command.option("--array-size") {
        if level_change
            || shape_change
            || !additions.is_empty()
            || command.option("--size").is_some()
        {
            return Err(RaidError::Validation(
                "--array-size 暂不支持与级别、形状、成员容量或新增设备变更同时使用".into(),
            ));
        }
        grow_array_size(&name, value)?;
        return Ok(CommandOutput::success(String::new()));
    }
    if !level_change && !shape_change && command.option("--size").is_none() && additions.is_empty()
    {
        return Err(RaidError::Validation(
            "grow 需要指定 size、array-size、level、raid-devices、chunk、layout 或新增设备".into(),
        ));
    }

    let backup_path = match command.option("--backup-file").map(PathBuf::from) {
        Some(path) => {
            if path.exists() {
                return Err(RaidError::Validation(
                    "--backup-file 必须指向尚不存在的文件".into(),
                ));
            }
            Some(path)
        }
        // 上游不给 --backup-file 时自己在 /run/mdadm 下建临时备份并在 reshape
        // 结束后删除，这里保持“可以不填”的语义，路径按阵列名与 pid 唯一化。
        None if level_change || shape_change => Some(default_reshape_backup_path(&name)),
        None => None,
    };

    if level_change {
        let expected = takeover_target_disks(info.level, target_level, old_disks)?;
        if target_disks != expected {
            return Err(RaidError::Validation(format!(
                "{} → {} 的目标 raid-devices 必须为 {expected}",
                level_name(info.level),
                level_name(target_level)
            )));
        }
        let minimum = match target_level {
            4 | 5 => 3,
            6 => 4,
            _ => 1,
        };
        if target_disks < minimum {
            return Err(RaidError::Validation(format!(
                "目标级别至少需要 {minimum} 个设备"
            )));
        }
        let required_additions = target_disks.saturating_sub(old_disks);
        if additions.len() as u32 + (spares as u32) < required_additions {
            return Err(RaidError::Validation(format!(
                "级别迁移需要 {required_additions} 块新增设备，当前提供 {} 块（另有 {spares} 块备用盘）",
                additions.len()
            )));
        }
        if command.option("--size").is_some()
            || command.option("--chunk").is_some()
            || command.option("--layout").is_some()
        {
            return Err(RaidError::Validation(
                "级别迁移暂不支持同时修改 size、chunk 或 layout".into(),
            ));
        }
    } else if shape_change {
        if !matches!(target_level, 4 | 5 | 6) {
            return Err(RaidError::Validation(format!(
                "不支持在线塑造 {} → {}：Linux md 不支持该级别的在线形状迁移，请停机后离线重建",
                level_name(info.level),
                level_name(target_level)
            )));
        }
        if target_disks < old_disks {
            return Err(RaidError::Validation(
                "当前实现不支持减少 raid-devices".into(),
            ));
        }
        let minimum = match target_level {
            4 | 5 => 3,
            6 => 4,
            _ => 1,
        };
        if target_disks < minimum {
            return Err(RaidError::Validation(format!(
                "目标级别至少需要 {minimum} 个设备"
            )));
        }
        if target_disks - old_disks > additions.len() as u32 + (spares as u32) {
            return Err(RaidError::Validation(format!(
                "新增设备数量不足以达到目标 raid-devices（尚缺 {} 块）",
                target_disks - old_disks - additions.len() as u32 - (spares as u32)
            )));
        }
        if command.option("--size").is_some() {
            return Err(RaidError::Validation(
                "容量调整与形状迁移不能在同一次操作中执行".into(),
            ));
        }
    }

    if command.option("--size").is_some() && !supports_component_resize(info.level) {
        return Err(RaidError::Validation(format!(
            "{} 不支持在线调整组件容量；RAID0/linear 等请停机后离线重建",
            level_name(info.level)
        )));
    }
    let current_component_size = read_sysfs(&name, "component_size")
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|kib| kib.checked_mul(2))
        .or_else(|| {
            array_base_superblock(&members)
                .ok()
                .map(|superblock| superblock.size)
        })
        .ok_or_else(|| RaidError::Validation("无法读取当前组件容量".into()))?;
    let target_size = command
        .option("--size")
        .map(|value| {
            if value.eq_ignore_ascii_case("max") {
                let mut available = None;
                for member in members.iter().filter(|member| {
                    member.disk.raid_disk >= 0 && member.disk.raid_disk < info.raid_disks
                }) {
                    let path = member.path.as_ref().ok_or_else(|| {
                        RaidError::Validation("无法解析活动成员，不能计算最大容量".into())
                    })?;
                    let size = Superblock::read(path)?.data_size;
                    available = Some(available.map_or(size, |current: u64| current.min(size)));
                }
                available.ok_or_else(|| RaidError::Validation("阵列没有可用的活动成员".into()))
            } else {
                parse_size_sectors(value)
            }
        })
        .transpose()?;
    if let Some(sectors) = target_size {
        let current = current_component_size;
        if sectors == 0 || sectors < current {
            return Err(RaidError::Validation(
                "size 必须大于零且不能小于当前成员容量".into(),
            ));
        }
        if sectors % 2 != 0 {
            return Err(RaidError::Validation(
                "组件容量必须为偶数个扇区（sysfs 以 KiB 为单位）".into(),
            ));
        }
        for member in members
            .iter()
            .filter(|member| member.disk.raid_disk >= 0 && member.disk.raid_disk < info.raid_disks)
        {
            let path = member.path.as_ref().ok_or_else(|| {
                RaidError::Validation("无法解析活动成员，不能验证目标容量".into())
            })?;
            if sectors > Superblock::read(path)?.data_size {
                return Err(RaidError::Validation(
                    "目标 size 超过成员可用数据容量".into(),
                ));
            }
        }
        if info.chunk_size_sectors() != 0 && sectors % u64::from(info.chunk_size_sectors()) != 0 {
            return Err(RaidError::Validation(
                "目标 size 必须是当前 chunk size 的整数倍".into(),
            ));
        }
    }

    let current_chunk = info.chunk_size_sectors();
    let target_chunk = match command.option("--chunk") {
        Some(value) => parse_chunk(Some(value), target_level)?,
        None => current_chunk,
    };
    if (level_change || shape_change) && target_chunk == 0 {
        return Err(RaidError::Validation("无法确定当前阵列 chunk size".into()));
    }
    let target_layout = if let Some(layout) = command.option("--layout") {
        parse_layout(target_level, Some(layout))?
    } else if info.level == 5 && target_level == 6 {
        map_raid5_layout_to_raid6(info.layout as u32)?
    } else if info.level == 6 && target_level == 5 {
        match info.layout as u32 {
            16 => 0,
            17 => 1,
            18 => 2,
            19 => 3,
            20 => 4,
            5 => 5,
            0..=4 => info.layout as u32,
            value => {
                return Err(RaidError::Validation(format!(
                    "无法映射当前 RAID6 布局: {value}"
                )))
            }
        }
    } else {
        info.layout as u32
    };
    let current_layout = info.layout as u32;
    let backup_blocks = if level_change || shape_change {
        Some(
            reshape_backup_blocks(
                current_component_size,
                current_chunk,
                target_chunk,
                level_data_disks(info.level, old_disks),
                level_data_disks(target_level, target_disks),
            )
            .ok_or_else(|| {
                RaidError::Validation("无法计算 reshape critical-section 大小".into())
            })?,
        )
    } else {
        None
    };
    let checkpoint_path = backup_path
        .as_ref()
        .map(|path| reshape_checkpoint_path(path));

    let base = array_base_superblock(&members)?;
    let member_number_start = if level_change {
        target_disks
    } else {
        old_disks
    };
    let mut addition_plans = Vec::new();
    if !additions.is_empty() {
        let mut preview = members.clone();
        for value in &additions {
            let path = device_path(value);
            let flags = command
                .device_flags
                .get(*value)
                .map(MemberFlags::from_flags)
                .unwrap_or_default();
            // 与上游 Manage_add() 一致：grow 新成员先以 spare 写入超级块并
            // 通过 ADD_NEW_DISK 添加，内核在 SET_ARRAY_INFO 后才分配目标角色。
            let plan = prepare_spare(
                &path,
                &preview,
                &base,
                member_number_start,
                None,
                flags,
                command.is_flag("--force"),
            )?
            .ok_or_else(|| RaidError::Validation(format!("设备已经是阵列成员: {value}")))?;
            push_planned_member(&mut preview, &path, plan.disk);
            addition_plans.push(plan);
        }
    }
    if command.is_flag("--test") {
        return Ok(success("grow test passed"));
    }

    // 冻结前确认同步动作已落定；静默阵列直接放行，避免每次 grow 固定多等 50ms
    // 稳定窗口（sync_min/sync_max 写入另有重试护栏）。
    ensure_quiescent(&name)?;
    let degraded = read_sysfs(&name, "degraded")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or_else(|| (info.raid_disks - info.active_disks).max(0) as u32);
    if degraded != 0 {
        return Err(RaidError::Validation(
            "降级阵列必须先完成重建，不能执行 grow".into(),
        ));
    }
    let mut notes: Vec<String> = Vec::new();
    // 上游 Grow.c 的 stderr 提示（pr_err），与我们的检查点说明分开累计。
    // 上游的备份提示出现在 “level changed / added” 之后（那些来自更早的 Manage
    // 与 metadata_resize 阶段），先攒着，等前面的行入队后再追加。
    let mut backup_notes: Vec<String> = Vec::new();
    if let Some(path) = &backup_path {
        let checkpoint = checkpoint_path
            .as_ref()
            .ok_or_else(|| RaidError::Validation("无法确定 reshape 检查点路径".into()))?;
        write_reshape_checkpoint(checkpoint, &array, &file, &info, &members, None)?;
        if let Some(blocks) = backup_blocks {
            // 上游 Grow.c:3423：仅当数据盘数变化（条带必须真正重排）时才提示备份量。
            if level_data_disks(info.level, old_disks)
                != level_data_disks(target_level, target_disks)
            {
                backup_notes.push(format!(
                    "mdadm: Need to backup {}K of critical section..\n",
                    blocks / 2
                ));
            }
            prepare_reshape_backup_file(path, &file, &members, blocks)?;
            backup_notes.extend(record_backup_link(&name, path));
        }
    }
    let mut executed_additions: Vec<SparePlan> = Vec::new();

    freeze_array(&name)?;
    let mutation = (|| -> Result<CommandOutput> {
        if level_change {
            write_sysfs(&name, "level", level_name(target_level))?;
            // 上游 Grow.c:3001-3002 impose_level()，门槛 verbose >= 0。
            if verbosity(command) >= 0 {
                notes.push(format!(
                    "mdadm: level of {} changed to {}\n",
                    array.display(),
                    level_name(target_level)
                ));
            }
        }
        let clean_boundaries = if addition_plans.is_empty() {
            Vec::new()
        } else {
            capture_clean_metadata_boundaries(&members, &base, info.raid_disks)?
        };
        if !addition_plans.is_empty() {
            for plan in addition_plans {
                execute_spare(&file, &plan)?;
                // 上游 Manage_add() 在 grow 加盘时同样打 “added <dev>”（Grow.c 复用），门槛 verbose >= 0。
                if verbosity(command) >= 0 {
                    notes.push(format!("mdadm: added {}\n", plan.path.display()));
                }
                executed_additions.push(plan);
            }
            members = kernel_members(&file, &name);
            wait_for_clean_metadata_after_add(&clean_boundaries)?;
        }
        notes.append(&mut backup_notes);

        if let Some(sectors) = target_size {
            if sectors > current_component_size {
                for member in members.iter().filter(|member| {
                    member.disk.raid_disk >= 0 && member.disk.raid_disk < info.raid_disks
                }) {
                    let sysfs = member.sysfs.as_ref().ok_or_else(|| {
                        RaidError::Validation("无法解析活动成员的 sysfs 目录".into())
                    })?;
                    write_sysfs_path(&sysfs.join("size"), (sectors / 2).to_string())?;
                }
                write_sysfs(&name, "component_size", (sectors / 2).to_string())?;
                if command.is_flag("--assume-clean") {
                    write_sysfs(&name, "resync_start", "none")?;
                }
            }
            // 上游 Grow.c:2151-2162：重新读取内核实际接受的组件容量（KB）再提示。
            let current_kb = current_component_size / 2;
            let applied_kb = read_sysfs(&name, "component_size")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(sectors / 2);
            if verbosity(command) >= 0 {
                notes.push(if applied_kb == current_kb {
                    format!(
                        "mdadm: component size of {} unchanged at {current_kb}K\n",
                        array.display()
                    )
                } else {
                    format!(
                        "mdadm: component size of {} has been set to {applied_kb}K\n",
                        array.display()
                    )
                });
            }
        }

        let checkpoint = backup_path
            .as_ref()
            .map(|path| format!("; checkpoint {}", path.display()))
            .unwrap_or_default();
        // 检查点说明是项目扩展，上游没有对应行；--verbose 时才输出，默认只给上游原文。
        let extra = |line: String| {
            Ok(CommandOutput {
                stdout: String::new(),
                stderr: if verbosity(command) > 0 {
                    format!("{}{line}\n", notes.concat())
                } else {
                    notes.concat()
                },
                exit_code: 0,
            })
        };
        if !level_change && !shape_change {
            unfreeze_array(&name)?;
            return extra(format!(
                "raidman-mdadm: array {} grown{checkpoint}",
                array.display()
            ));
        }

        let target_chunk_bytes = u64::from(target_chunk)
            .checked_mul(512)
            .ok_or_else(|| RaidError::Validation("目标 chunk size 超出支持范围".into()))?;
        let current_chunk_bytes = u64::from(current_chunk).saturating_mul(512);
        // 上游 update_cache_size() 以 max(chunk,new_chunk) 的 4 个条带为主、critical section
        // 地板值兜底（Grow.c:2839-2845）；不足时内核直接以 ENOSPC 拒绝改写几何。
        let reshape_data_disks = level_data_disks(info.level, old_disks)
            .min(level_data_disks(target_level, target_disks))
            .max(1);
        ensure_reshape_stripe_cache(
            &name,
            current_chunk_bytes.max(target_chunk_bytes),
            u64::from(reshape_data_disks),
            backup_blocks.unwrap_or(0),
        )?;

        if !level_change && target_chunk == current_chunk && target_layout == current_layout {
            let mut shape = get_array_info(&file)?;
            shape.raid_disks = target_disks as i32;
            set_array_info_full(&file, shape)?;
        } else {
            write_sysfs(&name, "chunk_size", target_chunk_bytes.to_string())?;
            write_sysfs(&name, "layout", target_layout.to_string())?;
            write_sysfs(&name, "raid_disks", target_disks.to_string())?;
        }
        let monitor = build_reshape_monitor(
            &name,
            base.array_uuid,
            info.level,
            info.layout as u32,
            old_disks,
            target_level,
            target_disks,
            current_chunk,
            target_chunk,
            &members,
            backup_path
                .as_deref()
                .ok_or_else(|| RaidError::Validation("reshape 需要备份文件".into()))?,
            checkpoint_path.as_deref(),
        )?;
        // 先持久化 monitor 定义再启动内核 reshape：父进程或 monitor 随后
        // 异常死亡时，--continue 才能从磁盘完整重建 critical-section 协调。
        if let (Some(path), Some(backup)) = (checkpoint_path.as_ref(), backup_path.as_ref()) {
            update_reshape_checkpoint_monitor(path, backup, &file, &members, &monitor)?;
        }
        start_reshape(
            &name,
            info.level,
            old_disks,
            target_level,
            target_disks,
            monitor,
        )?;

        extra(format!(
            "raidman-mdadm: array {} reshape started{checkpoint}",
            array.display()
        ))
    })();
    match mutation {
        Ok(output) => Ok(output),
        Err(error) => {
            // 尽力回滚，顺序与变更相反：移除已添加盘 → 恢复目标几何 → 恢复级别 → 解冻。
            // 上游 mdadm 无自动回滚；回滚各步均为 best-effort，失败时仍需管理员核对。
            for plan in executed_additions.iter().rev() {
                if let Ok(numbers) = DeviceNumber::from_path(&plan.path) {
                    let _ = hot_remove_disk(&file, numbers);
                }
            }
            if shape_change {
                let mut shape = get_array_info(&file)?;
                shape.raid_disks = info.raid_disks;
                let _ = set_array_info_full(&file, shape);
            }
            if level_change {
                let _ = write_sysfs(&name, "level", level_name(info.level));
            }
            let _ = unfreeze_array(&name);
            Err(error)
        }
    }
}

// 在已存在的检查点中回写 monitor 定义（含最终备份文件路径与目标几何）。
// 检查点创建时 reshape 几何尚未计算完成（checkpoint_monitor 为 None），
// 故分两步写入：这里接收 build_reshape_monitor 的产物并填入。
fn update_reshape_checkpoint_monitor(
    path: &Path,
    backup_file: &Path,
    array_file: &File,
    members: &[KernelMember],
    monitor: &ReshapeMonitor,
) -> Result<()> {
    let mut payload = fs::read(path).map_err(RaidError::Io)?;
    // 旧版检查点可能是流式 writer 产生的小块写，并发读者可能截到半截 JSON；
    // 这里用与写入相同的单次写策略覆盖。
    let mut checkpoint: ReshapeCheckpoint = match serde_json::from_slice(&payload) {
        Ok(checkpoint) => checkpoint,
        Err(_) => {
            // 最后兜底：等待小片写落盘后重试一次
            std::thread::sleep(Duration::from_millis(50));
            payload = fs::read(path).map_err(RaidError::Io)?;
            serde_json::from_slice(&payload)?
        }
    };
    let mut monitor = monitor.clone();
    monitor.backup_file = backup_file.to_path_buf();
    checkpoint.checkpoint_monitor = Some(monitor);
    let mut forbidden_devices = vec![array_file.metadata()?.rdev()];
    for member in members {
        if let Some(member_path) = member.path.as_ref() {
            if let Ok(metadata) = fs::metadata(member_path) {
                forbidden_devices.push(metadata.rdev());
            }
        }
    }
    // create_new 无法覆盖：先删除旧检查点再独占重建；窗口极短且仅同机 root 可见。
    fs::remove_file(path).map_err(RaidError::Io)?;
    write_checkpoint_file(path, &forbidden_devices, &checkpoint)
}

fn validate_continue_command(command: &MdCommand) -> Result<()> {
    if command.option("--level").is_some()
        || command.option("--raid-devices").is_some()
        || command.option("--size").is_some()
        || !command.member_devices().is_empty()
    {
        return Err(RaidError::Validation(
            "--continue 不能与级别、容量或新增设备参数组合".into(),
        ));
    }
    if command.option("--backup-file").is_some() {
        return Err(RaidError::Validation(
            "--continue 不接受新的 --backup-file 检查点".into(),
        ));
    }
    Ok(())
}

fn grow_continue(array: &Path, name: &str, command: &MdCommand) -> Result<CommandOutput> {
    validate_continue_command(command)?;
    let (checkpoint_path, checkpoint) = locate_reshape_checkpoint(name)?;
    let mut monitor = checkpoint.checkpoint_monitor.clone().ok_or_else(|| {
        RaidError::Validation(format!(
            "检查点 {} 由旧版本创建，缺少恢复所需的 monitor 定义",
            checkpoint_path.display()
        ))
    })?;
    if !monitor.backup_file.exists() {
        return Err(RaidError::Validation(format!(
            "备份文件 {} 已丢失，无法安全续跑 reshape",
            monitor.backup_file.display()
        )));
    }
    validate_reshape_backup_file(&mut monitor, &checkpoint.members)?;
    // monitor 存活检查：边车文件上的 flock 由活动 monitor 持有，能上锁说明
    // 上一个 monitor 已死亡（内核在进程退出时自动释放）。
    if let Some(file) = monitor
        .checkpoint_file
        .as_ref()
        .and_then(|path| OpenOptions::new().append(true).open(path).ok())
    {
        if try_exclusive_flock(&file).is_err() {
            return Err(RaidError::Validation(
                "reshape monitor 仍在运行，无需续跑；如需接管请先确认并终止旧进程".into(),
            ));
        }
    }

    // 中断现场可能残留冻结窗口：先复位，使内核等待中的 I/O 与 reshape 线程解除阻塞。
    let _ = write_sysfs(name, "suspend_lo", "0");
    let _ = write_sysfs(name, "suspend_hi", "0");
    let _ = write_sysfs(name, "sync_max", "max");
    let action = read_sysfs(name, "sync_action").unwrap_or_default();
    if !matches!(action.as_str(), "reshape" | "idle" | "none") {
        return Err(RaidError::Validation(format!(
            "sync_action={action} 不是中断的 reshape，不能续跑"
        )));
    }
    let current_level = read_sysfs(name, "level")
        .and_then(|value| level_number(value.trim()))
        .ok_or_else(|| RaidError::Validation("无法读取当前阵列级别".into()))?;
    let current_disks = read_sysfs(name, "raid_disks")
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let current_chunk_bytes = read_sysfs(name, "chunk_size")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    // 硬校验：内核当前目标几何必须与检查点记录一致，否则续跑会造成错误布局。
    if current_level != monitor.after_level
        || current_disks != monitor.after_disks
        || current_chunk_bytes != u64::from(monitor.target_chunk) * 512
    {
        return Err(RaidError::Validation(format!(
            "内核当前几何(级别 {current_level}, 设备 {current_disks}, chunk {current_chunk_bytes})与检查点记录的 reshape 目标不一致，拒绝续跑"
        )));
    }
    if matches!(action.as_str(), "idle" | "none") {
        write_sysfs(name, "sync_action", "reshape")?;
    }
    let executable = std::env::current_exe()?;
    let payload = serde_json::to_string(&monitor)?;
    let mut respawn = Command::new(executable);
    respawn
        .env(RESHAPE_MONITOR_ENV, payload)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .process_group(0);
    if let Err(error) = respawn.spawn() {
        let _ = write_sysfs(name, "sync_max", "max");
        let _ = write_sysfs(name, "sync_action", "idle");
        return Err(RaidError::Spawn {
            program: "reshape monitor".into(),
            source: error,
        });
    }
    Ok(success(format!(
        "array {} reshape continued from checkpoint {}",
        array.display(),
        checkpoint_path.display()
    )))
}

// 在当前目录与 /dev/shm 搜索属于该阵列的 reshape 检查点边车文件。
fn locate_reshape_checkpoint(name: &str) -> Result<(PathBuf, ReshapeCheckpoint)> {
    let expected_uuid = read_sysfs(name, "array_uuid")
        .map(|value| value.trim().replace(':', "").to_lowercase())
        .filter(|value| value.len() == 32)
        .ok_or_else(|| {
            RaidError::Validation(format!("无法读取 {name} 的 array_uuid，不能定位检查点"))
        })?;
    let mut candidates: Vec<PathBuf> = Vec::new();
    for directory in [PathBuf::from("."), PathBuf::from("/dev/shm")] {
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if file_name.ends_with(".raidman-checkpoint.json") {
                    candidates.push(path);
                }
            }
        }
    }
    let mut matches = Vec::new();
    for path in candidates {
        let Ok(payload) = fs::read(&path) else {
            continue;
        };
        let Ok(checkpoint) = serde_json::from_slice::<ReshapeCheckpoint>(&payload) else {
            continue;
        };
        if checkpoint.magic != CHECKPOINT_MAGIC
            || checkpoint.version != CHECKPOINT_VERSION
            || checkpoint.kind != "pre-reshape-metadata"
        {
            continue;
        }
        if checkpoint.array_uuid.replace(':', "").to_lowercase() == expected_uuid {
            matches.push((path, checkpoint));
        }
    }
    match matches.len() {
        0 => Err(RaidError::Validation(format!(
            "未在当前目录或 /dev/shm 找到 {name} 的 reshape 检查点（*.raidman-checkpoint.json）；请切换到备份文件所在目录后重试"
        ))),
        1 => Ok(matches.remove(0)),
        _ => Err(RaidError::Validation(format!(
            "找到 {name} 的多个候选检查点，无法确定续跑现场；请只保留一个 *.raidman-checkpoint.json"
        ))),
    }
}

// 校验备份文件头并装载槽位；成员节点路径变化时按 device_uuid 重新定位。
fn validate_reshape_backup_file(
    monitor: &mut ReshapeMonitor,
    members: &[CheckpointMember],
) -> Result<()> {
    let mut header = [0u8; BACKUP_SUPERBLOCK_BYTES];
    let mut file = File::open(&monitor.backup_file).map_err(RaidError::Io)?;
    file.read_exact(&mut header).map_err(RaidError::Io)?;
    if &header[..16] != b"md_backup_data-1" && &header[..16] != b"md_backup_data-2" {
        return Err(RaidError::Validation(format!(
            "备份文件 {} 不是 md_backup_data 格式",
            monitor.backup_file.display()
        )));
    }
    if header[16..32] != monitor.array_uuid {
        return Err(RaidError::Validation(
            "备份文件记录的阵列 UUID 与检查点不一致，拒绝续跑".into(),
        ));
    }
    // 与 prepare_reshape_backup_file / 上游 reshape_open_backup_file 一致：
    // 创建时即写入 (backup_blocks+8)*512 字节（含 512B 头部与 4096B 预留区），
    // 备份过程中的实际写入会让文件继续增长，因此该值是最小合法长度。
    let expected_bytes = (monitor.backup_blocks + 8).saturating_mul(512);
    let actual_size = file.metadata()?.len();
    if actual_size < expected_bytes {
        return Err(RaidError::Validation(format!(
            "备份文件 {} 长度 {actual_size} 小于预期 {expected_bytes}，疑似损坏",
            monitor.backup_file.display()
        )));
    }
    for member in &mut monitor.members {
        if fs::metadata(&member.path).is_ok() {
            continue;
        }
        let device_uuid = members
            .iter()
            .find(|record| record.raid_disk == i32::from(member.role))
            .and_then(|record| parse_uuid(&record.device_uuid).ok())
            .ok_or_else(|| {
                RaidError::Validation(format!(
                    "成员 {} 不存在且检查点缺少其 device_uuid 记录",
                    member.path.display()
                ))
            })?;
        member.path = find_member_by_device_uuid(device_uuid).ok_or_else(|| {
            RaidError::Validation(format!(
                "成员 {} 不存在且无法按 device_uuid 重新定位",
                member.path.display()
            ))
        })?;
    }
    monitor.restore_backup = true;
    Ok(())
}

fn find_member_by_device_uuid(device_uuid: [u8; 16]) -> Option<PathBuf> {
    if device_uuid == [0u8; 16] {
        return None;
    }
    let entries = fs::read_dir("/sys/block").ok()?;
    for entry in entries.flatten() {
        let disk_name = entry.file_name();
        let disk_name = disk_name.to_string_lossy().to_string();
        if disk_name.starts_with("md") || disk_name.starts_with("dm-") {
            continue;
        }
        let mut candidates = vec![format!("/dev/{disk_name}")];
        if let Ok(partitions) = fs::read_dir(entry.path()) {
            for partition in partitions.flatten() {
                let name = partition.file_name();
                let name = name.to_string_lossy().to_string();
                if name.starts_with(&disk_name) && name[disk_name.len()..].starts_with('p') {
                    candidates.push(format!("/dev/{name}"));
                }
            }
        }
        for candidate in candidates {
            let path = Path::new(&candidate);
            let Ok(file) = open_block_readonly(path) else {
                continue;
            };
            let mut sector = [0u8; 512];
            // 1.2 超级块魔数位于 4096 偏移；只读一小段，不干扰阵列。
            if file.read_exact_at(&mut sector, 4096).is_err() {
                continue;
            }
            if u32::from_le_bytes(sector[0..4].try_into().ok()?) != MD_SB_MAGIC {
                continue;
            }
            let Ok(superblock) = Superblock::read(path) else {
                continue;
            };
            if superblock.device_uuid == device_uuid {
                return Some(path.to_path_buf());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_upstream_reshape_suspend_range() {
        assert_eq!(
            reshape_suspend_hi(131072, 5, 3, 5, 4, 1024, 1024),
            Some(6144)
        );
        assert_eq!(
            reshape_suspend_hi(131072, 5, 4, 5, 4, 1024, 2048),
            Some(393216)
        );
        assert_eq!(
            reshape_suspend_hi(131072, 5, 3, 6, 4, 1024, 1024),
            Some(262144)
        );
        assert_eq!(reshape_suspend_hi(131072, 5, 4, 5, 3, 1024, 1024), None);
    }

    #[test]
    fn raid6_suffixed_layouts_keep_fixed_q_mapping() {
        // 上游 restripe.c 将 16..20 作为独立的 *-6 布局处理；
        // 不能把它们归一化成 0..4，否则数据盘映射会完全不同。
        assert_eq!(geo_map(0, 0, 4, 6, 16), Some(0));
        assert_eq!(geo_map(1, 0, 4, 6, 16), Some(1));
        assert_eq!(geo_map(2, 0, 4, 6, 16), Some(3));
        assert_eq!(geo_map(-2, 0, 4, 6, 16), Some(3));

        assert_eq!(geo_map(0, 0, 4, 6, 0), Some(1));
        assert_eq!(geo_map(1, 0, 4, 6, 0), Some(2));
        assert_eq!(geo_map(2, 0, 4, 6, 0), Some(3));
        assert_eq!(geo_map(-2, 0, 4, 6, 0), Some(0));

        assert_eq!(geo_map(-2, 0, 4, 6, 20), Some(3));
        assert_eq!(geo_map(0, 0, 4, 6, 20), Some(1));
    }

    #[test]
    fn persistent_metadata_header_reads_clean_boundary_fields() {
        let mut bytes = [0u8; 216];
        bytes[0..4].copy_from_slice(&MD_SB_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        bytes[16..32].copy_from_slice(&[0x11; 16]);
        bytes[160..164].copy_from_slice(&7u32.to_le_bytes());
        bytes[168..184].copy_from_slice(&[0x22; 16]);
        bytes[200..208].copy_from_slice(&42u64.to_le_bytes());
        bytes[208..216].copy_from_slice(&u64::MAX.to_le_bytes());

        let header = PersistentMetadataHeader::parse(&bytes).unwrap();
        assert_eq!(header.array_uuid, [0x11; 16]);
        assert_eq!(header.device_uuid, [0x22; 16]);
        assert_eq!(header.dev_number, 7);
        assert_eq!(header.events, 42);
        assert_eq!(header.resync_offset, u64::MAX);

        bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert!(PersistentMetadataHeader::parse(&bytes).is_err());
    }

    #[test]
    fn new_member_numbers_follow_mdadm_allocation_order() {
        fn member(number: i32) -> KernelMember {
            KernelMember {
                disk: KernelDiskInfo {
                    number,
                    raid_disk: -1,
                    ..KernelDiskInfo::default()
                },
                path: None,
                sysfs: None,
            }
        }

        let members = vec![member(0), member(1), member(2)];
        assert_eq!(next_member_number(&members, 3, None).unwrap(), 3);
        assert_eq!(next_member_number(&members, 4, None).unwrap(), 4);
        assert_eq!(next_member_number(&members, 3, Some(7)).unwrap(), 7);

        let mut full = members;
        full.push(member(3));
        full.push(member(4));
        assert_eq!(next_member_number(&full, 3, None).unwrap(), 5);
        assert!(next_member_number(&full, 1920, None).is_err());
    }

    #[test]
    fn brief_detail_lines_match_upstream_conf_format() {
        let info = ArrayInfo {
            major_version: 1,
            minor_version: 2,
            level: 1,
            raid_disks: 2,
            nr_disks: 3,
            ..ArrayInfo::default()
        };
        let uuid = "d24ebcef:4ebdf39d:dd1c55db:67ffde8b";
        let devices = vec![
            "/dev/loop18".to_string(),
            "/dev/loop17".to_string(),
            "/dev/loop19".to_string(),
        ];
        // 上游实测：ARRAY 行用命令行设备名，字段顺序 metadata → spares → UUID。
        assert_eq!(
            brief_detail_line(false, "/dev/md100", &info, &devices, 0, uuid, false),
            format!("ARRAY /dev/md100 metadata=1.2 UUID={uuid}\n")
        );
        // 降级/非活动阵列关键字切换为 INACTIVE-ARRAY；spare 按 disk.state==0 计数。
        assert_eq!(
            brief_detail_line(true, "/dev/md100", &info, &devices, 1, uuid, false),
            format!("INACTIVE-ARRAY /dev/md100 metadata=1.2 spares=1 UUID={uuid}\n")
        );
        // -v 追加 level/num-devices，并另起一行输出排序后的 devices=。
        assert_eq!(
            brief_detail_line(false, "/dev/md100", &info, &devices, 1, uuid, true),
            format!(
                "ARRAY /dev/md100 level=raid1 num-devices=2 metadata=1.2 spares=1 UUID={uuid}\n   devices=/dev/loop17,/dev/loop18,/dev/loop19\n"
            )
        );
        // 无超级块（拿不到 UUID）时仍输出可用的前缀字段。
        assert_eq!(
            brief_detail_line(false, "/dev/md100", &info, &[], 0, "", false),
            "ARRAY /dev/md100 metadata=1.2\n"
        );
    }

    #[test]
    fn detail_inactive_keyword_follows_kernel_array_state() {
        // 内核可读写/只读活动态不算 inactive；读不到（设备已消失）算 inactive。
        assert!(!detail_state_is_inactive(Some("clean")));
        assert!(!detail_state_is_inactive(Some("active-idle")));
        assert!(!detail_state_is_inactive(Some("readonly")));
        assert!(!detail_state_is_inactive(Some("clear")));
        assert!(detail_state_is_inactive(Some("inactive")));
        assert!(detail_state_is_inactive(Some("suspended")));
        assert!(detail_state_is_inactive(None));
    }

    #[test]
    fn brief_examine_lines_keep_upstream_spacing() {
        let uuid = "d24ebcef:4ebdf39d:dd1c55db:67ffde8b";
        let devices = vec!["/dev/loop17".to_string(), "/dev/loop18".to_string()];
        // 实测形态：/dev/md/<name> 与 metadata= 各带一个尾随空格，因此中间是两个空格。
        assert_eq!(
            format_brief_examine(Some("100"), "1.2", 1, 2, uuid, 0, &devices, false),
            format!("ARRAY /dev/md/100  metadata=1.2 UUID={uuid}\n")
        );
        // spares 另起一行，三个空格缩进；-v 时 devices 与 spares 同行。
        assert_eq!(
            format_brief_examine(Some("100"), "1.2", 1, 2, uuid, 1, &devices, false),
            format!("ARRAY /dev/md/100  metadata=1.2 UUID={uuid}\n   spares=1\n")
        );
        assert_eq!(
            format_brief_examine(Some("100"), "1.2", 1, 2, uuid, 1, &devices, true),
            format!("ARRAY /dev/md/100  level=raid1 metadata=1.2 num-devices=2 UUID={uuid}\n   spares=1   devices=/dev/loop17,/dev/loop18\n")
        );
        // set_name 无冒号时用整个名字；空名字不输出 /dev/md 段。
        assert_eq!(examine_array_name("raidman-native:100"), Some("100"));
        assert_eq!(examine_array_name("plain"), Some("plain"));
        assert_eq!(examine_array_name("host:"), None);
        assert_eq!(examine_array_name(""), None);
        // 元数据版本按 super_offset 判定。
        assert_eq!(metadata_version_from_offset(0), "1.1");
        assert_eq!(metadata_version_from_offset(8), "1.2");
        assert_eq!(metadata_version_from_offset(9), "1.0");
    }

    #[test]
    fn minimum_operable_matches_upstream_enough() {
        // raid1 只要一块在役就能读写；raid5/6 分别少一块/两块校验；raid10 折半。
        assert_eq!(minimum_operable(1, 2), 1);
        assert_eq!(minimum_operable(1, 5), 1);
        assert_eq!(minimum_operable(5, 4), 3);
        assert_eq!(minimum_operable(4, 3), 2);
        assert_eq!(minimum_operable(6, 4), 2);
        assert_eq!(minimum_operable(6, 2), 1);
        assert_eq!(minimum_operable(10, 4), 2);
        assert_eq!(minimum_operable(0, 3), 3);
    }

    #[test]
    fn array_size_values_follow_upstream_parser() {
        // VM 实测：max 在内核侧就是 "default"（按成员容量自动），不是字面 max。
        assert_eq!(parse_array_size("max").unwrap(), "default");
        assert_eq!(parse_array_size("MAX").unwrap(), "default");
        assert_eq!(parse_array_size(" 16384 ").unwrap(), "16384");
        assert_eq!(parse_array_size("64M").unwrap(), "65536");
        assert_eq!(parse_array_size("8s").unwrap(), "4");
        assert_eq!(parse_array_size("0x2000").unwrap(), "8192");
        // 上游实测：0、min 与不支持的后缀都是 “invalid array size”，退出码 2。
        for value in ["0", "min", "bogus", "-1", "4b"] {
            let error = parse_array_size(value).unwrap_err();
            match error {
                RaidError::Command { code, stderr } => {
                    assert_eq!(code, 2, "{value}");
                    assert_eq!(stderr, format!("mdadm: invalid array size: {value}"));
                }
                other => panic!("{value} 应返回命令错误，实际为 {other:?}"),
            }
        }
    }

    #[test]
    fn default_data_offset_matches_mdadm_geometry() {
        let sectors = 256 * 1024 * 1024 / 512;
        assert_eq!(default_data_offset(sectors, 128), 2048);
        assert_eq!(default_data_offset(sectors, 1024), 4096);
        assert_eq!(default_data_offset(sectors, 2048), 6144);
        assert_eq!(default_data_offset(sectors, 4096), 10240);
        assert_eq!(default_data_offset(sectors, 8192), 18432);
        assert_eq!(default_data_offset(sectors, 16384), 34816);
    }

    #[test]
    fn scan_implies_brief_only_below_very_verbose() {
        fn parsed(args: &[&str]) -> MdCommand {
            MdCommand::parse(&args.iter().map(|item| item.to_string()).collect::<Vec<_>>())
                .unwrap_or_else(|error| panic!("{args:?} 应能解析: {error}"))
        }
        let plain = parsed(&["--examine", "--scan"]);
        assert_eq!(verbose_level(&plain), 0);
        assert!(brief_requested(&plain));
        // 单个 -v 仍不够，只有 -vv / --verbose --verbose 才回到完整 dump。
        assert_eq!(verbose_level(&parsed(&["--examine", "-v", "--scan"])), 1);
        assert!(brief_requested(&parsed(&["--examine", "-v", "--scan"])));
        assert!(!brief_requested(&parsed(&["--examine", "-vv", "--scan"])));
        assert!(!brief_requested(&parsed(&[
            "--detail",
            "--verbose",
            "--verbose",
            "--scan"
        ])));
        // 非 --scan 时不会被隐含成 brief，单设备 --examine 仍是完整输出。
        assert!(!brief_requested(&parsed(&["--examine", "/dev/sda1"])));
        assert!(brief_requested(&parsed(&["--examine", "-b", "/dev/sda1"])));
    }

    #[test]
    fn slot_scan_only_stops_on_full_sysfs_agreement() {
        // sysfs 没有枚举到任何成员（目录不可读/无 dev-* 条目）时必须全量扫描。
        assert!(!slot_scan_can_stop_early(0, false, 0));
        // 数量对齐且逐个匹配上 sysfs 条目才允许早停。
        assert!(slot_scan_can_stop_early(4, false, 4));
        // 还没扫满不能停，否则可能漏掉尚未遍历到的槽位。
        assert!(!slot_scan_can_stop_early(4, false, 3));
        // 一旦有成员在 sysfs 里找不到对应条目，快照就不再可信，退回全量扫描。
        assert!(!slot_scan_can_stop_early(4, true, 4));
    }

    #[test]
    fn quiet_subtracts_from_verbose_like_upstream() {
        fn parsed(args: &[&str]) -> MdCommand {
            MdCommand::parse(&args.iter().map(|item| item.to_string()).collect::<Vec<_>>())
                .unwrap_or_else(|error| panic!("{args:?} 应能解析: {error}"))
        }
        // 上游 mdadm.c 把 -v / -q 累加到同一个 c.verbose，最终可以为负。
        assert_eq!(verbosity(&parsed(&["--create", "/dev/md127"])), 0);
        assert_eq!(verbosity(&parsed(&["--create", "-v", "/dev/md127"])), 1);
        assert_eq!(verbosity(&parsed(&["--create", "-q", "/dev/md127"])), -1);
        assert_eq!(verbosity(&parsed(&["--create", "-qq", "/dev/md127"])), -2);
        assert_eq!(
            verbosity(&parsed(&["--create", "--quiet", "/dev/md127"])),
            -1
        );
        // -v -q 相互抵消后仍是默认级别，提示照旧输出。
        assert_eq!(
            verbosity(&parsed(&["--create", "-v", "-q", "/dev/md127"])),
            0
        );
        // 设备名里的 q 不参与计数，`--` 之后的参数不再解析。
        assert_eq!(verbosity(&parsed(&["--create", "/dev/quantum"])), 0);
        assert_eq!(verbosity(&parsed(&["--create", "-q", "--", "-v"])), -1);
        // 上游门槛 “runstop != 1 || verbose >= 0”：--run 配 --quiet 时告警整段跳过。
        assert!(advisory_visible(&parsed(&["--create", "/dev/md127"])));
        assert!(!advisory_visible(&parsed(&["--create", "--run", "-q"])));
        assert!(advisory_visible(&parsed(&[
            "--create", "--run", "-v", "-q"
        ])));
    }

    #[test]
    fn metadata_version_follows_upstream_sysfs_parsing() {
        // --build 的非持久阵列 sysfs 报 "none"：上游按 major=-1 + 空文本处理，
        // Detail.c 因此留空 Version 并省略 Preferred Minor / Persistence。
        assert_eq!(parse_metadata_version("none\n"), (-1, String::new()));
        assert_eq!(parse_metadata_version("unknown"), (-1, String::new()));
        assert_eq!(
            parse_metadata_version("external:imsm"),
            (-1, "imsm".to_string())
        );
        assert_eq!(parse_metadata_version("1.2"), (1, "1.2".to_string()));
        assert_eq!(parse_metadata_version("0.90"), (0, "0.90".to_string()));
    }

    #[test]
    fn critical_section_backup_size_matches_upstream_notice() {
        // VM 实测：raid5(3 盘, chunk 512K) → raid5(4 盘)，上游提示
        // “Need to backup 3072K of critical section..”。
        let chunk_sectors = (512 * 1024 / 512) as u32;
        let blocks = reshape_backup_blocks(
            64 * 1024 * 2,
            chunk_sectors,
            chunk_sectors,
            level_data_disks(5, 3),
            level_data_disks(5, 4),
        )
        .unwrap();
        assert_eq!(blocks / 2, 3072);
        // raid5(3) → raid6(4) 的数据盘数不变（2→2），上游不打印该行。
        assert_eq!(level_data_disks(5, 3), level_data_disks(6, 4));
    }

    #[test]
    fn backup_link_path_matches_upstream_map_dir_entry() {
        // 上游 Grow.c make_backup()：/run/mdadm/backup_file-<devnm>。
        assert_eq!(
            backup_link_path("md124"),
            PathBuf::from("/run/mdadm/backup_file-md124")
        );
    }

    #[test]
    fn upstream_message_wording_matches_mdadm_pr_err_text() {
        // 256 MiB loop + 1 MiB data_offset → 261120 KiB 空闲，64 MiB 阵列触发 >1% 告警。
        let members = vec![
            (PathBuf::from("/dev/loop13"), 524_288u64),
            (PathBuf::from("/dev/loop14"), 524_288u64),
        ];
        let warning = largest_drive_warning(&members, 2048, 0, 1, 131_072)
            .expect("64 MiB 阵列应触发大磁盘告警");
        assert_eq!(
            warning,
            "mdadm: largest drive (/dev/loop13) exceeds size (65536K) by more than 1%\n"
        );
        // RAID0 不检查；尺寸接近满容（差距 <1%）时也不提示。
        assert!(largest_drive_warning(&members, 2048, 0, 0, 131_072).is_none());
        assert!(largest_drive_warning(&members, 2048, 0, 1, 522_176).is_none());
        // chunk 对齐后仍超过 1%：raid5 默认 512 KiB chunk。
        assert!(largest_drive_warning(&members, 2048, 1024, 5, 131_072).is_some());

        let array = PathBuf::from("/dev/md124");
        assert_eq!(
            manage_message(Some("--add"), "loop15", None, &array, Some(2)),
            "added /dev/loop15"
        );
        assert_eq!(
            manage_message(Some("--re-add"), "/dev/loop13", None, &array, Some(0)),
            "re-added /dev/loop13"
        );
        assert_eq!(
            manage_message(Some("--remove"), "/dev/loop13", None, &array, Some(0)),
            "hot removed /dev/loop13 from /dev/md124"
        );
        assert_eq!(
            manage_message(Some("--fail"), "/dev/loop13", None, &array, Some(0)),
            "set /dev/loop13 faulty in /dev/md124"
        );
        assert_eq!(
            manage_message(
                Some("--replace"),
                "/dev/loop13",
                Some("/dev/loop15"),
                &array,
                Some(1)
            ),
            "Marked /dev/loop15 in /dev/md124 as replacement for device 1"
        );
        // 只有成员标志变更（无动作）时维持原提示。
        assert_eq!(
            manage_message(None, "/dev/loop15", None, &array, Some(2)),
            "updated flags on /dev/loop15"
        );
    }

    #[test]
    fn detail_test_health_codes_follow_mdadm_semantics() {
        let info = ArrayInfo {
            level: 1,
            raid_disks: 2,
            layout: 0,
            ..ArrayInfo::default()
        };
        let healthy = vec![
            KernelMember {
                disk: KernelDiskInfo {
                    raid_disk: 0,
                    state: DISK_ACTIVE | DISK_SYNC,
                    ..KernelDiskInfo::default()
                },
                path: None,
                sysfs: None,
            },
            KernelMember {
                disk: KernelDiskInfo {
                    raid_disk: 1,
                    state: DISK_ACTIVE | DISK_SYNC,
                    ..KernelDiskInfo::default()
                },
                path: None,
                sysfs: None,
            },
        ];
        assert_eq!(detail_health_code(&info, &healthy), 0);
        assert_eq!(detail_health_code(&info, &healthy[..1]), 1);
        assert_eq!(detail_health_code(&info, &[]), 2);

        let raid5 = ArrayInfo {
            level: 5,
            raid_disks: 3,
            ..ArrayInfo::default()
        };
        let mut raid5_members = Vec::new();
        for role in 0..3 {
            raid5_members.push(KernelMember {
                disk: KernelDiskInfo {
                    raid_disk: role,
                    state: DISK_ACTIVE | DISK_SYNC,
                    ..KernelDiskInfo::default()
                },
                path: None,
                sysfs: None,
            });
        }
        assert_eq!(detail_health_code(&raid5, &raid5_members), 0);
        assert_eq!(detail_health_code(&raid5, &raid5_members[..2]), 1);
        assert_eq!(detail_health_code(&raid5, &raid5_members[..1]), 2);

        let raid0 = ArrayInfo {
            level: 0,
            raid_disks: 3,
            ..ArrayInfo::default()
        };
        assert_eq!(detail_health_code(&raid0, &raid5_members[..2]), 2);
    }

    #[test]
    fn detail_export_sanitizes_device_keys() {
        assert_eq!(export_device_key("dev-loop13"), "dev_loop13");
        assert_eq!(export_device_key("dev-dm-8"), "dev_dm_8");
    }

    #[test]
    fn member_state_words_follow_mdadm_order() {
        let info = ArrayInfo {
            level: 1,
            raid_disks: 2,
            ..ArrayInfo::default()
        };
        let disk = KernelDiskInfo {
            number: 0,
            major: 7,
            minor: 13,
            raid_disk: 0,
            state: DISK_ACTIVE | DISK_SYNC,
        };
        let mut output = String::new();
        write_detail_member(&mut output, &disk, Some(Path::new("/dev/loop13")), &info);
        assert_eq!(
            output,
            "       0       7       13        0      active sync   /dev/loop13\n"
        );

        // 空槽的哨兵行：number 为 -、raid_disk 保留槽位号、状态只有 removed。
        let hole = KernelDiskInfo {
            number: -1,
            major: 0,
            minor: 0,
            raid_disk: 1,
            state: DISK_REMOVED,
        };
        let mut output = String::new();
        write_detail_member(&mut output, &hole, None, &info);
        assert_eq!(output, "       -       0        0        1      removed\n");

        // 后备且已被分配槽位的设备同时带 rebuilding，raid10 还要追加 set-X。
        let spare = KernelDiskInfo {
            number: 2,
            major: 7,
            minor: 15,
            raid_disk: 1,
            state: 0,
        };
        assert_eq!(member_state_words(&spare, 2, 1, 0), " spare rebuilding");
        let raid10 = ArrayInfo {
            level: 10,
            layout: 0x0102,
            raid_disks: 4,
            ..ArrayInfo::default()
        };
        let disk = KernelDiskInfo {
            number: 3,
            major: 7,
            minor: 16,
            raid_disk: 3,
            state: DISK_ACTIVE | DISK_SYNC | DISK_WRITEMOSTLY,
        };
        let mut output = String::new();
        write_detail_member(&mut output, &disk, Some(Path::new("/dev/loop16")), &raid10);
        assert_eq!(
            output,
            "       3       7       16        3      active sync set-B writemostly   /dev/loop16\n"
        );
    }

    #[test]
    fn detail_disk_slots_keep_replacement_and_spares() {
        let info = ArrayInfo {
            level: 5,
            raid_disks: 3,
            ..ArrayInfo::default()
        };
        let member = |number: i32, minor: i32, raid_disk: i32, state: i32| KernelMember {
            disk: KernelDiskInfo {
                number,
                major: 7,
                minor,
                raid_disk,
                state,
            },
            path: Some(PathBuf::from(format!("/dev/loop{minor}"))),
            sysfs: None,
        };
        let active = DISK_ACTIVE | DISK_SYNC;
        let members = vec![
            member(2, 12, 1, active),
            member(0, 10, 0, active),
            // 同一槽位的替换设备排第二个，编号比主用大（MD_DISK_REPLACEMENT = 1<<4）。
            member(3, 13, 1, active | (1 << 4)),
            member(1, 11, 2, active),
            member(4, 14, -1, 0),
        ];
        let slots = detail_disk_slots(&info, &members);
        let described: Vec<String> = slots
            .iter()
            .map(|(disk, _)| format!("{}:{}", disk.number, disk.raid_disk))
            .collect();
        // 每个 raid_disk 两个槽，空槽保留哨兵（number -1），追加设备排在最后。
        assert_eq!(
            described,
            vec!["0:0", "-1:0", "2:1", "3:1", "1:2", "-1:2", "4:-1"]
        );
    }

    #[test]
    fn member_flags_preserve_unspecified_bits_and_override_requested_bits() {
        let flags = MemberFlags {
            writemostly: Some(false),
            failfast: Some(true),
        };
        assert_eq!(flags.apply_devflags(0b11), 0b10);
        assert_eq!(MemberFlags::default().apply_devflags(0b11), 0b11);
        assert_eq!(
            flags.apply_state(DISK_ACTIVE | DISK_SYNC),
            DISK_ACTIVE | DISK_SYNC | DISK_FAILFAST
        );
    }

    #[test]
    fn faulty_members_are_not_counted_as_available_raid_roles() {
        let info = ArrayInfo {
            level: 1,
            raid_disks: 2,
            ..ArrayInfo::default()
        };
        let members = vec![KernelMember {
            disk: KernelDiskInfo {
                raid_disk: 0,
                state: DISK_ACTIVE | DISK_SYNC | DISK_FAULTY,
                ..KernelDiskInfo::default()
            },
            path: None,
            sysfs: None,
        }];
        assert_eq!(detail_health_code(&info, &members), 2);
    }

    #[test]
    fn parses_sysfs_device_numbers() {
        assert_eq!(
            parse_sysfs_device_number("259:12345"),
            Some(DeviceNumber {
                major: 259,
                minor: 12345,
            })
        );
        assert_eq!(parse_sysfs_device_number("invalid"), None);
    }

    #[test]
    fn parses_mdadm_size_units_as_sectors() {
        assert_eq!(parse_size_sectors("1M").unwrap(), 2048);
        assert_eq!(parse_size_sectors("512K").unwrap(), 1024);
        // 无后缀按 KiB（上游 parse_size 的缺省单位），显式 `s` 才是扇区
        assert_eq!(parse_size_sectors("4096").unwrap(), 8192);
        assert_eq!(parse_size_sectors("4096s").unwrap(), 4096);
    }

    #[test]
    fn computes_kernel_takeover_target_disks() {
        assert_eq!(takeover_target_disks(5, 6, 3).unwrap(), 4);
        assert!(takeover_target_disks(6, 5, 4).is_err());
        assert!(takeover_target_disks(0, 5, 3).is_err());
        assert!(takeover_target_disks(0, 4, 3).is_err());
        assert_eq!(takeover_target_disks(4, 5, 3).unwrap(), 3);
        assert!(takeover_target_disks(1, 5, 2).is_err());
    }

    #[test]
    fn raid10_layouts_use_kernel_encoding() {
        assert_eq!(parse_layout(10, None).unwrap(), 0x102);
        assert_eq!(parse_layout(10, Some("near")).unwrap(), 0x102);
        assert_eq!(parse_layout(10, Some("n2")).unwrap(), 0x102);
        assert_eq!(parse_layout(10, Some("far")).unwrap(), 0x201);
        assert_eq!(parse_layout(10, Some("f2")).unwrap(), 0x201);
        assert_eq!(parse_layout(10, Some("offset")).unwrap(), 0x10201);
        assert_eq!(parse_layout(10, Some("o2")).unwrap(), 0x10201);
        validate_raid10_layout(0x102, 4).unwrap();
        assert!(validate_raid10_layout(2, 4).is_err());
        assert!(validate_raid10_layout(0x103, 2).is_err());
    }

    #[test]
    fn assembly_force_keeps_latest_member_for_each_role() {
        fn member(device: u32, role: u16, events: u64) -> AssemblyMember {
            let mut superblock =
                Superblock::create([7; 16], "md0".into(), 5, 0, 262144, 1024, 3, 4, 2048, &[]);
            superblock.dev_number = device;
            superblock.roles[device as usize] = role;
            superblock.events = events;
            AssemblyMember {
                path: PathBuf::from(format!("/dev/test{device}")),
                superblock,
            }
        }

        let members = vec![member(0, 0, 10), member(1, 1, 9), member(2, 2, 8)];
        let latest = select_assembly_members(members.clone(), false).unwrap();
        assert_eq!(latest.len(), 1);
        assert!(validate_assembly_roles(&latest).is_err());

        let forced = select_assembly_members(members, true).unwrap();
        assert_eq!(forced.len(), 3);
        validate_assembly_roles(&forced).unwrap();
    }

    #[test]
    fn assembly_rejects_ambiguous_roles_and_geometry() {
        fn member(device: u32, role: u16) -> AssemblyMember {
            let mut superblock =
                Superblock::create([8; 16], "md0".into(), 5, 0, 262144, 1024, 3, 4, 2048, &[]);
            superblock.dev_number = device;
            superblock.roles[device as usize] = role;
            superblock.events = 10;
            AssemblyMember {
                path: PathBuf::from(format!("/dev/test{device}")),
                superblock,
            }
        }

        assert!(select_assembly_members(vec![member(0, 0), member(1, 0)], true).is_err());
        let mut members = vec![member(0, 0), member(1, 1), member(2, 2)];
        members[1].superblock.size += 2;
        assert!(validate_assembly_geometry(&members).is_err());
    }

    #[test]
    fn maps_raid5_layouts_to_raid6() {
        assert_eq!(map_raid5_layout_to_raid6(0).unwrap(), 0);
        assert_eq!(map_raid5_layout_to_raid6(2).unwrap(), 2);
        assert_eq!(map_raid5_layout_to_raid6(5).unwrap(), 5);
    }

    fn sample_checkpoint() -> ReshapeCheckpoint {
        let mut superblock =
            Superblock::create([3; 16], "md127".into(), 5, 2, 262144, 1024, 3, 3, 2048, &[]);
        superblock.dev_number = 0;
        superblock.device_uuid = [4; 16];
        superblock.data_size = 523264;
        superblock.refresh_checksum();
        ReshapeCheckpoint {
            magic: CHECKPOINT_MAGIC.into(),
            version: CHECKPOINT_VERSION,
            kind: "pre-reshape-metadata".into(),
            data_backup: false,
            created_at: 1,
            array: "/dev/md127".into(),
            array_uuid: superblock.uuid_string(),
            level: 5,
            layout: 2,
            chunk_size_sectors: 1024,
            raid_disks: 3,
            component_size_sectors: 262144,
            checkpoint_monitor: None,
            members: vec![CheckpointMember {
                device: "/dev/loop0".into(),
                major: 7,
                minor: 0,
                kernel_number: 0,
                raid_disk: 0,
                state: DISK_ACTIVE | DISK_SYNC,
                device_uuid: superblock.device_uuid_string(),
                super_offset: 8,
                events: superblock.events,
                data_size_sectors: superblock.data_size,
                superblock_hex: hex_encode(superblock.raw_bytes()),
            }],
        }
    }

    #[test]
    fn reshape_checkpoint_round_trip_preserves_raw_superblock() {
        let checkpoint = sample_checkpoint();
        let bytes = serde_json::to_vec(&checkpoint).unwrap();
        let parsed: ReshapeCheckpoint = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.magic, CHECKPOINT_MAGIC);
        assert!(!parsed.data_backup);
        assert_eq!(parsed.members.len(), 1);
        let raw = hex_decode(&parsed.members[0].superblock_hex).unwrap();
        assert_eq!(raw.len(), 4096);
        let superblock = Superblock::parse(&raw).unwrap();
        assert_eq!(superblock.uuid_string(), parsed.array_uuid);
        assert_eq!(
            superblock.device_uuid_string(),
            parsed.members[0].device_uuid
        );
        assert!(superblock.checksum_valid());
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }

    fn sample_restore_monitor(path: &Path, backup_blocks: u64) -> ReshapeMonitor {
        ReshapeMonitor {
            name: "md127".into(),
            sysfs_dev: 1,
            sysfs_ino: 2,
            backup_file: path.to_path_buf(),
            checkpoint_file: None,
            array_uuid: [7; 16],
            before_level: 5,
            before_layout: 2,
            after_level: 6,
            before_disks: 3,
            before_data: 2,
            after_disks: 4,
            after_data: 3,
            current_chunk: 1024,
            target_chunk: 1024,
            component_size: 262144,
            backup_blocks,
            suspend_limit: 65536,
            members: Vec::new(),
            restore_backup: false,
        }
    }

    #[test]
    fn restore_validation_accepts_header_preserving_slots_and_rejects_damage() {
        let directory = tempfile::tempdir().unwrap();
        let backup_blocks = 64u64;
        let path = directory.path().join("backup");
        // 文件长度取备份过程中的真实占用：头部预留区 + 两个数据槽。
        let file = File::create(&path).unwrap();
        file.set_len((backup_blocks + 8) * 512 + backup_blocks * 512)
            .unwrap();
        drop(file);
        let mut monitor = sample_restore_monitor(&path, backup_blocks);
        let mut backup = BackupSuperblock::new(monitor.array_uuid, backup_blocks);
        backup.set_part(0, 4096, 2048);
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        backup.write_to(&mut file).unwrap();
        drop(file);
        validate_reshape_backup_file(&mut monitor, &[]).unwrap();
        assert!(monitor.restore_backup);
        // 槽位必须保留，供新 monitor 继续覆盖写入前不清除
        let bytes = fs::read(&path).unwrap();
        let restored = BackupSuperblock {
            bytes: bytes[..512].try_into().unwrap(),
        };
        assert_eq!(restored.part(0), (4096, 2048));

        // 错误 UUID 必须拒绝
        let mut alien = sample_restore_monitor(&path, backup_blocks);
        alien.array_uuid = [9; 16];
        assert!(validate_reshape_backup_file(&mut alien, &[]).is_err());

        // 截断文件必须拒绝（小于创建时的 (backup_blocks+8)*512）
        let small = directory.path().join("small");
        File::create(&small).unwrap().set_len(1024).unwrap();
        let mut truncated = sample_restore_monitor(&small, backup_blocks);
        assert!(validate_reshape_backup_file(&mut truncated, &[]).is_err());

        // 非 md_backup_data 格式必须拒绝
        let foreign = directory.path().join("foreign");
        let mut file = File::create(&foreign).unwrap();
        file.set_len((backup_blocks + 8) * 512 + backup_blocks * 512)
            .unwrap();
        file.write_all(b"not-a-backup-header").unwrap();
        drop(file);
        let mut foreign_monitor = sample_restore_monitor(&foreign, backup_blocks);
        assert!(validate_reshape_backup_file(&mut foreign_monitor, &[]).is_err());
    }

    // --monitor 的观测 fixture 与 4.3 check_array() 逐分支对齐，全部走纯函数，
    // 不需要 root、真实阵列或 /proc/mdstat。
    fn observation() -> MonitorObservation {
        MonitorObservation {
            unavailable: false,
            absent: false,
            level: 1,
            utime: 1,
            working: 2,
            spare: 0,
            failed: 0,
            percent: RESYNC_NONE,
            degraded_pattern: false,
            mismatch: None,
            disks: BTreeMap::new(),
        }
    }

    fn monitored_disk(state: i32, device: &str) -> MonitorDisk {
        MonitorDisk {
            state,
            device: Some(device.to_string()),
        }
    }

    fn member_disks(entries: &[(i32, i32, &str)]) -> BTreeMap<i32, MonitorDisk> {
        entries
            .iter()
            .map(|(slot, state, device)| (*slot, monitored_disk(*state, device)))
            .collect()
    }

    fn tracked() -> MonitorTrack {
        MonitorTrack::new("/dev/md127".to_string(), false)
    }

    fn transitions(
        track: &mut MonitorTrack,
        observed: &MonitorObservation,
        increment: i32,
        test: bool,
    ) -> Vec<MonitorEvent> {
        let mut events = Vec::new();
        monitor_transitions(track, observed, increment, test, &mut events);
        events
    }

    fn event_names(events: &[MonitorEvent]) -> Vec<String> {
        events.iter().map(|event| event.name.clone()).collect()
    }

    #[test]
    fn mdstat_entries_capture_only_what_monitor_needs() {
        let text = "Personalities : [raid1] [linear] \nmd127 : active raid1 loop2[0] loop1[1]\n      1048512 blocks [2/1] [U_]\n      resync = DELAYED\nunused devices: <none>\n";
        let mdstat = mdstat_entries(text);
        let md127 = mdstat.get("md127").expect("md127 条目");
        assert_eq!(md127.level, "raid1");
        assert_eq!(md127.pattern.as_deref(), Some("U_"));
        assert!(md127.degraded_pattern());
        assert!(!md127.skippable_level());
        assert_eq!(md127.percent, RESYNC_DELAYED);

        // 上游 add_new_arrays() 只排除 raid0/linear，其它级别一律纳入监控
        let text = "md0 : active raid0 loop1[0] loop2[1]\n      2097152 blocks 0k chunk=0\n";
        let md0 = mdstat_entries(text).remove("md0").expect("md0 条目");
        assert!(md0.skippable_level());
        assert_eq!(md0.percent, RESYNC_NONE);
        // [2/1] 这类计数图案不是降级图案
        assert!(!md0.degraded_pattern());

        // 进度条里的 '=' 不能被误认成同步动作行
        let text = "md5 : active raid5 loop1[0] loop2[1] loop3[2]\n      [==========>..........]  completion = 168.52sec\n";
        let md5 = mdstat_entries(text).remove("md5").expect("md5 条目");
        assert_eq!(md5.percent, RESYNC_NONE);
        assert_eq!(md5.action, None);

        // 小数百分比按上游整数化（9.7% -> 9）
        let text = "md6 : active raid1 loop1[0] loop2[1]\n      recovery =  9.7% (6336/654720) finish=1.149min speed=1055K/sec\n";
        let md6 = mdstat_entries(text).remove("md6").expect("md6 条目");
        assert_eq!(md6.percent, 9);
        assert_eq!(md6.action.as_deref(), Some("recovery"));
    }

    #[test]
    fn monitor_event_message_matches_upstream_format() {
        let plain = MonitorEvent::new("NewArray", "/dev/md127");
        assert_eq!(
            plain.message(),
            "NewArray event detected on md device /dev/md127"
        );
        let with_disc = MonitorEvent::with_disc("Fail", "/dev/md127", Some("/dev/loop1".into()));
        assert_eq!(
            with_disc.message(),
            "Fail event detected on md device /dev/md127, component device /dev/loop1"
        );
        let with_description = MonitorEvent::wrong_level("/dev/md0");
        assert_eq!(
            with_description.message(),
            "DeviceDisappeared event detected on md device /dev/md0: Wrong-Level"
        );
        // 上游 RebuildFinished 的 disc 串自带前导空格，拼接后是双空格
        let both = MonitorEvent::with_disc(
            "RebuildFinished",
            "/dev/md127",
            Some(" mismatches found: 3 (on raid level 1)".into()),
        );
        assert_eq!(
            both.message(),
            "RebuildFinished event detected on md device /dev/md127, component device  mismatches found: 3 (on raid level 1)"
        );
    }

    #[test]
    fn monitor_first_round_reports_test_then_degraded() {
        let mut track = tracked();
        let mut observed = observation();
        observed.utime = 7;
        observed.degraded_pattern = true;
        observed.working = 1;
        let events = transitions(&mut track, &observed, 20, true);
        assert_eq!(
            event_names(&events),
            vec!["TestMessage".to_string(), "DegradedArray".to_string()]
        );
        // 首轮已同步中的阵列被上游屏蔽：RESYNC_UNKNOWN 既不触发 RebuildStarted
        // 也不触发 RebuildFinished
        assert_eq!(track.percent, RESYNC_NONE);
        assert_eq!(track.utime, 7);
        assert_eq!(track.err, 0);

        // 完全相同的状态再来一轮：上游 goto out，不重复报警
        let mut idle = observation();
        idle.utime = 7;
        idle.degraded_pattern = true;
        idle.working = 1;
        idle.percent = RESYNC_UNKNOWN;
        track.percent = RESYNC_UNKNOWN;
        assert!(transitions(&mut track, &idle, 20, false).is_empty());
    }

    #[test]
    fn monitor_error_then_available_rebuilds_baseline_as_new_array() {
        let mut track = tracked();
        // 自动纳管的条目以 err=1 起步，且不会计入 anyredundant
        track.err = 1;
        track.percent = 40;
        let mut observed = observation();
        observed.utime = 3;
        observed.degraded_pattern = true;
        let events = transitions(&mut track, &observed, 20, false);
        assert_eq!(
            event_names(&events),
            vec!["NewArray".to_string(), "DegradedArray".to_string()]
        );
        // NewArray 之后 percent 复位，80% 与 40% 同桶（increment=20）时不再报 Rebuild
        assert_eq!(track.percent, RESYNC_NONE);
        assert_eq!(track.err, 0);
    }

    #[test]
    fn monitor_rebuild_progress_uses_bucket_comparison() {
        let mut track = tracked();
        let mut idle = observation();
        idle.utime = 10;
        // 首轮 percent 是 RESYNC_UNKNOWN，上游不会把已在进行的同步报成 RebuildStarted
        idle.percent = 46;
        track.percent = RESYNC_UNKNOWN;
        assert!(transitions(&mut track, &idle, 20, false).is_empty());
        assert_eq!(track.percent, 46);

        // 46 -> 60 跨过 20 的桶界，事件名用真实百分比补零两位
        let mut advancing = observation();
        advancing.utime = 11;
        advancing.percent = 60;
        let events = transitions(&mut track, &advancing, 20, false);
        assert_eq!(event_names(&events), vec!["Rebuild60".to_string()]);
        assert_eq!(track.percent, 60);

        // 60 -> 65 仍在同一桶，上游保持静默
        let mut stalled = observation();
        stalled.utime = 12;
        stalled.percent = 65;
        assert!(transitions(&mut track, &stalled, 20, false).is_empty());

        // 结束：RESYNC_NONE 且带 mismatch 时把计数作为 disc 传出
        let mut finished = observation();
        finished.utime = 13;
        finished.percent = RESYNC_NONE;
        finished.mismatch = Some(3);
        let events = transitions(&mut track, &finished, 20, false);
        assert_eq!(event_names(&events), vec!["RebuildFinished".to_string()]);
        assert_eq!(
            events[0].message(),
            "RebuildFinished event detected on md device /dev/md127, component device  mismatches found: 3 (on raid level 1)"
        );

        // 干净结束没有 mismatches 片段
        track.percent = 90;
        let mut clean = finished.clone();
        clean.utime = 14;
        clean.mismatch = Some(0);
        let events = transitions(&mut track, &clean, 20, false);
        assert_eq!(event_names(&events), vec!["RebuildFinished".to_string()]);
        assert_eq!(
            events[0].message(),
            "RebuildFinished event detected on md device /dev/md127"
        );

        // 从空闲直接开始同步要报 RebuildStarted
        track.percent = RESYNC_NONE;
        let mut started = observation();
        started.utime = 15;
        started.percent = 5;
        let events = transitions(&mut track, &started, 20, false);
        assert_eq!(event_names(&events), vec!["RebuildStarted".to_string()]);
    }

    #[test]
    fn monitor_member_transitions_report_fail_spare_and_removal() {
        let mut track = tracked();
        track.utime = 5;
        track.percent = RESYNC_UNKNOWN;
        track.disks = member_disks(&[
            (0, DISK_ACTIVE | DISK_SYNC, "/dev/loop1"),
            (1, DISK_ACTIVE | DISK_SYNC, "/dev/loop2"),
            (2, DISK_ACTIVE, "/dev/loop3"),
        ]);

        // 槽位 0 丢失 SYNC：Fail；槽位 2 获得 SYNC：SpareActive
        let mut observed = observation();
        observed.utime = 6;
        observed.disks = member_disks(&[
            (0, DISK_ACTIVE | DISK_FAULTY, "/dev/loop1"),
            (1, DISK_ACTIVE | DISK_SYNC, "/dev/loop2"),
            (2, DISK_ACTIVE | DISK_SYNC, "/dev/loop3"),
        ]);
        let events = transitions(&mut track, &observed, 20, false);
        assert_eq!(
            event_names(&events),
            vec!["Fail".to_string(), "SpareActive".to_string()]
        );
        assert_eq!(events[0].disc.as_deref(), Some("/dev/loop1"));
        assert_eq!(events[1].disc.as_deref(), Some("/dev/loop3"));

        // 热拔除：槽位拿不到设备号时按 REMOVED 处理，并回退到上一轮记录的设备名；
        // 上一轮已经是 FAULTY（不含 SYNC）的槽位不再重复报 Fail
        let mut pulled = observation();
        pulled.utime = 7;
        pulled.disks = member_disks(&[(2, DISK_ACTIVE | DISK_SYNC, "/dev/loop3")]);
        let events = transitions(&mut track, &pulled, 20, false);
        assert_eq!(event_names(&events), vec!["Fail".to_string()]);
        assert_eq!(events[0].disc.as_deref(), Some("/dev/loop2"));

        // 备用盘自身损坏：新的 FAULTY 且设备号未变 -> FailSpare
        track
            .disks
            .insert(3, monitored_disk(DISK_ACTIVE, "/dev/loop4"));
        let mut spare_broken = pulled.clone();
        spare_broken.utime = 8;
        spare_broken
            .disks
            .insert(3, monitored_disk(DISK_ACTIVE | DISK_FAULTY, "/dev/loop4"));
        let events = transitions(&mut track, &spare_broken, 20, false);
        assert_eq!(event_names(&events), vec!["FailSpare".to_string()]);
        assert_eq!(events[0].disc.as_deref(), Some("/dev/loop4"));
    }

    #[test]
    fn monitor_member_events_need_a_previous_snapshot() {
        // 上游守卫含 st->utime：首次看到的槽位只记录基线，不补报 Fail/SpareActive
        let mut track = tracked();
        let mut observed = observation();
        observed.utime = 4;
        observed.disks = member_disks(&[(0, DISK_ACTIVE | DISK_FAULTY, "/dev/loop1")]);
        assert!(transitions(&mut track, &observed, 20, false).is_empty());
        assert_eq!(track.disks[&0].state, DISK_ACTIVE | DISK_FAULTY);
    }

    #[test]
    fn monitor_wrong_level_and_absent_only_bump_error() {
        let mut track = tracked();
        let mut raid0 = observation();
        raid0.level = 0;
        let events = transitions(&mut track, &raid0, 20, false);
        assert_eq!(event_names(&events), vec!["DeviceDisappeared".to_string()]);
        assert_eq!(events[0].description.as_deref(), Some("Wrong-Level"));
        assert_eq!(track.err, 1);
        // 上游 !st->err 守卫：同一问题不重复刷屏
        assert!(transitions(&mut track, &raid0, 20, false).is_empty());
        assert_eq!(track.err, 2);

        // 阵列不在 mdstat 里：只累加 err，不发事件
        let mut absent = tracked();
        let events = transitions(&mut absent, &MonitorObservation::absent(), 20, false);
        assert!(events.is_empty());
        assert_eq!(absent.err, 1);
    }

    #[test]
    fn monitor_unavailable_reports_disappearance_once() {
        let mut track = tracked();
        let events = transitions(&mut track, &MonitorObservation::missing(), 20, false);
        assert_eq!(event_names(&events), vec!["DeviceDisappeared".to_string()]);
        assert_eq!(events[0].disc, None);
        assert_eq!(events[0].description, None);
        assert_eq!(track.err, 1);
        assert!(transitions(&mut track, &MonitorObservation::missing(), 20, false).is_empty());
        assert_eq!(track.err, 2);
    }

    #[test]
    fn monitor_array_state_exclusion_semantics_match_upstream() {
        // 上游 md_array_is_active() 是排除式：只排除 clear/inactive/unknown，
        // 其余内核状态（含历史变体 idle/active-idle 与故障瞬间 write-pending）
        // 都算活动；正向白名单会漏掉内核变体导致误报 DeviceDisappeared。
        for state in [
            "active",
            "clean",
            "readonly",
            "read-auto",
            "suspended",
            "write-pending",
            "bad-block",
            "idle",
            "active-idle",
            "nonsense",
        ] {
            assert!(upstream_array_state_active(state), "{state} 应视为活动");
        }
        for state in ["clear", "inactive", "", "unknown"] {
            assert!(!upstream_array_state_active(state), "{state} 应视为非活动");
        }
    }

    #[test]
    fn exclusive_flock_excludes_second_holder_until_release() {
        let path = std::env::temp_dir().join(format!("raidman-flock-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        fs::write(&path, b"").unwrap();
        let first = OpenOptions::new().read(true).open(&path).unwrap();
        let second = OpenOptions::new().read(true).open(&path).unwrap();
        try_exclusive_flock(&first).expect("首个持有者应取得锁");
        let error = try_exclusive_flock(&second).expect_err("第二个持有者必须被拒绝");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        drop(first);
        let third = OpenOptions::new().read(true).open(&path).unwrap();
        try_exclusive_flock(&third).expect("释放后应可重新取得锁");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn continue_rejects_conflicting_options() {
        fn parsed(args: &[&str]) -> MdCommand {
            MdCommand::parse(&args.iter().map(|item| item.to_string()).collect::<Vec<_>>()).unwrap()
        }
        let conflicting: Vec<Vec<&str>> = vec![
            vec!["--grow", "/dev/md0", "--continue", "--level=raid5"],
            vec!["--grow", "/dev/md0", "--continue", "--raid-devices=3"],
            vec!["--grow", "/dev/md0", "--continue", "--size=8G"],
            vec![
                "--grow",
                "/dev/md0",
                "--continue",
                "--backup-file=/tmp/md-backup",
            ],
            vec!["--grow", "/dev/md0", "--continue", "/dev/sda"],
        ];
        for args in &conflicting {
            let error =
                validate_continue_command(&parsed(args)).expect_err(&format!("应拒绝 {args:?}"));
            match error {
                RaidError::Validation(message) => {
                    assert!(message.contains("--continue"), "{message}");
                }
                other => panic!("期望 Validation，实际 {other:?}"),
            }
        }
        validate_continue_command(&parsed(&["--grow", "/dev/md0", "--continue"]))
            .expect("干净续跑参数应通过");
    }

    #[test]
    fn md_name_accepts_only_md_device_paths() {
        assert_eq!(md_name(Path::new("/dev/md0")).unwrap(), "md0");
        assert_eq!(md_name(Path::new("/dev/md127")).unwrap(), "md127");
        for bad in ["/dev/md", "/dev/mdabc", "/dev/md1x", "/dev/sda", "/dev/md_"] {
            assert!(md_name(Path::new(bad)).is_err(), "{bad} 应被拒绝");
        }
    }

    #[test]
    fn size_chunk_and_layout_parsers_reject_malformed_input() {
        // 数量类参数：必须为正整数，缺省合法
        assert!(parse_count(Some("0"), "--raid-disks").is_err());
        assert!(parse_count(Some("abc"), "--raid-disks").is_err());
        assert_eq!(parse_count(None, "--raid-disks").unwrap(), None);
        // 大小解析：非法数字与非法单位被拒，单位换算正确
        assert!(parse_size_sectors("abc").is_err());
        assert!(parse_size_sectors("12zz").is_err());
        assert!(parse_size_sectors("18446744073709551616").is_err());
        assert_eq!(parse_size_sectors("128").unwrap(), 256);
        assert_eq!(parse_size_sectors("128s").unwrap(), 128);
        assert_eq!(parse_size_sectors("4g").unwrap(), 4 * 2048 * 1024);
        // chunk：必须为非零二次幂；raid1 及以下无 chunk 概念返回 0
        assert!(parse_chunk(Some("3k"), 5).is_err());
        assert!(parse_chunk(Some("0"), 5).is_err());
        assert_eq!(parse_chunk(None, 0).unwrap(), 1024);
        assert_eq!(parse_chunk(None, 1).unwrap(), 0);
        // RAID10 布局：别名、数值形式合法，非法模式与越界副本数被拒
        assert_eq!(parse_raid10_layout("near").unwrap(), 0x102);
        assert_eq!(parse_raid10_layout("n2").unwrap(), 0x102);
        assert!(parse_raid10_layout("x2").is_err());
        assert!(parse_raid10_layout("n0").is_err());
        assert!(parse_raid10_layout("n201").is_err());
        assert_eq!(parse_layout(10, Some("n3")).unwrap(), 0x103);
        assert!(parse_layout(10, Some("left-symmetric")).is_err());
        assert!(parse_layout(5, Some("unknown-mode")).is_err());
        assert_eq!(parse_layout(5, None).unwrap(), 2);
        // RAID10 校验：near/far 副本乘积必须在 2..=raid_disks 内
        assert!(validate_raid10_layout(0x102, 4).is_ok());
        assert!(validate_raid10_layout(0x102, 1).is_err());
        assert!(validate_raid10_layout(0x103, 2).is_err());
    }

    #[test]
    fn os_error_text_matches_strerror_without_suffix() {
        let error = std::io::Error::from_raw_os_error(libc::EACCES);
        assert_eq!(os_error_text(&error), "Permission denied");
        let error = std::io::Error::from_raw_os_error(libc::ENOENT);
        assert_eq!(os_error_text(&error), "No such file or directory");
    }

    #[test]
    fn monitor_usage_errors_exit_with_code_2_like_upstream_option_parsing() {
        fn monitor_command(args: &[&str]) -> MdCommand {
            MdCommand::parse(&args.iter().map(|item| item.to_string()).collect::<Vec<_>>()).unwrap()
        }
        // 上游 mdadm.c 在选项解析阶段对越界 --delay/--increment exit(2)，
        // 区别于 Monitor() 内部校验失败的 rv=1。
        match monitor(&monitor_command(&[
            "--monitor",
            "--oneshot",
            "--delay=0",
            "/dev/md0",
        ])) {
            Err(RaidError::Command { code, stderr }) => {
                assert_eq!(code, 2);
                assert_eq!(stderr, "mdadm: invalid delay: 0");
            }
            other => panic!("期望用法错误，实际 {other:?}"),
        }
        match monitor(&monitor_command(&[
            "--monitor",
            "--oneshot",
            "--increment=0",
            "/dev/md0",
        ])) {
            Err(RaidError::Command { code, stderr }) => {
                assert_eq!(code, 2);
                assert!(
                    stderr.contains("positive integer between 1 and 99"),
                    "{stderr}"
                );
            }
            other => panic!("期望用法错误，实际 {other:?}"),
        }
    }

    #[test]
    fn monitor_scan_sink_and_email_event_gates_match_upstream() {
        // 上游 scan 的出口判定基于回退后的 mailaddr/program（含配置文件回退）。
        let mailaddr = config_mailaddr(Some("/dev/null"));
        assert!(mailaddr.is_none());
        let directory = tempfile::TempDir::new().unwrap();
        let mail_conf = directory.path().join("mail.conf");
        fs::write(&mail_conf, "MAILADDR root@localhost\n").unwrap();
        let from_conf = config_mailaddr(mail_conf.to_str());
        assert_eq!(from_conf.as_deref(), Some("root@localhost"));
        // 任何出口都没声明（指向空配置文件）时拒绝启动
        let empty_conf = directory.path().join("empty.conf");
        fs::write(&empty_conf, "").unwrap();
        let program = config_alert_program(empty_conf.to_str());
        assert!(mailaddr.is_none() && program.is_none());

        for name in [
            "Fail",
            "FailSpare",
            "DegradedArray",
            "SparesMissing",
            "TestMessage",
        ] {
            assert!(is_email_event(name), "{name} 应触发邮件投递");
        }
        for name in [
            "NewArray",
            "SpareActive",
            "MoveSpare",
            "RebuildStarted",
            "Rebuild50",
            "RebuildFinished",
            "DeviceDisappeared",
        ] {
            assert!(!is_email_event(name), "{name} 不应触发邮件投递");
        }
    }

    #[test]
    fn monitor_alert_sink_follows_config_file() {
        let directory = tempfile::TempDir::new().unwrap();
        let declared = directory.path().join("declared.conf");
        fs::write(&declared, "# PROGRAM /bin/false\nARRAY /dev/md0\n").unwrap();
        // 注释行不算告警出口，与上游配置解析一致
        assert_eq!(config_alert_program(declared.to_str()), None);
        assert_eq!(config_mailaddr(declared.to_str()), None);

        fs::write(
            &declared,
            "  # 注释\nPROGRAM /usr/share/mdadm/mailmsg\nMAILADDR root@example.org\nMAILFROM mdadm@example.org\n",
        )
        .unwrap();
        assert_eq!(
            config_alert_program(declared.to_str()).as_deref(),
            Some("/usr/share/mdadm/mailmsg")
        );
        assert_eq!(
            config_mailaddr(declared.to_str()).as_deref(),
            Some("root@example.org")
        );
        assert_eq!(
            config_mail_from(declared.to_str()).as_deref(),
            Some("mdadm@example.org")
        );

        // --config=/dev/null 与不存在的文件同样认为没有任何出口，因此拒绝 --scan 监控
        assert_eq!(config_alert_program(Some("/dev/null")), None);
        assert_eq!(config_mailaddr(Some("/dev/null")), None);
        assert_eq!(config_alert_program(Some("/nonexistent/mdadm.conf")), None);
    }

    #[test]
    fn monitor_mailaddr_falls_back_to_config_file() {
        // 命令行 --mail 优先；缺省时回退到配置文件 MAILADDR（上游 conf_get_mailaddr）。
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("mail.conf");
        fs::write(&path, "MAILADDR admin@example.org\n").unwrap();
        assert_eq!(
            config_mailaddr(path.to_str()),
            Some("admin@example.org".into())
        );
        // 关键字大小写不敏感（上游 strncasecmp 匹配）。
        fs::write(&path, "mailaddr operator@example.net\n").unwrap();
        assert_eq!(
            config_mailaddr(path.to_str()),
            Some("operator@example.net".into())
        );
    }

    #[test]
    fn config_array_devices_are_extracted_for_scan_assembly() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("arrays.conf");
        fs::write(
            &path,
            "# ARRAY 注释行\nARRAY /dev/md/0 metadata=1.2 UUID=3daa0000:0000:0000:0000 devices=/dev/loop1p1,/dev/loop2p1\nARRAY /dev/md/1 devices=/dev/disk/by-id/wwn-0x1234 \nARRAY /dev/md/2 devices=\n",
        )
        .unwrap();
        let devices = config_array_member_devices(path.to_str());
        assert_eq!(
            devices,
            vec![
                PathBuf::from("/dev/loop1p1"),
                PathBuf::from("/dev/loop2p1"),
                PathBuf::from("/dev/disk/by-id/wwn-0x1234"),
            ]
        );
        // 空 devices= 与非 ARRAY 行都不产生候选。
        assert!(config_array_member_devices(Some("/dev/null")).is_empty());
    }

    #[test]
    fn event_mail_matches_upstream_format() {
        let event = MonitorEvent::with_disc("Fail", "/dev/md124", Some("/dev/loop44".into()));
        let mdstat = Ok("Personalities : [raid1]\nmd124 : active raid1\n".to_string());
        let mail = build_event_mail(
            "root@example.org",
            Some("mdadm@example.org"),
            "vm-host",
            &event,
            &mdstat,
        );
        let expected = "From: mdadm@example.org\n\
                        To: root@example.org\n\
                        Subject: Fail event on /dev/md124:vm-host\n\n\
                        This is an automatically generated mail message.\n\
                        Fail event detected on md device /dev/md124, component device /dev/loop44\n\
                        The /proc/mdstat file currently contains the following:\n\n\
                        Personalities : [raid1]\nmd124 : active raid1\n";
        assert_eq!(mail, expected);
        // MAILFROM 缺省时 From 为上游固定默认值（带主机名后缀）。
        let default_mail = build_event_mail(
            "root@example.org",
            None,
            "vm-host",
            &event,
            &Err(std::io::Error::other("no /proc/mdstat")),
        );
        assert!(default_mail.starts_with("From: mdadm monitoring <root@vm-host>\n"));
        assert!(!default_mail.contains("The /proc/mdstat"));
    }

    #[test]
    fn monitor_syslog_priorities_follow_upstream_event_order() {
        for event in ["SpareActive", "NewArray", "MoveSpare", "TestMessage"] {
            assert_eq!(syslog_priority(event), 30, "{event} 应为 LOG_INFO");
        }
        for event in [
            "RebuildStarted",
            "Rebuild45",
            "RebuildFinished",
            "SparesMissing",
        ] {
            assert_eq!(syslog_priority(event), 28, "{event} 应为 LOG_WARNING");
        }
        for event in ["DeviceDisappeared", "Fail", "FailSpare", "DegradedArray"] {
            assert_eq!(syslog_priority(event), 26, "{event} 应为 LOG_CRIT");
        }
        let message = syslog_message(&MonitorEvent::new("DegradedArray", "/dev/md127"));
        assert!(message.starts_with("<26>mdadm["), "实际：{message}");
        assert!(message.ends_with(": DegradedArray event detected on md device /dev/md127\n"));
    }

    #[test]
    fn checkpoint_file_is_exclusive_and_private() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reshape-checkpoint.json");
        let checkpoint = sample_checkpoint();
        write_checkpoint_file(&path, &[], &checkpoint).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let original = fs::read(&path).unwrap();
        assert!(write_checkpoint_file(&path, &[], &checkpoint).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        let stored: ReshapeCheckpoint = serde_json::from_slice(&original).unwrap();
        assert_eq!(stored.array_uuid, checkpoint.array_uuid);
    }

    #[test]
    fn checkpoint_rejects_array_filesystem() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reshape-checkpoint.json");
        let parent_device = fs::metadata(directory.path()).unwrap().dev();
        let error =
            write_checkpoint_file(&path, &[parent_device], &sample_checkpoint()).unwrap_err();
        assert!(error.to_string().contains("阵列及其成员设备之外"));
        assert!(!path.exists());
    }
}
