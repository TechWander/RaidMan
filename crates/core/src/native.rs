use crate::backend::{CommandOutput, CommandRequest};
use crate::cli::{invalid_size_error, DeviceOperation, MdCommand, Mode, SUPER_MINOR_UNSET};
use crate::discovery::discover_arrays;
use crate::error::{RaidError, Result};
use crate::md_ioctl::{
    add_new_disk, add_new_disk_error, bitmap_file, block_device_path, block_size_sectors,
    create_named_array, device_sector_size, devid2devnm, ensure_md_device,
    ensure_reshape_stripe_cache, get_array_info, get_array_info_os, get_disk_info, hot_remove_disk,
    hot_remove_raw, md_array_active, md_node_setup, md_sysfs, open_block, open_block_readonly,
    open_block_readonly_direct, open_block_readonly_exclusive, open_md_array, read_sysfs,
    remove_partitions, reopen_md_array, restart_array_rw, run_array, run_array_errno,
    set_array_info_error, set_array_info_full, set_array_info_full_error, set_array_ro,
    set_array_versions, set_bitmap_file, set_disk_faulty, stop_array, stop_array_raw, strerror,
    udev_is_available, wait_for_node, write_sysfs, write_sysfs_path, write_sysfs_retry, ArrayInfo,
    DeviceNumber, DiskInfo as KernelDiskInfo, RunArraySite, DISK_ACTIVE, DISK_FAILFAST,
    DISK_FAULTY, DISK_JOURNAL, DISK_REMOVED, DISK_SYNC, DISK_WRITEMOSTLY, LEVEL_LINEAR,
    LEVEL_MULTIPATH, SB_BITMAP_PRESENT, SB_CLEAN, SB_CLUSTERED,
};
use crate::superblock::{
    aligned_read, aligned_write, bitmap_add_error, bitmap_file_contents, bitmap_grow_error,
    choose_bm_space, format_time, home_host, human_size, human_size_brief, layout_display,
    layout_name, level_name, level_number, local_host_note, parse_uuid, super0_homehost_words,
    super0_uuid_words, AssembleUpdate, AssembleUpdateContext, AssembleUpdateFailure, NewMember,
    Super0, Super0Create, Super0Disk, Super0Update, Super0UpdateContext, Superblock,
    BITMAP_MAJOR_HI, DISK0_ACTIVE, DISK0_FAULTY, DISK0_SYNC, FEATURE_BAD_BLOCKS,
    FEATURE_BITMAP_OFFSET, FEATURE_JOURNAL, FEATURE_NEW_OFFSET, FEATURE_REPLACEMENT,
    FEATURE_RESHAPE_ACTIVE, MAX_SECTOR, MD_SB_MAGIC, ROLE_FAULTY, ROLE_SPARE,
    SUPER0_BITMAP_SECTORS, SUPER0_DISKS, SUPERBLOCK_SIZE,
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

/// ReadMe.c:220 的 `Usage`：glibc 报错后的兜底（mdadm.c:174-177）、没定模式就跑完
/// 循环的 mdadm.c:1263，以及空参数，用的都是这两行。
const UPSTREAM_USAGE: &str = "Usage: mdadm --help\n  for help\n";

#[derive(Debug)]
struct OpenMember {
    slot: usize,
    /// 命令行上列出的原拼写：上游这些消息打的都是 `dv->devname`（Create.c:803、
    /// Build.c:132），不是补了 /dev/ 前缀之后的路径。
    spelling: String,
    path: PathBuf,
    numbers: DeviceNumber,
    sectors: u64,
}

/// Create.c:780、Build.c:130、super1.c:2865、super0.c:1327 共用的那一次探测 open：
/// `O_RDONLY|O_EXCL`。交回 io::Error 而不是 RaidError，调用方要拿 strerror 拼上游
/// 文案——成员盘被在役阵列以 FMODE_EXCL 绑住时 stat 得成、这一步返 EBUSY（g74 实测），
/// 是整条建阵链上第一个会失败的 open。
fn exclusive_read_open(path: &Path) -> std::result::Result<File, std::io::Error> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_CLOEXEC | libc::O_EXCL)
        .open(path)
}

/// Create.c:273-281（add_disks）的写盘 fd。上游直到 add_disks 才
/// `open(dv->devname, O_RDWR|O_EXCL)`，前面的预检与 validate_geometry 只用到
/// O_RDONLY|O_EXCL，所以“能探测、不能写”的设备（只读 loop 之类）要拖到这里才失败，
/// 文案是 “failed to open %s after earlier success - aborting”、return 1 →
/// Create.c:1245 的 abort_locked。每台盘写完超级块就随作用域丢掉，等价于
/// Create.c:331-333（store_super0 之后 `close(di->fd); di->fd = -1;`）与 super1.c
/// 的同名分支：带着用户态 O_EXCL 声称的 fd 去 ADD_NEW_DISK，新内核取 holder 时
/// 直接返 EBUSY，阵列就建不起来了。
fn member_write_file(member: &OpenMember) -> Result<File> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_RDWR | libc::O_CLOEXEC | libc::O_EXCL)
        .open(&member.path)
    {
        Ok(file) => Ok(file),
        // 上游这句只报设备名，不带 strerror（Create.c:276-278）。
        Err(_) => Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: failed to open {} after earlier success - aborting\n",
                member.spelling
            ),
        }),
    }
}

/// super1.c:2163（write_init_super1 的 error_out）：落盘失败只报一句
/// “Failed to write metadata to %s”（大写 F、不带 strerror），0.90 那一路则是
/// super0.c:946 的 “failed to write superblock to %s”。两者都只返 1， errno 丢了。
fn member_write_error(member: &OpenMember) -> RaidError {
    RaidError::Command {
        code: 1,
        stderr: format!("mdadm: Failed to write metadata to {}\n", member.spelling),
    }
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
    // Manage.c:642-643：attempt_re_add 只在带了 --update/--writemostly/--failfast 时才
    // update_super + store_super，其余 re-add 一路不碰盘上超级块（VM g92 M4：re-add 被
    // 拒后盘上仍是 “Checksum : 0 - expected …”、Events 也没变）。
    rewrite: bool,
}

#[derive(Debug, Clone)]
struct SparePlan {
    path: PathBuf,
    superblock: Superblock,
    previous: Option<Superblock>,
    disk: KernelDiskInfo,
}

/// Manage.c:681-695 的 attempt_re_add 三态：ioctl 成功、skip_re_add（除了 ENOMEM/EROFS
/// 以外的失败都算，回到 Manage_add 继续按 spare 处理）、硬失败（ENOMEM/EROFS，上游
/// pr_err(“add new device failed for %s: %s”) 后返回 -1）。
enum ReaddAttempt {
    Added,
    Skip,
    Failed(String),
}

/// 上游把“算不算一次 count”与“打哪句提示”分开处理：Manage.c:1589-1596 的 sysfs
/// state=re-add 成功只 pr_err、不 count++（--test 因此退 2），其余成功路径两者都做
/// （count 只影响 Manage.c:1721-1722 的 `--test && count==0 → 2`）。
enum ManageChange {
    None,
    Counted,
    /// count++，但提示用动作内部的原文（Manage.c:683 的 “re-added %s”，它不走
    /// Manage_add:1052 的 “added %s”）。
    CountedMessage(String),
    /// 只 pr_err、不 count++，且不受 --quiet 影响。
    Message(String),
}

fn counted(changed: bool) -> ManageChange {
    if changed {
        ManageChange::Counted
    } else {
        ManageChange::None
    }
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
        // mdadm 没有 argc==1 的特殊分支：空参数就是循环走完、模式仍为 0，落到
        // mdadm.c:1263 的 fputs(Usage, stderr) + exit(2)。
        return Err(RaidError::Command {
            code: 2,
            stderr: UPSTREAM_USAGE.into(),
        });
    }

    // 上游 pr_err 在 getopt 循环里、pr_info 在随后的 conf 解析里，两者都早于模式
    // 内部的输出，所以先把旧的两组缓冲清掉、再把本轮的合并进去。
    let _ = crate::cli::take_parse_notes();
    let _ = take_conf_notes();
    let outcome = native_dispatch(args);
    let notes = crate::cli::take_parse_notes();
    let conf = take_conf_notes();
    if notes.is_empty() && conf.stderr.is_empty() && conf.stdout.is_empty() {
        return outcome;
    }
    match outcome {
        Ok(mut output) => {
            output.stderr = prepend_parse_notes(&notes, &conf.stderr, output.stderr);
            output.stdout = format!("{}{}", conf.stdout, output.stdout);
            Ok(output)
        }
        // 只有上游同位的 pr_err+exit 文案（RaidError::Command）需要拼接，其余变体是
        // 候选自己的限制，上游在那之前根本不会有 notes。conf 的 pr_info 走 stdout，
        // RaidError::Command 带不了，所以那个出口降为带退出码的正常输出。
        Err(RaidError::Command { code, stderr }) if !conf.stdout.is_empty() => Ok(CommandOutput {
            stdout: conf.stdout.clone(),
            stderr: prepend_parse_notes(&notes, &conf.stderr, stderr),
            exit_code: code,
        }),
        Err(RaidError::Command { code, stderr }) => Err(RaidError::Command {
            code,
            stderr: prepend_parse_notes(&notes, &conf.stderr, stderr),
        }),
        Err(error) => Err(error),
    }
}

/// 把解析期 pr_err 与配置文件告警逐行前置到 stderr（前者来自 getopt 循环，后者来自
/// mdadm.c:1329 的 conf_get_homehost，顺序与上游一致）。
fn prepend_parse_notes(notes: &[String], conf: &str, stderr: String) -> String {
    let mut text = notes.concat();
    text.push_str(conf);
    text.push_str(&stderr);
    text
}

fn native_dispatch(args: &[String]) -> Result<CommandOutput> {
    let command = MdCommand::parse(args)?;
    // mdadm.c:805-811 的 -c/--config 先于一切：上游把它存成全局 conffile，之后连
    // HOMEHOST= 都只从那个文件读（config.c:984-1016）。候选的 conf 告警缓冲也从那
    // 一刻起才能取到正确的文件，所以上提到这里、紧跟在参数解析后。
    crate::superblock::set_config_file(command.option("--config"));
    // 三个模式无关的当场退出口（候选在 parse 里判定，这里只负责落盘输出）：
    //   -V/--version → fputs(Version, stderr) + exit(0)（mdadm.c:124-128）
    //   -c --help    → fputs(Help_config, stdout) + exit(0)（mdadm.c:282-290）
    //   -h/--help    → mode_help[mode]（mdadm.c:1196-1206，循环走完后才生效）
    if command.show_version {
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr: format!(
                "raidman-mdadm - RAIDman native {} (Linux md ioctl backend)\n",
                env!("CARGO_PKG_VERSION")
            ),
            exit_code: 0,
        });
    }
    if command.config_help {
        return Ok(CommandOutput::success(crate::help::HELP_CONFIG));
    }
    if command.print_help != 0 {
        return Ok(CommandOutput::success(if command.print_help == 2 {
            crate::help::OPTION_HELP
        } else {
            crate::help::mode_help(command.mode)
        }));
    }
    // mdadm.c:1329-1330：只要命令行没写 --homehost，就要在进模式前调一次
    // conf_get_homehost()，配置文件的整批告警因此早于任何模式输出；写了
    // --homehost（包括 <ignore>/<none>）就跳过这次 load，后面的 conf_get_* 才会触发。
    if command.option("--home-host").is_none() {
        let notes = conf_load();
        if notes.fatal {
            return Err(RaidError::Command {
                code: 2,
                stderr: String::new(),
            });
        }
    }
    // mdadm.c:723-786 的 -U 完全在 getopt 循环里处理，连 “--update 需要 --subarray” 之类
    // 的判定都早于模式内部的设备校验，所以候选先跑这段语法再进 validate()。
    if let Some(output) = command.validate_update()? {
        return Ok(output);
    }
    // mdadm.c:1458-1466 + scan_assemble 的 1712-1720：--scan 且没给设备时这四道门都在
    // 模式入口、先于任何装配动作。上游对 --update 根本没有“不支持”一说，所以候选
    // 要走在 validate() 的未实现选项门之前，否则 `--assemble --scan -U name` 会错报
    // 成 不支持 而不是 --update not meaningful。
    if command.mode == Some(Mode::Assemble)
        && command.is_flag("--scan")
        && command.devices.is_empty()
    {
        if let Some(stderr) = scan_assemble_precheck(&command) {
            return Err(RaidError::Command { code: 1, stderr });
        }
    }
    command.validate()?;
    // mdadm.c:1329-1341 的归一发生在参数解析完、进模式之前，Create/Detail/Examine/
    // Assemble 后面用的都是同一份 c.homehost / c.require_homehost。
    crate::superblock::set_home_host(crate::superblock::resolve_home_host(
        command.option("--home-host"),
    ));
    // mdadm.c:1529-1563：只有 devmode=='E' 才把整条 devlist 交给 Examine()，其余 misc
    // 动作都走 misc_list()（mdadm.c:1879-1967）按 dv->disposition 逐台分派。候选把这些
    // 拆成了独立 Mode，而各执行函数只取 command.array()，所以多设备时先按台拆开
    // （VM g36/g38/g39 实测 `-D @A @B`、`--query @A @B`、`-S @A @B` 都逐台输出）。
    if command.devices.len() > 1
        && !command.is_flag("--scan")
        && command.mode.is_some_and(MdCommand::is_per_device_misc_mode)
    {
        return misc_per_device(&command);
    }
    let output = run_mode(&command)?;
    Ok(output)
}

/// native_dispatch 的模式分派本体。misc_per_device 把命令按设备拆开后也走这里，
/// 免得两套入口对同一个 Mode 各写一份派发表。
fn run_mode(command: &MdCommand) -> Result<CommandOutput> {
    let output = match command.mode {
        Some(Mode::Create | Mode::Build) => create(&command)?,
        Some(Mode::Assemble) => {
            // mdadm.c:1456-1462：只有 --scan 且命令行没给设备名才进 scan_assemble()，由它
            // 按 ARRAY 行逐台 Assemble；给了设备名的是 mdadm.c:1432-1455 那个
            // conf_get_ident 循环，仍旧一次调用装完。
            if command.is_flag("--scan") && command.devices.is_empty() {
                scan_assemble(&command)?
            } else {
                assemble(&command)?
            }
        }
        Some(Mode::Incremental) => {
            // 三段前置判定照抄 mdadm.c:1650-1685：先跑 -r/--rebuild-map，再看 --scan，
            // 再看 devlist 是否为空，最后才按 devmode 分派 IncrementalRemove()/Incremental()。
            let rebuild = command.is_flag("--rebuild-map");
            if rebuild {
                // mdadm.c:1649-1651 的 RebuildMap() 只重写 /run/mdadm/map，不打印也不计数；
                // 上游末尾那个 “写了新 map 就对每个阵列发 change uevent” 的副作用（
                // mapfile.c:496-505）候选省略，它只影响 udev 规则的重新跑一轮。
                rebuild_map();
            }
            if command.is_flag("--scan") {
                incremental_scan(&command)?
            } else if command.devices.is_empty() {
                // 没设备时不能继续落进 assemble，否则会去新建一个不存在的 md 节点；
                // 但 -r 自成一个动作，上游走完 RebuildMap 就静默退 0。
                if rebuild {
                    return Ok(CommandOutput::success(String::new()));
                }
                return Err(incremental_error("--incremental requires a device."));
            } else if inc_devmode_fail(&command) {
                incremental_remove(&command)?
            } else {
                // Incremental.c:108 的 stat_is_blkdev() 先于任何建阵/加盘动作：设备不存在
                // 时 util.c:714 已经打过文案，Incremental() 直接 return rv=1。
                if let Some(error) = command.devices.first().and_then(|device| {
                    block_stat_error(Path::new(device)).map(|error| match error {
                        RaidError::Command { stderr, .. } => RaidError::Command { code: 1, stderr },
                        other => other,
                    })
                }) {
                    return Err(error);
                }
                let path = PathBuf::from(command.devices.first().expect("非空"));
                let dfd = inc_open_component(&command, &path)?;
                incremental_assemble(&command, dfd)?
            }
        }
        Some(Mode::Examine) => examine(&command)?,
        Some(Mode::ExamineBadblocks) => examine_badblocks(&command)?,
        Some(Mode::ExamineBitmap) => examine_bitmap(&command)?,
        Some(Mode::Detail) => detail(&command)?,
        Some(Mode::Query) => query(&command)?,
        Some(Mode::Stop) => stop(&command)?,
        Some(Mode::Manage) => manage(&command)?,
        Some(Mode::Grow) => grow(&command)?,
        Some(Mode::Wait | Mode::WaitClean) => wait(&command)?,
        Some(Mode::Action) => action(&command)?,
        Some(Mode::ZeroSuperblock) => zero_superblock(&command)?,
        Some(Mode::Monitor) => monitor(&command)?,
        // mdadm.c:1687-1689：AUTODETECT 只调 autodetect()，devlist 完全不参与。
        Some(Mode::AutoDetect) => auto_detect()?,
        // 上游 MISC 模式的 -R/-o/-w 走 mdadm.c:1945-1962 的 misc_list()，最终落到
        // Manage_run()/Manage_ro()，与 MANAGE 模式的同名词句同一条实现。
        Some(Mode::Misc) => manage_misc(&command)?,
        None => {
            if command.is_flag("--zero-superblock") {
                zero_superblock(&command)?
            } else {
                // mdadm.c:1263：既没模式又没设备（例如只有 `--`）就是裸 fputs(Usage)+exit(2)，
                // ReadMe.c:220 的 Usage 只有两行且不带 “mdadm: ” 前缀。
                return Err(RaidError::Command {
                    code: 2,
                    stderr: UPSTREAM_USAGE.into(),
                });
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

/// util.c:1076-1111 dev_open()：名字匹配 `%d:%d` 时上游不是去开 /dev/block/*，而是
/// mknod 一个 `.tmp.md.PID:major:minor` 临时节点、打开后马上 unlink；/dev 只读时
/// 再退到 /tmp 重试一次。候选照抄这条顺序，供 autodetect() 这种“只为拿个 fd”的入口。
fn dev_open_temp(major: u32, minor: u32) -> Option<File> {
    let device = libc::makedev(major, minor);
    let pid = std::process::id();
    for directory in ["/dev", "/tmp"] {
        let path = format!("{directory}/.tmp.md.{pid}:{major}:{minor}");
        let Ok(c_path) = std::ffi::CString::new(path.clone()) else {
            continue;
        };
        if unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFBLK | 0o600, device) } != 0 {
            continue;
        }
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_RDONLY | libc::O_DIRECT)
            .open(&path);
        // 上游在 open 之后无条件 unlink，已拿到的 fd 仍可用。
        let _ = fs::remove_file(&path);
        if let Ok(file) = opened {
            return Some(file);
        }
    }
    None
}

/// Manage.c:1732-1743 autodetect()：对 9:0 这个“任选的 md 设备”发 RAID_AUTORUN，
/// 让内核按 md_mod 启动参数里的 auto= 自启动阵列。mdadm.c:1687-1689 把返回值整个
/// 丢掉，所以无论成败都是空输出退 0（上游实测如此）。
fn auto_detect() -> Result<CommandOutput> {
    // md_u.h:24 RAID_AUTORUN = _IO(MD_MAJOR = 9, 0x14)。
    const RAID_AUTORUN: libc::c_ulong = 0x0914;
    if let Some(file) = dev_open_temp(9, 0) {
        let _ = unsafe { libc::ioctl(file.as_raw_fd(), RAID_AUTORUN, 0) };
    }
    Ok(CommandOutput::success(String::new()))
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
        // mdadm.c:1573-1577：命令行没 --delay 时先取 mdadm.conf 的 MONITORDELAY，
        // 仍然为 0 才落到 60。
        None => config_monitor_delay(config.as_deref()).unwrap_or(MONITOR_DEFAULT_DELAY),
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
    // 上游 Monitor()（Monitor.c:267-275）把命令行设备逐个交给 is_mddev()，打不开或不是
    // md 都只 pr_err 然跳过；“Cannot monitor” 判的是 devlist 是否为空（mdadm.c:1562），
    // 与设备能不能打开无关。
    let explicit: Vec<String> = command.devices.clone();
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
    // 上面那一串 config_mailaddr/config_monitor_delay/config_alert_program 是本轮第一次
    // 碰 mdadm.conf，告警缓冲要赶在任何事件直接写 fd 2 之前落地。
    flush_pending_notes();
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
    // 上游 statelist 是链表且两处入口都头插（Monitor.c:259/281/975），阵列的事件次序
    // 因此是「本轮新纳管的按 mdstat 逆序在前、初值按配置/命令行逆序在后」，候选用
    // Vec 头插照搬，不能再按设备名排序，否则多阵列时 stderr 行序会反。
    let mut tracks: Vec<MonitorTrack> = Vec::new();
    if scan {
        // Monitor.c:243-265：--scan 的首轮名单是 mdadm.conf 里带身份的 ARRAY 行。三道
        // 跳过门（devname 空、<ignore>、is_mddev() 失败）都不告警，只有最后一道会由
        // is_mddev() 当场 pr_err；存进去的名字是 DEV_MD_DIR + basename(devname)，
        // 所以 `ARRAY /dev/md120` 跟踪的是 /dev/md/md120 这个很可能不存在的节点。
        for array in conf_ident_arrays() {
            let Some(devname) = array.devname.clone() else {
                continue;
            };
            if array.is_ignore() {
                continue;
            }
            if let Some(message) =
                mddev_missing_note(&devname).or_else(|| mddev_probe_text(&devname))
            {
                // open_mddev（mdopen.c:459-478）只有两条出口：open() 失败报 error opening，
                // open 成功但 md_array_valid() 失败报 does not appear to be an md device。
                // /sys/block/md9 还在但 /dev/md9 节点已被删的现场很常见，所以不能走
                // md_device_error 的 sysfs 短路，必须先看节点在不在。
                eprint!("{message}");
                continue;
            }
            let mut track = MonitorTrack::new(monitor_seed_name(&devname), false);
            track.from_config = true;
            track.expected_spares = array.spare_disks;
            track.spare_group = array.spare_group;
            tracks.insert(0, track);
        }
    } else {
        // 上游 Monitor.c:270 是「正序遍历 devlist + st->next = statelist 头插」，所以探测
        // 告警按命令行顺序印，而事件链序是命令行的逆序；这里必须保持正序遍历配
        // insert(0)，两处一起反转等于没反转。
        for devname in explicit.iter() {
            // 上游对每个显式设备先 is_mddev()（= open_mddev(dev, 1)）：打不开（无权限/不存在）
            // 打 error opening，打开成功但不是 md 打 does not appear to be an md device，
            // 两种都跳过该设备、不进轮询，因此不会把不能用的设备误报成 DeviceDisappeared；
            // 全部失败时由循环的 stopping 出口收尾（退 0）。命令行给了设备时仍要查一次
            // conf_get_ident(devname)，命中就用那行的 spares=/spare-group=（Monitor.c:277-287）。
            if let Some(message) = mddev_missing_note(devname).or_else(|| mddev_probe_text(devname))
            {
                eprint!("{message}");
                continue;
            }
            let ident = conf_ident_arrays().into_iter().find(|array| {
                array
                    .devname
                    .as_deref()
                    .is_some_and(|name| devname_matches(devname, name))
            });
            let mut track = MonitorTrack::new(devname.clone(), false);
            track.expected_spares = ident.as_ref().map_or(-1, |array| array.spare_disks);
            track.spare_group = ident.and_then(|array| array.spare_group);
            tracks.insert(0, track);
        }
    }
    let mut first_round = true;
    loop {
        // 上游 info.test 在每轮末尾清零，因此只首轮发 TestMessage。
        let emit_test = test && first_round;
        first_round = false;
        let text = mdstat_text();
        // 上游 mdstat_read() 保留 /proc/mdstat 的行序，add_new_arrays 的纳管次序靠它。
        let mdstat = parse_mdstat(&text);
        let (events, matched, anydegraded) =
            monitor_round(&mdstat, &mut tracks, increment, emit_test);
        for event in &events {
            reporter.report(event);
        }
        // 上游 add_new_arrays() 是“拿名字→尝试 open→入列→当场发 TestMessage”逐条交织，
        // get_md_name() 的 error opening 就夹在两台阵列的事件之间，所以这里不能先把
        // 事件攒起来、扫完 mdstat 再统一输出。
        let added = if scan {
            add_monitored_arrays(&mdstat, &mut tracks, &matched, emit_test, &reporter)
        } else {
            false
        };
        // Monitor.c:317-323：“active < raid && spare == 0 && spare_group != NULL” 的阵列
        // 去同组阵列里找一块空闲备用盘热迁过来，每轮每台降级阵列最多移一块。门控与
        // 行序都在 try_spare_migration 里，MoveSpare 当场走 reporter 发出。
        if share && anydegraded {
            try_spare_migration(&tracks, &reporter);
        }
        // 上游：发现新阵列时立刻重扫，否则在 !anyredundant 时结束监控。
        if !added {
            if oneshot {
                break;
            }
            if !tracks.iter().any(|track| track.err == 0) {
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
        // Monitor.c:321-332：info.test 清零与摘除都在本轮末尾，oneshot break 时不跑。
        // 上游对新纳管且持续失败的阵列（err > 5）退出监控列表。
        tracks.retain(|track| !(track.from_auto && track.err > MONITOR_AUTO_DROP_ERR));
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
pub(crate) fn os_error_text(error: &std::io::Error) -> String {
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
// config.c:652-657 mailline()：只取第一个词，后面的词静默丢弃，已有的值不被覆盖。
fn config_mailaddr(config: Option<&str>) -> Option<String> {
    config_keyword_words(config, crate::superblock::CONF_MAILADDR)
        .into_iter()
        .flatten()
        .next()
}

// 上游 conf_get_mailfrom()：配置文件的 MAILFROM 行作为邮件 From 头默认值。
// config.c:660-674 mailfromline()：所有行的所有词用单空格拼起来。
fn config_mail_from(config: Option<&str>) -> Option<String> {
    let words = config_keyword_words(config, crate::superblock::CONF_MAILFROM)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    (!words.is_empty()).then(|| words.join(" "))
}

// 上游 conf_get_program()：配置文件的 PROGRAM 行是 --program 的默认值。
// config.c:677-684 programline()：与 mailline 同样只认第一个词。
fn config_alert_program(config: Option<&str>) -> Option<String> {
    config_keyword_words(config, crate::superblock::CONF_PROGRAM)
        .into_iter()
        .flatten()
        .next()
}

/// 某个关键字全部行的词表（按出现顺序），对应 config.c:872-919 conf_file() 把同一
/// 关键字的多次出现都交给同一个 line 函数。
fn config_keyword_words(config: Option<&str>, keyword: usize) -> Vec<Vec<String>> {
    config_lines(config)
        .iter()
        .filter(|line| line_is_keyword(line, keyword))
        .map(|line| {
            line.split_whitespace()
                .skip(1)
                .map(str::to_string)
                .collect()
        })
        .collect()
}

// 上游 --scan 装配把配置文件 ARRAY 行的 devices= 并入候选清单（config.c 的
// match_conf_content 路径）：显式列出的成员可能位于常规扫描范围之外；返回
// 全部 ARRAY 行的逗号分隔路径并集，不存在的路径由调用方按扫描语义忽略。
fn config_array_member_devices(config: Option<&str>) -> Vec<PathBuf> {
    let mut devices = Vec::new();
    for line in config_lines(config) {
        if !line_is_keyword(&line, crate::superblock::CONF_ARRAY) {
            continue;
        }
        let Some((_, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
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

/// config.c:1084-1093 conf_get_ident()：只比对 mdadm.conf 里 ARRAY 行的设备名（取 ARRAY
/// 后的第一个 token，写成 `name=` 的行 devname 为 NULL 不参与匹配）。
fn config_ident(dev: &str, config: Option<&str>) -> Option<String> {
    config_lines(config).into_iter().find(|line| {
        let (_, rest) = line.split_once(char::is_whitespace).unwrap_or(("", ""));
        if !line_is_keyword(line, crate::superblock::CONF_ARRAY) {
            return false;
        }
        match rest.split_whitespace().next() {
            Some(target) if !target.contains('=') => devname_matches(dev, target),
            _ => false,
        }
    })
}

/// config.c:1216-1242 devname_matches()：先剥 `/dev/md/` 或 `/dev/` 前缀，再把开头形如
/// `mdNN` 的 `md` 剔掉，最后才 strcmp；所以 `md9`、`/dev/md9`、`/dev/md/9` 互匹配。
fn devname_matches(name: &str, target: &str) -> bool {
    fn canonical(value: &str) -> &str {
        let base = value
            .strip_prefix("/dev/md/")
            .or_else(|| value.strip_prefix("/dev/"))
            .unwrap_or(value);
        if base.starts_with("md")
            && base[2..]
                .chars()
                .next()
                .is_some_and(|char| char.is_ascii_digit())
        {
            &base[2..]
        } else {
            base
        }
    }
    canonical(name) == canonical(target)
}

/// 上游 load_conffile()：文件选取见 superblock::conf_read_paths()（-c/--config 优先，
/// 否则 CONFFILE(+CONFFILE.d) → CONFFILE2(+CONFFILE2.d)），词法与注释处理见
/// superblock::conf_lines()：每行是 “关键字 词 词” 用单空格拼好的逻辑行。任何 conf
/// 访问都先过 load_conffile()（config.c:985 的 `loaded` 门），所以配置文件告警就在
/// 这里入缓冲。
fn config_lines(config: Option<&str>) -> Vec<String> {
    conf_load();
    crate::superblock::conf_lines(config)
}

/// config.c:105-121 match_keyword()：忽略大小写、至少 3 个字符的前缀，按 keywords[]
/// 的声明顺序取第一个命中。“mai” 是 MAILADDR、“mailf” 才是 MAILFROM。
fn line_is_keyword(line: &str, keyword: usize) -> bool {
    line.split_whitespace()
        .next()
        .is_some_and(|head| crate::superblock::conf_keyword(head) == Some(keyword))
}

/// mapfile.c:57-60 的 MAP_DIR/MAP_FILE 组合：map 本体、写完 rename 覆盖用的 map.new、
/// 以及 map_lock() 用来做 flock 的 map.lock（map_unlock 负者才删它）。
const MAP_PATH: &str = "/run/mdadm/map";
const MAP_NEW_PATH: &str = "/run/mdadm/map.new";
const MAP_LOCK_PATH: &str = "/run/mdadm/map.lock";
/// mapfile.c:57-61 `mapname[MAP_DIRNAME]`，也就是 MAP_DIR。
const MAP_DIR: &str = "/run/mdadm";
const DEV_MD_DIR: &str = "/dev/md/";

/// mapfile.c:41-47 `struct map_ent`：一行四个空格分隔字段——设备名（mdX/md_dX）、
/// 元数据版本（“1.2”、“0.90”，非持久阵列是 Build.c:85 的 STR_COMMON_NONE“none”）、
/// UUID、创建时 create_mddev 交回的 chosen_name（可能是 /dev/md/<name> 也可能是 /dev/mdN）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct MapEntry {
    devnm: String,
    metadata: String,
    uuid: [u32; 4],
    path: Option<String>,
}

/// mapfile.c:91 的 `fprintf("%08x:%08x:%08x:%08x ")`。
fn map_uuid_text(uuid: [u32; 4]) -> String {
    format!(
        "{:08x}:{:08x}:{:08x}:{:08x}",
        uuid[0], uuid[1], uuid[2], uuid[3]
    )
}

/// config.c:722-730 monitordelayline() + 1072-1076 conf_get_monitor_delay()：
/// `monitor_delay == 0` 才赋值，所以多个 MONITORDELAY 行里只有第一个能解析出非零值
/// 的词生效；没配就是 0，由 mdadm.c:1575 回落 60。
fn config_monitor_delay(config: Option<&str>) -> Option<u32> {
    config_keyword_words(config, crate::superblock::CONF_MONITORDELAY)
        .into_iter()
        .flatten()
        // 上游是 atoi()：取前缀十进制、碰到非数字就停（"9x" 算 9，"x9"/"-1" 都算 0）。
        .filter_map(|word| {
            let digits: String = word.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok()
        })
        .find(|value| *value != 0)
}

/// util.c:572-590 `__fname_from_uuid(id, swap=0, buf, ':')`：先 `strcpy(buf, "UUID-")`，
/// 再对四组各写 8 个十六进制位（组内 `for j=3..0` 取字节，swap=0 时 copy_uuid 只是
/// memcpy，所以小端机器上正好等价于该 int 的 `%08x`）。config.c:1342-1347 用的就是
/// 这一版，因此比 mapfile.c:91 多一个 “UUID-” 前缀。
fn conf_uuid_text(bytes: &[u8; 16]) -> String {
    format!(
        "UUID-{:08x}:{:08x}:{:08x}:{:08x}",
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]])
    )
}

/// config.c:1327-1360 conf_verify_devnames()：只看有身份信息、并且写了 devname 的
/// ARRAY 行（config.c:633-641 无身份信息的行不入 mddevlist），按表序两两比对，第一对
/// 重名就 pr_err 并 return 1 —— 后面的重名不会报。`<ignore>` 行整体跳过（config.c:225-228
/// 在配置文件里允许该词，devname 原样存成 “<ignore>”）。
fn conf_duplicate_devname_note(lines: &[String]) -> Option<String> {
    let arrays: Vec<(String, Option<[u8; 16]>)> = lines
        .iter()
        .filter(|line| line_is_keyword(line, crate::superblock::CONF_ARRAY))
        .filter_map(|line| {
            let (_, rest) = line.split_once(char::is_whitespace).unwrap_or(("", ""));
            if !conf_array_has_identity(rest) {
                return None;
            }
            let devname = conf_devname_token(rest)?;
            let uuid = conf_field(rest, "uuid")
                .as_deref()
                .and_then(|value| parse_uuid(value).ok());
            Some((devname, uuid))
        })
        .collect();
    for (index, (name, uuid)) in arrays.iter().enumerate() {
        if name == "<ignore>" {
            continue;
        }
        for (other_name, other_uuid) in arrays.iter().skip(index + 1) {
            if other_name != name {
                continue;
            }
            return Some(match (*uuid, *other_uuid) {
                (Some(first), Some(second)) => format!(
                    "mdadm: Devices {} and {} have the same name: {name}\n",
                    conf_uuid_text(&first),
                    conf_uuid_text(&second)
                ),
                _ => format!("mdadm: Device {name} given twice in config file\n"),
            });
        }
    }
    None
}

/// scan_assemble 的四道前置门（mdadm.c:1458-1466 + 1706-1720）：先两道 exit(1) 选项门
/// （--update / --backup_file，第二道上游拼的是带下划线的那个），再进 scan_assemble()
/// 看 ARRAY 行重名、看 DEVICE 清单能不能扫出东西。四道都在真正装配之前，候选在
/// native_dispatch 里一次性跑完（早于 validate() 的未实现选项门）。
fn scan_assemble_precheck(command: &MdCommand) -> Option<String> {
    if command.option("--update").is_some() {
        return Some("mdadm: --update not meaningful with a --scan assembly.\n".into());
    }
    if command.option("--backup-file").is_some() {
        return Some("mdadm: --backup_file not meaningful with a --scan assembly.\n".into());
    }
    let config = command.option("--config");
    let lines = config_lines(config);
    if let Some(note) = conf_duplicate_devname_note(&lines) {
        return Some(format!(
            "{note}mdadm: Duplicate MD device names in conf file were found.\n"
        ));
    }
    if conf_get_devs(config).is_empty() {
        return Some("mdadm: No devices listed in conf file were found.\n".into());
    }
    None
}

/// config.c:633-636 的“这行 ARRAY 有没有身份信息”：uuid=、devices=、super-minor=、
/// 或 member=+container= 四选一；`name=` 在 config.c:574-576 被直接丢弃，不算身份。
fn conf_array_has_identity(rest: &str) -> bool {
    conf_field(rest, "uuid")
        .as_deref()
        .and_then(|value| parse_uuid(value).ok())
        .is_some()
        || conf_field(rest, "devices").is_some()
        || conf_super_minor(rest).is_some()
        || (conf_field(rest, "member").is_some() && conf_field(rest, "container").is_some())
}

/// config.c:985-1035 load_conffile() 的首次解析产物。上游用 `loaded` 标志保证一个
/// 进程只解析一遍配置文件，解析期间的 pr_err（stderr）与 ident_log 的 pr_info
/// （stdout，config.c:151-160 cmdline=false 分支）因此都是命令输出的一部分。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ConfNotes {
    loaded: bool,
    stderr: String,
    stdout: String,
    /// config.c:433-437 parse_auto() 认不出取值时 exit(2)，后面的行不再解析。
    fatal: bool,
    /// config.c:639-645：只有带身份信息的 ARRAY 行才进 mddevlist，顺序即文件顺序；
    /// Monitor.c:244 / mdadm.c:1705 的 conf_get_ident(NULL) 遍历的就是这一份。
    arrays: Vec<ConfArray>,
    /// config.c:443-514 createline() 的全局 createinfo，conf_get_create_info() 取的就是
    /// 它；多条 CREATE 行按出现次序叠加，后面的行只改自己写到的字段。
    create: ConfCreate,
    /// config.c:904-909 交给 policyline()（policy.c:479-503）的 POLICY / PART-POLICY 行，
    /// 存的是 policy.c:499-501 头插之后的遍历序（也就是文件倒序）。
    policies: Vec<PolicyRule>,
}

thread_local! {
    static CONF_NOTES: std::cell::RefCell<ConfNotes> =
        std::cell::RefCell::new(ConfNotes::default());
}

/// 取走并清空配置文件告警缓冲，用法与 cli::take_parse_notes 一致。
fn take_conf_notes() -> ConfNotes {
    CONF_NOTES.with(|notes| std::mem::take(&mut *notes.borrow_mut()))
}

/// config.c:985-1035 load_conffile()：已解析过就返回缓存；首次解析先立 `loaded`，
/// 免得解析过程中别的 conf 访问者再递归进来。
fn conf_load() -> ConfNotes {
    let cached = CONF_NOTES.with(|notes| {
        let mut notes = notes.borrow_mut();
        if notes.loaded {
            Some(notes.clone())
        } else {
            notes.loaded = true;
            None
        }
    });
    if let Some(notes) = cached {
        return notes;
    }
    let mut notes = scan_conf_notes();
    notes.loaded = true;
    CONF_NOTES.with(|cell| *cell.borrow_mut() = notes.clone());
    notes
}

/// 只读已经解析过的那份，绝不触发 load_conffile()：上游 config_rules 有没有内容，
/// 完全取决于调用时刻之前有没有人真的访问过 conf_get_*（config.c:984-990 的 loaded）。
/// Write_rules()（policy.c:894）自己从不读配置，就是靠这一点决定要不要出规则。
fn conf_cached() -> Option<ConfNotes> {
    CONF_NOTES.with(|cell| {
        let notes = cell.borrow();
        notes.loaded.then(|| notes.clone())
    })
}

/// 只取走缓冲的文本、保留 `loaded`/`fatal`：上游的 conf 告警是 load 当场写的，
/// 后面再取也只能拿到空文本，不能因此重解析一遍（config.c:985 的 loaded 是全局的）。
fn drain_conf_notes() -> (String, String) {
    CONF_NOTES.with(|cell| {
        let mut notes = cell.borrow_mut();
        (
            std::mem::take(&mut notes.stderr),
            std::mem::take(&mut notes.stdout),
        )
    })
}

/// 有些模式（monitor 的事件流）不等命令结束就直接写 fd 1/fd 2，缓冲的解析期与
/// 配置文件告警必须先落到它们前面，否则同一个 fd 上的行序会和上游相反。
fn flush_pending_notes() {
    let notes = crate::cli::take_parse_notes();
    let (stderr, stdout) = drain_conf_notes();
    for line in notes {
        eprint!("{line}");
    }
    eprint!("{stderr}");
    if !stdout.is_empty() {
        let _ = std::io::stdout().lock().write_all(stdout.as_bytes());
    }
}

/// config.c:872-921 conf_file()：逐行按关键字分派。未知关键字打的是 `line`，而
/// `line` 是 dl 链表头、printf 停在第一个 NUL，所以只有首词会被打印。
fn scan_conf_notes() -> ConfNotes {
    conf_notes_in(&crate::superblock::conf_word_lines(None))
}

/// 测试用的糖：把 “关键字 词 词” 形式的字面行拆成词向量后跑真正的解析器。
#[cfg(test)]
fn conf_notes_in_lines(lines: &[&str]) -> ConfNotes {
    let words: Vec<Vec<String>> = lines
        .iter()
        .map(|line| line.split(' ').map(str::to_string).collect())
        .collect();
    conf_notes_in(&words)
}

/// 把已拆成逻辑行词向量的 conf 内容跑一遍告警解析，单独拆出来是为了让 config.c 的
/// 整族文案能脱离真实 mdadm.conf 单测。词向量而不能是先拼好的字符串：POLICY 行的值
/// 可以带空格（lib.c:336-413 conf_word 只在引号外切词）。
fn conf_notes_in(lines: &[Vec<String>]) -> ConfNotes {
    let mut notes = ConfNotes::default();
    for line in lines {
        let Some((keyword, rest)) = line.split_first() else {
            continue;
        };
        let words = rest.iter().map(String::as_str);
        let fatal = match crate::superblock::conf_keyword(keyword) {
            None => {
                let _ = write!(notes.stderr, "mdadm: Unknown keyword {keyword}\n");
                false
            }
            Some(crate::superblock::CONF_DEVICES) => {
                conf_devline_notes(words, &mut notes);
                false
            }
            Some(crate::superblock::CONF_ARRAY) => conf_arrayline_notes(words, &mut notes),
            Some(crate::superblock::CONF_CREATE) => conf_createline_notes(words, &mut notes),
            Some(crate::superblock::CONF_POLICY) => {
                conf_policyline_notes(words, false, &mut notes);
                false
            }
            Some(crate::superblock::CONF_PART_POLICY) => {
                conf_policyline_notes(words, true, &mut notes);
                false
            }
            // MAILADDR/MAILFROM/PROGRAM/HOMEHOST/HOMECLUSTER/AUTO/SYSFS/MONITORDELAY
            // 这几条 line 函数里没有 pr_err/pr_info。
            _ => false,
        };
        if fatal {
            notes.fatal = true;
            break;
        }
    }
    // policyline()/policy_add() 都是 `pr->next = config_rules; config_rules = pr;`
    // （policy.c:499-501 / 526-528）→ generate_entries() 的遍历序是文件倒序。
    notes.policies.reverse();
    notes
}

/// policy.c:479-503 policyline() 认下的键。find_rule()（policy.c:807-816）从头插链表
/// 取首个命中，等价于行内最后一次出现的同名键。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PolicyRule {
    /// rule_part（PART-POLICY 行）还是 rule_policy。
    part: bool,
    path: Option<String>,
    kind: Option<String>,
    /// pol_metadata：只影响 auto=/action= 适用于哪个元数据版本（pol_merge 先扫一遍
    /// 规则串拿它，再逐条 pol_new），本身不产生任何 dev_policy 条目。
    metadata: Option<String>,
    action: Option<String>,
    /// pol_auto：AUTO 行经 autoline()→policy_add() 也是往 config_rules 里塞
    /// `auto=<val> metadata=<版本>` 的 POLICY 规则（config.c:852-859），所以它与用户
    /// 写的 POLICY 行在 path_policy() 里是同一份清单。
    auto: Option<String>,
    /// policy.c:488-489：这一行出现过 path=，于是 config_rules_has_path=1，
    /// disk_policy() 才去扫 /dev/disk/by-path。
    has_path: bool,
    /// try_rule() 把每个命中的词都 `r->next = *rp; *rp = r` 串进去，所以 find_rule()/
    /// write_rule() 只看最后一个，而 pol_match()（policy.c:269-297）是遍历全部。两个
    /// 消费端对同一行的取值不一样，这里两份都存。
    paths: Vec<String>,
    kinds: Vec<String>,
}

/// policy.c:463-477 try_rule()：`strncmp(w, name, len) == 0 && w[len] == '='`，
/// 大小写敏感（跟 ARRAY 行的 strncasecmp 不一样）。
fn policy_word_value<'a>(word: &'a str, name: &str) -> Option<&'a str> {
    if word.len() <= name.len() || !word.starts_with(name) {
        return None;
    }
    (word.as_bytes()[name.len()] == b'=').then(|| &word[name.len() + 1..])
}

/// policy.c:479-503：else-if 链的顺序是 path、type、metadata、action、domain、auto，
/// 六个都试不中才逐词 pr_err。path 命中时上游还置 config_rules_has_path
/// （policy.c:488-489），那只影响 disk_policy() 要不要去 /dev/disk/by-path 找路径。
fn conf_policyline_notes<'a>(
    words: impl Iterator<Item = &'a str>,
    part: bool,
    notes: &mut ConfNotes,
) {
    let mut rule = PolicyRule {
        part,
        ..Default::default()
    };
    for word in words {
        if let Some(value) = policy_word_value(word, "path") {
            rule.path = Some(value.to_string());
            rule.paths.push(value.to_string());
            rule.has_path = true;
        } else if let Some(value) = policy_word_value(word, "type") {
            rule.kind = Some(value.to_string());
            rule.kinds.push(value.to_string());
        } else if let Some(value) = policy_word_value(word, "metadata") {
            rule.metadata = Some(value.to_string());
        } else if let Some(value) = policy_word_value(word, "action") {
            rule.action = Some(value.to_string());
        } else if policy_word_value(word, "domain").is_some() {
            // pol_domain 只有 domain_merge/domain_test 那条链读，候选不实现域匹配。
        } else if let Some(value) = policy_word_value(word, "auto") {
            rule.auto = Some(value.to_string());
        } else {
            let _ = write!(
                notes.stderr,
                "mdadm: policy rule {word} unrecognised and ignored\n"
            );
        }
    }
    notes.policies.push(rule);
}

/// policy.c:564-577 map_act()：mdadm.h:1437-1447 的 act_include..act_err 依次是
/// 1..=6，只认五个字面量（strncmp 级精确、区分大小写），其余一律 act_err=6；而
/// generate_entries 的门是 `map_act(...) >= act_spare_same_slot`（4）→ 写错的 action
/// 反而能过（g85 的 pci-5/pci-8 两条都被上游写进规则）。
fn policy_action_rank(action: &str) -> u8 {
    match action {
        "include" => 1,
        "re-add" => 2,
        "spare" => 3,
        "spare-same-slot" => 4,
        "force-spare" => 5,
        _ => 6,
    }
}

/// policy.c:825-845 write_rule()：BINDIR 是 Makefile:88 + Makefile:149 编译期定的
/// “/sbin”；`char line[1024]` 配 `snprintf(line, sizeof(line)-1, ...)` 只能留 1022 个
/// 字节，被截时连行尾换行都没了，下一条规则会接在同一行里（g85 的 maxlen=1144）。
fn udev_rule_text(rule: &PolicyRule) -> String {
    let Some(path) = rule.path.as_deref() else {
        return String::new();
    };
    let kind = if rule.part {
        Some("part") // policy.c:833-834 的 force_part 盖掉行里的 type= 值
    } else {
        rule.kind.as_deref()
    };
    let line = match kind {
        Some(kind) => format!(
            "ACTION==\"add\", SUBSYSTEM==\"block\", ENV{{DEVTYPE}}==\"{kind}\", \
             ENV{{ID_PATH}}==\"{path}\", RUN+=\"/sbin/mdadm --incremental $env{{DEVNAME}}\"\n"
        ),
        None => format!(
            "ACTION==\"add\", SUBSYSTEM==\"block\", ENV{{ID_PATH}}==\"{path}\", \
             RUN+=\"/sbin/mdadm --incremental $env{{DEVNAME}}\"\n"
        ),
    };
    let mut end = line.len().min(1022);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].to_string()
}

/// policy.c:836-887 generate_entries()：action 过门 + 有 path 的 POLICY/PART-POLICY 行，
/// 同 path 只留链表上第一个（也就是文件里最后一条）。duplicate 那个循环的守卫是
/// `dup->type != rule_policy && loop->type != rule_part`，于是 POLICY 行只跟更早的
/// POLICY 比、PART-POLICY 行跟全部比 —— 上游就是这个不对称行为（g85 的 pci-1 两条都出）。
fn udev_rule_entries(rules: &[PolicyRule]) -> String {
    let mut out = String::new();
    for (index, rule) in rules.iter().enumerate() {
        let Some(action) = rule.action.as_deref() else {
            continue;
        };
        if policy_action_rank(action) < 4 {
            continue;
        }
        let Some(path) = rule.path.as_deref() else {
            continue;
        };
        let duplicate = rules[..index].iter().any(|dup| {
            if dup.part && !rule.part {
                return false;
            }
            let Some(dup_action) = dup.action.as_deref() else {
                return false;
            };
            if policy_action_rank(dup_action) < 4 {
                return false;
            }
            dup.path.as_deref() == Some(path)
        });
        if duplicate {
            continue;
        }
        out.push_str(&udev_rule_text(rule));
    }
    out
}

thread_local! {
    /// policy.c:59-67 的 `static const char *prev`：上游比的是 metadata 字符串的**指针**，
    /// 所以同一条规则多次 pol_new（action=/domain=/auto= 共用一份 metadata）只报一句
    /// “metadata=%s unrecognised”，而两条规则写同样文本要各报一句。候选拿规则在
    /// config_rules 里的下标当指针等价物，取“最后一次报过的那条规则”这个弱语义。
    static POLICY_BAD_METADATA: std::cell::RefCell<Option<usize>> =
        std::cell::RefCell::new(None);
}

/// policy.c:192-225 disk_paths()：只收 /dev/disk/by-path 下 d_type==DT_LNK、stat 之后是
/// 块设备且 devt 对得上的项，存的是**裸符号链接名**（`xstrdup(ent->d_name)`）——
/// 于是 `POLICY path=/dev/disk/by-path/xxx` 永远匹配不上（g87 R2）。
fn disk_path_names(major: u32, minor: u32) -> Vec<String> {
    let mut paths = Vec::new();
    let Ok(entries) = fs::read_dir("/dev/disk/by-path") else {
        return paths;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            continue;
        }
        let Ok(metadata) = fs::metadata(entry.path()) else {
            continue;
        };
        if !metadata.file_type().is_block_device() {
            continue;
        }
        let Ok(number) = DeviceNumber::from_rdev(metadata.rdev()) else {
            continue;
        };
        if number.major != major || number.minor != minor {
            continue;
        }
        paths.push(entry.file_name().to_string_lossy().into_owned());
    }
    paths
}

/// policy.c:228-238 disk_type()：stat /sys/dev/block/M:m/partition 能成就算分区。
fn disk_type_name(major: u32, minor: u32) -> &'static str {
    if Path::new(&format!("/sys/dev/block/{major}:{minor}/partition")).exists() {
        "part"
    } else {
        "disk"
    }
}

/// policy.c:260-298 pol_match()：pathok/typeok 的初值 0 是“这一行没写这个键”，两个都没
/// 写就匹配一切设备；写了但一台都没命中就是 -1，整行作废。fnmatch 的 flags 是 0，
/// 所以 `*` 能吃掉 `/`（glob_match 正是不区分路径分隔符的那一支）；type 用 strcmp。
fn policy_rule_matches(rule: &PolicyRule, paths: Option<&[String]>, type_name: &str) -> bool {
    let mut path_ok: i8 = 0;
    let mut type_ok: i8 = 0;
    if !rule.paths.is_empty() {
        path_ok = -1;
        if let Some(paths) = paths {
            if rule
                .paths
                .iter()
                .any(|pattern| paths.iter().any(|path| glob_match(pattern, path)))
            {
                path_ok = 1;
            }
        }
    }
    if !rule.kinds.is_empty() {
        type_ok = -1;
        if rule.kinds.iter().any(|kind| kind == type_name) {
            type_ok = 1;
        }
    }
    path_ok >= 0 && type_ok >= 0
}

/// policy.c:43-76 pol_new() 的 metadata 归一：先按 superlist 名字逐个 strcmp（注意大小写
/// 敏感，跟 autoline() 的 strcasecmp 不一样），再认 “1/1.0/1.1/1.2”→1.x；都不算就
/// pr_err 一句并把这条规则钉在 "unknown" 上，于是 conf_test_metadata 的 pol_for_each
/// 再也匹配不到它（g87 Z6）。
fn policy_metadata_version(text: &str, index: usize, notes: &mut String) -> Option<&'static str> {
    if let Some(version) = crate::superblock::SUPERLIST
        .iter()
        .find(|version| *version == &text)
    {
        return Some(version);
    }
    if matches!(text, "1" | "1.0" | "1.1" | "1.2") {
        return Some("1.x");
    }
    let reported = POLICY_BAD_METADATA.with(|cell| *cell.borrow());
    if reported != Some(index) {
        let _ = write!(
            notes,
            "mdadm: metadata={text} unrecognised - ignoring rule\n"
        );
        POLICY_BAD_METADATA.with(|cell| *cell.borrow_mut() = Some(index));
    }
    None
}

/// 单测专用的复位：POLICY_BAD_METADATA 是进程级的，同一个测试里连跑两次规则扫掠
/// 时得能回到“还没报过”的初始态。
#[cfg(test)]
fn reset_policy_bad_metadata() {
    POLICY_BAD_METADATA.with(|cell| *cell.borrow_mut() = None);
}

/// policy.c:365-380 path_policy() 里 `auto=` 的那一支：把 config_rules（文件倒序，
/// notes.policies 已经是这个序）中匹配上这台设备的规则合并成 conf_test_metadata 吃的
/// `(metadata, value)` 清单。三点简化都有源码依据：
/// - PART-POLICY 行走 pol_merge_part()（policy.c:313-353），它只合 action/domain，
///   **不合 auto**，所以这里只扫 POLICY 行；
/// - metadata= 缺省 → 对 superlist 四个版本各发一条。上游 pol_for_each 的判定是
///   `!p->metadata || strcmp(p->metadata, version)==0`，而 version 恒是这四个名字之一，
///   两种写法逐字等价；
/// - conf_test_metadata（config.c:1173-1181）只 strcmp "yes"/"homehost"/"no" 三个字面值
///   （大小写敏感），其余取值不产生任何条目，等价于没写。
fn device_policy_auto(dev: (u32, u32), notes: &mut String) -> Vec<(&'static str, &'static str)> {
    // config_rules 是 policyline()/policy_add() 逐个头插出来的，也就是文件倒序；autoline()
    // 追加的规则不写 path=/type=，永远匹配，候选在 conf_auto_rules() 里单独给。这里只须
    // 拿到 POLICY 行的遍历序（notes.policies 在 conf_notes_in() 末尾已经翻成链表序），
    // 因为它是 POLICY_BAD_METADATA 那句 pr_err 的唯一产出源。
    let policies = conf_load().policies;
    // policy.c:498 disk_policy()：config_rules_has_path 为假时 paths=NULL，写过 path=
    // 的规则一律匹配不上，也不必去扫 /dev/disk/by-path。
    let has_path = policies.iter().any(|rule| rule.has_path);
    let paths = has_path.then(|| disk_path_names(dev.0, dev.1));
    let type_name = disk_type_name(dev.0, dev.1);
    policy_auto_for_rules(&policies, paths.as_deref(), type_name, notes)
}

/// `device_policy_auto()` 的纯函数部分：给定 config_rules 的遍历序、这台设备的
/// by-path 裸名清单（可 NULL）与类型，算出它带走的 `(metadata, auto)` 条目。
/// 单测走这一层，不碰 /dev、/sys 与全局 conf 缓存。
fn policy_auto_for_rules(
    policies: &[PolicyRule],
    paths: Option<&[String]>,
    type_name: &str,
    notes: &mut String,
) -> Vec<(&'static str, &'static str)> {
    policies
        .iter()
        .enumerate()
        .filter(|(_, rule)| !rule.part && policy_rule_matches(rule, paths, type_name))
        .flat_map(|(index, rule)| policy_auto_entries(rule, index, notes))
        .collect()
}

/// 把一条命中设备的 POLICY 规则摊平成若干 `(metadata, auto)` 条目；index 是这条规则在
/// config_rules 里的下标，只用来复现 pol_new() 那句 pr_err 的按指针去重。
fn policy_auto_entries(
    rule: &PolicyRule,
    index: usize,
    notes: &mut String,
) -> Vec<(&'static str, &'static str)> {
    let Some(auto) = rule.auto.as_deref() else {
        return Vec::new();
    };
    let value = match auto {
        "yes" => crate::superblock::AUTO_YES,
        "no" => crate::superblock::AUTO_NO,
        "homehost" => crate::superblock::AUTO_HOMEHOST,
        _ => return Vec::new(),
    };
    let scoped: Vec<&'static str> = match rule.metadata.as_deref() {
        None => crate::superblock::SUPERLIST.to_vec(),
        Some(text) => policy_metadata_version(text, index, notes)
            .into_iter()
            .collect(),
    };
    scoped
        .into_iter()
        .map(|metadata| (metadata, value))
        .collect()
}

/// Assemble.c:314/548 与 Incremental.c:171 的 `devid_policy(rdev)`：拿设备号的 major/minor
/// 去走 disk_policy()。拿不到 devt（不是块设备）时上游也不会调到这里，给空清单。
fn device_auto_for(path: &Path, notes: &mut String) -> Vec<(&'static str, &'static str)> {
    match fs::metadata(path)
        .ok()
        .and_then(|metadata| DeviceNumber::from_rdev(metadata.rdev()).ok())
    {
        Some(number) => device_policy_auto((number.major, number.minor), notes),
        None => Vec::new(),
    }
}

/// super.c:load_super1() 命中哪个小版本就把 st->minor_version 设成几（super1.c:2208-2291），
/// dup_super(st) 之后后面每一块盘都按那一个偏移探测。候选按超级块在盘上的位置反推：
/// 数据区从 0 扇区起的是 1.0，超级块在 0 扇区的是 1.1，其余盘首布局算 1.2。
fn super1_minor(superblock: &Superblock) -> i32 {
    if superblock.data_offset == 0 {
        0
    } else if superblock.super_offset == 0 {
        1
    } else {
        2
    }
}

/// config.c:521-534 devline()：只有 “首字符是 /” 或 partitions/containers 三种词会
/// 进 cdevlist，其余整词 pr_err（上游拼写就是少一个 ‘g’ 的 unreconised）。
fn conf_devline_notes<'a>(words: impl Iterator<Item = &'a str>, notes: &mut ConfNotes) {
    for word in words {
        if word.starts_with('/')
            || word.eq_ignore_ascii_case("partitions")
            || word.eq_ignore_ascii_case("containers")
        {
            continue;
        }
        let _ = write!(
            notes.stderr,
            "mdadm: unreconised word on DEVICE line: {word}\n"
        );
    }
}

/// config.c:209-256 _ident_set_devname(cmdline=false)：devname 只认第一个词，后面的
/// 同类词走 ident_log；`<ignore>` 在配置文件里放行并原样存词，`/dev/mdN`、
/// `/dev/md_dN`（parse_num 后 <=127）直接放行，其余剥 `/dev/md/`、`/dev/md_` 前缀后
/// 过 POSIX 字符集与 MD_NAME_MAX。失败写 **stdout**，且 “Not POSIX compatible” 用
/// 剥前缀后的名字、“Already defined”/“Invalid length” 用原始词。
fn conf_set_devname(array: &mut ConfArray, word: &str, notes: &mut ConfNotes) {
    if array.devname.is_some() {
        conf_ident_log(array, word, word, "Already defined", notes);
        return;
    }
    if word.eq_ignore_ascii_case("<ignore>")
        || MdCommand::is_md_numbered(word, "/dev/md")
        || MdCommand::is_md_numbered(word, "/dev/md_d")
    {
        array.devname = Some(word.to_string());
        return;
    }
    let name = word
        .strip_prefix("/dev/md/")
        .or_else(|| word.strip_prefix("/dev/md_"))
        .unwrap_or(word);
    if !MdCommand::is_posix_name(name) {
        conf_ident_log(array, name, word, "Not POSIX compatible", notes);
        return;
    }
    // lib.c:37-45 is_string_lq(name, MD_NAME_MAX + 1)：长度必须 1..=32；
    // config.c:249 传的是原始 devname，不是剥前缀后的 name。
    if name.is_empty() || name.len() > 32 {
        conf_ident_log(array, word, word, "Invalid length", notes);
        return;
    }
    array.devname = Some(word.to_string());
}

/// config.c:151-160 ident_log(cmdline=false)：pr_info 写 stdout 并补 “Value ignored.”。
/// `shown` 是各调用点实际传进去的那个串（POSIX 门用剥前缀的名字，其余用原词）。
fn conf_ident_log(
    _array: &ConfArray,
    shown: &str,
    _word: &str,
    reason: &str,
    notes: &mut ConfNotes,
) {
    let _ = write!(
        notes.stdout,
        "mdadm: Value \"{shown}\" cannot be set as devname. Reason: {reason}. Value ignored.\n"
    );
}

/// config.c:540-641 arrayline() 认下的字段。`name=` 在 config.c:574-576 被 continue
/// 丢掉，所以 ident->name 恒空，身份判定里那一支永远不成立。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ConfArray {
    devname: Option<String>,
    uuid: Option<[u8; 16]>,
    super_minor: Option<i32>,
    devices: Option<String>,
    bitmap_file: Option<String>,
    spare_group: Option<String>,
    spare_disks: i32,
    member: Option<String>,
    container: Option<String>,
    // config.c:621 mis.autof = parse_auto(w + 5, "auto type", 0)：只有 ARRAY 行写了
    // auto= 才非 0（ident_init 里 autof 是 0）
    autof: i32,
}

impl ConfArray {
    /// config.c:633-636：四选一（uuid / devices / super-minor / member+container）才算
    /// 有身份；devices= 哪怕值是空串，xstrdup 回来也非 NULL，同样算身份。
    fn has_identity(&self) -> bool {
        self.uuid.is_some()
            || self.devices.is_some()
            || self.super_minor.is_some()
            || (self.container.is_some() && self.member.is_some())
    }

    fn is_ignore(&self) -> bool {
        self.devname
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case("<ignore>"))
    }
}

/// ARRAY 行的 if-chain 是按 strncasecmp 前缀匹配的，`w[0]=='/'` 或不含 ‘=’ 的词先被
/// 当成 devname，所以 `/dev/md/auto=bad` 走的是 devname 而不是 auto。
fn conf_word_is(value: &str, key: &str) -> bool {
    value
        .get(..key.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(key))
}

/// 返回是否触发 parse_auto 的 exit(2)。
fn conf_arrayline_words<'a>(
    words: impl Iterator<Item = &'a str>,
    notes: &mut ConfNotes,
) -> (ConfArray, bool) {
    let mut array = ConfArray::default();
    for word in words {
        let value = |key: &str| &word[key.len()..];
        if word.starts_with('/') || !word.contains('=') {
            conf_set_devname(&mut array, word, notes);
        } else if conf_word_is(word, "uuid=") {
            if array.uuid.is_some() {
                let _ = write!(
                    notes.stderr,
                    "mdadm: only specify uuid once, {word} ignored.\n"
                );
            } else if let Ok(uuid) = parse_uuid(value("uuid=")) {
                array.uuid = Some(uuid);
            } else {
                let _ = write!(notes.stderr, "mdadm: bad uuid: {word}\n");
            }
        } else if conf_word_is(word, "super-minor=") {
            if array.super_minor.is_some() {
                let _ = write!(
                    notes.stderr,
                    "mdadm: only specify super-minor once, {word} ignored.\n"
                );
            } else if let Some(minor) = conf_super_minor_word(value("super-minor=")) {
                array.super_minor = Some(minor);
            } else {
                let _ = write!(notes.stderr, "mdadm: invalid super-minor number: {word}\n");
            }
        } else if conf_word_is(word, "name=") {
            // config.c:574-576：配置文件里的 name= 直接丢弃，不告警也不算身份。
        } else if conf_word_is(word, "bitmap=") {
            if array.bitmap_file.is_some() {
                // 上游这句结尾没有句号、%s 后面直接跟 “ignored”，与 devices/spare-group 不同。
                let _ = write!(
                    notes.stderr,
                    "mdadm: only specify bitmap file once. {word} ignored\n"
                );
            } else {
                array.bitmap_file = Some(value("bitmap=").to_string());
            }
        } else if conf_word_is(word, "devices=") {
            if array.devices.is_some() {
                let _ = write!(
                    notes.stderr,
                    "mdadm: only specify devices once (use a comma separated list). {word} ignored\n"
                );
            } else {
                array.devices = Some(value("devices=").to_string());
            }
        } else if conf_word_is(word, "spare-group=") {
            if array.spare_group.is_some() {
                let _ = write!(
                    notes.stderr,
                    "mdadm: only specify one spare group per array. {word} ignored.\n"
                );
            } else {
                array.spare_group = Some(value("spare-group=").to_string());
            }
        } else if conf_word_is(word, "spares=") {
            array.spare_disks = atoi_prefix(value("spares="));
        } else if conf_word_is(word, "metadata=") {
            if !metadata_desc_known(value("metadata=")) {
                let _ = write!(
                    notes.stderr,
                    "mdadm: metadata format {} unknown, ignored.\n",
                    value("metadata=")
                );
            }
        } else if conf_word_is(word, "auto=") {
            match conf_parse_auto(value("auto="), "auto type", false, notes) {
                None => return (array, true),
                Some(autof) => array.autof = autof,
            }
        } else if conf_word_is(word, "member=") {
            array.member = Some(value("member=").to_string());
        } else if conf_word_is(word, "container=") {
            array.container = Some(value("container=").to_string());
        } else if conf_word_is(word, "level=")
            || conf_word_is(word, "disks=")
            || conf_word_is(word, "num-devices=")
        {
            // 只为兼容 --brief 的输出，map_name/atoi 都不产生告警。
        } else {
            let _ = write!(
                notes.stderr,
                "mdadm: unrecognised word on ARRAY line: {word}\n"
            );
        }
    }
    (array, false)
}

fn conf_arrayline_notes<'a>(words: impl Iterator<Item = &'a str>, notes: &mut ConfNotes) -> bool {
    let (array, fatal) = conf_arrayline_words(words, notes);
    if fatal {
        return true;
    }
    if !array.has_identity() {
        // config.c:637 打的是 mis.devname，裸 ARRAY 行时它是 NULL，glibc 的 %s 收成 “(null)”。
        let _ = write!(
            notes.stderr,
            "mdadm: ARRAY line {} has no identity information.\n",
            array.devname.as_deref().unwrap_or("(null)")
        );
    } else {
        notes.arrays.push(array);
    }
    false
}

/// Monitor.c:258 的 `snprintf(st->devname, ..., DEV_MD_DIR "%s", basename(devname))`：
/// conf 里的 /dev/mdN 会被改写成 /dev/md/mdN 这个通常不存在的命名目录节点。
fn monitor_seed_name(devname: &str) -> String {
    format!("/dev/md/{}", devname.rsplit('/').next().unwrap_or(devname))
}

/// Monitor.c:243-244 的 conf_get_ident(NULL)：mdadm.conf 里那批有身份的 ARRAY 行。
fn conf_ident_arrays() -> Vec<ConfArray> {
    conf_load().arrays
}

/// config.c:1078-1081 conf_get_create_info()：CREATE 行攒出来的默认值，没写过任何
/// CREATE 行时就是 config.c:385-393 的静态初值。
fn conf_createinfo() -> ConfCreate {
    conf_load().create
}

/// config.c:443-514 createline() 改写的 `struct createinfo`。初值在 config.c:385-393，
/// 其中 gid/mode 取决于 `#ifdef DEBIAN`（Ubuntu 的包带 -DDEBIAN，所以默认是 disk/0660），
/// autof 默认 2（yes）、names 默认 0（继续用编号阵列）、bblist 默认 1（写坏块日志）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfCreate {
    uid: i32,
    gid: i32,
    autof: i32,
    mode: i32,
    names: bool,
    bblist: bool,
    metadata: Option<String>,
}

impl Default for ConfCreate {
    fn default() -> Self {
        ConfCreate {
            uid: 0,
            gid: 6,
            autof: 2,
            mode: 0o660,
            names: false,
            bblist: true,
            metadata: None,
        }
    }
}

/// config.c:443-514 createline()：CREATE 行的 owner/group/mode/metadata 都会改写全局
/// createinfo，认不出来只 pr_err；只有 auto= 那一条会 exit(2)。两边共用这一份解析，
/// 告警与取值必须来自同一个 if-chain，否则会出现“报了错但仍改了默认值”的分叉。
fn conf_createline_notes<'a>(words: impl Iterator<Item = &'a str>, notes: &mut ConfNotes) -> bool {
    for word in words {
        let value = |key: &str| &word[key.len()..];
        if conf_word_is(word, "auto=") {
            match conf_parse_auto(value("auto="), "auto=", true, notes) {
                None => return true,
                Some(autof) => notes.create.autof = autof,
            }
        } else if conf_word_is(word, "owner=") {
            if value("owner=").is_empty() {
                let _ = write!(notes.stderr, "mdadm: missing owner name\n");
            } else {
                // config.c:456-465：先按十进制 strtoul，没吃满整串才当名字查 passwd；
                // 查不到只 pr_err，uid 仍保留 strtoul 的那半个数（“12abc” → 12）。
                let (parsed, consumed) = strtoul_prefix(value("owner="), 10);
                notes.create.uid = parsed;
                if consumed != value("owner=").len() {
                    match account_id("/etc/passwd", value("owner=")) {
                        Some(uid) => notes.create.uid = uid,
                        None => {
                            let _ = write!(
                                notes.stderr,
                                "mdadm: CREATE user {} not found\n",
                                value("owner=")
                            );
                        }
                    }
                }
            }
        } else if conf_word_is(word, "group=") {
            if value("group=").is_empty() {
                let _ = write!(notes.stderr, "mdadm: missing group name\n");
            } else {
                let (parsed, consumed) = strtoul_prefix(value("group="), 10);
                notes.create.gid = parsed;
                if consumed != value("group=").len() {
                    match account_id("/etc/group", value("group=")) {
                        Some(gid) => notes.create.gid = gid,
                        None => {
                            let _ = write!(
                                notes.stderr,
                                "mdadm: CREATE group {} not found\n",
                                value("group=")
                            );
                        }
                    }
                }
            }
        } else if conf_word_is(word, "mode=") {
            if value("mode=").is_empty() {
                let _ = write!(notes.stderr, "mdadm: missing CREATE mode\n");
            } else {
                // config.c:486-492：八进制 strtoul，没吃满就退回 0600 并告警。
                let (parsed, consumed) = strtoul_prefix(value("mode="), 8);
                if consumed != value("mode=").len() {
                    notes.create.mode = 0o600;
                    let _ = write!(
                        notes.stderr,
                        "mdadm: unrecognised CREATE mode {}\n",
                        value("mode=")
                    );
                } else {
                    notes.create.mode = parsed;
                }
            }
        } else if conf_word_is(word, "metadata=") {
            // config.c:494-501：逐个 supertype 试 match_metadata_desc，第一个命中的
            // 就是默认元数据；都不命中才告警（ARRAY 行那句是 “ignored.”）。
            if metadata_desc_known(value("metadata=")) {
                notes.create.metadata = Some(value("metadata=").to_string());
            } else {
                let _ = write!(
                    notes.stderr,
                    "mdadm: metadata format {} unknown, ignoring\n",
                    value("metadata=")
                );
            }
        } else if word.eq_ignore_ascii_case("names=yes") {
            // 上游这四条都是 strncasecmp 带 NUL 的定长比较，等价于整词相等；
            // “names=yes2” 落不进这里，而是报 unrecognised word。
            notes.create.names = true;
        } else if word.eq_ignore_ascii_case("names=no") {
            notes.create.names = false;
        } else if word.eq_ignore_ascii_case("bbl=no") {
            notes.create.bblist = false;
        } else if word.eq_ignore_ascii_case("bbl=yes") {
            notes.create.bblist = true;
        } else {
            let _ = write!(
                notes.stderr,
                "mdadm: unrecognised word on CREATE line: {word}\n"
            );
        }
    }
    false
}

/// config.c:397-441 parse_auto()：no/yes/md 三个精确词先返回，否则从尾部剥数字与
/// 一个 ‘-’，再按 md/yes/mdp/p/part 定 autof 基础值并 `|= num << 3`。认不出来 pr_err
/// 两行并 exit(2)，所以返回 Option：None 就是已 exit，Some 是上游那个 autof。
/// msg 在 ARRAY 行是 “auto type”，CREATE 行是 “auto=”。
fn conf_parse_auto(value: &str, msg: &str, config: bool, notes: &mut ConfNotes) -> Option<i32> {
    let base = if value.is_empty() {
        2
    } else if value.eq_ignore_ascii_case("no") {
        1
    } else if value.eq_ignore_ascii_case("yes") {
        2
    } else if value.eq_ignore_ascii_case("md") {
        if config {
            5
        } else {
            3
        }
    } else {
        let chars: Vec<char> = value.chars().collect();
        let mut end = chars.len();
        while end > 0 && chars[end - 1].is_ascii_digit() {
            end -= 1;
        }
        let mut num = 4;
        if end < chars.len() {
            let digits: String = chars[end..].iter().collect();
            num = digits.parse::<i32>().unwrap_or(0).max(1);
        }
        if end > 0 && chars[end - 1] == '-' {
            end -= 1;
        }
        let head: String = chars[..end].iter().collect();
        let lower = head.to_ascii_lowercase();
        let kind = if lower == "md" {
            if config {
                5
            } else {
                3
            }
        } else if lower == "yes" {
            2
        } else if lower == "mdp" {
            if config {
                6
            } else {
                4
            }
        } else if lower == "p" || lower.starts_with("part") {
            6
        } else {
            let _ = write!(
                notes.stderr,
                "mdadm: {msg} arg of \"{value}\" unrecognised: use no,yes,md,mdp,part\n        optionally followed by a number.\n"
            );
            return None;
        };
        // config.c:436：只有走到尾部剥数字那一分支才合并 num，no/yes/md 三个整词不带。
        return Some(kind | (num << 3));
    };
    Some(base)
}

/// lib.c 的 atoi()：取前缀十进制（可带一个符号），碰不到数字就算 0。
fn atoi_prefix(value: &str) -> i32 {
    let text = value.trim_start();
    let signed = text.strip_prefix('+').or_else(|| text.strip_prefix('-'));
    let digits = signed.unwrap_or(text);
    let end = digits
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(digits.len());
    let head = &digits[..end];
    if head.is_empty() || head == "-" || head == "+" {
        return 0;
    }
    let prefix = if signed.is_some() && digits[..end].starts_with('-') {
        "-"
    } else {
        ""
    };
    format!("{prefix}{}", head.trim_start_matches(['-', '+']))
        .parse::<i32>()
        .unwrap_or(0)
}

/// config.c:560-573 的 strtol(w+12, &endptr, 10)：必须吃完整串、非负、且不越过
/// INT_MAX；`super-minor=` 空串同样算 invalid。
fn conf_super_minor_word(value: &str) -> Option<i32> {
    let digits = value.strip_prefix('+').unwrap_or(value);
    if digits.is_empty() || !digits.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    digits.parse::<i32>().ok().filter(|minor| *minor >= 0)
}

/// superlist[] 四个 supertype 的 match_metadata_desc：super0 先成对剥前导 0 再比
/// “0”/“0.90”/“”/“0.91”/“0.swap”/“0.9”，super1 剥掉全部前导 0 再比 1.x 与 “1”，
/// imsm/ddf 只认自己的名字与 “default”（clean build 没定义 DEFAULT_OLD_METADATA，
/// 所以 “default” 归 super1）。
fn metadata_desc_known(value: &str) -> bool {
    if value.eq_ignore_ascii_case("imsm") || value.eq_ignore_ascii_case("ddf") {
        return true;
    }
    let mut zeroless = value;
    while zeroless.starts_with("00") {
        zeroless = &zeroless[1..];
    }
    if matches!(zeroless, "0" | "0.90" | "0.91" | "0.swap" | "0.9" | "") {
        return true;
    }
    matches!(
        value.trim_start_matches('0'),
        "1" | "1.0" | "1.00" | "1.1" | "1.01" | "1.2" | "1.02" | "default"
    )
}

/// strtoul(str, &ep, base) 的近似：吃前导空白、可选正负号（负数按无符号回绕）
/// 和尽可能多的进位制位，返回 (截到 i32 的值, 吃掉的字节数)。调用方拿
/// “吃掉多少个 == 整串长” 代指上游的 `*ep == 0`。
fn strtoul_prefix(value: &str, base: u32) -> (i32, usize) {
    let bytes = value.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && (bytes[index] as char).is_ascii_whitespace() {
        index += 1;
    }
    let sign = match bytes.get(index) {
        Some(b'+') | Some(b'-') => {
            let sign = bytes[index];
            index += 1;
            Some(sign)
        }
        _ => None,
    };
    let digits = index;
    let mut number: u64 = 0;
    while index < bytes.len() {
        match (bytes[index] as char).to_digit(base) {
            Some(digit) => {
                number = number
                    .saturating_mul(u64::from(base))
                    .saturating_add(u64::from(digit));
                index += 1;
            }
            None => break,
        }
    }
    if index == digits {
        // 一个数位都没吃到：strtoul 返回 0 且 ep 指回原串，调用方因此会走“查名字”分支。
        return (0, 0);
    }
    let raw = if sign == Some(b'-') {
        0u64.wrapping_sub(number)
    } else {
        number
    };
    (raw as u32 as i32, index)
}

/// getpwnam/getgrnam 的近似：候选不链 NSS，只看本机 passwd/group 两个文件的
/// 第三个字段（passwd 是 name:x:uid:gid:…，group 是 name:x:gid:…）。
fn account_id(path: &str, name: &str) -> Option<i32> {
    fs::read_to_string(path).ok().and_then(|text| {
        text.lines()
            .find(|line| line.split(':').next() == Some(name))
            .and_then(|line| line.split(':').nth(2))
            .and_then(|field| field.parse::<i32>().ok())
    })
}

/// mapfile.c:196 的 `sscanf(buf, " %s %s %x:%x:%x:%x %200s")`：四段十六进制缺一个
/// 字段就不算一行有效记录（map_add 不被调用）。
fn map_uuid_words(text: &str) -> Option<[u32; 4]> {
    let words: Option<Vec<u32>> = text
        .split(':')
        .map(|word| u32::from_str_radix(word, 16).ok())
        .collect();
    words.and_then(|words| (words.len() == 4).then(|| TryFrom::try_from(words).unwrap()))
}

/// super1.c:961-968 uuid_from_super1()：16 个磁盘字节原样拷进 `int uuid[4]`，mapfile.c:91
/// 再逐字 `%08x`，所以小端机器上每组是磁盘字节序的反转（与 format_uuid 给的反不一
/// 样：主机上 `MD_UUID=50885b49:...` 的阵列，map 行写的是 `495b8850:...`）。0.90
/// （uuid_from_super0，super0.c:397）直接用四个 u32，走 super0_uuid_words 那边。
fn map_superblock_uuid(bytes: &[u8; 16]) -> [u32; 4] {
    let mut words = [0u32; 4];
    for (index, chunk) in bytes.chunks_exact(4).enumerate() {
        words[index] = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    words
}

/// mapfile.c:64-76 open_map()：只要 mapmode 带 O_CREAT（MAP_NEW/MAP_LOCK 两个）就先
/// `(void)mkdir("/run/mdadm", 0755)`——不判断结果，也不报错。这一步是 /run/mdadm 在
/// create 路径上被重建的唯一原因：map_read（MAP_READ，O_RDONLY）不建目录，打不开就
/// 走 RebuildMap()，而 RebuildMap 里的 map_lock 同样带 O_CREAT。
fn map_dir_prepare() {
    let _ = fs::create_dir(MAP_DIR);
}

/// mapfile.c:108-133 map_lock()：创建 map.lock、flock(LOCK_EX)，fstat 发现 nlink==0
/// （持锁者已 unlink）就重来；map_unlock（mapfile.c:136-148）先 unlink 再关。候选把
/// 锁的持有窗口缩到一次“读-改-写”，与上游一样能保证同一时刻只有一个写者。
fn map_locked<T>(body: impl FnOnce(&mut Vec<MapEntry>) -> T) -> T {
    let lock = (|| -> Option<File> {
        for _ in 0..100 {
            map_dir_prepare();
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .open(MAP_LOCK_PATH)
                .ok()?;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return None;
            }
            if file.metadata().map(|meta| meta.nlink() > 0).unwrap_or(true) {
                return Some(file);
            }
            drop(file);
        }
        None
    })();
    let mut entries = map_read_file();
    let result = body(&mut entries);
    map_write(&entries);
    if let Some(file) = lock {
        let _ = fs::remove_file(MAP_LOCK_PATH);
        drop(file);
    }
    result
}

/// mapfile.c:177-202 map_read() 的行解析部分（不做 RebuildMap）。path 缺省不算一行，
/// 但可以为空串（Build.c:85 的非持久阵列就是这样）。
fn map_parse(text: &str) -> Vec<MapEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // mapfile.c:196 的 `" %s %s %x:%x:%x:%x %200s"` 要凑满 7 次转换才算一行：两个
        // 单词、四个用 “:” 分隔的十六进制段（同一行里只算一个 token）、再加一个非空的
        // path；path 超长时 %200s 只取前 200 个字符，剩下的丢弃。
        let Some(uuid) = fields.get(2).and_then(|word| map_uuid_words(word)) else {
            continue;
        };
        let Some(path) = fields.get(3) else {
            continue;
        };
        entries.push(MapEntry {
            devnm: fields[0].to_string(),
            metadata: fields[1].to_string(),
            uuid,
            path: Some(path.chars().take(200).collect()),
        });
    }
    entries
}

fn map_read_file() -> Vec<MapEntry> {
    map_parse(&fs::read_to_string(MAP_PATH).unwrap_or_default())
}

/// mapfile.c:177-194 map_read()：文件打不开（不存在、无权限）时先 RebuildMap() 再读
/// 一次，还是打不开就交回空表。
fn map_entries() -> Vec<MapEntry> {
    if fs::metadata(MAP_PATH).is_err() {
        rebuild_map();
    }
    map_read_file()
}

/// mapfile.c:85-94 map_write() 的行拼装：四个字段各带一个尾随空格，path 为 NULL 时
/// 交空串（glibc 的 `%s` 只在传 NULL 给 fprintf 时才打 "(null)"，这里三元已经挡掉）。
fn map_text(entries: &[MapEntry]) -> String {
    entries
        .iter()
        .map(|entry| {
            format!(
                "{} {} {} {}\n",
                entry.devnm,
                entry.metadata,
                map_uuid_text(entry.uuid),
                entry.path.clone().unwrap_or_default()
            )
        })
        .collect()
}

/// mapfile.c:78-105 map_write()：先写 map.new，fflush 无错才 rename 覆盖 map，
/// 失败则删掉半成品。
fn map_write(entries: &[MapEntry]) -> bool {
    let text = map_text(entries);
    map_dir_prepare();
    let written = fs::write(MAP_NEW_PATH, &text).is_ok();
    if !written {
        let _ = fs::remove_file(MAP_NEW_PATH);
        return false;
    }
    match fs::rename(MAP_NEW_PATH, MAP_PATH) {
        Ok(()) => true,
        Err(_) => {
            let _ = fs::remove_file(MAP_NEW_PATH);
            false
        }
    }
}

/// mapfile.c:217-241 map_update()：按 devnm 就地改一条（metadata/uuid/path 全部覆盖），
/// 没找到就 map_add 插到表头，然后整体重写。
fn map_update(devnm: &str, metadata: &str, uuid: [u32; 4], path: Option<&str>) {
    if devnm.is_empty() {
        return;
    }
    map_locked(|entries| {
        if let Some(entry) = entries.iter_mut().find(|entry| entry.devnm == devnm) {
            entry.metadata = metadata.to_string();
            entry.uuid = uuid;
            entry.path = path.map(str::to_string);
        } else {
            entries.insert(
                0,
                MapEntry {
                    devnm: devnm.to_string(),
                    metadata: metadata.to_string(),
                    uuid,
                    path: path.map(str::to_string),
                },
            );
        }
    });
}

/// mapfile.c:263-272 map_remove() + Manage.c:473-475：--stop 成功后按 devnm 删条目并
/// 回写（devnm 为空直接返回）。
fn map_remove(devnm: &str) {
    if devnm.is_empty() {
        return;
    }
    map_locked(|entries| entries.retain(|entry| entry.devnm != devnm));
}

/// mapfile.c:108-133 map_lock() 的“长时间持有”版：Incremental.c:263 拿锁后一路握到 545
/// 或收尾，中途 `goto out`（集群阵列那一支）甚至不解锁，于是 /run/mdadm/map.lock 就留在
/// 盘上。候选不能走 `map_locked()`：那个短窗口会在结束时 unlink 掉当前持有者刚建的锁。
fn map_lock_hold() -> Option<File> {
    for _ in 0..100 {
        map_dir_prepare();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .open(MAP_LOCK_PATH)
            .ok()?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return None;
        }
        // 持锁者已经 unlink → 锁在一个陈旧的 inode 上，重取
        if file.metadata().map(|meta| meta.nlink() > 0).unwrap_or(true) {
            return Some(file);
        }
        drop(file);
    }
    None
}

/// mapfile.c:136-148 map_unlock()：先 unlink 再关（只有持锁者可以删），没持锁时什
/// 么都不做。
fn map_unlock(lock: &mut Option<File>) {
    if let Some(file) = lock.take() {
        let _ = fs::remove_file(MAP_LOCK_PATH);
        drop(file);
    }
}

/// mapfile.c:217-241 map_update() 在 `-I` 那个长锁窗口里的等价物：不重开 map.lock，而是
/// 在调用方手里那份表的克隆上就地改（改不到就 map_add 插到表头），剔掉 map_by_uuid 标过
/// bad 的条目（命中那一条先清 bad），再整体重写。
fn map_update_scoped(
    map: &[MapEntry],
    stale: &[String],
    devnm: &str,
    metadata: &str,
    uuid: [u32; 4],
    path: &str,
) {
    let mut next = map.to_vec();
    match next.iter_mut().find(|entry| entry.devnm == devnm) {
        Some(entry) => {
            entry.metadata = metadata.to_string();
            entry.uuid = uuid;
            entry.path = Some(path.to_string());
        }
        None => next.insert(
            0,
            MapEntry {
                devnm: devnm.to_string(),
                metadata: metadata.to_string(),
                uuid,
                path: Some(path.to_string()),
            },
        ),
    }
    next.retain(|entry| entry.devnm == devnm || !stale.iter().any(|bad| bad == &entry.devnm));
    map_write(&next);
}

/// util.c mddev_busy()：设别名还出现在 /proc/mdstat 里（含 inactive）就算活着；
/// mapfile.c:274-353 的三个查找都只认这种条目。调用方把这份活名集合带进来，
/// 一是避开重复解析 mdstat，二是让单测能造自己的占用集。
fn map_live_names() -> BTreeSet<String> {
    mdstat_entries(&mdstat_text()).keys().cloned().collect()
}

fn map_by_uuid<'a>(
    entries: &'a [MapEntry],
    uuid: [u32; 4],
    live: &BTreeSet<String>,
) -> Option<&'a MapEntry> {
    entries
        .iter()
        .find(|entry| entry.uuid == uuid && live.contains(&entry.devnm))
}

fn map_by_devnm<'a>(
    entries: &'a [MapEntry],
    devnm: &str,
    live: &BTreeSet<String>,
) -> Option<&'a MapEntry> {
    entries
        .iter()
        .find(|entry| entry.devnm == devnm && live.contains(devnm))
}

/// mapfile.c:314-337 map_by_name()：只在 path 是 /dev/md/<name> 且节还在时命中。
fn map_by_name<'a>(
    entries: &'a [MapEntry],
    name: &str,
    live: &BTreeSet<String>,
) -> Option<&'a MapEntry> {
    entries.iter().find(|entry| {
        entry
            .path
            .as_deref()
            .is_some_and(|path| path.strip_prefix(DEV_MD_DIR) == Some(name))
            && live.contains(&entry.devnm)
    })
}

/// util.c map_dev() 的取值习惯：先拿 /dev/md/ 下指向该内核节点的符号链接（上游靠它
/// 给 udev 供 MD_DEVNAME），没有就退回实际节点 /dev/<devnm>。
fn map_dev_name(devnm: &str) -> String {
    if let Ok(entries) = fs::read_dir("/dev/md") {
        for entry in entries.flatten() {
            let target = fs::read_link(entry.path())
                .ok()
                .and_then(|target| Some(target.file_name()?.to_string_lossy().to_string()));
            if target.as_deref() == Some(devnm) {
                return entry.path().display().to_string();
            }
        }
    }
    format!("/dev/{devnm}")
}

/// mapfile.c:356-500 RebuildMap()：按 /proc/mdstat 逐个阵列取一台能读出超级块的成员，
/// 用它的 uuid 与元数据版本登一条；map_dev() 取不到 /dev/md/ 前缀的名字时，上游先问
/// mdadm.conf 的 ARRAY 行（conf_match），再按 homehost 合成一个带后缀的展示名。
fn rebuild_map() {
    let host = home_host();
    let mut entries: Vec<MapEntry> = Vec::new();
    for array in parse_mdstat(&mdstat_text()) {
        let mut identity: Option<(String, [u32; 4], String, i32)> = None;
        for (_, path, _) in sysfs_dev_members(&array.name) {
            let Some(path) = path else { continue };
            if let Ok(superblock) = Superblock::read(&path) {
                identity = Some((
                    superblock.metadata_version(),
                    map_superblock_uuid(&superblock.array_uuid),
                    superblock.name.clone(),
                    // super1.c:990 getinfo_super1 固定交 -1，所以带 super-minor= 的
                    // ARRAY 行对 1.x 永远不命中。
                    -1,
                ));
                break;
            }
            if let Ok(super0) = Super0::read(&path) {
                // super0.c:466 getinfo_super0 的 name 就是超级块里的 md_minor 数字串。
                identity = Some((
                    "0.90".to_string(),
                    super0.uuid,
                    super0.md_minor.to_string(),
                    super0.md_minor as i32,
                ));
                break;
            }
        }
        // 成员没有一个带可读超级块（非持久阵列、外部元数据）时上游直接跳过这一台。
        let Some((metadata, uuid, name, md_minor)) = identity else {
            continue;
        };
        let linked = map_dev_name(&array.name);
        let path = if linked.starts_with(DEV_MD_DIR) {
            // 节点链接已经在 /dev/md/ 下，直接用它（mapfile.c:414-417 的短路分支）。
            linked
        } else if let Some(path) = conf_match_path(uuid, md_minor) {
            // mapfile.c:425-436：ARRAY 行里写死的绝对设备名优先于合成名字。
            path
        } else {
            // 否则按 mapfile.c:425-493 合成一个 /dev/md/<name>：本机（homehost:/any:）
            // 剥掉 host: 前缀，残缺名字用元数据类名加数字后缀。
            let local = host
                .name
                .as_deref()
                .is_some_and(|home| name.starts_with(&format!("{home}:")))
                || name.starts_with("any:");
            let mut base = if local {
                name.split_once(':').map_or(name.as_str(), |(_, tail)| tail)
            } else {
                name.as_str()
            };
            // 只有“既不是本机、又要求 homehost、且配置里没占这个名字”时才强制数字后缀；
            // 名字里带 “host:” 前缀的外来阵列一律照原样用（mapfile.c:466-475）。
            let mut suffix =
                if !local && !name.contains(':') && (host.require || !conf_name_is_free(base)) {
                    Some(0u32)
                } else {
                    None
                };
            let mut sep = "_";
            if base.is_empty() {
                // info->name 为空时退回超级块类型名（super1 是 “rdma”）；它以字母结尾，
                // 所以强制后缀时要换成无分隔号的 “rdma0”。
                base = "rdma";
                if suffix.is_none() {
                    suffix = Some(0);
                    sep = "";
                }
            }
            let mut unum: i32 = suffix.map_or(-1, |number| number as i32);
            loop {
                // unum < 0 先试不带后缀的名字，冲突后从 0 起加号（mapfile.c:478-489）。
                let candidate = if unum >= 0 {
                    format!("{DEV_MD_DIR}{base}{sep}{unum}")
                } else {
                    format!("{DEV_MD_DIR}{base}")
                };
                unum += 1;
                if !Path::new(&candidate).symlink_metadata().is_ok()
                    && !entries
                        .iter()
                        .any(|entry| entry.path.as_deref() == Some(candidate.as_str()))
                {
                    break candidate;
                }
            }
        };
        // map_add（mapfile.c:164-175）是插到表头的，所以 map 文件里的行序与 mdstat 相反。
        entries.insert(
            0,
            MapEntry {
                devnm: array.name.clone(),
                metadata,
                uuid,
                path: Some(path),
            },
        );
    }
    map_write(&entries);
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
    let text = fs::read_to_string(path)
        .map_err(|_| monitor_error(&format!("mdadm: Cannot open {AUTOREBUILD_PID_PATH} file.")))?;
    let Some(pid) = monitor_number(text.trim().split_whitespace().next()) else {
        return Err(monitor_error(&format!(
            "mdadm: Cannot read pid from {AUTOREBUILD_PID_PATH} file."
        )));
    };
    let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
        // 上游：pid 已消失或 /proc/<pid>/comm 读不到时只记 dprintf，继续运行
        return Ok(());
    };
    // 上游 strncmp(basename(comm), Name, strlen(Name))，而 Name 是编译期常量 "mdadm"
    // （mdadm.c:41）；测试环境里本程序叫 raidman-mdadm，/proc/<pid>/comm 与之不等，
    // 因此额外把自身镜像名也算作同一个持有者，保持“同一程序重复启动”可被识别。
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
    use std::os::unix::fs::DirBuilderExt;
    // 上游只 mkdir(MDMON_DIR, 0700)，EEXIST 视作成功，不会去创建缺失的父目录。
    match std::fs::DirBuilder::new().mode(0o700).create(MDMON_DIR) {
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
    // open(O_WRONLY|O_CREAT|O_TRUNC, 0700)，上游这里不打印 strerror。
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(AUTOREBUILD_PID_PATH)
        .map_err(|_| {
            monitor_error(&format!(
                "mdadm: Error opening {AUTOREBUILD_PID_PATH} file."
            ))
        })?;
    file.write_all(format!("{}\n", std::process::id()).as_bytes())
        .map_err(|_| {
            monitor_error(&format!(
                "mdadm: Error opening fd for {AUTOREBUILD_PID_PATH} file."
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
    // mdstat.c:228-230 的 “super <版本>” token：内部元数据是 “1.2”，外部是
    // “external:imsm” 或子阵列的 “external:/md127/0”。load_containers 与
    // misc_scan 的成员判定都靠它。
    metadata_version: Option<String>,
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
                metadata_version: None,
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
            let tokens: Vec<&str> = trimmed.split_whitespace().collect();
            if let Some(index) = tokens.iter().position(|token| *token == "super") {
                array.metadata_version = tokens.get(index + 1).map(|value| value.to_string());
            }
            for token in tokens {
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
    // st->from_config：初值来自 mdadm.conf 的 ARRAY 行，Wrong-Level 那类事件对它静默
    from_config: bool,
    // st->err：本轮观测失败计数，>0 时不产生成员事件也不计入 anyredundant
    err: i32,
    // st->utime：上游用它区分“首次观测”与“状态无变化”
    utime: u32,
    // st->percent：上一轮的 mdstat 同步百分比（RESYNC_* 哨兵或 0..=100）
    percent: i32,
    working: i32,
    spare: i32,
    failed: i32,
    // st->active / st->raid：Monitor.c:930/935 在完整路径末尾才赋值，快速返回路径
    // （:825）沿用上轮的值参与 anydegraded 与 try_spare_migration 的判定
    active: i32,
    raid: i32,
    // st->external：阵列元数据是 external:（imsm/ddf 容器或子阵列）。候选不支持
    // external 元数据，但上游的 container_choose_spare/link_containers_with_subarrays
    // 都靠它分流，迁移时必须先排掉。
    external: bool,
    // st->expected_spares：来自 ARRAY 行的 spares=；显式设备且 conf 没匹配行时为 -1
    // （上游 xcalloc 的 0 只给 --scan 的 conf 行，Monitor.c:262/283-285）
    expected_spares: i32,
    // st->spare_group：ARRAY 行的 spare-group=，跨阵列备用盘迁移的唯一域来源
    spare_group: Option<String>,
    // st->devstate[]/st->devid[]：槽位号 -> 成员状态、设备路径与块设备号
    disks: BTreeMap<i32, MonitorDisk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitorDisk {
    // MD_DISK_* 位图（DISK_FAULTY / DISK_SYNC / DISK_REMOVED）
    state: i32,
    // 上游存 dev_t，解析失败时为 NULL；这里用 None 表示同样的语义
    device: Option<String>,
    // st->devid[]：GET_DISK_INFO 给的原拼设备号，choose_spare/move_spare 靠它
    numbers: (i32, i32),
}

impl MonitorTrack {
    // 上游 xcalloc 后只填 devname/devnm/percent/from_auto/err，其余字段保持 0；
    // expected_spares 由三个入口各自覆写（conf 行 0/取值、显式设备 -1/取值、自动纳管 -1）。
    fn new(devname: String, from_auto: bool) -> Self {
        Self {
            devname,
            devnm: None,
            from_auto,
            from_config: false,
            // 自动纳管的条目以 err=1 起步，下一轮成功观测才转成 NewArray
            err: i32::from(from_auto),
            utime: 0,
            percent: RESYNC_UNKNOWN,
            working: 0,
            spare: 0,
            failed: 0,
            active: 0,
            raid: 0,
            external: false,
            expected_spares: -1,
            spare_group: None,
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

// 上游主循环里对 statelist 的整轮扫描；返回本轮事件、被 mdstat 认领的阵列名集合
// （对应上游把已匹配的 mdstat 条目 devnm 清零，避免 --scan 重复纳管）与 anydegraded。
fn monitor_round(
    mdstat: &[MdstatArray],
    tracks: &mut [MonitorTrack],
    increment: i32,
    test: bool,
) -> (Vec<MonitorEvent>, BTreeSet<String>, bool) {
    let mut events = Vec::new();
    let mut matched = BTreeSet::new();
    let mut anydegraded = false;
    // 上游就是沿 statelist 链表走，候选的 Vec 顺序即是那个链序
    for track in tracks.iter_mut() {
        if check_monitored_array(track, mdstat, &mut matched, increment, test, &mut events) {
            anydegraded = true;
        }
    }
    (events, matched, anydegraded)
}

// 上游 check_array()：先取回本轮观测（I/O），再交给纯函数做事件判定，
// 这样 4.3 的全部判定分支可以脱离 root 环境和真实阵列单测。
fn check_monitored_array(
    track: &mut MonitorTrack,
    mdstat: &[MdstatArray],
    matched: &mut BTreeSet<String>,
    increment: i32,
    test: bool,
    events: &mut Vec<MonitorEvent>,
) -> bool {
    let observed = observe_monitored_array(track, mdstat, matched);
    monitor_transitions(track, &observed, increment, test, events)
}

/// 一轮观测到的阵列事实，与上游 check_array() 从 ioctl/sysfs/mdstat 取到的数据一一对应。
#[derive(Debug, Clone, Default)]
struct MonitorObservation {
    // 上游 goto disappeared：设备节点打不开、array_state 非活动或 sysfs 读不到
    unavailable: bool,
    // Monitor.c:776 mse->level == NULL：external 容器，不走 active 也不报 DeviceDisappeared
    container: bool,
    // 上游 !mse：阵列不在 mdstat 里，只累加 err 不发事件
    absent: bool,
    // metadata_version 以 “external:” 开头：上游靠它区分容器/子阵列并走
    // container_choose_spare，候选的 spare 迁移只处理 internal 元数据
    external: bool,
    // sra->array.level，0(raid0)/-1(linear、容器) 时上游按 Wrong-Level 处理
    level: i32,
    // array.utime，external 阵列恒 0 时上游用 utime+1 制造差异
    utime: u32,
    // working/spare/failed/active 全部来自 sysfs_read(GET_DEVS|GET_STATE) 的计数
    // （sysfs.c:368-396），不是 GET_ARRAY_INFO 的同名字段，两者在 faulty spare 上不等
    working: i32,
    spare: i32,
    failed: i32,
    // sra->array.raid_disks / active_disks，try_spare_migration 的两道门
    raid: i32,
    active: i32,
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
            percent: RESYNC_NONE,
            ..Self::default()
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
    mdstat: &[MdstatArray],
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
    let Some(entry) = mdstat.iter().find(|array| array.name == devnm) else {
        return MonitorObservation::absent();
    };
    // 上游 mse2->devnm[0] = 0：已被前一个 statelist 条目认领的阵列，本轮只能算不存在
    if !matched.insert(devnm.clone()) {
        return MonitorObservation::absent();
    }
    // 下面的任一读取失败都让上游跳到 disappeared，unavailable 保持 true
    let mut observed = MonitorObservation {
        percent: entry.percent,
        degraded_pattern: entry.degraded_pattern(),
        // Monitor.c:776 is_container：mdstat 行没有 level token 就是容器（external:...）
        container: entry.level.is_empty(),
        // Monitor.c:879-887 的 parent_devnm 只能由 “external:/dev/mdX/…” 填上，
        // try_spare_migration 里那三处容器/子阵列门全看它，先按同一个前缀识别
        external: entry
            .metadata_version
            .as_deref()
            .is_some_and(|version| version.starts_with("external:")),
        ..MonitorObservation::missing()
    };
    // 上游对容器跳过 md_array_active()（容器设备本身不跑 array_state）
    if !observed.container && !monitor_array_active(&file, &devnm) {
        return observed;
    }
    let Ok(info) = get_array_info(&file) else {
        return observed;
    };
    // 上游 sysfs_read(GET_LEVEL|GET_DISKS|GET_DEVS|GET_STATE) 失败同样按消失处理：
    // level/raid_disks/dev-* 目录/成员的 state 任一处读不到都 goto abort。
    let Some(counts) = sysfs_array_counts(&devnm) else {
        return observed;
    };
    let Some(raw_level) = read_sysfs(&devnm, "level") else {
        return observed;
    };
    observed.unavailable = false;
    observed.level = level_number(&raw_level).unwrap_or(-1);
    observed.utime = info.utime;
    observed.working = counts.working;
    observed.spare = counts.spare;
    observed.failed = counts.failed;
    observed.raid = counts.raid;
    observed.active = counts.active;
    // Monitor.c:863 的 remaining_disks 是 sra->array.nr_disks，也就是 sysfs 里 slot
    // 可读的 dev-* 条目数，不是 GET_ARRAY_INFO 的同名字段（后者把 slot 读不到的
    // 残留条目也算进去），这里必须用 sysfs 的计数来决定扫到第几个槽位。
    observed.disks = monitor_disks(&file, counts.members);
    if observed.level > 0 {
        observed.mismatch =
            read_sysfs(&devnm, "mismatch_cnt").and_then(|value| value.trim().parse::<i32>().ok());
    }
    observed
}

/// sysfs.c:279-396 的 GET_DEVS|GET_STATE 计数：四个计数都是逐成员 sysfs `state`
/// 字符串推出来的，跟 GET_ARRAY_INFO 的同名域仅在 faulty spare 上不等。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SysfsMemberCounts {
    // sra->array.raid_disks
    raid: i32,
    // sra->array.nr_disks：slot 可读的 dev-* 目录数（陈旧的 block/dev 也计数）
    members: i32,
    active: i32,
    working: i32,
    spare: i32,
    failed: i32,
}

/// sysfs_read(-1, devnm, GET_LEVEL|GET_DISKS|GET_DEVS|GET_STATE) 的计数部分。
/// 返回 None 等价于上游 sra == NULL（check_array 走 goto disappeared）：
/// raid_disks 读不到、md/dev-* 目录打不开、slot 不可读但 block 链接仍在、
/// 成员 state 读不到，都是 goto abort。
fn sysfs_array_counts(devnm: &str) -> Option<SysfsMemberCounts> {
    let directory = Path::new("/sys/block").join(devnm).join("md");
    let entries = fs::read_dir(&directory).ok()?;
    let raid =
        read_sysfs(devnm, "raid_disks").and_then(|value| value.trim().parse::<i32>().ok())?;
    let mut counts = SysfsMemberCounts {
        raid,
        ..SysfsMemberCounts::default()
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("dev-") {
            continue;
        }
        let path = entry.path();
        if fs::read_to_string(path.join("slot")).is_err() {
            // sysfs.c:305-319：slot 读不到时只有 “连 block 软链也没了” 才当成盘
            // 已经消失而跳过；readlink 成功或报 ENAMETOOLONG 都表示现场异常，整次
            // sysfs_read 作废。
            match fs::read_link(path.join("block")) {
                Err(error) if error.raw_os_error() != Some(libc::ENAMETOOLONG) => continue,
                _ => return None,
            }
        }
        counts.members += 1;
        // sysfs.c:327-333：block/dev 读不到是对刚热删设备的陈旧引用，不计入任何计数
        if fs::read_to_string(path.join("block/dev")).is_err() {
            continue;
        }
        // sysfs.c:336-342：块设备自己报 offline 时整个成员跳过
        if let Ok(state) = fs::read_to_string(path.join("block/device/state")) {
            if state.starts_with("offline") {
                continue;
            }
        }
        let Ok(state) = fs::read_to_string(path.join("state")) else {
            return None;
        };
        if state.contains("faulty") {
            // 只置 MD_DISK_FAULTY，不进 working/active/spare 任何一项
            continue;
        }
        counts.working += 1;
        let sync = state.contains("in_sync");
        if sync {
            counts.active += 1;
        }
        // state == 0：既非 sync 也非 faulty，就是空闲备用盘
        if !sync {
            counts.spare += 1;
        }
    }
    // sysfs.c:394-396：failed 是减法推出来的，raid_disks 为 0 时不算
    if counts.raid != 0 {
        counts.failed = counts.raid - counts.active - counts.spare;
    }
    Some(counts)
}

// 上游 check_array() 的事件判定：顺序与条件严格对齐 4.3，包括“状态无变化”的快速返回。
// 返回值即上游的 retval：该轮结束时阵列是否处于「active < raid 且无备用盘」的降级态，
// Monitor.c:303 用它汇总 anydegraded，只有降级阵列才会被 try_spare_migration 当作迁入方。
#[allow(clippy::too_many_arguments)]
fn monitor_transitions(
    track: &mut MonitorTrack,
    observed: &MonitorObservation,
    increment: i32,
    test: bool,
    events: &mut Vec<MonitorEvent>,
) -> bool {
    // 上游 info.test：首轮对每个被监控阵列各发一条 TestMessage
    if test {
        events.push(MonitorEvent::new("TestMessage", &track.devname));
    }
    if observed.unavailable {
        monitor_disappeared(track, observed, events);
        return false;
    }
    if observed.absent {
        track.err += 1;
        return false;
    }
    // sra->array.level：raid0 为 0，linear/容器(none) 为 -1，两者都不做故障监控；
    // Monitor.c:800 额外排除 from_config 的条目（conf ARRAY 行写的就是阵列本名，
    // 对 raid0/linear 只累 err 不告警）。
    if observed.level == 0 || observed.level == -1 {
        if track.err == 0 && !track.from_config {
            events.push(MonitorEvent::wrong_level(&track.devname));
        }
        track.err += 1;
        return false;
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
        // 上游 goto out：与上轮完全一致，不重复产生事件，但降级判定沿用上轮的
        // active/raid/spare（Monitor.c:825-828）
        return track.active < track.raid && track.spare == 0;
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
        let numbers = current.map(|disk| disk.numbers).unwrap_or((0, 0));
        track.disks.insert(
            slot,
            MonitorDisk {
                state,
                device,
                numbers,
            },
        );
        slot += 1;
    }
    track.working = observed.working;
    track.spare = observed.spare;
    track.failed = observed.failed;
    track.active = observed.active;
    track.raid = observed.raid;
    track.external = observed.external;
    track.utime = utime;
    track.err = 0;
    // Monitor.c:936-938：本轮结论用刚更新的计数
    track.active < track.raid && track.spare == 0
}

// 上游 disappeared 分支：仅在首次失败且不是容器时报 DeviceDisappeared，随后靠 err 抑制。
fn monitor_disappeared(
    track: &mut MonitorTrack,
    observed: &MonitorObservation,
    events: &mut Vec<MonitorEvent>,
) {
    if track.err == 0 && !observed.container {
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
                        numbers: (disk.major, disk.minor),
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
// 返回是否新加了条目（对应上游的 new_found）。
fn add_monitored_arrays(
    mdstat: &[MdstatArray],
    tracks: &mut Vec<MonitorTrack>,
    matched: &BTreeSet<String>,
    test: bool,
    reporter: &MonitorReporter,
) -> bool {
    let mut found = false;
    for array in mdstat {
        if array.skippable_level()
            || matched.contains(&array.name)
            || tracks
                .iter()
                .any(|track| track.devnm.as_deref() == Some(array.name.as_str()))
        {
            continue;
        }
        let devname = format!("/dev/{}", array.name);
        // Monitor.c:963 get_md_name() 先走 is_mddev()（= open_mddev(dev, 1)）：节点不在
        // 就一句 “error opening …” 然后丢掉该候选（连 st 都不建，所以下一轮还会再说）。
        if let Some(message) = mddev_missing_note(&devname) {
            eprint!("{message}");
            continue;
        }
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
        found = true;
        // 上游 st->next = *statelist; *statelist = st;，新条目总是插到表头
        tracks.insert(0, track);
        // Monitor.c:1001 alert(EVENT_TEST_MESSAGE) 就在新条目入列之后当场发出
        if test {
            reporter.report(&MonitorEvent::new("TestMessage", &tracks[0].devname));
        }
    }
    found
}

/// Monitor.c:1167-1231 try_spare_migration()：每台“降级且无备用盘”的阵列去同组
/// 另一台满员阵列里搬一块空闲备用盘（每台每轮最多一块，搬成即 break）。
/// 上游在同一趟循环里边挑边搬，候选把挑的那半拆成纯函数，让三道门能脱离
/// root 与真实阵列单测；statelist 顺序、逐台只搬一块、搬败则试下一个 donor 都不变。
fn try_spare_migration(tracks: &[MonitorTrack], reporter: &MonitorReporter) {
    for (to_index, donors) in spare_migration_targets(tracks) {
        let to = &tracks[to_index];
        for (from_index, numbers) in donors {
            let from = &tracks[from_index];
            if move_spare(&from.devname, &to.devname, numbers) {
                // Monitor.c:1226 alert(EVENT_MOVE_SPARE, NULL, 0, to->devname, from->devname)
                reporter.report(&MonitorEvent::with_disc(
                    "MoveSpare",
                    &to.devname,
                    Some(from.devname.clone()),
                ));
                break;
            }
        }
    }
}

/// Monitor.c:1175-1224 里纯判定的那一半：按 statelist 顺序给出每个迁入方可用的
/// (迁出方下标, devid) 候选。move_spare() 不会回填 st->active/spare（要等下一轮
/// check_array），所以先把候选算完再搬与上游逐台边挑边搬完全等价。
fn spare_migration_targets(tracks: &[MonitorTrack]) -> Vec<(usize, Vec<(usize, (i32, i32))>)> {
    let mut targets = Vec::new();
    for (to_index, to) in tracks.iter().enumerate() {
        // Monitor.c:1175 的迁入方条件：active < raid && spare == 0 && !err
        if !(to.active < to.raid && to.spare == 0 && to.err == 0) {
            continue;
        }
        // 上游对 external 容器要先 container_choose_spare() 确认容器里没现成的 spare，
        // 并把 metadata 名带进 domain_test；两者都只服务于 imsm/ddf，候选不支持。
        if to.external {
            continue;
        }
        // domlist 只有两个来源：domainlist_add_dev(to->devid[])（disk_policy 只在
        // mdadm.conf 有 POLICY path= 行时才取 devspec，domain 又只有 super-intel 的
        // get_disk_controller_domain 会填，两者都属 a86 未实现范围）与
        // domain_add(to->spare_group)。Monitor.c:1213 的 “if (!domlist) continue” 因此
        // 等价于“没写 spare-group 的阵列不参与迁移”；choose_spare 里给候选盘
        // pol_add(from->spare_group) 后的 domain_test == 1 也就等价于“两边字符串相等”。
        let Some(group) = to.spare_group.as_deref() else {
            continue;
        };
        let mut donors = Vec::new();
        for (from_index, from) in tracks.iter().enumerate() {
            if from_index == to_index || !check_spare_donor(from, group) {
                continue;
            }
            if let Some(numbers) = choose_migratable_spare(from) {
                donors.push((from_index, numbers));
            }
        }
        if !donors.is_empty() {
            targets.push((to_index, donors));
        }
    }
    targets
}

/// Monitor.c:1037-1058 check_donor()。parent/subarray 两道门只在 external 元数据下
/// 可达（link_containers_with_subarrays 只连 “external:” 开头的条目）。
fn check_spare_donor(from: &MonitorTrack, group: &str) -> bool {
    if from.err != 0 || from.external {
        return false;
    }
    if from.active < from.raid {
        return false;
    }
    // from->spare_group 作为唯一一条 domain，必须全部落在 to 的 domlist 里
    // （domain_test 返回 1），也就是两边字符串相等。
    from.spare > 0 && from.spare_group.as_deref() == Some(group)
}

/// Monitor.c:1060-1096 choose_spare()：从 from->raid 号盘位往后找第一块
/// devid > 0 && devstate == 0 的成员（纯空闲、没 faulty/writemostly/journal 标记）。
/// spare_criteria 对 internal 元数据恒为 {0,0}（get_spare_criteria 只有 super-intel
/// 实现，Monitor.c:1014），所以 min_size/sector_size 两道门在上游也短路。
fn choose_migratable_spare(from: &MonitorTrack) -> Option<(i32, i32)> {
    let mut slot = from.raid;
    while slot < MONITOR_MAX_DISKS {
        if let Some(disk) = from.disks.get(&slot) {
            if disk.state == 0 && (disk.numbers.0 != 0 || disk.numbers.1 != 0) {
                return Some(disk.numbers);
            }
        }
        slot += 1;
    }
    None
}

/// Manage.c:1811-1855 move_spare()：先开两边阵列，再把 devid 那块盘从 from 热删、
/// 往 to 热加。热删走 Manage_subdevs('r') → Manage_remove，而 Manage.c:1646 的调用
/// 把实参写成 (…, rdev, verbose, force, devname)，Manage.c:1060 的形参却是
/// (…, rdev, force, verbose, devname) —— 上游这里两个参数传反了。两个形参同为 int，
/// 交换顺序在类型层面合法，所以编译器与 -Wall 都查不出来。move_spare 传 verbose=-1/
/// force=0，落到 Manage_remove 里就成了 force=-1（真值 → 500 次重试预算）+ verbose=0
/// （>=0 → 成功也要打 “hot removed …”）。VM g81 双侧实测上游确实打这一行。
fn move_spare(from_devname: &str, to_devname: &str, numbers: (i32, i32)) -> bool {
    let device = DeviceNumber {
        major: numbers.0.max(0) as u32,
        minor: numbers.1.max(0) as u32,
    };
    // 上游先 open(to) 再 open(from)，任一失败都静默返回 0（Manage.c:1820-1826）
    let Ok(to_file) = open_block_readonly(Path::new(to_devname)) else {
        return false;
    };
    let Ok(from_file) = open_block_readonly(Path::new(from_devname)) else {
        return false;
    };
    if let Err(error) = hot_remove_disk(&from_file, device, true) {
        // Manage.c:1151-1153 的文案与 dv->devname（此处就是 "%d:%d"）都不受
        // verbose 门槛影响。
        eprintln!(
            "mdadm: hot remove failed for {}: {}: {}",
            device.major, device.minor, error
        );
        return false;
    }
    // Manage.c:1175-1177 的 verbose>=0 门，被上面的参数错位变成恒真；dv->devname
    // 就是 move_spare 自造的 "major:minor" 串（Manage.c:1833）。
    eprintln!(
        "mdadm: hot removed {}:{} from {from_devname}",
        device.major, device.minor
    );
    if add_moved_spare(&to_file, device) {
        // Manage.c:1841-1842 ping_manager()：native 阵列没有 mdmon 套接字，connect
        // 失败即返回（msg.c:448-463），两边都无输出。
        return true;
    }
    // Manage.c:1846-1849：加失败的回滚，把同一块盘（disposition 仍是 'a'）再加回 from。
    let _ = add_moved_spare(&from_file, device);
    false
}

/// move_spare 的热加一步：等价于 `--add`（verbose=-1 下成功路径完全静默）。失败时
/// 上游的 pr_err 文案取决于具体哪一步（Cannot open / not large enough /
/// cannot load array metadata），那些分支在“刚热删下来、还能回滚加回去”的 spare
/// 上不可达，候选统一静默返回 false（VM g8x 双侧实测）。
fn add_moved_spare(array_file: &File, device: DeviceNumber) -> bool {
    let Some((path, temp)) = moved_spare_path(device) else {
        return false;
    };
    let done = add_spare_at(array_file, &path);
    if temp {
        let _ = fs::remove_file(&path);
    }
    done
}

fn add_spare_at(array_file: &File, path: &Path) -> bool {
    // 上游的 Manage_subdevs 靠 sysfs_init(fd) 拿阵列名，候选用同一口径的 fd2devnm
    let Some(name) = block_dev_name(array_file) else {
        return false;
    };
    let members = kernel_members(array_file, &name);
    let Ok(base) = array_base_superblock(&members) else {
        return false;
    };
    // 上游对 disposition 'a' 不做“盘上已有别的阵列超级块”这种检查，add_to_super +
    // write_init_super 直接覆写，所以这里必须 force。
    let Some(plan) = prepare_spare(
        path,
        &members,
        &base,
        base.raid_disks,
        None,
        MemberFlags::default(),
        true,
    )
    .ok()
    .flatten() else {
        return false;
    };
    execute_spare(array_file, &plan).is_ok()
}

/// util.c:1090-1107 dev_open() 在名字形如 %d:%d 时的行为：mknod 一个
/// `.tmp.md.PID:M:m` 临时节点再用它打开。/dev 里的成员节点被 udev 收走时（命名阵列
/// 常见）上游仍能迁移，候选也要能开这块盘，所以同样自己建临时节点。
fn moved_spare_path(device: DeviceNumber) -> Option<(PathBuf, bool)> {
    if let Some(name) = block_dev_path(device.major as i32, device.minor as i32) {
        let path = PathBuf::from(name);
        if path.exists() {
            return Some((path, false));
        }
    }
    let pid = std::process::id();
    for directory in ["/dev", "/tmp"] {
        let path = PathBuf::from(format!(
            "{directory}/.tmp.md.{pid}:{}:{}",
            device.major, device.minor
        ));
        let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().into_owned()) else {
            continue;
        };
        if unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFBLK | 0o600, device.as_dev_t()) } == 0 {
            return Some((path, true));
        }
    }
    None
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
        // Monitor.c:718-729 alert() 的固定次序：pr_err 消息 → alert_cmd → 邮件 → syslog。
        // 后三者都可能往继承的 stderr 写（sendmail 缺失时 shell 自己报 not found），
        // 所以 --program 与 --mail 同时给出时这个顺序是可见的。
        eprintln!("mdadm: {}", event.message());
        if let Some(program) = &self.program {
            run_monitor_program(program, event);
        }
        // 上游 is_email_event() 只对这五类事件投递邮件。
        if self.mailaddr.is_some() && is_email_event(&event.name) {
            self.send_event_email(event);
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

/// 上游在多数入口直接拿命令行原样拼写去 open 与打印（Query.c:49、Detail.c:86、
/// Manage.c 的 open_mddev、mdadm.c:1973 的 SetAction、Kill.c:44…）；create/build 也是把
/// 原拼写交给 create_mddev()（mdopen.c:195-220），由它自己决定 “/dev/md/” 前缀、节点名
/// 与 chosen，所以那两条也不能再用 device_path() 预先补 /dev。只有 assemble 走
/// map_devname_to_devnm()。保留原拼写否则 `--query md9` 会报成 “cannot open /dev/md9”。
fn raw_array_path(command: &MdCommand) -> Result<PathBuf> {
    command
        .array()
        .map(PathBuf::from)
        .ok_or_else(|| RaidError::Usage("操作需要指定阵列设备".into()))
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
    // 编号阵列的 basename 就是 devnm；很多调用点（节点还没建出来时的“是不是 md
    // 阵列”判定）要求不碰文件系统，所以先按名字认。md 设备名必须至少带一位
    // 数字（内核不会有裸 "md"）。
    if let Some(name) = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            name.len() > 2
                && name.starts_with("md")
                && name[2..]
                    .chars()
                    .all(|character| character.is_ascii_digit())
        })
    {
        return Ok(name.to_string());
    }
    // 其余拼写（/dev/md/<name>、/dev/md_d1、/dev/md0p1）按上游 stat2devnm() 反查：
    // lib.c:177-183 先要求是块设备，再由 devid2devnm()（lib.c:138-175）读
    // /sys/dev/block 的 symlink 取真正的 devnm，所以 /dev/md/home 能解到 md127。
    // 解出来不是 md 名字（loop0/sda 之类）仍旧算不是 md 阵列。
    if let Some(name) = fs::metadata(path).ok().and_then(|metadata| {
        if !metadata.file_type().is_block_device() {
            return None;
        }
        DeviceNumber::from_rdev(metadata.rdev())
            .ok()
            .and_then(|number| devid2devnm(number.major, number.minor))
    }) {
        if name.len() > 2 && name.starts_with("md") {
            return Ok(name);
        }
    }
    Err(RaidError::Validation(format!(
        "无效的 md 阵列路径: {}",
        path.display()
    )))
}

fn md_array_is_active(name: &str) -> bool {
    read_sysfs(name, "array_state")
        .as_deref()
        .is_some_and(|state| !matches!(state, "clear" | "inactive"))
}

/// super1.c:1656-1667 init_super1()：只有 homehost 非空、name 里没 ':' 且
/// strlen(host)+1+strlen(name) < 32 时才加 “<host>:” 前缀；否则原样写入并按
/// set_name 的 32 字节截掉最后一位。
fn super1_label(name: &str, home: Option<&str>) -> String {
    let prefix = home
        .filter(|_| !name.contains(':'))
        .filter(|host| host.len() + 1 + name.len() < 32);
    match prefix {
        Some(host) => format!("{host}:{name}"),
        None => name.chars().take(31).collect(),
    }
}

fn default_array_label(chosen: &str) -> String {
    // Create.c:1104-1126：没给 --name 时取 chosen_name 的 basename 并按 /dev/ 层级剥掉
    // “md”/“md_”，是否加 homehost 前缀由 init_super1() 那一段决定。
    super1_label(array_name_from_chosen(chosen), home_host().name.as_deref())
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

// 对齐上游 util.c:351 parse_size()：纯数字和显式 `K` 都是 KiB，折算成扇区要乘 2；只有
// 显式 `s` 才是 512 字节扇区，小写 k/m/g/t 与 kb/sec 都是非法值。VM parity 实测
// `--chunk 64` 上游得到 64K，若把无后缀当成扇区就会减半成 32K，并连带 `Need to backup …`
// 行一起偏小。语法由 cli.rs 的 parse_size_sectors 统一实现，非法取值按调用点各自的
// invalid 文案报出（mdadm.c:379-481、1121-1133）。
fn parse_size_sectors(value: &str, label: &str) -> Result<u64> {
    crate::cli::parse_size_sectors(value).ok_or_else(|| invalid_size_error(label, value))
}

// 上游 Create.c:687-695：没有显式 `--size` 时，RAID1 算完尺寸还要再把容量向下取到
// 64 KiB（128 个 512 字节扇区）的整数倍，注释说明是为了以后 reshape 成 RAID5 时
// 需要 chunk；显式给了 `--size` 不走这条取整，其它级别也不走。
fn default_component_sectors(level: i32, available_sectors: u64, chunk_size_sectors: u32) -> u64 {
    if level == 1 {
        // Create.c:925-929：raid1 缺省容量向下取到 64KiB（=128 扇区）。
        available_sectors & !127
    } else if chunk_size_sectors >= 2 {
        // Create.c:808-811：freesize（KiB）在 chunk 已知时先向下取到 chunk 的整数倍，
        // 再当作 minsize 参与缺省容量计算（上游对 raid0/linear 同样适用）。
        let chunk_kib = u64::from(chunk_size_sectors / 2);
        if chunk_kib == 0 {
            available_sectors
        } else {
            ((available_sectors / 2) & !(chunk_kib - 1)) * 2
        }
    } else {
        available_sectors
    }
}

/// Create.c:983-1009：两处 “把在役盘当成缺盘” 的特例只改写 insert_point（raid4/5 无缺盘
/// 时走 reconstruct，raid6 只缺一块时把好盘转备盘去重建）。`allowed` 对应上游的
/// `external == 0 && assume_clean == 0 && force == 0`，上游不靠它时 insert_point 保持哨兵。
fn create_insert_point(
    level: i32,
    raid_disks: usize,
    allowed: bool,
    first_missing: usize,
    second_missing: usize,
    sentinel: usize,
) -> usize {
    if !allowed {
        return sentinel;
    }
    if matches!(level, 4 | 5) && first_missing >= raid_disks {
        return raid_disks - 1;
    }
    if level == 6 && first_missing < raid_disks && second_missing >= raid_disks {
        return raid_disks.saturating_sub(if raid_disks.saturating_sub(1) == first_missing {
            2
        } else {
            1
        });
    }
    sentinel
}

/// Create.c:1057-1066：新阵列写超级块时到底算不算 clean。只有这四类情形算，其它情
/// 况 init_super1（super1.c:1690-1694）写 resync_offset=0，内核 RUN_ARRAY 后必须自己跑
/// 完一遍 recovery。raid1/raid10 不给 --assume-clean 正好落在最后一条。
fn start_clean_after_create(
    level: i32,
    raid_disks: usize,
    assume_clean: bool,
    insert_point: usize,
    first_missing: usize,
    second_missing: usize,
) -> bool {
    assume_clean
        || level <= 0
        || (matches!(level, 4 | 5) && (insert_point < raid_disks || first_missing < raid_disks))
        || (level == 6 && (insert_point < raid_disks || second_missing < raid_disks))
}

fn parse_chunk(value: Option<&str>, level: i32) -> Result<u32> {
    let sectors = match value {
        Some(value) => parse_size_sectors(value, "chunk/rounding value")?,
        None if matches!(level, 0 | 4 | 5 | 6 | 10) => 1024,
        None => return Ok(0),
    };
    // 上游 mdadm.c:371-387 只拦下 INVALID_SECTORS、<8 扇区与奇数扇区，2 的幂交给内核在
    // RUN_ARRAY 阶段拒绝（Create.c:1300/Build.c:187 还要补一行 chunk 提示）；这里只保留
    // array.chunk_size 是 int 的溢出保护（Build.c:105 的 s->chunk*1024）。
    if sectors > i32::MAX as u64 / 512 {
        return Err(RaidError::Validation(
            "chunk 超出 array.chunk_size 可表示的范围".into(),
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

/// Grow.c:2237-2302：`--grow --layout` 的取值不在 mdadm.c:513-522 的解析阶段查（那里
/// 只把字符串存进 layout_str），要到 Grow_reshape 里才按 new_level（没改级别就用当前
/// 级别）查 maps.c 的表；normalise/normalize 与 preserve 是只对 RAID6 有意义的两个特殊
/// 值。两条失败文案都是 pr_err + rv=1，所以是 exit 1 而不是 2（VM g39 实测
/// `--grow /dev/md9 --layout=far` 退 1、`--grow --layout=ls --layout=rs` 退 2）。
fn parse_grow_layout(
    value: &str,
    array_level: i32,
    array_layout: u32,
    target_level: i32,
    level_change: bool,
) -> Result<u32> {
    let reject = |reason: String| RaidError::Command {
        code: 1,
        stderr: format!("mdadm: {reason}\n"),
    };
    let not_understood = || reject(format!("layout {value} not understood for this level"));
    if matches!(value, "normalise" | "normalize") {
        if array_level == 6 && !level_change {
            // map_num_s(r6layout, layout) 去掉尾部 “-6” 再查回来；标准布局原样保留。
            return match array_layout {
                0..=5 | 16..=20 => Ok(if array_layout >= 16 {
                    array_layout - 16
                } else {
                    array_layout
                }),
                _ => Err(not_understood()),
            };
        }
        return Err(reject(format!(
            "{value} is only meaningful when reshaping a RAID6 array."
        )));
    }
    if value == "preserve" {
        if array_level == 6 && !level_change {
            return Ok(array_layout);
        }
        if array_level == 5 && target_level == 6 {
            return map_raid5_layout_to_raid6(array_layout).map_err(|_| not_understood());
        }
        // 上游这句就是把 “is” 写成了 “in”（Grow.c:2273），原样保留。
        return Err(reject(format!(
            "{value} in only meaningful when reshaping to RAID6"
        )));
    }
    let level = if level_change {
        target_level
    } else {
        array_level
    };
    if !matches!(level, 5 | 6 | 10 | crate::cli::LEVEL_FAULTY) {
        return Err(reject("layout not meaningful with this level".to_string()));
    }
    if !crate::cli::layout_table_has(level, value) {
        return Err(not_understood());
    }
    parse_layout(level, Some(value))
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

/// Create.c:876-880 的逐字文本：pr_err 走 stderr，第一行由 pr_err 带 `mdadm: ` 前缀，
/// 后四行是裸字符串、各缩进四个空格（不是 cont_err 的七个空格）。
const FRONT_METADATA_NOTE: &str = "mdadm: Note: this array has metadata at the start and\n    may not be suitable as a boot device.  If you plan to\n    store '/boot' on this device please ensure that\n    your boot-loader understands md/v1.x metadata, or use\n    --metadata=0.90\n";

/// 上游 util.c check_raid()：成员盘上读得到 md 超级块时按 pr_err + cont_err 打两行，
/// 第二行固定七个空格前缀；libc ctime() 自带换行，所以这里补在行尾。
fn raid_member_warning(path: &Path, superblock: &Superblock) -> String {
    format!(
        "mdadm: {} appears to be part of a raid array:\n       {}\n",
        path.display(),
        raid_member_note(superblock),
    )
}

/// check_raid() 第二行的正文，拒绍覆盖时也用同一组信息提示用户。
fn raid_member_note(superblock: &Superblock) -> String {
    format!(
        "level={} devices={} ctime={}",
        superblock.level_name(),
        superblock.raid_disks,
        format_time(superblock.ctime),
    )
}

/// util.c:608 check_ext2()：在偏差 1024 读 1024 字节 ext 超级块，s_magic（le16@56）
/// 是 0xEF53 就认定有文件系统。容量按上游的 `s_blocks_count(le32@4) <<
/// s_log_block_size(le32@24)` 折成 KiB，mtime 取 le32@44 交给 ctime()；ctime 自带
/// 换行，所以第二行结尾不再补 \n。lseek 失败或读不满 1024 字节都当作“没有文件系统”。
fn ext2_warning(file: &File, path: &Path) -> Option<String> {
    let mut sb = [0u8; 1024];
    if file.read_at(&mut sb, 1024).ok()? != 1024 {
        return None;
    }
    if sb[56] != 0x53 || sb[57] != 0xef {
        return None;
    }
    let le32 = |offset: usize| {
        u64::from(u32::from_le_bytes(
            sb[offset..offset + 4].try_into().unwrap(),
        ))
    };
    // 上游是 `size <<= bsize`，log_block_size 正常只取 0..2；非法值不会越界 panic，按 0 处理。
    let size = le32(4).checked_shl(le32(24) as u32).unwrap_or(0);
    Some(format!(
        "mdadm: {} appears to contain an ext2fs file system\n       size={size}K  mtime={}\n",
        path.display(),
        format_time(le32(44)),
    ))
}

/// util.c:640 check_reiser()：超级块在 64KiB，magic 是其内偏差 52 的 “ReIsErFs”（8
/// 字节）或 “ReIsEr2Fs”（9 字节），容量取头 4 字节 le32 乘 4 后按 KiB 打印。
fn reiserfs_warning(file: &File, path: &Path) -> Option<String> {
    let mut sb = [0u8; 1024];
    if file.read_at(&mut sb, 64 * 1024).ok()? != 1024 {
        return None;
    }
    let magic = &sb[52..];
    if !magic.starts_with(b"ReIsErFs") && !magic.starts_with(b"ReIsEr2Fs") {
        return None;
    }
    let size = u64::from(u32::from_le_bytes(sb[0..4].try_into().unwrap())) * 4;
    Some(format!(
        "mdadm: {} appears to contain a reiserfs file system\n       size = {size}K\n",
        path.display()
    ))
}

/// util.c:665 check_raid() 的 else 支：guess_super 命中 superlist 尾部两项
/// （util.c:1194 `&mbr, &gpt`，add_to_super == NULL）时只打这一行。super-mbr.c:69
/// 的 load_super_mbr 只要求偏移 510 的签名是 0xAA55；而 mbr 在 superlist 里比 gpt
/// 靠前、两者的 ctime 都是 0，所以 guess_super_type（util.c:1320）取最大 ctime 时
/// 总是 mbr 胜出，gpt 那条更严的判定（还要 “EFI PART”）对输出没有影响。
fn partition_table_warning(file: &File, path: &Path) -> Option<String> {
    let mut boot = [0u8; 512];
    if file.read_at(&mut boot, 0).ok()? != 512 {
        return None;
    }
    if u16::from_le_bytes(boot[510..512].try_into().unwrap()) != MBR_SIGNATURE {
        return None;
    }
    Some(format!(
        "mdadm: partition table exists on {}\n",
        path.display()
    ))
}

/// part.h 的 MBR_SIGNATURE_MAGIC / GPT_SIGNATURE_MAGIC 与 super-mbr.c、super-gpt.c 里
/// 用的字段偏移：MBR 分区表从 446 起四个 16 字节项，类型字节在每项的偏移 4；
/// GPT 头部的 magic 在 0、part_cnt 在 80、part_size 在 84。
const MBR_SIGNATURE: u16 = 0xAA55;
const MBR_PARTITION_RECORDS: usize = 4;
const MBR_GPT_PARTITION_TYPE: u8 = 0xEE;
const GPT_SIGNATURE: u64 = 0x5452_4150_2049_4645;

/// util.c:1424 get_gpt_last_partition_end()：跳过保护性 MBR，从第二个扇区读 GPT 头；
/// magic 不对或规模超限是 retval=-1，读不满是 retval=0，两种都不会告警。条目从
/// `sector_size*2` 起逐项读 `entry_size` 字节，但上游始终把它们读到同一个 `buf`
/// 里再按结构体字段偏移取 ending_lba（buf+40）。
fn gpt_last_partition_end(file: &File) -> Option<u64> {
    let sector_size = device_sector_size(file)?;
    let mut header = [0u8; 512];
    if file.read_at(&mut header, sector_size).ok()? != 512 {
        return None;
    }
    let le32 = |offset: usize| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
    if u64::from_le_bytes(header[0..8].try_into().unwrap()) != GPT_SIGNATURE {
        return None;
    }
    let all_partitions = u64::from(le32(80));
    let entry_size = u64::from(le32(84));
    if all_partitions > 1024 || entry_size > 512 {
        return None;
    }
    let mut end = 0u64;
    let mut entry = [0u8; 512];
    for index in 0..all_partitions {
        let offset = sector_size * 2 + index * entry_size;
        if file
            .read_at(&mut entry[..entry_size as usize], offset)
            .ok()? as u64
            != entry_size
        {
            return None;
        }
        if entry[..16] != [0u8; 16] {
            let last = u64::from_le_bytes(entry[40..48].try_into().unwrap());
            end = end.max(last);
        }
    }
    // get_gpt_last_partition_end() 自己不做扇区大小换算，全部交给调用方。
    Some(end)
}

/// util.c:1499 get_last_partition_end()：只在返回值 >0 时有意义，所以用 Option 表
/// 达“读到了 MBR 签名且（必要时）GPT 头合法”。MBR 里的 0xEE 项会把计算权交给
/// get_gpt_last_partition_end()；两条出口最后都要按 BLKSSZGET 把结束位置折成
/// 512 字节块数（ioctl 失败就跳过换算）。
fn last_partition_end(file: &File) -> Option<u64> {
    let mut boot = [0u8; 512];
    if file.read_at(&mut boot, 0).ok()? != 512 {
        return None;
    }
    if u16::from_le_bytes(boot[510..512].try_into().unwrap()) != MBR_SIGNATURE {
        return None;
    }
    let mut end = 0u64;
    for index in 0..MBR_PARTITION_RECORDS {
        let record = 446 + index * 16;
        if boot[record + 4] == MBR_GPT_PARTITION_TYPE {
            end = gpt_last_partition_end(file)?;
            break;
        }
        let le32 = |offset: usize| {
            u64::from(u32::from_le_bytes(
                boot[offset..offset + 4].try_into().unwrap(),
            ))
        };
        end = end.max(le32(record + 8) + le32(record + 12));
    }
    Some(end * device_sector_size(file).map_or(1, |size| size / 512))
}

/// util.c:1551 check_partitions()：`freesize`/`size` 都是 512 字节扇区，Create.c:862/
/// 866/869 传的是 `freesize*2` 与 `s->size*2`（K 换算成扇区）。三种文案里第一条是
/// pr_err 里直接带的换行加七个空格续行，不是 cont_err。
fn partition_warning(
    file: &File,
    path: &Path,
    freesize_sectors: u64,
    size_sectors: u64,
) -> Option<String> {
    let end = last_partition_end(file)?;
    if freesize_sectors == 0 {
        return Some(format!(
            "mdadm: partition table exists on {} but will be lost or\n       meaningless after creating array\n",
            path.display()
        ));
    }
    if end > freesize_sectors {
        return Some(format!(
            "mdadm: metadata will over-write last partition on {}.\n",
            path.display()
        ));
    }
    if size_sectors != 0 && end > size_sectors {
        return Some(format!(
            "mdadm: array size is too small to cover all partitions on {}.\n",
            path.display()
        ));
    }
    None
}

/// Create.c:849-881 `skip_size_check:` 之后的整段：上游另开一个 O_RDONLY fd 依次跑
/// check_ext2、check_reiser、check_raid 和 check_partitions，最后可能补上 v1.x
/// 前置超级块的 Note。四条 check 与 Note 都只置 warn，真正的处置在 Create.c:967；
/// 本函数拿不到那个 fd 时不告警（该盘已在上一轮以 O_RDWR 打开过，这里再打不开只
/// 能是 ENFILE 一类系统错误，上游的 “Cannot open %s” 会把该盘记 fail）。
fn member_advisories(
    path: &Path,
    level: i32,
    raid_disks: u32,
    persistent: bool,
    front_metadata: bool,
    freesize_kib: u64,
    requested_kib: u64,
) -> (Vec<String>, bool) {
    let Ok(file) = File::open(path) else {
        return (Vec::new(), false);
    };
    let mut messages = Vec::new();
    let mut warn = false;
    for warning in [ext2_warning(&file, path), reiserfs_warning(&file, path)] {
        if let Some(warning) = warning {
            messages.push(warning);
            warn = true;
        }
    }
    // check_raid()：guess_super 先拿 md 超级块，没有才看 mbr/gpt。外部元数据在本实现
    // 的 cli 层就被挡住（util.c 的 super_imsm/super_ddf 没有对应 handler），所以
    // 只在 persistent 时读超级块。
    if persistent {
        match Superblock::read_from_file(&file, path).ok() {
            Some(superblock) => {
                messages.push(raid_member_warning(path, &superblock));
                warn = true;
            }
            None => {
                if let Some(warning) = partition_table_warning(&file, path) {
                    messages.push(warning);
                    warn = true;
                }
            }
        }
    }
    // Create.c:860-869 的三支：1.1/1.2 是前置元数据，分区“看不见”；raid1/容器/
    // 单盘 raid0 的分区还有意义，要拿本盘空闲容量和给定 size 比。LEVEL_CONTAINER
    // （-100）只有 external 元数据用得到，本实现在 cli 层就拒了，那一支走不到。
    let partition = if front_metadata {
        partition_warning(&file, path, 0, 0)
    } else if level == 1 || (level == 0 && raid_disks == 1) {
        partition_warning(&file, path, freesize_kib * 2, requested_kib * 2)
    } else {
        partition_warning(&file, path, 0, 0)
    };
    if let Some(warning) = partition {
        messages.push(warning);
        warn = true;
    }
    (messages, warn)
}

/// super0.c:1291-1297 的 4TB/2TB 上限取决于内核版本：3.1 之前 bitmap 的超级块字段
/// 把可用容量压到 2TB。拿不到版本时按新内核处理（与上游 get_linux_version 失败返
/// 回 0 的保守方向相反，但现代内核上两者等价）。
fn legacy_tbmax() -> u64 {
    let Ok(text) = fs::read_to_string("/proc/sys/kernel/osrelease") else {
        return 4;
    };
    let mut parts = text.trim().split('.');
    let major: u64 = parts
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let minor: u64 = parts
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    // util.c get_linux_version() = major*1000000 + minor*1000 + patch，3.1 的边界是 3001000。
    if major * 1_000_000 + minor * 1_000 < 3_001_000 {
        2
    } else {
        4
    }
}

/// super0.c:1282 validate_geometry0 在 subdev==NULL 时的前置门（Create.c:662）：
/// 每条都是 `if (verbose) pr_err(...)` 后 return 0，调用方直接 exit(1)，早于
/// create_mddev，所以阵列不会被建出来。`size_sectors` 是上游传进来的 `s->size*2`。
/// 返回 `Some` 就代表门没过，里面的字符串在 --quiet 下是空的（上游只沉默掉文案，
/// 退出码不变）。
fn legacy_geometry_error(
    level: i32,
    layout: u32,
    raid_disks: u32,
    size_sectors: u64,
    verbose: bool,
) -> Option<String> {
    let tbmax = legacy_tbmax();
    let text = if raid_disks as usize > SUPER0_DISKS {
        format!("mdadm: 0.90 metadata supports at most {SUPER0_DISKS} devices per array\n")
    } else if size_sectors >= tbmax * 2 * 1024 * 1024 * 1024 {
        format!("mdadm: 0.90 metadata supports at most {tbmax} terabytes per device\n")
    } else if level == 0 && layout != LAYOUT_UNSET {
        // Create.c:610 的 default_layout 对 raid0 返 RAID0_ORIG_LAYOUT（不是 UnSet），
        // 所以 0.90 + raid0 连 --layout 不给也必输（g45 实测）。
        "mdadm: 0.90 metadata does not support layouts for RAID0\n".to_string()
    } else {
        return None;
    };
    Some(if verbose { text } else { String::new() })
}

/// md_p.h 的 UnSet 哨兵：-l/-c/-z 缺省时上游先灌这个值，再由 default_layout/
/// validate_geometry 换成真值。
pub(crate) const LAYOUT_UNSET: u32 = 0xfffe;

/// Create.c:790-806 逐盘调 validate_geometry1/validate_geometry0 得到的空闲容量（KiB），
/// 连同上游在该函数内部自己打印的那一行。`None` 表示这台盘过不了几何检查：
/// - 0.90（super0.c:1341）只在尾部不足 64KiB 保留区时返回 0，且什么都不打印；
/// - 1.x（super1.c:2935 `dev_too_small_err`）连元数据加 bblog/位图预留都放不下时，用裸
///   `fprintf` 打 “device … is too small (…K) for required metadata!”，没有 `mdadm: ` 前缀，
///   并把 freesize 置 0 返回。调用方紧接着补 “%s is not suitable for this array.”。
fn member_free_kib(
    path: &Path,
    sectors: u64,
    minor: u32,
    data_offset: u64,
) -> (Option<u64>, String) {
    let too_small = |devsize: u64| {
        format!(
            "device {} is too small ({}K) for required metadata!\n",
            path.display(),
            devsize >> 1
        )
    };
    let free = match minor {
        // super0.c:1341：尾部连 64KiB 保留区都放不下就直接 return 0，且什么都不打印，
        // 由 Create.c:803 补一句 “is not suitable for this array.”。
        90 => match Super0::super_offset_sectors(sectors) {
            Some(value) => value,
            None => return (None, String::new()),
        },
        0 => {
            // super1.c:2916-2921：1.0 先向下取到 4KiB，再扣超级块 8 扇区、bblog 8 扇区
            // 和 choose_bm_space 为内部位图预留的空间。bmspace 用的是未取整的扇区数
            // （super1.c:2884，在 switch 之前算）。
            let devsize = sectors & !(4 * 2 - 1);
            let overhead = 8 * 2 + 8 + choose_bm_space(sectors);
            if devsize < overhead {
                return (None, too_small(devsize));
            }
            devsize - overhead
        }
        _ => {
            if sectors < data_offset {
                return (None, too_small(sectors));
            }
            sectors - data_offset
        }
    };
    (Some(free / 2), String::new())
}

/// 上游 Create.c:950：把每个成员盘扣除 data_offset 后的空闲空间换算成 KB（有 chunk 时按
/// chunk 对齐），取第一个达到最大值的设备；level > 0 且该最大值比阵列尺寸大 1% 以上才提示。
fn largest_drive_warning(
    members: &[(PathBuf, u64)],
    data_offset: u64,
    chunk_sectors: u32,
    level: i32,
    size_sectors: u64,
    minor: u32,
) -> Option<String> {
    if level <= 0 {
        return None;
    }
    let chunk_kb = u64::from(chunk_sectors) / 2;
    let mut largest: Option<(&PathBuf, u64)> = None;
    for (path, sectors) in members {
        // Create.c:790-806 的 freesize 来自 validate_geometry：0.90 是 MD_NEW_SIZE_SECTORS
        // 的尾部 64KiB 保留，1.x 才是 data_offset/尾部 8KiB。
        let mut free = if minor == 90 {
            Super0::super_offset_sectors(*sectors).unwrap_or_default()
        } else {
            sectors.saturating_sub(data_offset)
        } / 2;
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

/// util.c:726 ask()：Create.c:969 用它问 “Continue creating array? ”。提示是直接
/// fprintf 到 stderr（不带 “mdadm: ” 前缀），读 stdin：y/Y 继续，n/N 或 EOF 放弃，最多
/// 5 次无效输入后 pr_err("assuming 'no'") 再放弃。
/// 候选把用过的提示串交回调用方拼进 stderr：本实现的输出是执行完统一 flush 的，在
/// 这里 eprint 会抢在 check_raid 告警之前，把上游 “告警 → 提示 → 结论” 的次序打乱。
fn confirm_create_warning() -> (String, bool) {
    let mut text = String::new();
    let mut suffix = "";
    for _ in 0..5 {
        text.push_str("Continue creating array? ");
        text.push_str(suffix);
        let mut line = String::new();
        // 上游 fgets 一个字节都读不到（EOF 或读失败）就当 “no”，不重试。
        if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
            return (text, false);
        }
        match line.chars().next() {
            Some('y') | Some('Y') => return (text, true),
            Some('n') | Some('N') => return (text, false),
            _ => suffix = "(y/n) ",
        }
    }
    text.push_str("mdadm: assuming 'no'\n");
    (text, false)
}

/// mdadm.h DEFAULT_BITMAP_DELAY：create/build 没给 --delay 时位图回写间隔的默认秒数。
const DEFAULT_BITMAP_DELAY: u32 = 5;

/// super1.c:2682 write_bitmap1() 的 nodes=0 情形：从 locate_bitmap1 给定的位置整片写出
/// 位图区（开头 256 字节是 bitmap_super，其余 0xFF）。写完同样要 sync，否则内核
/// 随后的 load_super 可能读到旧数据。
fn write_bitmap_area(file: &File, position: Option<u64>, bytes: &[u8]) -> Result<()> {
    let Some(position) = position else {
        return Ok(());
    };
    let mut writer = file;
    writer
        .seek(SeekFrom::Start(position))
        .map_err(RaidError::Io)?;
    writer.write_all(bytes).map_err(RaidError::Io)?;
    writer.sync_all().map_err(RaidError::Io)?;
    Ok(())
}

/// mdopen.c:396-410：createinfo 的 uid/gid/mode 只在 `!udev_is_available()` 那一支才由
/// mdadm 自己落到新建的节点上（udev 在位时这些是 udev 规则的事），所以 udev 可用时返回
/// None，不去改权限。
fn node_permissions() -> Option<(i32, i32, u32)> {
    (!udev_is_available()).then(|| {
        let create = conf_createinfo();
        (create.uid, create.gid, create.mode as u32)
    })
}

fn create(command: &MdCommand) -> Result<CommandOutput> {
    // 上游把 create/build 的命令行设备名原样交给 create_mddev()（Create.c:1018），不做
    // /dev 归一：“home” 走 mdopen.c:219 的相对名分支，“/dev/md/home” 走 :196，
    // “/dev/md127” 走 :198，三种拼写都能建起阵列。
    let requested = raw_array_path(command)?;
    let dev = requested.display().to_string();
    // 目标 md 节点已活动时先拒绝；存在时以 sysfs 目录为锁对象，防并发 create/grow。
    // 命名阵列的 devnm 要等 mddev_naming() 算得出来，那一支交给 open_dev_excl() 的 O_EXCL。
    if let Ok(name) = md_name(&requested) {
        if md_sysfs(&name).exists() {
            let _lock = ArrayLock::acquire(&requested, "create")?;
        }
    }
    let persistent = command.mode == Some(Mode::Create);
    let assume_clean = command.is_flag("--assume-clean");
    // Create.c:741-745：`st` 初值是来自 -e 的 supertype，没给 -e 时先用 CREATE 行的
    // metadata=（ci->supertype），两个都没有才进下面的几何默认循环。
    let create_metadata = conf_createinfo().metadata;
    let metadata = command
        .option("--metadata")
        .or(create_metadata.as_deref())
        .unwrap_or("1.2");
    // super1.c:2392 match_metadata_desc 认的写法里 0/1/2 是 1.x 的三个落盘位置，“1”
    // 是不定小版本（validate_geometry1/avail_size1 都按 `minor_version = 2` 兜底）。
    // super0.c:1103 match_metadata_desc0 认 “0”/“0.90”/空串（含剥掉成对前导 0 的写法），
    // 落到盘尾 64KiB 保留区的 4KiB 布局；“0.91”（reshape 中）和“0.swap”（字节序互换）
    // 是为 dup_super 服务的内部分支，建阵不走它们，继续报不支持。
    let mut minor = 2u32;
    if persistent {
        minor = match crate::cli::metadata_layout(metadata) {
            Some(0) => 0,
            Some(1) => 1,
            // “1” 在 super1.c 里算合法写法但不带小版本，后面按 1.2 兜底。
            Some(2) | Some(-1) => 2,
            Some(90) => 90,
            _ => {
                return Err(RaidError::Unsupported(format!(
                    "原生后端目前不支持 --metadata={metadata} 的持久超级块"
                )))
            }
        };
    }
    let legacy = minor == 90;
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
    // mdadm.c:466-481：--data-offset 走 parse_size，只有 CREATE 认得 “variable” 这个
    // 哨兵（VARIABLE_OFFSET，每个成员各自算偏移），本实现的缺省路径已经是逐盘取默认
    // 偏移，所以 variable 与不给等价。
    let requested_data_offset = command
        .option("--data-offset")
        .filter(|value| *value != "variable")
        .map(|value| parse_size_sectors(value, "data-offset"))
        .transpose()?;
    // 上游对 data-offset 只有两道门：mdadm.c:469-482 的 parse_size 语法（加重复赋值），
    // 以及 super1.c:2926-2929 的“盘比 data_offset 还小”→ dev_too_small_err；没有任何
    // 最小扇区数约束（0.90 的拒绝在 init_super 里，见下面的 legacy 分支）。
    // Create.c:504-507/711-714：first/second_missing 按全部子设备下标算缺盘位置，没有缺盘
    // 时停在 subdevs*2 哨兵；insert_point 只在下两处“把在役盘当备盘”的特例里被改写。
    let missing_sentinel = total_slots * 2;
    let missing_slots: Vec<usize> = device_names
        .iter()
        .enumerate()
        .filter(|(_, value)| value.eq_ignore_ascii_case("missing"))
        .map(|(index, _)| index)
        .collect();
    let first_missing = missing_slots.first().copied().unwrap_or(missing_sentinel);
    let second_missing = missing_slots
        .iter()
        .find(|index| **index > first_missing)
        .copied()
        .unwrap_or(missing_sentinel);
    let insert_point = create_insert_point(
        level,
        raid_disks as usize,
        persistent && !assume_clean && !command.is_flag("--force"),
        first_missing,
        second_missing,
        missing_sentinel,
    );
    let start_clean = start_clean_after_create(
        level,
        raid_disks as usize,
        assume_clean,
        insert_point,
        first_missing,
        second_missing,
    );
    let mut opened = BTreeMap::new();
    // Build.c:131-135 的成员盘 open 排在 create_mddev（Build.c:77）之后，失败文案要等
    // mddev_open() 播完 “Fail to create mdNNN …fallback to creation via node” 再报。
    let mut build_open_error: Option<String> = None;
    // 显式 --metadata 下 validate_geometry 探测失败的盘（槽位 → 原拼写 + strerror），
    // 到下面的逐盘几何核算里按盘序播报。
    let mut probe_failed: BTreeMap<usize, (String, String)> = BTreeMap::new();
    let mut members = Vec::with_capacity(total_slots);
    let mut warnings = Vec::new();
    // Create.c:790-792 只有走完整几何默认循环才置 did_default（-e 与 CREATE metadata=
    // 两个入口都在循环外拿到 st），后面的 “Defaulting to version …” 和 v1.x 前置
    // 超级块的引导告警都由它触发。
    let metadata_defaulted = command.option("--metadata").is_none() && create_metadata.is_none();
    let mut front_metadata_note = false;
    // Create.c:503 的 warn：成员盘残留超级块、文件系统、分区表、大小相差超 1% 都只置这一位。
    let mut create_warn = false;
    for (slot, value) in device_names.iter().enumerate() {
        // Create.c:979-1009 的两处特例都走同一套盘表规则：落在 insert_point 上的真实盘
        // 被 pass1 跳过，到 dnum == 原设备数时才用回 disks[total_slots]（见 add_disks）。
        let recovery_spare = insert_point != missing_sentinel
            && slot == insert_point
            && !value.eq_ignore_ascii_case("missing");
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
        if persistent {
            // Create.c:727-736：成员盘先按 O_RDONLY 开一次，打不开是 “cannot open %s: %s”
            // 并 exit(2)；开得成但不是块设备时由 fstat_is_blkdev()（util.c:697）打
            // “%s is not a block device.” 同样 exit(2)。
            if let Some(error) = create_member_error(&path) {
                return Err(error);
            }
        } else if let Some(error) = build_member_stat_error(&path) {
            // Build.c:63-65 预检用的是 stat_is_blkdev()（util.c:709）：文案是
            // “stat failed for %s: %s” / “%s is not a block device.”，Build() 直接
            // return 1——既不会 exit(2)，也还没走到 create_mddev。
            return Err(error);
        }
        let numbers = DeviceNumber::from_path(&path)?;
        // 第二次 open 是 validate_geometry 自己做的（super1.c:2865 / super0.c:1327 的
        // `open(subdev, O_RDONLY|O_EXCL)`，Build.c:130 同形）。成员盘被在役阵列独占时
        // 这一步才报 EBUSY，说法分三种：
        //   st != NULL（给了 -e/--metadata 或 CREATE metadata=）→ super1.c/super0.c 先
        //     pr_err（门是 `c->verbose >= 0`），Create.c:803 再补 “is not suitable for
        //     this array.”，fail=1 后 continue，这台盘不参与容量核算；
        //   st == NULL → 整条 superlist 都试过（默认 verbosity 下静默），落到
        //     Create.c:778-784 的兜底 open，还是开不了就 “cannot open %s: %s” exit(2)；
        //   --build → Build.c:131-135 的 “Cannot open %s: %s”（大写 C）+ goto abort。
        let (sectors, geometry_error) = match exclusive_read_open(&path) {
            Ok(file) => (block_size_sectors(&file)?, None),
            Err(error) => {
                let text = os_error_text(&error);
                // 探测不成的盘容量拿非独占 open 兜一份，免得后面的 size 门换成别的文案。
                let fallback = open_block_readonly(&path)
                    .ok()
                    .and_then(|file| block_size_sectors(&file).ok())
                    .unwrap_or_default();
                if !persistent {
                    build_open_error
                        .get_or_insert_with(|| format!("mdadm: Cannot open {value}: {text}\n"));
                    (fallback, None)
                } else if metadata_defaulted {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!("mdadm: cannot open {value}: {text}\n"),
                    });
                } else {
                    (fallback, Some(text))
                }
            }
        };
        if let Some(text) = geometry_error {
            probe_failed.insert(slot, (value.to_string(), text));
            continue;
        }
        // Create.c:849-881 的四条 check（check_ext2/check_reiser/check_raid/
        // check_partitions，以及 v1.x 前置超级块的 Note）跑在该盘几何合格之后，上游
        // 在它们前面就有三个 `continue` 出口，所以告警要到下面的逐盘核算里按顺序产出。
        opened.insert(
            slot,
            OpenMember {
                slot,
                spelling: value.to_string(),
                path,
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
        if minor == 0 {
            // super1.c:2889-2892：1.0 的数据区从 0 扇区起，超级块在盘尾。
            return 0;
        }
        opened
            .values()
            .next()
            .map(|member| default_data_offset(member.sectors, chunk_size))
            .unwrap_or(2048)
    });
    // mdadm.c:440：--size max 就是 MAX_SIZE 哨兵，Build.c:89/Create.c:654 立刻把它归 0，
    // 含义与不给 --size 相同（按成员盘自动取最大可用容量）。
    let requested_size = command.option("--size").filter(|value| *value != "max");
    let requested_size_sectors = requested_size
        .map(|value| parse_size_sectors(value, "size"))
        .transpose()?;
    // Create.c:656-659：--size 与 chunk 同时给时先向下取到 chunk 的整数倍，逐盘比较用的
    // 就是这个值。
    let requested_kib = requested_size_sectors
        .map(|sectors| {
            let chunk_kib = u64::from(chunk_size) / 2;
            if chunk_kib > 1 {
                (sectors / 2) & !(chunk_kib - 1)
            } else {
                sectors / 2
            }
        })
        .unwrap_or(0);
    // 0.90 的前置几何门（Create.c:662，显式 --metadata 才会走到这里）：拿的是用户给的
    // `s->size*2`（扇区），不给 --size 时为 0，永远过；失败即 exit(1) 且不碰设备。
    if legacy {
        if let Some(message) = legacy_geometry_error(
            level,
            layout,
            raid_disks,
            requested_size_sectors.unwrap_or(0),
            verbosity(command) >= 0,
        ) {
            return Err(RaidError::Command {
                code: 1,
                stderr: message,
            });
        }
    }
    // Create.c:889 的 st->max_devs 门（super0.c:1075 把它置成 MD_SB_DISKS）。1.x 的
    // MAX_DEVS 是 4096，成员数早在 cli 层被 --raid-devices/--spare-devices 卡住，实际上
    // 只有 0.90 会走到；报错同样在 create_mddev 之前，节点不会被建出来。
    if legacy && raid_disks as usize + spare_devices as usize > SUPER0_DISKS {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: Too many devices: 0.90 metadata only supports {SUPER0_DISKS}\n"
            ),
        });
    }
    // Create.c:889 的 `missing_disks == dnum`：只数命令行上写了 “missing” 的占位，
    // 探测/几何失败的盘走的是另一个 fail 聚合（Create.c:897）。--build 走 Build.c，
    // 没有这条检查。
    if persistent && missing_slots.len() == total_slots {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: Subdevs can't be all missing\n".into(),
        });
    }
    // Create.c:790-834 的逐盘几何核算。上游把“放不下元数据 / 没有空闲空间 / 比给定 size
    // 小 / validate_geometry 开不了盘”都只记 fail 然后 continue，循环结束后在
    // Create.c:897 统一报 “create aborted”（不带句号，和 ask() 被拒绝时的
    // “create aborted.” 是两条）。这里把核算挪到成员循环之后，是因为 data_offset 要等
    // 第一台真实盘打开才能定；同一个槽位的探测失败与几何告警都在这一个循环里按盘序
    // 交错产出，与 Create.c:800-881 一致。
    let chunk_kib = u64::from(chunk_size) / 2;
    let mut device_notes = String::new();
    let mut geometry_failed = false;
    let mut min_free_kib: Option<u64> = None;
    // Create.c:860 的“元数据在盘首”判定：1.1/1.2 才是前置超级块（0.90 与 1.0 都在
    // 盘尾），它同时决定 check_partitions 走哪一支和 Note 要不要打。
    let front_metadata = persistent && minor != 90 && minor >= 1;
    for slot in 0..total_slots {
        // Create.c:786-806：探测失败的那台先由 super1.c:2867 / super0.c:1329 报
        // “super{1.x,0.90} cannot open %s: %s”（受 `c->verbose >= 0` 门），Create.c:803
        // 再补一句不带门的 “is not suitable for this array.”。
        if let Some((spelling, text)) = probe_failed.get(&slot) {
            if verbosity(command) >= 0 {
                let _ = writeln!(
                    device_notes,
                    "mdadm: {} cannot open {}: {text}",
                    if legacy { "super0.90" } else { "super1.x" },
                    spelling
                );
            }
            let _ = writeln!(
                device_notes,
                "mdadm: {spelling} is not suitable for this array."
            );
            geometry_failed = true;
            continue;
        }
        let Some(member) = opened.get(&slot) else {
            continue;
        };
        let (free, note) = member_free_kib(&member.path, member.sectors, minor, data_offset);
        device_notes.push_str(&note);
        let Some(mut freesize) = free else {
            let _ = writeln!(
                device_notes,
                "mdadm: {} is not suitable for this array.",
                member.spelling
            );
            geometry_failed = true;
            continue;
        };
        if chunk_kib > 1 {
            freesize &= !(chunk_kib - 1);
        }
        if freesize == 0 {
            let _ = writeln!(
                device_notes,
                "mdadm: no free space left on {}",
                member.spelling
            );
            geometry_failed = true;
            continue;
        }
        if requested_kib != 0 && freesize < requested_kib {
            let _ = writeln!(
                device_notes,
                "mdadm: {} is smaller than given size. {freesize}K < {requested_kib}K + metadata",
                member.spelling
            );
            geometry_failed = true;
            continue;
        }
        min_free_kib = Some(min_free_kib.map_or(freesize, |best| best.min(freesize)));
        // Create.c:848 的整段门槛：--run 搭配 --quiet 时四条 check 与 Note 全部不跑，
        // warn 也不会被它们置起来。
        if !advisory_visible(command) {
            continue;
        }
        let (advisories, warn) = member_advisories(
            &member.path,
            level,
            raid_disks,
            persistent,
            front_metadata,
            freesize,
            requested_kib,
        );
        for advisory in advisories {
            device_notes.push_str(&advisory);
        }
        create_warn |= warn;
        // Create.c:870-881：did_default + RAID1 + 前置元数据时只播一次 Note。(warn &
        // 1024) 是这段自己 `warn |= 1024` 的“已打印”哨兵，四条 check 都不会置该位；
        // 但这一置就把 warn 从 0 抬起来了，Create.c:967 的 ask() 也会被 Note 本身触发。
        if !front_metadata_note && front_metadata && metadata_defaulted && level == 1 {
            front_metadata_note = true;
            device_notes.push_str(FRONT_METADATA_NOTE);
            create_warn = true;
        }
    }
    if geometry_failed {
        return Err(prefix_native_notes(
            RaidError::Command {
                code: 1,
                stderr: "mdadm: create aborted\n".into(),
            },
            &format!("{}{device_notes}", warnings.concat()),
        ));
    }
    // 逐盘消息要排在后续的 “chunk size defaults”、“size set to” 之前（都在
    // Create.c:881 的子设备循环里），所以先一次性入队。
    if !device_notes.is_empty() {
        warnings.push(std::mem::take(&mut device_notes));
    }
    // avail_size1（super1.c:2457-2466）：1.0 的可用容量要扣掉尾部 8KiB 元数据加
    // bblog，data_offset 不参与；1.1/1.2 才是“容量减 data_offset”；0.90 是
    // super0.c:1343 的 MD_NEW_SIZE_SECTORS(ldsize>>9)，与 data_offset 无关。逐盘的
    // 取法在 member_free_kib 里，这里取最小的那台。
    let available_sectors = min_free_kib.unwrap_or_default() * 2;
    // Create.c:668-680 / 812-818：chunked 级别没给 --chunk 时由 validate_geometry 灌
    // DEFAULT_CHUNK，verbose>0 先播报一句，位置在 “size set to” 之前。
    if chunk_kib > 0 && command.option("--chunk").is_none() && verbosity(command) > 0 {
        warnings.push(format!("mdadm: chunk size defaults to {chunk_kib}K\n"));
    }
    let size = match requested_size_sectors {
        Some(requested) => requested,
        None => {
            // Create.c:912-936：没给 --size 就取最小盘的空闲容量（raid1 再向下取到
            // 64KiB），verbose>0 报告定下来的值。
            let value = default_component_sectors(level, available_sectors, chunk_size);
            if verbosity(command) > 0 && value > 0 {
                warnings.push(format!("mdadm: size set to {}K\n", value >> 1));
            }
            value
        }
    };
    if size == 0 || size > available_sectors {
        return Err(RaidError::Validation(
            "请求的阵列容量超过最小成员可用空间".into(),
        ));
    }
    // 上游 Create.c:929-942：非 external 元数据、level>=1、没用 journal、一致性策略不是
    // resync/ppl 时，只要给了 --write-behind 或单盘分量大于 100GiB 就自动启用内部位图
    // （verbose>0 还会先播报一句）。该判定在 “size set to” 之后、largest drive 告警
    // 之前，所以这里也要插在那两段中间。
    let requested_bitmap = command.option("--bitmap");
    let write_behind = command
        .option("--write-behind")
        .map(|value| value.parse::<u32>().unwrap_or(0))
        .unwrap_or(0);
    let auto_bitmap = persistent
        && requested_bitmap.is_none()
        && level >= 1
        && (write_behind != 0 || size / 2 > 100 * 1024 * 1024);
    if auto_bitmap && verbosity(command) > 0 {
        warnings.push("mdadm: automatically enabling write-intent bitmap on large array\n".into());
    }
    // 上游 Create.c:951/958 的大磁盘告警：打印受 “runstop != 1 || verbose >= 0” 约束，
    // 但 `warn = 1` 不受约束，所以 --quiet 且没给 --run 时上游照样会走到 ask() 而放弃。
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
                minor,
            )
        })
        .flatten()
    {
        create_warn = true;
        if advisory_visible(command) {
            warnings.push(warning);
        }
    }
    // Create.c:967-977：所有告警只置 warn，真正的处置在这里——给了 --run（runstop==1）
    // 就直接继续（verbose>0 才补一句），否则 ask() 交互确认；EOF 或回答非 y/Y 就是
    // “mdadm: create aborted.” 退 1，且不会碰设备（create_mddev 在 Create.c:1018 才跑）。
    if create_warn && !command.is_flag("--run") {
        let (prompt, accepted) = confirm_create_warning();
        warnings.push(prompt);
        if !accepted {
            return Err(prefix_native_notes(
                RaidError::Command {
                    code: 1,
                    stderr: "mdadm: create aborted.\n".into(),
                },
                &warnings.concat(),
            ));
        }
    }
    if create_warn && command.is_flag("--run") && verbosity(command) > 0 {
        warnings.push("mdadm: creation continuing despite oddities due to --run\n".into());
    }
    // Create.c:1011：raid0/linear 没有缺盘概念，带 missing 占位直接报错。位置在 ask()
    // 之后、create_mddev 之前，所以上面的容量告警仍会先问一次 “Continue creating array?”。
    if persistent && level <= 0 && first_missing < missing_sentinel {
        return Err(prefix_native_notes(
            RaidError::Command {
                code: 1,
                stderr: "mdadm: This level does not support missing devices\n".into(),
            },
            &warnings.concat(),
        ));
    }
    let array_uuid = command
        .option("--uuid")
        .map(parse_uuid)
        .transpose()?
        .unwrap_or_else(|| *uuid::Uuid::new_v4().as_bytes());
    // mdopen.c:166-290：先只靠字符串把 dev 拆成 cname/num/use_mdp/parts。Create.c:1018
    // 传 ident->name，Build.c:78 传的是 NULL，所以 --build 拿不到 preferred minor 那一支。
    let busy = mdstat_devnms();
    let naming = mddev_naming(
        &dev,
        persistent.then(|| command.option("--name")).flatten(),
        command
            .option("--auto")
            .and_then(crate::cli::auto_flag)
            .unwrap_or(0),
        TRUSTWORTHY_LOCAL,
        &busy,
    )?;
    // 超级块里的阵列名取 Create.c:1104-1126 的 chosen_name，而 chosen 要到
    // mddev_open() 才知道最终值；--test 干跑不能碰内核，所以这里先按纯读的方式
    // 预推一份（含 !udev 下的 exists-ignoring 改写），与 mddev_open() 只在
    // “md_<name> 在 sysfs 里残留但没进 mdstat” 这种边角场景下才会不同。
    let preferred = mddev_preferred_devnm(&naming, &busy)?;
    let chosen_label = mddev_predict_chosen(&dev, &naming, &preferred);
    let array_label = command
        .option("--name")
        .filter(|_| persistent)
        .map(|value| super1_label(value, home_host().name.as_deref()))
        .unwrap_or_else(|| default_array_label(&chosen_label));
    // 1.x 的数组级模板。0.90 走 super0 的尾部 4KiB 布局，字段与 1.x 不同源，而且
    // init_super0 要等 create_mddev 之后才拿得到 md_minor（Create.c:1053/1128），所以
    // 那一份模板留到 set_array_info 之后再生成（见 legacy_base）。
    let mut base = (!legacy).then(|| {
        Superblock::create(
            array_uuid,
            array_label,
            level,
            layout,
            size,
            chunk_size,
            raid_disks,
            total_slots,
            data_offset,
            minor,
            &members,
        )
    });
    // Create.c:604 的判定早于 Create.c:941 把 “none” 归零，所以 --bitmap=none 配
    // raid0/linear 在上游同样是错误；只有完全没给 --bitmap 才不受影响。
    if persistent && requested_bitmap.is_some() && level <= 0 {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: bitmaps not meaningful with level {}\n",
                level_name(level)
            ),
        });
    }
    // Create.c:1068-1076：raid10 的位图覆盖面是整个阵列容量（分量 x raid_disks/副本数），
    // 其它级别就是超级块里的 per-device 尺寸，单位都是扇区。内部位图和外部位图文件
    // 共用这同一个 bitmapsize，所以三项取值都要算在 if 之外。
    let bitmap_size = if level == 10 {
        let ncopies = u64::from((layout >> 8) & 255) * u64::from(layout & 255);
        if ncopies == 0 {
            size.saturating_mul(u64::from(raid_disks))
        } else {
            size.saturating_mul(u64::from(raid_disks)) / ncopies
        }
    } else {
        size
    };
    // mdadm.c:1121：--bitmap-chunk 缺省单位是 KiB，parse_size 给出扇区数后 x512 换字节。
    let bitmap_chunk = command
        .option("--bitmap-chunk")
        .map(|value| parse_size_sectors(value, "bitmap chunksize"))
        .transpose()?
        .map(|sectors| sectors as u32 * 512);
    // mdadm.c:1493：create 没给 --delay 时位图回写间隔取 DEFAULT_BITMAP_DELAY=5 秒。
    let delay = command
        .option("--delay")
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_BITMAP_DELAY);
    let bitmap_bytes = if persistent
        && !legacy
        && (auto_bitmap || requested_bitmap.is_some_and(|value| value == "internal"))
    {
        base.as_mut()
            .expect("非 0.90 已经建好 1.x 模板")
            .add_internal_bitmap(
                bitmap_chunk,
                delay,
                write_behind,
                bitmap_size,
                true,
                BITMAP_MAJOR_HI,
            )
            .map_err(|_| bitmap_add_error())?
    } else {
        Vec::new()
    };
    // Build.c:89-91：非持久阵列 SET_ARRAY_INFO 的 size 单位是 KiB，缺省（含 --size max）
    // 传 0，由内核 bind_rdev_to_array 用 min(rdev->sectors) 顶上；本实现此前直接把
    // 扇区数塞进去，dev_sectors 会大一倍，`--build --size` 的容量因此翻番。
    let build_size_kib = requested_size
        .map(|_| (size >> 1).min(i32::MAX as u64) as i32)
        .unwrap_or(0);
    // Build.c:138 的 `dsize < s->size` 拿字节数和 KiB 比，正常盘容量下不会改写，
    // 缺省与显式 --size 两条路径的单位不同，详见 build_bitmap_size_sectors。
    let build_bitmap_size = build_bitmap_size_sectors(requested_size.map(|_| size >> 1), smallest);
    let mut written = Vec::new();
    // 0.90 的超级块要等 md 节点建好、拿到 md_minor 之后才能生成（见上面的 legacy 说
    // 明），所以回滚用的 (路径, 起始扇区, 字节数) 单独收集在这里。
    let mut legacy_written: Vec<(PathBuf, u64, usize)> = Vec::new();
    if command.is_flag("--test") {
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr: format!("{}raidman-mdadm: create test passed\n", warnings.concat()),
            exit_code: 0,
        });
    }
    // Create.c:1016-1018：create_mddev 之前先 map_lock()，而 open_map(MAP_LOCK) 带
    // O_CREAT，所以顺手 mkdir("/run/mdadm", 0755)（mapfile.c:68-71）。/run/mdadm 被删
    // 之后 create 仍能建成、也不会撞 udev_block 的 ENOENT，靠的就是这一次锁。
    // create_mddev 本身跑在任何成员盘超级块之前（init_super 在 1128、add_disks 在
    // 1244），所以 devnm 被占、chosen 重名这类失败不会在盘上留下东西。
    map_dir_prepare();
    let mddev = mddev_open(Some(&dev), &naming, persistent, true);
    if let Some(error) = mddev.error {
        return Err(prefix_native_notes(
            error,
            &format!("{}{}", warnings.concat(), mddev.notes),
        ));
    }
    let name = mddev.devnm;
    let array = PathBuf::from(&mddev.chosen);
    let notes = mddev.notes;
    let file = mddev.file.expect("mddev_open 成功时一定交回 mdfd");
    // Create.c:1139-1158：did_default 时 init_super/sysfs_init 之后、"array … started." 之前
    // 先用 pr_info 报告实际采用的元数据版本（我们只支持 1.2，走的是非 subarray 分支）。
    // 这一句在 Create.c:1157，早于 map_update(1161) 和 add_disks(1244)，所以 add_disks
    // 失败退出时它照样已经在 stdout 缓冲里，进程退出才落地——合并捕获里排在全部 stderr
    // 之后（g74 B10/B11 真值）。
    let announce = verbosity(command) >= 0;
    let defaulted = if persistent && metadata_defaulted && announce {
        format!("mdadm: Defaulting to version {metadata} metadata\n")
    } else {
        String::new()
    };
    // Create.c:1036-1041：节点上已经是另一台在跑的阵列时报错退 1，走的是
    // abort_locked（不 STOP_ARRAY，map 也还没登）。
    if let Ok(info) = get_array_info(&file) {
        if info.working_disks != 0 {
            return Err(prefix_native_notes(
                RaidError::Command {
                    code: 1,
                    stderr: "mdadm: another array by this name is already running.\n".into(),
                },
                &format!("{}{notes}", warnings.concat()),
            ));
        }
    }
    // Create.c:273-281（逐台 open(O_RDWR|O_EXCL) + add_to_super）然后 Create.c:340
    // 的 write_init_super：这一段里任何失败都是 add_disks 返 1 → Create.c:1245 的
    // `goto abort_locked`，即 rc 1、不 STOP_ARRAY、不 udev_unblock（阻塞文件留着），
    // 已经落盘的超级块也不回退（abort_locked 只 map_remove + close(mdfd)）。
    let write_failure = if persistent && !legacy {
        (|| -> Result<()> {
            let template = base.as_ref().expect("非 0.90 已经建好 1.x 模板");
            // CREATE 行的 bbl=no（config.c:507-508）在这里生效：write_init_super1 是每台
            // 盘都要跑一遍的，所以关掉坏块日志也必须逐台做，不能只改模板。
            let bbl_disabled = !conf_createinfo().bblist;
            for member in opened.values() {
                let definition = &members[member.slot];
                let mut superblock = template.for_device(
                    definition,
                    member.sectors,
                    template.events,
                    if start_clean { MAX_SECTOR } else { 0 },
                );
                if bbl_disabled {
                    superblock.disable_bblog();
                }
                let member_file = member_write_file(member)?;
                superblock
                    .write_to_file(&member_file)
                    .map_err(|_| member_write_error(member))?;
                if !bitmap_bytes.is_empty() {
                    // super1.c:2144：超级块写成功后紧接着 write_bitmap(NodeNumUpdate)，
                    // 位图区从 (super_offset + bitmap_offset) 扇区开始。
                    write_bitmap_area(
                        &member_file,
                        superblock.internal_bitmap_position(),
                        &bitmap_bytes,
                    )
                    .map_err(|_| member_write_error(member))?;
                }
                written.push((member.path.clone(), superblock.super_offset));
            }
            Ok(())
        })()
        .err()
    } else {
        None
    };
    if let Some(error) = write_failure {
        // add_disks 的失败只是 Create.c:1245 的 `goto abort_locked`：map 条目此时还没登
        // （map_update 在 1161，还没执行到）——上游是登了再被 abort_locked 删掉，净效果
        // 相同；不 STOP_ARRAY、不 udev_unblock，所以 creating-<devnm> 留着。
        let RaidError::Command { code, stderr } = error else {
            return Err(error);
        };
        return Ok(CommandOutput {
            stdout: defaulted,
            stderr: format!("{}{notes}{stderr}", warnings.concat()),
            exit_code: code,
        });
    }

    let device_members: Vec<_> = opened
        .values()
        .map(|member| (member.slot, member.numbers))
        .collect();
    let nr_disks = device_members.len() as i32;

    // 上游的失败回滚是分档的：Build.c:200 的 abort 一律 STOP_ARRAY；Create.c 只在成员
    // 写入（Create.c:291/299）和启动阶段（Create.c:1278/1288/1303）失败时 STOP_ARRAY，
    // sysfs_init / set_array_info / SET_BITMAP_FILE 的 abort_locked 只做 close(mdfd)，
    // 于是节点以 0 成员的 inactive 形态留在 sysfs 里。候选此前无条件 stop，位图挂载
    // 失败后的 --detail 因此与上游分叉（一边是 inactive dump，一边是 ENODEV）。
    let mut rollback_stop = !persistent;
    // 上游 Create.c 的两个失败出口不等价：`abort:`（1278/1288/1303 三个启动阶段失败）会
    // udev_unblock()，`goto abort_locked` 不会。下面两个启动站点置位，闭包外的
    // 统一回滚处只按它决定要不要删 /run/mdadm/creating-<devnm>。
    let mut start_phase_failure = false;
    // init_super0（super0.c:793-813）的 uuid 落盘字，只有 0.90 用得上。外部位图文件的
    // uuid 也从这里派生（见下面的 bitmap_uuid），所以提前算一次。
    let legacy_words =
        legacy.then(|| super0_uuid_words(&array_uuid, command.option("--uuid").is_some()));
    // uuid_from_super0（super0.c:397-405）把四个 set_uuid 字按主机序交给 CreateBitmap，
    // 后者 memcpy 的是这 16 个原始字节，所以 0.90 的外部位图 uuid 是“字的 LE 字节”，
    // 与超级块里的 nibble 顺序不同（给了 --uuid 或被 homehost 覆盖时才看得出来）。
    // 1.x 的 uuid_from_super1（super1.c:961-968）直接拷贝磁盘字节，与 array_uuid 同序。
    let bitmap_uuid = match legacy_words {
        Some(words) => {
            let mut bytes = [0u8; 16];
            for (index, word) in words.iter().enumerate() {
                bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            bytes
        }
        None => array_uuid,
    };
    let result = (|| -> Result<()> {
        // Create.c:1161 / Build.c:85：节点建好、超级块模板算完之后先登一次 map，让 udev
        // 和后续的 --detail --export 拿得到 MD_DEVNAME。非持久阵列没有超级块，登的是
        // Build.c:47 的全 0 uuid 与 STR_COMMON_NONE；path 是 create_mddev 交回的
        // chosen_name，上游对绝对路径的命令行设备直接原样用（mdopen.c:385）。
        let map_text = if persistent {
            if legacy {
                "0.90".to_string()
            } else {
                format!("1.{minor}")
            }
        } else {
            "none".to_string()
        };
        let map_words = legacy_words.unwrap_or_else(|| {
            if persistent {
                map_superblock_uuid(&array_uuid)
            } else {
                [0u32; 4]
            }
        });
        map_update(
            &name,
            &map_text,
            map_words,
            Some(&array.display().to_string()),
        );
        // init_super0（super0.c:748-830）跑在 create_mddev 之后（Create.c:1128），md_minor
        // 取的是新节点的 fstat 次设备号（Create.c:1051-1053）；任何一步失败都只走
        // abort_locked（Create.c:1333-1339），不打印额外文案也不 STOP_ARRAY，节点以
        // “size 0 / array_state clear” 留在 sysfs 里。
        let mut legacy_base: Option<Super0> = None;
        let mut legacy_bitmap: Vec<u8> = Vec::new();
        if legacy {
            if command.option("--data-offset").is_some() {
                // super0.c:756 只认 INVALID_SECTORS，“variable”（VARIABLE_OFFSET）也一样报错。
                return Err(RaidError::Command {
                    code: 1,
                    stderr: "mdadm: data-offset not support for 0.90\n".into(),
                });
            }
            // Create.c:1051-1053：fstat_is_blkdev(mdfd, chosen_name, &rdev) 取的是 mdfd 的
            // st_rdev，也就是 create_mddev mknod/dev_open 时用的 devnm2devid(devnm)；
            // fstat 失败或不是块设备时上游只打一行错误并让 md_minor 留在 0。
            let md_minor = file
                .metadata()
                .ok()
                .filter(|metadata| metadata.file_type().is_block_device())
                .and_then(|metadata| DeviceNumber::from_rdev(metadata.rdev()).ok())
                .map(|number| number.minor)
                .unwrap_or(0);
            // Create.c:704-740/982-1009/1097-1101：工作盘只数真实设备，在役盘是下标在
            // raid_disks 之前的那几台；insert_point 特例把一台在役盘改成备盘，所以
            // active_disks 减一、missing_disks（落盘时的 failed_disks）加一。
            let converted = insert_point != missing_sentinel;
            let mut active_disks = 0u32;
            let mut working_disks = 0u32;
            let mut failed_disks = 0u32;
            for (slot, value) in device_names.iter().enumerate() {
                if value.eq_ignore_ascii_case("missing") {
                    failed_disks += 1;
                    continue;
                }
                working_disks += 1;
                if (slot as u32) < raid_disks && slot != insert_point {
                    active_disks += 1;
                }
            }
            if converted {
                failed_disks += 1;
            }
            let mut base = Super0::create(&Super0Create {
                uuid: legacy_words.expect("0.90 已经算好 uuid 字"),
                level,
                layout,
                size_kib: size >> 1,
                chunk_bytes: chunk_size.saturating_mul(512),
                raid_disks,
                nr_disks: working_disks + failed_disks,
                md_minor,
                clean: start_clean,
                active_disks,
                working_disks,
                failed_disks,
                spare_disks: spare_devices + u32::from(converted),
            })
            .ok_or_else(|| {
                // init_super0 的两个 return 0 分支（s->size 撑不下 u32、盘数超上限）在上面
                // 就已被几何门挡掉，真撞上了上游也只是静默 goto abort_locked。
                RaidError::Command {
                    code: 1,
                    stderr: String::new(),
                }
            })?;
            if auto_bitmap || requested_bitmap.is_some_and(|value| value == "internal") {
                // Create.c:1167-1175：add_internal_bitmap0 返回非 0 就是那句唯一文案。
                legacy_bitmap = base
                    .add_internal_bitmap0(
                        bitmap_chunk,
                        delay,
                        write_behind,
                        bitmap_size,
                        BITMAP_MAJOR_HI,
                    )
                    .map_err(|_| RaidError::Command {
                        code: 1,
                        stderr: "mdadm: Given bitmap chunk size not supported.\n".into(),
                    })?;
            }
            legacy_base = Some(base);
        }
        if persistent {
            // getinfo_super0（super0.c:420-421）把 major_version 回填成 0、minor_version
            // 回填成超级块里的 90，set_array_info 用的就是这一对。失败只报一句
            // chosen_name 的 strerror（Create.c:1216-1220），走 abort_locked（不 STOP_ARRAY）。
            set_array_info_error(&file, if legacy { 0 } else { 1 }, minor as i32).map_err(
                |error| RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: failed to set array info for {}: {}\n",
                        array.display(),
                        crate::md_ioctl::strerror(&error)
                    ),
                },
            )?;
        } else {
            // Build.c:109-111 的同名门，文案与 Create 不同。
            set_array_info_full_error(
                &file,
                ArrayInfo {
                    major_version: 0,
                    minor_version: 0,
                    level,
                    size: build_size_kib,
                    nr_disks,
                    raid_disks: raid_disks as i32,
                    not_persistent: 1,
                    layout: layout as i32,
                    chunk_size: chunk_size.saturating_mul(512) as i32,
                    ..ArrayInfo::default()
                },
            )
            .map_err(|error| RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: md_set_array_info() failed for {}: {}\n",
                    array.display(),
                    crate::md_ioctl::strerror(&error)
                ),
            })?;
        }
        // 外部位图文件的挂载位置上游两处不同：Create.c:1222-1243 在 set_array_info
        // 之后、add_disks 之前；Build.c:157-183 没有超级块可写，是加完盘、RUN_ARRAY
        // 之前，并且先试着复用能打开的旧文件（uuid 全 0）。Build.c:165 的 bitmapsize
        // 是 s->size >> 9，而这里的 s->size 已被 Build.c:139 用 util.c:1370 的扇区数
        // 覆盖，所以候选同为扇区的 size 直接右移 9；该式上游标着 “FIXME wrong for
        // RAID10”，照抄不修。
        let attach_external = || -> Result<()> {
            let Some(bitmap) =
                requested_bitmap.filter(|value| *value != "internal" && *value != "none")
            else {
                return Ok(());
            };
            attach_bitmap_file(
                &file,
                Path::new(bitmap),
                command.is_flag("--force"),
                !persistent,
                persistent.then_some(bitmap_uuid),
                bitmap_chunk,
                delay,
                write_behind,
                if persistent {
                    bitmap_size
                } else {
                    build_bitmap_size
                },
                // Create.c:1239 / Build.c:180 的 “Cannot set bitmap file for %s” 用的是
                // chosen_name，命名阵列报的是 /dev/md/xxx 而不是节点路径。
                &array.display().to_string(),
            )
        };
        if persistent {
            attach_external()?;
        }
        // write_init_super0（super0.c:921-949）是 add_disks 第一轮末尾的 update_metadata
        // （Create.c:340）调的，比任何一个 ADD_NEW_DISK 都早，所以盘表先整体填完（等价
        // 于 add_to_super0 逐台写 disks[number]），再逐台把这台设备的描述符复制成
        // this_disk 、重算校验和后落盘（for_device 一步到位）。dnum == insert_point
        // 的那台被 pass1 跳过又在新 dnum 上复用，所以 disks[insert_point] 整项保持 0。
        if let Some(base) = legacy_base.as_ref() {
            let mut table = base.clone();
            let mut disks = Vec::new();
            for member in opened.values() {
                let definition = &members[member.slot];
                let role = definition.role.unwrap_or(ROLE_SPARE);
                // add_to_super0（super0.c:841-850）只保留 ACTIVE|SYNC，writemostly /
                // failfast 在 0.90 上没有存方（1.x 靠 devflags）。
                let disk = Super0Disk {
                    number: definition.dev_number,
                    major: member.numbers.major as u32,
                    minor: member.numbers.minor as u32,
                    raid_disk: definition.dev_number,
                    state: if role < raid_disks as u16 {
                        DISK0_ACTIVE | DISK0_SYNC
                    } else {
                        0
                    },
                };
                table = table.for_device(&disk);
                disks.push((member.slot, disk));
            }
            let bitmap_bytes = legacy_bitmap.len();
            for (slot, disk) in &disks {
                let member = &opened[slot];
                let member_file = member_write_file(member)?;
                let offset = table
                    .for_device(disk)
                    .write_to_file(&member_file, member.sectors, &legacy_bitmap)
                    .map_err(|_| RaidError::Command {
                        code: 1,
                        stderr: format!(
                            "mdadm: failed to write superblock to {}\n",
                            member.spelling
                        ),
                    })?;
                legacy_written.push((member.path.clone(), offset, SUPERBLOCK_SIZE + bitmap_bytes));
            }
        }
        // Build.c:131-135：--build 的成员盘 open 排在 create_mddev（Build.c:78）、
        // map_update（Build.c:85）和 md_set_array_info（Build.c:109）之后，所以命名阵列
        // 的 “Fail to create mdNNN …fallback to creation via node” 一定抢在 “Cannot open
        // …” 前面；goto abort（Build.c:199-202）只 STOP_ARRAY + close(mdfd)，不
        // map_remove（Build.c:85 登的那条留着）、也不 udev_unblock（Build.c:79 传 0）。
        // 这两点由闭包外的回滚分档负责：persistent 才 map_remove，
        // rollback_stop = !persistent 保证 --build 一定 STOP_ARRAY。
        if let Some(text) = build_open_error.as_ref() {
            return Err(RaidError::Command {
                code: 1,
                stderr: text.clone(),
            });
        }
        // 成员盘的写 fd 现在由 member_write_file 逐台开、写完即丢，上游那三处
        // “ADD_NEW_DISK 之前 close(di->fd)”（Create.c:331-333、super1.c 的同名分支、
        // Build.c:131+137 只为量容量的 open+close(fd)）就自动对齐了——带着用户态
        // O_EXCL 声称的盘去 ADD_NEW_DISK，新内核取 holder 时会直接返 EBUSY。
        rollback_stop = true;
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
        if !persistent {
            attach_external()?;
        }
        // Create.c:1257 的启动门是 “--run 或 列出的子设备数 >= raid_disks”。上面已经校验过
        // raid_disks + spare_devices 等于列出的槽位数（Create.c:600 同款校验），所以带 missing
        // 占位的建阵在上游也是降级启动，Create.c:1324 那句 “not starting array - not enough
        // devices.” 只有 container 路径才可能走到，本实现不支持 container，天然不可达。
        if command.is_flag("--run") || total_slots >= raid_disks as usize {
            if command.is_flag("--readonly") {
                if let Err(error) = write_sysfs(&name, "array_state", "readonly") {
                    // Create.c:1284-1290：Failed to start array → STOP_ARRAY → goto abort。
                    start_phase_failure = true;
                    return Err(error);
                }
            } else {
                let started = run_array(
                    &file,
                    RunArraySite::Create {
                        chunk_sectors: u64::from(chunk_size),
                        level,
                    },
                );
                if let Err(error) = started {
                    // Create.c:1292-1305：RUN_ARRAY failed（+cont_err）→ STOP_ARRAY → goto abort。
                    start_phase_failure = true;
                    return Err(error);
                }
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
        // Create.c:1330-1334：abort/abort_locked 两个出口都会 map_remove 掉刚登进去的
        // 那一条（Build.c 的 abort 不会，见 Build.c:198-202）。
        if persistent {
            map_remove(&name);
        }
        // 只有走 `abort:` 的那三个启动阶段失败会 udev_unblock()（Create.c:1331）。
        if start_phase_failure {
            udev_unblock();
        }
        if rollback_stop {
            let _ = stop_array(&file, false);
        }
        for (path, offset) in written {
            if let Ok(file) = open_block(&path, true) {
                let _ = Superblock::zero_from_file(&file, offset);
            }
        }
        for (path, offset, bytes) in legacy_written {
            if let Ok(file) = open_block(&path, true) {
                let mut writer = &file;
                let _ = writer
                    .seek(SeekFrom::Start(offset * 512))
                    .and_then(|_| writer.write_all(&vec![0u8; bytes]));
            }
        }
        // 告警和回退提示都是 pr_err，上游按发生顺序排在失败提示之前，所以错误文本是
        // “check_raid 告警 → new_array 回退提示 → 本次失败”。
        return Err(prefix_native_notes(
            error,
            &format!("{}{notes}", warnings.concat()),
        ));
    }
    // 上游 Create.c:1313 用 pr_info 打印（stdout），Build.c:194 用 pr_err（stderr）且文案不同；
    // 两处都在 `c->verbose >= 0` 门槛内，--quiet 时整行不输出。
    let message = format!("mdadm: array {} ", array.display());
    // Create.c:1321 / Build.c:195：报完 started 之后还要 wait_for(chosen_name, mdfd)，
    // 等不到就多一行 “timeout waiting for …”（util.c:1189 是 pr_err，不看 --quiet）。
    let wait = wait_for_node(&array.display().to_string(), &file).unwrap_or_default();
    // Create.c:1321-1325：wait_for 之后、close(mdfd) 之前删除阻塞文件，成功出口不留残留。
    udev_unblock();
    Ok(CommandOutput {
        stdout: if persistent && announce {
            format!("{defaulted}{message}started.\n")
        } else {
            defaulted
        },
        stderr: if persistent {
            format!("{}{notes}{wait}", warnings.concat())
        } else if announce {
            format!(
                "{notes}{message}built and started.\n{}{wait}",
                warnings.concat()
            )
        } else {
            format!("{notes}{}{wait}", warnings.concat())
        },
        exit_code: 0,
    })
}

/// config.c:317-350 load_partitions()：只认 /proc/partitions 里以空格开头的行（表头与
/// 空行都不算），strtoul 取 major 后必须紧跟一个空格；每个名字插到表头，所以
/// 清单与文件顺序相反。
fn load_partitions() -> Vec<PathBuf> {
    let text = match fs::read_to_string("/proc/partitions") {
        Ok(text) => text,
        // config.c:325-328：打不开就只报一句 cannot open /proc/partitions 并交空表。
        Err(_) => return Vec::new(),
    };
    partition_numbers(&text)
        .into_iter()
        .filter_map(|(major, minor)| block_device_path(major as u32, minor as u32))
        // map_dev() 是扫 /dev 得到名字的，节点不存在时上游直接跳过；这里用 /sys 反查
        // 可能拿到一个没建节点的 label，所以同样先判存在。
        .map(PathBuf::from)
        .filter(|path| path.exists())
        .collect()
}

/// load_partitions 的纯解析部分：按文件顺序交出能过 strtoul 两关的 (major, minor)，
/// 调用方按 map_dev 逆序建表，所以这里整体 reverse。
fn partition_numbers(text: &str) -> Vec<(u64, u64)> {
    fn digits(value: &str) -> (Option<u64>, &str) {
        let head: String = value
            .chars()
            .take_while(|char| char.is_ascii_digit())
            .collect();
        (head.parse().ok(), &value[head.len()..])
    }
    let mut list = Vec::new();
    for line in text.lines() {
        if !line.starts_with(' ') {
            continue;
        }
        let head = line.trim_start();
        let (Some(major), rest) = digits(head) else {
            continue;
        };
        // *mp != ' ' → continue：strtoul 停在的位置必须是空格。
        if !rest.starts_with(' ') {
            continue;
        }
        // strtoul 解析不出数字就是 0，这里保持同一行为；(0,0) 由 block_device_path 挡掉。
        list.push((major, digits(rest.trim_start()).0.unwrap_or(0)));
    }
    list.reverse();
    list
}

/// config.c:352-383 load_containers()：mdstat 里元数据是 `external:` 且不是子阵列
/// （mdadm.h:1831 is_subarray 看首字符是不是 ‘/’ 或 ‘-’）的容器，路径优先取 map 行
/// 里的 chosen_name。这里的元数据版本看的是 mdstat 的 “super ” 字段（mdstat.c:228-230），
/// 不是 sysfs。
fn load_containers() -> Vec<PathBuf> {
    let entries = map_read_file();
    let arrays = parse_mdstat(&mdstat_text());
    let live: BTreeSet<String> = arrays.iter().map(|array| array.name.clone()).collect();
    let mut list = Vec::new();
    for array in &arrays {
        let Some(tail) = array
            .metadata_version
            .as_deref()
            .and_then(|version| version.strip_prefix("external:"))
        else {
            continue;
        };
        if tail.starts_with('/') || tail.starts_with('-') {
            continue;
        }
        let path = map_by_devnm(&entries, &array.name, &live)
            .and_then(|entry| entry.path.clone())
            .unwrap_or_else(|| format!("/dev/{}", array.name));
        list.insert(0, PathBuf::from(path));
    }
    list
}

/// config.c:521-534 devline()：“DEVICE” 行里以 ‘/’ 开头或写着 partitions/containers 的
/// 词才入表，其余报 “unreconised word on DEVICE line”；每个词都插到表头，多个 DEVICE
/// 行、同一行的多个词因此整体倒序。
fn config_device_words(config: Option<&str>) -> Vec<String> {
    // config.c:996-1002：-c partitions 不读任何文件，相当于只写了一行 “DEV partitions”
    // （dl_add 接在表尾，所以这里也是正序）。
    if crate::superblock::conf_is_partitions_only(config) {
        return vec!["partitions".to_string()];
    }
    config_lines(config)
        .into_iter()
        .filter(|line| line_is_keyword(line, crate::superblock::CONF_DEVICES))
        .flat_map(|line| {
            line.split_whitespace()
                .skip(1)
                .filter(|word| {
                    word.starts_with('/')
                        || word.eq_ignore_ascii_case("partitions")
                        || word.eq_ignore_ascii_case("containers")
                })
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .rev()
        .collect()
}

/// config.c:1131 的 glob(pattern, 0|GLOB_APPEND, NULL, &buf)：先按 fnmatch 匹配目录项，
/// 再按 strcmp 排序（glob 对每个模式的结果自己排序，GLOB_APPEND 只把后一个模式的
/// 结果接在前一个之后）。
fn glob_devices(pattern: &str) -> Vec<PathBuf> {
    let (dir, tail) = match pattern.rsplit_once('/') {
        Some((dir, tail)) if !tail.is_empty() => (dir, tail),
        _ => (".", pattern),
    };
    // glibc glob() 默认不拿隐藏文件匹配不以 ‘.’ 开头的模式（GLOB_DOOFFS 没设）。
    let hidden_ok = tail.starts_with('.') || tail.starts_with('[');
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .filter(|name| !name.starts_with('.') || hidden_ok)
                .filter(|name| glob_match(tail, name))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
        .into_iter()
        .map(|name| PathBuf::from(format!("{dir}/{name}")))
        .collect()
}

/// fnmatch(FNM_PATHNAME) 的一个子集：`*`/`?`/`[...]`，且 ‘/’ 不参与通配。glob 只用来
/// 切目录与名字，所以这里收到的串本身不含 ‘/’。
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    fn walk(pattern: &[char], text: &[char]) -> bool {
        match pattern.first() {
            None => text.is_empty(),
            Some('*') => {
                walk(&pattern[1..], text) || (!text.is_empty() && walk(pattern, &text[1..]))
            }
            Some('?') => !text.is_empty() && walk(&pattern[1..], &text[1..]),
            Some('[') => {
                let Some(end) = pattern[1..].iter().position(|char| *char == ']') else {
                    return !text.is_empty() && text[0] == '[' && walk(&pattern[1..], &text[1..]);
                };
                let set = &pattern[1..=end];
                let negate = set.first().is_some_and(|char| *char == '!');
                let chars = if negate { &set[1..] } else { set };
                let hit = !text.is_empty()
                    && chars.iter().enumerate().any(|(index, char)| {
                        if index + 1 < chars.len() && chars[index + 1] == '-' {
                            return text[0] >= *char && text[0] <= chars[index + 2];
                        }
                        text[0] == *char
                    });
                if hit == negate {
                    return false;
                }
                walk(&pattern[end + 2..], &text[1..])
            }
            Some(char) => !text.is_empty() && text[0] == *char && walk(&pattern[1..], &text[1..]),
        }
    }
    walk(&pattern, &text)
}

/// config.c:1102-1146 conf_get_devs()：没有 DEVICE 行时默认扫 partitions+containers；
/// 有则 partitions/containers 用 append 接在后面，glob 结果整段插到表头。
fn conf_get_devs(config: Option<&str>) -> Vec<PathBuf> {
    let words = config_device_words(config);
    let mut list: Vec<PathBuf> = Vec::new();
    let mut globbed: Vec<PathBuf> = Vec::new();
    if words.is_empty() {
        list = load_partitions();
        list.extend(load_containers());
        return list;
    }
    for word in words {
        if word.eq_ignore_ascii_case("partitions") {
            list.extend(load_partitions());
        } else if word.eq_ignore_ascii_case("containers") {
            list.extend(load_containers());
        } else {
            globbed.extend(glob_devices(&word));
        }
    }
    if !globbed.is_empty() {
        globbed.reverse();
        globbed.extend(list);
        return globbed;
    }
    list
}

/// mdadm.c:1530-1541 的 MISC 'E' 分支：只有 devmode=='E'（--examine）才在没给设备时
/// 去请 conf_get_devs()，清单为空直接 exit(1)；文案里用的是命令行 -c 的原值，没给
/// 就写编译期的 DefaultConfFile，而不是 load_conffile 实际退到的 CONFFILE2。
fn examine_scan_devices(command: &MdCommand) -> Result<Vec<PathBuf>> {
    let devices = conf_get_devs(command.option("--config"));
    if devices.is_empty() {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: No devices listed in {}\n",
                crate::superblock::conf_source_name(command.option("--config"))
            ),
        });
    }
    Ok(devices)
}

#[derive(Clone)]
struct AssemblyMember {
    path: PathBuf,
    superblock: Superblock,
    /// `st->ss->name`："1.x" 还是 "0.90"。0.90 没有 set_name 字段，靠它的只有
    /// match_home0() 的 sha1 比较（super0.c:382-395），命名与 AUTO 门都要用。
    metadata: &'static str,
}

struct AssemblyPlan {
    array: PathBuf,
    // create_mddev 返给调用方的 chosen：消息里用的拼写（命令行给了路径就是用户写的路径，
    // 自动装配则是 “/dev/md/”+剥前缀后的阵列名）。
    chosen: String,
    members: Vec<AssemblyMember>,
    // 启动判定与提示文本要用的在役数、重建数、备盘数与设计盘数。启动门本身不在这里算：
    // Assemble.c:1174-1178 在 ADD_NEW_DISK 循环之后才判，用的是被循环扣过的 okcnt。
    available: usize,
    rebuilding: usize,
    raid_disks: u32,
    spares: usize,
    // 未启动文案的三个分支靠这两条 enough() 结果与 working_disks（Assemble.c:1321-1334）。
    enough_clean: bool,
    enough_actual: bool,
    expected: usize,
    // assembly_counts 返的那张槽位表（上游的 avail[]）：--force 的 force_array 要在它上面
    // 边抬盘边重判 enough()，RUN_ARRAY 失败补句也要它（Assemble.c:1293-1299）。
    slots: Vec<bool>,
    // content->array.state & 1（Assemble.c:1642），force 后重算 enough_actual 要用。
    clean: bool,
}

/// util.c:510 enough()：判定看的是“每个 raid 槽位上有没有健康盘”，不是简单计数；
/// `clean` 只影响 raid4/5/6（不 clean 时必须齐全），raid10 按 stripe_copy 逐段查，
/// raid0/linear 必须齐全，raid1/multipath 一块就够。重建中的盘不占 avail[]，所以
/// 它救不了 enough()（Assemble.c:1702-1712）。
fn enough_slots(level: i32, raid_disks: u32, layout: u32, clean: bool, slots: &[bool]) -> bool {
    let disks = raid_disks as usize;
    if disks == 0 || slots.len() != disks {
        return false;
    }
    let avail_disks = slots.iter().filter(|slot| **slot).count();
    match level {
        10 => {
            let copies = (layout & 255) * ((layout >> 8) & 255);
            let stride = (layout & 255) as usize;
            if copies == 0 {
                return false;
            }
            let mut first = 0usize;
            loop {
                // 从 first 起的 copies 个槽里至少要有一块在，否则该段数据丢完。
                let mut remaining = copies;
                let mut present = 0;
                let mut this = first;
                while remaining > 0 {
                    remaining -= 1;
                    if slots[this] {
                        present += 1;
                    }
                    this = (this + 1) % disks;
                }
                if present == 0 {
                    return false;
                }
                first = (first + stride) % disks;
                if first == 0 {
                    return true;
                }
            }
        }
        LEVEL_MULTIPATH => avail_disks >= 1,
        LEVEL_LINEAR | 0 => avail_disks == disks,
        1 => avail_disks >= 1,
        4 => {
            // 只缺最后那台校验盘时，不 clean 也算够（util.c:550-555）。
            if avail_disks + 1 == disks && !slots[disks - 1] {
                return true;
            }
            if clean {
                avail_disks + 1 >= disks
            } else {
                avail_disks >= disks
            }
        }
        5 => {
            if clean {
                avail_disks + 1 >= disks
            } else {
                avail_disks >= disks
            }
        }
        6 => {
            if clean {
                avail_disks + 2 >= disks
            } else {
                avail_disks >= disks
            }
        }
        _ => false,
    }
}

/// Assemble.c:1653-1714 的四个计数。上游只统计 best[] 留下的盘（同槽落选盘既不加也不计），
/// 而且必须 uptodate：事件数落后 most_recent 超过 event_margin=1 的盘既不进 okcnt 也不进
/// sparecnt，但 Assemble.c:1074-1104 照样把它 ADD_NEW_DISK 上去（-vv 时带 “(possibly out
/// date)”）。VM g111 C1/C3 实测：3 盘 raid5 把 D1 抬 5 个事件后上游只剩 “assembled from
/// 1 drive”。okcnt 只数“被非重建盘填满的槽位”（同一槽的第二块算 replacement，不重复
/// 计数）、重建中的盘进 rebuilding_cnt 且不占 avail[]、备盘槽的盘算备盘、ROLE_FAULTY 的
/// 不算任何东西。
fn assembly_counts(
    order: &AssemblyOrder,
    members: &[AssemblyMember],
    raid_disks: u32,
) -> (usize, usize, usize, Vec<bool>) {
    let mut slots = vec![false; raid_disks as usize];
    let mut ok = 0usize;
    let mut rebuilding = 0usize;
    let mut spares = 0usize;
    for slot in 0..order.bestcnt {
        let Some(index) = order.best[slot] else {
            continue;
        };
        if !order
            .devices
            .get(index)
            .is_some_and(|device| device.uptodate)
        {
            continue;
        }
        let Some(member) = members.get(index) else {
            continue;
        };
        if slot >= raid_disks as usize * 2 {
            // 备盘槽（raid_disk==-1，含上游同样按备盘处理的 journal 盘）只进 sparecnt。
            spares += 1;
            continue;
        }
        if member.superblock.recovery_start() != MAX_SECTOR {
            rebuilding += 1;
            continue;
        }
        let role = slot / 2;
        if !slots[role] {
            slots[role] = true;
            ok += 1;
        }
    }
    (ok, rebuilding, spares, slots)
}

/// Assemble.c:794-856 的 best[] 择盘：按 dev_number/raid role 去重，同一槽位只留事件数
/// 最大的那块。上游在这里不按事件数淘汰盘（Assemble.c:1653-1714 的 event_margin=1 容忍
/// 与 uptodate 判定留给 assembly_order），VM g111 实测：落后 1 个事件的盘照常加进阵列。
fn select_assembly_members(mut members: Vec<AssemblyMember>) -> Result<Vec<AssemblyMember>> {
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

/// mdopen.c:264-289 create_mddev()：命令行没给出次设备号时，还会拿超级块的 name 兜底 ——
/// 剥掉 “/dev/”“md”“/” 之后如果全是数字，这个数字就是 preferred minor，只有该 devnm 已经
/// 出现在 /proc/mdstat（mddev_busy，含 inactive 阵列）时才放弃。super0.c:466 的 0.90 name
/// 就是 `sprintf("%d", sb->md_minor)`，所以 0.90 阵列自动装配一定回到原来的 /dev/mdN
/// （VM g50 场景 E：REF 起 md9，候选此前起了 md253）。1.x 的 “host:label” 不是纯数字，
/// strtoul 的 ep 停在原地，上游同样落回自动命名。
fn preferred_md_array_path(name: &str, busy: &BTreeSet<String>) -> Option<PathBuf> {
    let mut text = name.strip_prefix("/dev/").unwrap_or(name);
    text = text.strip_prefix("md").unwrap_or(text);
    text = text.strip_prefix('/').unwrap_or(text);
    let minor = text.parse::<u32>().ok()?;
    let name = format!("md{minor}");
    if busy.contains(&name) {
        return None;
    }
    Some(PathBuf::from(format!("/dev/{name}")))
}

/// config.c:546-548 arrayline()：“以 ‘/’ 开头或不含 ‘=’” 的第一个 token 就是 devname（
/// 后面的同类 token 会被 `_ident_set_devname` 的 “Already defined” 拦下）。
fn conf_devname_token(rest: &str) -> Option<String> {
    rest.split_whitespace()
        .find(|value| value.starts_with('/') || !value.contains('='))
        .map(str::to_string)
}

/// config.c:549-577 的 ARRAY 行字段名匹配：上游用 strncasecmp，所以 `UUID=` 与
/// `uuid=` 同义；取第一个命中的字段值。
fn conf_field(rest: &str, key: &str) -> Option<String> {
    rest.split_whitespace().find_map(|field| {
        let (head, value) = field.split_once('=')?;
        head.eq_ignore_ascii_case(key).then(|| value.to_string())
    })
}

/// config.c:560-573 的 `super-minor=`：strtol(base 10) 且必须吃完整串、非负，否则只打
/// “invalid super-minor number” 而字段保持 UnSet（-1）；mdadm.h:605 的 UnSet 就是 65534，
/// 所以显式写 `super-minor=65534` 与没写同义（config.c:1261 的那句判定不会成立）。
fn conf_super_minor(rest: &str) -> Option<i32> {
    let value = conf_field(rest, "super-minor")?;
    if value.is_empty() || !value.chars().all(|char| char.is_ascii_digit()) {
        return None;
    }
    value
        .parse::<i32>()
        .ok()
        .filter(|minor| *minor >= 0 && minor.to_string() != SUPER_MINOR_UNSET)
}

/// config.c:1244-1265 conf_name_is_free()：只看 mdadm.conf 的 ARRAY 行，行首设备名与
/// `super-minor=` 两种写法会占名字；config.c:574-576 明确 “Ignore name in confile”，
/// 所以 `name=` 根本不会写进 ident->name，不能算占用。
fn conf_name_is_free(name: &str) -> bool {
    conf_name_is_free_in(&config_lines(None), name)
}

/// `conf_name_is_free` 的纯函数部分，便于用构造的 ARRAY 行跑单测。
fn conf_name_is_free_in(lines: &[String], name: &str) -> bool {
    lines.iter().all(|line| {
        let (_, rest) = line.split_once(char::is_whitespace).unwrap_or(("", ""));
        if !line_is_keyword(line, crate::superblock::CONF_ARRAY) {
            return true;
        }
        let listed = conf_devname_token(rest);
        if listed.is_some_and(|value| devname_matches(name, &value)) {
            return false;
        }
        if let Some(minor) = conf_super_minor(rest) {
            if devname_matches(name, &minor.to_string()) {
                return false;
            }
        }
        true
    })
}

/// config.c:1270-1317 conf_match() 里 RebuildMap 用得上的部分：逐行比对 ARRAY 行的
/// `UUID=`、`super-minor=` 与“有没有身份信息”三道关（devname 传 NULL，所以 `devices=`
/// 那一关跳过），命中两条就按上游一样放弃；只有取到绝对路径的 devname 才顶替合成名字
/// （mapfile.c:427-436）。1.x 的 info->array.md_minor 固定是 -1（super1.c:990）。
fn conf_match_path(uuid: [u32; 4], md_minor: i32) -> Option<String> {
    conf_match_path_in(&config_lines(None), uuid, md_minor)
}

/// `conf_match_path` 的纯函数部分（同上）。
fn conf_match_path_in(lines: &[String], uuid: [u32; 4], md_minor: i32) -> Option<String> {
    let mut found: Option<String> = None;
    let mut matched = false;
    for line in lines {
        let (_, rest) = line.split_once(char::is_whitespace).unwrap_or(("", ""));
        if !line_is_keyword(line, crate::superblock::CONF_ARRAY) {
            continue;
        }
        // config.c:546-548：devname 是以 ‘/’ 开头或不含 ‘=’ 的第一个 token。
        let devname = conf_devname_token(rest);
        let conf_uuid = conf_field(rest, "uuid")
            .as_deref()
            .and_then(|value| parse_uuid(value).ok())
            .map(|bytes| map_superblock_uuid(&bytes));
        let super_minor = conf_super_minor(rest);
        let devices = conf_field(rest, "devices").is_some();
        // config.c:574-576：“Ignore name in confile”，name= 既不是身份也不算匹配。
        if conf_uuid.is_some() && conf_uuid != Some(uuid) {
            continue;
        }
        if super_minor.is_some() && super_minor != Some(md_minor) {
            continue;
        }
        if conf_uuid.is_none() && !devices && super_minor.is_none() {
            continue;
        }
        if matched {
            // config.c:1305-1315：同时匹配两行就放弃匹配（只在 verbose 时打印）。
            return None;
        }
        matched = true;
        found = devname;
    }
    found.filter(|path| path.starts_with('/'))
}

/// Assemble.c:1533-1573 + mdopen.c:196-375：自动装配（只有超级块里的阵列名可用）时，
/// 上游先判这台阵列是不是“本地”（`st->ss->match_home(st, c->homehost) ?: match_home(st,
/// "any")`，Assemble.c:1535-1536），本地才剥掉 host: 前缀，然后把剩下的名字交给
/// create_mddev：纯数字就是 preferred minor，其它只当展示名。match_home 是分版本的：
/// 1.x 看 set_name 前缀（super1.c:952 match_home1），0.90 看 uuid 里 sha1(homehost) 那
/// 8 个字节（super0.c:382 match_home0），所以 `version`/`array_uuid` 必须跟着超级块走 ——
/// 0.90 的 name 只是 `sprintf("%d", md_minor)`（super0.c:466），拿前缀比永远判不出本地
/// （VM g87：REF 把 0.90 阵列起在 md112，候选此前起在 md127）。`require_homehost`
/// 关掉时再看 conf 里有没有占这个名字。`trusted_local` 对应上游的 `!auto_assem`
/// （Assemble.c:1550-1551）：命令行或 conf 给了身份（--uuid/--name/--super-minor）时不管
/// 名字像不像本机都算 LOCAL，同样剥前缀。ci->names==0（Ubuntu 默认没有 CREATE names=yes）
/// 时不会申请 `md_<name>` 内核名，非数字名一律落回 find_free_devnm；但 chosen 始终是
/// “/dev/md/”+name（mdopen.c:188 拼好后只在 dev 是绝对路径或 name 为空时被覆盖），所以
/// REF 装配本机 1.2 阵列打的是 “/dev/md/124 has been started with 2 drives.”（VM g53 步骤 7
/// 实测）。`map` 是 /run/mdadm/map 的当前条目，mdopen.c:313-333 的冲突后缀只看它
/// （map_by_name 要求那台还在 /proc/mdstat 里），不能只看 devnm 占用。
fn assembly_naming(
    version: &str,
    name: &str,
    array_uuid: &[u8; 16],
    busy: &BTreeSet<String>,
    trusted_local: bool,
    map: &[MapEntry],
) -> Result<(PathBuf, String)> {
    let host = home_host();
    let mut local = trusted_local
        || crate::superblock::metadata_matches_homehost(
            version,
            name,
            array_uuid,
            host.name.as_deref(),
        )
        || crate::superblock::metadata_matches_homehost(version, name, array_uuid, Some("any"));
    if !local && !host.require && !name.is_empty() && conf_name_is_free(name) {
        local = true;
    }
    let cname = if local {
        name.split_once(':').map_or(name, |(_, tail)| tail)
    } else {
        name
    };
    let array = match if local {
        preferred_md_array_path(cname, busy)
    } else {
        None
    } {
        Some(array) => array,
        None => next_md_array_path(busy)?,
    };
    if cname.is_empty() {
        return Ok((array.clone(), array.display().to_string()));
    }
    let base: String = cname
        .chars()
        .take(200)
        .map(|char| match char {
            '/' => '-',
            ' ' | '\t' => '_',
            other => other,
        })
        .collect();
    // 只有 LOCAL（或 FOREIGN 且名字带 host:）才允许先用裸名，否则从 `_0` 起加后缀；
    // 名字里有 ':' 的 FOREIGN 阵列也不加（mdopen.c:315-318）。
    let mut unum: i32 = if local || base.contains(':') { -1 } else { 0 };
    let display = loop {
        let candidate = if unum < 0 {
            base.clone()
        } else {
            format!("{base}_{unum}")
        };
        unum += 1;
        if map_by_name(map, &candidate, busy).is_none() {
            break candidate;
        }
    };
    Ok((array.clone(), format!("/dev/md/{display}")))
}

/// mdopen.c:497-528 find_free_devnm()：编号次序是 127→0 再 511→129（`devnum ? devnum-1 :
/// (1<<9)-1`，128 本身跳过），每个候选要过 mddev_busy()（只看 /proc/mdstat 里有没有同名
/// 条目，sysfs 中残留的 clear 空壳不算占用）与 conf_name_is_free() 两道关；use_partitions
/// 就是 md_d<N> 系列（--auto=mdp / CREATE auto=mdp / /dev/md_dN 用得上）。此前候选从 255
/// 倒序，自动命名与上游分叉（VM g51 场景 7：REF 起 md127，候选起了 md255）。
fn find_free_devnm(use_partitions: bool, busy: &BTreeSet<String>) -> Result<String> {
    let mut devnum: i32 = 127;
    loop {
        if devnum == 128 {
            // mdopen.c:359-361：调用方（create_mddev）把这句当 pr_err 打出来再退 1。
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: No avail md devices - aborting\n".into(),
            });
        }
        let prefix = if use_partitions { "md_d" } else { "md" };
        let devnm = format!("{prefix}{devnum}");
        if !busy.contains(&devnm) && conf_name_is_free(&devnm) {
            // !udev 时上游还要 /dev/<devnm> 没被非标准名字占着（find_free_devnm 查
            // map_dev()+is_standard()），候选按节点类型判，与原来的 next_md_array_path 同口径。
            let device = PathBuf::from(format!("/dev/{devnm}"));
            if !device.exists()
                || fs::metadata(&device)
                    .is_ok_and(|metadata| metadata.file_type().is_block_device())
            {
                return Ok(devnm);
            }
        }
        devnum = if devnum != 0 { devnum - 1 } else { 511 };
    }
}

/// assemble 的自动命名只需要编号阵列这一支，包一层给 find_free_devnm() 复用。
fn next_md_array_path(busy: &BTreeSet<String>) -> Result<PathBuf> {
    Ok(PathBuf::from(format!(
        "/dev/{}",
        find_free_devnm(false, busy)?
    )))
}

/// mdopen.c:124：create_named_array() 写不进 new_array 时 create_mddev 打印的提示原文，
/// 参数路径已经拼在文案里，前缀是 pr_err 的 “mdadm: ”。
fn new_array_fallback_note(name: &str) -> String {
    format!(
        "mdadm: Fail to create {name} when using /sys/module/md_mod/parameters/new_array, fallback to creation via node\n"
    )
}

/// mdopen.c:166 create_mddev() 的建阵列顺序：只有数字命名（/dev/mdNNN）会先试一次
/// new_array（mdopen.c:346-355），失败后 devnm 被清空，接着走 mdopen.c:358-374 的
/// 第二次尝试，中间只用 mddev_busy() 查 /proc/mdstat。因此 sysfs 里已经有同名空壳
/// （内核返回 EEXIST）时这句提示会连打两行；create/build/assemble/incremental 四个
/// 入口都经由这里落 stderr，缺了它提示条数就与上游不一致。
fn new_array_fallback_notes(name: &str) -> String {
    let numbered = name
        .strip_prefix("md")
        .is_some_and(|tail| !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()));
    if !numbered || create_named_array(name) {
        return String::new();
    }
    let note = new_array_fallback_note(name);
    if mdstat_entries(&mdstat_text()).contains_key(name) {
        // 阵列已经在 mdstat 里时上游报 “%s is already in use.” 直接退出，不再重试。
        return note;
    }
    if create_named_array(name) {
        note
    } else {
        format!("{note}{note}")
    }
}

/// create_mddev 的回退提示是 pr_err 直接落 stderr 的，后面的失败提示排在它之后，
/// 所以出错时要把已产生的提示并到错误文本最前面。
fn prefix_native_notes(error: RaidError, notes: &str) -> RaidError {
    if notes.is_empty() {
        return error;
    }
    match error {
        RaidError::Command { code, stderr } => RaidError::Command {
            code,
            stderr: format!("{notes}{stderr}"),
        },
        other => other,
    }
}

/// mdadm.h:1743-1746 trustworthy_level_t 里 create_mddev 会分辨的两档。本实现没有外部
/// 元数据，Create.c:1018/Build.c:78 只会传 LOCAL；保留参数是为了把 mdopen.c:256-290 的
/// 三道门原样搬过来。
const TRUSTWORTHY_LOCAL: i32 = 1;
/// mdadm.h:1744/1746-1747：`LOCAL_ANY` 是 10（不是 2！），`FOREIGN` 才是 2。Incremental
/// 用 `match_home(st, "any")` 判到 LOCAL_ANY，随后在 Incremental.c:245 就地改回 LOCAL，
/// 所以只有 conf_test_metadata 那一道门看到的是 10。
const TRUSTWORTHY_LOCAL_ANY: i32 = 10;
const TRUSTWORTHY_FOREIGN: i32 = 2;
const TRUSTWORTHY_METADATA: i32 = 3;

/// mdadm.h:104 MD_NAME_MAX：mdopen.c:197/204 的 snprintf(cname, MD_NAME_MAX, …) 截断长度。
const MD_NAME_MAX: usize = 32;

/// mdopen.c:169-290 create_mddev() 里只依赖命令行字符串与 createinfo 的那一段结果。
/// `num` 保留上游的 -1（还没决定次设备号）语义，`/dev/md/0` 的 num==0 必须与它区分开。
#[derive(Debug, PartialEq, Eq)]
struct MddevNaming {
    cname: String,
    num: i32,
    use_mdp: bool,
    parts: i32,
}

/// mdopen.c:195-251：把 dev 拆成 “/dev/md/” 之后的 cname、尾部的数字 num 与 use_mdp。
/// 三处 pr_err 门都只看字符串，所以 --test 这种不碰内核的入口也要先过它们。
fn mddev_dev_parts(dev: &str) -> Result<(String, i32, Option<bool>)> {
    let invalid = |reason: &str| RaidError::Command {
        code: 1,
        stderr: format!("mdadm: {dev} is an invalid name for an md device{reason}\n"),
    };
    let mut num: i32 = -1;
    let mut use_mdp: Option<bool> = None;
    let cname = if let Some(rest) = dev.strip_prefix(DEV_MD_DIR) {
        // mdopen.c:196-197：只取 “/dev/md/” 之后的那一段，num/use_mdp 都还是未决定。
        rest.chars().take(MD_NAME_MAX - 1).collect()
    } else if dev.starts_with("/dev/") {
        // mdopen.c:198-218：e 从串尾回退扫数字，停在第一个数字上；e[0] 是 NUL（结尾根本
        // 没数字）时 num 保持 -1。cname 先整段 snprintf(dev+5) 再截到 e-(dev+5)。
        let bytes = dev.as_bytes();
        let mut end = bytes.len();
        while end > 0 && bytes[end - 1].is_ascii_digit() {
            end -= 1;
        }
        if end < bytes.len() {
            // strtoul() 到 int 的截断，溢出时上游拿到负数再被 num < 0 拦下。
            num = dev[end..]
                .parse::<u64>()
                .map(|value| value as i32)
                .unwrap_or(-1);
        }
        let stem = dev[5..].chars().take(MD_NAME_MAX - 1).collect::<String>();
        let stem = stem.chars().take(end - 5).collect::<String>();
        if num < 0 || (stem != "md" && stem != "md_d") {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: {dev} is an invalid name for an md device.  Try /dev/md/{}\n",
                    &dev[5..]
                ),
            });
        }
        // 重建一遍 mdopen.c:218 的 sprintf(cname, "%s%d", use_mdp?"d":"", num)。
        use_mdp = Some(stem == "md_d");
        format!("{}{num}", if stem == "md_d" { "d" } else { "" })
    } else {
        // mdopen.c:219-220：相对名（“home”）原样 strcpy 进 “/dev/md/” 后面。
        dev.to_string()
    };
    if cname.contains('/') {
        return Err(invalid("."));
    }
    if cname.is_empty() {
        return Err(invalid(" (empty!)."));
    }
    if num < 0 {
        // mdopen.c:233-251：cname 形如 “N” 或 “dN” 时从中反推次设备号（strtoul 要求
        // *ep == 0，也就是整串都是数字），否则 num 回到 -1 且 use_mdp 保持未决定。
        let sp = cname.strip_prefix('d').unwrap_or(&cname);
        let parsed = (!sp.is_empty() && sp.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| sp.parse::<u64>().ok().map(|value| value as i32))
            .flatten();
        match parsed {
            Some(value) if value >= 0 => {
                num = value;
                use_mdp = Some(cname.starts_with('d'));
            }
            _ => num = -1,
        }
    }
    Ok((cname, num, use_mdp))
}

fn mddev_naming(
    dev: &str,
    name: Option<&str>,
    autof: i32,
    trustworthy: i32,
    busy: &BTreeSet<String>,
) -> Result<MddevNaming> {
    let (cname, num, use_mdp) = mddev_dev_parts(dev)?;
    mddev_naming_tail(dev, cname, num, use_mdp, name, autof, trustworthy, busy)
}

/// mdopen.c:184-290 里只跟 name/autof/trustworthy 有关的那一段，create/build 与 `-I`
/// 共用。`cname`/`num`/`use_mdp` 是 `mddev_dev_parts()` 的结果；`-I` 走到
/// create_mddev(dev==NULL) 时上游整段跳过 mdopen.c:195-251，对应传空 cname、-1 与 None。
/// `dev` 只用于那句 container pr_err（NULL 时 glibc 打成 "(null)"）。
fn mddev_naming_tail(
    dev: &str,
    cname: String,
    mut num: i32,
    mut use_mdp: Option<bool>,
    name: Option<&str>,
    autof: i32,
    trustworthy: i32,
    busy: &BTreeSet<String>,
) -> Result<MddevNaming> {
    // mdopen.c:186-190：没给 --auto 时取 CREATE 行的 autof；高位是分区个数，低三位是
    // 命名方式（3=md、4/6=mdp）。
    let autof = if autof == 0 {
        conf_createinfo().autof
    } else {
        autof
    };
    let parts = autof >> 3;
    let autof = autof & 7;
    // mdopen.c:256-257：空串当没给。
    let name = name.filter(|value| !value.is_empty());
    if let Some(name) = name {
        if trustworthy == TRUSTWORTHY_METADATA && use_mdp == Some(true) {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: {dev} is not allowed for a {name} container. Consider /dev/md{num}.\n"
                ),
            });
        }
        if trustworthy == TRUSTWORTHY_METADATA {
            use_mdp = Some(false);
        }
    }
    let use_mdp = use_mdp.unwrap_or(autof == 4 || autof == 6);
    if num < 0 && trustworthy == TRUSTWORTHY_LOCAL {
        // mdopen.c:270-290：--name 是（可带 /dev/、md 前缀与一个 / 的）纯数字，且那台
        // 不忙时，这个数字就是 preferred minor。
        if let Some(mut text) = name {
            if let Some(rest) = text.strip_prefix("/dev/") {
                text = rest;
            }
            if let Some(rest) = text.strip_prefix("md") {
                text = rest;
            }
            if let Some(rest) = text.strip_prefix('/') {
                text = rest;
            }
            let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
            if let Some(value) = digits
                .then(|| text.parse::<u64>().ok().map(|value| value as i32))
                .flatten()
            {
                let devnm = format!("md{}{}", if use_mdp { "_d" } else { "" }, value);
                if !busy.contains(&devnm) {
                    num = value;
                }
            }
        }
    }
    Ok(MddevNaming {
        cname,
        num,
        use_mdp,
        parts,
    })
}

/// mdopen.c:292-331：`-I` 走到 `create_mddev(NULL, name_to_use, ...)` 时，`/dev/md/` 后面
/// 那个名字完全来自超级块的 set_name（0.90 是 getinfo_super0 的 `sprintf("%d", md_minor)`）。
/// dev 非空时 cname 早被命令行拼写占住，那一段整个跳过，所以只有 devless 分支可达。
/// `map` 是调用方手里那份（Incremental.c:263 已锁）；上游在块内另读一份（mdopen.c:297
/// `struct map_ent *map = NULL`），内容与实际文件一致，差别只是它标的 bad 位随临时表丢掉。
fn mddev_naming_devless(
    name: &str,
    trustworthy: i32,
    autof: i32,
    map: &[MapEntry],
    busy: &BTreeSet<String>,
) -> Result<MddevNaming> {
    let Some(name) = (!name.is_empty()).then_some(name) else {
        // mdopen.c:292 的 `cname[0] == 0 && name`：超级块没名字时不进那一段，cname 留空。
        return mddev_naming_tail(
            "(null)",
            String::new(),
            -1,
            None,
            None,
            autof,
            trustworthy,
            busy,
        );
    };
    let mut naming = mddev_naming_tail(
        "(null)",
        String::new(),
        -1,
        None,
        Some(name),
        autof,
        trustworthy,
        busy,
    )?;
    // mdopen.c:302-314：strncpy 只截 200 个字节（不是 MD_NAME_MAX），再把 ‘/’ 换成 ‘-’、
    // 空格/tab 换成 ‘_’。名字里出现非 ASCII 时上游按字节截断，候选用 lossy 收敛成合法
    // UTF-8（map/超级块里的 set_name 实际都是 ASCII）。
    let mut cname: Vec<u8> = name.as_bytes().iter().copied().take(200).collect();
    for byte in cname.iter_mut() {
        match byte {
            b'/' => *byte = b'-',
            b' ' | b'\t' => *byte = b'_',
            _ => {}
        }
    }
    let mut cname = String::from_utf8_lossy(&cname).into_owned();
    let mut conflict = true;
    // mdopen.c:316-320：LOCAL、或带 “host:” 前缀的 FOREIGN 才先用裸名试一次（裸名没人
    // 占就算不冲突）。
    if trustworthy == TRUSTWORTHY_LOCAL
        || (trustworthy == TRUSTWORTHY_FOREIGN && cname.contains(':'))
    {
        conflict = map_by_name(map, &cname, busy).is_some();
    }
    // mdopen.c:321-331：冲突就从 unum=0 起加后缀。METADATA 且裸名末位不是数字时加
    // “%d”，其余一律 “_%d”；`cname[cnlen-1]` 看的是裸名的最后一位，循环里不再变。
    let cnlen = cname.len();
    let plain_digit = cname.as_bytes().last().is_some_and(u8::is_ascii_digit);
    let mut unum = 0;
    while conflict {
        cname.truncate(cnlen);
        if trustworthy == TRUSTWORTHY_METADATA && !plain_digit {
            let _ = write!(cname, "{unum}");
        } else {
            let _ = write!(cname, "_{unum}");
        }
        unum += 1;
        conflict = map_by_name(map, &cname, busy).is_some();
    }
    naming.cname = cname;
    Ok(naming)
}

/// mdopen.c:377-382 的 chosen 初值：绝对路径的命令行设备名原样用，相对名就是
/// “/dev/md/”+cname（create/build 的 cname 必非空，`strcpy(chosen, devname)` 那支不可达）。
fn mddev_chosen(dev: &str, cname: &str) -> String {
    if dev.starts_with('/') {
        return dev.to_string();
    }
    format!("{DEV_MD_DIR}{cname}")
}

/// 同一个初值，但允许 `dev == NULL`——`Incremental.c:298` 的
/// `create_mddev(match ? match->devname : NULL, ...)` 就是这么调的。此时没有
/// “chosen = dev 原拼写” 那一支，剩下的取值要等 devnm 选定后由 mdopen.c:381-382 补
/// （超级块里没写名字时 chosen 直接是节点路径）。
fn mddev_chosen_init(dev: Option<&str>, cname: &str) -> String {
    match dev {
        Some(dev) => mddev_chosen(dev, cname),
        None => format!("{DEV_MD_DIR}{cname}"),
    }
}

/// `mddev_open()` 里 devnm 那一段（mdopen.c:336-373）的纯读预推版：有数字就一律
/// `md<N>`（use_mdp 在这一步被忽略），否则 CREATE names=yes 时用 `md_<cname>`，两者都不
/// 成立才是 find_free_devnm。create 的超级块名要等 chosen（Create.c:1104-1126），而
/// `--test` 干跑又必须排在有内核副作用的 mddev_open 之前，所以这里先算一份。
/// 与 mddev_open 的差别只在 “create_named_array 打不进（sysfs 里已有同名空壳）” 时上游
/// 会回退到 find_free_devnm / md_d<N>，那种边角场景的展示名允许不同。
fn mddev_preferred_devnm(naming: &MddevNaming, busy: &BTreeSet<String>) -> Result<String> {
    if naming.num >= 0 {
        return Ok(format!("md{}", naming.num));
    }
    if !naming.cname.is_empty() && conf_createinfo().names {
        return Ok(format!("md_{}", naming.cname));
    }
    find_free_devnm(naming.use_mdp, busy)
}

/// chosen 的最终取值：mdopen.c:379-382 的初值再叠上 mdopen.c:427-439 的 exists-ignoring
/// 改写。只有 !udev 且命令行是相对名（chosen = /dev/md/<cname>）时才可能改写：那个名字
/// 已被非符号链接（或指向别处的链接）占用就打一行 “exists - ignoring” 并把 chosen 换回
/// 节点路径（VM g65 d3：/dev/md/keep 是普通文件 → 消息用 /dev/md127，keep 原样留着）。
fn mddev_predict_chosen(dev: &str, naming: &MddevNaming, preferred: &str) -> String {
    let chosen = mddev_chosen(dev, &naming.cname);
    if udev_is_available() || dev.starts_with('/') {
        return chosen;
    }
    let devname = format!("/dev/{preferred}");
    if chosen == devname {
        return chosen;
    }
    if let Ok(metadata) = fs::symlink_metadata(&chosen) {
        let linked = metadata.file_type().is_symlink()
            && fs::read_link(&chosen).is_ok_and(|target| target == Path::new(&devname));
        if !linked {
            return devname;
        }
    }
    chosen
}

/// udev.c:161 的 `static char *unblock_path`：上游只有一个槽位，第二次 `udev_block()`
/// 直接覆盖前一个路径（前一个文件就不再被 unlink）。兼容入口一条命令一个进程，锁
/// 只为满足静态可变的要求。
static UDEV_UNBLOCK_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn udev_unblock_slot() -> std::sync::MutexGuard<'static, Option<PathBuf>> {
    UDEV_UNBLOCK_PATH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// udev.c:165-183 `udev_block()`：在 `<dir>/creating-<devnm>` 上 `open(O_CREAT|O_RDWR, 0600)`
/// 留一个空文件，让 `udev-md-raid-creating.rules` 把刚建起来的阵列标成
/// `SYSTEMD_READY="0"`，等 mdadm 收尾后再由 udev examine。它跟 libudev 无关（不在
/// `#if HAVE_LIBUDEV` 里），所以候选无需 udev 也能复刻。**只有 `--create` 会阻塞**：
/// `create_mddev()` 的 `block_udev` 在 Build.c:78、Assemble.c:1572、Incremental.c:298/1576
/// 全都传 0，只有 Create.c:1018 传 1。
/// 打不开时上游连打两句 `pr_err` 并让 create_mddev 直接 `return -1`（第二句是
/// `strerror(errno): <path>`），此时不记 unblock 槽位。
fn udev_block_in(dir: &Path, devnm: &str) -> std::result::Result<(), String> {
    let path = dir.join(format!("creating-{devnm}"));
    let created = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .open(&path);
    if let Err(error) = created {
        return Err(format!(
            "mdadm: Cannot block udev, error creating blocking file.\nmdadm: {}: {}\n",
            strerror(&error),
            path.display()
        ));
    }
    *udev_unblock_slot() = Some(path);
    Ok(())
}

fn udev_block(devnm: &str) -> std::result::Result<(), String> {
    udev_block_in(Path::new(MDMON_DIR), devnm)
}

/// mdopen.c:173-174：`create_mddev()` 一进就是 `if (!udev_is_available()) block_udev = 0;`，
/// 所以没有 udev 在跑的机器（含 MDADM_NO_UDEV=1）一个阻塞文件都不会建。阻塞点
/// 本身（mdopen.c:339/348/372）只在 `block_udev` 为真时才跑，与调用方传的
/// `block_udev`（只有 Create.c:1018 是 1）取与。
fn udev_block_for(block_udev: bool, devnm: &str) -> std::result::Result<(), String> {
    if block_udev {
        udev_block(devnm)
    } else {
        Ok(())
    }
}

/// udev.c:188-193 `udev_unblock()`：unlink 最后一次 block 的路径并清空槽位。上游只在三处
/// 调用——Create.c:1027-1033 的 “Array name ... is in use already.”、Create.c:1321-1325 的
/// 正常出口、Create.c:1329-1331 的 `abort:`（仅启动阶段 Create.c:1278/1288/1303 失败会
/// 到这里）；而 `goto abort_locked` 的十二条路径（含 Create.c:1040 的
/// “another array by this name is already running.”、超级块写入、SET_BITMAP_FILE、
/// add_disks）都不删，于是失败的 `--create` 会把 `creating-<devnm>` 留在 /run/mdadm 下。
/// 这是可观察状态，候选照搬而不是顺手清理。
fn udev_unblock() {
    if let Some(path) = udev_unblock_slot().take() {
        let _ = fs::remove_file(path);
    }
}

/// mdopen.c:336-451 的副作用部分：要 devnm（写 new_array，失败后回退 find_free_devnm
/// 或报 already-in-use）、建 /dev 节点与 chosen 链接、按 open_dev_excl() 独占打开阵列。
/// 每一处 pr_err 都按发生顺序攒在 `notes` 里，出错时由调用方接到错误文本前面。
struct MddevArray {
    devnm: String,
    chosen: String,
    notes: String,
    file: Option<File>,
    error: Option<RaidError>,
}

impl MddevArray {
    fn fail(&mut self, note: impl Into<String>) {
        self.notes.push_str(&note.into());
        self.error.get_or_insert(RaidError::Command {
            code: 1,
            stderr: String::new(),
        });
    }
}

/// mdopen.c:336-451 + Create.c:1027-1041 的完整一遍。Build.c:78 传的 name 是 NULL，
/// Create.c:1018 传 ident->name，差别只在 preferred-minor 那一支能不能走。
/// Create.c:1018/Build.c:78/Assemble.c:1572/Incremental.c:298 的 create_mddev()。
/// `block_udev` 跟上游同名参数一致：五个调用点里只有 Create 传 1，其它（build/assemble/
/// incremental）一律 0，所以那些入口一个阻塞文件都不会建。
/// `create_gates` 是 Create.c:1027-1034 那个 “Array name ... is in use already.”：它在
/// create_mddev() **之外**，`grep is in use already *.c` 只有 Create.c 一处命中，所以
/// build/assemble/incremental 三个入口都不能走（-I 撞名时上游直接往下建阵列）。
/// `dev` 为 None 时按 mdopen.c:195 整段跳过语法门，并让 381-382 把空 cname 的 chosen
/// 换成节点路径。
fn mddev_open(
    dev: Option<&str>,
    naming: &MddevNaming,
    block_udev: bool,
    create_gates: bool,
) -> MddevArray {
    let mut array = MddevArray {
        devnm: String::new(),
        chosen: mddev_chosen_init(dev, &naming.cname),
        notes: String::new(),
        file: None,
        error: None,
    };
    let busy = mdstat_devnms();
    // mdopen.c:173-174：`if (!udev_is_available()) block_udev = 0;`——udev 不在位时
    // 三个阻塞点全不跑。
    let block_udev = block_udev && udev_is_available();
    // mdopen.c:337-345：`cname` 是指针，判空的是它指向的内容。create/build 走过
    // mddev_dev_parts 的 “(empty!)” 门，所以那里等价于非空；-I 的 devless 分支里超级块
    // 没名字时 cname 是空串，上游照样会试内核名 “md_”（写 new_array 失败后再回退）。
    if naming.num < 0 && conf_createinfo().names {
        array.devnm = format!("md_{}", naming.cname);
        if let Err(text) = udev_block_for(block_udev, &array.devnm) {
            // mdopen.c:339-340：阻塞文件建不出来就直接 return -1，两句 pr_err 已经是全部输出。
            array.fail(text);
            return array;
        }
        if !create_named_array(&array.devnm) {
            array.notes.push_str(&new_array_fallback_note(&array.devnm));
            array.devnm.clear();
            udev_unblock();
        }
    }
    // mdopen.c:346-354：有数字就一律是 md<N>，use_mdp 在这一步被整个忽略（VM g65 d6：
    // --create /dev/md_d1 拿到的是 devnm md1，chosen 才是 /dev/md_d1）。
    if naming.num >= 0 {
        array.devnm = format!("md{}", naming.num);
        if let Err(text) = udev_block_for(block_udev, &array.devnm) {
            array.fail(text);
            return array;
        }
        if !create_named_array(&array.devnm) {
            array.notes.push_str(&new_array_fallback_note(&array.devnm));
            array.devnm.clear();
            udev_unblock();
        }
    }
    if array.devnm.is_empty() {
        if naming.num < 0 {
            // mdopen.c:356-363：彻底没有数字可用时才去挑一个空闲编号。
            match find_free_devnm(naming.use_mdp, &busy) {
                Ok(devnm) => array.devnm = devnm,
                Err(error) => {
                    array.error = Some(error);
                    return array;
                }
            }
        } else {
            // mdopen.c:364-371：new_array 打不进但 mdstat 里已经有那台，报的是命令行
            // 原拼写 dev，不是 devnm。-I 的 devless 分支里 dev 是 NULL，glibc 的 %s 把
            // 它打成 “(null)”，候选照搬这一句可观察输出。
            array.devnm = format!("md{}{}", if naming.use_mdp { "_d" } else { "" }, naming.num);
            if busy.contains(&array.devnm) {
                array.fail(format!(
                    "mdadm: {} is already in use.\n",
                    dev.unwrap_or("(null)")
                ));
                return array;
            }
        }
        // mdopen.c:372-373：这一次才是拿到 devnm 后的固定阻塞点，阻塞失败直接 return -1，
        // 建阵列本身的失败（下面 create_named_array 的回退提示）不参与判定。
        if let Err(text) = udev_block_for(block_udev, &array.devnm) {
            array.fail(text);
            return array;
        }
        // mdopen.c:374：这一次的结果不参与判定，但失败照样打提示。
        if !create_named_array(&array.devnm) {
            array.notes.push_str(&new_array_fallback_note(&array.devnm));
        }
    }
    // mdopen.c:379-382：dev==NULL 没有 “chosen = dev” 那一支，cname 仍是空串时
    // chosen 取 /dev/<devnm>（有 cname 时 chosen 早在 192-193 就指向同一块缓冲，填完
    // cname 自然就是 /dev/md/<cname>）。
    if dev.is_none() && naming.cname.is_empty() {
        array.chosen = format!("/dev/{}", array.devnm);
    }
    let devname = format!("/dev/{}", array.devnm);
    // mdopen.c:388-446：只有 udev 不在位时 mdadm 才自己建节点与符号链接。
    // 上游传的是 char *dev，NULL 只在 423 的 `dev && strcmp(chosen, dev)` 里用到，空串
    // 与它在 “chosen 必带 /dev/ 前缀” 这一点上等价。
    let node = md_node_setup(
        &array.devnm,
        dev.unwrap_or(""),
        &array.chosen,
        naming.use_mdp,
        naming.parts,
        node_permissions(),
    );
    array.notes.push_str(&node.notes.concat());
    array.chosen = node.chosen;
    if let Some(error) = node.error {
        array.error = Some(error);
        return array;
    }
    // Create.c:1027-1034：chosen 落在 /dev/md/ 下、而 map 里已经有个活着的同名条目，
    // 说明这个名字属于另一台阵列（container 或先前建的阵列）。上游在这里 close +
    // map_unlock + udev_unblock 后 return 1，是三个 unblock 点之一。
    if create_gates {
        if let Some(name) = array.chosen.strip_prefix(DEV_MD_DIR) {
            if map_by_name(&map_entries(), name, &busy).is_some() {
                array.fail(format!(
                    "mdadm: Array name {} is in use already.\n",
                    array.chosen
                ));
                udev_unblock();
                return array;
            }
        }
    }
    // mdopen.c:447-451：open_dev_excl 失败只留一句 unexpected failure，Create.c:1019
    // 看到 mdfd<0 就直接退 1，不会 STOP_ARRAY 也不会动 map。
    match open_md_array(&array.devnm) {
        Some(file) => array.file = Some(file),
        None => {
            array.fail(format!("mdadm: unexpected failure opening {devname}\n"));
        }
    }
    array
}

/// mdopen.c:53-66 mddev_busy()：只看 /proc/mdstat 里有没有同名条目。候选每处判定都现读
/// 一次 mdstat，这里把集合拿出来复用。
fn mdstat_devnms() -> BTreeSet<String> {
    mdstat_entries(&mdstat_text()).keys().cloned().collect()
}

/// Create.c:1104-1126：没给 --name 时阵列名取 chosen_name 的 basename，并且只有
/// “/dev/” 直接打头的那一层才剥掉 md / md_ 前缀（`(name - chosen_name) == 5`），所以
/// /dev/md127 → 127、/dev/md_d1 → d1、/dev/md/home → home、/dev/mdhome → home。
fn array_name_from_chosen(chosen: &str) -> &str {
    let Some(slash) = chosen.rfind('/') else {
        return chosen;
    };
    let name = &chosen[slash + 1..];
    // name - chosen_name == 5 就是 basename 紧跟在 “/dev/” 之后。
    if slash != 4 || !chosen.starts_with("/dev/") {
        return name;
    }
    if name.starts_with("md_") && name.chars().count() > 3 {
        return &name[3..];
    }
    if name.starts_with("md") && name.len() > 2 && name.as_bytes()[2].is_ascii_digit() {
        return &name[2..];
    }
    name
}

/// 上游 mdadm.c:1047 ASSEMBLE 专用的 -b/--bitmap 处理：那个阶段的 pr_err（“no need to
/// specify --bitmap …” 与 “cannot open bitmap file …”）已经在 cli.rs 的
/// validate_option_value 里复刻，这里只负责把打开成功的句柄当成 ident.bitmap_fd 交给
/// start_array() 的 SET_BITMAP_FILE。
fn assemble_bitmap_note(command: &MdCommand) -> Result<(String, Option<File>)> {
    let Some(bitmap) = command.option("--bitmap") else {
        return Ok((String::new(), None));
    };
    if matches!(bitmap, "internal" | "clustered") {
        return Ok((String::new(), None));
    }
    match OpenOptions::new().read(true).write(true).open(bitmap) {
        Ok(file) => Ok((String::new(), Some(file))),
        Err(error) => Err(RaidError::Command {
            code: 2,
            stderr: format!(
                "mdadm: cannot open bitmap file {bitmap}: {}\n",
                os_error_text(&error)
            ),
        }),
    }
}

/// super1.c:113 MAX_SB_SIZE 与 super0.c MD_SB_BYTES：两个 supertype 都是按 4K 读头。
const FORCED_SB_BYTES: usize = 4096;

/// 上游 `-e/--metadata` 指定的强制布局：super1.c:match_metadata_desc1 只认
/// 1.0/1.1/1.2（含 1.00/1.01/1.02 与 default），super0.c:match_metadata_desc0 只认
/// 0/0.90/0.91/0.9/0.swap；其它拼写（imsm/ddf/no）候选没有对应实现，退回 guess_super 的判定。
#[derive(Clone, Copy)]
enum ForcedLayout {
    /// 1.x 的 minor_version；-1 是 `-e 1`，按 0→1→2 逐个试。
    Super1(i32),
    /// 0.x 的 minor_version：9 是 `-e 0.9`/`0.swap`（先换字节序），90/91 是原序。
    Super0(i32),
}

/// 上游 load_super0()/load_super1() 的三态返回：读到、设备级失败（不再试其它
/// 偏移/supertype）、这个布局不匹配（继续试下一个）。
enum SuperLoad {
    Found,
    Stop,
    Try,
}

fn forced_metadata_layout(metadata: &str) -> Option<ForcedLayout> {
    // match_metadata_desc0() 的 `while (arg[0]=='0' && arg[1]=='0') arg++`：每次只吃
    // 掉一个 0，所以 “00.90” 会变成 “0.90” 而不是 “.90”。
    let mut normalized = metadata;
    while let Some(rest) = normalized.strip_prefix('0') {
        if !rest.starts_with('0') {
            break;
        }
        normalized = rest;
    }
    // 空串是 non_persistent（super0.c:1121 的 strcmp(arg,"")），按 0.90 处理。
    if matches!(normalized, "0" | "0.90" | "" | "0.91") {
        let minor = if normalized == "0.91" { 91 } else { 90 };
        return Some(ForcedLayout::Super0(minor));
    }
    if matches!(normalized, "0.swap" | "0.9") {
        return Some(ForcedLayout::Super0(9));
    }
    // match_metadata_desc1() 跳过前导 0（“--detail 生成的 01.2 也能用”）后逐个 strcmp。
    match metadata.trim_start_matches('0') {
        "1.0" | "1.00" => Some(ForcedLayout::Super1(0)),
        "1.1" | "1.01" => Some(ForcedLayout::Super1(1)),
        "1.2" | "1.02" | "default" => Some(ForcedLayout::Super1(2)),
        "1" => Some(ForcedLayout::Super1(-1)),
        _ => None,
    }
}

/// util.c:1370 get_dev_size()：普通文件用 st_size，块设备用 BLKGETSIZE64；候选的
/// block_size_sectors() 只服务块设备，所以这里先按普通文件分叉。
fn dev_size_bytes(file: &File, spelling: &str) -> std::result::Result<u64, String> {
    let metadata = file.metadata().map_err(|error| {
        format!(
            "mdadm: Cannot get size of {spelling}: {}\n",
            os_error_text(&error)
        )
    })?;
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    match block_size_sectors(file) {
        Ok(sectors) => Ok(sectors * 512),
        Err(RaidError::Io(error)) => Err(format!(
            "mdadm: Cannot get size of {spelling}: {}\n",
            os_error_text(&error)
        )),
        Err(error) => Err(format!("mdadm: Cannot get size of {spelling}: {error}\n")),
    }
}

/// super1.c:2243-2360 load_super1() 的单个偏移。`sectors` 是设备扇区数（上游在
/// `dsize >>= 9` 之后才判 <24）。返回的 ctime 只服务 `-e 1` 的“取最新一个”。
fn load_super1_at(
    file: &File,
    spelling: &str,
    minor: i32,
    sectors: u64,
) -> (SuperLoad, Option<u64>, String) {
    let mut lines = String::new();
    if sectors < 24 {
        lines.push_str(&format!(
            "mdadm: {spelling} is too small for md: size is {sectors} sectors.\n"
        ));
        return (SuperLoad::Stop, None, lines);
    }
    // 1.0 在“距末尾至少 8K、不到 12K”的 4K 对齐处，1.1 在盘首，1.2 在 4K。
    let offset = match minor {
        0 => (sectors - 8 * 2) & !(4 * 2 - 1),
        1 => 0,
        2 => 4 * 2,
        _ => return (SuperLoad::Stop, None, lines),
    };
    let buffer = match aligned_read(file, offset * 512, FORCED_SB_BYTES) {
        Ok(buffer) => buffer,
        Err(error) => {
            // 上游把 lseek 与 read 分成两句，候选的对齐读只在 seek 阶段报错。
            lines.push_str(&format!(
                "mdadm: Cannot seek to superblock on {spelling}: {}\n",
                os_error_text(&error)
            ));
            return (SuperLoad::Stop, None, lines);
        }
    };
    if buffer.len() < FORCED_SB_BYTES {
        lines.push_str(&format!("mdadm: Cannot read superblock on {spelling}\n"));
        return (SuperLoad::Stop, None, lines);
    }
    let magic = u32::from_le_bytes(buffer[0..4].try_into().unwrap());
    if magic != MD_SB_MAGIC {
        lines.push_str(&format!(
            "mdadm: No super block found on {spelling} (Expected magic {MD_SB_MAGIC:08x}, got {magic:08x})\n"
        ));
        return (SuperLoad::Try, None, lines);
    }
    let major = u32::from_le_bytes(buffer[4..8].try_into().unwrap());
    if major != 1 {
        lines.push_str(&format!(
            "mdadm: Cannot interpret superblock on {spelling} - version is {major}\n"
        ));
        return (SuperLoad::Try, None, lines);
    }
    if u64::from_le_bytes(buffer[144..152].try_into().unwrap()) != offset {
        lines.push_str(&format!(
            "mdadm: No superblock found on {spelling} (super_offset is wrong)\n"
        ));
        return (SuperLoad::Try, None, lines);
    }
    // super1.c:2343-2357 的“设备装不下超级块描述的数据”只在成员盘被缩小时成立，
    // 本后端按已知延后项不复刻。
    let ctime = u64::from_le_bytes(buffer[64..72].try_into().unwrap()) & 0xff_ffff_ffff;
    (SuperLoad::Found, Some(ctime), lines)
}

/// super1.c:2220-2252：`-e 1`（minor -1）按 0→1→2 逐个试、每个失败行都打，命中若干
/// 个时取 ctime 最新的那一个再读一次；全不命中返回 2（“bad, try next”）。
fn load_super1_guess(file: &File, spelling: &str, sectors: u64) -> (SuperLoad, String) {
    let mut lines = String::new();
    let mut best: Option<u64> = None;
    for minor in 0..=2 {
        let (outcome, ctime, one) = load_super1_at(file, spelling, minor, sectors);
        lines.push_str(&one);
        match outcome {
            SuperLoad::Found => {
                if let Some(ctime) = ctime {
                    best = Some(best.map_or(ctime, |current| current.max(ctime)));
                }
            }
            SuperLoad::Stop => return (SuperLoad::Stop, lines),
            SuperLoad::Try => {}
        }
    }
    if best.is_some() {
        (SuperLoad::Found, lines)
    } else {
        (SuperLoad::Try, lines)
    }
}

/// super0.c:1015-1069 load_super0()：容量门比的是字节、文案却写 “sectors”（上游原样），
/// 偏移是 MD_NEW_SIZE_SECTORS(dsize>>9)*512；minor 9 先 super0_swap_endian 再比 magic，
/// 所以打出来的是换序后的值。
fn load_super0_at(file: &File, spelling: &str, minor: i32) -> (SuperLoad, String) {
    let mut lines = String::new();
    let bytes = match dev_size_bytes(file, spelling) {
        Ok(bytes) => bytes,
        Err(message) => {
            lines.push_str(&message);
            return (SuperLoad::Stop, lines);
        }
    };
    if bytes < 128 * 512 {
        lines.push_str(&format!(
            "mdadm: {spelling} is too small for md: size is {bytes} sectors.\n"
        ));
        return (SuperLoad::Stop, lines);
    }
    let sectors = bytes >> 9;
    let offset = if sectors < 128 {
        0
    } else {
        (sectors & !127) - 128
    };
    let buffer = match aligned_read(file, offset * 512, FORCED_SB_BYTES) {
        Ok(buffer) => buffer,
        Err(error) => {
            lines.push_str(&format!(
                "mdadm: Cannot seek to superblock on {spelling}: {}\n",
                os_error_text(&error)
            ));
            return (SuperLoad::Stop, lines);
        }
    };
    if buffer.len() < FORCED_SB_BYTES {
        lines.push_str(&format!("mdadm: Cannot read superblock on {spelling}\n"));
        return (SuperLoad::Stop, lines);
    }
    let mut magic = u32::from_le_bytes(buffer[0..4].try_into().unwrap());
    if minor == 9 {
        magic = magic.swap_bytes();
    }
    if magic != MD_SB_MAGIC {
        lines.push_str(&format!(
            "mdadm: No super block found on {spelling} (Expected magic {MD_SB_MAGIC:08x}, got {magic:08x})\n"
        ));
        return (SuperLoad::Try, lines);
    }
    let mut major = u32::from_le_bytes(buffer[4..8].try_into().unwrap());
    if minor == 9 {
        major = major.swap_bytes();
    }
    if major != 0 {
        lines.push_str(&format!(
            "mdadm: Cannot interpret superblock on {spelling} - version is {major}\n"
        ));
        return (SuperLoad::Try, lines);
    }
    (SuperLoad::Found, lines)
}

/// Examine.c:71-100 与 Assemble.c:281-300 共用的强制布局探测：`devname` 只影响是否打
/// 那几行 pr_err（上游传 NULL 时一个字符都不打），由调用方决定。
fn forced_super_load(file: &File, spelling: &str, layout: &ForcedLayout) -> (SuperLoad, String) {
    match layout {
        ForcedLayout::Super0(minor) => load_super0_at(file, spelling, *minor),
        ForcedLayout::Super1(-1) => {
            let bytes = match dev_size_bytes(file, spelling) {
                Ok(bytes) => bytes,
                Err(message) => return (SuperLoad::Stop, message),
            };
            load_super1_guess(file, spelling, bytes >> 9)
        }
        ForcedLayout::Super1(minor) => {
            let bytes = match dev_size_bytes(file, spelling) {
                Ok(bytes) => bytes,
                Err(message) => return (SuperLoad::Stop, message),
            };
            let (outcome, _, lines) = load_super1_at(file, spelling, *minor, bytes >> 9);
            (outcome, lines)
        }
    }
}

/// 上游 select_devices()（Assemble.c:245-352）对单个显式成员盘的探测顺序：
/// dev_open（util.c:1076，flags 里带 O_DIRECT）→ fstat_is_blkdev（util.c:685）→
/// guess_super()/load_super()。返回 (是否可用, 需要打印的行)；`report` 就是
/// Assemble.c:205 的 report_mismatch，false 时一个字符都不打，只把盘标记成 used=2。
/// `layout` 是上游的 `tst = dup_super(st)`（Assemble.c:256）：命令行给了 -e，或者这一轮
/// 已经收下一块盘定了 st，后面的盘就只试那一种布局。
fn probe_assemble_member(
    spelling: &str,
    path: &Path,
    layout: Option<&ForcedLayout>,
    report: bool,
) -> (bool, String) {
    let mut lines = String::new();
    // util.c:1086 dev_open() 无条件 `flags |= O_DIRECT`，所以 /dev/zero 这类字符设备在
    // 打开这一步就是 EINVAL，轮不到后面的 “is not a block device.”。
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) => {
            if report {
                lines.push_str(&format!(
                    "mdadm: cannot open device {spelling}: {}\n",
                    os_error_text(&error)
                ));
            }
            return (false, lines);
        }
    };
    let Ok(metadata) = file.metadata() else {
        if report {
            lines.push_str(&format!(
                "mdadm: fstat failed for {spelling}: {}\n",
                std::io::Error::last_os_error()
            ));
        }
        return (false, lines);
    };
    if !metadata.file_type().is_block_device() {
        if report {
            lines.push_str(&format!("mdadm: {spelling} is not a block device.\n"));
        }
        return (false, lines);
    }
    let Some(layout) = layout else {
        // 没锁布局时上游走 guess_super()：挨个 supertype 试 magic，全都不认才打
        // “no recogniseable superblock”（Assemble.c:291）。
        if Superblock::read(path).is_ok() || Super0::read(path).is_ok() {
            return (true, lines);
        }
        if report {
            lines.push_str(&format!(
                "mdadm: no recogniseable superblock on {spelling}\n"
            ));
        }
        return (false, lines);
    };
    // super1.c:2208 load_super1()/super0.c:999 load_super0()：容量→偏移→读 4K→
    // magic/major/super_offset。不匹配只把这块盘标成 used=2。load_super() 返回非 0 时
    // 上游才补一句 “no RAID superblock on %s”（Assemble.c:293-300），成功时那句
    // 关于 magic 的 pr_err 也不会出现。
    let (outcome, detail) = forced_super_load(&file, spelling, layout);
    if report {
        lines.push_str(&detail);
        if !matches!(outcome, SuperLoad::Found) {
            lines.push_str(&format!("mdadm: no RAID superblock on {spelling}\n"));
        }
    }
    (matches!(outcome, SuperLoad::Found), lines)
}

/// 上游 ident_matches()（Assemble.c:134-191）里候选能复刻的三条：uuid、name、
/// super-minor。返回 Some(文案) 表示这块成员盘被 ident 拒了——上游只是 `goto loop`
/// 忽略它，不走 “has no superblock - assembly aborted”。`md_minor` 是 getinfo_super*
/// 交回的 array.md_minor：1.x 固定 -1（super1.c:990），0.90 是超级块里的真实值。
fn ident_member_mismatch(
    command: &MdCommand,
    spelling: &str,
    superblock: &Superblock,
    md_minor: i32,
) -> Option<String> {
    // Assemble.c:141/148：--update=uuid/--update=name 时这两个 ident 条件整个跳过—
    // 命令行给的 --uuid/--name 是“要写进去的新值”，不是过滤器。super-minor/level/
    // raid_disks/member 没有这一例外。
    let update = command.option("--update").unwrap_or_default();
    if let Some(value) = command.option("--uuid") {
        // Assemble.c:142-143 还有一条例外：盘上 uuid 全 0 时不算“wrong uuid”。
        if update != "uuid"
            && superblock.array_uuid != [0u8; 16]
            && parse_uuid(value).is_ok_and(|uuid| !same_uuid_text(superblock, &uuid))
        {
            return Some(format!("mdadm: {spelling} has wrong uuid.\n"));
        }
    }
    if let Some(name) = command.option("--name") {
        if update != "name" && !name.is_empty() && !upstream_name_matches(&superblock.name, name) {
            return Some(format!("mdadm: {spelling} has wrong name.\n"));
        }
    }
    if let Some(minor) = command
        .option("--super-minor")
        .filter(|value| *value != SUPER_MINOR_UNSET)
    {
        // 1.x 的 array.md_minor 固定 -1（super1.c:990），所以任何 --super-minor
        //（含 dev，mdadm.c:1316 换出来的也是真实 minor）都不匹配；0.90 比的是
        // 超级块里的 md_minor，--super-minor=9 能装配回去。65534 是 mdadm.h:605
        // 的 UnSet，等于没给。
        if minor != md_minor.to_string() {
            return Some(format!("mdadm: {spelling} has wrong super-minor.\n"));
        }
    }
    None
}

/// uuid.c:29-55 same_uuid() 的两条分支（Assemble.c:142、config.c:1278 都是这个调用）：
/// 1.x 在 little-endian 上 `.swapuuid = 1`（super1.c:3021-3023），逐字节按 4 个一组反序
/// 比，等价于“盘上 set_uuid 的字节串 == 文本拼写的字节串”；0.90 的 supertype 没写这一
/// 项、缺省为 0（super0.c），走逐字相等，也就是必须用 `--examine`/`mdadm.conf` 里那套
/// `%08x` 拼写。候选把 0.90 折进 array_uuid 时存的是字的 LE 字节（sysfs 的 md/uuid 和
/// map 行都要求这个形状，见 Super0::uuid_bytes），所以文本要先按组反过来才对得上。
fn same_uuid_text(superblock: &Superblock, parsed: &[u8; 16]) -> bool {
    if superblock.major_version != 0 {
        return &superblock.array_uuid == parsed;
    }
    superblock
        .array_uuid
        .chunks_exact(4)
        .zip(parsed.chunks_exact(4))
        .all(|(disk, text)| {
            u32::from_le_bytes(disk.try_into().unwrap())
                == u32::from_be_bytes(text.try_into().unwrap())
        })
}

/// Assemble.c:83 name_matches()：整串相等，或者 found 带 `host:` 前缀且前缀被接受
/// （`any:`、HOMEHOST=any、或前缀就是本机 homehost）时再比后半段。
fn upstream_name_matches(found: &str, required: &str) -> bool {
    if found == required {
        return true;
    }
    let Some((prefix, tail)) = found.split_once(':') else {
        return false;
    };
    // Assemble.c:95-101 的四个接受条件：`any:` 前缀、homehost 本身是 any、
    // require_homehost 被关掉（--homehost=<ignore> / HOMEHOST=<ignore>）、前缀与
    // homehost 等长同值；任一成立后还要后半段与 required 完全相等。
    let host = home_host();
    let home_ok = prefix == "any"
        || host.name.as_deref() == Some("any")
        || !host.require
        || host.name.as_deref() == Some(prefix);
    home_ok && tail == required
}

/// maps.c:171-197 的 update_options 里在 1.x 上真有分支的取值（super1.c:1212-1616 那个
/// switch，`byteorder` 不经过 update_super，所以不在这里）。其余取值要么两边都不认
/// （照抄上游的 not-understood），要么候选还没接（报真实缺口）。
fn native_assemble_update(value: &str) -> Option<AssembleUpdate> {
    Some(match value {
        "name" => AssembleUpdate::Name,
        "homehost" => AssembleUpdate::Homehost,
        "uuid" => AssembleUpdate::Uuid,
        "resync" => AssembleUpdate::Resync,
        "no-bitmap" => AssembleUpdate::NoBitmap,
        "devicesize" => AssembleUpdate::DeviceSize,
        "bbl" => AssembleUpdate::Bbl,
        "no-bbl" => AssembleUpdate::NoBbl,
        "force-no-bbl" => AssembleUpdate::ForceNoBbl,
        "ppl" => AssembleUpdate::Ppl,
        "no-ppl" => AssembleUpdate::NoPpl,
        "layout-original" => AssembleUpdate::LayoutOriginal,
        "layout-alternate" => AssembleUpdate::LayoutAlternate,
        "layout-unspecified" => AssembleUpdate::LayoutUnspecified,
        // super1.c:1497-1578。带 --invalid-backup 时 Assemble.c:700-705 换成
        // UOPT_SPEC_REVERT_RESHAPE_NOBACKUP，由 update_member_super1 挑那一支。
        "revert-reshape" => AssembleUpdate::RevertReshape,
        _ => return None,
    })
}

/// super0.c:516-735 那个 switch 里候选已接的取值。`homehost` 在 super0.c:506-514 被换算
/// 成一次 uuid 改写（前两个 set_uuid 取盘上原值、后两个由 homehost 的 sha1 覆盖），所以
/// 与 `uuid` 共用一支。`metadata`（现造一份 1.0 超级块塞进 st->other）和
/// `revert-reshape` 都不在这里，由 update_member_super0 单独分派。
fn native_assemble_update0(value: &str) -> Option<Super0Update> {
    Some(match value {
        "uuid" | "homehost" => Super0Update::Uuid,
        "resync" => Super0Update::Resync,
        "no-bitmap" => Super0Update::NoBitmap,
        "super-minor" => Super0Update::SuperMinor,
        "summaries" => Super0Update::Summaries,
        "sparc2.2" => Super0Update::Sparc22,
        _ => return None,
    })
}

/// load_devices 在成员盘循环外算好、逐台交给 update_super 的那几样
/// （Assemble.c:651-711）。`notes` 是这一过程中已经打出去的 pr_err。
struct AssembleUpdateEnv<'a> {
    /// --update= 后面的原样取值
    value: &'a str,
    /// 命令行给的 --uuid（已走过 parse_uuid）。1.x 直接原样拷进 set_uuid，0.90 按
    /// super0_uuid_words 的规则折成四个字
    explicit_uuid: Option<[u8; 16]>,
    /// 整批成员共用的新 uuid：--update=uuid 没给 --uuid 时 Assemble.c:657-658 随机一个，
    /// 第一台写完才把 ident->uuid_set 置 1
    fresh_uuid: Option<[u8; 16]>,
    homehost: Option<&'a str>,
    /// ident->name，命令行没给 --name 时是空串
    ident_name: &'a str,
    /// fstat(mdfd) 的次设备号（Assemble.c:653/690），--update=name/super-minor 用它
    md_minor: i32,
    /// c->verbose，只影响 update_super0 的两句播报
    verbose: i32,
    /// c->invalid_backup（mdadm.c:2214 OptionInvalidBackup）：Assemble.c:700-705 只有
    /// 它在场时才把 revert-reshape 换成 NOBACKUP 变体。
    invalid_backup: bool,
    notes: Vec<String>,
}

/// 一台成员盘的改写结果，对应 load_devices 里 update_super/write_bitmap 的返值。
enum MemberUpdate {
    /// 已经写回盘上，member.superblock 也刷新了
    Done,
    /// dev_open/load_super 失败（Assemble.c:673-685），“cannot re-read” 那句用调用方的 devname
    Unreadable,
    /// err == -1：除了自带的 pr_err（多数为空），调用方还要补一句 not understood
    NotUnderstood(String),
    /// err 是其它负值：update_super 自己已经 pr_err 过，直接放弃装配
    Aborted(String),
    /// 上游认、候选还没实现：报真实缺口，不能拿上游的 not-understood 文案冒充同样退 1
    Gap,
}

/// Assemble.c:712-718：err==-1 时补的那一句。map_num(update_options, c->update) 打的是
/// --update= 后面的原样取值，tst->ss->name 是 "1.x"（super1.c:3025）或 "0.90"
/// （super0.c:1372）。
fn update_not_understood(value: &str, metadata: &str) -> String {
    format!("mdadm: --update={value} not understood for {metadata} metadata\n")
}

/// 盘上 bitmap_super 的 (sync_size 扇区, chunksize 字节)，load_super1（super1.c:2360-2372）
/// 把它读进超级块缓冲区后 4KiB 处，只有 --update=bbl 算位图占多少扇区会用到。
fn bitmap_super_geometry(file: &File, offset: u64) -> Option<(u64, u32)> {
    let header = aligned_read(file, offset, BITMAP_READ_BYTES).ok()?;
    if header.len() < BITMAP_SUPER_BYTES {
        return None;
    }
    let word = |base: usize| u32::from_le_bytes(header[base..base + 4].try_into().unwrap());
    let quad = |base: usize| u64::from_le_bytes(header[base..base + 8].try_into().unwrap());
    Some((quad(40), word(52)))
}

/// Assemble.c:649-740 的 `if (c->update)` 分支：create_mddev 之后、set_array_info 之前，
/// 逐台 dev_open(O_RDWR|O_EXCL) 重读超级块、update_super、store_super 写回。Err 对应
/// 上游 load_devices 返 -1（devcnt<0 → mdfd=-3 → goto out，rv 停在初值 -1 → 退 1，且
/// 不会补 STOP_ARRAY）；Ok 交回这段过程产生的 pr_err 文本（store_super 写失败不致命）。
/// `md_minor` 是 content->array.md_minor，取自 create_mddev 交回的 mdfd（Assemble.c:653
/// 的 fstat），候选不自己建节点，所以只能从那个 fd 上拿次设备号。mddev 是 load_devices
/// 用的阵列拼写，-v 的 “is identified as a member” 要用它。
fn apply_assemble_update(
    command: &MdCommand,
    members: &mut [AssemblyMember],
    file: &File,
    bitmap: Option<&File>,
    mddev: &str,
) -> std::result::Result<Vec<String>, RaidError> {
    let value = match command.option("--update") {
        Some(value) => value,
        None => return Ok(Vec::new()),
    };
    let mut failed = String::new();
    let host = home_host();
    // content->array.md_minor = minor(stb2.st_rdev)，fstat 的是 create_mddev 拿回来的
    // md 节点（Assemble.c:653/690），--update=name 在没名字时拿它当新名字。
    let md_minor = file
        .metadata()
        .ok()
        .and_then(|metadata| DeviceNumber::from_rdev(metadata.rdev()).ok())
        .map_or(0, |number| number.minor as i32);
    let mut env = AssembleUpdateEnv {
        value,
        // Assemble.c:655-658/726-730：--update=uuid 且没给 --uuid 时先随机一个，第一台写
        // 完才把 ident->uuid_set 置 1，所以整批成员共用同一个新 uuid。
        explicit_uuid: command
            .option("--uuid")
            .and_then(|text| parse_uuid(text).ok()),
        fresh_uuid: None,
        homehost: host.name.as_deref(),
        ident_name: command.option("--name").unwrap_or_default(),
        md_minor,
        verbose: verbosity(command),
        invalid_backup: command.is_flag("--invalid-backup"),
        notes: Vec::new(),
    };
    let mut bitmap_done = false;
    for member in members.iter_mut() {
        let devname = member.path.display().to_string();
        let old_style = member.superblock.major_version == 0;
        let metadata = if old_style { "0.90" } else { "1.x" };
        // Assemble.c:660-666：--update=ppl 碰上 --bitmap=<file> 直接放弃整次装配，
        // 注意它在 dev_open 之前，因此连“cannot re-read”都不会出现。
        if value == "ppl" && bitmap.is_some() {
            failed.push_str("mdadm: PPL is not compatible with bitmap\n");
            break;
        }
        let file = match open_block(&member.path, true) {
            Ok(file) => file,
            Err(_) => {
                failed.push_str(&cannot_reread_metadata(&devname));
                break;
            }
        };
        // 上游先 dev_open + load_super，之后才轮到 update_super/write_bitmap，所以“这个
        // 取值认不认”必须排在重读之后（0.90 的 --update=name 就是先读到超级块再报错）。
        match if old_style {
            update_member_super0(member, &file, &mut env)
        } else {
            update_member_super1(member, &file, &mut env)
        } {
            MemberUpdate::Unreadable => {
                failed.push_str(&cannot_reread_metadata(&devname));
                break;
            }
            MemberUpdate::NotUnderstood(text) => {
                failed.push_str(&text);
                failed.push_str(&update_not_understood(value, metadata));
                break;
            }
            MemberUpdate::Aborted(text) => {
                failed.push_str(&text);
                break;
            }
            MemberUpdate::Gap => {
                // 上游认、候选还没实现：宁可报真实缺口，也不能拿上游的 not-understood
                // 文案伪装成同样退 1。
                return Err(RaidError::Unsupported(format!(
                    "原生后端暂不支持在 {metadata} 元数据上使用 --update={value}"
                )));
            }
            MemberUpdate::Done => {}
        }
        // Assemble.c:731-742：外部位图文件的 uuid 也要跟着改，全批只做一次。它只看
        // c->update == UOPT_UUID，--update=homehost 就算真改了 uuid 也不走这一支。
        if value == "uuid" && bitmap.is_some() && !bitmap_done {
            match bitmap {
                Some(file) if file.write_at(&member.superblock.array_uuid, 8).is_ok() => {
                    bitmap_done = true;
                }
                _ => env
                    .notes
                    .push("mdadm: Could not update uuid on external bitmap.\n".into()),
            }
        }
        // Assemble.c:768-771：确认成员身份的那句播报排在同一台盘的 update 提示之后，
        // slot 是 getinfo_super 交回的 disk.raid_disk（备盘/坏盘就是 -1/-2）。
        if verbosity(command) > 0 {
            env.notes.push(format!(
                "mdadm: {devname} is identified as a member of {mddev}, slot {}.\n",
                member.superblock.role() as i16
            ));
        }
    }
    let notes = std::mem::take(&mut env.notes);
    if !failed.is_empty() {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("{}{failed}", notes.concat()),
        });
    }
    // Assemble.c:1638-1639：--update=byteorder 把 st->minor_version 改成 90，随后为了选
    // chosen_drive 而复读超级块时 load_super1 落进 switch 的 default（super1.c:2290）
    // → 报 RAID superblock has disappeared → goto out（rv 仍是 -1 → 退 1）。此时
    // set_array_info/ADD_NEW_DISK 都还没跑，候选也不能把阵列记进回滚列表。
    if value == "byteorder"
        && members
            .first()
            .is_some_and(|member| member.superblock.major_version != 0)
    {
        if let Some(drive) = byteorder_chosen_drive(members) {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "{}mdadm: RAID superblock has disappeared from {}\n",
                    notes.concat(),
                    drive.path.display()
                ),
            });
        }
    }
    Ok(notes)
}

/// Assemble.c:673-685：dev_open 或 load_super 失败时那一句，用的是 devlist 里原样的
/// 设备名（命令行给什么就是什么）。
fn cannot_reread_metadata(devname: &str) -> String {
    format!("mdadm: cannot re-read metadata from {devname} - aborting\n")
}

/// Assemble.c:1731-1745 选 chosen_drive：best[] 按槽位（偶数槽是主盘）从前往后找，取
/// 第一台 uptodate 且 events 不小于 most_recent 的盘。--update=byteorder 的报错用的
/// 就是这台盘。
fn byteorder_chosen_drive(members: &[AssemblyMember]) -> Option<&AssemblyMember> {
    let raid_disks = members
        .first()
        .map_or(0, |member| member.superblock.assembly_raid_disks());
    members.get(assembly_order(members, raid_disks).chosen?)
}

/// start_array 与 spec-assemble 共用的每盘视图，字段就是 getinfo_super 交回的
/// content->disk（Assemble.c:777 的 devices[j].i = *content）。
#[derive(Clone)]
struct AssemblyDevice {
    index: usize,
    events: u64,
    raid_disk: i32,
    state: i32,
    uptodate: bool,
}

/// Assemble.c:804-856 的 best[]/bestcnt 加 1653-1745 的 uptodate、most_recent、
/// chosen_drive 判定。候选不建模 replacement 位（奇数槽因此永远是空的）和 journal 盘。
struct AssemblyOrder {
    devices: Vec<AssemblyDevice>,
    best: Vec<Option<usize>>,
    bestcnt: usize,
    chosen: Option<usize>,
    /// devices[most_recent].i.events（Assemble.c:780-790 选出来的那块 ACTIVE|SYNC 事件数
    /// 最大的盘），force_array 的 “up to %d” 与抬完的取值都是它。
    top: u64,
}

/// super1.c:1083-1101 / super0.c:437-441 的 getinfo_super：备盘与坏盘的 disk.raid_disk
/// 都是 -1，state 分别是 0 与 FAULTY，在役盘是 ACTIVE|SYNC；writemostly/failfast 从
/// devflags（0.90 是 this_disk.state）并进来。journal 不建模，按备盘处理。
fn assembly_disk_identity(superblock: &Superblock, raid_disks: u32) -> (i32, i32) {
    let role = superblock.role();
    let mut state = 0i32;
    if superblock.devflags & 0x01 != 0 {
        state |= DISK_WRITEMOSTLY;
    }
    if superblock.devflags & 0x02 != 0 {
        state |= DISK_FAILFAST;
    }
    if role == ROLE_FAULTY {
        (-1, state | DISK_FAULTY)
    } else if role >= raid_disks as u16 {
        (-1, state)
    } else {
        (i32::from(role), state | DISK_ACTIVE | DISK_SYNC)
    }
}

fn assembly_order(members: &[AssemblyMember], raid_disks: u32) -> AssemblyOrder {
    let mut devices: Vec<AssemblyDevice> = Vec::with_capacity(members.len());
    // 没有 ACTIVE|SYNC 盘时为 usize::MAX（上游此时会拿 devices[-1] 比较，候选不跟着崩）。
    let mut most_recent = usize::MAX;
    for (index, member) in members.iter().enumerate() {
        let (raid_disk, state) = assembly_disk_identity(&member.superblock, raid_disks);
        let events = member.superblock.events;
        // Assemble.c:780-790：只有 disk.state 掩掉 writemostly/failfast 后正好是
        // ACTIVE|SYNC 的盘才参与 most_recent 竞选。
        if state & !(DISK_WRITEMOSTLY | DISK_FAILFAST) == DISK_ACTIVE | DISK_SYNC
            && (most_recent == usize::MAX || events > devices[most_recent].events)
        {
            most_recent = index;
        }
        devices.push(AssemblyDevice {
            index,
            events,
            raid_disk,
            state,
            uptodate: false,
        });
    }
    // Assemble.c:794-824：best[] 的下标 i 就是槽位，主盘是 raid_disk*2，备盘
    // （raid_disk==-1，含坏盘）从 raid_disks*2 起递增，越界的（i>=10000）不入表。
    let mut best: Vec<Option<usize>> = Vec::new();
    let mut bestcnt = 0usize;
    let mut nextspare = 0usize;
    for device in &devices {
        // journal 盘的 raid_disk（0xfffd）在 assembly_disk_identity 里已经归到 -1，与
        // 上游同走备盘槽（Assemble.c:794-802）。
        let slot = if device.raid_disk + 1 == 0 {
            if nextspare < raid_disks as usize * 2 {
                nextspare = raid_disks as usize * 2;
            }
            let slot = nextspare;
            nextspare += 1;
            slot
        } else {
            let slot = device.raid_disk as usize * 2;
            if slot >= raid_disks as usize * 2 && slot >= nextspare {
                nextspare = slot + 1;
            }
            slot
        };
        if slot >= 10000 {
            continue;
        }
        if slot >= bestcnt {
            bestcnt = slot + 10;
            best.resize(bestcnt, None);
        }
        if best[slot].map_or(true, |old| devices[old].events < device.events) {
            best[slot] = Some(device.index);
        }
    }
    // Assemble.c:1653-1714：不是 ACTIVE 的盘不看事件数（坏盘除外）；ACTIVE 的盘要求
    // events 落在 most_recent 的 [top-1, top] 区间里。devmap 的 “ignoring … reports …
    // as failed” 门需要整张盘表交叉信息，候选没有建模，其余判定逐条对齐。
    let top = if most_recent == usize::MAX {
        0
    } else {
        devices[most_recent].events
    };
    for device in devices.iter_mut() {
        if device.state & DISK_ACTIVE == 0 {
            device.uptodate = device.state & DISK_FAULTY == 0;
            continue;
        }
        device.uptodate = most_recent != usize::MAX
            && device.events.saturating_add(1) >= top
            && device.events <= top;
    }
    let mut slot = 0usize;
    let mut chosen = None;
    while chosen.is_none() && slot < bestcnt {
        if let Some(index) = best[slot] {
            if devices[index].uptodate && devices[index].events >= top {
                chosen = Some(index);
            }
        }
        slot += 2;
    }
    AssemblyOrder {
        devices,
        best,
        bestcnt,
        chosen,
        top,
    }
}

/// Assemble.c:868-1010 force_array()：--force 时反复挑“事件数最大的那块落伍盘”，把它的
/// 超级块事件数抬到 most_recent 写回盘上，直到 enough(level, ..., clean=1, avail) 成立；
/// 抬成功的盘算进 okcnt（Assemble.c:1721 的 `okcnt += force_ok`）。
/// 只动 recovery_start == MaxSector 的盘（Assemble.c:901-922 的 reshape 例外候选不建模，
/// 与 assembly_counts 同一口径）：VM g113 P1 的 raid5 三盘里 D3 带着
/// MD_FEATURE_RECOVERY_OFFSET，整轮只抬了 D2 一块，所以只有一行 forcing；P5 的 raid6 四盘
/// events 全停在 17，Assemble.c:987-1007 的“同批落伍一起抬”就连着抬了 D2/D3/D4 三行。
/// 上游在 open/load/store 三道门上把该盘 events 记 0 后 continue，那块盘下一轮又会被挑中
/// （死循环），候选改成把它从候选名单里摘掉，播报文案仍逐字对齐。
/// 返 (stderr 播报, 被抬成功的盘下标)。
fn force_assembly_events(
    command: &MdCommand,
    order: &AssemblyOrder,
    members: &[AssemblyMember],
    level: i32,
    layout: u32,
    raid_disks: u32,
    slots: &mut Vec<bool>,
) -> (String, Vec<usize>) {
    let verbose = verbosity(command);
    let mut notes = String::new();
    let mut forced = Vec::new();
    let mut uptodate: Vec<bool> = order.devices.iter().map(|device| device.uptodate).collect();
    let mut events: Vec<u64> = order.devices.iter().map(|device| device.events).collect();
    let mut failed = vec![false; order.devices.len()];
    while !enough_slots(level, raid_disks, layout, true, slots) {
        // Assemble.c:893-940：主盘槽（偶数槽）里挑事件数最大的那块落伍盘。
        let mut candidate = None;
        let mut slot = 0usize;
        while slot < raid_disks as usize * 2 && slot < order.bestcnt {
            let Some(index) = order.best[slot] else {
                slot += 2;
                continue;
            };
            if uptodate[index]
                || failed[index]
                || members[index].superblock.recovery_start() != MAX_SECTOR
            {
                slot += 2;
                continue;
            }
            if candidate.map_or(true, |old: usize| events[old] < events[index]) {
                candidate = Some(index);
            }
            slot += 2;
        }
        let Some(first) = candidate else { break };
        let current_events = events[first];
        let mut target = first;
        loop {
            if verbose >= 0 {
                let _ = write!(
                    notes,
                    "mdadm: forcing event count in {}({}) from {} up to {}\n",
                    members[target].path.display(),
                    order.devices[target].raid_disk,
                    events[target] as i32,
                    order.top as i32,
                );
            }
            if let Err(note) = force_member_events(&members[target], order.top) {
                notes.push_str(&note);
                failed[target] = true;
                break;
            }
            events[target] = order.top;
            uptodate[target] = true;
            forced.push(target);
            // 上游写的是 avail[chosen_drive]（设备下标，越界也照写），意图是填上这块盘的
            // raid 槽位，候选按意图取槽位。
            let role = order.devices[target].raid_disk;
            if role >= 0 && (role as usize) < slots.len() {
                slots[role as usize] = true;
            }
            // Assemble.c:987-1007：同一批落伍（事件数与原 chosen 相同）的盘顺带一起抬。
            let mut next = None;
            let mut slot = 0usize;
            while slot < raid_disks as usize * 2 && slot < order.bestcnt {
                let Some(index) = order.best[slot] else {
                    slot += 2;
                    continue;
                };
                if !uptodate[index]
                    && !failed[index]
                    && members[index].superblock.recovery_start() == MAX_SECTOR
                    && events[index] == current_events
                {
                    next = Some(index);
                    break;
                }
                slot += 2;
            }
            match next {
                Some(index) => target = index,
                None => break,
            }
        }
    }
    (notes, forced)
}

/// Assemble.c:951-981：dev_open(O_RDWR|O_EXCL) → load_super → update_super(FORCE_ONE) →
/// store_super 四步，三道失败门各有各的文案，写盘那句没有句号（与 load_devices 里
/// Assemble.c:731 的 “Could not re-write superblock on %s.” 区分开）。0.90 的
/// store_super0 会连着位图超级块多写一个 4KiB，但 FORCE_ONE 只改 events，那页字节
/// 原封不动，不重写与上游落盘结果一致。
fn force_member_events(member: &AssemblyMember, events: u64) -> std::result::Result<(), String> {
    let devname = member.path.display().to_string();
    let disappeared =
        format!("mdadm: RAID superblock disappeared from {devname} - not updating.\n");
    let file = match open_block(&member.path, true) {
        Ok(file) => file,
        Err(_) => {
            return Err(format!(
                "mdadm: Couldn't open {devname} for write - not updating\n"
            ))
        }
    };
    let written = if member.superblock.major_version == 0 {
        match Super0::read_optional_from_file(&file).ok().flatten() {
            Some(current) => current
                .with_forced_events(events)
                .write_to_file(&file, block_size_sectors(&file).unwrap_or(0), &[])
                .map(|_| ()),
            None => return Err(disappeared),
        }
    } else {
        match Superblock::read_from_file(&file, &member.path) {
            Ok(current) => {
                let mut updated = current.clone();
                updated.events = events;
                // store_super1（super1.c:1810-1817）重算校验和后才落盘。
                updated.refresh_checksum();
                updated.write_to_file(&file)
            }
            Err(_) => return Err(disappeared),
        }
    };
    match written {
        Ok(_) => Ok(()),
        Err(_) => Err(format!(
            "mdadm: Could not re-write superblock on {devname}\n"
        )),
    }
}

/// Assemble.c:1771-1840：内核以 chosen_drive 那份超级块为基准，逐 best[] 槽位比对成员
/// 盘应有的 disk.state。desired_state 由槽位定（主槽 ACTIVE|SYNC、越界槽 0），再并上
/// 该盘自己的 writemostly/failfast；只有 uptodate 的盘才会把状态写回内存副本（后面
/// ADD_NEW_DISK 发的就是这一份）。与 chosen 盘表不一致时：--force 会改内存里的
/// chosen 并重写一次（两句播报），否则只在 verbose>=-1 时报一句 wrong state。
/// 比对的是 --update 写回后重新 load_super 的那份（Assemble.c:1751）。
fn spec_assemble_check(
    command: &MdCommand,
    members: &[AssemblyMember],
    order: &mut AssemblyOrder,
    mddev: &str,
    raid_disks: u32,
) -> String {
    let Some(chosen_index) = order.chosen else {
        return String::new();
    };
    let Some(chosen) = members.get(chosen_index) else {
        return String::new();
    };
    let verbose = verbosity(command);
    let force = command.is_flag("--force");
    let devname = chosen.path.display().to_string();
    let Ok(file) = open_block(&chosen.path, true) else {
        return String::new();
    };
    let old_style = chosen.superblock.major_version == 0;
    let mut super0 = if old_style {
        Super0::read_optional_from_file(&file).ok().flatten()
    } else {
        None
    };
    let mut folded = if old_style {
        None
    } else {
        Superblock::read_from_file(&file, &chosen.path).ok()
    };
    let mut notes = String::new();
    let mut change = false;
    for slot in 0..order.bestcnt {
        let Some(index) = order.best[slot] else {
            continue;
        };
        let uptodate = order.devices[index].uptodate;
        let member = match members.get(index) {
            Some(member) => member,
            None => continue,
        };
        // 奇数槽是 replacement 位（desired 要加 MD_DISK_REPLACEMENT），候选不建模
        // replacement，best[] 里的奇数槽永远是 None。
        let mut desired = if slot >= raid_disks as usize * 2 {
            0
        } else {
            DISK_ACTIVE | DISK_SYNC
        };
        desired |= order.devices[index].state & (DISK_FAILFAST | DISK_WRITEMOSTLY);
        if !uptodate {
            continue;
        }
        order.devices[index].state = desired;
        let disk = member.superblock.dev_number as usize;
        let name = member.path.display().to_string();
        // super1.c:1257-1269：want 取的是这台盘自己的 raid_disk（desired 带 ACTIVE
        // 时），否则是 spare 位；比的是 chosen 盘表里的 dev_roles[d]。
        let want = if desired & DISK_ACTIVE != 0 {
            order.devices[index].raid_disk as u16
        } else {
            ROLE_SPARE
        };
        let mismatch = if old_style {
            super0.as_ref().is_some_and(|current| {
                current
                    .spec_assemble_disk_state(disk, desired as u32)
                    .is_some()
            })
        } else {
            folded
                .as_ref()
                .map_or(false, |current| current.roles.get(disk) != Some(&want))
        };
        if !mismatch {
            continue;
        }
        if force {
            if verbose >= 0 {
                notes.push_str(&format!(
                    "mdadm: clearing FAULTY flag for device {index} in {mddev} for {name}\n"
                ));
            }
            change = true;
            if old_style {
                if let Some(current) = super0.take() {
                    super0 = current.spec_assemble_disk_state(disk, desired as u32);
                }
            } else if let Some(mut current) = folded.take() {
                if let Some(row) = current.roles.get_mut(disk) {
                    *row = want;
                }
                // store_super1（super1.c:1810-1817）重算校验和后才落盘。
                current.refresh_checksum();
                folded = Some(current);
            }
        } else if verbose >= -1 {
            notes.push_str(&format!(
                "mdadm: device {slot} in {mddev} has wrong state in superblock, but {name} seems ok\n"
            ));
        }
    }
    if !change {
        return notes;
    }
    // Assemble.c:1820-1839：只重写 chosen_drive 那一份，这句 “Could not re-write
    // superblock on %s” 没有句号（与 load_devices 里那句同名的区分开来）。
    let written = if old_style {
        super0.as_ref().is_some_and(|current| {
            current
                .write_to_file(&file, block_size_sectors(&file).unwrap_or(0), &[])
                .is_ok()
        })
    } else {
        folded
            .as_ref()
            .is_some_and(|current| current.write_to_file(&file).is_ok())
    };
    if !written {
        notes.push_str(&format!(
            "mdadm: Could not re-write superblock on {devname}\n"
        ));
    }
    if verbose >= 0 {
        notes.push_str(&format!("mdadm: Marking array {mddev} as 'clean'\n"));
    }
    notes
}

/// super1.c:1184-1616 的 update_super1，加 Assemble.c:694-699 在 1.x 上走的 write_bitmap1。
/// 走到 Done 之前已经把新超级块（以及盘上那份 bitmap_super 的 uuid）写回盘上。
fn update_member_super1(
    member: &mut AssemblyMember,
    file: &File,
    env: &mut AssembleUpdateEnv,
) -> MemberUpdate {
    let Ok(current) = Superblock::read_from_file(file, &member.path) else {
        return MemberUpdate::Unreadable;
    };
    let byteorder = env.value == "byteorder";
    let kind = if byteorder {
        None
    } else {
        native_assemble_update(env.value).map(|kind| {
            // Assemble.c:700-705：只有 --update=revert-reshape 会因 --invalid-backup
            // 换成 super1.c:1496 的 UOPT_SPEC_REVERT_RESHAPE_NOBACKUP。
            if kind == AssembleUpdate::RevertReshape && env.invalid_backup {
                AssembleUpdate::RevertReshapeNoBackup
            } else {
                kind
            }
        })
    };
    if !byteorder {
        // 上游有分支、候选还没接的取值：cluster 专用的 nodes/home-cluster，以及
        // revert-reshape 真要靠备份文件搬数据时（Grow.c:4791-4950），那一支在
        // reshape_restore_check 里报缺口。
        match env.value {
            "nodes" => return MemberUpdate::Gap,
            "home-cluster" => {
                // write_bitmap1 的 NameUpdate 只往缓冲区里新 cluster_name，真正会碰磁盘
                // 的是 super1.c:2765-2768：locate_bitmap1 对没有内部位图的盘返 -1 →
                // pr_err("Error: Invalid bitmap") → -EINVAL（不是 -1，不补 not-understood）。
                if matches!(locate_bitmap_area(file), BitmapLocation::At { .. }) {
                    return MemberUpdate::Gap;
                }
                return MemberUpdate::Aborted("mdadm: Error: Invalid bitmap\n".into());
            }
            _ => {}
        }
        if kind.is_none() {
            // super1.c 的 switch 没这个分支（bitmap/sparc2.2/super-minor/summaries/
            // metadata 之于 1.x），落 default 得 rv=-1。
            return MemberUpdate::NotUnderstood(String::new());
        }
    }
    let devname = member.path.display().to_string();
    // load_super1 只在 feature 位图偏移开着时才去读缓冲区里的 bitmap_super，
    // locate_bitmap_area 已经按同一个条件返 Missing。
    let bitmap_geometry = match locate_bitmap_area(file) {
        BitmapLocation::At { offset, .. } => bitmap_super_geometry(file, offset),
        BitmapLocation::Missing => None,
    };
    let uuid = if matches!(kind, Some(AssembleUpdate::Uuid)) {
        match env.explicit_uuid {
            Some(uuid) => uuid,
            None => *env
                .fresh_uuid
                .get_or_insert_with(|| *uuid::Uuid::new_v4().as_bytes()),
        }
    } else {
        [0u8; 16]
    };
    let context = AssembleUpdateContext {
        ident_name: env.ident_name,
        md_minor: env.md_minor,
        uuid,
        homehost: env.homehost,
        devname: &devname,
        label: env.value,
        bitmap: bitmap_geometry,
        device_sectors: block_size_sectors(file).unwrap_or(0),
    };
    // Assemble.c:692-693：--update=byteorder 不走 update_super，err=0 直接 store，
    // 而 update_super 没被调用过，校验和也不重算，落盘的字节与原盘一致。
    let mut updated = current.clone();
    if let Some(kind) = kind {
        if let Err(error) = updated.update_for_assemble(kind, &context) {
            return match error {
                AssembleUpdateFailure::NotUnderstood(prerr) => MemberUpdate::NotUnderstood(prerr),
                // err==-2：update_super1 自己已经 pr_err 过，调用方只负责放弃装配。
                AssembleUpdateFailure::Aborted(prerr) => MemberUpdate::Aborted(prerr),
            };
        }
    }
    if updated.write_to_file(file).is_err() {
        env.notes.push(format!(
            "mdadm: Could not re-write superblock on {devname}.\n"
        ));
    }
    // store_super1（super1.c:1820-1829）只在盘上那份 bitmap_super 的 magic 还对时才
    // 重写它，而 super1.c:1355-1360 正是先往那份内存副本里灌新 uuid。
    if matches!(kind, Some(AssembleUpdate::Uuid))
        && updated.feature_map & FEATURE_BITMAP_OFFSET != 0
    {
        if let Some(BitmapLocation::At { offset, .. }) = Some(locate_bitmap_area(file)) {
            let header = aligned_read(file, offset, BITMAP_SUPER_BYTES).unwrap_or_default();
            if header.len() >= 4
                && u32::from_le_bytes(header[0..4].try_into().unwrap()) == BITMAP_MAGIC
            {
                let _ = file.write_at(&updated.array_uuid, (offset + 8) as u64);
            }
        }
    }
    member.superblock = updated;
    MemberUpdate::Done
}

/// super0.c:890：`st->other` 存在时 store_super0 只写这 1024 字节（super1.c:2950 分配的
/// 缓冲区大小），不再写 0.90 那份。
const METADATA_UPDATE_BYTES: usize = 1024;

/// super0.c:493-741 的 update_super0，写回走 store_super0（super0.c:884-887：位图位还
/// 开着才多写一个 4KiB）。1.x 独有的 name/bbl/ppl/devicesize 在 0.90 落 default → rv=-1。
fn update_member_super0(
    member: &mut AssemblyMember,
    file: &File,
    env: &mut AssembleUpdateEnv,
) -> MemberUpdate {
    let devname = member.path.display().to_string();
    let sectors = block_size_sectors(file).unwrap_or(0);
    // load_super0（super0.c:1020-1073）只认 MD_NEW_SIZE_SECTORS 那一块，不校校验和；
    // magic/major_version 不对就是“重读失败”，跟 update 取值无关。
    let Some(current) = Super0::read_optional_from_file(file).ok().flatten() else {
        return MemberUpdate::Unreadable;
    };
    let Some(super_start) = Super0::super_offset_sectors(sectors) else {
        return MemberUpdate::Unreadable;
    };
    // 紧跟超级块的那 4KiB：既是 load_super0 要验的位图超级块，也是 --update=sparc2.2
    // 的 memmove 会多读一个字的来源（super0.c:543-545）。
    let page = aligned_read(
        file,
        super_start * 512 + SUPERBLOCK_SIZE as u64,
        SUPERBLOCK_SIZE,
    )
    .unwrap_or_default();
    let after_super_word = page
        .get(..4)
        .map_or(0, |bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
    // load_super0 的位图判定（super0.c:1075-1101）：magic 或 uuid 对不上就当没位图。
    let bitmap_present = current.state & SB_BITMAP_PRESENT as u32 != 0
        && page.len() == SUPERBLOCK_SIZE
        && after_super_word == BITMAP_MAGIC
        && page.get(8..24) == Some(&current.uuid_bytes()[..]);
    if env.value == "byteorder" {
        // Assemble.c:692-693：不调 update_super，原样 store_super0。校验和也不重算，
        // 而 0.90 的 st->minor_version 本来就是 90，Assemble.c:1638 那句改动没有影响。
        let page = if bitmap_present {
            page.clone()
        } else {
            Vec::new()
        };
        if current.write_to_file(file, sectors, &page).is_err() {
            env.notes.push(format!(
                "mdadm: Could not re-write superblock on {devname}.\n"
            ));
        }
        return MemberUpdate::Done;
    }
    if env.value == "metadata" {
        // super0.c:669-689：只允许给“干净、没有内部位图”的 0.90 阵列补一份 1.0，两道门
        // 都是 rv=-2（update_super0 自己 pr_err 过，调用方不再补 not-understood）。
        // info->bitmap_offset 只看 MD_SB_BITMAP_PRESENT 那一位（super0.c:434-435），而
        // load_super0 已经把 magic/uuid 对不上的位图清掉了，所以这里用同一个判定。
        if bitmap_present {
            return MemberUpdate::Aborted(
                "mdadm: Cannot update metadata when bitmap is present\n".into(),
            );
        }
        // info->array.state 是 sb->state 整个字（super0.c:430），比的是 == 1（只有
        // MD_SB_CLEAN 那一位）。
        if current.state != SB_CLEAN as u32 {
            return MemberUpdate::Aborted(
                "mdadm: Cannot update metadata on unclean array\n".into(),
            );
        }
        // super1.c:2942-2990 现造一份 1.0，store_super0（super0.c:881-897）把它写到盘尾
        // (devsize-16)&~7 扇区；盘上那份 0.90 不动，member.superblock 也保持 0.90 的折叠
        // 视图（Assemble.c:1751 还要靠 load_super0 重读它）。
        let v1 =
            Superblock::from_super0_metadata(&current, sectors, *uuid::Uuid::new_v4().as_bytes());
        let written = file
            .write_at(
                &v1.raw_bytes()[..METADATA_UPDATE_BYTES],
                v1.super_offset * 512,
            )
            .is_ok_and(|count| count == METADATA_UPDATE_BYTES);
        if written {
            let _ = file.sync_all();
        } else {
            // Assemble.c:730-732：store_super 非 0 只报这一句，装配继续。
            env.notes.push(format!(
                "mdadm: Could not re-write superblock on {devname}.\n"
            ));
        }
        return MemberUpdate::Done;
    }
    let kind = match env.value {
        // super0.c:684-687：0.90 建阵只会写 minor_version=90，revert-reshape 必然落在
        // 那句报错上（rv=-2，不补 not-understood）；>90 的 reshape 中途状态候选没接。
        "revert-reshape" => {
            if current.minor_version > 90 {
                return MemberUpdate::Gap;
            }
            return MemberUpdate::Aborted(format!(
                "mdadm: No active reshape to revert on {devname}\n"
            ));
        }
        // nodes/home-cluster 走 write_bitmap0（super0.c:1219-1266），它连 bitmap_update
        // 的取值都不看，整片位图区按缓冲区重写，候选的 cluster-md 还没接。
        "nodes" | "home-cluster" => return MemberUpdate::Gap,
        // super0.c:506 的 homehost 换算要有 c->homehost 才成立，否则 update 仍是
        // UOPT_HOMEHOST，switch 没这一支 → rv=-1。
        "homehost" if env.homehost.is_none() => return MemberUpdate::NotUnderstood(String::new()),
        other => match native_assemble_update0(other) {
            Some(kind) => kind,
            None => return MemberUpdate::NotUnderstood(String::new()),
        },
    };
    let uuid_words = match kind {
        // super0.c:506-533：homehost 前两个 set_uuid 取盘上原值，后两个换成
        // sha1(homehost) 的前 8 字节；--uuid 在这一支完全不被读。
        Super0Update::Uuid if env.value == "homehost" => match env.homehost {
            Some(host) => super0_homehost_words(current.uuid, host),
            None => current.uuid,
        },
        // 给了 --uuid 时 uuid_set=1，super0.c:520 的 homehost 覆盖不生效；随机一个
        // 新 uuid 时才按 create 那一套小端折叠加 homehost 覆盖。
        Super0Update::Uuid => {
            let (bytes, explicit) = match env.explicit_uuid {
                Some(uuid) => (uuid, true),
                None => (
                    *env.fresh_uuid
                        .get_or_insert_with(|| *uuid::Uuid::new_v4().as_bytes()),
                    false,
                ),
            };
            super0_uuid_words(&bytes, explicit)
        }
        _ => [0u32; 4],
    };
    // super0.c:543-545/537-541 的两句播报：sparc2.2 在 verbose>=0（默认就是 0）时报，
    // super-minor 只在 -v 以上才报。
    if kind == Super0Update::Sparc22 && env.verbose >= 0 {
        env.notes.push(format!(
            "mdadm: adjusting superblock of {devname} for 2.2/sparc compatibility.\n"
        ));
    }
    if kind == Super0Update::SuperMinor && env.verbose > 0 {
        env.notes.push(format!(
            "mdadm: updating superblock of {devname} with minor number {}\n",
            env.md_minor
        ));
    }
    let context = Super0UpdateContext {
        uuid_words,
        md_minor: env.md_minor,
        after_super_word,
        bitmap_present,
    };
    let updated = current.update_for_assemble(kind, &context);
    // store_super0（super0.c:867-887）：位图位还开着才补写紧跟的那 4KiB，而
    // super0.c:526-531 已经把新 uuid 灌进缓冲区里那份 bitmap_super。
    let mut tail = Vec::new();
    if updated.state & SB_BITMAP_PRESENT as u32 != 0 && page.len() == SUPERBLOCK_SIZE {
        tail = page.clone();
        if matches!(kind, Super0Update::Uuid) {
            let uuid = updated.uuid_bytes();
            tail[8..24].copy_from_slice(&uuid);
        }
    }
    if updated.write_to_file(file, sectors, &tail).is_err() {
        env.notes.push(format!(
            "mdadm: Could not re-write superblock on {devname}.\n"
        ));
    }
    // Assemble.c:686 与 775-777：devices[j].i 是 --update 之前 getinfo_super 交回的那份
    // mdinfo，后续的 ADD_NEW_DISK 与 spec-assemble 比对全用它；只有阵列级字段（uuid、
    // 各计数、md_minor）随改写变。--update=sparc2.2 把 disks[]/this_disk 整体下移一个
    // 字，如果不把身份抓回来，加盘参数就会跟着变成位移后的垃圾值。
    let identity = member.superblock.clone();
    let mut after = updated.to_assembly_superblock();
    after.dev_number = identity.dev_number;
    after.roles = identity.roles;
    after.devflags = identity.devflags;
    member.superblock = after;
    MemberUpdate::Done
}

/// `--assemble --scan`（无设备）与 `--incremental` 共用的每轮状态。上游把它藏在
/// `struct mddev_dev` 的 `used` 字段里，`conf_get_devs()`（config.c:1102-1146）每次
/// 调用都重建链表，所以这份状态只在“同一次拿到的 devlist”上跨轮共享。
#[derive(Default)]
struct AssemblyScope {
    /// Assemble.c:211-216 的 `if (tmpdev->used) tmpdev->used = 2` + 232 的跳过：这一轮
    /// 之前已经收下（used=1）、判死（used=2）或当悬浮备盘扣下（used=3）的盘，后面几轮
    /// 连探测文案都不会再有。
    used: BTreeSet<PathBuf>,
    /// ARRAY 行的 devices=（Assemble.c:243-251 的 match_oneof 硬过滤）。
    devices: Option<String>,
    /// 每轮只装配候选清单里第一台能凑齐的阵列：上游的锚点是第一块通过全部前置检查的盘
    /// （Assemble.c:484 `if (st == NULL) st = dup_super(tst)`），compare_super 不合的盘
    /// 原样留给下一轮。
    anchor: bool,
    /// ARRAY 行写了 auto= 时用它顶掉命令行 --auto（mdadm.c:1722-1723 的
    /// `if (a->autof == 0) a->autof = c.autof` 反过来就是：行里有值优先）。
    autof: Option<i32>,
}

/// config.c:1192-1214 match_oneof()：逗号分隔的 fnmatch(FNM_PATHNAME) 模式列表，任一
/// 命中即算数。FNM_PATHNAME 下 ‘*’ 不跨 ‘/’，所以整条路径按段比对、段数必须相等。
fn match_oneof(patterns: &str, devname: &str) -> bool {
    patterns
        .split(',')
        .any(|pattern| path_pattern_matches(pattern, devname))
}

fn path_pattern_matches(pattern: &str, text: &str) -> bool {
    let pattern_parts: Vec<&str> = pattern.split('/').collect();
    let text_parts: Vec<&str> = text.split('/').collect();
    pattern_parts.len() == text_parts.len()
        && pattern_parts
            .iter()
            .zip(text_parts.iter())
            .all(|(pattern, text)| glob_match(pattern, text))
}

/// mdadm.c:1701-1782 scan_assemble()。两道前置门（ARRAY 行重名、DEVICE 扫不出盘）在
/// native_dispatch 的 scan_assemble_precheck 里已经跑过，这里只剩两个循环：
///  1. conf 里有身份的 ARRAY 行逐行 `Assemble(ss, a->devname, a, NULL, c)`，一行一次；
///  2. 只有 cnt==0 且拿到 homehost 才进“反复自动装配直到空手而归”的循环。
/// 两个循环的 cnt 语义不同（前者数“跑过几次”、后者数“成功几次”），收尾那两句（
/// mdadm.c:1771-1779）就只由 cnt/rv 决定。
fn scan_assemble(command: &MdCommand) -> Result<CommandOutput> {
    let mut stdout = String::new();
    let mut stderr = String::new();
    // config.c:639-645 只把有身份的 ARRAY 行放进 mddevlist，顺序即文件顺序；
    // mdadm.c:1735-1736 的 `<ignore>` 行 continue 且不算 cnt（util.c is_devname_ignore
    // 只比 “<ignore>” 这一个词，大小写无关）。
    let arrays: Vec<ConfArray> = conf_ident_arrays()
        .into_iter()
        .filter(|array| !array.is_ignore())
        .collect();
    let mut assembled = vec![false; arrays.len()];
    let mut cnt = 0usize;
    // mdadm.c:1727-1748：同一轮里既有成功又有失败就再绕一圈（给堆叠设备留机会），rv
    // 每轮清零，所以退出码只反映最后一轮（g78 s8 就是这样把 md102 那行跑了两遍）。
    let mut rv;
    loop {
        let mut failures = 0usize;
        let mut successes = 0usize;
        rv = 0;
        for (index, array) in arrays.iter().enumerate() {
            if assembled[index] {
                continue;
            }
            let sub = scan_line_command(command, array);
            let mut scope = AssemblyScope {
                devices: array.devices.clone(),
                anchor: true,
                autof: (array.autof != 0).then_some(array.autof),
                ..Default::default()
            };
            let (code, out, err) = capture_assemble(&sub, &mut scope);
            stdout.push_str(&out);
            stderr.push_str(&err);
            if code == 0 {
                assembled[index] = true;
                successes += 1;
            } else {
                failures += 1;
            }
            rv |= code;
            cnt += 1;
        }
        if failures == 0 || successes == 0 {
            break;
        }
    }
    if crate::superblock::home_host().name.is_some() && cnt == 0 {
        // mdadm.c:1749-1770：外层 `while (acnt)` 是为堆叠设备准备的——每一轮都重新
        // conf_get_devs()，所以上一轮收下/判死的 used 标记会被清掉，已活动的成员盘
        // 这一轮改由 dev_open(O_RDONLY|O_EXCL) 报 “is busy - skipping”（g78 s0）。
        let mut started = 0usize;
        loop {
            let (acnt, out, err) = auto_assemble_round(command)?;
            stdout.push_str(&out);
            stderr.push_str(&err);
            started += acnt;
            if acnt == 0 {
                break;
            }
        }
        cnt = started;
        if cnt == 0 && rv == 0 {
            stderr.push_str("mdadm: No arrays found in config file or automatically\n");
            rv = 1;
        } else if cnt != 0 {
            rv = 0;
        }
    } else if cnt == 0 && rv == 0 {
        stderr.push_str("mdadm: No arrays found in config file\n");
        rv = 1;
    }
    Ok(CommandOutput {
        stdout,
        stderr,
        exit_code: rv,
    })
}

/// mdadm.c:1757-1768 的内层 `do { ... } while (rv2 != 2)`：同一个 devlist 上一轮一台地
/// 自动装配，直到某一轮连锚点都找不到（Assemble.c:1461 的 `return 2`）。返回这一轮
/// 真正起动起来的阵列数，也就是上游的 acnt。
fn auto_assemble_round(command: &MdCommand) -> Result<(usize, String, String)> {
    let mut scope = AssemblyScope {
        anchor: true,
        ..Default::default()
    };
    let mut acnt = 0usize;
    let mut stdout = String::new();
    let mut stderr = String::new();
    loop {
        let before = scope.used.len();
        let (code, out, err) = capture_assemble(command, &mut scope);
        stdout.push_str(&out);
        stderr.push_str(&err);
        if code == 0 {
            acnt += 1;
        }
        if code == 2 {
            break;
        }
        // 上游每一轮都会至少把锚点那台的盘标成 used=1，所以循环必然收敛；候选另有
        // 几条硬错误出口（打不开 map、建节点失败）不改 used，这里兜住免得死循环。
        if scope.used.len() == before {
            break;
        }
    }
    Ok((acnt, stdout, stderr))
}

/// mdadm.c:1738-1739 传给 Assemble 的那份 ident 折算成候选的命令形态：阵列名就是 ARRAY
/// 行的第一个 token，身份只取 uuid=/super-minor= 两项（config.c:574-576 明确丢弃 name=，
/// 命令行自己的 --uuid/--name/--super-minor 在上游也不参与 ARRAY 行分派）。
fn scan_line_command(command: &MdCommand, array: &ConfArray) -> MdCommand {
    let mut sub = command.clone();
    for option in ["--uuid", "--name", "--super-minor"] {
        sub.options.remove(option);
    }
    sub.devices = array.devname.iter().map(|name| name.to_string()).collect();
    if let Some(uuid) = array.uuid {
        sub.options.insert(
            "--uuid".to_string(),
            vec![crate::superblock::format_uuid(&uuid)],
        );
    }
    if let Some(minor) = array.super_minor {
        sub.options
            .insert("--super-minor".to_string(), vec![minor.to_string()]);
    }
    sub
}

/// 一次 Assemble 调用折算成上游的 (rv, stdout, stderr)。候选内部的其它 RaidError 变体
/// 在 mdadm 那边同样是 pr_err + 非零返回（只有 --help/解析类才是 exit 2），落地文本沿用
/// mdadm.rs 渲染非 Command 变体的写法，不让它打断整个 scan 循环。
fn capture_assemble(command: &MdCommand, scope: &mut AssemblyScope) -> (i32, String, String) {
    match assemble_scoped(command, scope) {
        Ok(output) => (output.exit_code, output.stdout, output.stderr),
        Err(error) => {
            let code = error.exit_code();
            let text = match &error {
                RaidError::Command { stderr, .. } => stderr.clone(),
                other => format!("raidman-mdadm: {other}\n"),
            };
            (code, String::new(), text)
        }
    }
}

/// super1.c:1125-1138 的 `info->reshape_active` 折法：特征位开着记 1，
/// NEW_OFFSET 且 new_offset 非 0 再并上 RESHAPE_NO_BACKUP（上游认为这一种不用备份）。
fn superblock_reshape_active(superblock: &Superblock) -> u32 {
    if superblock.feature_map & FEATURE_RESHAPE_ACTIVE == 0 {
        return 0;
    }
    let mut flags = 1;
    if superblock.feature_map & FEATURE_NEW_OFFSET != 0 && superblock.new_offset != 0 {
        flags |= RESHAPE_NO_BACKUP;
    }
    flags
}

/// 上游 Grow.c:5216-5234 的 make_backup()/locate_backup()：按 devnm 在 /run/mdadm 下找
/// 登记的备份，stat 得到普通文件才算找到（软链要跟随，断链不算）。
fn locate_backup(name: &str) -> Option<PathBuf> {
    let path = backup_link_path(name);
    fs::metadata(path.as_path())
        .ok()
        .filter(|meta| meta.is_file())
        .map(|_| path)
}

/// Assemble.c:1846-1894（还原 critical section）与 1186-1196（备份文件门）看的都是
/// chosen_drive 那份超级块（Assemble.c:1744-1763 改写后重读）。getinfo_super1 先 memset
/// 再只在 RESHAPE_ACTIVE 分支里填 reshape 几个字段（super1.c:981/1125-1136），所以这里
/// 同样只在位开着时才承认 delta_disks/new_*，并把缩容途中的 raid_disks 抬回当前值。
struct ReshapeContent {
    active: u32,
    delta_disks: i32,
    level: i32,
    new_level: i32,
    raid_disks: i32,
    progress: u64,
    chunk_sectors: u64,
    new_chunk_sectors: u64,
    /// super1.c:992 `info->array.utime = __le64_to_cpu(sb->utime)` 落进
    /// mdu_array_info_t 的 __u32，是截断值；Grow.c:4772 的时间戳门比的就是它。
    utime: u32,
    /// super1.c:1032 `memcpy(info->uuid, sb->set_uuid, 16)`，Grow.c:4757 拿它对
    /// bsb.set_uuid。
    uuid: [u8; 16],
}

impl ReshapeContent {
    fn from(superblock: &Superblock) -> Self {
        let active = superblock_reshape_active(superblock);
        let delta_disks = if active != 0 {
            superblock.delta_disks
        } else {
            0
        };
        let mut raid_disks = superblock.raid_disks as i32;
        if delta_disks < 0 {
            raid_disks -= delta_disks;
        }
        Self {
            active,
            delta_disks,
            level: superblock.level,
            new_level: if active != 0 { superblock.new_level } else { 0 },
            raid_disks,
            progress: superblock.reshape_position,
            chunk_sectors: u64::from(superblock.chunksize),
            new_chunk_sectors: u64::from(superblock.new_chunk),
            utime: superblock.utime as u32,
            uuid: superblock.array_uuid,
        }
    }

    /// Grow.c:4946-4980：一条备份都没找到时的判定。缩容（delta<0）的 critical section
    /// 在末尾，reshape_progress 还没到 first_block 就不用还原（Grow.c:4961）；扩容
    /// （delta>0）的在开头，越过 last_block 才算完（Grow.c:4977）；delta==0（只换
    /// layout/chunk）两个分支都不进，一律还得还原。
    fn needs_backup(&self) -> bool {
        let odata = (self.raid_disks - self.delta_disks - 1 - i32::from(self.level == 6)).max(1);
        let ndata = (self.raid_disks - 1 - i32::from(self.new_level == 6)).max(1);
        let new_chunk = self.new_chunk_sectors.max(1);
        let old_chunk = self.chunk_sectors.max(1);
        if self.delta_disks < 0 {
            // Grow.c:4946-4963：按旧布局逐 stripe 推第一个新布局 stripe 越界的位置。
            let mut nstripe = 0u64;
            let mut ostripe = 0u64;
            let mut first_block = 0u64;
            while ostripe >= nstripe {
                ostripe += old_chunk;
                first_block = ostripe.saturating_mul(odata as u64);
                nstripe = first_block / ndata as u64 / new_chunk * new_chunk;
            }
            return self.progress < first_block;
        }
        if self.delta_disks == 0 {
            return true;
        }
        // Grow.c:4964-4978：反过来按新布局推最后一个 critical block。
        let mut nstripe = 0u64;
        let mut ostripe = 0u64;
        let mut last_block = 0u64;
        while nstripe >= ostripe {
            nstripe += new_chunk;
            last_block = nstripe.saturating_mul(ndata as u64);
            ostripe = last_block / odata as u64 / old_chunk * old_chunk;
        }
        self.progress < last_block
    }
}

/// lib.c:503-511 check_env()：getenv 有值且 `atoi(val) == 1` 才算开，所以
/// `MDADM_GROW_ALLOW_OLD=yes` 在 upstream 里不算。
fn check_env(name: &str) -> bool {
    std::env::var_os(name)
        .map(|value| atoi_prefix(&value.to_string_lossy()) == 1)
        .unwrap_or(false)
}

/// mdadm.h:268-273 time_after(a,b)：两个 unsigned int 先相减再按 (int) 判符号，
/// 32 位回绕也算数；time_before(a,b) 就是 time_after(b,a)。
fn time_after(a: u32, b: u32) -> bool {
    (b.wrapping_sub(a) as i32) < 0
}

fn time_before(a: u32, b: u32) -> bool {
    time_after(b, a)
}

/// Grow.c:733-748 的 `struct mdp_backup_super`（aligned(512)，静态实例 bsb/bsb2）：
/// magic[16]@0、set_uuid[16]@16、mtime@32、devstart@40、arraystart@48、length@56、
/// sb_csum@64、pad1@68、devstart2@72、arraystart2@80、length2@88、sb_csum2@96、pad@100。
/// 尾部 412 字节不参与任何比较，所以只留要比的字段加上原始 512 字节（次副本 memcmp 要）。
const BACKUP_SUPER_SIZE: usize = 512;
/// Grow.c:4841-4844 的 bsbsize：v1 只比到 offsetof(pad1)=68，v2 比到 offsetof(pad)=100。
const BACKUP_PRIMARY_SIZE: usize = 68;
const BACKUP_SECONDARY_SIZE: usize = 100;

struct BackupSuper {
    magic: [u8; 16],
    set_uuid: [u8; 16],
    mtime: u64,
    devstart: u64,
    arraystart: u64,
    length: u64,
    sb_csum: u32,
    arraystart2: u64,
    length2: u64,
    sb_csum2: u32,
    raw: [u8; BACKUP_SUPER_SIZE],
}

impl BackupSuper {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != BACKUP_SUPER_SIZE {
            return None;
        }
        let word = |base: usize| u32::from_le_bytes(bytes[base..base + 4].try_into().unwrap());
        let quad = |base: usize| u64::from_le_bytes(bytes[base..base + 8].try_into().unwrap());
        let mut raw = [0u8; BACKUP_SUPER_SIZE];
        raw.copy_from_slice(bytes);
        let mut magic = [0u8; 16];
        magic.copy_from_slice(&raw[0..16]);
        let mut set_uuid = [0u8; 16];
        set_uuid.copy_from_slice(&raw[16..32]);
        Some(Self {
            magic,
            set_uuid,
            mtime: quad(32),
            devstart: quad(40),
            arraystart: quad(48),
            length: quad(56),
            sb_csum: word(64),
            arraystart2: quad(80),
            length2: quad(88),
            sb_csum2: word(96),
            raw,
        })
    }

    /// magic 尾字符 '2' 即双段备份（Grow.c:4800 那一支）。
    fn v2(&self) -> bool {
        self.magic[15] == b'2'
    }
}

/// Grow.c:750-757 bsb_csum()：循环体取的是 `buf[0]` 而不是 `buf[i]`（上游写侧
/// Grow.c:4286 与读侧共用同一个函数，所以自洽）。照抄，不要顺手“修正”成逐字节。
fn backup_super_csum(buf: &[u8], len: usize) -> u32 {
    let first = u32::from(*buf.first().unwrap_or(&0));
    let mut csum = 0u32;
    for _ in 0..len {
        csum = (csum << 3).wrapping_add(first);
    }
    csum
}

/// Grow.c:4737-4845：从 `base` 处读一份 backup_super_block，依次过读满 512、magic、
/// 两份校验和、set_uuid、mtime、nonew、次副本六道门。返 true 代表备份可用，上游接下来
/// 会 printf(“mdadm: restoring critical section”) 到 stdout 再搬 stripe；候选不搬数据，
/// 由调用方报缺口。返 false 代表这一台被门挡下，notes 里已带上游那句播报（大多受
/// verbose 控制，mtime 那两句不受）。
fn backup_super_usable(
    file: &File,
    base: u64,
    devname: &str,
    reshape: &ReshapeContent,
    verbose: bool,
    notes: &mut String,
) -> bool {
    let gated = |notes: &mut String, text: String| {
        if verbose {
            notes.push_str(&text);
        }
    };
    let bytes = match aligned_read(file, base, BACKUP_SUPER_SIZE) {
        Ok(bytes) if bytes.len() == BACKUP_SUPER_SIZE => bytes,
        _ => {
            // Grow.c:4737-4741：读不满 512 字节（含越界 EOF 短读）只这一句。
            gated(notes, format!("mdadm: Cannot read from {devname}\n"));
            return false;
        }
    };
    let Some(bsb) = BackupSuper::parse(&bytes) else {
        gated(notes, format!("mdadm: Cannot read from {devname}\n"));
        return false;
    };
    if !bsb.magic.starts_with(b"md_backup_data-1") && !bsb.magic.starts_with(b"md_backup_data-2") {
        gated(notes, format!("mdadm: No backup metadata on {devname}\n"));
        return false;
    }
    // 两份校验和都是“magic 起头到该字段之前”的字节，v2 还要再单独验一次 csum2。
    if bsb.sb_csum != backup_super_csum(&bsb.raw, 64) {
        gated(
            notes,
            format!("mdadm: Bad backup-metadata checksum on {devname}\n"),
        );
        return false;
    }
    if bsb.v2() && bsb.sb_csum2 != backup_super_csum(&bsb.raw, 96) {
        gated(
            notes,
            format!("mdadm: Bad backup-metadata checksum2 on {devname}\n"),
        );
        return false;
    }
    if bsb.set_uuid != reshape.uuid {
        gated(
            notes,
            format!("mdadm: Wrong uuid on backup-metadata on {devname}\n"),
        );
        return false;
    }
    // Grow.c:4766-4782：mtime 与阵列 utime 按理同时刷新，上游给了 2 小时/10 分钟的
    // 宽松区间；越界时这两句 pr_err 不看 verbose，%lu 打的仍是未截断的 64 位 mtime。
    let mtime = bsb.mtime as u32;
    if time_after(reshape.utime, mtime.wrapping_add(2 * 60 * 60))
        || time_before(reshape.utime, mtime.wrapping_sub(10 * 60))
    {
        if check_env("MDADM_GROW_ALLOW_OLD") {
            notes.push_str(&format!(
                "mdadm: accepting backup with timestamp {} for array with timestamp {}\n",
                bsb.mtime, reshape.utime
            ));
        } else {
            notes.push_str(&format!(
                "mdadm: too-old timestamp on backup-metadata on {devname}\n"
            ));
            notes.push_str(
                "mdadm: If you think it is should be safe, try 'export MDADM_GROW_ALLOW_OLD=1'\n",
            );
            return false;
        }
    }
    // Grow.c:4784-4822：备份里的段落没盖住当前 reshape_progress 就是“用不上”，
    // 缩容时 progress 递减、扩容时递增，比较方向相反。length 全 0 是静默 continue。
    let progress = reshape.progress;
    let stale = if bsb.v2() {
        if bsb.length == 0 && bsb.length2 == 0 {
            return false;
        }
        if reshape.delta_disks >= 0 {
            bsb.arraystart.saturating_add(bsb.length) < progress
                && bsb.arraystart2.saturating_add(bsb.length2) < progress
        } else {
            bsb.arraystart >= progress && bsb.arraystart2 >= progress
        }
    } else {
        if bsb.length == 0 {
            return false;
        }
        if reshape.delta_disks >= 0 {
            bsb.arraystart.saturating_add(bsb.length) < progress
        } else {
            bsb.arraystart >= progress
        }
    };
    if stale {
        gated(
            notes,
            format!("mdadm: backup-metadata found on {devname} but is not needed\n"),
        );
        return false;
    }
    // Grow.c:4799-4845：devstart*512 往前 4K 必须还有一份次副本，头 bsbsize 字节与
    // 主副本一致；两次 lseek 任一失败都算 second_fail。
    let second_fail = |notes: &mut String| {
        gated(
            notes,
            format!("mdadm: Failed to verify secondary backup-metadata block on {devname}\n"),
        );
        false
    };
    let second = match i64::try_from(bsb.devstart)
        .ok()
        .and_then(|start| start.checked_mul(512))
        .and_then(|offset| offset.checked_sub(4096))
    {
        Some(offset) if offset >= 0 => offset as u64,
        _ => return second_fail(notes),
    };
    let size = if bsb.v2() {
        BACKUP_SECONDARY_SIZE
    } else {
        BACKUP_PRIMARY_SIZE
    };
    match aligned_read(file, second, BACKUP_SUPER_SIZE) {
        Ok(copy) if copy.len() == BACKUP_SUPER_SIZE && copy[..size] == bsb.raw[..size] => true,
        _ => second_fail(notes),
    }
}

/// Assemble.c:1846-1894：reshape 在途时上游先试着把 critical section 还原回去。
/// fdlist 预打开、Grow.c:4691-4745 的逐源扫描与那道门链都已按上游落码；只有真找到可用
/// 备份之后的那段 stripe 搬移（Grow.c:4846-4950）候选不做，那时报缺口而不是伪装成功。
/// 返回的字符串是这一段的 pr_err 汇总，Err 对应上游那句 “Failed to restore critical
/// section …” 后的 goto out（此时 SET_ARRAY_INFO/ADD_NEW_DISK/map_update 都还没跑，
/// 也就不会有 Assemble.c:1917 的 STOP_ARRAY）。
fn reshape_restore_check(
    command: &MdCommand,
    reshape: &ReshapeContent,
    chosen: &str,
    name: &str,
    members: &[AssemblyMember],
    order: &AssemblyOrder,
) -> std::result::Result<String, RaidError> {
    let mut notes = String::new();
    if reshape.active == 0 || reshape.active & RESHAPE_NO_BACKUP != 0 {
        return Ok(notes);
    }
    let verbose = verbosity(command) > 0;
    if verbose {
        notes.push_str(&format!(
            "mdadm: {chosen} has an active reshape - checking if critical section needs to be restored\n"
        ));
    }
    // Assemble.c:1855-1856：没给 --backup-file 就按 devnm 去 /run/mdadm 找登记链接。
    let backup_file = command
        .option("--backup-file")
        .map(PathBuf::from)
        .or_else(|| locate_backup(name));
    // Assemble.c:1856-1871：cnt = bestcnt/2，fdlist[i] 取 best[i*2] 那台盘，命令行点名的
    // （disposition 'I'，Assemble.c:1520）用 O_RDWR，扫出来的加 O_EXCL。开不起来就 err=1
    // 直接 break，而 --invalid-backup 的清零在 `if (!err)` 里面（Assemble.c:1877），
    // 救不了这一支。
    let cnt = order.bestcnt / 2;
    let mut fdlist: Vec<Option<(File, usize)>> = Vec::with_capacity(cnt);
    let mut err = false;
    for slot in 0..cnt {
        let index = order.best.get(slot * 2).copied().flatten();
        let Some(member) = index.and_then(|index| members.get(index)) else {
            fdlist.push(None);
            continue;
        };
        let included = command
            .devices
            .iter()
            .any(|device| Path::new(device) == member.path);
        match open_block(&member.path, !included) {
            Ok(file) => fdlist.push(Some((file, index.unwrap_or_default()))),
            Err(_) => {
                notes.push_str(&format!(
                    "mdadm: Could not open {} for write - cannot Assemble array.\n",
                    member.path.display()
                ));
                err = true;
                break;
            }
        }
    }
    if !err {
        // Grow.c:4681-4687：old_disks 是 reshape 之前的盘数；delta<=0 时上游认定备份只
        // 可能来自 --backup-file，把起点推到 cnt（于是 i == old_disks-1 那一格也轮不到）。
        let old_disks = if reshape.delta_disks <= 0 {
            cnt as i32
        } else {
            reshape.raid_disks - reshape.delta_disks
        };
        let start = (old_disks - i32::from(backup_file.is_some())).max(0) as usize;
        for slot in start..cnt {
            let mut found = false;
            if slot as i32 == old_disks - 1 {
                // Grow.c:4694-4706：这一格换成备份文件，普通 open()，bsb 在文件开头。
                let path = backup_file.clone().unwrap_or_default();
                match File::open(&path) {
                    Ok(file) => {
                        found = backup_super_usable(
                            &file,
                            0,
                            &path.display().to_string(),
                            reshape,
                            verbose,
                            &mut notes,
                        );
                    }
                    Err(error) => notes.push_str(&format!(
                        "mdadm: backup file {} inaccessible: {}\n",
                        path.display(),
                        os_error_text(&error)
                    )),
                }
            } else if let Some((file, index)) = fdlist.get(slot).and_then(|entry| entry.as_ref()) {
                // Grow.c:4708-4710：fdlist[slot] < 0（该槽位压根没盘）静默跳过。
                let member = &members[*index];
                // Grow.c:4711-4714：load_super 失败也静默跳过（0.90 走不到这里，
                // super0 的 getinfo 从不置 reshape_active）。
                let Ok(current) = Superblock::read_from_file(file, &member.path) else {
                    continue;
                };
                // Grow.c:4716-4721：备盘尾部 (data_offset + component_size - 8) << 9，
                // component_size 就是 sb->size（super1.c:998，扇区）。
                let tail = (current.data_offset as i64)
                    .saturating_add(current.size as i64)
                    .checked_sub(8)
                    .and_then(|sectors| sectors.checked_mul(512));
                let tail = match tail {
                    Some(offset) if offset >= 0 => offset as u64,
                    _ => {
                        notes.push_str(&format!("mdadm: Cannot seek on device {slot}\n"));
                        continue;
                    }
                };
                found = backup_super_usable(
                    file,
                    tail,
                    &format!("device-{slot}"),
                    reshape,
                    verbose,
                    &mut notes,
                );
            }
            if found {
                // 上游接着 Grow.c:4846-4875 把 stripe 写回阵列盘，候选没有这一段。
                return Err(RaidError::Unsupported(
                    "原生后端不搬移 reshape 的 critical section（Grow.c:4846-4950），\
                     已找到可用的备份元数据但无法还原"
                        .to_string(),
                ));
            }
        }
        // Grow.c:4944-4979：一条可用备份都没找到，才按新旧布局推出关键段边界，看
        // reshape_progress 是否已经走过去。
        if reshape.needs_backup() {
            if verbose {
                notes.push_str("mdadm: Failed to find backup of critical section\n");
            }
            err = true;
        }
    }
    // Assemble.c:1876-1880：--invalid-backup 只抹 Grow_restart 的失败。
    if err && command.is_flag("--invalid-backup") {
        if verbose {
            notes.push_str("mdadm: continuing without restoring backup\n");
        }
        err = false;
    }
    if err {
        notes.push_str("mdadm: Failed to restore critical section for reshape, sorry.\n");
        if backup_file.is_none() {
            // cont_err 是 mdadm.h:1898 的七个空格前缀，不带 “mdadm: ”。
            notes.push_str("       Possibly you needed to specify the --backup-file\n");
        }
        return Err(RaidError::Command {
            code: 1,
            stderr: notes,
        });
    }
    Ok(notes)
}

/// 上游 `Assemble(ss, mddev, ident, devlist, c)` 的默认作用域：一次调用、一份全新的
/// devlist，即候选以前写死的那些行为。
fn assemble(command: &MdCommand) -> Result<CommandOutput> {
    assemble_scoped(command, &mut AssemblyScope::default())
}

fn assemble_scoped(command: &MdCommand, scope: &mut AssemblyScope) -> Result<CommandOutput> {
    let (bitmap_note, bitmap_handle) = assemble_bitmap_note(command)?;
    let scan = command.is_flag("--scan");
    let incremental = command.mode == Some(Mode::Incremental);
    let scanning = scan || incremental;
    let force = command.is_flag("--force");
    let dry_run = command.is_flag("--test");
    let run = command.is_flag("--run") || scanning;
    let no_degraded = command.is_flag("--no-degraded");
    // 上游 Assemble.c：--no-degraded 只用于约束 --scan 的自动启动，单独使用直接拒绝
    // （mdadm.c:1414-1416 的 pr_err 自带换行）。
    if no_degraded && !scanning {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: --no-degraded not meaningful without a --scan assembly.\n".into(),
        });
    }
    let readonly = command.is_flag("--readonly");
    if readonly && !run {
        return Err(RaidError::Usage(
            "--readonly 需要同时使用 --run 或 --scan".into(),
        ));
    }

    let requested_array = command.array().map(device_path);
    // mdadm.c:1432-1455：--scan 与设备名并存不是错误，而是逐个设备查 mdadm.conf 的
    // ARRAY 行（conf_get_ident）：查不到就一句 “not identified in config file.” 加 rv|=1。
    let mut scan_ident_notes = String::new();
    if scan && requested_array.is_some() {
        if command.option("--update").is_some() && command.devices.len() > 1 {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: can only update a single array at a time\n".into(),
            });
        }
        if command.option("--backup-file").is_some() && command.devices.len() > 1 {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: can only assemble a single array when providing a backup file.\n"
                    .into(),
            });
        }
        let missing: Vec<String> = command
            .devices
            .iter()
            .filter(|device| config_ident(device, command.option("--config")).is_none())
            .cloned()
            .collect();
        for device in &missing {
            scan_ident_notes.push_str(&format!("mdadm: {device} not identified in config file.\n"));
        }
        if missing.len() == command.devices.len() {
            // 全部都不在 conf 里：上游逐台 rv|=1 后什么都不装配，退出码就是 1。
            return Ok(CommandOutput {
                stdout: String::new(),
                stderr: scan_ident_notes,
                exit_code: 1,
            });
        }
    }
    // mdadm.c:1417-1429：只给了一个设备名（没 --uuid/--name/--super-minor、没 --scan）时，
    // 上游不去猜阵列，而是先查 mdadm.conf 的 ARRAY 行；查不到就直接报一句退 1。
    let mut from_config_ident = false;
    if !scanning
        && !incremental
        && command.devices.len() == 1
        && command.option("--uuid").is_none()
        && command.option("--name").is_none()
        && command
            .option("--super-minor")
            .map_or(true, |value| value == SUPER_MINOR_UNSET)
    {
        let dev = &command.devices[0];
        if config_ident(dev, command.option("--config")).is_none() {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: {dev} not identified in config file.\n"),
            });
        }
        from_config_ident = true;
    }
    // 上游的 inargv/auto_assem（Assemble.c:1400-1403/1451-1455）：阵列名和成员盘都来自
    // 命令行时 inargv=1，探测失败的盘会直接中止整批装配；只给阵列名时成员靠 conf
    // 扫描，inargv=0，失败的盘只是被丢掉。
    let inargv = !scanning
        && !incremental
        && requested_array.is_some()
        && !command.member_devices().is_empty();
    let has_ident = command.option("--uuid").is_some()
        || command
            .option("--name")
            .is_some_and(|name| !name.is_empty())
        || command
            .option("--super-minor")
            .is_some_and(|value| value != SUPER_MINOR_UNSET);
    let report_mismatch = (inargv && verbosity(command) >= 0) || verbose_level(command) > 0;
    // 上游的 auto_assem（Assemble.c:1400-1403）只看阵列名与身份来自哪里：--scan 的自动
    // 装配循环（mdadm.c:1751-1766）传的正是 mddev=NULL 加命令行那个空 ident，所以 --scan
    // 落在 auto_assem 之下；命令行给了 --uuid/--name/--super-minor 或给了阵列名就不是。
    let auto_assem = requested_array.is_none() && !has_ident;
    // Assemble.c:1455 的 `if (!st && ident->st) st = ident->st` 加上 mdadm.c:399/1732/1755
    // 传下来的 ss：命令行给了 -e/--metadata 时 st 从第一块盘起就不是 NULL，于是
    // select_devices 里 `tst = dup_super(st)`（Assemble.c:256）只试那一种布局，而 AUTO 门
    // 的 `st == NULL` 条件（Assemble.c:312）永不成立——整道门被跳过。
    let mut committed = command
        .option("--metadata")
        .and_then(forced_metadata_layout);
    // config.c:737-862 autoline() 的规则（含 MDADM_CONF_AUTO），只有自动装配才查
    // conf_test_metadata()，其它路径不必去读一遍配置文件。
    let auto_rules = if auto_assem && committed.is_none() {
        crate::superblock::conf_auto_rules(command.option("--config"))
    } else {
        Vec::new()
    };
    // mdadm.c:1448-1449 与 1722-1723 同一个规则：ARRAY 行写过 auto= 就用它，没写才退到
    // 命令行的 --auto；两者都没给就是 0，交给 mddev_naming 去读 CREATE 行的 autof。
    let autof = scope
        .autof
        .or_else(|| command.option("--auto").and_then(crate::cli::auto_flag))
        .unwrap_or(0);
    let mut probe_notes = scan_ident_notes;
    // Assemble.c:1463-1465：c->verbose>0 时先打一句 “looking for devices for %s”，
    // 没给阵列名（自动装配）时上游用的是 "further assembly"。
    if verbose_level(command) > 0 {
        let array = requested_array
            .as_ref()
            .map(|array| array.display().to_string())
            .unwrap_or_else(|| "further assembly".into());
        probe_notes.push_str(&format!("mdadm: looking for devices for {array}\n"));
    }
    let mut candidates: Vec<(String, PathBuf)> =
        if scanning || from_config_ident || command.member_devices().is_empty() {
            // config.c:1102-1146 conf_get_devs() 读的是 -c 指定的那份 conf（mdadm.c:1423
            // 把它的清单交给 scan_assemble）。
            let mut discovered = conf_get_devs(command.option("--config"));
            // 上游 --scan 装配把 mdadm.conf ARRAY 行的 devices= 并入候选清单：显式
            // 列出的成员可能位于常规扫描范围之外；不存在的路径按扫描语义忽略，
            // 重复路径由后续 canonicalize 去重处理。
            if scanning || from_config_ident {
                discovered.extend(config_array_member_devices(command.option("--config")));
            }
            discovered
                .into_iter()
                .map(|path| (path.display().to_string(), path))
                .collect()
        } else {
            command
                .member_devices()
                .iter()
                .map(|value| (value.to_string(), device_path(value)))
                .collect()
        };
    if let Some(array) = &requested_array {
        candidates.retain(|(_, candidate)| candidate != array);
    }

    let mut groups: BTreeMap<[u8; 16], Vec<AssemblyMember>> = BTreeMap::new();
    let mut seen_paths = BTreeSet::new();
    // Assemble.c:484 的锚点：本轮第一块通过全部前置检查的盘定下 st，也就定下这一台阵列。
    let mut anchor: Option<[u8; 16]> = None;
    for (spelling, path) in candidates {
        let identity = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        // Assemble.c:232 的 `if (tmpdev->used > 1) continue`：上一轮已经收下（1）、判死（2）
        // 或当悬浮备盘扣下（3）的盘，这一轮连探测文案都不会再有。
        if scope.used.contains(&identity) {
            continue;
        }
        if !seen_paths.insert(identity.clone()) {
            if !scanning {
                return Err(RaidError::Validation(format!(
                    "成员设备重复: {}",
                    path.display()
                )));
            }
            continue;
        }
        // Assemble.c:243-251：ARRAY 行的 devices= 是 ident 的一部分，模式串对不上就丢掉
        // 这块盘。used 不动，所以同一份 devlist 的下一轮还会重打这句。
        if let Some(devices) = scope.devices.as_deref() {
            if !match_oneof(devices, &spelling) {
                if report_mismatch {
                    probe_notes.push_str(&format!("mdadm: {spelling} is not one of {devices}\n"));
                }
                continue;
            }
        }
        // 上游 select_devices() 对清单里每一台都要 dev_open + load_super（Assemble.c:256-318），
        // 失败就是 tmpdev->used = 2；只有 inargv 且 ident 全空时才是硬错误（323-338）。
        let (usable, lines) =
            probe_assemble_member(&spelling, &path, committed.as_ref(), report_mismatch);
        if !usable {
            scope.used.insert(identity);
            if inargv && !has_ident {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "{lines}mdadm: {spelling} has no superblock - assembly aborted\n"
                    ),
                });
            }
            probe_notes.push_str(&lines);
            continue;
        }
        // 上游 select_devices() 只调一次 load_super()（guess_super 选好 supertype），
        // 两种持久格式最后都变成同一个 mdinfo。候选先按 1.x 的三个位置扫，扫不到
        // 才退到盘尾 64KiB 的 0.90。load_super1/load_super0 都不比超级块校验和
        // （super1.c:2315-2337 只查 magic/major_version/super_offset，super0.c:1055-1069
        // 只查 magic/major_version），所以 csum 坏了的盘照样“认出身份”；把它加进阵列
        // 时是内核在 super_1_load/super_90_load 里比 csum 后拒绝（drivers/md/md.c:1322
        // 与 1759），上游因此打 “failed to add %s to %s: Invalid argument”（g90 A3、
        // g91 N6/N7）。第三个元素是这块盘定下来的 `st`（super1 的 minor_version 是命中
        // 位置，super0 的是 sb->minor_version）。
        let mut member: Option<(Superblock, i32, ForcedLayout)> = None;
        // conf_test_metadata/match_home 收到的版本串是 ss->name，1.0/1.1/1.2 都叫
        // "1.x"，0.90 叫 "0.90"（Assemble.c:312 那句文案里的 %s 也是它）。
        let mut metadata_name = "";
        match Superblock::read(&path) {
            Ok(superblock) => {
                let layout = ForcedLayout::Super1(super1_minor(&superblock));
                member = Some((superblock, -1, layout));
                metadata_name = "1.x";
            }
            Err(error) => {
                match Super0::read(&path) {
                    Ok(super0) => {
                        // super1.c:990 把 1.x 的 array.md_minor 固定成 -1，super0.c:426
                        // 才是真实的 sb->md_minor。st->minor_version 是另一个字段
                        // （super0.c:1074 取 sb->minor_version，写时固定 90）。
                        let md_minor = i32::try_from(super0.md_minor).unwrap_or(-1);
                        let layout =
                            ForcedLayout::Super0(i32::try_from(super0.minor_version).unwrap_or(-1));
                        member = Some((super0.to_assembly_superblock(), md_minor, layout));
                        metadata_name = "0.90";
                    }
                    Err(_) => {
                        scope.used.insert(identity.clone());
                        if inargv {
                            return Err(error);
                        }
                    }
                }
            }
        }
        if let Some((superblock, md_minor, layout)) = member {
            // devid_policy(rdev)（policy.c:465-475）在 AUTO 门与 “收下这块盘” 两处各会
            // 调一次，谁先到算谁；`POLICY metadata=<乱写>` 那句 pr_err 就挂在这次调用里
            // （g87 Z6：它早于门文案），同一条规则只报一句。
            let mut policy_taken = false;
            if auto_assem && committed.is_none() {
                // Assemble.c:312-319（组件分支）：自动装配时先过 AUTO 门，位置早于
                // ident_matches（Assemble.c:448）。上游只在 st==NULL——也就是这一轮还没
                // 收下任何成员、也没用 -e 钉住布局——时查这道门；门文案受
                // report_mismatch 管（g77 a1/a2 实测 -v 时逐盘各打一句）。
                let mut rules = auto_rules.clone();
                rules.extend(device_auto_for(&path, &mut probe_notes));
                policy_taken = true;
                if !crate::superblock::conf_test_metadata(
                    metadata_name,
                    crate::superblock::metadata_matches_homehost(
                        metadata_name,
                        &superblock.name,
                        &superblock.array_uuid,
                        home_host().name.as_deref(),
                    ),
                    &rules,
                ) {
                    // Assemble.c:317-319：AUTO 门拒掉的盘同样是 used=2，后面几轮不会再提它。
                    scope.used.insert(identity.clone());
                    if report_mismatch {
                        probe_notes.push_str(&format!(
                            "mdadm: {spelling} has metadata type {metadata_name} for which auto-assembly is disabled\n"
                        ));
                    }
                    continue;
                }
            }
            // 上游 ident_matches()（Assemble.c:436-441）：ident 不匹配只是丢掉这块盘。
            if let Some(line) = ident_member_mismatch(command, &spelling, &superblock, md_minor) {
                if report_mismatch {
                    probe_notes.push_str(&line);
                }
                continue;
            }
            // Assemble.c:476-481：ident 全过之后才试独占打开。内核把在役阵列的成员盘按
            // FMODE_EXCL 扣住，所以已活动阵列的盘在这里就是 “is busy - skipping”；used
            // 保持不变，同一份 devlist 之外的那一轮还会再打一次（g78 s0/s8）。
            if exclusive_read_open(&path).is_err() {
                if report_mismatch {
                    probe_notes.push_str(&format!("mdadm: {spelling} is busy - skipping\n"));
                }
                continue;
            }
            // Assemble.c:484 起：第一块收下的盘定下 st，compare_super 不合的盘在自动装配
            // 下原样留给下一轮（used 不变），非自动装配是硬错误（Assemble.c:531-540）。
            if scope.anchor {
                match anchor {
                    None => anchor = Some(superblock.array_uuid),
                    Some(uuid) if uuid != superblock.array_uuid => {
                        if auto_assem {
                            continue;
                        }
                        return Err(RaidError::Command {
                            code: 1,
                            stderr: format!(
                                "{probe_notes}mdadm: superblock on {spelling} doesn't match others - assembly aborted\n"
                            ),
                        });
                    }
                    Some(_) => {}
                }
            }
            // Assemble.c:483-486：第一块收下的盘定下 st，后面每一块都只按这一种布局
            // 探测（`tst = dup_super(st)`），也因此不再走 AUTO 门。
            committed.get_or_insert(layout);
            // Assemble.c:489-497：uuid 全 0 的盘是悬浮备盘（used=3），锚点就算已经定在它
            // 身上也不能靠它定义一台阵列。
            if scope.anchor && superblock.array_uuid == [0u8; 16] {
                scope.used.insert(identity);
                continue;
            }
            let group = groups.entry(superblock.array_uuid).or_default();
            // kpartx 映射与内核分区节点可能指向同一成员，扫描时按设备 UUID 去重。
            if scanning
                && group.iter().any(|member: &AssemblyMember| {
                    member.superblock.device_uuid == superblock.device_uuid
                })
            {
                continue;
            }
            if !policy_taken {
                // Assemble.c:545-551 的 loop: 标签：`if (!pol) pol = devid_policy(rdev)`
                // ——没走过 AUTO 门（st 已定、或者压根不是自动装配）却在末尾 used=1 的盘，
                // 在这里也会算一次设备策略。
                let _ = device_auto_for(&path, &mut probe_notes);
            }
            group.push(AssemblyMember {
                path,
                superblock,
                metadata: metadata_name,
            });
            // Assemble.c:542 的 tmpdev->used = 1：同一份 devlist 的下一轮要静默跳过它。
            scope.used.insert(identity);
        }
    }
    if groups.is_empty() {
        // 上游 select_devices() 找不到任何可用超级块时不输出“没找到”，直接由
        // Assemble.c:1461 的 `!st || !st->sb || !content` 返回 2（只剩探测期的文案）；
        // “No arrays found in config file[/ automatically]” 两句是 scan_assemble() 的收尾
        // （mdadm.c:1771-1779），不属于单次 Assemble。
        if incremental {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: no devices found for assembly\n".into(),
            });
        }
        return Err(RaidError::Command {
            code: 2,
            stderr: probe_notes,
        });
    }

    let requested_uuid = command.option("--uuid").map(parse_uuid).transpose()?;
    // Assemble.c:141 的 ident_matches 例外：--update=uuid 时整道 uuid 门都不走（这条命令
    // 的意思就是把成员盘的 uuid 改成 --uuid 给的值），所以 --uuid 不能拿来当分组过滤。
    let skip_uuid_gate = command.option("--update") == Some("uuid");
    if let Some(uuid) = requested_uuid.filter(|_| !skip_uuid_gate) {
        groups.retain(|_, members| {
            members
                .iter()
                .any(|member: &AssemblyMember| same_uuid_text(&member.superblock, &uuid))
        });
        if groups.is_empty() {
            // 正常到不了这里（ident 过滤在 ident_member_mismatch 里已经跑过），只剩
            // --update=uuid 那条例外；与上面同理，上游仍是 return 2。
            return Err(RaidError::Command {
                code: 2,
                stderr: probe_notes,
            });
        }
    } else if !scanning && groups.len() != 1 {
        return Err(RaidError::Validation(
            "指定设备属于多个阵列；请使用 --uuid 或 --scan".into(),
        ));
    }

    let active_arrays = discover_arrays();
    // Assemble.c:1490-1506：先 map_lock+map_read（锁不上只多一句提示），再按 uuid 查
    // map；--update=uuid 是唯一跳过这一步的取值。
    let assembly_map = map_entries();
    let mut occupied: BTreeSet<String> = active_arrays
        .iter()
        .map(|array| array.name.clone())
        .collect();
    // find_free_devnm()/mddev_busy() 用的“已占用”只看 /proc/mdstat，未启动的 inactive
    // 阵列也算占用；候选另外叠了一层 active_arrays，保证两轮之间不会重复取名。
    let mut busy: BTreeSet<String> = mdstat_entries(&mdstat_text()).keys().cloned().collect();
    busy.extend(occupied.iter().cloned());
    // Assemble.c:1418 的 start_partial_ok：--force、成员盘来自 conf/扫描（上游传的
    // devlist==NULL）或自动装配（auto_assem，探测循环上面那个）时，降级也可以直接启动；
    // --no-degraded（runstop=-1）那么把它关掉。
    let start_partial_ok =
        !no_degraded && (force || scanning || command.member_devices().is_empty() || auto_assem);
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
            // map 里登了这台（并且还在 /proc/mdstat）时，上游打的是 map 记录的
            // chosen_name，不是 /dev/mdN；map 没记到（非持久、外部元数据）才退回
            // 候选原有的提示。--update=uuid（Assemble.c:1490 的 `mp = NULL`）是唯一跳过
            // 这一步的取值，意图就是把同 uuid 的另一组盘装配成第二台阵列。
            let already_mapped = if command.option("--update") == Some("uuid") {
                None
            } else {
                map_by_uuid(&assembly_map, map_superblock_uuid(&array_uuid), &busy)
            };
            if let Some(entry) = already_mapped {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: Found some drive for an array that is already active: {}\nmdadm: giving up.\n",
                        entry
                            .path
                            .clone()
                            .unwrap_or_else(|| format!("/dev/{}", entry.devnm))
                    ),
                });
            }
            return Err(RaidError::ArrayActive(existing.path.clone()));
        }
        let members = select_assembly_members(members)?;
        validate_assembly_geometry(&members)?;
        // 成员够不够启动不在这里拦：Assemble.c:1174-1178 是在 ADD_NEW_DISK 循环之后用
        // enough() 判定的，不够时走 1313-1335 的 “assembled from N drives … not enough to
        // start the array.” 退 1（--run 时则是 RUN_ARRAY 失败那两句），VM g111 已逐个对齐。

        let (array, chosen) = if requested_array.is_some() {
            // Assemble.c:1533-1572：给了阵列名就不是自动装配（auto_assem=0），trustworthy
            // 一律 LOCAL，成员超级块名里的 host: 前缀在 1560 剥掉后当 create_mddev 的
            // name。阵列节点此刻往往还不存在（/dev/md/<name> 是 udev 等阵列 active 之后
            // 才建的链，节点本身也可能已被 remove 事件删掉），所以 devnm 要像
            // create_mddev 那样现申请，chosen 才是命令行那个拼写。
            let dev = command.array().unwrap_or_default();
            let raw = members
                .first()
                .map_or("", |member| member.superblock.name.as_str());
            let name = raw.split_once(':').map_or(raw, |(_, tail)| tail);
            let naming = mddev_naming(
                dev,
                (!name.is_empty()).then_some(name),
                autof,
                TRUSTWORTHY_LOCAL,
                &busy,
            )?;
            let devnm = mddev_preferred_devnm(&naming, &busy)?;
            let chosen = mddev_predict_chosen(dev, &naming, &devnm);
            if occupied.contains(&devnm) || md_array_is_active(&devnm) {
                // Assemble.c:1583-1599：create_mddev 拿回来的节点已经被别的阵列占用，
                // 只打这一句（mddev 就是 chosen_name），不补 “needed for” 那一行，因为
                // 它要求成员盘是自动装配扫出来的（auto_assem）。
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!("mdadm: {chosen} already active, cannot restart it!\n"),
                });
            }
            (PathBuf::from(format!("/dev/{devnm}")), chosen)
        } else if let Some(member) = members.first() {
            assembly_naming(
                member.metadata,
                &member.superblock.name,
                &member.superblock.array_uuid,
                &busy,
                has_ident,
                &assembly_map,
            )?
        } else {
            let array = next_md_array_path(&busy)?;
            let chosen = array.display().to_string();
            (array, chosen)
        };
        let name = md_name(&array)?;
        occupied.insert(name.clone());
        busy.insert(name);
        for member in &members {
            DeviceNumber::from_path(&member.path)?;
        }
        let raid_disks = members
            .first()
            .map_or(0, |member| member.superblock.assembly_raid_disks());
        let (available, rebuilding, spares, slots) =
            assembly_counts(&assembly_order(&members, raid_disks), &members, raid_disks);
        // req_cnt 是 content->array.working_disks（Assemble.c:1172），也就是超级块里
        // 记着“本阵列应有几块在役盘”：先 --fail/--remove 过一块盘的 raid1，拿回
        // 来的 working_disks 仍是 2，所以不带 --run 的降级装配不会启动。
        let expected = members
            .iter()
            .map(|member| member.superblock.working_disks())
            .max()
            .unwrap_or(0);
        let level = members.first().map_or(-1, |member| member.superblock.level);
        let layout = members.first().map_or(0, |member| member.superblock.layout);
        // clean = content->array.state & 1（Assemble.c:1642）：1.x 的 state 就是
        // “resync_offset == MaxSector”（super1.c:1000），0.90 是 MD_SB_CLEAN（super0.c:430），
        // 两者在候选里都已经折进 resync_offset。
        let clean = members
            .first()
            .is_some_and(|member| member.superblock.resync_offset == MAX_SECTOR);
        let enough_clean = enough_slots(level, raid_disks, layout, true, &slots);
        let enough_actual = enough_slots(level, raid_disks, layout, clean, &slots);
        plans.push(AssemblyPlan {
            array,
            chosen,
            members,
            available,
            rebuilding,
            raid_disks,
            spares,
            enough_clean,
            enough_actual,
            expected,
            slots,
            clean,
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
    // mdadm.c:1429-1455 多个阵列时 rv |= Assemble()，assemble_group 的 0/1/2 就是
    // 单个阵列的退出码（未启动为 1，--no-degraded 拦住为 2）。
    let mut exit_code = 0i32;
    let result = (|| -> Result<()> {
        for mut plan in plans {
            // 上游按阵列逐个处理：Assemble.c:1917 的回滚只清理失败的那一个阵列，
            // 之前装配成功的保持运行，所以待回滚列表每个计划重新计数。
            configured.clear();
            // 下面几处提示都用 chosen，而 plan.members 会被逐台比对，先取出来。
            let chosen = plan.chosen.clone();
            // ADD_NEW_DISK 失败会按 Assemble.c:1103-1107 扣这两个计数。
            let mut available = plan.available;
            let mut raid_disks = plan.raid_disks;
            let mut spares = plan.spares;
            // RUN_ARRAY 失败文案里的 level 0 提示需要它（上游看的是 content->array.level，
            // 同样是从超级块汇总来的），下面会逐台比对 plan.members，先取出来。
            let mut level = plan
                .members
                .first()
                .map_or(-1, |member| member.superblock.level);
            // Assemble.c:1098-1102 的 RAID0 提示还要看 content->array.layout。
            let mut layout = plan
                .members
                .first()
                .map_or(0, |member| member.superblock.layout);
            // Assemble.c:1047 的 set_array_info（util.c:1892-1910）只把超级块风格告知
            // 内核（raid_disks=0 分支），major/minor 取的是 getinfo_super* 交回的
            // array.major_version/minor_version：1.x 是 1/0|1|2（super1.c:2222-2248 按
            // 命中的偏移决定 minor，不看盘里的 super_offset 字段），0.90 是 0/90。
            // 写死 1/2 会让 1.0 的 --detail Metadata Version 分叉，写死 major=1 更会让
            // 内核按 1.x 位置去读盘尾只有 0.90 超级块的阵列。
            // Assemble.c:1900-1904：--update=metadata 跑完（1.x 会在 update_super1 就退
            // 出去，到不了这里）后 content->array 被改算成 1/0，SET_ARRAY_INFO 也因此告诉
            // 内核按 1.x 尾部位置读盘——那份 1.0 就是刚才 store_super0 写下去的。
            let metadata_update = command.option("--update") == Some("metadata");
            let (major, minor) = if metadata_update {
                (1, 0)
            } else {
                plan.members.first().map_or((1, 2), |member| {
                    (
                        member.superblock.major_version as i32,
                        member.superblock.minor as i32,
                    )
                })
            };
            // create_mddev 的尾段（mdopen.c:336-451）：先试 new_array 让内核把 mddev 建
            // 出来，只有 !udev_is_available() 才由 mdadm 自己补 /dev/<devnm> 节点，最后
            // 一律 open_dev_excl() 按 MAJ:MIN 拿独占 fd。候选原来在这里无条件 mknod +
            // open_block()，那个节点 udev 并不认识，停阵之后就留在 /dev 上（VM g66 n14
            // 的唯一残差）。
            let name = plan
                .array
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| RaidError::Validation("阵列设备路径无效".into()))?
                .to_string();
            // Assemble.c:1572 也是先走 create_mddev，new_array 写不进去的两行提示排在
            // “has been started …” 之前（mdopen.c:124）；create_mddev 自己 mknod 后的
            // chown/chmod perror 又排在回退提示之后（mdopen.c:404-408）。
            let notes = new_array_fallback_notes(&name);
            let perm_notes = ensure_md_device(&plan.array, node_permissions())?;
            messages.push(format!("{}{}", notes, perm_notes.concat()));
            let mut file = match open_md_array(&name) {
                Some(file) => file,
                None => {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: format!("mdadm: unexpected failure opening /dev/{name}\n"),
                    })
                }
            };
            // Assemble.c:1600-1601 的 “just incase it was started but has no content”：
            // create_mddev 一拿到 mdfd 就无条件补一次 STOP_ARRAY，返回值也不看。它的
            // 真正作用是解掉内核给新 mddev 上的“保活”锁：固定 devnum 走
            // md.c:846-855 mddev_alloc 时拿到 hold_active=UNTIL_IOCTL，而
            // __mddev_put(md.c:701-705) 只要 hold_active 非 0 就不销毁未配置的 mddev；
            // md_ioctl() 的 unlock 段（md.c:8062-8065）会把非 -EINVAL 的任意 ioctl 当作
            // “已经有人管过这台了”，把 UNTIL_IOCTL 归零。VM g144 strace 实测：上游在
            // 失败点之前只有 `ioctl(4, STOP_ARRAY, 0) = 0` 这一个针对 md127 的动作，
            // 候选原来不发，于是装配失败退出后 /sys/block/md127 留着 state=clear 的
            // 残壳（g143 S/G/B 族 8 例的唯一差异，T0 也确认裸 new_array 的壳不会自己消
            // 失，是被 --stop 带走的）。
            stop_array_raw(&file);
            // Assemble.c:1616 的 load_devices 就在 create_mddev(1572)/STOP_ARRAY(1601) 之后、
            // set_array_info（start_array 里的 1047）之前：--update 改写失败时上游
            // devcnt<0 → mdfd=-3 → goto out，既没 SET_BITMAP_FILE 也没 STOP_ARRAY，而此
            // 时的 configured 还是空，正好对上候选“不进回滚列表”的语义。
            let update_notes = apply_assemble_update(
                command,
                &mut plan.members,
                &file,
                bitmap_handle.as_ref(),
                &chosen,
            )?;
            if !update_notes.is_empty() {
                messages.push(update_notes.concat());
            } else if verbosity(command) > 0 {
                // 没走 --update 时 load_devices 也会逐台报成员身份（Assemble.c:768-771），
                // 位置就在 create_mddev 的两句提示之后、start_array 之前。
                let mut text = String::new();
                for member in &plan.members {
                    let _ = writeln!(
                        text,
                        "mdadm: {} is identified as a member of {chosen}, slot {}.",
                        member.path.display(),
                        member.superblock.role() as i16
                    );
                }
                messages.push(text);
            }
            // Assemble.c:1641/1763：load_devices 改写完成后 content->array 是从（刚刚被
            // --update 改过的）超级块重新 getinfo_super 出来的，而 avail[]/okcnt/
            // desired_state 三处都按新盘数算（Assemble.c:1645/1698/1784）。只有
            // revert-reshape 会真的改到几何（super1.c:1549-1570 把 raid_disks、layout、
            // chunk 全部换向），所以只在这一支重取。
            if command.option("--update") == Some("revert-reshape") {
                if let Some(head) = plan.members.first() {
                    let reshape = ReshapeContent::from(&head.superblock);
                    raid_disks = reshape.raid_disks as u32;
                    level = head.superblock.level;
                    layout = head.superblock.layout;
                }
                let (ok, rebuilding, spare, fresh) = assembly_counts(
                    &assembly_order(&plan.members, raid_disks),
                    &plan.members,
                    raid_disks,
                );
                plan.raid_disks = raid_disks;
                plan.slots = fresh.clone();
                available = ok;
                plan.available = ok;
                plan.rebuilding = rebuilding;
                spares = spare;
                // req_cnt 也来自重读的那份超级块（Assemble.c:1641 getinfo_super → 1172
                // 的 content->array.working_disks）：revert 把 raid_disks 改小之后，期望
                // 在役盘数跟着变小，否则 available >= expected 永不成立（VM g143 g4：上游
                // “started with 3 drives and 1 spare”，候选停在 “need 4 to start”）。
                plan.expected = plan
                    .members
                    .iter()
                    .map(|member| member.superblock.working_disks())
                    .max()
                    .unwrap_or(0);
                plan.enough_clean = enough_slots(level, raid_disks, layout, true, &fresh);
                plan.enough_actual = enough_slots(level, raid_disks, layout, plan.clean, &fresh);
            }
            // Assemble.c:1771-1840：start_array 之前先拿 chosen_drive 那份超级块逐槽
            // 核对成员状态，--force 会改掉盘表并重写 chosen。best[]/chosen_drive 这张表
            // 同时决定下面 ADD_NEW_DISK 的加盘次序（Assemble.c:1074-1082）。
            let mut order = assembly_order(&plan.members, raid_disks);
            let mut slots = plan.slots.clone();
            // Assemble.c:1413/1723 的 was_forced：只有 force_array 真的抬成过盘才置 1，
            // 它和 okcnt 一起决定启动后的 raid6 sync_action=repair（Assemble.c:1274-1285）。
            let mut was_forced = false;
            // Assemble.c:1718-1724：force_array 排在四个计数之后、选 chosen_drive 之前，
            // 抬上去的盘既进 okcnt/avail，也会让 Assemble.c:1731-1743 的 chosen_drive 换人，
            // 所以改完成员盘要重算整张盘表与四个计数（VM g113 P1-P5）。
            if command.is_flag("--force") {
                let (notes, forced) = force_assembly_events(
                    command,
                    &order,
                    &plan.members,
                    level,
                    layout,
                    raid_disks,
                    &mut slots,
                );
                if !notes.is_empty() {
                    messages.push(notes);
                }
                if !forced.is_empty() {
                    let top = order.top;
                    was_forced = true;
                    for index in &forced {
                        plan.members[*index].superblock.events = top;
                    }
                    order = assembly_order(&plan.members, raid_disks);
                    let (ok, rebuilding, spare, fresh) =
                        assembly_counts(&order, &plan.members, raid_disks);
                    slots = fresh;
                    available = ok;
                    spares = spare;
                    plan.rebuilding = rebuilding;
                    plan.enough_clean = enough_slots(level, raid_disks, layout, true, &slots);
                    plan.enough_actual =
                        enough_slots(level, raid_disks, layout, plan.clean, &slots);
                }
            }
            let chosen_index = order.chosen.unwrap_or(0);
            let state_notes =
                spec_assemble_check(command, &plan.members, &mut order, &chosen, raid_disks);
            if !state_notes.is_empty() {
                messages.push(state_notes);
            }
            // Assemble.c:1846-1894：map_update/start_array 之前先试把 reshape 的 critical
            // section 还原回去。这里用的是 chosen_drive 那份超级块（Assemble.c:1744-1763
            // 重读出来的 content），还原不成就是 goto out：SET_ARRAY_INFO/ADD_NEW_DISK/
            // map_update 都还没跑，也就不会有 Assemble.c:1917 的 STOP_ARRAY。
            let reshape = ReshapeContent::from(&plan.members[chosen_index].superblock);
            let restore_notes =
                reshape_restore_check(command, &reshape, &chosen, &name, &plan.members, &order)?;
            if !restore_notes.is_empty() {
                messages.push(restore_notes);
            }
            // Assemble.c:1047-1052：set_array_info 失败是一句 “failed to set array info
            // for %s: %s” 后直接 return 1（不是通用 ioctl 文案）。start_array 用的就是
            // create_mddev 那个 mdfd，候选也接着用上面 `file`，不能二次打开——
            // open_dev_excl 的 O_EXCL 会把自己挡在门外。
            if let Err(error) = set_array_info_error(&file, major, minor) {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: failed to set array info for {chosen}: {}\n",
                        crate::md_ioctl::strerror(&error)
                    ),
                });
            }
            // Assemble.c:1917-1918：pre_exist==NULL 时 start_array 返回 1 一律补一次
            // STOP_ARRAY，节点回到 metadata_version=none 的空壳；随后 --detail 走的
            // 就是 Detail.c:108 的 “Array associated with md device … does not exist.”
            // 而不是留着 1.2 元数据的 inactive dump。位图挂载失败正是这条路径。
            configured.push(name.clone());
            // Assemble.c:1052-1057：解析阶段打开的位图文件在 set_array_info 之后、
            // ADD_NEW_DISK 之前用 SET_BITMAP_FILE 挂上，失败只有一句 SET_BITMAP_FILE failed.。
            if let Some(bitmap) = bitmap_handle.as_ref() {
                if set_bitmap_file(&file, bitmap.as_raw_fd()).is_err() {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: "mdadm: SET_BITMAP_FILE failed.\n".into(),
                    });
                }
            }
            // Assemble.c:1896-1907：start_array 之前先把目标 md 登进 map，让 udev 一
            // 看到阵列变 active 就能找到它的 /dev/md/<name>；text_version 和 uuid 取的
            // 是 content（汇总后的成员超级块），path 是 create_mddev 交回的 chosen。
            if let Some(member) = plan.members.first() {
                let text_version = if metadata_update {
                    "1.0".to_string()
                } else {
                    superblock_text_version(&member.superblock)
                };
                map_update(
                    &name,
                    &text_version,
                    map_superblock_uuid(&member.superblock.array_uuid),
                    Some(&plan.chosen),
                );
            }
            // Assemble.c:1074-1127：加盘按 best[] 的槽位序逐个走，chosen_drive 挑到最后
            // 加；单台 ADD_NEW_DISK 失败只报一句 strerror 后继续加下一台，并按槽位性质
            // 扣 okcnt/sparecnt（“has been started with N drives” 用的就是扣完的数）。
            let mut position = 0usize;
            while position <= order.bestcnt {
                let index = if position < order.bestcnt {
                    match order.best[position] {
                        Some(index) if index != chosen_index => index,
                        // chosen_drive 这一轮跳过，等 position == bestcnt 时再加
                        Some(_) => {
                            position += 1;
                            continue;
                        }
                        None => {
                            if verbosity(command) > 0
                                && position < raid_disks as usize * 2
                                && position % 2 == 0
                            {
                                messages.push(format!(
                                    "mdadm: no uptodate device for slot {} of {chosen}\n",
                                    position / 2
                                ));
                            }
                            position += 1;
                            continue;
                        }
                    }
                } else {
                    chosen_index
                };
                let Some(member) = plan.members.get(index) else {
                    position += 1;
                    continue;
                };
                let devname = member.path.display().to_string();
                let numbers = DeviceNumber::from_path(&member.path)?;
                let disk = KernelDiskInfo {
                    number: member.superblock.dev_number as i32,
                    major: numbers.major as i32,
                    minor: numbers.minor as i32,
                    raid_disk: order.devices[index].raid_disk,
                    state: order.devices[index].state,
                };
                if let Err(error) = add_new_disk_error(&file, disk) {
                    let mut note = format!(
                        "mdadm: failed to add {devname} to {chosen}: {}\n",
                        crate::md_ioctl::strerror(&error)
                    );
                    if error.raw_os_error() == Some(libc::EINVAL) && level == 0 && layout != 0 {
                        note.push_str(
                            "       Possibly your kernel doesn't support RAID0 layouts.\n",
                        );
                        note.push_str("       Please upgrade.\n");
                    }
                    messages.push(note);
                    if position < raid_disks as usize * 2 || position == order.bestcnt {
                        available = available.saturating_sub(1);
                    } else {
                        spares = spares.saturating_sub(1);
                    }
                } else if verbosity(command) > 0 {
                    // Assemble.c:1111-1118：最后的 replacement 后缀候选不建模（best[] 里
                    // 不会有奇数槽），只带得上“掉队”那一句。
                    messages.push(format!(
                        "mdadm: added {devname} to {chosen} as {}{}\n",
                        disk.raid_disk,
                        if order.devices[index].uptodate {
                            ""
                        } else {
                            " (possibly out of date)"
                        }
                    ));
                }
                position += 1;
            }
            // Assemble.c:1174-1178：--run 无条件启动（RUN_ARRAY 失败再说）；否则要同时满
            // 足“级别冗余够（enough() 用的是装配前算好的 avail[]，ADD_NEW_DISK 失败不改
            // 它）”与“扣完失败盘的 okcnt + 重建数 >= working_disks 或允许部分启动”。判定
            // 必须在上面的加盘循环之后，否则 --add 掉一台的成员盘会被计划期的 available
            // 蒙过去，本该 “need all 2 to start it (use --run to insist).” 的降级不启动
            // 变成直接 RUN_ARRAY（VM g90 A1/A3/A4、g91 N7）。
            let start = command.is_flag("--run")
                || (plan.enough_actual
                    && (available + plan.rebuilding >= plan.expected || start_partial_ok));
            if start {
                // Assemble.c:1184-1196：reshape 在途、又不是“NEW_OFFSET 不用备份”那一种，
                // 且 delta_disks<=0（关键区在末尾、还得靠备份才能做完）时，上游先卡
                // --backup-file：没给就是三行 pr_err 后 return 1，RUN_ARRAY 一发不出；
                // 给了则 array_state=readonly + Grow_continue（候选不搬数据，报真实缺口）。
                if reshape.active != 0
                    && reshape.active & RESHAPE_NO_BACKUP == 0
                    && reshape.delta_disks <= 0
                {
                    if command.option("--backup-file").is_some() {
                        return Err(RaidError::Unsupported(
                            "原生后端不实现 Grow_continue() 的 reshape 续做（Grow.c:3401-3520）\
                             ，无法配合 --backup-file 装配在途阵列"
                                .into(),
                        ));
                    }
                    let mut text = format!(
                        "mdadm: {chosen}: Need a backup file to complete reshape of this array.\n\
                         mdadm: Please provided one with \"--backup-file=...\"\n"
                    );
                    if command.option("--update") == Some("revert-reshape") {
                        text.push_str(
                            "mdadm: (Don't specify --update=revert-reshape again, that part succeeded.)\n",
                        );
                    }
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: text,
                    });
                }
                if readonly {
                    write_sysfs(&name, "array_state", "readonly")?;
                }
                if let Err(error) = run_array(
                    &file,
                    RunArraySite::Assemble {
                        // Assemble.c:1180-1260 的 RUN_ARRAY 失败文案用的是 mddev，而
                        // mddev 在 start_array 里就是 create_mddev 交回的 chosen_name。
                        dev: chosen.clone(),
                        level,
                    },
                ) {
                    // Assemble.c:1293-1299：RUN_ARRAY 失败还要按 enough() 补一句原因，用的
                    // 仍是装配前那张 avail[]（VM g111 C2/D1/E1、g113 P9）。
                    let extra = if !plan.enough_clean {
                        "mdadm: Not enough devices to start the array.\n"
                    } else if !plan.enough_actual {
                        "mdadm: Not enough devices to start the array while not clean - consider --force.\n"
                    } else {
                        ""
                    };
                    return Err(match error {
                        RaidError::Command { code, mut stderr } => {
                            stderr.push_str(extra);
                            RaidError::Command { code, stderr }
                        }
                        other => other,
                    });
                }
                // Assemble.c:1210：RUN_ARRAY 之后无条件 reopen_mddev(mdfd)，把 create_mddev
                // 那个 open_dev_excl 的 O_EXCL 丢掉 —— close + open_dev() 重开同一 MAJ:MIN
                // （util.c:2278-2290 → 1123-1126 open_dev 就是 O_RDONLY → 1076-1111 dev_open
                // 一律补 O_DIRECT）。上游在 Assemble.c 里从不发 RESTART_ARRAY_RW（`grep
                // RESTART_ARRAY_RW *.c` 只有 Create.c:1310、Grow.c:3071、Manage.c:101 的
                // Manage_ro 三处），候选先前拿那发 ioctl 顶替 reopen；它是彻底的空操作：
                // restart_array() 在 md.c:6449-6455 的 `md_is_rdwr()` 门上就返 -EBUSY，走不到
                // 6471-6476 那三句 kick（mddev->ro 不会被改），VM g140 用旧构件 strace 实测到
                // 的就是 `ioctl(.., RESTART_ARRAY_RW) = -1 EBUSY`。所以 parity-v49
                // force-r6d-run 的分叉不在这里，而是内核自己 action_store 的 -EBUSY 竞态
                // （md.c:5152-5227，取证见 docs/feature-audit.md §22）；改成真 reopen 后 g138
                // 复跑，两侧 strace 的 `openat("/dev/.tmp.md.<pid>:9:127", O_RDONLY|O_DIRECT)`
                // 形状一致且 `write(fd, "repair", 6) = 6`。read-auto→active 的转换交给内核在
                // 第一个写 bio 时做（md_write_start，md.c:8851-8857）。
                if let Some(reopened) = reopen_md_array(&name) {
                    file = reopened;
                }
                // Assemble.c:1274-1285：raid6 且“恰好缺一台 + 这一轮真抬过盘”时把
                // sync_action 写成 repair。缺的那台留下的奇偶校验不能信，上游不是走
                // recovery/check 而是整条带重算 parity；sysfs_set_str 的返回不校（上游只
                // 判 sra 是否拿到）。VM g119 实测两侧的 sync_action/md 事件。
                if level == 6 && was_forced && available + 1 == raid_disks as usize {
                    let _ = write_sysfs(&name, "sync_action", "repair");
                }
            }
            // 上游 Assemble.c 的三个出口：启动成功（verbose>=0 才提示）、--no-degraded
            // 拦住（1303-1310，不受 verbose 约束，退 2）、默认降级未启动（1312-1337，
            // verbose>=-1 才提示，退 1）。
            let mut line = String::new();
            if start {
                if verbosity(command) >= 0 {
                    // Assemble.c:1214-1230：“/dev/md124 has been started with 2 drives.”，
                    // 降级时补 (out of N)，重建/备盘分别补 “and N rebuilding”“and N spare(s)”。
                    let _ = write!(
                        line,
                        "mdadm: {} has been started with {} drive{}",
                        chosen,
                        available,
                        if available == 1 { "" } else { "s" }
                    );
                    if available < raid_disks as usize {
                        let _ = write!(line, " (out of {raid_disks})");
                    }
                    if plan.rebuilding > 0 {
                        let _ = write!(
                            line,
                            "{} {} rebuilding",
                            if spares > 0 { "," } else { " and" },
                            plan.rebuilding
                        );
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
                }
            } else if no_degraded {
                let _ = write!(
                    line,
                    "mdadm: {} assembled from {} drive{}",
                    chosen,
                    available,
                    if available == 1 { "" } else { "s" }
                );
                if available != raid_disks as usize {
                    let _ = write!(line, " (out of {raid_disks})");
                }
                line.push_str(", but not started.\n");
                exit_code |= 2;
            } else if verbosity(command) >= -1 {
                let _ = write!(
                    line,
                    "mdadm: {} assembled from {} drive{}",
                    chosen,
                    available,
                    if available == 1 { "" } else { "s" }
                );
                if plan.rebuilding > 0 {
                    let _ = write!(
                        line,
                        "{} {} rebuilding",
                        if spares > 0 { "," } else { " and" },
                        plan.rebuilding
                    );
                }
                if spares > 0 {
                    let _ = write!(
                        line,
                        " and {} spare{}",
                        spares,
                        if spares == 1 { "" } else { "s" }
                    );
                }
                // Assemble.c:1321-1335 的三种原因：冗余不够、不 clean 时不够（考
                // --force）、只 --run 能拦着的部分启动。
                if !plan.enough_clean {
                    line.push_str(" - not enough to start the array.\n");
                } else if !plan.enough_actual {
                    line.push_str(
                        " - not enough to start the array while not clean - consider --force.\n",
                    );
                } else if plan.expected == raid_disks as usize {
                    let _ = write!(
                        line,
                        " - need all {raid_disks} to start it (use --run to insist).\n"
                    );
                } else {
                    let _ = write!(
                        line,
                        " - need {} to start (use --run to insist).\n",
                        plan.expected
                    );
                }
                exit_code |= 1;
            }
            if !line.is_empty() {
                messages.push(line);
            }
            // Assemble.c:1919-1923：只有 rv==0（阵列真起来了）才 wait_for(chosen_name,
            // mdfd)，等 udev 按 map 里的名字把 /dev/md/<name> 建出来，等不到多一行
            // “timeout waiting for …”。缺了这一步，紧跟其后的 --detail 就会在链接还没
            // 建好时读到 ENOENT（VM g66 n15）。
            if start {
                messages.push(wait_for_node(&chosen, &file).unwrap_or_default());
            }
            // Assemble.c:1917-1918：start_array 返 1（“成员都挂上了但没启动”）且节点不是
            // 预先存在时，上游紧接着补一次 STOP_ARRAY，把 ADD_NEW_DISK 进去的盘退回去，
            // 节点回到 array_state=clear；--no-degraded 的 rv=2 分支不回滚。
            if !start && !no_degraded {
                let _ = stop_array(&file, false);
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        for name in configured {
            if let Some(file) = open_md_array(&name) {
                let _ = stop_array(&file, false);
            }
        }
        // 堆到现在的逐盘播报（new_array 提示、--update、wrong state、failed to add）必须
        // 排在错误自己那行之前，否则 --update=sparc2.2 碰上 ADD_NEW_DISK 失败时会把
        // “adjusting superblock …” 整段吐掉。
        return Err(prefix_native_notes(
            error,
            &format!("{probe_notes}{}", messages.concat()),
        ));
    }
    Ok(CommandOutput {
        stdout: String::new(),
        stderr: format!("{bitmap_note}{probe_notes}{}", messages.concat()),
        exit_code,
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
    let devices: Vec<PathBuf> = if scanning && command.member_devices().is_empty() {
        // 给了设备名时上游连 conf_get_devs() 都不调，--scan 只是被忽略。
        examine_scan_devices(command)?
    } else {
        // Examine.c:64 是 open(dv->devname, O_RDONLY)，命令行怎么写就怎么开，
        // 所以这里不能补 /dev/ 前缀，否则 “cannot open md9” 会变成 “/dev/md9”。
        command
            .member_devices()
            .iter()
            .map(|value| PathBuf::from(*value))
            .collect()
    };
    if brief_requested(command) {
        return examine_brief(&devices, scanning, verbosity(command) > 0);
    }
    let mut output = String::new();
    // Examine.c:55-117：rv 只在 “设备打不开” 和 “guess_super 认不出 supertype” 两处
    // 置 1；`-e` 锁定布局时 load_super 失败只是 “这台没有请求的元数据版本”，那些
    // pr_err 行照样输出但退出码仍是 0，所以文案与退出码要分成两个累加器。
    let mut stderr = String::new();
    let mut failed = false;
    let forced = command
        .option("--metadata")
        .and_then(forced_metadata_layout);
    for path in devices {
        if let Some(layout) = forced.as_ref() {
            let spelling = path.display().to_string();
            // Examine.c:71 走 dev_open()（util.c:1086 无条件加 O_DIRECT），字符设备
            // 在打开这一步就是 EINVAL，轮不到后面的 “No md superblock detected”。
            let file = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECT)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) => {
                    if !scanning {
                        stderr.push_str(&format!(
                            "mdadm: cannot open {spelling}: {}\n",
                            os_error_text(&error)
                        ));
                        failed = true;
                    }
                    continue;
                }
            };
            // Examine.c:93-95：(c->brief||c->scan) 时 devname 传 NULL，探测行一句都不打。
            let (outcome, detail) = forced_super_load(&file, &spelling, layout);
            if !scanning {
                stderr.push_str(&detail);
            }
            if !matches!(outcome, SuperLoad::Found) {
                continue;
            }
            // 探测通过后按正常 supertype 输出（Examine.c:122 起）：0.x 与 1.x 各自
            // 的格式化器就是非强制路径上已经在用的那两个。
            match layout {
                ForcedLayout::Super0(_) => {
                    if let Ok(superblock) = Super0::read(&path) {
                        output.push_str(&if command.is_flag("--export") {
                            superblock.examine_export_output()
                        } else {
                            superblock.format_examine(&path)
                        });
                    }
                }
                ForcedLayout::Super1(_) => {
                    if let Ok(superblock) = Superblock::read(&path) {
                        output.push_str(&if command.is_flag("--export") {
                            superblock.examine_export_output()
                        } else {
                            superblock.examine_output(&path)?
                        });
                    }
                }
            }
            continue;
        }
        // Examine.c:71 的 dev_open()（util.c:1088）无条件加 O_DIRECT：字符设备（/dev/null）
        // 在打开这一步就 EINVAL，轮不到后面的“读不到超级块”；--scan 时只记错不出文案
        //（Examine.c:73 的 if (!c->scan)）。
        if let Err(error) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(&path)
        {
            if !scanning {
                stderr.push_str(&format!(
                    "mdadm: cannot open {}: {}\n",
                    path.display(),
                    os_error_text(&error)
                ));
                failed = true;
            }
            continue;
        }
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
                    stderr.push_str(&format!("mdadm: {reason}\n", reason = examine_error(&path)));
                    failed = true;
                }
            },
        }
    }
    Ok(CommandOutput {
        stdout: output,
        exit_code: if failed { 1 } else { 0 },
        stderr,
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

/// 上游 `mdadm --examine-badblocks`（Examine.c:ExamineBadblocks +
/// super1.c:examine_badblocks_super1）：只读成员盘 v1 超级块的坏块日志。头部
/// 三种状态（未配置 / 空 / 有内容）都走标准输出并以退出码 0 结束，只有设备打不开、
/// 读不到超级块或日志读取失败才记错并以退出码 1 结束；逐设备容错与 --examine 一致。
/// 注意活动阵列本身读不到 v1 超级块（元数据在成员盘上），两侧都报“无超级块”。
fn examine_badblocks(command: &MdCommand) -> Result<CommandOutput> {
    let scanning = command.is_flag("--scan");
    let devices: Vec<PathBuf> = if scanning {
        // mdadm.c:1542-1559：--examine-badblocks 把 devmode 设成 ExamineBB（不是 'E'），
        // 所以它从不请 conf_get_devs()，没设设备就是 “No devices given.” + exit(2)。
        if command.member_devices().is_empty() {
            return Err(RaidError::Command {
                code: 2,
                stderr: "mdadm: No devices given.\n".to_string(),
            });
        }
        command
            .member_devices()
            .iter()
            .map(|value| PathBuf::from(*value))
            .collect()
    } else {
        command
            .member_devices()
            .iter()
            .map(|value| PathBuf::from(*value))
            .collect()
    };
    let mut output = String::new();
    let mut errors = String::new();
    let mut failed = false;
    for path in devices {
        // 上游 ExamineBadblocks 用的是 dev_open(devname, O_RDONLY)（Examine.c:196 +
        // util.c:1086 那句 `flags |= O_DIRECT`）：路径不是 “MAJ:MIN” 写法时就是
        // open(dev, O_RDONLY|O_DIRECT)，所以字符设备（/dev/null）在打开这一步就 EINVAL
        // → Examine.c:198 的 “cannot open %s: %s”，而普通文件能打开、只是 guess_super
        // 认不出超级块 → Examine.c:208 那句不带句点的 “No md superblock detected on %s”
        //（带句点的是 Examine.c:106）。候选原来用 open_block_readonly 会把普通文件也
        // 拦下，VM g67 root 实测就错报了 --examine 那条带句点的文案。
        let probed = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(&path);
        if let Err(error) = probed {
            if !scanning {
                errors.push_str(&format!(
                    "mdadm: cannot open {}: {}\n",
                    path.display(),
                    os_error_text(&error)
                ));
            }
            failed = true;
            continue;
        }
        drop(probed);
        let file = match OpenOptions::new().read(true).open(&path) {
            Ok(file) => file,
            Err(_) if scanning => continue,
            Err(error) => {
                errors.push_str(&format!(
                    "mdadm: cannot open {}: {}\n",
                    path.display(),
                    os_error_text(&error)
                ));
                failed = true;
                continue;
            }
        };
        match Superblock::read_optional_from_file(&file) {
            Ok(Some(superblock)) => {
                let (text, error) = badblocks_report(&file, &path, &superblock);
                output.push_str(&text);
                errors.push_str(&error);
                failed = failed || !error.is_empty();
            }
            // 上游 ExamineBadblocks 按 supertype 分派：super0 没有 examine_badblocks
            // 回调（报 “0.90 metadata does not support badblocks”），猜不到超级块
            // 才报 “No md superblock detected”；--brief 只压掉文案，退出码仍是 1。
            _ => {
                failed = true;
                if matches!(Super0::read_optional_from_file(&file), Ok(Some(_))) {
                    errors.push_str("mdadm: 0.90 metadata does not support badblocks\n");
                } else if !command.is_flag("--brief") && !scanning {
                    errors.push_str(&format!(
                        "mdadm: No md superblock detected on {}\n",
                        path.display()
                    ));
                }
            }
        }
    }
    Ok(CommandOutput {
        stdout: output,
        exit_code: if failed { 1 } else { 0 },
        stderr: errors,
    })
}

/// 坏块日志的解码：条表填在超级块末尾之后（bblog_offset 是相对超级块起点的带符号
/// 扇区数），每项 8 字节，低 10 位是连续长度、高 54 位是起始扇区，两者都要左移
/// bblog_shift；全 1 是“空项”哨兵，上游遇到它即停。
fn badblocks_report(file: &File, path: &Path, superblock: &Superblock) -> (String, String) {
    let dev = path.display();
    let mut output = String::new();
    let mut errors = String::new();
    if superblock.bblog_size == 0 || superblock.bblog_size > 100 || superblock.bblog_offset == 0 {
        writeln!(output, "No bad-blocks list configured on {dev}").ok();
        return (output, errors);
    }
    if superblock.feature_map & FEATURE_BAD_BLOCKS == 0 {
        writeln!(output, "Bad-blocks list is empty in {dev}").ok();
        return (output, errors);
    }
    let bytes = superblock.bblog_size as u64 * 512;
    let offset =
        ((superblock.super_offset as i64 + superblock.bblog_offset as i64) << 9).max(0) as u64;
    let mut buffer = vec![0u8; bytes as usize];
    let readable = file
        .try_clone()
        .ok()
        .and_then(|mut handle| {
            handle.seek(SeekFrom::Start(offset)).ok()?;
            handle.read_exact(&mut buffer).ok()
        })
        .is_some();
    if !readable {
        errors.push_str("mdadm: Cannot read bad-blocks list\n");
        return (output, errors);
    }
    writeln!(output, "Bad-blocks on {dev}:").ok();
    let shift = u64::from(superblock.bblog_shift);
    for entry in buffer.chunks_exact(8) {
        let value = u64::from_le_bytes(entry.try_into().unwrap());
        if value == u64::MAX {
            break;
        }
        let count = (value & 0x3ff) << shift;
        let sector = (value >> 10) << shift;
        writeln!(output, "{sector:>20} for {count} sectors").ok();
    }
    (output, errors)
}

/// 上游 bitmap.h 的磁盘位图超级块：256 字节小端结构，位图位从紧随其后的字节开始
/// （CHUNK_BIT_OFFSET(chunk) = chunk + sizeof(bitmap_super_t)*8）。
const BITMAP_MAGIC: u32 = 0x6d74_6962;
const BITMAP_MAJOR_LO: u32 = 3;
const BITMAP_MAJOR_CLUSTERED: u32 = 5;
const BITMAP_SUPER_BYTES: usize = 256;
/// 上游 bitmap.c:120 bitmap_fd_read() 的读块大小（8192 对齐缓冲，兼作位图数据首块）。
const BITMAP_READ_BYTES: usize = 8192;

/// 上游 bitmap.c:189 bitmap_file_open() 的 `open(filename, O_RDONLY|O_DIRECT)`。
/// 必须直读：内核写超级块与位图都是直接下发 bio（super_1_sync() 里才置
/// MD_FEATURE_BITMAP_OFFSET），页缓存里的旧副本会让刚加上的内部位图“不存在”。
fn open_bitmap_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECT)
        .open(path)
}

/// 上游 bitmap.c:428 CreateBitmap() 的落盘部分。目标已存在且没 --force 时先拒绝；
/// 任何一步失败都走 out: 分支的 unlink（“possibly corrupted, better get rid of it”）。
/// 文本区分“fopen 不了”与“写不下去”两种 pr_err，跟上游逐字对齐。
fn write_bitmap_file(path: &Path, force: bool, contents: &[u8]) -> Result<()> {
    let mut failure: Option<String> = None;
    if !force && path.exists() {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: bitmap file {} already exists, use --force to overwrite\n",
                path.display()
            ),
        });
    }
    match OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
    {
        Err(error) => {
            failure = Some(format!(
                "mdadm: failed to open bitmap file {}: {}\n",
                path.display(),
                os_error_text(&error)
            ));
        }
        Ok(mut file) => {
            // 上游先 fwrite(bitmap_super) 再 fwrite(0xff 块)，两句文案不同。
            let head = &contents[..BITMAP_SUPER_BYTES.min(contents.len())];
            let tail = &contents[head.len()..];
            let write = file
                .write_all(head)
                .map_err(|error| (true, error))
                .and_then(|_| file.write_all(tail).map_err(|error| (false, error)));
            match write {
                Err((superblock, error)) => {
                    failure = Some(format!(
                        "mdadm: failed to write {}bitmap file {}: {}\n",
                        if superblock { "superblock to " } else { "" },
                        path.display(),
                        os_error_text(&error)
                    ));
                }
                Ok(()) => {
                    // 上游 fflush + ftruncate 到精确长度；一次 write_all 已写完，
                    // 只在尾数不是 512 整数倍时才会因整块写出而偏长，这里补上 ftruncate。
                    let _ = file.set_len(contents.len() as u64);
                }
            }
        }
    }
    match failure {
        None => Ok(()),
        Some(message) => {
            let _ = fs::remove_file(path);
            Err(RaidError::Command {
                code: 1,
                stderr: message,
            })
        }
    }
}

/// 上游 Create.c:1222-1243 / Grow.c:512-536 / Build.c:157-183 的外部位图流程：
/// CreateBitmap 落盘 → 以 O_RDWR 打开 → SET_BITMAP_FILE。内核要求该文件只有传进去的
/// 这一个写引用（md.c:7380），所以创建用的句柄必须先释放；ioctl 完成后上游不关
/// fd（进程退出时释放），内核已经 fget 了自己的引用，这里同样等到作用域结束再关。
/// Build.c:138/165：非持久阵列外接位图文件的尺寸（扇区）。
/// 没给 --size（或 --size max）时 s->size 先归 0，再在加盘循环里被 get_dev_size 的
/// 成员盘字节数逐盘取小顶掉，bitmapsize = 字节 >> 9 = 整盘扇区数；给了 --size 时上游
/// 拿 KiB 与字节比较，正常盘容量下不会被改写，于是 bitmapsize = KiB >> 9 —— 这个单位
/// 错要照抄。RAID10 同样错（Build.c:165 的 FIXME），不修。
fn build_bitmap_size_sectors(declared_kib: Option<u64>, smallest_sectors: u64) -> u64 {
    match declared_kib {
        Some(kib) => kib.min(smallest_sectors << 9) >> 9,
        None => smallest_sectors,
    }
}

/// `reuse_existing` 是 --build 的特殊语义（Build.c:158）：能打开就直接用旧文件，
/// 打不开才 force 重建，并且 uuid 全 0。
#[allow(clippy::too_many_arguments)]
fn attach_bitmap_file(
    array: &File,
    path: &Path,
    force: bool,
    reuse_existing: bool,
    uuid: Option<[u8; 16]>,
    chunk_bytes: Option<u32>,
    delay: u32,
    write_behind: u32,
    array_size_sectors: u64,
    devname: &str,
) -> Result<()> {
    let mut file = if reuse_existing {
        OpenOptions::new().read(true).write(true).open(path).ok()
    } else {
        None
    };
    if file.is_none() {
        let (_, contents) = bitmap_file_contents(
            uuid,
            chunk_bytes,
            delay,
            write_behind,
            array_size_sectors,
            BITMAP_MAJOR_HI,
        );
        write_bitmap_file(path, force || reuse_existing, &contents)?;
        file = Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(|_| RaidError::Command {
                    code: 1,
                    stderr: if reuse_existing {
                        format!("mdadm: {} cannot be opened.\n", path.display())
                    } else {
                        format!("mdadm: weird: {} cannot be opened\n", path.display())
                    },
                })?,
        );
    }
    let file = file.expect("上面已保证位图文件句柄存在");
    if let Err(error) = set_bitmap_file(array, file.as_raw_fd()) {
        // 上游对 EBUSY 额外给一句“正在 resync/reshape”，然后是通用的失败文案。
        let busy = error.raw_os_error() == Some(libc::EBUSY);
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "{}mdadm: Cannot set bitmap file for {}: {}\n",
                if busy {
                    "mdadm: Cannot add bitmap while array is resyncing or reshaping etc.\n"
                } else {
                    ""
                },
                devname,
                os_error_text(&error)
            ),
        });
    }
    Ok(())
}

/// 上游 bitmap_file_open() 的定位结果：v1 需要 feature_map 的 BITMAP_OFFSET 位，
/// 0.90 固定位于尾部超级块之后，都没有时那么设备被当作裸位图文件从 0 读。
enum BitmapLocation {
    /// 上游 “%s doesn't have bitmap”：定位失败，退出码 1。
    Missing,
    At {
        offset: u64,
        swap_uuid: bool,
    },
}

fn locate_bitmap_area(file: &File) -> BitmapLocation {
    if let Ok(Some(superblock)) = Superblock::read_optional_from_direct_file(file) {
        // super1.c:2650 locate_bitmap1：offset = super_offset + (int32)bitmap_offset。
        // super1.swapuuid = 0，以磁盘小端原序打印 UUID。
        if superblock.feature_map & FEATURE_BITMAP_OFFSET == 0 {
            return BitmapLocation::Missing;
        }
        let offset =
            ((superblock.super_offset as i64 + superblock.bitmap_offset as i64) << 9).max(0) as u64;
        return BitmapLocation::At {
            offset,
            swap_uuid: false,
        };
    }
    if matches!(Super0::read_optional_from_direct_file(file), Ok(Some(_))) {
        // super0.c:1198 locate_bitmap0：不查 feature 位；super0.swapuuid = 1。
        return match Super0::bitmap_offset_from_file(file) {
            Some(offset) => BitmapLocation::At {
                offset,
                swap_uuid: true,
            },
            None => BitmapLocation::Missing,
        };
    }
    // 没有 md 超级块：上游把目标当外部位图文件，从 0 字节读（st==NULL 时小端主机
    // 下反而会把 UUID 按字节交换后输出，这一点必须照搬）。
    BitmapLocation::At {
        offset: 0,
        swap_uuid: true,
    }
}

/// 上游 bitmap.c:56 human_chunksize()：逢 1024 降一级，后缀 B/KB/MB/GB/TB。
fn human_chunksize(bytes: u32) -> String {
    const SUFFIXES: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = u64::from(bytes);
    let mut index = 0usize;
    while value >> 10 != 0 {
        value >>= 10;
        index += 1;
    }
    format!("{value} {}", SUFFIXES[index.min(SUFFIXES.len() - 1)])
}

/// 上游 bitmap.c:50 bitmap_state()：只有 0 与 2 有名字，其它一律 Unknown。
fn bitmap_state_text(state: u32) -> &'static str {
    match state {
        0 => "OK",
        2 => "Out of date",
        _ => "Unknown",
    }
}

/// 上游 bitmap.c:111 bitmap_fd_read() 的统计口径：首块 8192 对齐读里跳过 256 字节的
/// bitmap_super，之后整块消费、不够再补读下一块，直到数满 total_bits 或读到空；
/// 提前读到尽头算“位图被截断”。
fn bitmap_dirty_bits(file: &File, offset: u64, first: &[u8], total_bits: u64) -> (u64, u64, bool) {
    let mut dirty = 0u64;
    let mut read_bits = 0u64;
    let mut buffer = first.to_vec();
    let mut skip = BITMAP_SUPER_BYTES;
    let mut position = offset + first.len() as u64;
    while read_bits < total_bits {
        if skip >= buffer.len() {
            // 上游每消费完一块就把 n 置 0，下一轮才重新 read()；读到空即收尾。
            buffer = aligned_read(file, position, BITMAP_READ_BYTES).unwrap_or_default();
            position += buffer.len() as u64;
            skip = 0;
            if buffer.is_empty() {
                break;
            }
        }
        let bits = (total_bits - read_bits).min(((buffer.len() - skip) * 8) as u64);
        dirty += u64::from(
            buffer[skip..skip + bits as usize / 8]
                .iter()
                .map(|byte| byte.count_ones())
                .sum::<u32>(),
        );
        let rest = bits as usize % 8;
        if rest > 0 {
            if let Some(byte) = buffer.get(skip + bits as usize / 8) {
                dirty += u64::from((byte & ((1u16 << rest) - 1) as u8).count_ones());
            }
        }
        read_bits += bits;
        // 上游算完就把整块作废（remaining 已被缓冲大小限过），这里同样直接跳过尾部。
        skip = buffer.len();
    }
    (dirty, read_bits, read_bits < total_bits)
}

/// 上游 bitmap.c:239 ExamineBitmap()：逐设备输出位图超级块与脏块统计。
fn examine_bitmap(command: &MdCommand) -> Result<CommandOutput> {
    let brief = brief_requested(command);
    let mut output = String::new();
    let mut errors = String::new();
    let mut failed = false;
    for device in command.member_devices() {
        let path = PathBuf::from(device);
        let name = path.display().to_string();
        // 上游 bitmap_file_open() 用的是 open(O_RDONLY|O_DIRECT)，失败文案与
        // Examine() 不同；必须直读，否则页缓存里的旧超级块会让位图“看不见”。
        let file = match open_bitmap_file(&path) {
            Ok(file) => file,
            Err(error) => {
                errors.push_str(&format!(
                    "mdadm: failed to open bitmap file {name}: {}\n",
                    os_error_text(&error)
                ));
                failed = true;
                continue;
            }
        };
        let (offset, swap_uuid) = match locate_bitmap_area(&file) {
            BitmapLocation::Missing => {
                errors.push_str(&format!("mdadm: {name} doesn't have bitmap\n"));
                failed = true;
                continue;
            }
            BitmapLocation::At { offset, swap_uuid } => (offset, swap_uuid),
        };
        // 上游 bitmap_fd_read() 一次读 8192 对齐字节：前 256 字节是 bitmap_super，
        // 同一块缓冲的尾部直接当作图位继续用。
        let header = aligned_read(&file, offset, BITMAP_READ_BYTES).unwrap_or_default();
        if header.len() < BITMAP_SUPER_BYTES {
            // 上游读不满一个 bitmap_super 就判失败（errno 此时通常仍为 0）。
            errors.push_str("mdadm: failed to read superblock of bitmap file: Success\n");
            failed = true;
            continue;
        }
        let word = |base: usize| u32::from_le_bytes(header[base..base + 4].try_into().unwrap());
        let quad = |base: usize| u64::from_le_bytes(header[base..base + 8].try_into().unwrap());
        let magic = word(0);
        let version = word(4);
        let uuid: [u8; 16] = header[8..24].try_into().unwrap();
        let events = quad(24);
        let events_cleared = quad(32);
        let sync_size = quad(40);
        let state = word(48);
        let chunksize = word(52);
        let daemon_sleep = word(56);
        let write_behind = word(60);
        let nodes = word(68);
        // cluster-md 位图需要逐节点重定位（locate_bitmap1 会读超级块页内嵌的
        // bitmap_super 副本），候选不支持 cluster-md，这里先给明确结论。
        if nodes != 0 {
            return Err(RaidError::Unsupported(format!(
                "原生后端暂不支持 --examine-bitmap 读取 cluster-md 位图（nodes={nodes}）"
            )));
        }
        // bitmap_fd_read() 在不读位图数据时不报截断，顺序上它也早于后面的提示。
        let counts = if sync_size != 0 && chunksize != 0 {
            let total = (sync_size * 512 + u64::from(chunksize) - 1) / u64::from(chunksize);
            let (dirty, read_bits, truncated) = bitmap_dirty_bits(&file, offset, &header, total);
            if truncated {
                errors.push_str(&format!(
                    "mdadm: WARNING: bitmap file is not large enough for array size {sync_size}!\n\n"
                ));
                (read_bits, dirty)
            } else {
                (total, dirty)
            }
        } else {
            (0, 0)
        };
        if magic != BITMAP_MAGIC {
            errors.push_str(
                "mdadm: This is an md array.  To view a bitmap you need to examine\n\
                 mdadm: a member device, not the array.\n\
                 mdadm: Reporting bitmap that would be used if this array were used\n\
                 mdadm: as a member of some other array\n",
            );
        }
        writeln!(output, "        Filename : {name}").ok();
        writeln!(output, "           Magic : {magic:08x}").ok();
        if magic != BITMAP_MAGIC {
            errors.push_str(&format!(
                "mdadm: invalid bitmap magic 0x{magic:x}, the bitmap file appears\n\
                 mdadm: to be corrupted or missing.\n"
            ));
        }
        writeln!(output, "         Version : {version}").ok();
        if version < BITMAP_MAJOR_LO || version > BITMAP_MAJOR_CLUSTERED {
            errors.push_str(&format!(
                "mdadm: unknown bitmap version {version}, either the bitmap file\n\
                 mdadm: is corrupted or you need to upgrade your tools\n"
            ));
            failed = true;
            continue;
        }
        // 上游先 memcpy 成 4 个 u32 再按 swapuuid 决定是否逐词字节交换。
        let uuid_text = (0..4)
            .map(|index| {
                let value = u32::from_le_bytes(uuid[index * 4..index * 4 + 4].try_into().unwrap());
                if swap_uuid {
                    format!("{:08x}", value.swap_bytes())
                } else {
                    format!("{value:08x}")
                }
            })
            .collect::<Vec<_>>()
            .join(":");
        writeln!(output, "            UUID : {uuid_text}").ok();
        writeln!(output, "          Events : {events}").ok();
        writeln!(output, "  Events Cleared : {events_cleared}").ok();
        writeln!(output, "           State : {}", bitmap_state_text(state)).ok();
        writeln!(output, "       Chunksize : {}", human_chunksize(chunksize)).ok();
        writeln!(output, "          Daemon : {daemon_sleep}s flush period").ok();
        let write_mode = if write_behind != 0 {
            format!("Allow write behind, max {write_behind}")
        } else {
            "Normal".to_string()
        };
        writeln!(output, "      Write Mode : {write_mode}").ok();
        let human = human_size((sync_size * 512) as i64);
        writeln!(output, "       Sync Size : {}{human}", sync_size / 2).ok();
        if !brief {
            let (total, dirty) = counts;
            let percent = 100.0 * dirty as f64 / total.max(1) as f64;
            writeln!(
                output,
                "          Bitmap : {total} bits (chunks), {dirty} dirty ({percent:.1}%)"
            )
            .ok();
        }
    }
    Ok(CommandOutput {
        stdout: output,
        exit_code: if failed { 1 } else { 0 },
        stderr: errors,
    })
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

/// Detail.c:91 那次 sysfs_read(GET_VERSION|GET_DEVS|GET_ARRAY_STATE|GET_STATE) 里候选要
/// 用的成员部分：sysfs.c:266-396 的 dev-* 枚举，以及 sysfs.c:178-183 因 GET_STATE 顺带
/// 读到的 raid_disks。计数逐条照抄上游：`nr_disks` 在 block/dev 之前自增（sysfs.c:323），
/// working/active/spare 只在成员真正入列之后才统计（sysfs.c:369-385）；level/layout/
/// chunk_size 不在 Detail 请求的 options 里，上游因此保持 xcalloc 的 0——这正是
/// Detail.c:111 `array = sra->array` 在没启动的阵列上给出 “Raid Level 用超级块、
/// Raid Devices 整行省略” 的原因（VM parity incres-detail 实测）。
#[derive(Default)]
struct DetailSysfsArray {
    raid_disks: i32,
    nr_disks: i32,
    working_disks: i32,
    active_disks: i32,
    spare_disks: i32,
    /// sra->devs，按 readdir 顺序（Detail.c:461-466 的 disks[] 也是这个顺序）；
    /// disk.number 由 Detail.c:465 统一置 -1，state 只可能是 FAULTY 或 SYNC。
    members: Vec<KernelMember>,
}

fn detail_sysfs_array(name: &str) -> DetailSysfsArray {
    detail_sysfs_array_in(&md_sysfs(name))
}

/// `md_dir` 就是 /sys/block/<devnm>/md，拆出来是为了能在单测里伪造一棵 dev-* 目录树
/// （真机上的 sysfs 不可写）。上游属性文件的读法参考 sysfs.c:40-60 的 load_sys：
/// 行尾换行与多余空格都会被剔掉。
fn detail_sysfs_array_in(md_dir: &Path) -> DetailSysfsArray {
    let Ok(entries) = fs::read_dir(md_dir) else {
        // sysfs_init 失败（sysfs.c:100-121）时 sysfs_read 给 NULL，等价于没有成员可数。
        return DetailSysfsArray::default();
    };
    let mut sra = DetailSysfsArray {
        raid_disks: fs::read_to_string(md_dir.join("raid_disks"))
            .ok()
            .map(|value| value.trim().parse::<i32>().unwrap_or(0))
            .unwrap_or(0),
        ..DetailSysfsArray::default()
    };
    for entry in entries.flatten() {
        let sys_name = entry.file_name().to_string_lossy().into_owned();
        if !sys_name.starts_with("dev-") {
            continue;
        }
        let path = md_dir.join(&sys_name);
        // slot 读不到：block 链接也断了就是 “盘正在消失”，只跳过这一个（sysfs.c:303-317）。
        let Some(slot) = inc_member_attr(&path, "slot") else {
            if fs::read_link(path.join("block")).is_err() {
                continue;
            }
            // 链接还在却读不到 slot 属于环境异常，上游整次 sysfs_read 作废。
            return DetailSysfsArray::default();
        };
        sra.nr_disks += 1;
        // block/dev 读不到 = 指向已热摘的盘的陈旧引用（sysfs.c:324-333，没开 GET_DEVS_ALL）。
        let Some(text) = inc_member_attr(&path, "block/dev") else {
            continue;
        };
        // sscanf("%d:%d") 一个数都没匹配上时 calloc 的 0 留着（sysfs.c:334）。
        let (major, minor) = parse_sysfs_device_number(&text)
            .map(|numbers| (numbers.major as i32, numbers.minor as i32))
            .unwrap_or((0, 0));
        // 块设备可以把自己转成 offline，这种成员不算进 devs（sysfs.c:337-345）。
        if inc_member_attr(&path, "block/device/state")
            .is_some_and(|state| state.starts_with("offline"))
        {
            continue;
        }
        let state = match inc_member_attr(&path, "state") {
            Some(text) if text.contains("faulty") => DISK_FAULTY,
            Some(text) if text.contains("in_sync") => DISK_SYNC,
            _ => 0,
        };
        if state & DISK_FAULTY == 0 {
            sra.working_disks += 1;
            if state & DISK_SYNC != 0 {
                sra.active_disks += 1;
            }
            if state == 0 {
                sra.spare_disks += 1;
            }
        }
        let device = fs::canonicalize(path.join("block"))
            .ok()
            .and_then(|target| target.file_name().map(|file| Path::new("/dev").join(file)))
            .filter(|path| path.exists());
        sra.members.push(KernelMember {
            disk: KernelDiskInfo {
                number: -1,
                major,
                minor,
                // sysfs.c:320-321：slot 不是纯数字（"none"/"journal"…）就是 -1。
                raid_disk: slot.parse::<i32>().unwrap_or(-1),
                state,
            },
            path: device,
            sysfs: Some(path),
        });
    }
    sra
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

/// Detail.c:254-271 / Query.c:111-125 的 map 用法：两个分支都先 map_read()（文件不在
/// 就 RebuildMap），命中条目后只有 path 落在 /dev/md/ 下才拿它做展示名。
fn map_devname(entry: Option<&MapEntry>) -> Option<String> {
    entry?
        .path
        .as_deref()?
        .strip_prefix(DEV_MD_DIR)
        .map(str::to_string)
}

/// 上游 mdinfo.text_version：0.90 的 getinfo_super0 回填 0/90，1.x 回填 1/0|1|2，
/// 两者都是“%d.%d”拼出来的，Build.c:85 的非持久阵列则直接登 STR_COMMON_NONE “none”。
fn superblock_text_version(superblock: &Superblock) -> String {
    format!("{}.{}", superblock.major_version, superblock.minor)
}

fn format_detail_export(
    name: &str,
    info: &ArrayInfo,
    level_text: i32,
    superblock: Option<&Superblock>,
    super0: Option<&Super0>,
    no_devices: bool,
    is_container: bool,
) -> String {
    let mut output = String::new();
    use std::fmt::Write;
    // 上游 Detail.c 的 export 分支：没有超级块时不输出 MD_UUID/MD_NAME，成员清单
    // 用 sysfs 的 dev-* 目录名做键名（MD_DEVICE_dev_loop13_*）。
    // Detail.c:229-237 只在 raid_disks 非 0 时输出 MD_LEVEL；0 盘的普通节点两个键
    // 都不打，只有 external 容器补上 MD_LEVEL=container。
    let devices = if info.raid_disks > 0 {
        writeln!(output, "MD_LEVEL={}", level_name(level_text)).ok();
        info.raid_disks
    } else {
        if is_container {
            writeln!(output, "MD_LEVEL=container").ok();
        }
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
    let entries = map_entries();
    let live = map_live_names();
    if let Some(superblock) = superblock {
        writeln!(output, "MD_UUID={}", superblock.uuid_string()).ok();
        // Detail.c:252-259：MD_DEVNAME 排在 MD_UUID 之后、export_detail_super() 之前，
        // super1.c:882-897 只补 MD_NAME，所以行序就是 UUID → DEVNAME → NAME。
        if let Some(devname) = map_devname(map_by_uuid(
            &entries,
            map_superblock_uuid(&superblock.array_uuid),
            &live,
        )) {
            writeln!(output, "MD_DEVNAME={devname}").ok();
        }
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
        if let Some(devname) = map_devname(map_by_uuid(&entries, super0.uuid, &live)) {
            writeln!(output, "MD_DEVNAME={devname}").ok();
        }
    } else {
        // Detail.c:263-271 的无超级块分支走 map_by_devnm：它只认 mddev_busy()（即出现在
        // /proc/mdstat）的条目。非持久（--build）阵列没有超级块可读，Build.c:85 登进去的
        // uuid 就是全 0，因此真实 mdadm 仍会打一行全 0 的 MD_UUID（VM 实测）。
        if let Some(entry) = map_by_devnm(&entries, name, &live) {
            writeln!(output, "MD_UUID={}", map_uuid_text(entry.uuid)).ok();
            if let Some(devname) = map_devname(Some(entry)) {
                writeln!(output, "MD_DEVNAME={devname}").ok();
            }
        }
    }
    // 上游 Detail.c:277 的 `if (!c->no_devices && sra)`：--no-devices 不输出任何
    // MD_DEVICE_*_ROLE/_DEV 键，其它键保持不变。
    if !no_devices {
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
    line.push_str(&if raid_disks > 0 {
        // Detail.c:743：raid_disks 为 0（没启动的节点）时状态词一个都不打。
        member_state_words(disk, raid_disks, info.level, info.layout.max(0))
    } else {
        String::new()
    });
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

/// sysfs.c:147-164 的 GET_VERSION：metadata_version 为 none/unknown 时 major/minor
/// 都是 -1，“external:X” 是 -1/-2，否则按 “%d.%d” 解析。GET_ARRAY_INFO 不可用（ENODEV）
/// 时上游 detail 就靠这三个值继续输出。
fn sysfs_metadata_pair(value: &str) -> (i32, i32) {
    let value = value.trim();
    if value == "none" || value == "unknown" {
        return (-1, -1);
    }
    if value.starts_with("external:") {
        return (-1, -2);
    }
    let mut parts = value.split('.');
    let major = parts.next().and_then(|part| part.parse().ok());
    let minor = parts.next().and_then(|part| part.parse().ok());
    (major.unwrap_or(-1), minor.unwrap_or(-1))
}

fn format_detail(
    path: &Path,
    export: bool,
    brief: bool,
    verbose: bool,
    no_devices: bool,
) -> Result<(String, i32)> {
    // 上游 Detail()（Detail.c:86/94）自己 open 并两次判定：打不开给 “cannot open %s: %s”，
    // 能打开但不是 md 阵列给 “%s does not appear to be an md device”，两者都 rv=1
    // （--test 时 Detail.c:78 的初值是 4）。
    if let Some(error) = md_device_error(path, "cannot open", "does not appear to be an md device")
    {
        return Err(error);
    }
    let name = md_name(path)?;
    let file = open_block_readonly(path)?;
    // 上游 Detail.c:88 先 sysfs_read(GET_VERSION|GET_DEVS|GET_ARRAY_STATE|GET_STATE)，再
    // md_get_array_info：报 ENODEV 且 sysfs 里既没有 metadata 版本（major/minor 都是 -1）
    // 也没有成员盘时，这个 /dev/mdX 只是 create/build 失败后残留的空壳，Detail.c:108 给
    // “Array associated with md device %s does not exist.”；否则 Detail.c:111 改用 sysfs
    // 读到的 array 继续输出（其余字段保持 0）。非 ENODEV 走 Detail.c:113。
    // 读 sysfs 的 metadata_version 一次即可，external/is_container 与下面的 sra 共用。
    let metadata_version = read_sysfs(&name, "metadata_version");
    let meta_pair = metadata_version.as_deref().map(sysfs_metadata_pair);
    // Detail.c:101 的 external 和 Detail.c:121 的 is_container 都以 sysfs 版本为准。
    let external = matches!(meta_pair, Some((-1, -2)));
    // Detail.c:91 只读一次 sysfs_read；候选把其中 inactive 要用的 array_state（
    // Detail.c:101，读不到即 sra==NULL，反而按“活动”处理）与 ENODEV 回退/成员表要用的
    // devs 合在两处：array_state 先读，devs 只在真的用得上时才枚举。
    let inactive = detail_state_is_inactive(read_sysfs(&name, "array_state").as_deref());
    let mut devs = inactive.then(|| detail_sysfs_array(&name));
    let info = match get_array_info_os(&file) {
        Ok(info) => info,
        Err(error) => {
            if error.raw_os_error() != Some(libc::ENODEV) {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: cannot get array detail for {}: {}\n",
                        path.display(),
                        os_error_text(&error)
                    ),
                });
            }
            let sra = devs.get_or_insert_with(|| detail_sysfs_array(&name));
            if meta_pair.map_or(true, |(major, minor)| major == -1 && minor == -1)
                && sra.members.is_empty()
            {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: Array associated with md device {} does not exist.\n",
                        path.display()
                    ),
                });
            }
            let (major_version, minor_version) = meta_pair.unwrap_or((-1, -1));
            ArrayInfo {
                major_version,
                minor_version,
                // Detail.c:111 的 array = sra->array：只有 sysfs 读得到的这几项是非零，
                // level/layout/chunk_size/ctime/utime/state 都还是 xcalloc 的 0。
                raid_disks: sra.raid_disks,
                nr_disks: sra.nr_disks,
                working_disks: sra.working_disks,
                active_disks: sra.active_disks,
                spare_disks: sra.spare_disks,
                ..ArrayInfo::default()
            }
        }
    };
    let is_container = info.raid_disks == 0 && external;
    // 上游 Detail.c 的 Version/Preferred Minor/Persistence 以及 brief/export 的
    // metadata= 均以 sysfs metadata_version 为准：--build 的非持久阵列该文件内容是
    // "none"，major 为负时上游用的是文本而不是 %d.%d。
    let sra = metadata_version.as_deref().map(parse_metadata_version);
    let metadata = match &sra {
        Some((major, text)) if *major < 0 => text.clone(),
        _ => format!("{}.{}", info.major_version, info.minor_version),
    };
    let members = match &devs {
        // Detail.c:461-466：inactive 时 disks[] 直接来自 sra->devs，根本不看 GET_DISK_INFO
        //（没启动的阵列那个 ioctl 会全部失败）。
        Some(devs) if inactive => devs.members.clone(),
        _ => kernel_members(&file, &name),
    };
    // Detail.c:168-172：取样本超级块时要跳过 “不是 ACTIVE” 的成员盘（容器除外）。故障
    // 盘的超级块内核不会再写，读它就只能拿到降级前的旧 Events（VM g94 A1：上游 --detail
    // 在 --fail 之后读到 18，候选读了被标 faulty 的第一台盘停在 17）。
    let sample_member =
        |member: &KernelMember| info.raid_disks <= 0 || member.disk.state & DISK_ACTIVE != 0;
    let member_superblock = members
        .iter()
        .filter(|member| sample_member(member))
        .find_map(|member| {
            member
                .path
                .as_ref()
                .and_then(|path| Superblock::read(path).ok())
        });
    // 1.x 超级块读不到时再试 0.90：上游 super_by_fd() 按 metadata_version 选中
    // super0 后从首个在役成员盘加载，detail 的 UUID/Events 都来自盘上超级块。
    let member_super0 = if member_superblock.is_none() {
        members
            .iter()
            .filter(|member| sample_member(member))
            .find_map(|member| {
                member
                    .path
                    .as_ref()
                    .and_then(|path| Super0::read(path).ok())
            })
    } else {
        None
    };
    let health = detail_health_code(&info, &members);
    // Detail.c:791 的 brief UUID 和 Detail.c:249 的 MD_UUID 一样只来自 super_by_fd
    // 读到的成员盘超级块；节点上没有成员超级块（create/build 失败残留的空壳）时整段
    // 省略，不能拿 sysfs uuid 兜底，否则多出一串全 0 的 UUID=。
    let uuid = member_superblock
        .as_ref()
        .map(Superblock::uuid_string)
        .or_else(|| member_super0.as_ref().map(Super0::uuid_string))
        .unwrap_or_default();
    // Detail.c:327-330：`str = (inactive && info) ? map_num(pers, info->array.level) :
    // map_num(pers, array.level)`。没启动的节点 array.level 就是 sysfs 那个 0（
    // Detail.c:111 的 array = sra->array 不会去读 level），只有成员超级块能给出真实
    // 级别；brief/export 的 level=/MD_LEVEL 用的也是同一个 str（Detail.c:232/371）。
    let level_text = match (inactive, &member_superblock, &member_super0) {
        (true, Some(sb), _) => sb.level,
        (true, None, Some(sb)) => sb.level,
        _ => info.level,
    };
    if export {
        return Ok((
            format_detail_export(
                &name,
                &info,
                level_text,
                member_superblock.as_ref(),
                member_super0.as_ref(),
                no_devices,
                is_container,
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
        return Ok((
            brief_detail_line(
                // Detail.c:365 的判定是 “inactive && !is_container”，容器节点即使 sysfs
                // 显示没启动也仍然输出 ARRAY。
                inactive && !is_container,
                &path.display().to_string(),
                &info,
                // Detail.c:384-388：brief 的 metadata= 与 Version 行同规则，sysfs 版本
                // 为负时用它的文本（none → 空串、external:X → X）。
                &metadata,
                // Detail.c:371 的 level= 用的也是那个 str。
                level_text,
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
    writeln!(output, "        Raid Level : {}", level_name(level_text)).ok();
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
    } else if inactive && !is_container {
        // Detail.c:532-533：raid_disks 为 0 的非容器节点只补一行 “State : inactive”，
        // 后面那行空行由统一的 writeln 负责。
        writeln!(output, "             State : inactive").ok();
    }
    // Detail.c:536-544：三组计数行各自有自己的门框，Working Devices 只看
    // working_disks > 0，并不在 raid_disks 里面（没启动的阵列就只打这一行）。
    if info.raid_disks > 0 {
        writeln!(output, "    Active Devices : {}", info.active_disks.max(0)).ok();
    }
    if info.working_disks > 0 {
        writeln!(output, "   Working Devices : {}", info.working_disks).ok();
    }
    if info.raid_disks > 0 {
        writeln!(output, "    Failed Devices : {}", info.failed_disks.max(0)).ok();
        // 上游 external 阵列（metadata=imsm/ddf 容器，sysfs metadata_version 的 -1/-2）
        // 没有 Spare Devices 行；标签本身是 5 空格，与其它统计行的 6 空格不同。
        if !external {
            writeln!(output, "     Spare Devices : {}", info.spare_disks.max(0)).ok();
        }
    }
    writeln!(output).ok();
    if matches!(info.level, 5 | 6) || (info.level == 0 && info.layout != 0) || info.level == 10 {
        write!(output, "            Layout :").ok();
        output.push_str(&layout_display(info.level, info.layout));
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
    // 上游 Detail.c:689/698：--no-devices 跳过表头与整个成员表（goto skip_devices_state）。
    if !no_devices {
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
    }
    Ok((output, health))
}

// 上游 Detail.c 的 --brief 分支：输出可直接写入 mdadm.conf 的 ARRAY 行。设备名沿用
// 调用方给出的路径；非活动阵列关键字改为 INACTIVE-ARRAY；metadata 由调用方按 sysfs
// 版本规则给出；spares 按内核 disk.state==0 的成员数统计；UUID 由成员超级块给出
// （brief_detail_super1x）。-v 追加 level=/num-devices= 与换行后的 devices= 清单，
// 其中 devices 上游先 qsort 再输出。
fn brief_detail_line(
    inactive: bool,
    dev: &str,
    info: &ArrayInfo,
    metadata: &str,
    level_text: i32,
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
                level_name(level_text),
                info.raid_disks
            );
        } else {
            let _ = write!(line, " num-devices={}", info.nr_disks.max(0));
        }
    }
    let _ = write!(line, " metadata={metadata}");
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

/// util.c:276-282 的 md_array_is_active() 只把 clear、inactive 和 map_name 兜底的
/// ARRAY_UNKNOWN_STATE 当作非活动，maps.c:155-166 列出的其余状态（含 suspended、
/// read-auto、write-pending、broken）都算活动；sysfs 读不到 array_state 时
/// sysfs_read 已经失败（sra==NULL），Detail.c:101 的 inactive 因此是 0。
fn detail_state_is_inactive(state: Option<&str>) -> bool {
    state.is_some_and(|state| {
        !matches!(
            state.trim(),
            "active-idle"
                | "active"
                | "suspended"
                | "readonly"
                | "read-auto"
                | "clean"
                | "write-pending"
                | "broken"
        )
    })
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
    // --no-devices 是上游模式无关标记（mdadm.c:150），只影响 detail 的成员输出。
    let no_devices = command.is_flag("--no-devices");
    if scanning || command.array().is_none() {
        // mdadm.c:1542-1549 + 1784-1827 misc_scan()：名单空就是静默退 0，没有“找不到
        // 阵列”的抱怨；某一台取不到节点只是打两句 stderr 后继续（不置 rv），
        // Detail() 真正失败的台才把 rv 置 1（--test 下取各台的 4）。
        let mut output = String::new();
        let mut errors = String::new();
        let mut health = 0;
        let mut failed = false;
        for target in misc_scan_targets() {
            let path = match target {
                Ok(path) => path,
                Err(note) => {
                    errors.push_str(&note);
                    continue;
                }
            };
            match format_detail(&path, export, brief, verbose, no_devices) {
                Ok((text, code)) => {
                    output.push_str(&text);
                    health = health.max(code);
                }
                Err(error) => {
                    let outcome = detail_error_output(error, test);
                    errors.push_str(&outcome.stderr);
                    if test {
                        health = health.max(outcome.exit_code);
                    } else {
                        failed = true;
                    }
                }
            }
        }
        return Ok(CommandOutput {
            stdout: output,
            stderr: errors,
            exit_code: if test {
                health
            } else if failed {
                1
            } else {
                0
            },
        });
    }
    let path = raw_array_path(command)?;
    match format_detail(&path, export, brief, verbose, no_devices) {
        Ok((output, health)) => Ok(CommandOutput {
            stdout: output,
            stderr: String::new(),
            exit_code: if test { health } else { 0 },
        }),
        Err(error) if test => Ok(detail_error_output(error, true)),
        Err(error) => Err(error),
    }
}

/// Query.c:104-135 的 map_by_uuid() + activity 判定。上游拿 /var/lib/mdadm 的映射表
/// 按 UUID 找阵列（mapfile.c:274-290 还要求 mddev_busy()），再用 md_array_active() 与
/// GET_DISK_INFO 回读的 major:minor 跟成员 st_rdev 比对，分成 undetected/active/
/// mismatch 三档；查不到条目才是 inactive + “array”。候选没有 map 文件，改扫活的
/// md 阵列（discover_arrays 的 uuid 就是 sysfs 的 md/uuid，且已过滤 clear/inactive，
/// 与 mddev_busy 同语义）。sysfs 那一行是内核 `%pU` 直接打 mddev->uuid 这块内存的
/// 16 个字节（VM g47 实测：超级块 set_uuid0=0x7e8b1cc5 对应 sysfs 的 “c51c8b7e-”），
/// 所以 0.90 的 uuid 要比 Super0::uuid_bytes()，不能用 uuid_string()。
fn member_array_membership(
    device: &Path,
    array_uuid: &[u8; 16],
    dev_number: u32,
) -> (&'static str, String) {
    // Query.c:107-127：成员归属完全以 /run/mdadm/map 为准，map_by_uuid() 只认还在
    // /proc/mdstat 里的条目；命中就拿登记录的 path 去开节点，打不开算 undetected，
    // 开得进但没在跑也算 undetected；没命中才是 inactive + 字面量 “array”。
    let entries = map_entries();
    let Some(entry) = map_by_uuid(&entries, map_superblock_uuid(array_uuid), &map_live_names())
    else {
        return ("inactive", "array".to_string());
    };
    let path = entry
        .path
        .clone()
        .unwrap_or_else(|| format!("/dev/{}", entry.devnm));
    // 条目在、但阵列开不进或没在跑，都停在 undetected（Query.c:115-125）。
    let Ok(file) = open_block_readonly(Path::new(&path)) else {
        return ("undetected", path);
    };
    let name = entry.devnm.clone();
    if !md_array_is_active(&name) {
        return ("undetected", path);
    }
    // Query.c:119-124：disc.number 先用成员超级块里的槽位号，回读的 major:minor
    // 必须正好是这台设备，否则算 mismatch。
    let member = DeviceNumber::from_path(device).ok();
    let disk = get_disk_info(&file, dev_number as i32).ok();
    let (member, disk) = match (member, disk) {
        (Some(member), Some(disk)) => (member, disk),
        _ => return ("mismatch", path),
    };
    let activity = if disk.major as u32 == member.major && disk.minor as u32 == member.minor {
        "active"
    } else {
        "mismatch"
    };
    (activity, path)
}

fn query(command: &MdCommand) -> Result<CommandOutput> {
    let array = raw_array_path(command)?;
    // Query.c:49-52：进函数先 open(dev, O_RDONLY)，打不开就是这句 exit(1)，
    // 不能把它当成“未激活的阵列”继续往下走。
    if let Some(error) = query_open_error(&array) {
        return Err(error);
    }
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
            // 上游 Query 的第二行：设备自身能读到超级块时追加成员归属描述，
            // 活动阵列的槽位匹配上就是 “active raid1 /dev/md9”（VM g38 实测）。
            // Query.c:99 的 guess_super() + load_super() 两种持久格式都要认，0.90 走
            // getinfo_super0（super0.c:437-441）交回同样的三个字段。两条 load_super
            // 都不比超级块校验和（super1.c:2315-2337、super0.c:1055-1069），所以 csum
            // 被抹掉的盘照样打印归属行（g90 Q1/Q2、g91 N5 实测两侧一致）。这条链的 fd 来自
            // Query.c:47 的 open(dev, O_RDONLY)，没有 O_DIRECT，所以候选也跟着缓冲读，
            // 保持“可能读到页缓存旧副本”这一上游行为（其余读超级块的路径走 dev_open）。
            let member_line = match Superblock::read_buffered(&array) {
                Ok(superblock) => Some((
                    superblock.array_uuid,
                    superblock.dev_number,
                    superblock.raid_disks,
                    superblock.level,
                )),
                _ => Super0::read_buffered(&array).ok().map(|super0| {
                    (
                        super0.uuid_bytes(),
                        super0.this_disk.number,
                        super0.raid_disks,
                        super0.level,
                    )
                }),
            }
            .map(|(array_uuid, dev_number, raid_disks, level)| {
                let (activity, mddev) = member_array_membership(&array, &array_uuid, dev_number);
                format!(
                    "{}: device {} in {} device {activity} {} {mddev}.  Use mdadm --examine for more detail.\n",
                    array.display(),
                    dev_number,
                    raid_disks,
                    level_name(level),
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
            stderr: format!("mdadm: {} does not appear to be active.\n", array.display()),
            exit_code: 1,
        }),
    }
}

fn stop(command: &MdCommand) -> Result<CommandOutput> {
    if command.is_flag("--scan") {
        if !command.devices.is_empty() {
            // 上游 misc_list 先 open_mddev(dev, 1)（mdadm.c:1901）：设备打不开时只有
            // “error opening”，打开成功才轮到 “--stop not meaningful …”（mdadm.c:1950）。
            let array = raw_array_path(command)?;
            if let Some(error) = md_open_error(&array) {
                return Err(error);
            }
            return Err(RaidError::Command {
                code: 1,
                stderr:
                    "mdadm: --stop not meaningful with both a --scan assembly and a device name.\n"
                        .into(),
            });
        }
        return stop_scan(command);
    }
    let array = raw_array_path(command)?;
    // 上游 Manage 的 stop 先 open_mddev：设备不存在时打印 error opening 并以
    // 退出码 1 结束，不会创建设备节点/槽位。候选以 sysfs 槽位预判，避免打开
    // 不存在设备触发内核 md 槽位自动创建，文案与退出码与上游一致。
    match stop_array_at(command, &array) {
        Ok(Some(message)) => Ok(CommandOutput {
            stdout: String::new(),
            stderr: message,
            exit_code: 0,
        }),
        Ok(None) => Ok(CommandOutput::success(String::new())),
        Err(error) => Err(error),
    }
}

/// 扫描类操作（--stop --scan、--wait-clean --scan）不因单个阵列失败而中断，
/// 把错误降为提示文本：已经是上游同文的 Command 错误直接透传，其余加候选前缀。
fn scan_error_text(error: &RaidError) -> String {
    match error {
        RaidError::Command { stderr, .. } if !stderr.is_empty() => format!("{stderr}\n"),
        other => format!("raidman-mdadm: {other}\n"),
    }
}

/// mdadm.c:1784-1826 的 misc_scan() 名单：--detail/--wait-clean --scan 按 /proc/mdstat
/// 跑两轮（先非子阵列、后子阵列），判定看 mdstat 的 “super ” 字段是不是
/// “external:/” 开头（mdadm.c:1799-1801）；每台的设备名先取 map 行的 path，取不到才
/// get_md_name(devnm)，两者都落空就是 “cannot find device file for %s” 并跳过这一台
/// （rv 不被置位）。注意 --stop --scan 走的是另一个入口 stop_scan()（mdadm.c:1829）。
fn misc_scan_targets() -> Vec<std::result::Result<PathBuf, String>> {
    let entries = map_entries();
    let live = map_live_names();
    // mdstat.c:291-299：misc_scan 用的是 mdstat_read(0, 1)，start=1 会把整张表倒序（“让
    // 组件排在合成体之前”），所以多阵列的 --detail --scan 输出次序与 /proc/mdstat 相反
    // （VM g112 F3：mdstat 里是 md126、md127，上游打的是 md127、md126）。
    let arrays: Vec<MdstatArray> = parse_mdstat(&mdstat_text()).into_iter().rev().collect();
    let mut ordered: Vec<&MdstatArray> = Vec::new();
    for member in [false, true] {
        ordered.extend(arrays.iter().filter(|array| {
            array
                .metadata_version
                .as_deref()
                .is_some_and(|version| version.starts_with("external:/"))
                == member
        }));
    }
    ordered
        .iter()
        .map(|array| {
            misc_scan_path(&array.name, &entries, &live).map_err(|notes| {
                format!("{notes}mdadm: cannot find device file for {}\n", array.name)
            })
        })
        .collect()
}

/// misc_scan() 的取路径一步，连同 get_md_name() 内部 open_mddev 的 pr_err：map 行里的
/// path 只要 stat 得动就直接用（“/unknown” 除外），否则 util.c:1029-1044 的
/// get_md_name() 拼 /dev/<devnm> 再过 is_mddev() + 块设备两道关；Err 里带的是
/// 得排在 “cannot find device file” 前面的那句 open 告警（两道关都过但节点不在时为空）。
fn misc_scan_path(
    name: &str,
    entries: &[MapEntry],
    live: &BTreeSet<String>,
) -> std::result::Result<PathBuf, String> {
    if let Some(path) = map_by_devnm(entries, name, live)
        .and_then(|entry| entry.path.as_deref())
        .filter(|path| *path != "/unknown")
        .map(PathBuf::from)
        .filter(|path| path.exists())
    {
        return Ok(path);
    }
    let fallback = PathBuf::from(format!("/dev/{name}"));
    // 先走 get_md_name() 的那句 open 告警：misc_scan 里两个入口都有，候选不能只留
    // “cannot find device file”。节点不存在/不是块设备就直接判否。
    if let Some(notes) = mddev_missing_note(&fallback.display().to_string()) {
        return Err(notes);
    }
    if let Some(notes) = mddev_probe_text(&fallback.display().to_string()) {
        return Err(notes);
    }
    if fs::metadata(&fallback)
        .map(|metadata| metadata.file_type().is_block_device())
        .unwrap_or(false)
    {
        return Ok(fallback);
    }
    Err(String::new())
}

/// /proc/mdstat 里的阵列名，顺带充当上游 stop_scan() 的扫描源。
fn mdstat_array_names() -> Vec<String> {
    parse_mdstat(&mdstat_text())
        .into_iter()
        .map(|array| array.name)
        .collect()
}

/// 上游对“阵列路径必须先是一个 md 阵列”的统一判定，只是各入口的 open 失败措辞不同：
/// open_mddev()（mdopen.c:459）用 “error opening %s: %s”、Detail()（Detail.c:87）用
/// “cannot open”、SetAction()（mdadm.c:1978）用 “Couldn't open”。三种入口在
/// “能打开但不是 md 阵列” 时都给 “%s does not appear to be an md device”
/// （Detail.c:95 与 mdopen.c:473；SetAction 用 “%s is no an md array”），调用方
/// 随后只是 rv|=1 / exit(1)。
fn md_device_error(array: &Path, open_phrase: &str, not_md: &str) -> Option<RaidError> {
    // 上游 open_mddev()（mdopen.c:459-478）只有 open(dev, O_RDONLY) 这一道真判定，
    // 不能因为 /sys/block/mdN 还在就短路放行：阵列被 stop 后 sysfs 目录还会留一阵
    // （array_state=clear），而 udev 已删掉节点，VM g61 实测这种现场下上游是
    // “cannot open/error opening/Couldn't open”，放行只会让调用方在后面的
    // md_name()/open_block_readonly() 里抛出内部文案。
    let file = match OpenOptions::new().read(true).open(array) {
        Ok(file) => file,
        Err(error) => {
            return Some(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: {open_phrase} {}: {}",
                    array.display(),
                    os_error_text(&error)
                ),
            })
        }
    };
    // 上游 md_array_valid()（util.c:229）先读 sysfs array_state、读不到再退
    // RAID_VERSION ioctl，非 md 块设备两条都失败；候选按设备号反查真实阵列名
    // （fd2devnm）再看 sysfs，/dev/md0 之类的软链接因此也能命中。
    if block_dev_name(&file)
        .or_else(|| md_name(array).ok())
        .is_some_and(|name| md_sysfs(&name).exists())
    {
        return None;
    }
    Some(RaidError::Command {
        code: 1,
        stderr: format!("mdadm: {} {not_md}", array.display()),
    })
}

/// misc_list()/main() 的 MANAGE、GROW 分支用的 open_mddev 判定。cli.rs 的
/// 解析期门也要用它：mdadm.c:1293 的 open_mddev 排在 1366 的 euid 门之前。
pub(crate) fn md_open_error(array: &Path) -> Option<RaidError> {
    md_device_error(array, "error opening", "does not appear to be an md device")
}

/// util.c:1029-1044 get_md_name() 里 is_mddev() 的失败文案：节点不存在就是
/// open_mddev（mdopen.c:463-468）的 “error opening %s: %s”，存在但不是块设备／不是
/// md 阵列则是 “%s does not appear to be an md device”。真 open 的判定在
/// md_device_error() 里，这里只补“节点在但不是块设备”那一类（上游 open() 对
/// 普通文件也会成功，失败出在 md_array_valid，文案同义）。
fn mddev_missing_note(device: &str) -> Option<String> {
    match fs::metadata(device) {
        Ok(metadata) if metadata.file_type().is_block_device() => None,
        Ok(_) => Some(format!(
            "mdadm: {device} does not appear to be an md device\n"
        )),
        Err(error) => Some(format!(
            "mdadm: error opening {device}: {}\n",
            os_error_text(&error)
        )),
    }
}

/// Monitor.c:243/271 的 is_mddev()（= mdopen.c:486 里 report_errors=1 的 open_mddev）
/// 文案版：返回 Some(整行) 表示这台不是可监控的 md 设备。
fn mddev_probe_text(device: &str) -> Option<String> {
    md_open_error(&PathBuf::from(device)).map(|error| match error {
        RaidError::Command { stderr, .. } => format!("{stderr}\n"),
        other => format!("mdadm: {other}\n"),
    })
}

/// Create.c:728-736 的成员盘预检：不存在/不可读用 “cannot open %s: %s”，存在但不是
/// 块设备用 util.c:697 的 “%s is not a block device.”，两句都 exit(2)。
fn create_member_error(path: &Path) -> Option<RaidError> {
    readonly_open_error(path).map(|error| match error {
        RaidError::Command { stderr, .. } => RaidError::Command { code: 2, stderr },
        other => other,
    })
}

/// Build.c:63-65 的成员盘预检：`stat_is_blkdev(dv->devname, NULL)`（util.c:709）打的是
/// “stat failed for %s: %s” / “%s is not a block device.”，Build() 随后 return 1。跟
/// Create 那一支的 “cannot open” + exit(2) 是两套，而且这里连设备都没 open。
fn build_member_stat_error(path: &Path) -> Option<RaidError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Some(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: stat failed for {}: {}\n",
                    path.display(),
                    os_error_text(&error)
                ),
            })
        }
    };
    (!metadata.file_type().is_block_device()).then(|| RaidError::Command {
        code: 1,
        stderr: format!("mdadm: {} is not a block device.\n", path.display()),
    })
}

/// Query.c:49-52（`fd = open(dev, O_RDONLY)`）与 util.c:692-703 fstat_is_blkdev() 的失败
/// 文案，调用方按各自入口的退出码（Query 是 1、Create 是 2）接管。这里必须是真
/// open 而不是 stat：成员盘被在役阵列以 FMODE_EXCL 绑住时 stat 得成、open 返
/// EBUSY，上游打的就是 “cannot open …”（g73 B 实例）。
fn readonly_open_error(path: &Path) -> Option<RaidError> {
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) => {
            return Some(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: cannot open {}: {}\n",
                    path.display(),
                    os_error_text(&error)
                ),
            })
        }
    };
    match file.metadata() {
        Ok(metadata) if metadata.file_type().is_block_device() => None,
        Ok(_) => Some(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: {} is not a block device.\n", path.display()),
        }),
        // util.c:695-698：刚 open 成功就 fstat 失败（设备中途消失）是另一句文案。
        Err(error) => Some(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: fstat failed for {}: {}\n",
                path.display(),
                os_error_text(&error)
            ),
        }),
    }
}

/// 路径是否指向内核已登记的 md 阵列（包含装配好但未运行的 inactive 阵列）。
fn is_md_array(array: &Path) -> bool {
    if md_name(array).is_ok_and(|name| md_sysfs(&name).exists()) {
        return true;
    }
    OpenOptions::new()
        .read(true)
        .open(array)
        .ok()
        .and_then(|file| block_dev_name(&file))
        .is_some_and(|name| md_sysfs(&name).exists())
}

/// Query.c:49-52 只有一句 open(dev, O_RDONLY)：字符设备（/dev/null）开得成，然
/// 后靠 md_get_array_info 的 errno 与 major(stb.st_rdev) 分派“is not an md array”
/// 等三种说法并返 0。候选不能提前拿 fstat_is_blkdev 拦一道，否则上游那句会被
/// 换成候选自建的“is not a block device.”、退出码也会从 0 变成 1。
fn query_open_error(path: &Path) -> Option<RaidError> {
    match OpenOptions::new().read(true).open(path) {
        Ok(_) => None,
        Err(error) => Some(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: cannot open {}: {}\n",
                path.display(),
                os_error_text(&error)
            ),
        }),
    }
}

/// 上游 stat_is_blkdev()（util.c:709）的两种失败文案，Wait()/WaitClean()
/// （Monitor.c:1284/1358）据此静默或报错后退 2。
fn block_stat_error(array: &Path) -> Option<RaidError> {
    let metadata = match fs::metadata(array) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Some(RaidError::Command {
                code: 2,
                stderr: format!(
                    "mdadm: stat failed for {}: {}",
                    array.display(),
                    os_error_text(&error)
                ),
            })
        }
    };
    if !metadata.file_type().is_block_device() {
        return Some(RaidError::Command {
            code: 2,
            stderr: format!("mdadm: {} is not a block device.", array.display()),
        });
    }
    None
}

/// 上游 stop_scan()（mdadm.c:1829）：反复扫 /proc/mdstat 拆阵列，循环条件是
/// “!last && err”，所以一轮全部成功就只跑一轮；每轮把 will_retry=!last 交给
/// Manage_stop，而 will_retry 且 verbose==0 时 verbose 被降为 -1（Manage.c:187），
/// 默认 verbosity 下 “--stop --scan” 因此完全静默；退出码取最后一轮的 err。
fn stop_scan(command: &MdCommand) -> Result<CommandOutput> {
    let base = verbosity(command);
    let mut stderr = String::new();
    // 退出码取最后一轮的 err，所以每轮开头重新置位。
    let mut failed;
    let mut progress = true;
    let mut last = false;
    loop {
        if !progress {
            last = true;
        }
        progress = false;
        failed = false;
        let announce = if last { base >= 0 } else { base > 0 };
        for name in mdstat_array_names() {
            let array = PathBuf::from(format!("/dev/{name}"));
            if !Path::new(&md_sysfs(&name)).exists() {
                continue;
            }
            match stop_array_at(command, &array) {
                Ok(message) => {
                    progress = true;
                    if announce {
                        if let Some(message) = message {
                            stderr.push_str(&message);
                        }
                    }
                }
                Err(error) => {
                    if announce {
                        stderr.push_str(&scan_error_text(&error));
                    }
                    failed = true;
                }
            }
        }
        // 上游的循环条件：last 轮跑完、或本轮没有失败时就收尾。
        if last || !failed {
            break;
        }
    }
    Ok(CommandOutput {
        stdout: String::new(),
        stderr,
        exit_code: if failed { 1 } else { 0 },
    })
}

/// stop() 的单阵列部分，供 --scan 复用；返回 verbose 门槛内的提示文案。
fn stop_array_at(command: &MdCommand, array: &Path) -> Result<Option<String>> {
    // 上游 Manage_stop 之前 misc_list 已经 open_mddev（mdadm.c:1941）：拿不到 md
    // 阵列时只报 “error opening”/“does not appear to be an md device”，不会走到拿锁。
    if let Some(error) = md_open_error(array) {
        return Err(error);
    }
    let _lock = ArrayLock::acquire(array, "stop")?;
    // Manage.c:191-227：close(fd) 之后重开 O_RDONLY|O_EXCL 抢独占，抢不到只打
    // “Cannot get exclusive access …” 并 return 1（`verbose >= 0` 门槛内，--quiet 全静默
    // 但退出码不变），STOP_ARRAY 根本不会下发。挡住它的必须是内核的 bd_claim 类持有者：
    // VM g122/g123 实测普通 O_RDONLY 与 O_RDONLY|O_EXCL 的后台持有者都挡不住两侧，
    // g124 用 mount（U1/U3/U4 三种停法）才拿到上游真值。
    let file = match open_block_readonly_exclusive(array) {
        Ok(file) => file,
        Err(_) => {
            return Err(RaidError::Command {
                code: 1,
                stderr: if verbosity(command) >= 0 {
                    format!(
                        "mdadm: Cannot get exclusive access to {}:\
                         Perhaps a running process, mounted filesystem or active volume group?",
                        array.display()
                    )
                } else {
                    String::new()
                },
            })
        }
    };
    stop_array(&file, false)?;
    // Manage.c:473-475：STOP_ARRAY 成完才把 map 里这一条划掉，失败时（上面已返错）
    // 条目保留，下一次 --detail --export 仍然打得到 MD_DEVNAME。
    if let Ok(name) = md_name(array) {
        map_remove(&name);
    }
    // 上游 Manage.c:471-472 的 “stopped %s” 也在 verbose >= 0 门槛内，--quiet 时静默。
    Ok(if verbosity(command) >= 0 {
        Some(format!("mdadm: stopped {}\n", array.display()))
    } else {
        None
    })
}

fn find_member(members: &[KernelMember], selector: &str) -> Result<KernelMember> {
    let path = selector_path(selector);
    let numbers = selector_numbers(selector).or_else(|| DeviceNumber::from_path(&path).ok());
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
                // 不比 sb.checksum_valid()：Manage.c:733-766 的采样循环只要求
                // md_get_disk_info 成功 + SYNC 位 + load_super 返回 0，而 load_super1
                // （super1.c:2208-2360）只看 magic/major_version/super_offset 三项自校验。
                // VM g132 X1 两侧真值：把两台在盘成员的 csum 抹掉后，上游照样
                // `added /dev/loop21` 退 0，候选先前报“阵列没有可用的 1.2 持久超级块”。
                if best
                    .as_ref()
                    .is_none_or(|current: &Superblock| sb.events > current.events)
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

/// Manage.c:867-888：新成员的 desc 槽位号一律从 raid_disks 往上找第一个空槽——
/// GET_DISK_INFO 失败、major==minor==0 或 state&REMOVED 都算空，盘上超级块记的旧号码
/// 不参与（862-866 的注释写明这是给 2.6.17 及更早“超级块自己挑号码”留的兼容写法）。
/// VM g92 M5/M6：上游把 role 0 的旧成员 --add 回来时用的是号码 2，不是超级块里的 0。
fn next_member_number(members: &[KernelMember], number_start: u32) -> Result<u32> {
    let used: BTreeSet<u32> = members
        .iter()
        .filter(|member| {
            (member.disk.major | member.disk.minor) != 0 && member.disk.state & DISK_REMOVED == 0
        })
        .map(|member| member.disk.number as u32)
        .collect();
    if number_start >= 1920 {
        return Err(RaidError::Validation("没有可用的超级块设备编号".into()));
    }
    (number_start..1920)
        .find(|number| !used.contains(number))
        .ok_or_else(|| RaidError::Validation("没有可用的超级块设备编号".into()))
}

/// super1.c:1724-1734 add_to_super1() 的 state → dev_roles[slot] 映射：先抹掉
/// MD_DISK_FAILFAST（bit10），然后 ACTIVE&&SYNC → raid_disk、JOURNAL → 0xfffd、
/// “除了 ACTIVE 之外什么都不剩” → 0xffff spare，其余任何一位（含 MD_DISK_WRITEMOSTLY
/// bit9）→ 0xfffe FAULTY。内核 super_1_validate（md.c:1932 那一支）再按同一个值决定
/// 要不要 set_bit(Faulty)，所以 `--add --write-mostly` 的盘在上游 sysfs 里是
/// faulty 而不是 spare（VM parity-v48 manage-add-flags 两侧实测）。
fn role_for_disk_state(state: i32, raid_disk: i32) -> u16 {
    let dk_state = state & !DISK_FAILFAST;
    if dk_state & DISK_ACTIVE != 0 && dk_state & DISK_SYNC != 0 {
        raid_disk as u16
    } else if dk_state & DISK_JOURNAL != 0 {
        MD_ROLE_JOURNAL as u16
    } else if dk_state & !DISK_ACTIVE == 0 {
        ROLE_SPARE
    } else {
        ROLE_FAULTY
    }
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
    // Manage.c:759/799 的两次 load_super 都不比超级块校验和（super1.c:2315-2337 只看
    // magic/major_version/super_offset），Manage.c:766-776 还明写“完全死掉的阵列……只
    // 能靠内核检查”。所以 csum 被抹掉的盘到这里照样算“有本阵列身份”，最终由
    // ADD_NEW_DISK 里的 super_1_load 拦下来（VM g92 M5：上游对坏 csum 的旧成员
    // --add，走的正是 attempt_re_add 失败后 add_to_super 重写超级块的裸盘路线）。
    if let Some(superblock) = &existing {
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
    let dev_number = next_member_number(members, number_start)?;
    // ADD_NEW_DISK 那份 mdu_disk_info_t：Manage.c:889 的 disc.state = 0 起算，再按
    // dv->writemostly/dv->failfast 叠位（Manage.c:918-922），只有 disposition 是
    // journal/active 时才另加 SYNC|ACTIVE。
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
    let definition = NewMember {
        dev_number,
        role: Some(role_for_disk_state(disk.state, disk.raid_disk)),
        device_uuid: existing
            .as_ref()
            .map(|superblock| superblock.device_uuid)
            .unwrap_or_else(|| *uuid::Uuid::new_v4().as_bytes()),
        devflags: flags.apply_devflags(existing.as_ref().map(|sb| sb.devflags).unwrap_or_default()),
    };
    // write_init_super1()（super1.c:2012-2013）落盘前把非 journal 盘的 events 归零：
    // `if (!(di->disk.state & (1<<MD_DISK_JOURNAL))) sb->events = 0;`。上一版在这里继承
    // 样本超级块的 events，而 FAULTY 盘的超级块内核又不回写（md.c:2891 “skipping
    // faulty”），差值就留在盘上（parity-v48 manage-add-flags 的 Events 0 vs 1）。
    let events = if disk.state & DISK_JOURNAL != 0 {
        base.events
    } else {
        0
    };
    // 加的盘不参与“新阵列是否已同步”的判定，上游 store_super 只把它当成现有阵列的
    // 一份副本，resync_offset 保持 MaxSector。
    let mut superblock = base.for_device(&definition, sectors, events, MAX_SECTOR);
    if !conf_createinfo().bblist {
        // 同 create：write_init_super1 末尾的 bbl=no 门（super1.c:2126）对每一次
        // store_super 都生效，--add 写新成员超级块时也一样。
        superblock.disable_bblog();
    }
    if superblock.max_dev <= dev_number {
        superblock.max_dev = dev_number + 1;
        superblock
            .roles
            .resize(superblock.max_dev as usize, ROLE_SPARE);
    }
    superblock.roles[dev_number as usize] = definition.role.unwrap_or(ROLE_SPARE);
    superblock.refresh_checksum();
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
    // write_init_super1()（super1.c:2145-2149）写完超级块紧接着对新盘调
    // write_bitmap1(NodeNumUpdate)：整段内部位区按样本盘那份 bitmap_super 的几何重写到
    // 新盘上（super1.c:2764-2818，首页开头 256 字节是头、其余 0xFF）。VM parity-v48
    // csumrun12-manage-add：候选先前只写超级块，新盘位区全零，上游那边同一偏移能读出
    // bits=1/chunksize=64MiB 的位图。`for_device()` 克隆了样本超级块，那份头跟着过来。
    if let Some(payload) = plan.superblock.copied_bitmap_payload() {
        write_bitmap_area(
            &target_file,
            plan.superblock.internal_bitmap_position(),
            &payload,
        )?;
    }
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
    array_file: &File,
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
    // 这里不再比 superblock.checksum_valid()：Manage.c:799 的 load_super 不校校验和
    //（super1.c:2315-2337），坏盘一路走到下面的槽位门与 ADD_NEW_DISK 才被内核拦下。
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
    // Manage.c:616-618：attempt_re_add 先 md_get_disk_info(盘上记的那个号码)，要求
    // “这个号码的槽位还在阵列里并且是空的（major==minor==0）”，否则直接 skip_re_add。
    // 热移除后的盘根本没有那个 desc_nr，6.8 内核的 GET_DISK_INFO 会退 -EINVAL（VM g94
    // A3/B10 实测：盘上 csum 完好、role 仍是 Active device 0 的已移除成员，--re-add 也
    // 是一句 is not possible + rc1）。
    let slot_ok = match get_disk_info(array_file, superblock.dev_number as i32) {
        Ok(disk) => disk.major == 0 && disk.minor == 0,
        Err(_) => false,
    };
    if !slot_ok {
        return Ok(None);
    }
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
    superblock.refresh_checksum();
    let disk = KernelDiskInfo {
        number: superblock.dev_number as i32,
        major: numbers.major as i32,
        minor: numbers.minor as i32,
        raid_disk: role as i32,
        // Manage.c:623 直接用 mdi.disk.state，而 getinfo_super1 对 role<raid_disks 的
        // 盘给的是 “6”（super1.c:1098：active + in sync），再叠上 devflags 里的
        // writemostly/failfast。没有 SYNC 位的话会被内核当成普通 hot-add 看待。
        state: flags.apply_state(DISK_ACTIVE | DISK_SYNC),
    };
    Ok(Some(ReaddPlan {
        path: path.to_path_buf(),
        superblock,
        disk,
        remove_faulty,
        rewrite: !flags.is_empty(),
    }))
}

fn execute_readd(array_file: &File, plan: &ReaddPlan, force: bool) -> Result<ReaddAttempt> {
    if plan.remove_faulty {
        // Manage.c:1603-1605 的 disposition 'F'：先热删故障盘，但上游丢掉返回值，
        // 删不动也继续往下走 dev_open + ADD_NEW_DISK。
        let _ = hot_remove_disk(
            array_file,
            DeviceNumber {
                major: plan.disk.major as u32,
                minor: plan.disk.minor as u32,
            },
            force,
        );
    }
    if plan.rewrite {
        // Manage.c:642-678：只有显式要求改成员标志才重开 O_RDWR 写一次超级块。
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
    }
    if let Err(error) = add_new_disk_error(array_file, plan.disk) {
        // Manage.c:686-692：只有 ENOMEM/EROFS 算硬失败，其余一律 skip_re_add。
        if matches!(error.raw_os_error(), Some(libc::ENOMEM) | Some(libc::EROFS)) {
            return Ok(ReaddAttempt::Failed(format!(
                "mdadm: add new device failed for {}: {}",
                plan.path.display(),
                crate::md_ioctl::strerror(&error)
            )));
        }
        return Ok(ReaddAttempt::Skip);
    }
    Ok(ReaddAttempt::Added)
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
) -> Result<ManageChange> {
    ensure_redundant_array(info)?;
    validate_member_flags(info, flags)?;
    let path = device_path(value);
    let base = array_base_superblock(members)?;
    // disposition 'a' 与 'A' 的差别只在 Manage_add:797 要不要跳 attempt_re_add（只有 'S'
    // 跳），sysfs state=re-add 那条优先路只对 'A'/'F' 开（Manage.c:1589-1591）。
    if !spare_only {
        if let Some(plan) = prepare_readd(array_file, &path, members, &base, flags)? {
            match execute_readd(array_file, &plan, force)? {
                // Manage.c:681-685：attempt_re_add 成功就 return 1，Manage_add:1052 的
                // “added %s” 根本轮不到，打的是它自己的 “re-added %s”。
                ReaddAttempt::Added => {
                    return Ok(ManageChange::CountedMessage(format!(
                        "re-added {}",
                        path.display()
                    )))
                }
                ReaddAttempt::Failed(message) => {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: message,
                    })
                }
                ReaddAttempt::Skip => {}
            }
        }
    }
    let plan = prepare_spare(&path, members, &base, base.raid_disks, None, flags, force)?;
    match plan {
        Some(plan) => {
            execute_spare(array_file, &plan)?;
            Ok(ManageChange::Counted)
        }
        None => Err(RaidError::Command {
            code: 1,
            // 上游 Manage.c:1610 先 `dev_open(dv->devname, O_RDONLY|O_EXCL)`，已是成员的
            // 盘被 md 扣住，O_EXCL 拿不到 → `Cannot open %s: %s` + EBUSY（VM g69 实测）。
            stderr: format!("mdadm: Cannot open {value}: Device or resource busy"),
        }),
    }
}

fn manage_readd(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    array: &Path,
    name: &str,
    value: &str,
    flags: MemberFlags,
    force: bool,
    silent: bool,
) -> Result<ManageChange> {
    ensure_redundant_array(info)?;
    validate_member_flags(info, flags)?;
    let path = selector_path(value);
    let numbers = selector_numbers(value)
        .map(Ok)
        .unwrap_or_else(|| DeviceNumber::from_path(&path))?;
    // Manage.c:1589-1596：--re-add 先写 sysfs dev-<id>/state=re-add，让内核自己把盘拉回
    // 来；成功就打 “re-add %s to %s succeed”（dv->devname + info.sys_name）后 break
    // ——既不 count++ 也不写超级块（VM g94 B2：上游 Events 是内核抬的 20）。disposition
    // 'M'（--re-add missing）不在那条 if 里，直接从 dev_open + Manage_add 走起。
    if !silent {
        if let Some(member) = members
            .iter()
            .find(|member| member_numbers(member) == numbers)
        {
            if member
                .sysfs
                .as_ref()
                .is_some_and(|sysfs| fs::write(sysfs.join("state"), "re-add").is_ok())
            {
                return Ok(ManageChange::Message(format!(
                    "re-add {value} to {name} succeed"
                )));
            }
            // 内核不认这次 re-add（在位健康盘会拒），接着 Manage.c:1602-1616 的
            // dev_open(O_RDONLY|O_EXCL) 也拿不到阵列还在用的盘 → Cannot open + abort。
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: Cannot open {value}: Device or resource busy"),
            });
        }
    }
    let base = array_base_superblock(members)?;
    // Manage.c:822-826（disposition 'A'）：两个 %s 都是命令行里的那个写法。
    let not_possible = || RaidError::Command {
        code: 1,
        stderr: format!(
            "mdadm: --re-add for {value} to {} is not possible",
            array.display()
        ),
    };
    let plan = match prepare_readd(array_file, &path, members, &base, flags) {
        Ok(plan) => plan,
        // disposition 'M' 在 Manage_add 的每一道容量/尺寸门上都是 return 0（Manage.c:807
        // 819/880），候选把同位置的中文 Validation 也当成“跳过”。
        Err(_) if silent => return Ok(ManageChange::None),
        Err(error) => return Err(error),
    };
    let Some(plan) = plan else {
        if silent {
            return Ok(ManageChange::None);
        }
        return Err(not_possible());
    };
    match execute_readd(array_file, &plan, force)? {
        ReaddAttempt::Added => Ok(ManageChange::Counted),
        ReaddAttempt::Failed(_) if silent => Ok(ManageChange::None),
        ReaddAttempt::Failed(message) => Err(RaidError::Command {
            code: 1,
            stderr: message,
        }),
        // attempt_re_add 退 0 回到 Manage_add 的 disposition 判定，'A' 到此只有这一句
        //（VM g94 A3/B10：已热移除的盘拿不回原槽位）；'M' 则是静默 return 0。
        ReaddAttempt::Skip if silent => Ok(ManageChange::None),
        ReaddAttempt::Skip => Err(not_possible()),
    }
}

/// Manage.c:1297-1326 is_remove_safe()：avail[] 只数 “raid_disk>=0 且 MD_DISK_SYNC 且不
/// 是目标” 的槽位，再交给 enough(level, raid_disks, layout, clean=1, avail)。注意它看的
/// 是 SYNC 而不是 ACTIVE，重建中的盘（In_sync 未置）救不了这道门。
fn remove_safe(info: &ArrayInfo, members: &[KernelMember], target: DeviceNumber) -> bool {
    let raid_disks = info.raid_disks.max(0) as usize;
    let mut slots = vec![false; raid_disks];
    for member in members {
        if member.disk.raid_disk < 0 || member.disk.state & DISK_SYNC == 0 {
            continue;
        }
        if member_numbers(member) == target {
            continue;
        }
        if (member.disk.raid_disk as usize) < raid_disks {
            slots[member.disk.raid_disk as usize] = true;
        }
    }
    enough_slots(
        info.level,
        raid_disks as u32,
        info.layout.max(0) as u32,
        true,
        &slots,
    )
}

fn manage_fail(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    array: &Path,
    selector: &str,
) -> Result<ManageChange> {
    ensure_redundant_array(info)?;
    let member = find_member(members, selector)?;
    // Manage.c:1657-1663 的 'f' 分支在任何 SET_DISK_FAULTY 之前无条件先过 is_remove_safe
    //（不管目标是不是已经 faulty），不够就是一句 “Cannot remove %s from %s, array will be
    // failed.” + abort rc1，阵列一个 Events 都不抬（VM g94 A5）。
    if !remove_safe(info, members, member_numbers(&member)) {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: Cannot remove {selector} from {}, array will be failed.",
                array.display()
            ),
        });
    }
    // 上游同样不重复判“已经 faulty”：Manage.c:1667-1680 写一次 sysfs（或
    // SET_DISK_FAULTY）就 count++ 并打 “set %s faulty in %s”，所以这里也照旧执行。
    set_disk_faulty(array_file, member_numbers(&member))?;
    Ok(ManageChange::Counted)
}

fn manage_remove(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    selector: &str,
    // Manage.c:1646 把 verbose 当 force 传进来（与 manage_replace 那个真的 --force 不是
    // 一个东西），所以这里的预算实际取决于 -v：给了 --verbose 就是 500 次×10ms。
    force: bool,
) -> Result<bool> {
    ensure_redundant_array(info)?;
    let member = find_member(members, selector)?;
    if member.disk.state & DISK_ACTIVE != 0 && member.disk.state & DISK_FAULTY == 0 {
        // 上游 Manage.c:1151：活动成员直接 HOT_REMOVE_DISK 会被内核以 EBUSY 拒绝（重试
        // 预算用尽后同样是这一句），候选不白等那 50ms/5s。
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: hot remove failed for {selector}: Device or resource busy"),
        });
    }
    // Manage.c:1130/1151-1154：重试后仍失败则 pr_err(“hot remove failed for %s: %s”)
    // 并用 dv->devname（就是命令行里那个写法）+ strerror(errno)。
    if let Err(error) = hot_remove_disk(array_file, member_numbers(&member), force) {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: hot remove failed for {selector}: {error}"),
        });
    }
    Ok(true)
}

fn manage_member_flags(
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    selector: &str,
    flags: MemberFlags,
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
    if member.disk.state & DISK_ACTIVE != 0 && member.disk.state & DISK_FAULTY == 0 {
        set_disk_faulty(array_file, member_numbers(&member))?;
    }
    if let Err(error) = hot_remove_disk(array_file, member_numbers(&member), force) {
        // Manage.c:1151-1154 的同一条文案（--replace 要先热删被替成员）
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: hot remove failed for {selector}: {error}"),
        });
    }
    execute_spare(array_file, &plan)?;
    Ok(true)
}

/// Manage.c:1373 后面的整个 dv 循环（1421-1583）先把四个关键字拆成具体成员，再进
/// disposition switch。下面这三个小工具就是那一步的原料。
///
/// util.c:1064-1078 get_maj_min()：形如 `%d:%d` 的写法直接给号码。add_faulty()、
/// add_detached()、add_set() 展开出来的名字就是这种形式（Manage.c:517/551/583），而
/// /dev 里的成员节点可能被 udev 收走，所以上游只信号码。
fn selector_numbers(value: &str) -> Option<DeviceNumber> {
    let (major, minor) = value.split_once(':')?;
    Some(DeviceNumber {
        major: major.parse::<u32>().ok()?,
        minor: minor.parse::<u32>().ok()?,
    })
}

/// `major:minor` 写法映射到 /dev/block 下的节点（只为拿超级块时有个能 open 的路径），
/// 其余仍走 device_path()。
fn selector_path(value: &str) -> PathBuf {
    match selector_numbers(value) {
        Some(numbers) => PathBuf::from(format!("/dev/block/{}:{}", numbers.major, numbers.minor)),
        None => device_path(value),
    }
}

/// Manage.c:539-545 add_detached() 的判据：`dev_open("%d:%d", O_RDONLY)` 退 ENXIO 才算
/// 真的不在了；其它 errno（EACCES 之类）一律视为“可能不是 detached”而跳过。
fn device_is_detached(numbers: DeviceNumber) -> bool {
    let path = format!("/dev/block/{}:{}", numbers.major, numbers.minor);
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(_) => false,
        Err(error) => error.raw_os_error() == Some(libc::ENXIO),
    }
}

/// mdadm.c:891-1013 的 devmode 字符，只给几句 “not -%c” 文案用。--writemostly 走
/// mdadm.c:966/1013 的 `devmode = opt`（opt='W'），--readwrite 在 MANAGE 里是阵列级的
/// -w，成员级标志不会和关键字同时出现，所以统一归到 'W'。
fn manage_disposition(action: Option<&str>) -> char {
    match action {
        Some("--add") | Some("--zero-superblock") => 'a',
        Some("--add-spare") => 'S',
        Some("--add-journal") => 'j',
        Some("--re-add") => 'A',
        Some("--fail") => 'f',
        Some("--remove") => 'r',
        Some("--replace") => 'R',
        _ => 'W',
    }
}

/// Manage.c:1421-1507 展开出来的一个具体单元：selector 是命令行原文，或者
/// add_faulty() 那种 `major:minor`；silent 表示 disposition 'M'（--re-add missing，
/// 任何不合适的盘都静默跳过、不 count）。
struct ManageUnit {
    selector: String,
    silent: bool,
}

/// Manage.c:1426-1507：failed/faulty、detached、missing、set-X 都不是设备名，先按当前
/// disposition 过门（门不过就是上游那句 pr_err + abort rc1），再把门后的成员展开成
/// 一条一个单元（VM g95 F2：`--re-add failed` 打两行 “re-add 7:7/7:20 to md124
/// succeed”；F4：没有 faulty 盘时 `--remove failed` 空输出退 0）。
fn manage_units(
    config: Option<&str>,
    members: &[KernelMember],
    info: &ArrayInfo,
    name: &str,
    devname: &str,
    operation: &DeviceOperation,
) -> Result<Vec<ManageUnit>> {
    let selector = operation.device.as_str();
    let disposition = manage_disposition(operation.action.as_deref());
    let unit = |selector: String, silent: bool| ManageUnit { selector, silent };
    let present = |member: &KernelMember| (member.disk.major | member.disk.minor) != 0;

    if selector == "failed" || selector == "faulty" {
        if !matches!(disposition, 'A' | 'r') {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: {selector} only meaningful with -r or --re-add, not -{disposition}\n"
                ),
            });
        }
        return Ok(members
            .iter()
            .filter(|member| present(member) && member.disk.state & DISK_FAULTY != 0)
            .map(|member| {
                unit(
                    format!("{}:{}", member.disk.major, member.disk.minor),
                    false,
                )
            })
            .collect());
    }

    if selector == "detached" {
        if !matches!(disposition, 'r' | 'f') {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: {selector} only meaningful with -r of -f, not -{disposition}\n"
                ),
            });
        }
        return Ok(members
            .iter()
            .filter(|member| {
                present(member)
                    && device_is_detached(DeviceNumber {
                        major: member.disk.major as u32,
                        minor: member.disk.minor as u32,
                    })
            })
            .map(|member| {
                unit(
                    format!("{}:{}", member.disk.major, member.disk.minor),
                    false,
                )
            })
            .collect());
    }

    if selector == "missing" {
        if disposition != 'A' {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: 'missing' only meaningful with --re-add\n".into(),
            });
        }
        // Manage.c:1442-1475：把 conf_get_devs() 的每台盘都挂成 disposition 'M'，已是
        // 成员的盘在 Manage_add 的 attempt_re_add 里自己会跳出来。
        return Ok(conf_get_devs(config)
            .into_iter()
            .filter(|path| {
                !members
                    .iter()
                    .any(|member| member.path.as_ref() == Some(path))
            })
            .map(|path| unit(path.display().to_string(), true))
            .collect());
    }

    if selector.starts_with("set-") && selector.len() == 5 {
        if !matches!(disposition, 'r' | 'f') {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: '{selector}' only meaningful with -r or -f\n"),
            });
        }
        if info.level != 10 {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: '{selector}' only meaningful with RAID10 arrays\n"),
            });
        }
        let layout = info.layout.max(0) as u32;
        let copies = ((layout & 0xff) * ((layout >> 8) & 0xff)) as i32;
        let letter = selector.as_bytes()[4] as i32;
        if copies == 0
            || info.raid_disks % copies != 0
            || letter < 65
            || copies > 26
            || letter >= 65 + copies
        {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: '{selector}' not meaningful with this array\n"),
            });
        }
        let set = letter - 65;
        return Ok(members
            .iter()
            .filter(|member| {
                present(member)
                    && member.disk.raid_disk >= 0
                    && member.disk.raid_disk % copies == set
            })
            .map(|member| {
                unit(
                    format!("{}:{}", member.disk.major, member.disk.minor),
                    false,
                )
            })
            .collect());
    }

    // Manage.c:1506-1538：既没有 '/' 也没有 ':' 的短写法当成内核块设备名（sda1/loop3），
    // 只有 -r/-f/-I 能用，而且必须真在阵列的 dev-<内核名> sysfs 目录下。
    if !selector.contains('/') && !selector.contains(':') && selector.len() < 50 {
        if !matches!(disposition, 'r' | 'f' | 'I') {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: {selector} only meaningful with -r, -f or -I, not -{disposition}\n"
                ),
            });
        }
        let dir = Path::new("/sys/block")
            .join(name)
            .join(format!("dev-{selector}"));
        let known = fs::read(&dir.join("block/dev"))
            .ok()
            .and_then(|text| selector_numbers(&String::from_utf8_lossy(&text).trim().to_string()))
            .is_some()
            || fs::metadata(dir.join("state")).is_ok();
        if !known {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: {selector} does not appear to be a component of {devname}\n"
                ),
            });
        }
    }

    Ok(vec![unit(selector.to_string(), false)])
}

fn apply_manage_operation(
    array_file: &File,
    members: &mut Vec<KernelMember>,
    info: &ArrayInfo,
    array: &Path,
    name: &str,
    operation: &DeviceOperation,
    unit: &ManageUnit,
    force: bool,
    verbose: i32,
) -> Result<ManageChange> {
    let mut flags = MemberFlags::from_flags(&operation.flags);
    if operation.action.as_deref() == Some("--readwrite") && flags.is_empty() {
        flags.writemostly = Some(false);
    }
    let selector = unit.selector.as_str();
    let silent = unit.silent;
    match operation.action.as_deref() {
        Some("--add") => manage_add(array_file, members, info, selector, flags, force, false),
        Some("--add-spare") => manage_add(array_file, members, info, selector, flags, force, true),
        Some("--re-add") => manage_readd(
            array_file, members, info, array, name, selector, flags, force, silent,
        ),
        Some("--fail") => manage_fail(array_file, members, info, array, selector),
        Some("--remove") => {
            manage_remove(array_file, members, info, selector, verbose != 0).map(counted)
        }
        Some("--replace") => Err(RaidError::Validation("--replace 需要 --with".into())),
        Some("--readwrite") | None if !flags.is_empty() => {
            manage_member_flags(members, info, selector, flags).map(counted)
        }
        Some("--readonly") => Err(RaidError::Validation(
            "阵列 --readonly 模式不能指定成员设备".into(),
        )),
        Some("--zero-superblock") => {
            Superblock::zero(&device_path(selector))?;
            Ok(ManageChange::Counted)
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
    // 上游这几句用的都是 dv->devname，即命令行里（或 add_faulty 展开时）的原拼写，
    // 不会把裸设备名补成 /dev/xxx，也不会把 `major:minor` 再加工。
    let path = device;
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
    let array = raw_array_path(command)?;
    // 上游 mdadm.c:1294 在 MANAGE 模式入口处无条件 open_mddev(devname, 1)，失败即
    // exit(1)；候选同样在拿锁前做检查，避免抛出锁目录的中文参数错误。
    if let Some(error) = md_open_error(&array) {
        return Err(error);
    }
    let name = md_name(&array)?;
    let _lock = ArrayLock::acquire(&array, "manage")?;
    let file = open_block(&array, false)?;
    // Manage.c:1373-1729 的形参 `test` 只出现在两处返回码上（1721-1722 的
    // `test && count == 0 → 2`、1729 的 abort `!test && busy ? 2 : 1`），中途没有任
    // 一个 “if (test) continue”，所以上游的 MANAGE --test 从来不是 dry-run：VM g69 实测
    // `--manage /dev/md9 --test --add 空闲盘` 真的加盘并打 “added …”、`--test --fail`
    // 真的置 (F)、`--test --remove` 真的摘盘。
    let test = command.is_flag("--test");
    let actions = manage_actions(command);
    let (readonly, writable) = (actions.readonly, actions.writable);

    // mdadm.c:1399：Manage_ro 排在 Manage_subdevs 之前，它一旦 rv!=0，后面的
    // 成员动作/run/stop 全被 `!rv` 挡掉（VM g69 实测 `--readonly --add X` 只报
    // readonly 那一句，没有 “added …”）。
    if readonly || writable {
        // Manage.c:31-111 Manage_ro()：上游只用 STOP_ARRAY_RO / RESTART_ARRAY_RW，
        // 成功时一条也不打；阵列未激活先报 “does not appear to be active.”，
        // 失败是 `failed to set readonly|writable for %s: %s` + strerror（VM g39 三态实测）。
        let devname = array.display().to_string();
        if !md_array_is_active(&name) {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: {devname} does not appear to be active.\n"),
            });
        }
        set_array_ro(&file, readonly).map_err(|reason| RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: failed to set {} for {devname}: {reason}\n",
                if readonly { "readonly" } else { "writable" }
            ),
        })?;
    }
    let mut members = kernel_members(&file, &name);

    if command.device_operations.is_empty() {
        // 上游 mdadm.c:1402-1404 只在 devs_found > 1 时才调 Manage_subdevs，所以没有成员
        // 设备动作时那两条 test 返回码根本走不到，--test 对 --run/--readonly 毫无影响。
        if actions.run {
            return manage_run(command, &name, &array);
        }
        if actions.stop {
            // Manage.c:205-215 的 Manage_stop 先 close(fd) 再 O_RDONLY|O_EXCL 重开，
            // 候选也要先交还已持有的 fd 与阵列锁，否则独占打开会被自己挡住（同 a4c）。
            drop(file);
            drop(_lock);
            let message = stop_array_at(command, &array)?;
            return Ok(CommandOutput {
                stdout: String::new(),
                stderr: message.unwrap_or_default(),
                exit_code: 0,
            });
        }
        // mdadm.c:1396-1411：MANAGE 分派里 c.readonly/--with/--run/--stop 四个判定全都不命中
        // 时什么也不发生，rv 保持 0，所以没有任何动作的 --manage 是空输出退 0。
        return Ok(CommandOutput::success(String::new()));
    }

    let info = get_array_info(&file)?;
    // Manage_subdevs 的 devname 形参就是命令行里那个阵列写法，几句 pr_err 直接引用它。
    let array_text = array.display().to_string();
    let mut messages = Vec::new();
    // Manage.c 的 count：一次成功落地的成员动作算一次，只用于 --test 的退出口。
    let mut count = 0usize;
    // 上游每条 pr_err 都是当场写 stderr 的，goto abort 不会把前面已经打掉的行收回；候选
    // 是把消息攒到最后一起输出，所以中途出错时要先把手头消息拼到错误文本前面。
    let mut failure = None;
    for operation in &command.device_operations {
        // 上游文案要引用设备在阵列里的槽位，操作后就不一定能查到了，先取出来。
        let slot = find_member(&members, &operation.device)
            .ok()
            .map(|member| member.disk.raid_disk);
        let mut replacement = None;
        // Manage.c:1426-1507：关键字先展开成具体成员，再一台一台过 disposition switch。
        let units = match manage_units(
            command.option("--config"),
            &members,
            &info,
            &name,
            &array_text,
            operation,
        ) {
            Ok(units) => units,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        // 失败一律按 Manage.c:1729 的 abort 退 1（`!test && busy` 才可能是 2，候选的成
        // 员动作失败路径没有 EBUSY→2 的分支）。
        let mut aborted = false;
        for unit in &units {
            let change = if operation.action.as_deref() == Some("--replace") {
                match command.option("--with") {
                    Some(with) => {
                        replacement = Some(with);
                        manage_replace(
                            &file,
                            &mut members,
                            &info,
                            &unit.selector,
                            with,
                            MemberFlags::from_flags(&operation.flags),
                            command.is_flag("--force"),
                        )
                        .map(counted)
                    }
                    None => Err(RaidError::Validation("--replace 需要 --with".into())),
                }
            } else {
                apply_manage_operation(
                    &file,
                    &mut members,
                    &info,
                    &array,
                    &name,
                    operation,
                    unit,
                    command.is_flag("--force"),
                    verbosity(command),
                )
            };
            match change {
                Ok(change) => match change {
                    ManageChange::None => {}
                    // 上游 Manage.c:682/1051/1175/1682 的完成提示都在 verbose >= 0 门槛内。
                    ManageChange::Counted => {
                        count += 1;
                        if verbosity(command) >= 0 {
                            messages.push(manage_message(
                                operation.action.as_deref(),
                                &unit.selector,
                                replacement,
                                &array,
                                slot,
                            ));
                        }
                    }
                    ManageChange::CountedMessage(text) => {
                        count += 1;
                        if verbosity(command) >= 0 {
                            messages.push(text);
                        }
                    }
                    // Manage.c:1594-1596 的 succeed 是 pr_err 且 break 前不 count++，既不受
                    // --quiet 影响，也让 --test 退 2（VM g95 T1）。
                    ManageChange::Message(text) => messages.push(text),
                },
                Err(error) => {
                    failure = Some(error);
                    aborted = true;
                    break;
                }
            }
            members = kernel_members(&file, &name);
        }
        if aborted {
            break;
        }
    }
    if let Some(error) = failure {
        let notes = messages
            .iter()
            .map(|message| format!("mdadm: {message}\n"))
            .collect::<String>();
        return Err(prefix_native_notes(error, &notes));
    }
    // Manage.c:683/1052/1176/1276/1683 的 pr_err 行首都是编译期常量 Name="mdadm"
    // （mdadm.c:41），不是 argv[0]，候选也不能拿项目名当页首。
    let mut stderr = messages
        .iter()
        .map(|message| format!("mdadm: {message}\n"))
        .collect::<String>();
    // Manage.c:1721-1722：动作一个都没落地时 --test 退 2（不带 --test 仍是 0）。这个 2 会
    // 顺着 mdadm.c:1407-1410 的 `!rv` 门把后面的 Manage_run/Manage_stop 一起挡掉，所以
    // 这里也不能补做 run/stop。但 stderr 不能丢：上游每条 pr_err 都是当场写出去的，
    // goto/return 都收不回来（VM g95 T2：`--manage --test --re-add <故障盘>` 走 sysfs
    // 分支不 count++，既打 “re-add … succeed” 又退 2）。
    if test && count == 0 {
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr,
            exit_code: 2,
        });
    }
    // 成员动作全部成功才轮到 c.runstop 的两个分支（mdadm.c:1407-1410），且提示
    // 排在 “added …” 一类成员消息之后。
    if actions.run {
        let output = manage_run(command, &name, &array)?;
        stderr.push_str(&output.stderr);
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr,
            exit_code: output.exit_code,
        });
    }
    if actions.stop {
        // 同上：Manage_stop 需要独占打开，先交还 fd 与阵列锁。
        drop(file);
        drop(_lock);
        stderr.push_str(&stop_array_at(command, &array)?.unwrap_or_default());
    }
    Ok(CommandOutput {
        stdout: String::new(),
        stderr,
        exit_code: 0,
    })
}

/// mdadm.c:1396-1411 分派要看的那四个阵列级动作。上游 MANAGE 与 MISC 读的是两套互不
/// 相通的变量：主 switch 的 MANAGE 分支用 `c.readonly`/`c.runstop`（解析期由
/// mdadm.c:935-950/717-721 写入，落在 `flags`），misc_list 用 `dv->disposition`（落在
/// `misc_action`）。又因为 `c.readonly` 全代码库只被写成 1，mdadm.c:1405 的
/// `c.readonly < 0` 是死分支 —— MANAGE 的 `--readwrite` 只在 mdadm.c:417-420 把
/// writemostly 清成 FlagClear，完全不碰阵列；`Manage_ro(-1)` 只属于 MISC 的 `-w`
/// （VM g69 实测 `--manage /dev/md9 --readwrite` 空输出退 0）。
struct ManageActions {
    readonly: bool,
    writable: bool,
    run: bool,
    stop: bool,
}

fn manage_actions(command: &MdCommand) -> ManageActions {
    if command.mode == Some(Mode::Manage) {
        return ManageActions {
            readonly: command.is_flag("--readonly"),
            writable: false,
            run: command.is_flag("--run"),
            // MANAGE 的 --stop 是 mdadm.c:945 的 c.runstop = -1，模式不变；MISC 的 -S
            // 由 native 的 Mode::Stop 分派走 stop()，不会到这里。
            stop: command.is_flag("--stop"),
        };
    }
    let (readonly, writable, run) = match command.misc_action.as_deref() {
        Some("--readonly") => (true, false, false),
        Some("--readwrite") => (false, true, false),
        Some("--run") => (false, false, true),
        _ => (false, false, false),
    };
    ManageActions {
        readonly,
        writable,
        run,
        stop: false,
    }
}

/// mdadm.c:1945/1408 的 --run：Manage_run()（Manage.c:156）先 fd2devnm()，
/// 再交给 IncrementalScan(c, devnm)（Incremental.c:1308）。后者只翻 map 文件（打不开
/// 时 map_read 用 /proc/mdstat 重建），所以：devnm 不在表里就静默返 0；在表里且
/// md_array_active() 也静默返 0；只有“在表里但没跑”才写 array_state=read-auto 并
/// 打 started/failed 两句（Incremental.c:1403-1416）。
fn manage_run(command: &MdCommand, name: &str, array: &Path) -> Result<CommandOutput> {
    if !mdstat_entries(&mdstat_text()).contains_key(name) || md_array_is_active(name) {
        return Ok(CommandOutput::success(String::new()));
    }
    let (started, message) =
        start_array_read_auto(name, &array.display().to_string(), verbosity(command));
    Ok(CommandOutput {
        stdout: String::new(),
        stderr: message,
        exit_code: if started { 0 } else { 1 },
    })
}

/// mdadm.c:1879-1967 的 misc_list()：misc 模式下的 -R/-o/-w 会依次处理列出的每一个
/// 设备，单台失败只累计退出码、不影响后面的设备，所以逐台复用 manage() 的阵列级
/// 分支再合并输出（`mdadm -R /dev/md9 /dev/md8` 上游就是两句 error opening 连打）。
fn manage_misc(command: &MdCommand) -> Result<CommandOutput> {
    // 上游 mdadm.c:1529-1557 + 1882-1935：misc 家族按 devmode 分派，设备名拿的是解析到
    // 它当时的 devmode，所以真正执行的是写在第一个设备名之前的最后一个动作。
    // mdadm.c:353：设备名各自带着入列那一刻的 disposition，只要命令里有 --dump/
    // --restore，多设备时上游是逐台分派的（VM g36 实测）。
    if dump_directory(command).is_some() && command.devices.len() > 1 {
        return misc_per_device(command);
    }
    match command.misc_action.as_deref() {
        Some("--detail-platform") => return detail_platform(command),
        Some("--kill-subarray") => return kill_subarray(command),
        Some("--update-subarray") => return update_subarray(command),
        Some("--udev-rules") => return udev_rules(command),
        // mdadm.c:1926-1931：Dump/Restore 是逐台执行的 misc 动作，而且 ret=16 会中断循环。
        Some("--dump") | Some("--restore") => return dump_restore(command),
        _ => {}
    }
    if command.devices.len() <= 1 {
        return manage(command);
    }
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut exit_code = 0;
    for device in &command.devices {
        let mut single = command.clone();
        single.devices = vec![device.clone()];
        single.device_operations.clear();
        single.device_flags.clear();
        let output = match manage(&single) {
            Ok(output) => output,
            Err(error) => {
                // RaidError::Command.stderr 允许不带结尾换行（由入口补 eprintln），
                // 多台合并时必须自己补齐，否则两条消息会粘成一行。
                let mut stderr = match &error {
                    RaidError::Command { stderr, .. } => stderr.clone(),
                    other => format!("raidman-mdadm: {other}"),
                };
                if !stderr.ends_with('\n') {
                    stderr.push('\n');
                }
                CommandOutput {
                    stdout: String::new(),
                    stderr,
                    exit_code: error.exit_code(),
                }
            }
        };
        stdout.push_str(&output.stdout);
        stderr.push_str(&output.stderr);
        exit_code = exit_code.max(output.exit_code);
    }
    Ok(CommandOutput {
        stdout,
        stderr,
        exit_code,
    })
}

/// platform-intel.c:60-315 find_intel_devices()：只取 /sys/bus/pci/drivers 下
/// isci/ahci/nvme 三个驱动目录里 vendor==0x8086 的条目（ahci 在 VMD 域下记为
/// “SATA VMD”，nvme 在 VMD 域下的跳过、VMD 域本身另列），拼接顺序是 ahci、isci、nvme。
fn intel_controllers() -> Vec<(String, &'static str)> {
    let vmd = pci_driver_devices("vmd");
    let mut list = Vec::new();
    for (driver, kind) in [("ahci", "SATA"), ("isci", "SAS"), ("nvme", "NVMe")] {
        for path in pci_driver_devices(driver) {
            let under_vmd = vmd.iter().any(|domain| path.starts_with(domain));
            if under_vmd && kind == "NVMe" {
                continue;
            }
            // 上游只把 VMD 列追加到 nvme 结果里（find_driver_devices 末尾的合并）。
            if driver == "nvme" && under_vmd {
                continue;
            }
            list.push((
                path.clone(),
                if under_vmd && kind == "SATA" {
                    "SATA VMD"
                } else {
                    kind
                },
            ));
        }
    }
    for path in &vmd {
        list.push((path.clone(), "VMD"));
    }
    list
}

/// 一个驱动目录下的 PCI 设备 realpath 列表。上游用 subsystem 软链接的终点确认
/// 设备挂在 pci 总线上，再读 vendor/device/class；读取失败（不是设备目录）直接跳过。
fn pci_driver_devices(driver: &str) -> Vec<String> {
    let dir = format!("/sys/bus/pci/drivers/{driver}");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // bind/unbind/new_id/remove_id/uevent/module 这些都不是 PCI 设备（bdf 带冒号）。
        if !name.contains(':') {
            continue;
        }
        let device = format!("{dir}/{name}");
        let Ok(subsystem) = fs::read_link(format!("{device}/subsystem")) else {
            continue;
        };
        if !subsystem
            .file_name()
            .is_some_and(|bus| bus.to_string_lossy().starts_with("pci"))
        {
            continue;
        }
        let Ok(vendor) = fs::read_to_string(format!("{device}/vendor")) else {
            continue;
        };
        if vendor.trim() != "0x8086" {
            continue;
        }
        // SYS_DEV_VMD 存的是 <domain>/device 的路径，其它类型直接用设备目录。
        let lookup = if driver == "vmd" {
            format!("{device}/domain/device")
        } else {
            device.clone()
        };
        if let Ok(real) = fs::canonicalize(&lookup) {
            paths.push(real.to_string_lossy().to_string());
        }
    }
    paths
}

/// platform-intel.c:419：在 PCI option ROM 里按 4 字节步进取 “$VER” 签名。读不到
/// ROM（多数机型需要先把 ROM 映射出来）就是没有 IMSM 能力。
fn imsm_orom_present(controller_path: &str) -> bool {
    let Some(bdf) = controller_path.rsplit('/').next() else {
        return false;
    };
    let Ok(rom) = fs::read(format!("/sys/bus/pci/devices/{bdf}/optionrom")) else {
        return false;
    };
    rom.windows(4).step_by(4).any(|window| window == b"$VER")
}

/// Detail.c:823-867（Detail_Platform，ss=NULL、scan=1）+ super-intel.c:2753-2870
/// （detail_platform_imsm）：只有 IMSM 有平台能力可查，没查到 Intel 控制器时是空输出
/// 退 2；查到控制器但 option ROM 里没有 IMSM 能力结构时逐台报“capabilities not found”
/// 退 1。--detail-platform 跟设备名时该设备被当成 controller_path。
fn detail_platform(command: &MdCommand) -> Result<CommandOutput> {
    let verbose = verbosity(command);
    let controller = command.devices.first().cloned();
    let mut stderr = String::new();
    let controllers = intel_controllers();
    // 无控制器时 check_no_platform()/find_intel_devices() 的两条出口。
    let imsm_status: i32 = if controllers.is_empty() {
        if verbose > 0 {
            stderr.push_str("mdadm: no active Intel(R) RAID controller found.\n");
        }
        2
    } else if let Some(controller) = &controller {
        // compare_paths() 跟阵列名永远对不上，逐台跳过后落进这一句。
        if verbose > 0 {
            for (path, kind) in &controllers {
                stderr.push_str(&found_controller_line(path, kind));
            }
        }
        stderr.push_str(&format!(
            "mdadm: no active Intel(R) RAID controller found under {controller}\n"
        ));
        1
    } else {
        let status = 1;
        for (path, kind) in &controllers {
            if imsm_orom_present(path) {
                // 真正的能力展示（print_imsm_capability + 端口枚举）还未实现。
                return Err(RaidError::Unsupported(
                    "原生后端暂不支持 --detail-platform 的 IMSM 能力展示".into(),
                ));
            }
            stderr.push_str(&format!(
                "mdadm: imsm capabilities not found for controller: {path} (type {kind})\n"
            ));
        }
        status
    };
    // Detail_Platform 的 scan 循环：superlist 顺序 0.90/1.x/ddf/imsm/mbr/gpt，除 imsm
    // 外都只打“platform independent”。
    let mut code = 0;
    if verbose > 0 {
        stderr.insert_str(
            0,
            "mdadm: checking metadata 0.90\nmdadm: 0.90 metadata is platform independent\n\
             mdadm: checking metadata 1.x\nmdadm: 1.x metadata is platform independent\n\
             mdadm: checking metadata ddf\nmdadm: ddf metadata is platform independent\n\
             mdadm: checking metadata imsm\n",
        );
    }
    code |= imsm_status;
    if verbose > 0 {
        stderr.push_str(
            "mdadm: checking metadata mbr\nmdadm: mbr metadata is platform independent\n\
             mdadm: checking metadata gpt\nmdadm: gpt metadata is platform independent\n",
        );
    }
    Ok(CommandOutput {
        stdout: String::new(),
        stderr,
        exit_code: code,
    })
}

/// super-intel.c:2612-2635 print_found_intel_controllers()。
fn found_controller_line(path: &str, kind: &str) -> String {
    let (prefix, tail) = match kind {
        "VMD" => ("", "VMD domain"),
        "SATA VMD" => ("", "SATA VMD domain"),
        other => (other, "RAID controller"),
    };
    let prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix} ")
    };
    let bdf = path.rsplit('/').next().unwrap_or(path);
    format!("mdadm: found Intel(R) {prefix}{tail} at {bdf}.\n")
}

/// util.c:1728-1800 open_subarray() 的失败链：候选只支持 native 元数据（没有
/// IMSM/DDF 容器），所以能复现的就是这几句退出 2 的前置判定。quiet 对应
/// 上游的 verbose<0（-q）。
fn open_subarray_error(dev: &Path, quiet: bool) -> Option<RaidError> {
    let file = match OpenOptions::new().read(true).write(true).open(dev) {
        Ok(file) => file,
        Err(_) => {
            return Some(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: Couldn't open {}, aborting\n", dev.display()),
            })
        }
    };
    let Some(name) = block_dev_name(&file).filter(|name| name.starts_with("md")) else {
        if quiet {
            return Some(RaidError::Command {
                code: 2,
                stderr: String::new(),
            });
        }
        return Some(RaidError::Command {
            code: 2,
            stderr: format!(
                "mdadm: Failed to determine device number for {}\n",
                dev.display()
            ),
        });
    };
    let state = read_sysfs(&name, "array_state");
    if state.is_none() {
        if quiet {
            return Some(RaidError::Command {
                code: 2,
                stderr: String::new(),
            });
        }
        return Some(RaidError::Command {
            code: 2,
            stderr: format!("mdadm: Failed to read sysfs for {}\n", dev.display()),
        });
    }
    // 任何 md 阵列都有 level（非 UnSet），容器则是 level 未设置 + 外部元数据。
    let _ = state;
    if quiet {
        Some(RaidError::Command {
            code: 2,
            stderr: String::new(),
        })
    } else {
        Some(RaidError::Command {
            code: 2,
            stderr: format!("mdadm: {} is not a container\n", dev.display()),
        })
    }
}

/// mdadm.c:1913-1915 + Kill.c:91-107：--kill-subarray 先过 open_subarray()。
fn kill_subarray(command: &MdCommand) -> Result<CommandOutput> {
    let array = raw_array_path(command)?;
    if let Some(error) = open_subarray_error(&array, verbosity(command) < 0) {
        return Err(error);
    }
    Ok(CommandOutput::success(String::new()))
}

/// mdadm.c:1908-1918：--update-subarray 缺 -U 是 rv|=1（退 1）并且 continue，
/// 有 -U 才进 Manage.c:1746 的 Update_subarray()，同样先过 open_subarray()。
fn update_subarray(command: &MdCommand) -> Result<CommandOutput> {
    if command.option("--update").is_none() {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: -U/--update must be specified with --update-subarray\n".into(),
        });
    }
    let array = raw_array_path(command)?;
    if let Some(error) = open_subarray_error(&array, verbosity(command) < 0) {
        return Err(error);
    }
    Ok(CommandOutput::success(String::new()))
}

/// mdadm.c:1552-1553 + misc_list()：给了设备名时 UdevRules 不在 mdadm.c:1945-1962 的
/// 动作表里，只是 open_mddev() 失败则 rv|=1；没设备时才走 policy.c:894 的 Write_rules()。
fn udev_rules(command: &MdCommand) -> Result<CommandOutput> {
    if !command.devices.is_empty() {
        // mdadm.c:1529-1556：有设备名时走 misc_list()，而 UdevRules 不在它的 switch
        // 名单（mdadm.c:1881-1930）里，所以每台都落到 mdadm.c:1932-1935 的
        // open_mddev(dev, 1)；Write_rules() 只在 devlist==NULL 时被调用。
        let mut stderr = String::new();
        for device in &command.devices {
            match md_open_error(&PathBuf::from(device)) {
                None => {}
                Some(RaidError::Command {
                    stderr: message, ..
                }) => {
                    stderr.push_str(&message);
                    stderr.push('\n');
                }
                Some(other) => return Err(other),
            }
        }
        if stderr.is_empty() {
            return Ok(CommandOutput::success(String::new()));
        }
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr,
            exit_code: 1,
        });
    }
    // Write_rules()（policy.c:894-928）自己不读配置：规则全部来自“此刻之前有没有人调过
    // conf_get_*”。mdadm.c 在 MISC/UdevRules 分支之前唯一的触发点是 1329-1330 的
    // `if (c.homehost == NULL && c.require_homehost) conf_get_homehost()`，native_dispatch
    // 里的同一道门已经决定了要不要 conf_load()，所以这里只能取缓存、不能自己再解析一遍：
    // g85 的 D/E 两个用例（--homehost=g85host / --homehost=<ignore>）上游就只输出模板头。
    let policies = conf_cached()
        .map(|notes| notes.policies)
        .unwrap_or_default();
    const TEMPLATE: &str = "# do not edit this file, it is automatically generated by mdadm\n\n";
    let body = udev_rule_entries(&policies);
    let Some(name) = command.option("--udev-rules") else {
        return Ok(CommandOutput {
            stdout: format!("{TEMPLATE}{body}"),
            stderr: String::new(),
            exit_code: 0,
        });
    };
    // 有文件名：policy.c:899-908 的 strncpy(buf, name, PATH_MAX-6) + “.temp” + creat(0644)，
    // 写完 fsync 再 rename；creat 失败直接 return 1，一句文案都没有（g85 的 J）。
    let mut limit = name.len().min(4090);
    while !name.is_char_boundary(limit) {
        limit -= 1;
    }
    let temp = format!("{}.temp", &name[..limit]);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(&temp);
    let Ok(mut file) = file else {
        return Err(RaidError::Command {
            code: 1,
            stderr: String::new(),
        });
    };
    // 只有模板头写失败才走 policy.c:920-927 的 abort：删掉 .temp、退 1，同样没有文案。
    if file.write_all(TEMPLATE.as_bytes()).is_err() {
        drop(file);
        let _ = fs::remove_file(&temp);
        return Err(RaidError::Command {
            code: 1,
            stderr: String::new(),
        });
    }
    // 规则行写失败时 write_rule() 返回 0，generate_entries() 就此收尾但仍算成功
    // （policy.c:880-886），所以这里也只是尽力写、不改退出码。
    let _ = file.write_all(body.as_bytes());
    let _ = file.sync_all();
    drop(file);
    let _ = fs::rename(&temp, name);
    Ok(CommandOutput::success(String::new()))
}

/// mdadm.c:1014-1021 的 `dump_directory`：--dump 与 --restore 共用同一个变量，第二次
/// 赋值在解析期就 exit(2)（“dump/restore directory specified twice”）。
fn dump_directory(command: &MdCommand) -> Option<&str> {
    command.dump_directory.as_deref()
}

/// super1.c:712-843 copy_metadata1() 与 super0.c:306-349 copy_metadata0() 的判定结果，
/// 三种失败分别对应 Dump.c 里的三句文案。
enum MetadataRegions {
    /// (区段清单, 抄写能否成功)。0.90 的校验（super0.c:340）与读盘失败都发生在
    /// copy_metadata 里，即 Dump.c 的第 9 步——那时转储文件已经建好，失败得先 unlink
    /// 再报 “Failed to copy metadata from %s to %s”，所以不能提前报错。
    Regions(Vec<(u64, usize)>, bool),
    /// Dump.c:61/287：一个元数据家族都没认出来
    NotFound,
    /// Dump.c:68/292：认出了家族但超级块读不出来，带 st->ss->name。上游 load_super
    /// 比 csum 的分支已按 super1.c:2315-2337 剔除，而候选的 scan 与 load_super 用的是
    /// 同一套判定（magic + major_version），暂时构造不出这一分支。
    #[allow(dead_code)]
    NotLoaded(&'static str),
}

/// Dump.c:59-79 的 guess_super_type() + load_super()：候选按 1.x → 0.90 的顺序猜，
/// 与 --examine 用的是同一套偏移判定。两处的 load_super 都不比超级块校验和
/// （super1.c:2315-2337、super0.c:1055-1069），csum 要到 copy_metadata1/0 才被发现
/// （super1.c:756-760、super0.c:340），也就是两个 `copy_regions` 返回 None 的那条
/// 分支——它仍然给出区段清单，只是标记为抄不成（g90 D1：Failed to copy metadata）。
fn metadata_regions(file: &File, sectors: u64) -> MetadataRegions {
    if let Ok(Some(superblock)) = Superblock::scan(file, sectors, true) {
        let base = superblock.super_offset * 512;
        return match superblock.copy_regions(file) {
            Some(regions) => MetadataRegions::Regions(regions, true),
            None => MetadataRegions::Regions(vec![(base, SUPERBLOCK_SIZE)], false),
        };
    }
    if let Ok(Some(super0)) = Super0::scan(file, sectors, true) {
        return match super0.copy_regions(sectors) {
            Some(regions) => MetadataRegions::Regions(regions, true),
            None => MetadataRegions::Regions(super0.tail_regions(sectors), false),
        };
    }
    MetadataRegions::NotFound
}

/// util.c:1370 get_dev_size()：普通文件直接取 st_size，其余走 BLKGETSIZE64。
/// 拿不到时 util.c:1388 自己 pr_err，调用方（Dump.c:54/191）只 return 1。
fn dump_dev_size(file: &File, name: &str) -> Result<u64> {
    if let Ok(metadata) = file.metadata() {
        if metadata.is_file() {
            return Ok(metadata.len());
        }
    }
    block_size_sectors(file)
        .map(|sectors| sectors * 512)
        .map_err(|error| {
            let text = match &error {
                RaidError::Io(io) => os_error_text(io),
                other => other.to_string(),
            };
            RaidError::Command {
                code: 1,
                stderr: format!("mdadm: Cannot get size of {name}: {text}\n"),
            }
        })
}

/// Dump.c:48/185 的 dev_open()（util.c:1076）：转储/还原的两端都可能是块设备或普通
/// 文件，候选先按 O_DIRECT 试、不支持时退回缓冲方式，报错按最后一次的 errno。
fn open_dump_device(path: &Path, write: bool) -> std::io::Result<File> {
    let base = if write { libc::O_RDWR } else { libc::O_RDONLY } | libc::O_CLOEXEC;
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    // 上游 dev_open()（util.c:1088）恒带 O_DIRECT，读的又是元数据区，绕开页缓存才不会
    // 被内核 bio 写过的旧页骗到；不支持 O_DIRECT 的文件系统再退回缓冲方式。
    options.custom_flags(base | libc::O_DIRECT);
    if let Ok(file) = options.open(path) {
        return Ok(file);
    }
    options.custom_flags(base);
    options.open(path)
}

/// Dump.c:104/302 的 copy_metadata() 调用：逐段读、逐段写，短读短写都算失败。
fn transfer_regions(regions: &[(u64, usize)], from: &File, to: &File) -> std::io::Result<()> {
    for (offset, length) in regions {
        let bytes = aligned_read(from, *offset, *length)?;
        if bytes.len() != *length {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        if aligned_write(to, *offset, &bytes)? != *length {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
    }
    Ok(())
}

/// Dump.c:23-156 与 Restore_metadata() 的合并入口：misc_list()（mdadm.c:1879-1931）
/// 逐台按 `dv->disposition` 分派、`rv |=` 累计，并且 `(rv & 16) ? NULL : dv->next`
/// 会在退 16 时直接中断剩下的设备。
fn dump_restore(command: &MdCommand) -> Result<CommandOutput> {
    let Some(dir) = dump_directory(command) else {
        return Ok(CommandOutput::success(String::new()));
    };
    let restore = command.misc_action.as_deref() == Some("--restore");
    // mdadm.c:1931 的 only：(dv == devlist && dv->next == NULL)，即只有一台设备。
    let only = command.devices.len() == 1;
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut exit_code = 0;
    for device in &command.devices {
        let result = if restore {
            restore_one(device, dir, only, verbosity(command)).map(|line| (line, String::new()))
        } else {
            dump_one(device, dir, verbosity(command))
        };
        match result {
            Ok((line, notes)) => {
                stdout.push_str(&line);
                stderr.push_str(&notes);
            }
            Err(error) => {
                let code = error.exit_code();
                stderr.push_str(&misc_error_text(&error));
                exit_code |= code;
                if exit_code & 16 != 0 {
                    break;
                }
            }
        }
    }
    Ok(CommandOutput {
        stdout,
        stderr,
        exit_code,
    })
}

/// RaidError 折成一行 stderr：Command 变体允许不带结尾换行，多台合并时必须补齐。
fn misc_error_text(error: &RaidError) -> String {
    let mut text = match error {
        RaidError::Command { stderr, .. } => stderr.clone(),
        other => format!("raidman-mdadm: {other}"),
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// 一台设备的输出包装成 CommandOutput，方便和成功输出走同一整套累计逻辑。
fn misc_error_output(error: &RaidError) -> CommandOutput {
    CommandOutput {
        stdout: String::new(),
        stderr: misc_error_text(error),
        exit_code: error.exit_code(),
    }
}

/// mdadm.c:1879-1935 的逐台分派：`dv->disposition` 不同就一台一个动作，`rv |=` 累计，
/// 并且 `(rv & 16) ? NULL : dv->next` 会在退 16 时中断剩下的设备。`only`
/// （mdadm.c:1931）看的仍是原始设备数，不能因为逐台拆开而变。
fn misc_per_device(command: &MdCommand) -> Result<CommandOutput> {
    let dir = dump_directory(command).unwrap_or_default();
    let verbose = verbosity(command);
    let only = command.devices.len() == 1;
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut exit_code = 0;
    for (index, device) in command.devices.iter().enumerate() {
        let action = command
            .device_misc_actions
            .get(index)
            .cloned()
            .flatten()
            .or_else(|| command.misc_action.clone());
        let output = match action.as_deref() {
            Some("--dump") => match dump_one(device, dir, verbose) {
                Ok((line, notes)) => CommandOutput {
                    stdout: line,
                    stderr: notes,
                    exit_code: 0,
                },
                Err(error) => misc_error_output(&error),
            },
            Some("--restore") => match restore_one(device, dir, only, verbose) {
                Ok(line) => CommandOutput {
                    stdout: line,
                    stderr: String::new(),
                    exit_code: 0,
                },
                Err(error) => misc_error_output(&error),
            },
            _ => {
                let mut single = command.clone();
                single.devices = vec![device.clone()];
                single.device_misc_actions.clear();
                single.device_operations.clear();
                single.device_flags.clear();
                single.misc_action = action.clone();
                // 上游一台一个 disposition：候选拆开后要把 Mode 复位到那一个动作上。
                // `--run/--readonly/--readwrite` 这类不改模式的动作 misc_action_mode
                // 返回 None，继续留在 MISC，由 manage_misc → manage 处理。
                if let Some(mode) = action.as_deref().and_then(crate::cli::misc_action_mode) {
                    single.mode = Some(mode);
                }
                match run_mode(&single) {
                    Ok(output) => output,
                    Err(error) => misc_error_output(&error),
                }
            }
        };
        stdout.push_str(&output.stdout);
        stderr.push_str(&output.stderr);
        exit_code |= output.exit_code;
        if exit_code & 16 != 0 {
            break;
        }
    }
    Ok(CommandOutput {
        stdout,
        stderr,
        exit_code,
    })
}

/// Dump.c:23-156 Dump_metadata()：目标文件名取设备名的 basename，O_CREAT|O_EXCL 建、
/// ftruncate 到设备大小，再把 copy_metadata 认定的区段原样抄过去。成功句走 stdout。
fn dump_one(device: &str, dir: &str, verbose: i32) -> Result<(String, String)> {
    let directory = PathBuf::from(dir);
    if !directory.is_dir() {
        return Err(RaidError::Command {
            code: 16,
            stderr: format!("mdadm: --dump requires an existing directory, not: {dir}\n"),
        });
    }
    let path = PathBuf::from(device);
    let source = open_dump_device(&path, false).map_err(|error| RaidError::Command {
        code: 1,
        stderr: format!(
            "mdadm: Cannot open {device} to dump metadata: {}\n",
            os_error_text(&error)
        ),
    })?;
    let size = dump_dev_size(&source, device)?;
    let name = match metadata_regions(&source, size / 512) {
        MetadataRegions::Regions(regions, copyable) => {
            let base = Path::new(device)
                .file_name()
                .map(|base| base.to_string_lossy().to_string())
                .unwrap_or_else(|| device.to_string());
            let fname = directory.join(base);
            let target = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o666)
                .open(&fname)
                .map_err(|error| RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: Cannot create dump file {}: {}\n",
                        fname.display(),
                        os_error_text(&error)
                    ),
                })?;
            if let Err(error) = target.set_len(size) {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: failed to set size of dump file: {}\n",
                        os_error_text(&error)
                    ),
                });
            }
            let copied = if copyable {
                transfer_regions(&regions, &source, &target)
            } else {
                Err(std::io::Error::from_raw_os_error(libc::EINVAL))
            };
            if copied.is_err() {
                let _ = fs::remove_file(&fname);
                // Dump.c:104-108：那句不带 errno，unlink 后 return 1。
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: Failed to copy metadata from {device} to {}\n",
                        fname.display()
                    ),
                });
            }
            let mut stdout = String::new();
            if verbose >= 0 {
                stdout.push_str(&format!("{device} saved as {}.\n", fname.display()));
            }
            // Dump.c:118-152：源是块设备时，再给 /dev/disk/by-id 里指向同一设备号的
            // 每个名字补一条硬链接；建不成只 pr_err，不影响本次转储的退出码。
            let mut notes = String::new();
            if let Ok(meta) = source.metadata() {
                if meta.file_type().is_block_device() {
                    let rdev = meta.rdev();
                    for entry in fs::read_dir("/dev/disk/by-id")
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        let label = entry.file_name().to_string_lossy().to_string();
                        if label.is_empty() || label.starts_with('.') {
                            continue;
                        }
                        let link = format!("/dev/disk/by-id/{label}");
                        if !fs::metadata(&link).is_ok_and(|meta| {
                            meta.file_type().is_block_device() && meta.rdev() == rdev
                        }) {
                            continue;
                        }
                        let name = directory.join(&label);
                        if fs::hard_link(&fname, &name).is_ok() {
                            if verbose >= 0 {
                                stdout.push_str(&format!(
                                    "{device} also saved as {}.\n",
                                    name.display()
                                ));
                            }
                        } else {
                            notes.push_str(&format!(
                                "mdadm: Could not save {device} as {}!!\n",
                                name.display()
                            ));
                        }
                    }
                }
            }
            return Ok((stdout, notes));
        }
        MetadataRegions::NotFound => format!("mdadm: Cannot find RAID metadata on {device}\n"),
        MetadataRegions::NotLoaded(name) => {
            format!("mdadm: No {name} metadata found on {device}\n")
        }
    };
    Err(RaidError::Command {
        code: 1,
        stderr: name,
    })
}

/// Dump.c:158-319 Restore_metadata()：`dir` 是目录时在 /dev/disk/by-id 同名项里挑一个
/// 与本设备同设备号的文件，挑不出来才退回 basename；`dir` 是普通文件时只允许在 only
/// （只有一台设备）时用。成功句走 stdout。
fn restore_one(device: &str, dir: &str, only: bool, verbose: i32) -> Result<String> {
    let path = PathBuf::from(dir);
    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(_) => {
            return Err(RaidError::Command {
                code: 16,
                stderr: format!("mdadm: {dir} does not exist: cannot restore from there.\n"),
            })
        }
    };
    if !meta.is_dir() && !only {
        return Err(RaidError::Command {
            code: 16,
            stderr: "mdadm: --restore requires a directory when multiple devices given\n".into(),
        });
    }
    let target = PathBuf::from(device);
    let file = open_dump_device(&target, true).map_err(|error| RaidError::Command {
        code: 1,
        stderr: format!(
            "mdadm: Cannot open {device} to restore metadata: {}\n",
            os_error_text(&error)
        ),
    })?;
    let size = dump_dev_size(&file, device)?;
    let fname = if meta.is_dir() {
        match choose_restore_file(&path, &file, device) {
            Ok(Some(fname)) => fname,
            Ok(None) => {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!("mdadm: Cannot find suitable file in {dir} for {device}\n"),
                })
            }
            Err(error) => return Err(error),
        }
    } else {
        path
    };
    // Dump.c:269-284 的 open()/stat() 只在返回 0 时才走 “Could not open/stat” 那两句
    // （fd==0 / stat==0 几乎不可能），真正的失败体现在背后面的读盘上，候选直接归到
    // copy_metadata 失败那一类。
    let source = match File::open(&fname) {
        Ok(file) => file,
        Err(_) => return Err(restore_copy_error(&fname, device)),
    };
    let stat = match fs::metadata(&fname) {
        Ok(stat) => stat,
        Err(_) => return Err(restore_copy_error(&fname, device)),
    };
    if stat.len() != size {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: {} is not the same size as {device} - cannot restore.\n",
                fname.display()
            ),
        });
    }
    let (regions, copyable) = match metadata_regions(&source, size / 512) {
        MetadataRegions::Regions(regions, copyable) => (regions, copyable),
        MetadataRegions::NotFound => {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: Cannot find metadata on {}\n", fname.display()),
            })
        }
        MetadataRegions::NotLoaded(name) => {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: No {name} metadata found on {}\n", fname.display()),
            })
        }
    };
    let copied = if copyable {
        transfer_regions(&regions, &source, &file)
    } else {
        Err(std::io::Error::from_raw_os_error(libc::EINVAL))
    };
    if copied.is_err() {
        return Err(restore_copy_error(&fname, device));
    }
    if verbose < 0 {
        return Ok(String::new());
    }
    Ok(format!("{device} restored from {}.\n", fname.display()))
}

/// Dump.c:302-306 的 copy_metadata 失败句（还原方向不带 errno）。
fn restore_copy_error(fname: &Path, device: &str) -> RaidError {
    RaidError::Command {
        code: 1,
        stderr: format!(
            "mdadm: Failed to copy metadata from {} to {device}\n",
            fname.display()
        ),
    }
}

/// Dump.c:196-258：目录里能与本设备在 /dev/disk/by-id 里同名的文件就是候选；两个候选
/// 不是同一个 inode 时上游直接放弃；一个都没中时退回设备名的 basename。
fn choose_restore_file(dir: &Path, file: &File, device: &str) -> Result<Option<PathBuf>> {
    let rdev = file.metadata().map(|meta| meta.rdev()).unwrap_or(0);
    let mut chosen: Option<PathBuf> = None;
    let mut inode = 0u64;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let label = entry.file_name().to_string_lossy().to_string();
        if label.is_empty() || label.starts_with('.') {
            continue;
        }
        let link = format!("/dev/disk/by-id/{label}");
        if !fs::metadata(&link)
            .is_ok_and(|meta| meta.file_type().is_block_device() && meta.rdev() == rdev)
        {
            continue;
        }
        let candidate = dir.join(&label);
        let Ok(stat) = fs::metadata(&candidate) else {
            continue;
        };
        match &chosen {
            None => {
                inode = stat.ino();
                chosen = Some(candidate);
            }
            Some(previous) if previous == &candidate => {}
            Some(previous) => {
                if inode == stat.ino() {
                    continue;
                }
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!(
                        "mdadm: Both {} and {} seem suitable for {device}.  Please choose one.\n",
                        previous.display(),
                        candidate.display()
                    ),
                });
            }
        }
    }
    if chosen.is_some() {
        return Ok(chosen);
    }
    let base = Path::new(device)
        .file_name()
        .map(|base| base.to_string_lossy().to_string())
        .unwrap_or_else(|| device.to_string());
    let candidate = dir.join(base);
    Ok(fs::metadata(&candidate).is_ok().then_some(candidate))
}

/// 上游 Incremental.c 入口里的 pr_err() 都发生在动作执行前，退出码统一是 1（rv=1），
/// 不是选项解析阶段的 2。
fn incremental_error(message: &str) -> RaidError {
    RaidError::Command {
        code: 1,
        stderr: format!("mdadm: {message}\n"),
    }
}

/// 上游 Incremental.c:1406-1420：sysfs 写 array_state=read-auto，成功时只在
/// verbose>=0 时打印 “started array”，失败时无论多啰嗦都打印 “failed to start array”
/// 并让调用方置 rv=1。
fn start_array_read_auto(name: &str, path: &str, verbose: i32) -> (bool, String) {
    match fs::write(&md_sysfs(name).join("array_state"), "read-auto") {
        Ok(()) if verbose >= 0 => (true, format!("mdadm: started array {path}\n")),
        Ok(()) => (true, String::new()),
        Err(error) => (
            false,
            format!(
                "mdadm: failed to start array {path}: {}\n",
                os_error_text(&error)
            ),
        ),
    }
}

/// 上游 mdstat_by_component()：在 /proc/mdstat 里按成员设备名找它所属的阵列。
fn mdstat_array_of_component(text: &str, device: &str) -> Option<String> {
    for line in text.lines() {
        let Some((head, rest)) = line.split_once(" : ") else {
            continue;
        };
        let name = head.trim();
        if !is_md_device_name(name) {
            continue;
        }
        // 成员词的形态是 name[slot]（如 loop2[0]、sda[1](F)），级别词和 (W) 不带
        // 方括号，不会被当成成员。
        let found = rest
            .split_whitespace()
            .filter_map(|token| token.split_once('['))
            .any(|(base, _)| base.strip_prefix("/dev/").unwrap_or(base) == device);
        if found {
            return Some(name.to_string());
        }
    }
    None
}

/// 上游 Incremental.c:112-137 的两步前置：`dev_open()`（util.c:1088 无条件加
/// O_DIRECT）失败时只在 verbose>=0 时给一句 “cannot open %s: %s.”，但退出码仍是 1；
/// 紧接着 `must_be_container()`（util.c:1416）——sysfs 读得到 metadata_version（说明是
/// 内核已登记的 md 节点）而容量为 0（空壳或未启动的阵列没有容量）就当成 container，
/// 1.x/0.90 没有 load_container，落到 “%s is not part of an md array.” 退 1（VM g53
/// 实测 `--incremental /dev/md124` 就是这个出口，候选此前会另建一个 md127）。
/// 成功时交回的就是 Incremental.c:112 那个 dfd，后面 guess_super_type()/load_super()
/// 都接着用它（上游到 Incremental.c:197 才 close）。
fn inc_open_component(command: &MdCommand, path: &Path) -> Result<File> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_DIRECT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) => {
            return Err(RaidError::Command {
                code: 1,
                stderr: if verbosity(command) < 0 {
                    String::new()
                } else {
                    format!(
                        "mdadm: cannot open {}: {}.\n",
                        path.display(),
                        os_error_text(&error)
                    )
                },
            });
        }
    };
    // 普通成员盘：sysfs_read(GET_VERSION) 失败，must_be_container() 直接返 0。
    if !block_dev_name(&file).is_some_and(|label| read_sysfs(&label, "metadata_version").is_some())
    {
        return Ok(file);
    }
    let empty = match block_size_sectors(&file) {
        Ok(sectors) => sectors == 0,
        Err(_) => true,
    };
    if empty {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: {} is not part of an md array.\n", path.display()),
        });
    }
    Ok(file)
}

/// mdadm.h:333 与 347-352：`info.reshape_active` 的 “不用备份” 位，以及一致性策略枚举
/// （UNKNOWN=0 是 memset 的结果）。Incremental 只用它们做两件事：reshape 中的阵列拒绝
/// 拉起（Incremental.c:551），PPL 策略把 array.state 的 clean 位补回来（514）。
const RESHAPE_NO_BACKUP: u32 = 16;
const POLICY_NONE: u32 = 1;
const POLICY_RESYNC: u32 = 2;
const POLICY_BITMAP: u32 = 3;
const POLICY_JOURNAL: u32 = 4;
const POLICY_PPL: u32 = 5;
/// md_p.h 的 MD_DISK_ROLE_MAX（0xff00）：dev_roles[] 里 >= 它的值都是保留角色
/// （spare/faulty/journal），super1.c:1013 的 MAX_DEVS 上界则是 (4096-256)/2。
const MAX_DEV_ROLES: u32 = 1920;
const MD_ROLE_JOURNAL: u32 = 0xfffd;
/// mdinfo.disk.state 里 md_ioctl 没导出的两位：Incremental.c:769 的重建盘与 428 的
/// 集群加盘。
const STATE_REPLACEMENT: u32 = 1 << 17;
const STATE_CLUSTER_ADD: u32 = 1 << 4;
/// super1.c:1102-1105 读的是盘上 `sb->devflags` 的位值，不是 mdinfo 的掩码。
const SUPER1_WRITEMOSTLY: u8 = 1;
const SUPER1_FAILFAST: u8 = 2;

/// Incremental 主链要用的 `struct mdinfo` 快照：getinfo_super1()（super1.c:970-1169）与
/// getinfo_super0()（super0.c:412-478）里 Incremental 真读到的那些字段。候选的
/// `Superblock` 不带 0.90 的 `this_disk.state`、真实 `md_minor`，`array.state` 也被折成
/// 了 resync_offset，所以 0.90 另外挂一份 `Super0` 原结构。
///
/// 与上游的两处刻意差异（都记进 docs/feature-audit.md）：
/// - `load_super1()`/`load_super0()` 读完超级块还会验紧跟的那 4KiB 位图超级块，magic 或
///   uuid 对不上就地清掉 BITMAP 位（super1.c:2362-2399、super0.c:1079-1100）。候选只为
///   集群位多读一次（见 `clustered`），不清 feature_map：Incremental 用到的一致性策略只
///   有 PPL 那一支，位图真伪改不了它。
/// - `info->space_before/after`、`recovery_start`、`ppl_*` 这些 Incremental 不读的字段
///   不复刻。
#[derive(Clone)]
struct IncMeta {
    superblock: Superblock,
    /// 只有 0.90 才非 None。
    legacy: Option<Super0>,
    /// st->minor_version：1.x 的 text_version 用它（super1.c:1107，`-e 1` 的猜测分支里
    /// 由 bestvers 回填）；0.90 用的是盘上的 minor_version（super0.c:446）。
    minor: i32,
    /// super1.c:1000-1003：开了内部位图且位图超级块的 `nodes > 1` 才算集群阵列。
    /// 0.90 的集群位直接从 sb->state 来，用不到这一项。
    clustered: bool,
}

impl IncMeta {
    /// info.text_version，map 行写的就是它（mapfile.c:91）。
    fn text_version(&self) -> String {
        match &self.legacy {
            Some(zero) => format!("0.{}", zero.minor_version),
            None => format!("1.{}", self.minor),
        }
    }

    fn level(&self) -> i32 {
        self.superblock.level
    }

    /// super1.c:1012-1017：dev_number 越过 max_dev 或 MAX_DEVS 时按 FAULTY 处理。
    fn role(&self) -> u32 {
        let number = self.superblock.dev_number;
        if number >= self.superblock.max_dev || number >= MAX_DEV_ROLES {
            return u32::from(ROLE_FAULTY);
        }
        self.superblock
            .roles
            .get(number as usize)
            .copied()
            .map(u32::from)
            .unwrap_or_else(|| u32::from(ROLE_FAULTY))
    }

    /// info.array.raid_disks，含 reshape 的 `delta_disks < 0` 调整：1.x 在
    /// super1.c:1135-1136、0.90 在 super0.c:459-460，两处都在 map 循环与 working 计数
    /// 之前，所以 Incremental 看到的 raid_disks 一直是调整后的值。
    fn raid_disks(&self) -> usize {
        let mut disks = self.superblock.raid_disks;
        if self.reshape_active() != 0 && self.superblock.delta_disks < 0 {
            disks = disks.wrapping_sub(self.superblock.delta_disks as u32);
        }
        disks as usize
    }

    /// info.array.layout（enough() 的 raid10 分支要用）。
    fn layout(&self) -> u32 {
        self.superblock.layout
    }

    /// info.array.md_minor：1.x 恒 -1（super1.c:990），0.90 是盘上的真值。
    fn md_minor(&self) -> i32 {
        match &self.legacy {
            Some(zero) => zero.md_minor as i32,
            None => -1,
        }
    }

    /// info.array.state：1.x 只有 resync_offset == MaxSector 那一位（super1.c:994-995），
    /// 外加集群位；0.90 是 sb->state 原样（super0.c:430，含 CLEAN/CLUSTERED/BITMAP 各位）。
    fn array_state(&self) -> u32 {
        match &self.legacy {
            Some(zero) => zero.state,
            None => {
                let mut state = if self.superblock.resync_offset == MAX_SECTOR {
                    SB_CLEAN as u32
                } else {
                    0
                };
                if self.clustered {
                    state |= SB_CLUSTERED as u32;
                }
                state
            }
        }
    }

    /// info.disk.state。0.90 直接抄 this_disk.state（super0.c:437）；1.x 由角色推
    /// （super1.c:1083-1101：spare 全空、faulty 只置 FAULTY、journal 只置 JOURNAL、
    /// 其余 active+sync），再并上 devflags 的两位与重建位（1102-1118）。
    fn disk_state(&self) -> u32 {
        if let Some(zero) = &self.legacy {
            return zero.this_disk.state;
        }
        let role = self.role();
        let mut state = if role == u32::from(ROLE_SPARE) {
            0
        } else if role == u32::from(ROLE_FAULTY) {
            DISK_FAULTY as u32
        } else if role == MD_ROLE_JOURNAL {
            DISK_JOURNAL as u32
        } else {
            DISK_ACTIVE as u32 | DISK_SYNC as u32
        };
        if self.superblock.devflags & SUPER1_WRITEMOSTLY != 0 {
            state |= DISK_WRITEMOSTLY as u32;
        }
        if self.superblock.devflags & SUPER1_FAILFAST != 0 {
            state |= DISK_FAILFAST as u32;
        }
        if self.superblock.feature_map & FEATURE_REPLACEMENT != 0 {
            state &= !(DISK_SYNC as u32);
            state |= STATE_REPLACEMENT;
        }
        state
    }

    /// info.disk.raid_disk：1.x 的 spare/faulty 留在 -1（super1.c:1083 先赋 -1，
    /// switch 的这两支不写），journal 与普通角色都是 role 本身；0.90 是
    /// this_disk.raid_disk 原样（super0.c:440，未用槽位是 0xffffffff 即 -1）。
    fn disk_raid_disk(&self) -> i32 {
        match &self.legacy {
            Some(zero) => zero.this_disk.raid_disk as i32,
            None => {
                let role = self.role();
                if role == u32::from(ROLE_SPARE) || role == u32::from(ROLE_FAULTY) {
                    -1
                } else {
                    role as i32
                }
            }
        }
    }

    /// info.disk.number（find_reject 用来找“同盘号的老设备”）。
    fn disk_number(&self) -> u32 {
        match &self.legacy {
            Some(zero) => zero.this_disk.number,
            None => self.superblock.dev_number,
        }
    }

    fn events(&self) -> u64 {
        self.superblock.events
    }

    /// 未经截断的 `info.array.ctime`：1.x 是盘上完整 64 位（`Superblock::raw_ctime`），
    /// 0.90 本来就是 u32 的秒（super0.c:431）。compare_super* 与 guess_super_type 比的
    /// 都是它，不是 examine 打印用的那 40 位。
    fn full_ctime(&self) -> u64 {
        match &self.legacy {
            Some(zero) => u64::from(zero.ctime),
            None => self.superblock.raw_ctime(),
        }
    }

    fn uuid(&self) -> [u8; 16] {
        self.superblock.array_uuid
    }

    fn name(&self) -> &str {
        &self.superblock.name
    }

    /// info.reshape_active：1.x 看 MD_FEATURE_RESHAPE_ACTIVE，带 NEW_OFFSET 且 new_offset
    /// 非 0 时再并上 RESHAPE_NO_BACKUP（super1.c:1125-1129）；0.90 要求盘上
    /// minor_version > 90 且 reshape_position != -1（super0.c:452）。
    fn reshape_active(&self) -> u32 {
        if let Some(zero) = &self.legacy {
            let active = zero.minor_version > 90 && zero.reshape_position.wrapping_add(1) != 0;
            return u32::from(active);
        }
        if self.superblock.feature_map & FEATURE_RESHAPE_ACTIVE == 0 {
            return 0;
        }
        let mut flags = 1;
        if self.superblock.feature_map & FEATURE_NEW_OFFSET != 0 && self.superblock.new_offset != 0
        {
            flags |= RESHAPE_NO_BACKUP;
        }
        flags
    }

    /// info.array.working_disks：两边的算法完全不同。1.x 数 dev_roles[] 里角色小于
    /// raid_disks 的槽位（super1.c:1145-1154，spare/faulty/journal 都不算）；0.90 数盘表里
    /// SYNC+ACTIVE+非 FAULTY 且 raid_disk 在范围内的项（super0.c:468-478）。
    fn working_disks(&self) -> usize {
        match &self.legacy {
            Some(zero) => {
                let disks = self.raid_disks();
                zero.disks
                    .iter()
                    .filter(|disk| {
                        disk.state & DISK0_SYNC != 0
                            && disk.raid_disk < disks as u32
                            && disk.state & DISK0_ACTIVE != 0
                            && disk.state & DISK0_FAULTY == 0
                    })
                    .count()
            }
            None => {
                let disks = self.raid_disks() as u32;
                (0..self.superblock.max_dev)
                    .filter_map(|index| self.superblock.roles.get(index as usize).copied())
                    .filter(|role| u32::from(*role) < disks)
                    .count()
            }
        }
    }

    /// getinfo_super*(st, info, map) 的 map 出参。行距是**调用方当时的** raid_disks
    /// （super1.c:979、super0.c:417 的 `map_disks = info->array.raid_disks`，在 memset 之前
    /// 取），不是这份元数据自己的 raid_disks；count_active 用第一台设备的 raid_disks 当
    /// 行距，所以后面那些“盘上写了更大 raid_disks”的设备会被 clamp 掉尾巴。下标含义两边
    /// 不同：1.x 用 role（槽位）当下标（super1.c:1149-1150），0.90 用盘表下标
    /// （super0.c:474-477）。
    fn slot_row(&self, map_disks: usize) -> Vec<u8> {
        let mut row = vec![0u8; map_disks];
        let disks = self.raid_disks();
        match &self.legacy {
            Some(zero) => {
                // 0.90 是逐格写 1 或 0（super0.c:468-477），盘表只有 MD_SB_DISKS 格，
                // 多出来的行宽保持 calloc 的 0。
                for (index, disk) in zero.disks.iter().enumerate().take(map_disks) {
                    let ok = disk.state & DISK0_SYNC != 0
                        && disk.raid_disk < disks as u32
                        && disk.state & DISK0_ACTIVE != 0
                        && disk.state & DISK0_FAULTY == 0;
                    row[index] = u8::from(ok);
                }
            }
            None => {
                // 1.x 先整行清 0（super1.c:1142-1144），再按 `role < map_disks` 写 1。
                for index in 0..self.superblock.max_dev as usize {
                    let Some(role) = self.superblock.roles.get(index).copied() else {
                        continue;
                    };
                    let role = u32::from(role);
                    if role < disks as u32 && (role as usize) < map_disks {
                        row[role as usize] = 1;
                    }
                }
            }
        }
        row
    }

    /// info.consistency_policy（super1.c:1156-1167 的四态链；0.90 是 memset 的 0，
    /// 即 CONSISTENCY_POLICY_UNKNOWN）。
    fn consistency_policy(&self) -> u32 {
        if self.legacy.is_some() {
            return 0;
        }
        let features = self.superblock.feature_map;
        if features & FEATURE_JOURNAL != 0 {
            POLICY_JOURNAL
        } else if features
            & (crate::superblock::FEATURE_PPL | crate::superblock::FEATURE_MULTIPLE_PPLS)
            != 0
        {
            POLICY_PPL
        } else if features & FEATURE_BITMAP_OFFSET != 0 {
            POLICY_BITMAP
        } else if self.level() <= 0 {
            POLICY_NONE
        } else {
            POLICY_RESYNC
        }
    }

    fn journal_device_required(&self) -> bool {
        self.legacy.is_none() && self.superblock.feature_map & FEATURE_JOURNAL != 0
    }

    /// compare_super1()（super1.c:2168-2206）/compare_super0()（super0.c:952-995）的
    /// 返回值：0 相同、1 魔数/版本不对、2 uuid 不同、3 其余字段不同。两边都比的是盘上
    /// 原值，1.x 的 ctime 是完整 64 位（含 usec），所以不能用 `Superblock::ctime` 那个
    /// 只留 40 位的值。候选没解析 0.90 的 gvalid_words，那一格恒等。
    fn compare_super(&self, other: &IncMeta) -> i32 {
        if self.legacy.is_some() != other.legacy.is_some() {
            return 1;
        }
        if self.uuid() != other.uuid() {
            return 2;
        }
        if self.legacy.is_some() {
            let (first, second) = (
                self.legacy.as_ref().unwrap(),
                other.legacy.as_ref().unwrap(),
            );
            if first.minor_version != second.minor_version
                || first.patch_version != second.patch_version
                || first.ctime != second.ctime
                || first.level != second.level
                || first.size != second.size
                || first.raid_disks != second.raid_disks
            {
                return 3;
            }
            return 0;
        }
        let raw_ctime = |meta: &IncMeta| meta.full_ctime();
        if self.superblock.level != other.superblock.level
            || self.superblock.layout != other.superblock.layout
            || self.superblock.size != other.superblock.size
            || self.superblock.chunksize != other.superblock.chunksize
            || self.superblock.raid_disks != other.superblock.raid_disks
            || raw_ctime(self) != raw_ctime(other)
        {
            return 3;
        }
        0
    }

    /// `guess_super_type()` 返回后被钉死的那份 supertype（util.c:1355-1363 的
    /// `*st = tst`）：1.x 是 bestvers（super1.c:2246-2253），0.90 是盘上的
    /// minor_version（super0.c:1072-1077 的 `st->ss == NULL` 分支，等于 9 时后续
    /// load_super0 会先整块反序）。count_active/find_reject/5b 的元数据比对都用它，
    /// 不会再猜一次版本。
    fn pinned_layout(&self) -> ForcedLayout {
        match &self.legacy {
            Some(zero) => ForcedLayout::Super0(zero.minor_version as i32),
            None => ForcedLayout::Super1(self.minor),
        }
    }

    /// set_array_info()（util.c:1885-1909）非 external 分支只送
    /// `(info->array.major_version, info->array.minor_version)`：getinfo_super1 交
    /// `(1, st->minor_version)`（super1.c:983-984），getinfo_super0 交盘上的
    /// `(sb->major_version, sb->minor_version)`（super0.c:420-421）。候选的 `Super0`
    /// 没单独存 major_version（`inc_meta_super0` 已经强制它 == 0），所以那边直接给 0。
    fn array_versions(&self) -> (i32, i32) {
        match &self.legacy {
            Some(zero) => (0, zero.minor_version as i32),
            None => (1, self.minor),
        }
    }

    /// `info.uuid`，也就是 /run/mdadm/map 那四段 `%08x`（mapfile.c:91）。1.x 走
    /// uuid_from_super1（super1.c:961-968，16 个磁盘字节按小端折进 int[4]）；0.90 走
    /// uuid_from_super0（super0.c:397-411），它按 `minor_version < 90` 把后三格归零。
    fn map_uuid(&self) -> [u32; 4] {
        match &self.legacy {
            Some(zero) => {
                let mut words = zero.uuid;
                if zero.minor_version < 90 {
                    words[1..].fill(0);
                }
                words
            }
            None => map_superblock_uuid(&self.superblock.array_uuid),
        }
    }

    /// `st->ss->name`：AUTO 门的文案与 `conf_test_metadata` 的比对键，也决定
    /// `match_home()` 走 1.x 的名字前缀还是 0.90 的 sha1 分支。
    fn ss_name(&self) -> &'static str {
        if self.legacy.is_some() {
            "0.90"
        } else {
            "1.x"
        }
    }
}

/// 1.x 超级块所在扇区（super1.c:2277-2291）：1.0 在“距末尾至少 8K、不到 12K”的 4K 对齐
/// 处，1.1 在盘首，1.2 在 4K。设备不足 24 扇区时上游直接返 1，这里同样给 None。
fn super1_sb_offset(minor: i32, sectors: u64) -> Option<u64> {
    if sectors < 24 {
        return None;
    }
    match minor {
        0 => Some((sectors - 8 * 2) & !(4 * 2 - 1)),
        1 => Some(0),
        2 => Some(4 * 2),
        _ => None,
    }
}

/// 读一次超级块并校验 super1.c:2315-2337 的三道门（magic、major_version、super_offset
/// 必须等于算出来的位置）。`Superblock::scan` 不能用：它按 `[4K, 0, 尾部]` 的固定顺序取
/// 第一个 magic+major 命中的位置，也不校验 super_offset，与上游“在指定偏移读”不一致。
fn inc_super1_candidate(file: &File, sectors: u64, minor: i32) -> Option<(Superblock, u64)> {
    let offset = super1_sb_offset(minor, sectors)?;
    let bytes = aligned_read(file, offset * 512, FORCED_SB_BYTES).ok()?;
    if bytes.len() < FORCED_SB_BYTES {
        return None;
    }
    let superblock = Superblock::parse(&bytes).ok()?;
    if superblock.magic != MD_SB_MAGIC
        || superblock.major_version != 1
        || superblock.super_offset != offset
    {
        return None;
    }
    // guess_super_type()/load_super1() 比的是盘上完整 ctime（秒在低 40 位、微秒在高 24 位）。
    let ctime = u64::from_le_bytes(bytes[64..72].try_into().expect("4096 字节缓冲"));
    Some((superblock, ctime))
}

/// 位图超级块的 nodes 字段（bitmap.h:147-163 的偏移 68），位于超级块之后 4096 字节处。
fn bitmap_super_nodes(file: &File, super_bytes: u64) -> Option<u32> {
    let bytes = aligned_read(file, super_bytes + FORCED_SB_BYTES as u64, FORCED_SB_BYTES).ok()?;
    (bytes.len() >= 72).then(|| u32::from_le_bytes(bytes[68..72].try_into().unwrap()))
}

/// load_super1()（super1.c:2220-2361）。`minor < 0` 就是上游的 `-e 1`：按 0→1→2 各试一次，
/// `bestctime < ctime` 才换，所以平手时先试的那个留下；选中后重新读一次拿 minor。
fn inc_meta_super1(file: &File, sectors: u64, minor: i32) -> Option<IncMeta> {
    let chosen = if minor >= 0 {
        minor
    } else {
        let mut best: Option<(i32, u64)> = None;
        for candidate in 0..=2 {
            let Some((_, ctime)) = inc_super1_candidate(file, sectors, candidate) else {
                continue;
            };
            if best.is_none() || best.map(|(_, current)| current < ctime).unwrap_or(false) {
                best = Some((candidate, ctime));
            }
        }
        best?.0
    };
    let (superblock, _) = inc_super1_candidate(file, sectors, chosen)?;
    let clustered = superblock.feature_map & FEATURE_BITMAP_OFFSET != 0
        && super1_sb_offset(chosen, sectors)
            .and_then(|offset| bitmap_super_nodes(file, offset * 512))
            .is_some_and(|nodes| nodes > 1);
    Some(IncMeta {
        superblock,
        legacy: None,
        minor: chosen,
        clustered,
    })
}

/// load_super0()（super0.c:999-1101）：位置是 MD_NEW_SIZE_SECTORS，校验 magic 与
/// major_version == 0；`-e 0.9/0.swap` 先整块逐字反序再比（super0_swap_endian 还要把
/// events/cp_events 两对字对调）。集群位对 0.90 来说直接从 sb->state 取，不读位图超级块。
fn inc_meta_super0(file: &File, sectors: u64, minor: i32) -> Option<IncMeta> {
    let offset = Super0::super_offset_sectors(sectors)?;
    let mut bytes = aligned_read(file, offset * 512, FORCED_SB_BYTES).ok()?;
    if bytes.len() < FORCED_SB_BYTES {
        return None;
    }
    if minor == 9 {
        Super0::swap_endian_bytes(&mut bytes);
    }
    let magic = u32::from_le_bytes(bytes[0..4].try_into().expect("4096 字节缓冲"));
    let major = u32::from_le_bytes(bytes[4..8].try_into().expect("4096 字节缓冲"));
    if magic != MD_SB_MAGIC || major != 0 {
        return None;
    }
    let legacy = Super0::parse(&bytes);
    Some(IncMeta {
        superblock: legacy.to_assembly_superblock(),
        clustered: legacy.state & SB_CLUSTERED as u32 != 0,
        legacy: Some(legacy),
        minor,
    })
}

/// Incremental 的超级块读取：先借 `forced_super_load()` 出上游那几句 pr_err（`spelling`
/// 为 None 等价于上游 devname 传 NULL，一个字符都不打），再按同一套位置/校验把结构读出来。
/// 返回 None 对应 load_super() 失败，即 “no RAID superblock on %s.” 那一支。
fn inc_meta_read(
    file: &File,
    spelling: Option<&str>,
    sectors: u64,
    layout: &ForcedLayout,
) -> (Option<IncMeta>, String) {
    let (outcome, lines) = forced_super_load(file, spelling.unwrap_or(""), layout);
    let lines = spelling.map(|_| lines).unwrap_or_default();
    if !matches!(outcome, SuperLoad::Found) {
        return (None, lines);
    }
    let meta = match layout {
        ForcedLayout::Super0(minor) => inc_meta_super0(file, sectors, *minor),
        ForcedLayout::Super1(minor) => inc_meta_super1(file, sectors, *minor),
    };
    (meta, lines)
}

/// Incremental.c:174 的 `guess_super_type(dfd, guess_array)`（util.c:1320-1367）：
/// superlist[] 里只有 super0 与 super1 带 add_to_super，所以就是这两个轮流 load_super
/// （全程 devname=NULL，静默），按 `besttime < info.array.ctime` 取最新。`besttime` 是
/// `unsigned int` 而 ctime 是 `__u64`：比较时 besttime 被提升、赋值时被截断，候选照抄这个
/// 形状。两个都没中才返回 None，对应 “no recognisable superblock on %s.”。
fn inc_guess_meta(file: &File, sectors: u64) -> Option<IncMeta> {
    let mut chosen: Option<IncMeta> = None;
    let mut bestsuper = -1;
    let mut besttime: u32 = 0;
    for (index, layout) in [
        (0, ForcedLayout::Super0(90)),
        (
            1,
            ForcedLayout::Super1(-1), /* st->ss == NULL，load_super1 自己猜版本 */
        ),
    ] {
        let meta = match layout {
            ForcedLayout::Super0(minor) => inc_meta_super0(file, sectors, minor),
            ForcedLayout::Super1(minor) => inc_meta_super1(file, sectors, minor),
        };
        let Some(meta) = meta else { continue };
        let ctime = meta.full_ctime();
        if bestsuper == -1 || u64::from(besttime) < ctime {
            bestsuper = index;
            besttime = ctime as u32;
            chosen = Some(meta);
        }
    }
    let _ = bestsuper;
    chosen
}

/// config.c:1150-1163 conf_test_dev()：没 DEVICE 行时全放行；表里的 “partitions” 直接
/// 放行（上游并不检查 devname 是不是分区），其余按 fnmatch(FNM_PATHNAME) 比整串——
/// 只写 `DEVICE containers` 时对 /dev/loop0 是不放行的，落到 Incremental.c:148 的
/// conf_get_devs() 兜底。表是 devline() 头插的，config_device_words() 已经反过序；
/// 这里只求“能否命中”，顺序不影响结果。
fn conf_test_dev(config: Option<&str>, devname: &str) -> bool {
    let words = config_device_words(config);
    if words.is_empty() {
        return true;
    }
    words
        .iter()
        .any(|word| word.eq_ignore_ascii_case("partitions") || path_pattern_matches(word, devname))
}

/// config.c:1267-1325 conf_match()：按 ARRAY 行的身份（uuid / devices / super-minor）
/// 找这一台阵列的期望配置。返回 (命中行, stderr, rv)：上游在“同时匹配两行”时把 *rvp 置
/// 2 并清空 match（Incremental.c:202 见 rv==2 直接收尾，Assemble 那边同样）。
/// `arrays` 是 mddevlist 的文件序（config.c:536 用 mddevlp 尾插），所以顺着走；那句
/// “we match both A and B” 里 A 是先命中的行、B 是后命中的行。四道 continue 的说明行都要
/// verbose >= 2 且那一行写了 devname。
fn conf_match_array(
    arrays: &[ConfArray],
    meta: &IncMeta,
    devname: &str,
    verbose: i32,
) -> (Option<ConfArray>, String, i32) {
    let mut stderr = String::new();
    let mut matched: Option<ConfArray> = None;
    for array in arrays.iter() {
        if let Some(uuid) = array.uuid {
            if !same_uuid_text(&meta.superblock, &uuid) {
                if verbose >= 2 {
                    if let Some(name) = &array.devname {
                        let _ = write!(stderr, "mdadm: UUID differs from {name}.\n");
                    }
                }
                continue;
            }
        }
        if let Some(patterns) = &array.devices {
            if !devname.is_empty() && !match_oneof(patterns, devname) {
                if verbose >= 2 {
                    if let Some(name) = &array.devname {
                        let _ = write!(stderr, "mdadm: Not a listed device for {name}.\n");
                    }
                }
                continue;
            }
        }
        if let Some(minor) = array.super_minor {
            // config.c:1261：UnSet（mdadm.h:605，65534）等于没写这一格。
            if minor.to_string() != SUPER_MINOR_UNSET && minor != meta.md_minor() {
                if verbose >= 2 {
                    if let Some(name) = &array.devname {
                        let _ = write!(stderr, "mdadm: Different super-minor to {name}.\n");
                    }
                }
                continue;
            }
        }
        // config.c:1299-1305：name 永远是空（arrayline 丢掉 name=），所以这一格只看
        // uuid/devices/super-minor 三项；只写了 member=/container= 的行会在这里被跳过。
        if array.uuid.is_none()
            && array.devices.is_none()
            && !array
                .super_minor
                .is_some_and(|minor| minor.to_string() != SUPER_MINOR_UNSET)
        {
            if verbose >= 2 {
                if let Some(name) = &array.devname {
                    let _ = write!(
                        stderr,
                        "mdadm: {name} doesn't have any identifying information.\n"
                    );
                }
            }
            continue;
        }
        if let Some(first) = matched {
            if verbose >= 0 {
                match (first.devname.as_deref(), array.devname.as_deref()) {
                    (Some(one), Some(two)) => {
                        let _ = write!(
                            stderr,
                            "mdadm: we match both {one} and {two} - cannot decide which to use.\n"
                        );
                    }
                    _ => {
                        let _ = write!(stderr, "mdadm: multiple lines in mdadm.conf match\n");
                    }
                }
            }
            return (None, stderr, 2);
        }
        matched = Some(array.clone());
    }
    (matched, stderr, 0)
}

/// sysfs.c:286-396 的 GET_DEVS 循环里 Incremental 真会用到的成员字段。`sys_name` 保留
/// `dev-<槽位>` 原样：find_reject 既拿它拼 sysfs 路径，又拿 `sys_name+4` 打日志。
struct IncMember {
    sys_name: String,
    major: u32,
    minor: u32,
    /// dev->disk.raid_disk：`slot` 不是纯数字（"none"/"journal"/"faulty"）就是 -1
    /// （sysfs.c:320-321 的 `if (*ep) raid_disk = -1`）。
    raid_disk: i32,
    /// dev->disk.state：sysfs 只会置 FAULTY 与 SYNC 两位（sysfs.c:369-385），从不置 ACTIVE。
    state: i32,
    offset: u64,
    new_offset: u64,
    /// component_size：sysfs 给的 KiB 已经乘过 2 换成扇区。
    size: u64,
    /// dev->events：sysfs_read() 全程没给这一项赋过值，恒 0。留着是为了把 count_active
    /// 末尾那句“剔掉事件数比 max_events 大的备盘”照抄下来——它因此永不生效。
    events: u64,
}

/// sysfs_read(fd, NULL, GET_DEVS|GET_STATE|GET_OFFSET|GET_SIZE)（sysfs.c:126-406）。
/// `level` 恒 0：Incremental 传的这串 options 里没有 GET_LEVEL，xcalloc 出来的 0 就一直
/// 留着。`add_disk()` 的非 external 分支只把 `info->disk` 交给 ADD_NEW_DISK
/// （util.c:1794-1846），压根不看 `sra->array.level`，所以这一项对候选（没有外部元数据）
/// 是不可观察的；`sra->array.level = LEVEL_CONTAINER` 只发生在 external 的 `sysfs_add_disk`
/// 之前（Incremental.c:424-426），候选走不到。
struct IncArray {
    /// sra->sys_name = devnm（sysfs.c:119）。
    devnm: String,
    members: Vec<IncMember>,
}

/// sysfs.c:100-124 sysfs_init(mdi, fd, NULL)：fd >= 0 时先 fd2devnm（不是块设备就给
/// NULL），再要求 /sys/block/<devnm>/md 确实是个目录；否则整次 sysfs_read 返回 NULL。
fn inc_devnm(file: &File) -> Option<String> {
    let metadata = file.metadata().ok()?;
    if !metadata.file_type().is_block_device() {
        return None;
    }
    let number = DeviceNumber::from_rdev(metadata.rdev() as u64).ok()?;
    let devnm = devid2devnm(number.major, number.minor)?;
    fs::metadata(md_sysfs(&devnm))
        .ok()?
        .is_dir()
        .then_some(devnm)
}

/// sysfs.c 里成员属性文件的读法（load_sys）：打不开、读不到、或者正好填满那个 100 字节
/// 缓冲都算失败。候选把值 trim 后原样交出，这些属性都远短于 100 字节。
fn inc_member_attr(path: &Path, attribute: &str) -> Option<String> {
    fs::read_to_string(path.join(attribute))
        .ok()
        .map(|text| text.trim().to_string())
}

/// Incremental 用的那一次 sysfs_read：任一属性读不到就整次作废（sysfs.c:401-405 的
/// `goto abort` 会 sysfs_free 后给 NULL），只有 “slot 读不到但 block 链接也断了” 和
/// “block/dev 读不到”、“block/device/state 是 offline” 这三种是跳过那一个成员。
/// readlink 那一步上游有个 `errno != ENAMETOOLONG` 的分岔，Linux 的 readlink(2)
/// 不会返回它，所以候选只看成不成功。
fn inc_sysfs_read(file: &File) -> Option<IncArray> {
    let devnm = inc_devnm(file)?;
    // GET_STATE 要求 raid_disks 读得到（sysfs.c:178-183），读不到整次 sysfs_read 作废；
    // 数值本身候选不再用，Incremental 的计数由 incremental_count_active 从成员超级块重算。
    read_sysfs(&devnm, "raid_disks")?;
    let dir = md_sysfs(&devnm);
    let entries = fs::read_dir(&dir).ok()?;
    let mut members = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(sys_name) = name.to_str().map(str::to_string) else {
            continue;
        };
        if !sys_name.starts_with("dev-") {
            continue;
        }
        let path = dir.join(&sys_name);
        let slot = match inc_member_attr(&path, "slot") {
            Some(slot) => slot,
            None => {
                if fs::read_link(path.join("block")).is_err() {
                    // 盘正在消失，跳过这一个
                    continue;
                }
                // slot 读不到而 block 链接还在：环境出问题了，整次作废
                return None;
            }
        };
        let mut member = IncMember {
            sys_name,
            major: 0,
            minor: 0,
            raid_disk: slot.parse::<i32>().unwrap_or(-1),
            state: 0,
            offset: 0,
            new_offset: 0,
            size: 0,
            events: 0,
        };
        // “指向已被热摘的设备” 也走这一条（sysfs.c:325-332，GET_DEVS_ALL 没开）。
        // block/dev 一定是 `M:N`，缺冒号就当 sscanf 一个数都没匹配上（calloc 的 0）。
        match inc_member_attr(&path, "block/dev") {
            Some(text) => {
                if let Some((head, tail)) = text.split_once(':') {
                    member.major = head.trim().parse::<u32>().unwrap_or(0);
                    member.minor = tail.trim().parse::<u32>().unwrap_or(0);
                }
            }
            None => continue,
        }
        // 块设备可以自己转成 offline（sysfs.c:337-345），读不到反而不算 offline。
        if inc_member_attr(&path, "block/device/state")
            .is_some_and(|state| state.starts_with("offline"))
        {
            continue;
        }
        member.offset = inc_member_attr(&path, "offset")?
            .parse::<u64>()
            .unwrap_or(0);
        member.new_offset = match inc_member_attr(&path, "new_offset") {
            Some(text) => text.parse::<u64>().unwrap_or(0),
            None => member.offset,
        };
        member.size = inc_member_attr(&path, "size")?
            .parse::<u64>()
            .unwrap_or(0)
            .saturating_mul(2);
        let state = inc_member_attr(&path, "state")?;
        if state.contains("faulty") {
            member.state = DISK_FAULTY;
        } else if state.contains("in_sync") {
            member.state = DISK_SYNC;
        }
        members.push(member);
    }
    Some(IncArray { devnm, members })
}

/// count_active/find_reject 逐个成员重读超级块的公共前置：`sprintf(dn, "%d:%d", ...)` +
/// `dev_open(dn, O_RDONLY)`（util.c:1076，无条件加 O_DIRECT，所以要 mknod 临时节点）+
/// `load_super(st, dfd, NULL)`。devname 传 NULL 所以一句都不打；任一环节失败都等价于
/// load_super 返回非 0，调用方跳过这块盘。
fn inc_member_meta(member: &IncMember, layout: &ForcedLayout) -> Option<IncMeta> {
    let file = dev_open_temp(member.major, member.minor)?;
    let sectors = dev_size_bytes(&file, "").ok()? >> 9;
    inc_meta_read(&file, None, sectors, layout).0
}

/// Incremental.c:681-809 count_active() 的结果。
struct IncCount {
    /// 返回值：`avail[i] != 0` 的槽位数 + replcnt（replacement 盘另算，不占槽位）。
    active: usize,
    /// `availp`：长度 = 第一台设备的 raid_disks，0 = 不可用、1 = 落后一代、2 = 最新。
    /// 空表就是上游的 `avail == NULL`（一台超级块都没读出来），Incremental.c:509 见它就
    /// 直接收尾，后面的 journal_clean/consistency_policy 都不会被读。
    slots: Vec<u8>,
    /// `bestinfo`。上游只在 `cnt == 0`、`events == max_events+1`、`events` 更大
    /// 这三个分支里调 `getinfo_super(st, bestinfo, NULL)` 整体覆写调用方的 `info`，
    /// 一个 SYNC 盘都没有时 `info` 保留的仍是 Incremental.c:344/456 赋的
    /// `working_disks`，所以调用方需要 `best_replaced` 区分两种来源。
    best: IncMeta,
    /// 上面那三个分支至少走过一次（等价于“至少有一块 SYNC 盘”）。
    best_replaced: bool,
    /// `bestinfo->journal_clean`。
    journal_clean: bool,
}

/// Incremental.c:681-809 count_active()：逐个成员重读超级块，数出“自己认为在役”的槽位，
/// 挑出事件数最新的那一份元数据，并把“认为 best 盘已坏”的成员打上 MD_DISK_REMOVED。
/// 上游的 `mdfd` 形参整个函数都没用过，候选就不留这一项。
fn incremental_count_active(
    layout: &ForcedLayout,
    array: &mut IncArray,
    current: &IncMeta,
) -> IncCount {
    let numdevs = array.members.len();
    // 外层 raid_disks 在第一台成功读盘时被钉住，它同时是 devmap 的行距与 map_disks。
    let mut raid_disks = 0usize;
    let mut have_avail = false;
    let mut avail: Vec<u8> = Vec::new();
    let mut best: Vec<usize> = Vec::new();
    let mut devmap: Vec<u8> = Vec::new();
    let mut max_events: u64 = 0;
    let mut max_journal_events: u64 = 0;
    let mut replcnt = 0usize;
    // 上游用 `cnt == 0` 表达“还没有过 SYNC 盘”，候选收成一个 bool。
    let mut first_sync = true;
    let mut bestinfo = current.clone();

    for devnum in 0..numdevs {
        let Some(meta) = inc_member_meta(&array.members[devnum], layout) else {
            continue;
        };
        if meta.disk_raid_disk() as u32 == MD_ROLE_JOURNAL && meta.events() > max_journal_events {
            max_journal_events = meta.events();
        }
        if !have_avail {
            raid_disks = meta.raid_disks();
            avail = vec![0u8; raid_disks];
            best = vec![0usize; raid_disks];
            devmap = vec![0u8; raid_disks * numdevs];
            have_avail = true;
        }
        // 第一台那次 getinfo_super 传的是 NULL map（Incremental.c:720 的 devmap+0，那时
        // devmap 还是 NULL），回填完再取一次，所以第 0 行照样写得进去。
        let row = meta.slot_row(raid_disks);
        let start = raid_disks * devnum;
        if start + raid_disks <= devmap.len() {
            devmap[start..start + raid_disks].copy_from_slice(&row);
        }
        let slot = meta.disk_raid_disk();
        let events = meta.events();
        if meta.disk_state() & (DISK_SYNC as u32) != 0 {
            // 上游直接 `avail[info.disk.raid_disk]`，越界就是堆越界写。SYNC 位实际只会和
            // 合法槽位同时出现（1.x 的 spare/faulty/journal 都不置 SYNC，0.90 的空槽位
            // state 为 0），候选把越界当成“这一格不记”，不影响分支与计数。
            let index = usize::try_from(slot).ok().filter(|slot| *slot < raid_disks);
            if first_sync {
                first_sync = false;
                max_events = events;
                if let Some(index) = index {
                    avail[index] = 2;
                    best[index] = devnum;
                }
                bestinfo = meta.clone();
            } else if events == max_events {
                if let Some(index) = index {
                    avail[index] = 2;
                    best[index] = devnum;
                }
            } else if events == max_events.wrapping_sub(1) {
                if let Some(index) = index {
                    if avail[index] == 0 {
                        avail[index] = 1;
                        best[index] = devnum;
                    }
                }
            } else if events < max_events.wrapping_sub(1) {
                // 上游就是一句空 if（Incremental.c:751-752），留着只为让分支顺序可见。
            } else if events == max_events.wrapping_add(1) {
                max_events = events;
                for value in avail.iter_mut() {
                    if *value != 0 {
                        *value -= 1;
                    }
                }
                if let Some(index) = index {
                    avail[index] = 2;
                    best[index] = devnum;
                }
                bestinfo = meta.clone();
            } else {
                avail.iter_mut().for_each(|value| *value = 0);
                max_events = events;
                if let Some(index) = index {
                    avail[index] = 2;
                    best[index] = devnum;
                }
                bestinfo = meta.clone();
            }
        } else if meta.disk_state() & STATE_REPLACEMENT != 0 {
            replcnt += 1;
        }
    }
    // 无符号比较：max_events 为 0 时右边回绕成巨大值，所以“没有 journal 盘”基本不成立，
    // 除非阵列本身就是 events==1 的新阵列。
    let journal_clean = max_journal_events >= max_events.wrapping_sub(1);
    if !have_avail {
        return IncCount {
            active: 0,
            slots: Vec::new(),
            best: bestinfo,
            best_replaced: !first_sync,
            journal_clean,
        };
    }
    // “认为 best 槽已坏的设备不要”：best 槽就是第一个 avail==2 的下标；一个都没有时
    // 上游的 b 停在 raid_disks，但那种情况下 avail 全 0，后面的读取不会发生。
    let mut b = raid_disks;
    for (index, value) in avail.iter().enumerate() {
        if *value == 2 {
            b = index;
            break;
        }
    }
    let mut cnt = 0usize;
    for i in 0..raid_disks {
        if i != b && avail[i] != 0 {
            let row = best[i];
            if devmap.get(raid_disks * row + b).copied().unwrap_or(0) == 0 {
                array.members[row].state |= DISK_REMOVED;
                avail[i] = 0;
            }
        }
        if avail[i] != 0 {
            cnt += 1;
        }
    }
    // Incremental.c:801-805 还有一句“剔掉 events > max_events 的备盘”，但 sysfs_read()
    // 从不给 dev->events 赋值，这句永不成立；照抄形状不照抄后果。
    for member in array.members.iter_mut() {
        if member.state & DISK_SYNC == 0 && member.events > max_events {
            member.state |= DISK_REMOVED;
        }
    }
    IncCount {
        active: cnt + replcnt,
        slots: avail,
        best: bestinfo,
        best_replaced: !first_sync,
        journal_clean,
    }
}

/// Incremental.c:640-679 find_reject()：add_disk 报 EBUSY 时，把“盘号相同、事件数还比
/// 这块新盘小”的老成员从阵列里摘掉。阵列还活着就直接返回（上游注释：从活动阵列里摘盘
/// 需要更多考虑）；这一句不看 verbose。所有 pr_err 都无条件打，只有摘盘成功那句看
/// verbose >= 0。
fn incremental_find_reject(
    mdfile: &File,
    array: &IncArray,
    layout: &ForcedLayout,
    number: u32,
    events: u64,
    verbose: i32,
    array_name: &str,
) -> String {
    let mut stderr = String::new();
    if md_array_active(mdfile) {
        return stderr;
    }
    for member in &array.members {
        let Some(meta) = inc_member_meta(member, layout) else {
            continue;
        };
        if meta.disk_number() != number || meta.events() >= events {
            continue;
        }
        let path = md_sysfs(&array.devnm).join(&member.sys_name);
        if member.raid_disk > -1 {
            let _ = fs::write(path.join("slot"), "none");
        }
        if fs::write(path.join("state"), "remove").is_ok() && verbose >= 0 {
            let _ = write!(
                stderr,
                "mdadm: removing old device {} from {}\n",
                member
                    .sys_name
                    .strip_prefix("dev-")
                    .unwrap_or(&member.sys_name),
                array_name
            );
        }
    }
    stderr
}

/// Incremental.c:76-644 `Incremental()` 的主链：认盘 → 认超级块 → 对 mdadm.conf →
/// 定 trustworthy/autof/name → 锁 map 并按 uuid 查现有阵列 → 5a 建阵加盘或 5b 校验后
/// 加盘 → count_active/enough 决定要不要拉起 → 收尾文案与退出码。
///
/// 上游在这一条链上还挂着几块候选没实现的东西，都只在特定配置下才可达，一并记进
/// docs/feature-audit.md：
/// - external metadata（imsm/ddf）的 container 分支与 `Incremental_container()`；
/// - `disk_policy()` 的 `pol_act` 消费端（`policy_check_path()`、5b 的 re-add 门、
///   启动成功后的 re-add 循环 Incremental.c:596-603）：`policy_action_allows()` 恒假
///   （mdadm.h:1437 的 `act_default = 0 < act_re_add = 1`），所以这三处恒走“不允许”
///   那一支；`pol_auto` 那一份已经接上（下面 Incremental.c:171/225 两处）。
/// - `try_spare()`/`array_try_spare()`：不消费 action= 时恒 `return 1`，与这里要保持的
///   `rv == 1` 同值，因此不复刻。
///
/// 文案一律用 “mdadm: ”：`mdadm.c:41` 的 `const char Name[] = "mdadm"` 是编译期常量，
/// 与 argv[0] 无关；`cont_err`（mdadm.h:1898）是 7 个空格的前缀。
fn incremental_assemble(command: &MdCommand, dfd: File) -> Result<CommandOutput> {
    // Incremental.c:105：所有文案里的设备名都是 devlist->devname，也就是命令行第一台。
    let devname = command.devices.first().cloned().unwrap_or_default();
    let path = PathBuf::from(&devname);
    let config = command.option("--config");
    let verbose = verbosity(command);
    let export = command.is_flag("--export");
    // mdadm.c:935-942：INCREMENTAL 模式只有 -R/--run 会置 c.runstop（那个模式没有 -S）。
    let runstop = i32::from(command.is_flag("--run"));
    let autof_cmd = command
        .option("--auto")
        .and_then(crate::cli::auto_flag)
        .unwrap_or(0);
    let host = home_host();
    let mut stdout = String::new();
    let mut stderr = String::new();

    let exit_code: i32 = 'flow: {
        // ---------- Incremental.c:158 fstat_is_blkdev(dfd, devname, &rdev) ----------
        // util.c:697/701 的两句都不看 verbose；失败只是 goto out，rv 仍是 1。
        let rdev = match dfd.metadata() {
            Ok(metadata) if metadata.file_type().is_block_device() => {
                match DeviceNumber::from_rdev(metadata.rdev()) {
                    Ok(number) => (number.major, number.minor),
                    Err(_) => break 'flow 1,
                }
            }
            Ok(_) => {
                let _ = write!(stderr, "mdadm: {devname} is not a block device.\n");
                break 'flow 1;
            }
            Err(error) => {
                let _ = write!(
                    stderr,
                    "mdadm: fstat failed for {devname}: {}\n",
                    os_error_text(&error)
                );
                break 'flow 1;
            }
        };

        // ---------- Incremental.c:121-137 步骤 1：DEVICE 行许可 ----------
        // 先拿整条 devlist 逐个 conf_test_dev()，全不过再拿 conf_get_devs() 的清单按
        // 设备号兜底；那一份是 stat_is_blkdev()，两句文案同样无条件打，所以一个不匹配
        // 的候选也会留行。
        let mut permitted = command
            .devices
            .iter()
            .any(|device| conf_test_dev(config, device));
        if !permitted {
            for candidate in conf_get_devs(config) {
                let spelling = candidate.display().to_string();
                match fs::metadata(&candidate) {
                    Ok(metadata) if metadata.file_type().is_block_device() => {
                        if DeviceNumber::from_rdev(metadata.rdev())
                            .is_ok_and(|number| (number.major, number.minor) == rdev)
                        {
                            permitted = true;
                            break;
                        }
                    }
                    Ok(_) => {
                        let _ = write!(stderr, "mdadm: {spelling} is not a block device.\n");
                    }
                    Err(error) => {
                        let _ = write!(
                            stderr,
                            "mdadm: stat failed for {spelling}: {}\n",
                            os_error_text(&error)
                        );
                    }
                }
            }
        }
        if !permitted {
            if verbose >= 0 {
                let _ = write!(stderr, "mdadm: {devname} not permitted by mdadm.conf.\n");
            }
            break 'flow 1;
        }

        // ---------- Incremental.c:171 disk_policy(&dinfo) ----------
        // 设备策略在认超级块之前就算好了：`metadata=… unrecognised - ignoring rule` 那句
        // pr_err（pol_new，policy.c:59-67）因此早于 “no recognisable superblock on”。
        // 上游还把这份 policy 交给 policy_check_path()/try_spare()/disk_action_allows()，
        // 候选只消费它的 pol_auto 部分（下面 226 的那道门）。
        let mut policy_notes = String::new();
        let policy_auto = device_policy_auto(rdev, &mut policy_notes);
        stderr.push_str(&policy_notes);

        // ---------- Incremental.c:172-197 步骤 2：认超级块 ----------
        // `st != NULL`（给了 -e）就整个跳过 guess_super_type()。候选没有 external
        // metadata，match_metadata_desc 认得但读不了的那些拼写只能报缺口。
        let sectors = dev_size_bytes(&dfd, "").unwrap_or(0) >> 9;
        let layout = match command.option("--metadata") {
            Some(metadata) => match forced_metadata_layout(metadata) {
                Some(layout) => layout,
                None => {
                    return Err(RaidError::Unsupported(format!(
                        "原生后端目前不支持 --metadata={metadata} 的持久超级块"
                    )))
                }
            },
            None => match inc_guess_meta(&dfd, sectors) {
                Some(guess) => guess.pinned_layout(),
                None => {
                    if verbose >= 0 {
                        let _ = write!(stderr, "mdadm: no recognisable superblock on {devname}.\n");
                    }
                    // try_spare() 无 POLICY 行恒 return 1，与这里的 rv 同值。
                    break 'flow 1;
                }
            },
        };
        let (current, notes) =
            inc_meta_read(&dfd, (verbose >= 0).then_some(&devname), sectors, &layout);
        stderr.push_str(&notes);
        let Some(current) = current else {
            if verbose >= 0 {
                let _ = write!(stderr, "mdadm: no RAID superblock on {devname}.\n");
            }
            break 'flow 1;
        };
        // Incremental.c:197：close(dfd)，后面步骤 4 再以 O_EXCL 重开。
        drop(dfd);

        // ---------- Incremental.c:199-212 步骤 3：mdadm.conf 的 ARRAY 行 ----------
        let (matched, notes, conflict) =
            conf_match_array(&conf_ident_arrays(), &current, &devname, verbose);
        stderr.push_str(&notes);
        // config.c:1267-1325 只在“同时匹配两行”时写 *rvp = 2，其余分支不动 rv，所以
        // 后面几个 goto out 交回的都是 int rv = 1 那个初值。
        if matched.is_none() && conflict == 2 {
            break 'flow 2;
        }
        if matched.as_ref().is_some_and(ConfArray::is_ignore) {
            if verbose >= 0 {
                let _ = write!(
                    stderr,
                    "mdadm: array containing {devname} is explicitly ignored by mdadm.conf\n"
                );
            }
            break 'flow 1;
        }

        // ---------- Incremental.c:216-259 步骤 3a：trustworthy / autof / name ----------
        let mut trustworthy = if matched.is_some() {
            TRUSTWORTHY_LOCAL
        } else if crate::superblock::metadata_matches_homehost(
            current.ss_name(),
            current.name(),
            &current.uuid(),
            host.name.as_deref(),
        ) {
            TRUSTWORTHY_LOCAL
        } else if crate::superblock::metadata_matches_homehost(
            current.ss_name(),
            current.name(),
            &current.uuid(),
            Some("any"),
        ) {
            TRUSTWORTHY_LOCAL_ANY
        } else {
            TRUSTWORTHY_FOREIGN
        };
        if matched.is_none() {
            // Incremental.c:225-229 的 `conf_test_metadata(st->ss->name, policy, …)`：
            // 这里的 policy 已经是 AUTO+POLICY 合好的那一份（disk_policy() 遍历的就是
            // autoline() 与 policyline() 同一条 config_rules 链表）。
            let mut rules = crate::superblock::conf_auto_rules(config);
            rules.extend(policy_auto.iter().copied());
            if !crate::superblock::conf_test_metadata(
                current.ss_name(),
                trustworthy == TRUSTWORTHY_LOCAL,
                &rules,
            ) {
                if verbose >= 1 {
                    let _ = write!(
                        stderr,
                        "mdadm: {devname} has metadata type {} for which auto-assembly is disabled\n",
                        current.ss_name()
                    );
                }
                break 'flow 1;
            }
        }
        if trustworthy == TRUSTWORTHY_LOCAL_ANY {
            trustworthy = TRUSTWORTHY_LOCAL;
        }
        // ARRAY 行覆盖命令行，命令行再覆盖 CREATE 行；ci->autof 的兜底在
        // mddev_naming_tail() 里做（mdopen.c:184-185 同样会再兜一次）。
        let mut autof = autof_cmd;
        if let Some(array) = &matched {
            if array.autof != 0 {
                autof = array.autof;
            }
        }
        let mut name_to_use = current.name().to_string();
        // is_container(level) 对 1.x/0.90 恒假（mdadm.h:1912 只认 LEVEL_CONTAINER），
        // 所以 name 空时换 text_version + trustworthy = METADATA 那一支不可达。
        if !name_to_use.is_empty()
            && trustworthy != TRUSTWORTHY_LOCAL
            && !host.require
            && conf_name_is_free(&name_to_use)
        {
            trustworthy = TRUSTWORTHY_LOCAL;
        }
        if trustworthy == TRUSTWORTHY_LOCAL {
            if let Some(pos) = name_to_use.find(':') {
                name_to_use = name_to_use[pos + 1..].to_string();
            }
        }

        // ---------- Incremental.c:261-292 步骤 4：看阵列在不在 ----------
        // map_lock() 失败只 pr_err 一句、不看 verbose，也照样往下跑。这把锁从这里
        // 一直握到 Incremental.c:545 或收尾；集群阵列那一支的 goto out 只关 fd、
        // 不 unlink，/run/mdadm/map.lock 就留在盘上，与上游一致。
        let mut map_lock = map_lock_hold();
        if map_lock.is_none() {
            let _ = write!(stderr, "mdadm: failed to get exclusive lock on mapfile\n");
        }
        // 拿不到锁时上游那个 `struct map_ent *map` 一直是 NULL，候选同样交空表。
        let map = if map_lock.is_some() {
            map_entries()
        } else {
            Vec::new()
        };
        // Incremental.c:271 dev_open(devname, O_RDONLY|O_EXCL)，util.c:1086 又无条件补
        // O_DIRECT。拿不到 O_EXCL 说明 -A 已经接手了。
        let again = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_RDONLY | libc::O_EXCL | libc::O_DIRECT)
            .open(&path);
        match again {
            Ok(file) => {
                // 增盘期间不能一直握着 O_EXCL，但 remove_partitions 必须赶在放掉之前。
                remove_partitions(&file);
                drop(file);
            }
            Err(error) => {
                if verbose >= 0 {
                    let _ = write!(
                        stderr,
                        "mdadm: cannot reopen {devname}: {}.\n",
                        os_error_text(&error)
                    );
                }
                map_unlock(&mut map_lock);
                break 'flow 1;
            }
        }
        // mapfile.c:274-289 map_by_uuid()：只对“uuid 相同但那台已经不在了”的条目置
        // bad，命中第一个还在的就返回；bad 位要等下一次 map_write 才落盘。
        let live = map_live_names();
        let uuid = current.map_uuid();
        let mut stale: Vec<String> = Vec::new();
        let mut found: Option<MapEntry> = None;
        for entry in &map {
            if entry.uuid != uuid {
                continue;
            }
            if !live.contains(&entry.devnm) {
                stale.push(entry.devnm.clone());
                continue;
            }
            found = Some(entry.clone());
            break;
        }
        // util.c:1123 open_dev()：O_RDONLY|O_DIRECT，只为拿个 mdfd。
        let existing = found
            .as_ref()
            .and_then(|entry| open_dev_readonly(&entry.devnm));

        let (mut mdfd, devnm, chosen_name, working_disks) = if let (Some(handle), Some(entry)) =
            (existing, found.clone())
        {
            // ---------- Incremental.c:347-458 步骤 5b：阵列已经有了 ----------
            let chosen_name = entry.path.clone().unwrap_or_else(|| entry.devnm.clone());
            let mut sra = inc_sysfs_read(&handle);
            // 非 spare 的盘不能往正在跑的阵列里塞（候选没有 POLICY 行，
            // policy_action_allows(act_re_add) 恒假）。
            if current.disk_state() & (DISK_SYNC as u32) != 0 && runstop < 1 {
                if md_array_active(&handle) {
                    let _ = write!(
                        stderr,
                        "mdadm: not adding {devname} to active array (without --run) {chosen_name}\n"
                    );
                    map_unlock(&mut map_lock);
                    break 'flow 2;
                }
            }
            let Some(array) = sra.as_mut() else {
                // sysfs_read 失败是静默的，只留 rv = 2。
                map_unlock(&mut map_lock);
                break 'flow 2;
            };
            if let Some(first) = array.members.first() {
                // Incremental.c:389-418：拿第一个成员重读一份元数据比一比。那句
                // “unable to open” 用的是 devname 而不是 dn，是上游的笔误，照搬。
                let other = dev_open_temp(first.major, first.minor);
                let other = match other {
                    Some(file) => file,
                    None => {
                        let _ = write!(stderr, "mdadm: unable to open {devname}\n");
                        map_unlock(&mut map_lock);
                        break 'flow 2;
                    }
                };
                let other_sectors = dev_size_bytes(&other, "").unwrap_or(0) >> 9;
                let (second, _) = inc_meta_read(&other, None, other_sectors, &layout);
                drop(other);
                let mismatch = match &second {
                    None => true,
                    Some(second) => current.compare_super(second) != 0,
                };
                let Some(second) = second else {
                    let _ = write!(
                        stderr,
                        "mdadm: metadata mismatch between {devname} and chosen array {chosen_name}\n"
                    );
                    map_unlock(&mut map_lock);
                    break 'flow 2;
                };
                if mismatch {
                    let _ = write!(
                        stderr,
                        "mdadm: metadata mismatch between {devname} and chosen array {chosen_name}\n"
                    );
                    map_unlock(&mut map_lock);
                    break 'flow 2;
                }
                // Incremental.c:413-418：memcmp(info.uuid, info2.uuid, 16) 比的是
                // getinfo_super 交回的 int uuid[4]，不是盘上那 16 个字节。
                if current.level() != second.level()
                    || current.map_uuid() != second.map_uuid()
                    || current.raid_disks() != second.raid_disks()
                {
                    let _ = write!(
                        stderr,
                        "mdadm: unexpected difference between {chosen_name} and {devname}.\n"
                    );
                    map_unlock(&mut map_lock);
                    break 'flow 2;
                }
            }
            let mut state = current.disk_state();
            if current.array_state() & (SB_CLUSTERED as u32) != 0 {
                state |= STATE_CLUSTER_ADD;
            }
            let disk = KernelDiskInfo {
                number: current.disk_number() as i32,
                major: rdev.0 as i32,
                minor: rdev.1 as i32,
                raid_disk: current.disk_raid_disk(),
                state: state as i32,
            };
            let mut err = add_new_disk_error(&handle, disk);
            if let Err(error) = &err {
                if error.raw_os_error() == Some(libc::EBUSY) {
                    stderr.push_str(&incremental_find_reject(
                        &handle,
                        array,
                        &layout,
                        current.disk_number(),
                        current.events(),
                        verbose,
                        &chosen_name,
                    ));
                    err = add_new_disk_error(&handle, disk);
                }
            }
            if let Err(error) = err {
                if error.raw_os_error() == Some(libc::EINVAL)
                    && current.disk_state() & (DISK_SYNC as u32) != 0
                    && verbose >= 0
                {
                    // policy_action_allows(act_force_spare) 无 POLICY 行恒假，那句
                    // “can only add … as a spare” 一定会打。
                    let _ = write!(
                        stderr,
                        "mdadm: can only add {devname} to {chosen_name} as a spare, and force-spare is not set.\n"
                    );
                }
                let _ = write!(
                    stderr,
                    "mdadm: failed to add {devname} to existing array {chosen_name}: {}.\n",
                    strerror(&error)
                );
                map_unlock(&mut map_lock);
                break 'flow 2;
            }
            // Incremental.c:455-457：working_disks 是加盘之前那次 sysfs_read 的成员数。
            let devnm = inc_devnm(&handle).unwrap_or_else(|| entry.devnm.clone());
            (handle, devnm, chosen_name, array.members.len())
        } else {
            // ---------- Incremental.c:294-346 步骤 5a：新建一台 ----------
            if current.array_state() & (SB_CLUSTERED as u32) != 0 {
                // Incremental.c:296-299：集群阵列交给 cluster resource agent 去起。
                // 这一支是 goto out 而不是 out_unlock，/run/mdadm/map.lock 就留在盘上了。
                break 'flow 1;
            }
            let busy = mdstat_devnms();
            let conf_dev = matched.as_ref().and_then(|array| array.devname.as_deref());
            let naming = match conf_dev {
                Some(dev) => mddev_naming(dev, Some(&name_to_use), autof, trustworthy, &busy),
                None => mddev_naming_devless(&name_to_use, trustworthy, autof, &map, &busy),
            };
            let array = match naming {
                Ok(naming) => mddev_open(conf_dev, &naming, false, false),
                // mddev_naming* 的那几句 “is an invalid name …” 就是 create_mddev 的
                // return -1，Incremental.c:301 见 mdfd < 0 直接 out_unlock。
                Err(error) => MddevArray {
                    devnm: String::new(),
                    chosen: String::new(),
                    notes: String::new(),
                    file: None,
                    error: Some(error),
                },
            };
            stderr.push_str(&array.notes);
            let chosen_name = array.chosen;
            let handle = match array.file {
                Some(file) => file,
                None => {
                    if let Some(RaidError::Command { stderr: text, .. }) = array.error {
                        stderr.push_str(&text);
                        if !text.ends_with('\n') {
                            stderr.push('\n');
                        }
                    }
                    map_unlock(&mut map_lock);
                    break 'flow 1;
                }
            };
            // sysfs_init(&info, mdfd, NULL)（Incremental.c:305）；候选的 inc_devnm 就是
            // fd2devnm + 那个 md 目录的门。
            let devnm = match inc_devnm(&handle) {
                Some(devnm) => devnm,
                None => {
                    let _ = write!(
                        stderr,
                        "mdadm: unable to initialize sysfs for {chosen_name}\n"
                    );
                    map_unlock(&mut map_lock);
                    break 'flow 2;
                }
            };
            let (major, minor) = current.array_versions();
            if let Err(error) = set_array_versions(&handle, major, minor) {
                let _ = write!(
                    stderr,
                    "mdadm: failed to set array info for {chosen_name}: {}\n",
                    strerror(&error)
                );
                map_unlock(&mut map_lock);
                break 'flow 2;
            }
            let disk = KernelDiskInfo {
                number: current.disk_number() as i32,
                major: rdev.0 as i32,
                minor: rdev.1 as i32,
                raid_disk: current.disk_raid_disk(),
                state: current.disk_state() as i32,
            };
            // util.c:1794-1846 add_disk() 非 external 分支就是一次 ADD_NEW_DISK。
            if let Err(error) = add_new_disk_error(&handle, disk) {
                let _ = write!(
                    stderr,
                    "mdadm: failed to add {devname} to new array {chosen_name}: {}.\n",
                    strerror(&error)
                );
                stop_array_raw(&handle);
                map_unlock(&mut map_lock);
                break 'flow 2;
            }
            let fresh = inc_sysfs_read(&handle);
            // Incremental.c:325-333：读不到成员、或第一个成员的槽位还是数字，都说明
            // 这个内核不懂 “加进去先当 detached”，只能中止。那句 pr_err 里的换行后
            // 是 6 个空格，不是 cont_err 的 7 个。
            let detached = fresh
                .as_ref()
                .and_then(|array| array.members.first())
                .is_some_and(|member| member.raid_disk < 0);
            if !detached {
                stop_array_raw(&handle);
                let _ = write!(
                    stderr,
                    "mdadm: You have an old buggy kernel which cannot support\n      --incremental reliably.  Aborting.\n"
                );
                map_unlock(&mut map_lock);
                break 'flow 2;
            }
            // Incremental.c:344-346：info.array.working_disks = 1，然后 map_update。
            map_update_scoped(
                &map,
                &stale,
                &devnm,
                &current.text_version(),
                uuid,
                &chosen_name,
            );
            (handle, devnm, chosen_name, 1usize)
        };

        // ---------- Incremental.c:459-466 步骤 6：--export ----------
        let md_devname = chosen_name
            .strip_prefix(DEV_MD_DIR)
            .unwrap_or(chosen_name.as_str());
        if export {
            let _ = write!(
                stdout,
                "MD_DEVICE={devnm}\nMD_DEVNAME={md_devname}\nMD_FOREIGN={}\n",
                if trustworthy == TRUSTWORTHY_FOREIGN {
                    "yes"
                } else {
                    "no"
                }
            );
        }
        // is_container(info.array.level)（Incremental.c:474-497）对 1.x/0.90 不可达。

        // ---------- Incremental.c:502-509 步骤 7：重读状态再数一遍 ----------
        let mut sra = inc_sysfs_read(&mdfd);
        let count = match &mut sra {
            Some(array) => Some(incremental_count_active(&layout, array, &current)),
            // count_active(NULL) 直接 return 0 且不碰 *availp，于是下面那句
            // `if (!avail) goto out_unlock` 立即成立。
            None => None,
        };
        let Some(count) = count.filter(|count| !count.slots.is_empty()) else {
            map_unlock(&mut map_lock);
            break 'flow 1;
        };
        // Incremental.c:718/745/758/765 那四个 getinfo_super(st, bestinfo, NULL) 才是
        // 上游对 info 的整体覆写；一次都没走过时 info 仍是本盘那份，只有
        // working_disks 被 5a/5b 改过。
        let info = if count.best_replaced {
            count.best.clone()
        } else {
            current.clone()
        };
        let journal_device_missing = info.journal_device_required() && !count.journal_clean;
        let working_disks = if count.best_replaced {
            info.working_disks()
        } else {
            working_disks
        };
        // CONSISTENCY_POLICY_PPL 把 clean 位补回来（Incremental.c:513-514）。
        let clean = info.array_state() & 1 != 0 || info.consistency_policy() == POLICY_PPL;
        let slots: Vec<bool> = count.slots.iter().map(|slot| *slot != 0).collect();
        if !enough_slots(
            info.level(),
            info.raid_disks() as u32,
            info.layout(),
            clean,
            &slots,
        ) {
            if export {
                stdout.push_str("MD_STARTED=no\n");
            } else if verbose >= 0 {
                let _ = write!(
                    stderr,
                    "mdadm: {devname} attached to {chosen_name}, not enough to start ({}).\n",
                    count.active
                );
            }
            map_unlock(&mut map_lock);
            break 'flow 0;
        }
        if md_array_active(&mdfd) {
            if export {
                stdout.push_str("MD_STARTED=already\n");
            } else if verbose >= 0 {
                let _ = write!(
                    stderr,
                    "mdadm: {devname} attached to {chosen_name} which is already active.\n"
                );
            }
            map_unlock(&mut map_lock);
            break 'flow 0;
        }
        // Incremental.c:545：从这里开始锁已经放了，后面几个 goto out 不再碰 map。
        map_unlock(&mut map_lock);
        if runstop <= 0 && (journal_device_missing || count.active < working_disks) {
            if export {
                stdout.push_str("MD_STARTED=unsafe\n");
            } else if journal_device_missing {
                let _ = write!(
                    stderr,
                    "mdadm: Journal device is missing, not safe to start yet.\n"
                );
            } else if verbose >= 0 {
                let _ = write!(
                    stderr,
                    "mdadm: {devname} attached to {chosen_name}, not enough to start safely.\n"
                );
            }
            break 'flow 0;
        }
        // ---------- Incremental.c:546-605 拉起 ----------
        if journal_device_missing {
            let _ = write!(stderr, "mdadm: Trying to run with missing journal device\n");
        }
        let reshape = info.reshape_active();
        if reshape != 0 && reshape & RESHAPE_NO_BACKUP == 0 {
            let _ = write!(
                stderr,
                "mdadm: {chosen_name}: This array is being reshaped and cannot be started\n       by --incremental.  Please use --assemble\n"
            );
            break 'flow 1;
        }
        if let Some(bitmap) = matched.as_ref().and_then(|array| array.bitmap_file.clone()) {
            let bmfd = OpenOptions::new().read(true).write(true).open(&bitmap);
            let bmfd = match bmfd {
                Ok(file) => file,
                Err(_) => {
                    let _ = write!(stderr, "mdadm: Could not open bitmap file {bitmap}.\n");
                    break 'flow 1;
                }
            };
            if set_bitmap_file(&mdfd, bmfd.as_raw_fd()).is_err() {
                drop(bmfd);
                let _ = write!(
                    stderr,
                    "mdadm: Failed to set bitmapfile for {chosen_name}.\n"
                );
                break 'flow 1;
            }
            drop(bmfd);
        }
        // Incremental.c:572-575：count_active 认定太旧或不合适的成员先 HOT_REMOVE_DISK。
        if let Some(array) = &sra {
            for member in &array.members {
                if member.state & DISK_REMOVED != 0 {
                    hot_remove_raw(
                        &mdfd,
                        DeviceNumber {
                            major: member.major,
                            minor: member.minor,
                        },
                    );
                }
            }
        }
        // Incremental.c:577-582：盘数够且不是 FOREIGN 才直接 RUN_ARRAY，否则降到
        // read-auto。sysfs_set_str(sra, NULL, "array_state", …) 本身不打任何字。
        let started = if (sra.is_none() || count.active >= working_disks)
            && trustworthy != TRUSTWORTHY_FOREIGN
        {
            run_array_errno(&mdfd)
        } else {
            fs::write(md_sysfs(&devnm).join("array_state"), "read-auto")
        };
        // util.c:2278-2290 reopen_mddev()：close + open_dev(O_RDONLY|O_DIRECT) + dup2，
        // 返回值不参与判定；打不开时旧的 O_EXCL 句柄继续留着。
        mdfd = open_dev_readonly(&devnm).unwrap_or(mdfd);
        if let Err(error) = started {
            let _ = write!(
                stderr,
                "mdadm: {devname} attached to {chosen_name}, but failed to start: {}.\n",
                strerror(&error)
            );
            break 'flow 1;
        }
        if export {
            stdout.push_str("MD_STARTED=yes\n");
        } else if verbose >= 0 {
            let _ = write!(
                stderr,
                "mdadm: {devname} attached to {chosen_name}, which has been started.\n"
            );
        }
        if let Some(text) = wait_for_node(&chosen_name, &mdfd) {
            stderr.push_str(&text);
        }
        // Incremental.c:596-603 的 re-add 循环要 disk_action_allows(act_re_add)，没有
        // POLICY 行时恒假，一句 “re-added to” 都打不出来。
        0
    };

    Ok(CommandOutput {
        stdout,
        stderr,
        exit_code,
    })
}

/// 上游 IncrementalScan()（Incremental.c:1308-1423）只遍历 /run/mdadm/map 里登记的阵列，
/// 把其中尚未运行的逐个以 read-auto 拉起；map 里没有的阵列（--build 建的那些虽然有条
/// 目，但 metadata 是 "none"）一律不碰。
fn incremental_scan(command: &MdCommand) -> Result<CommandOutput> {
    // 三条前置校验的顺序与文案照抄 mdadm.c:1653-1666。
    if !command.devices.is_empty() {
        return Err(incremental_error(
            "In --incremental mode, a device cannot be given with --scan.",
        ));
    }
    if !command.is_flag("--run") {
        return Err(incremental_error(
            "--incremental --scan meaningless without --run.",
        ));
    }
    if inc_devmode_fail(command) {
        return Err(incremental_error(
            "--incremental --scan --fail not supported.",
        ));
    }
    let verbose = verbosity(command);
    let mut stderr = String::new();
    let mut failed = false;
    // Incremental.c:1327 `devs = conf_get_ident(NULL)`：bitmap= 只写在 ARRAY 行上，整轮取一次。
    let idents = conf_ident_arrays();
    // 上游 map_read() 的表顺序就是文件行序（map_write 逐条 fprintf），候选的 map_locked
    // 也是原地改写，所以这里的 for 顺序与上游一致。
    for entry in map_entries() {
        // 1330-1344：非数字 metadata 有两个来源 —— 外部元数据成员阵列的 “/imsm/0”（上游
        // 换成容器名 goto restart 重来）和 Build.c:85 给 --build 阵列写的 “none”。前者
        // 候选不支持；后者会先被当成容器交给 super_by_fd()，而 build 阵列的
        // metadata_version 是 “none”（sysfs.c:151 GET_VERSION 把 major/minor 都置 -1、
        // text_version 清空），没有 load_container/container_content → 静默跳过。也就是说
        // --build 出来的 inactive 阵列不会被 `-I --scan -R` 拉起，改按 mdstat 遍历会误启。
        if !entry
            .metadata
            .starts_with(|digit: char| digit.is_ascii_digit())
        {
            continue;
        }
        // 1345-1347：open_dev()（util.c:1123）只是要一个能发 ioctl 的 fd，走 devnm2devid +
        // dev_open 的临时节点，节点/阵列已经不在了就跳过这一台，不打任何东西。
        let Some(file) = open_dev_readonly(&entry.devnm) else {
            continue;
        };
        // 1362-1365：已经 active 的阵列不需要再拉一次，静默（不是 MD_STARTED=already，
        // 那是 Incremental() 的 --export 出口）。
        if md_array_is_active(&entry.devnm) {
            continue;
        }
        // 1366-1400：bitmap= 只取“第一条名字匹配上的 ARRAY 行”，匹配上但没写 bitmap= 也
        // 不再往后找。文案里的名字是 me->path ?: me->devnm。
        let name = entry.path.as_deref().unwrap_or(&entry.devnm);
        if let Some(bitmap) = idents
            .iter()
            .find(|array| {
                array
                    .devname
                    .as_ref()
                    .zip(entry.path.as_ref())
                    .is_some_and(|(devname, path)| devname_matches(devname, path))
            })
            .and_then(|array| array.bitmap_file.as_ref())
        {
            // 上游注释说这里的失败只是“提示性”的（老内核会误拒），成功与否都不改 rv。
            let added = match OpenOptions::new().read(true).write(true).open(bitmap) {
                Ok(source) => set_bitmap_file(&file, source.as_raw_fd()),
                Err(error) => Err(error),
            };
            if verbose >= 0 {
                match added {
                    Ok(()) => {
                        let _ = write!(stderr, "mdadm: Added bitmap {bitmap} to {name}\n");
                    }
                    // EEXIST 说明阵列本来就挂着位图，上游什么都不打。
                    Err(error) if error.raw_os_error() != Some(libc::EEXIST) => {
                        let _ = write!(
                            stderr,
                            "mdadm: Failed to add bitmap to {name}: {}\n",
                            os_error_text(&error)
                        );
                    }
                    Err(_) => {}
                }
            }
        }
        // 1405-1416：sysfs_read(fd, NULL, 0) 只在 fd 不可用时返回 NULL，那种条目连一行
        // 都不打；候选把“读不到 sysfs”折叠进 array_state 写失败的分支里。
        let (started, message) = start_array_read_auto(&entry.devnm, name, verbose);
        failed |= !started;
        stderr.push_str(&message);
    }
    Ok(CommandOutput {
        stdout: String::new(),
        stderr,
        exit_code: if failed { 1 } else { 0 },
    })
}

/// util.c:1123-1126 open_dev()：devnm2devid() 拿设备号，再让 dev_open() 现 mknod 一个
/// 临时只读节点（O_RDONLY|O_DIRECT）打开、马上 unlink。/dev/<devnm> 在不在都无所谓，
/// 但内核里没有这个阵列时会以 ENXIO 失败。
fn open_dev_readonly(devnm: &str) -> Option<File> {
    let (major, minor) = crate::md_ioctl::devnm2devid(devnm);
    dev_open_temp(major, minor)
}

/// 上游 mdadm.c:910-917 把 `O(INCREMENTAL,'f')`、`O(INCREMENTAL,Remove)` 与 `--fail`
/// 归同一个 `devmode='f'`，mdadm.c:1676 只比 `devmode`，所以 incremental 下的
/// `--remove` 不是 MANAGE 的移除，而是“判坏 + 摘掉”的别名（短 `-f` 也在 cli.rs 里
/// 直接映射成 --fail）。
fn inc_devmode_fail(command: &MdCommand) -> bool {
    command.is_flag("--fail") || command.is_flag("--remove")
}

/// 上游 IncrementalRemove()（Incremental.c:1655）：先按 mdstat 找到设备所属阵列，
/// 能独占打开时把仍在运行的阵列降为 read-auto，再做 “incremental fail”（不查
/// is_remove_safe 的 --fail）与热移除，让这个盘位之后还能 --re-add 回来。
fn incremental_remove(command: &MdCommand) -> Result<CommandOutput> {
    let Some(device) = command.devices.first().cloned() else {
        return Err(incremental_error("--incremental requires a device."));
    };
    if command.devices.len() > 1 {
        // mdadm.c:1676-1681：devlist->next 存在时不往下看，只报这一句。
        return Err(incremental_error(
            "'--incremental --fail' can only handle one device.",
        ));
    }
    if device.contains('/') {
        return Err(incremental_error(&format!(
            "incremental removal requires a kernel device name, not a file: {device}"
        )));
    }
    let array = match mdstat_array_of_component(&mdstat_text(), &device) {
        Some(array) => array,
        // 上游只在 verbose>=0 时说明“没找到所属阵列”，但退出码同样是 1。
        None if verbosity(command) < 0 => {
            return Err(RaidError::Command {
                code: 1,
                stderr: String::new(),
            })
        }
        None => {
            return Err(incremental_error(&format!(
                "{device} does not appear to be a component of any array"
            )))
        }
    };
    if read_sysfs(&array, "metadata_version")
        .unwrap_or_default()
        .starts_with("external:")
    {
        return Err(RaidError::Unsupported(format!(
            "原生后端暂不支持 --incremental --fail 处理 external 元数据阵列 {array}"
        )));
    }
    let path = PathBuf::from(format!("/dev/{array}"));
    let _lock = ArrayLock::acquire(&path, "incremental")?;
    // 上游 open_dev_excl() 之后先 close_fd() 再写 read-auto：array_state_store() 的
    // read-auto 分支会走 md_set_readonly(mddev, NULL)，那里只要 openers > 0 就
    // pr_warn("still in use") 返回 -EBUSY，fd 还握着会让降级静默失败（VM 实测：
    // 持有 /dev/md124 时写 read-auto 后 state 仍是 clean，关掉 fd 才变成 read-auto）。
    let state = read_sysfs(&array, "array_state").unwrap_or_default();
    if state.starts_with("active") || state.starts_with("clean") {
        // 上游这里忽略写失败：随后的 fail/remove 会给出真正的错误。
        let _ = fs::write(md_sysfs(&array).join("array_state"), "read-auto");
    }
    let file = open_block(&path, false)?;
    let info = get_array_info(&file)?;
    let mut members = kernel_members(&file, &array);
    ensure_redundant_array(&info)?;
    // Incremental.c:1717 传的是 disposition 'I'，而 Manage.c:1657 的 is_remove_safe 是
    // case 'f' 自己的门（只是 fallthrough 到 case 'I'），所以这条 --fail 不查它。
    let member = find_member(&members, &device)?;
    set_disk_faulty(&file, member_numbers(&member))?;
    members = kernel_members(&file, &array);
    manage_remove(&file, &mut members, &info, &device, false)?;
    if verbosity(command) < 0 {
        return Ok(CommandOutput::success(String::new()));
    }
    // 上游 Incremental.c 传的是 devnm 与裸设备名，因此文案里不带 /dev/ 前缀。
    let stderr = format!(
        "mdadm: set {device} faulty in {array}\nmdadm: hot removed {device} from {array}\n"
    );
    Ok(CommandOutput {
        stdout: String::new(),
        stderr,
        exit_code: 0,
    })
}

/// WaitClean()（Monitor.c:1379-1394）的三条“归 0”规则，命中任意一条就不进等待循环：
/// linear/multipath/raid0 不讲 safe_mode；非 subarray 的元数据（1.x、“imsm”）的收尾 clean
/// 由内核自己写回；safemode_delay 被关掉。只有 external 子阵列（“/dev/md127_0”）才会真等。
fn wait_clean_is_noop(level: &str, text_version: &str, safe_mode: i32) -> bool {
    matches!(level, "linear" | "multipath" | "raid0")
        || !(text_version.starts_with('/') || text_version.starts_with('-'))
        || safe_mode == 0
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
    if command.is_flag("--scan") && command.devices.is_empty() {
        // 上游 misc_scan(Waitclean)（mdadm.c:1784）：对 /proc/mdstat 里的每个阵列
        // 跑一次 WaitClean，退出码是各自的或。
        let mut code = 0;
        let mut stderr = String::new();
        for target in misc_scan_targets() {
            let array = match target {
                Ok(path) => path,
                Err(note) => {
                    stderr.push_str(&note);
                    continue;
                }
            };
            let name = md_name(&array).unwrap_or_default();
            if !Path::new(&md_sysfs(&name)).exists() {
                continue;
            }
            match wait_one(command, &array) {
                Ok(0) => {}
                Ok(_) => code = 1,
                Err(error) => {
                    code = 1;
                    stderr.push_str(&scan_error_text(&error));
                }
            }
        }
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr,
            exit_code: code,
        });
    }
    let array = raw_array_path(command)?;
    let code = wait_one(command, &array)?;
    Ok(CommandOutput {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: code,
    })
}

fn wait_one(command: &MdCommand, array: &Path) -> Result<i32> {
    // 上游两个 wait 入口第一步都是 stat_is_blkdev（util.c:709）：路径不存在或不是
    // 块设备时报错退 2，不进入等待循环。
    if let Some(error) = block_stat_error(array) {
        return Err(error);
    }
    // 是块设备但不是 md 阵列：Wait()（Monitor.c:1280）拿 devid2devnm 得到的 devnm 去
    // 查 mdstat，查不到就按 “无事可等” 静默退 1；WaitClean()（Monitor.c:1369）读不到
    // sysfs 属性时只在 verbose 下抱怨，直接退 0。
    if !is_md_array(array) {
        return Ok(if command.mode == Some(Mode::Wait) {
            1
        } else {
            0
        });
    }
    let name = md_name(array)?;
    let _file = open_block_readonly(array)?;
    if command.mode != Some(Mode::Wait) {
        // WaitClean()（Monitor.c:1351-1441）在真正等之前有三条“归 0”规则：level 是
        // linear/multipath/raid0（safemode 对它们无意义）、!is_subarray(text_version)
        // （mdadm.h:1831，首字符必须是 '/' 或 '-'，sysfs.c:155-163 把 internal 元数据原样
        // 存成 “1.2”）、safemode_delay==0。内部元数据的收尾 clean 由内核自己写回，所以对
        // 1.x 阵列 --wait-clean 是立即退 0 的 no-op，哪怕正跑着 resync；只有 external 子
        // 阵列（“external:/dev/md127_0”）才会落到后面的等待分支。
        let version = read_sysfs(&name, "metadata_version").unwrap_or_default();
        let text_version = version.strip_prefix("external:").unwrap_or(&version);
        let level = read_sysfs(&name, "level").unwrap_or_default();
        let safe_mode = read_sysfs(&name, "safemode")
            .and_then(|value| value.trim().parse::<i32>().ok())
            .unwrap_or(0);
        if wait_clean_is_noop(level.trim(), text_version, safe_mode) {
            return Ok(0);
        }
        // 剩下的只有 external 子阵列：上游等 array_state 落到 clean 再 ping monitor 收尾，
        // 本实现不跑 monitor，只把“等 clean”这一段用同步空闲等价代替。
        return Ok(i32::from(
            wait_for_idle(&name, Duration::from_millis(50)).is_err(),
        ));
    }
    let idle = |action: &str| matches!(action, "idle" | "none");
    let initial = read_sysfs(&name, "sync_action").unwrap_or_else(|| "idle".into());
    if idle(&initial) {
        // 上游两个 wait 入口对空闲阵列都不睡固定窗口：Wait()（Monitor.c:1279）只补读
        // 一次 sync_action 覆盖“flag 位还没落到 mdstat”的毫秒级空窗，然后按“无事可等”退 1；
        // 候选此前统一先睡 4×50ms，VM 实测空闲 --wait 207ms / 上游 3ms。
        let confirm = read_sysfs(&name, "sync_action").unwrap_or_else(|| "idle".into());
        if idle(&confirm) {
            return Ok(1);
        }
    }
    wait_for_idle(&name, Duration::from_millis(50))?;
    Ok(0)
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
    let array = raw_array_path(command)?;
    // 上游 SetAction()（mdadm.c:1973-1986）：open 失败给 “Couldn't open %s: %s”，
    // sysfs_init 失败给 “%s is no an md array”（上游原文如此），两者退 1。
    if let Some(error) = md_device_error(&array, "Couldn't open", "is no an md array") {
        return Err(error);
    }
    let name = md_name(&array)?;
    let requested = command
        .option("--action")
        .ok_or_else(|| RaidError::Validation("--action 缺少值".into()))?;
    let action = match requested {
        "check" => "check",
        "repair" => "repair",
        // mdadm.c:985-996 只认 idle/frozen/check/repair：idle 就是中止当前同步，frozen 那么
        // 直接写同名属性。abort 是候选旧有的扩展叫法，上游会当非法值 exit 2。
        "idle" => "idle",
        "frozen" => "frozen",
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
        let path = PathBuf::from(value);
        // 上游 zero-superblock 用普通 O_RDWR 打开（无 O_EXCL）：成员可能仍被
        // dm/loop holder（kpartx 分区映射）引用，VM 实测上游此时照样擦除成功；
        // 排他打开会把这种场景误报成 EBUSY。
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            // Kill.c:50-55：打不开设备是 “Couldn't open %s for write - not zeroing”
            // 并返 2（misc_list 的 `rv &= ~4` 不会抹掉它），-q 下文案静默但仍退 2。
            Err(_) if verbosity(command) < 0 => {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: String::new(),
                })
            }
            Err(_) => {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: Couldn't open {} for write - not zeroing\n",
                        path.display()
                    ),
                })
            }
        };
        // Kill.c:57-64 的 guess_super(fd) 只是“探测不到超级块”，不是错误：字符设备
        // 走 util.c get_dev_size(devname=NULL) 静默失败，VM 实测上游对 /dev/null 只打
        // “Unrecognised md component device” 然后退 0；普通文件按 st_size 计扇区数。
        let sectors = match block_size_sectors(&file) {
            Ok(sectors) => Some(sectors),
            Err(_) => file
                .metadata()
                .ok()
                .filter(|metadata| metadata.is_file())
                .map(|metadata| metadata.len() / 512),
        };
        // 上游按 guess_super_type 选中的那个 supertype 调 store_super：1.x 擦 super_offset
        // 处的 4KiB，0.90 擦 MD_NEW_SIZE_SECTORS 处的 4KiB（super0.c:899-907）。
        let target = sectors.and_then(|sectors| {
            match Superblock::scan(&file, sectors, false) {
                Ok(Some(superblock)) => return Some(superblock.super_offset),
                Ok(None) => {}
                // max_dev 越界这类“认得出魔数但解析不了”的盘，上游 load_super1 同样
                // 会返错；非 --force 时什么都不写，这里按无超级块处理。
                Err(_) if !command.is_flag("--force") => return None,
                Err(_) => {}
            }
            Super0::scan(&file, sectors, false)
                .ok()
                .flatten()
                .and_then(|_| Super0::super_offset_sectors(sectors))
        });
        match target {
            Some(super_offset) => {
                if let Err(error) = Superblock::zero_from_file(&file, super_offset) {
                    // Kill.c:73-77：写失败是 pr_err + 返 1，不是候选的通用 I/O 错误。
                    let text = match &error {
                        RaidError::Io(io) => os_error_text(io),
                        other => other.to_string(),
                    };
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: format!(
                            "{}mdadm: Could not zero superblock on {}: {}\n",
                            notes.concat(),
                            path.display(),
                            text
                        ),
                    });
                }
            }
            None => {
                // Kill.c:60-62 走 pr_err，前缀是 mdadm 而不是候选二进制名。--force 在上游
                // 只放宽 O_EXCL（Kill.c:47-48），无超级块时照样一个字节都不写。
                if verbosity(command) >= 0 {
                    notes.push(format!(
                        "mdadm: Unrecognised md component device - {}\n",
                        path.display()
                    ));
                }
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
        // Grow.c:828-830 同样忽略这次清 read-auto 的失败。
        let _ = write_sysfs(name, "array_state", "clean");
    }
    // sysfs.c:905-916 `sysfs_freeze_array()`：写 frozen 失败（linear 这类没有
    // pers->sync_request 的阵列、不支持 frozen 的老内核）只算“冻不上”，返回 0
    // 让 Grow.c:1973 继续跑；只有 freeze() 返回负值（sysfs 读不到、容器冻不上）
    // 才退 1。候选把写失败当错误会把 linear 的所有 --grow 卡在解冻前：VM g137c s6
    // 两侧真值——上游 linear `--grow --size 32M` 照样走到容量段并报 Cannot set
    // device size ...: Invalid argument。
    let _ = write_sysfs(name, "sync_action", "frozen");
    Ok(())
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

/// 上游 `compute_backup_blocks()`（Grow.c:1207）的原始结果：新旧条带大小的最小公倍数，
/// 单位是 512 字节扇区。`update_cache_size()` 只拿这个值算 stripe cache 需求。
fn reshape_lcm_backup_blocks(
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
    u64::from(current_chunk)
        .checked_mul(u64::from(target_chunk))?
        .checked_mul(u64::from(before_data))?
        .checked_mul(u64::from(after_data))?
        .checked_div(divisor)
}

/// 内置 monitor 的 critical section 尺寸：在上游 LCM 基础上把同 data_disks 的级别变化
/// 放大到能盖住阵列的 1/32，以减少 suspend 轮次；这个放大值不应用于 stripe cache 换算。
fn reshape_backup_blocks(
    component_sectors: u64,
    current_chunk: u32,
    target_chunk: u32,
    before_data: u32,
    after_data: u32,
) -> Option<u64> {
    let mut blocks =
        reshape_lcm_backup_blocks(current_chunk, target_chunk, before_data, after_data)?;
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

// 上游 mdadm.c:451-465 的 --array-size：先 strcmp “max”，否则 util.c:351 parse_size()
// 取扇区数（0 与 INVALID_SECTORS 都是 “invalid array size” 退 2），Grow.c:1736 再 /2
// 成 KiB 写进 sysfs array_size；max 则是内核的 "default"。
fn parse_array_size(value: &str) -> Result<String> {
    if value == "max" {
        return Ok("default".to_string());
    }
    let sectors = parse_size_sectors(value, "array size")?;
    if sectors == 0 {
        return Err(invalid_size_error("array size", value));
    }
    Ok((sectors >> 1).to_string())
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

/// 上游 sysfs_set_num_signed(mdi, NULL, "bitmap/location")：把位图偏移交给内核装载。
/// 失败时上游只报 “failed to set internal bitmap.”（EBUSY 再多一行提示），所以这里
/// 必须拿到原始 errno 才能复刻文案，不能借用 write_sysfs 已经格式化过的错误。
fn set_bitmap_location(name: &str, offset: i32) -> std::io::Result<()> {
    fs::write(md_sysfs(name).join("bitmap/location"), offset.to_string())
}

/// 上游 Grow.c:275 Grow_addbitmap()：--grow --bitmap=internal|none。
/// 添加时逐块在役盘只写位图区、不重写超级块（上游同样只调 write_bitmap），
/// bitmap_offset/feature_map 由内核随后的 super_1_sync 落盘；位图位置用 sysfs 的
/// bitmap/location 告诉内核，老内核没有该属性时退化成 SET_ARRAY_INFO 置 BITMAP_PRESENT
/// （此时位置取内核的 bitmap_info.default_offset）。摘除位图时用 SET_ARRAY_INFO 清掉
/// BITMAP_PRESENT，内核销毁位图并重写超级块。clustered 与外部位图文件在 cli 层已经
/// 明确拒绝，这里只需要处理 internal/none。
fn grow_bitmap(
    array: &Path,
    name: &str,
    file: &File,
    command: &MdCommand,
    members: &[KernelMember],
) -> Result<CommandOutput> {
    let none = command
        .option("--bitmap")
        .is_some_and(|value| value == "none");
    let devname = array.display();
    // Grow.c:303：GET_BITMAP_FILE 只区分“有外部位图路径”与没有。路径非空时 --bitmap=none
    // 就是 SET_BITMAP_FILE(-1) 摘除，其它取值一律报 already has a bitmap。
    if let Some(existing) = bitmap_file(file) {
        if none {
            if set_bitmap_file(file, -1).is_err() {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: format!("mdadm: failed to remove bitmap {existing}\n"),
                });
            }
            return Ok(CommandOutput::success(String::new()));
        }
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: {devname} already has a bitmap ({existing})\n"),
        });
    }
    let info = get_array_info(file)?;
    if info.state & SB_BITMAP_PRESENT != 0 {
        if !none {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: bitmap already present on {devname}\n"),
            });
        }
        let clustered = info.state & SB_CLUSTERED != 0;
        let mut next = info;
        next.state &= !SB_BITMAP_PRESENT;
        if set_array_info_full(file, next).is_err() {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!(
                    "mdadm: failed to remove {}bitmap.\n",
                    if clustered { "clustered " } else { "internal " }
                ),
            });
        }
        return Ok(CommandOutput::success(String::new()));
    }
    if none {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: no bitmap found on {devname}\n"),
        });
    }
    if info.level <= 0 {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: Bitmaps not meaningful with level {}\n",
                level_name(info.level)
            ),
        });
    }
    // Grow.c:353：位图覆盖面是内核报的 per-device size（KiB）折算成扇区。该字段只有
    // 32 位，阵列超过 1PiB 时上游改用 component_size（同样 KiB，x2 变扇区）。
    let mut bitmap_size = if info.size > 0 && info.size != i32::MAX {
        (info.size as u64) * 2
    } else {
        read_sysfs(name, "component_size")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0)
            * 2
    };
    if bitmap_size == 0 {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: Cannot reliably determine size of array to create bitmap - sorry.\n"
                .into(),
        });
    }
    // Grow.c:370：raid10 的位图要覆盖阵列总容量，即分量 x 盘数 / 副本数。
    if info.level == 10 {
        let layout = info.layout as u32;
        let ncopies = u64::from(layout & 255) * u64::from((layout >> 8) & 255);
        if ncopies != 0 {
            bitmap_size = bitmap_size.saturating_mul(info.raid_disks as u64) / ncopies;
        }
    }
    // Grow.c:389：PPL 与位图互斥，一致性策略只能从 sysfs 读；该判定位于
    // internal/external 分支之前，两种位图都受约束。
    if read_sysfs(name, "consistency_policy").is_some_and(|policy| policy.trim() == "ppl") {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: Cannot add bitmap to array with PPL\n".into(),
        });
    }
    let write_behind = command
        .option("--write-behind")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    // mdadm.c:1635：--grow 没给 --delay 时位图回写间隔取 DEFAULT_BITMAP_DELAY=5 秒。
    let delay = command
        .option("--delay")
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_BITMAP_DELAY);
    let mut chunk = command
        .option("--bitmap-chunk")
        .map(|value| parse_size_sectors(value, "bitmap chunksize"))
        .transpose()?
        .map(|sectors| sectors as u32 * 512);
    // Grow.c:497+：取值不是 internal/clustered 就一律当外部位图文件处理。CreateBitmap
    // 需要的 UUID 靠逐个成员盘 load_super 得到（上游 500-520），一个都读不出来就报
    // cannot find UUID for array!，不能拿内核 sysfs 的 array_uuid 代替：st 是
    // super_by_fd() 选好的 supertype，0.90 走 load_super0 + uuid_from_super0
    //（super0.c:397-405，四个字的 LE 字节）。
    let bitmap_value = command.option("--bitmap").unwrap_or_default();
    if bitmap_value != "internal" {
        let uuid = members
            .iter()
            .filter(|member| member.disk.state & DISK_REMOVED == 0)
            .filter_map(|member| {
                let path = member.path.as_ref().filter(|path| path.exists())?;
                let member_file = open_block(path, false).ok()?;
                if let Ok(superblock) = Superblock::read_from_file(&member_file, path) {
                    return Some(superblock.array_uuid);
                }
                // Grow.c:1160 的 load_super 不校校验和，UUID 只取自盘上字段；把它
                // 交给内核 SET_BITMAP_FILE 时才是内核比对 csum 的地方（g90 G3/G4）。
                Super0::read_optional_from_file(&member_file)
                    .ok()
                    .flatten()
                    .map(|super0| super0.uuid_bytes())
            })
            .next();
        let Some(uuid) = uuid else {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: cannot find UUID for array!\n".into(),
            });
        };
        return attach_bitmap_file(
            file,
            Path::new(bitmap_value),
            command.is_flag("--force"),
            false,
            Some(uuid),
            chunk,
            delay,
            write_behind,
            bitmap_size,
            &devname.to_string(),
        )
        .map(|()| CommandOutput::success(String::new()));
    }
    // Grow.c:411：内核支持 bitmap/location 才允许自选位图位置，否则只能贴在超级块后 1KiB。
    let offset_setable = read_sysfs(name, "bitmap/location").is_some();
    // Grow.c:408 的空指针门只对 DDF/imsm 这类没注册 add_internal_bitmap 的格式成立，
    // super0.c:1368 明确有 `.add_internal_bitmap = add_internal_bitmap0`，0.90 一样
    // 能加内部位图（VM g48 实测 REF exit=0、bitmap/location 变成 +8）。
    if info.major_version == 0 {
        return grow_bitmap_internal0(
            file,
            name,
            info,
            members,
            offset_setable,
            chunk,
            delay,
            write_behind,
            bitmap_size,
        );
    }
    let mut bitmap_offset = None;
    for member in members
        .iter()
        .filter(|member| member.disk.state & DISK_SYNC != 0)
    {
        // 上游 map_dev()/dev_open() 失败的盘都是直接 continue，不给任何提示。
        let Some(path) = member.path.as_ref().filter(|path| path.exists()) else {
            continue;
        };
        let Ok(member_file) = open_block(path, false) else {
            continue;
        };
        let mut superblock = match Superblock::read_from_file(&member_file, path) {
            Ok(superblock) => superblock,
            Err(_) => {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: "mdadm: failed to load super-block.\n".into(),
                })
            }
        };
        let bytes = superblock
            .add_internal_bitmap(
                chunk,
                delay,
                write_behind,
                bitmap_size,
                offset_setable,
                BITMAP_MAJOR_HI,
            )
            .map_err(|_| bitmap_grow_error())?;
        // 上游把算出的 chunk 写回 s->bitmap_chunk，后续盘按同一个 chunk 再算一遍。
        chunk = Some(u32::from_le_bytes(bytes[52..56].try_into().unwrap()));
        bitmap_offset = Some(superblock.bitmap_offset);
        write_bitmap_area(&member_file, superblock.internal_bitmap_position(), &bytes)?;
    }
    let Some(bitmap_offset) = bitmap_offset.filter(|_| offset_setable) else {
        // 没有可用成员盘时不能凭空告诉内核位图在哪；老内核的 SET_ARRAY_INFO 退化
        // 路径同样要求超级块已被改写，这里统一按上游的失败文案退出。
        if bitmap_offset.is_none() {
            return Err(bitmap_grow_error());
        }
        set_bitmap_present(file, info)?;
        return Ok(CommandOutput::success(String::new()));
    };
    set_internal_bitmap_location(name, bitmap_offset)?;
    Ok(CommandOutput::success(String::new()))
}

/// 老内核没有 sysfs `bitmap/location` 时的退化路径（Grow.c:471-475）：位图区已经
/// 落盘，再用 SET_ARRAY_INFO 把 MD_SB_BITMAP_PRESENT 告诉内核，位置取内核自己的
/// bitmap_info.default_offset。
fn set_bitmap_present(file: &File, info: ArrayInfo) -> Result<()> {
    let mut next = info;
    next.state |= SB_BITMAP_PRESENT;
    set_array_info_full(file, next).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    Ok(())
}

/// Grow.c:462-482：位图已落盘后把位置写进 sysfs。数组正在 resync/reshape 时内核
/// 返回 EBUSY，上游先补一句原因再报失败。
fn set_internal_bitmap_location(name: &str, bitmap_offset: i32) -> Result<()> {
    if let Err(error) = set_bitmap_location(name, bitmap_offset) {
        let busy = error.raw_os_error() == Some(libc::EBUSY);
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "{}mdadm: failed to set internal bitmap.\n",
                if busy {
                    "mdadm: Cannot add bitmap while array is resyncing or reshaping etc.\n"
                } else {
                    ""
                }
            ),
        });
    }
    Ok(())
}

/// 0.90 的 --grow --bitmap=internal（Grow.c:417-476 + add_internal_bitmap0
/// super0.c:1148-1196）：位图固定在尾部 4KiB 超级块之后、最大 60KiB，add_internal_bitmap0
/// 会把 MD_SB_BITMAP_PRESENT 写进 state 并刷新校验和，所以每台盘都要重写超级块
/// （1.x 的 add_internal_bitmap1 不动超级块，Grow 只 write_bitmap）。offset_setable
/// 在这条路径上只影响后面通知内核的方式：getinfo_super0（super0.c:435）交回的
/// bitmap_offset 恒为 8，与内核 super_90_load 用的 default_offset 同一个值。
fn grow_bitmap_internal0(
    file: &File,
    name: &str,
    info: ArrayInfo,
    members: &[KernelMember],
    offset_setable: bool,
    mut chunk: Option<u32>,
    delay: u32,
    write_behind: u32,
    bitmap_size: u64,
) -> Result<CommandOutput> {
    let mut written = false;
    for member in members
        .iter()
        .filter(|member| member.disk.state & DISK_SYNC != 0)
    {
        // 上游 map_dev()/dev_open() 失败的盘都是直接 continue，不给任何提示。
        let Some(path) = member.path.as_ref().filter(|path| path.exists()) else {
            continue;
        };
        let Ok(member_file) = open_block(path, false) else {
            continue;
        };
        // load_super0 不比超级块校验和（super0.c:1055-1069），坏了 csum 的盘照样
        // 读得出几何，位图会继续往下算（g90 G1/G2 上游 exit=0）。
        let Some(mut super0) = Super0::read_optional_from_file(&member_file).ok().flatten() else {
            // Grow.c:441-454：load_super 失败只有这一句，chunk 越界才走
            // “failed to create internal bitmap - chunksize problem.”。
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: failed to load super-block.\n".into(),
            });
        };
        let bytes = super0
            .add_internal_bitmap0(chunk, delay, write_behind, bitmap_size, BITMAP_MAJOR_HI)
            .map_err(|_| bitmap_grow_error())?;
        // 上游把算出的 chunk 写回 s->bitmap_chunk，后续盘按同一个 chunk 再算一遍。
        chunk = Some(u32::from_le_bytes(bytes[52..56].try_into().unwrap()));
        let sectors = block_size_sectors(&member_file).map_err(|_| bitmap_grow_error())?;
        super0
            .write_to_file(&member_file, sectors, &bytes)
            .map_err(|_| bitmap_grow_error())?;
        written = true;
    }
    if !written {
        return Err(bitmap_grow_error());
    }
    if !offset_setable {
        set_bitmap_present(file, info)?;
        return Ok(CommandOutput::success(String::new()));
    }
    set_internal_bitmap_location(name, SUPER0_BITMAP_SECTORS)?;
    Ok(CommandOutput::success(String::new()))
}

/// 上游 mdadm.c:1617-1628：只给 --add（不给 --raid-devices/--level）的 --grow 逐个设备
/// 调 Grow_Add_device，任何一块失败就把该返回值当退出码。这条路径只对 level == -1 的
/// linear 阵列有效，其它级别一律 “can only add devices to linear arrays”。
fn grow_add_devices(
    name: &str,
    file: &File,
    command: &MdCommand,
    info: &ArrayInfo,
) -> Result<CommandOutput> {
    if info.level != LEVEL_LINEAR {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: can only add devices to linear arrays\n".into(),
        });
    }
    for value in command.member_devices() {
        grow_add_linear_device(name, file, &device_path(value))?;
    }
    // 上游成功时一个字都不输出（VM g136 U9 两侧真值：只有 rc=0，新盘直接 active sync）。
    Ok(CommandOutput {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: 0,
    })
}

/// super1.c:1300-1307：UOPT_SPEC_LINEAR_GROW_NEW 用的槽位是 dev_roles 里第一个
/// `>= MD_DISK_ROLE_FAULTY` 的位置，找不到就落到 max_dev（上游随后 `i != info->disk.number`
/// 即退 -2）。
fn linear_first_free_slot(roles: &[u16], max_dev: u32) -> usize {
    roles
        .iter()
        .take(max_dev as usize)
        .position(|role| *role >= ROLE_FAULTY)
        .unwrap_or(max_dev as usize)
}

/// super1.c:1318-1333：新盘 data_size 按自己读到的容量算。super_offset 在 data_offset 之前
/// （1.1/1.2）只把差值给 data_size；写在盘尾的（1.0）先把超级块位置挪到盘尾并 4KiB 对齐
/// （`ds -= 16; ds &= ~7`），再取差值。
fn linear_new_data_geometry(super_offset: u64, data_offset: u64, sectors: u64) -> (u64, u64) {
    if super_offset < data_offset {
        (super_offset, sectors.saturating_sub(data_offset))
    } else {
        let moved = sectors.saturating_sub(16) & !7u64;
        (moved, moved.saturating_sub(data_offset))
    }
}

/// Grow.c:98-272 Grow_Add_device。模板是成员确认循环里最后载入的那份超级块
/// （Grow.c:147-183 退出循环时 st->sb 停在 number == raid_disks-1 的槽位那台），新盘只
/// 接受 UOPT_SPEC_LINEAR_GROW_NEW 的四处改动（super1.c:1292-1335）：dev_number、随机
/// device_uuid、dev_roles[i] = raid_disk、按新盘容量重算 data_size；raid_disks 保持旧值，
/// 抬盘数交给内核的 md_add_disk，全程不调 SET_ARRAY_INFO。
/// 随后的回写循环取的是 `info.disk.number`，而它在整个循环里都还是新盘的号码 nd
/// （Grow.c:218-268 只刷新了局部变量 disk），所以每台成员改的是 raid_disks = nd+1 与
/// dev_roles[nd] = nd（super1.c:1337-1350）。
fn grow_add_linear_device(name: &str, file: &File, newdev: &Path) -> Result<()> {
    let info = get_array_info(file)?;
    let members = kernel_members(file, name);
    // Grow.c:128-133：super_by_fd 拿不到身份超级块时按 major_version 报一句就退。
    let mut template = array_base_superblock(&members).map_err(|_| RaidError::Command {
        code: 1,
        stderr: format!(
            "mdadm: cannot handle arrays with superblock version {}\n",
            info.major_version
        ),
    })?;
    // Grow.c:142-152：新盘 O_RDWR|O_EXCL 打开，失败只有 cannot open 一句。
    let target = open_block(newdev, true).map_err(|_| RaidError::Command {
        code: 1,
        stderr: format!("mdadm: cannot open {}\n", newdev.display()),
    })?;
    let numbers = DeviceNumber::from_path(newdev)?;
    let sectors = block_size_sectors(&target)?;
    // Grow.c:154-183：先把每个已用槽位的超级块读一遍，任何一台读不出来就一块盘都不动；
    // 循环结束时模板停在最后一个槽位那台，新盘的 dev_number 也以它为准。
    for number in 0..info.raid_disks.max(0) {
        let disk = get_disk_info(file, number).map_err(|_| RaidError::Command {
            code: 1,
            stderr: format!("mdadm: cannot get device detail for device {number}\n"),
        })?;
        let path = if disk.major == 0 && disk.minor == 0 {
            None
        } else {
            block_dev_path(disk.major, disk.minor)
        }
        .ok_or_else(|| RaidError::Command {
            code: 1,
            stderr: format!("mdadm: cannot find device file for device {number}\n"),
        })?;
        let member_file = open_block(Path::new(&path), false).map_err(|_| RaidError::Command {
            code: 1,
            stderr: format!("mdadm: cannot open device file {path}\n"),
        })?;
        template = Superblock::read_optional_from_direct_file(&member_file)
            .ok()
            .flatten()
            .ok_or_else(|| RaidError::Command {
                code: 1,
                stderr: format!("mdadm: cannot find super block on {path}\n"),
            })?;
    }
    // super1.c:1300-1307：新槽号必须正好是模板里第一个空槽（dev_roles >= FAULTY），
    // 否则 update_super1 退 -2，上层报 Preparing new metadata failed。
    let nd = info.raid_disks.max(0) as usize;
    let slot = linear_first_free_slot(&template.roles, template.max_dev);
    if slot != nd {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: Preparing new metadata failed on {}\n",
                newdev.display()
            ),
        });
    }
    if template.max_dev as usize == nd {
        // super1.c:1313-1314：槽位号顶到 max_dev 时把它抬 1。
        template.max_dev = nd as u32 + 1;
        template.roles.resize(template.max_dev as usize, ROLE_SPARE);
    }
    template.dev_number = nd as u32;
    template.device_uuid = *uuid::Uuid::new_v4().as_bytes();
    // info.disk.raid_disk == d（Grow.c:185-190）。
    template.roles[nd] = nd as u16;
    // super1.c:1318-1333：按新盘实际容量重算 data_size。1.2 的 super_offset 在
    // data_offset 之前，走第一条分支；超级块写在盘尾的（1.0 之类）才把 super_offset 挪到
    // 末尾按 4KiB 对齐。
    let (moved_super, data_size) =
        linear_new_data_geometry(template.super_offset, template.data_offset, sectors);
    template.super_offset = moved_super;
    template.data_size = data_size;
    // 上游在这里不重算 events：新盘沿用模板那份超级块的事件数（VM g136 U9 两侧真值）。
    template.refresh_checksum();
    // Grow.c:200-206：store_super 失败只报 Cannot store new superblock，且没有回滚。
    template
        .write_to_file(&target)
        .map_err(|_| RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: Cannot store new superblock on {}\n",
                newdev.display()
            ),
        })?;
    drop(target);
    let disk = KernelDiskInfo {
        number: nd as i32,
        major: numbers.major as i32,
        minor: numbers.minor as i32,
        raid_disk: nd as i32,
        state: DISK_ACTIVE | DISK_SYNC,
    };
    // Grow.c:212-216：ADD_NEW_DISK 失败时新盘上的超级块留着不管。
    if add_new_disk_error(file, disk).is_err() {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: Cannot add new disk to this array\n".into(),
        });
    }
    // Grow.c:217-268：重新读一次阵列信息，逐台回写 raid_disks = nd+1 与 dev_roles[nd] = nd
    // （新盘自己也在这轮里被重写一次）。
    let after = get_array_info(file)?;
    for number in 0..after.raid_disks.max(0) {
        let disk = get_disk_info(file, number).map_err(|_| RaidError::Command {
            code: 1,
            stderr: format!("mdadm: cannot get device detail for device {number}\n"),
        })?;
        let path = if disk.major == 0 && disk.minor == 0 {
            None
        } else {
            block_dev_path(disk.major, disk.minor)
        }
        .ok_or_else(|| RaidError::Command {
            code: 1,
            stderr: format!("mdadm: cannot find device file for device {number}\n"),
        })?;
        let member_file = open_block(Path::new(&path), false).map_err(|_| RaidError::Command {
            code: 1,
            stderr: format!("mdadm: cannot open device file {path}\n"),
        })?;
        let mut member = Superblock::read_optional_from_direct_file(&member_file)
            .ok()
            .flatten()
            .ok_or_else(|| RaidError::Command {
                code: 1,
                stderr: format!("mdadm: cannot find super block on {path}\n"),
            })?;
        if member.max_dev as usize == nd {
            member.max_dev = nd as u32 + 1;
            member.roles.resize(member.max_dev as usize, ROLE_SPARE);
        } else if (member.max_dev as usize) < nd {
            // super1.c:1341-1344：i > max 直接 -2。
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: Updating metadata failed on {path}\n"),
            });
        }
        member.raid_disks = (nd + 1) as u32;
        member.roles[nd] = nd as u16;
        member.refresh_checksum();
        member
            .write_to_file(&member_file)
            .map_err(|_| RaidError::Command {
                code: 1,
                stderr: format!("mdadm: Cannot store new superblock on {path}\n"),
            })?;
    }
    Ok(())
}

/// Grow.c:1952-1956 的两句：`Need %d spare%s …` 的复数只看缺口（`== 1 ? "" : "s"`），
/// 第二行是七个空格缩进的 `Use --force to over-ride this check.`，且整段是 pr_err
/// （stderr）。VM g136 U2/U6 两侧真值：need=1/have=0 与 need=2/have=1 只差 spare/spares。
fn grow_spare_shortfall(need: u32, have: usize) -> String {
    format!(
        "mdadm: Need {need} spare{} to avoid degraded array, and only have {have}.\n       Use --force to over-ride this check.\n",
        if need == 1 { "" } else { "s" }
    )
}

/// Grow.c:1285-1292 analyse_change 的级别 switch：有 case 的只有 LEVEL_LINEAR(-1)、
/// 0、1、4、5、6、10，其余级别（MULTIPATH/FAULTY/容器）走 default 的
/// “No reshape is possibly for this RAID level”。LINEAR 只支持 --add：给了
/// --raid-disks（delta_disks != UnSet）报“setting --raid-disks is not needed”，没给
/// 却仍然走到重塑路径时报“other --grow options are not meaningful”。
fn grow_analyse_problem(level: i32, raiddisks_set: bool) -> Option<&'static str> {
    match level {
        LEVEL_LINEAR => Some(if raiddisks_set {
            "Only --add is supported for LINEAR, setting --raid-disks is not needed"
        } else {
            "Only --add is supported for LINEAR, other --grow options are not meaningful"
        }),
        0 | 1 | 4 | 5 | 6 | 10 => None,
        _ => Some("No reshape is possibly for this RAID level"),
    }
}

fn grow(command: &MdCommand) -> Result<CommandOutput> {
    let array = raw_array_path(command)?;
    // 上游 mdadm.c:1293 对 GROW 与 MANAGE 同样先 open_mddev(devname, 1)，失败退 1。
    if let Some(error) = md_open_error(&array) {
        return Err(error);
    }
    // mdadm.c:1320-1327 的 “'1' is an unusual number of drives” 门就排在这次
    // open_mddev() 之后，所以只能在这里补。
    command.reject_unusual_drives()?;
    // mdadm.c:1361-1364：open_mddev(1293)/集群门(1346) 之后、euid 门(1366) 之前的
    // 最后一道选项检查：--backup-file 与 --data-offset（s.data_offset 已不是
    // INVALID_SECTORS）不能同用，exit 2。候选的 super-user 门在 cli 层，所以只有
    // root 轮能真正跑到这一支。
    if command.option("--backup-file").is_some()
        && command
            .option("--data-offset")
            .filter(|value| *value != "variable")
            .is_some()
    {
        return Err(RaidError::Command {
            code: 2,
            stderr: "mdadm: --backup-file and --data-offset are incompatible\n".into(),
        });
    }
    let name = md_name(&array)?;
    let _lock = ArrayLock::acquire(&array, "grow")?;
    let file = open_block(&array, false)?;
    let info = get_array_info(&file)?;
    // 上游 mdadm.c:1584 起的分派顺序：--array-size 先无条件施加（与 raiddisks/level
    // 互斥），再轮到 --add / --bitmap / reshape / --continue。
    let mut additions = command.member_devices();
    // 上游 devs_found 统计的是命令行上所有位置参数，阵列名自己也算一个
    // （mdadm.c:361），所以“只加一块盘”时 devs_found 已经是 2。
    let devs_found = additions.len() + 1;
    let raiddisks_set = command.option("--raid-devices").is_some();
    let level_set = command.option("--level").is_some();
    let bitmap_set = command.option("--bitmap").is_some();
    let chunk_set = command.option("--chunk").is_some();
    let layout_set = command.option("--layout").is_some();
    // mdadm.c:466-481 的 “variable” 只有 CREATE 认（VARIABLE_OFFSET 哨兵），grow 里
    // 等价于没给，不能拿它去触发 Grow.c:1877 的 data-offset 门。
    let data_offset_set = command
        .option("--data-offset")
        .is_some_and(|value| value != "variable");
    // mdadm.c:1640 的分派判据是 s.size > 0，所以 `--size 0` 与没给等价。
    let size_is_max = command.option("--size").is_some_and(|value| value == "max");
    let size_kb = if size_is_max {
        None
    } else {
        command
            .option("--size")
            .filter(|value| *value != "0")
            .map(|value| parse_size_sectors(value, "size").map(|sectors| sectors / 2))
            .transpose()?
    };
    let size_set = size_is_max || size_kb.is_some();
    let geometry_change = size_set || chunk_set || layout_set;
    if let Some(value) = command.option("--array-size") {
        if raiddisks_set || level_set {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: cannot change array size in same operation as changing raiddisks or level.\n    Change size first, then check that data is still intact.\n".into(),
            });
        }
        grow_array_size(&name, value)?;
    }
    if devs_found > 1 && !raiddisks_set && !level_set {
        // 上游把这种组合当成纯 --add（mdadm.c:1617）：位图或别的几何变更一起给就
        // 直接拒绝，否则逐个 Grow_Add_device，而后者只服务 linear 阵列。
        if bitmap_set || geometry_change {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: --add cannot be used with other geometry changes in --grow mode\n"
                    .into(),
            });
        }
        return grow_add_devices(&name, &file, command, &info);
    }
    if bitmap_set {
        if geometry_change || raiddisks_set || devs_found > 1 {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: --bitmap changes cannot be used with other geometry changes in --grow mode\n"
                    .into(),
            });
        }
        let members = kernel_members(&file, &name);
        return grow_bitmap(&array, &name, &file, command, &members);
    }
    // 上游 mdadm.c:1633：--continue 抢在几何分派之前被接走，后面的 reshape 门都轮不到。
    if command.is_flag("--continue") {
        return grow_continue(&array, &name, command);
    }
    // 上游 mdadm.c:1640-1647：size/raiddisks/layout/chunk/level/data-offset 一个都没被
    // 赋值时根本不进 Grow_reshape，只在 --array-size 也没给过的情况下提示一句
    // “no changes to --grow”（退出码仍是 0）。这与 Grow.c:2171 的 “no change requested”
    // 是两条不同文案，候选先前合成了一条（VM g136 T2/T3/T4 两侧真值）。
    if !(size_set || raiddisks_set || layout_set || chunk_set || level_set || data_offset_set) {
        let stderr = if command.option("--array-size").is_some() {
            String::new()
        } else {
            "mdadm: no changes to --grow\n".into()
        };
        return Ok(CommandOutput {
            stdout: String::new(),
            stderr,
            exit_code: 0,
        });
    }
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
    // Grow.c:2237-2302 的 --layout 解析就在 Grow_reshape 入口，早于候选后面的“不支持
    // 在线塑造”判定：VM g39 实测 `--grow /dev/md9 --layout=far`（raid1）上游退 1 报
    // “layout not meaningful with this level”，不能先报候选自己的限制。
    let grow_layout = command
        .option("--layout")
        .map(|value| {
            parse_grow_layout(
                value,
                info.level,
                info.layout as u32,
                target_level,
                target_level != info.level,
            )
        })
        .transpose()?;
    // 上游 mdadm --grow 会把阵列里已有的 spare 算进目标盘数（先 --add 一块备用盘
    // 再 raid5→raid6 是最常见用法），这里用同一个口径放宽“必须显式给设备”的要求。
    let spares = reshape_usable_spares(&members);
    let level_change = target_level != info.level;
    // Grow.c:1285-1292 analyse_change 的级别段结论（LINEAR 只认 --add，没有 case 的
    // 级别一律 “No reshape is possibly”）。上游它在 reshape_array 里，排在容量段
    // （Grow.c:1985）之后，takeover 类校验（同一个 switch 里的 case 1/4/5/6/10）之前，
    // 所以本轮只要会被级别门拒掉，就不能提前去算 takeover 的目标盘数、也不能
    // 跑候选自己的形状门：VM g137b s7 两侧真值——linear `--grow --level raid1` 报的是
    // Only --add is supported for LINEAR, other --grow options are not meaningful。
    let level_problem = grow_analyse_problem(info.level, raiddisks_set);
    let target_disks = if let Some(value) = command.option("--raid-devices") {
        parse_count(Some(value), "--raid-devices")?
            .ok_or_else(|| RaidError::Validation("--raid-devices 必须为正整数".into()))?
    } else if level_change && level_problem.is_none() {
        takeover_target_disks(info.level, target_level, old_disks)?
    } else {
        old_disks.saturating_add(additions.len() as u32)
    };
    let shape_change = !level_change && (target_disks != old_disks || chunk_set || layout_set);
    // ---- Grow_reshape 入口处的上游门（Grow.c:1866-1956），全部排在任何变更之前 ----
    // Grow.c:1871-1875：--level 与 --chunk 同时给（哪怕 level 是同值）一律退 1。
    if level_set && chunk_set {
        return Err(RaidError::Command {
            code: 1,
            stderr:
                "mdadm: Cannot change array level in the same operation as changing chunk size.\n"
                    .into(),
        });
    }
    // Grow.c:1877-1881：只有 raid10/raid4/5/6 有 data_offset 语义，其余级别先退 1。
    if data_offset_set && !matches!(info.level, 10 | 4 | 5 | 6) {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: --grow --data-offset not yet supported\n".into(),
        });
    }
    // Grow.c:1883-1888（VM g136 T8 两侧真值：两行连在一起，第二行前置三个空格）。
    if size_set && (chunk_set || level_set || layout_set || raiddisks_set) {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: cannot change component size at the same time as other changes.\n   Change size first, then check data is intact before making other changes.\n".into(),
        });
    }
    // Grow.c:1890-1895：level > 1 才查，raid1 不受 chunk 与组件容量的大小关系约束。
    if info.level > 1 {
        if let Some(kib) = size_kb {
            if kib > 1 && (info.chunk_size.max(0) / 1024) as u64 > kib {
                return Err(RaidError::Command {
                    code: 1,
                    stderr: "mdadm: component size must be larger than chunk size.\n".into(),
                });
            }
        }
    }
    // Grow.c:1897 的 super_by_fd 在这里等价于取样本超级块，max_devs 门（1901-1903）紧跟
    // 其后：1.x 超级块里写死的 max_dev 就是上限，不是候选自己编的盘数。
    let base = array_base_superblock(&members)?;
    if raiddisks_set && target_disks > base.max_dev {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!(
                "mdadm: Cannot increase raid-disks on this array beyond {}\n",
                base.max_dev
            ),
        });
    }
    // Grow.c:1944-1956：抬盘数先算备用盘预算（命令行上的 --add 也计入），不够又没
    // 给 --force 就退 1，此时阵列还没有任何改动（VM g136 U2/U6 两侧真值）。
    if raiddisks_set && target_disks > old_disks {
        let have = info.spare_disks.max(0) as usize + additions.len();
        let need = (target_disks - old_disks) as usize;
        if have < need && !command.is_flag("--force") {
            return Err(RaidError::Command {
                code: 1,
                stderr: grow_spare_shortfall(need as u32, have),
            });
        }
    }
    // raid1 改盘数不需要重塑数据（Grow.c:1296-1312 只置 re->level，backup_blocks 为 0），
    // 所以减盘也允许走到 SET_ARRAY_INFO 让内核否决；上游没有“不能缩小”这道门。

    // Grow.c:2171-2181 的原判据：只看几何字段是否与现状相同，命令行上给了几块
    // --add 并不参与。命中时上游什么都不做（容量真改过的除外）直接以 0 退出，
    // 所以 VM g136 T4 里 `--raid-devices 2 --add <dev>` 的那块盘根本没进阵列。
    let chunk_same = !chunk_set
        || match parse_chunk(command.option("--chunk"), target_level) {
            Ok(sectors) => sectors == info.chunk_size_sectors(),
            Err(_) => false,
        };
    let geometry_matches_current = target_level == info.level
        && !layout_set
        && chunk_same
        && !data_offset_set
        && (!raiddisks_set || target_disks == old_disks);
    // 上游的 changed 标志只在容量那段（Grow.c:1985 起）置位，判据是
    // s.size == MAX_SIZE || s.size != array.size（array.size 单位 KiB）。
    let size_will_apply =
        size_set && (size_is_max || size_kb.is_none_or(|kib| kib != info.size.max(0) as u64));
    let (level_change, shape_change) = if geometry_matches_current {
        (false, false)
    } else {
        (level_change, shape_change)
    };
    if geometry_matches_current {
        if !size_will_apply {
            return Ok(CommandOutput {
                stdout: String::new(),
                stderr: if verbosity(command) >= 0 {
                    format!("mdadm: {}: no change requested\n", array.display())
                } else {
                    String::new()
                },
                exit_code: 0,
            });
        }
        // 容量生效时上游仍然 goto release，Grow.c:3226 的 Manage_subdevs 轮不到执行。
        additions.clear();
    }

    // Grow.c:1285-1341 analyse_change 的级别段，由 reshape_array 在进入任何实际变更
    // 之前调用（Grow.c:3065/3073），所以它必须排在上面的 no-change 门之后：VM g137
    // n4/n5 两侧真值——linear `--raid-devices <同值>` 先命中 no change requested 退 0，
    // 不同值才报 LINEAR 那两句。段内 chunk 判据（Grow.c:1257-1281）又排在级别 switch
    // 之前，VM g136 U4：raid1 `--raid-devices 3 --chunk 128` 只报 chunk 那一句。
    if chunk_set && !matches!(target_level, 0 | 4 | 5 | 6 | 10) {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: chunk size not meaningful for this level\n".into(),
        });
    }
    // LINEAR 只认 --add，其余级别在 Grow.c:1286 就是 default 的 “No reshape is
    // possibly”；候选原先自造的“不支持在线塑造 …… 不能减少 raid-devices”中文门必须删掉。
    // 唯一必须推后的情形是本轮真要改组件容量：上游 Grow.c:2123 在容量段失败时就
    // goto release，reshape_array 根本轮不到（VM g137b s6 两侧真值：linear --size 32M
    // 只有 Cannot set device size ...: Invalid argument）。
    if let Some(problem) = level_problem.filter(|_| !size_will_apply) {
        return Err(RaidError::Command {
            code: 1,
            stderr: format!("mdadm: {problem}\n"),
        });
    }

    // 上游 Grow.c:3229-3280 的 backup_blocks == 0 捷径：raid1 改盘数不需要备份也不需
    // 要重塑，因此不会创建备份文件与检查点。
    let no_restripe_shape = !level_change && shape_change && info.level == 1;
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
        None if (level_change || shape_change) && !no_restripe_shape => {
            Some(default_reshape_backup_path(&name))
        }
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
    } else if shape_change && !no_restripe_shape {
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
    }

    // Grow.c:1257-1281（analyse_change）的 chunk 门已上移到 no-change 门之后。

    // Grow.c:1993-1997：上游只否决 raid0，其余级别交给内核的 update_size()。
    if size_set && info.level == 0 {
        return Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: Component size change is not supported for RAID0\n".into(),
        });
    }
    let current_component_size = read_sysfs(&name, "component_size")
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|kib| kib.checked_mul(2))
        .or(Some(base.size))
        .ok_or_else(|| RaidError::Validation("无法读取当前组件容量".into()))?;
    let target_size = if size_set {
        command
            .option("--size")
            .map(|value| {
                if value == "max" {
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
                    parse_size_sectors(value, "size")
                }
            })
            .transpose()?
    } else {
        None
    };
    if let Some(sectors) = target_size {
        // 上游没有“不能缩小”这道门（Grow.c:1985-2165 的容量段与级别无关，VM g136 T7
        // 两侧真值：raid1 --size 32M 把 Used Dev Size 改到了 32768K），只要求非零。
        if sectors == 0 {
            return Err(RaidError::Validation("size 必须大于零".into()));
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
    // raid1 改盘数走的是 backup_blocks == 0 捷径，chunk 语义对它无意义（上游早在
    // Grow.c:1257-1281 就用 “chunk size not meaningful for this level” 拦掉了）。
    if (level_change || (shape_change && !no_restripe_shape)) && target_chunk == 0 {
        return Err(RaidError::Validation("无法确定当前阵列 chunk size".into()));
    }
    let target_layout = if let Some(layout) = grow_layout {
        layout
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
    let backup_blocks = if (level_change || shape_change) && !no_restripe_shape {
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

    // 成员编号起点：上游 Manage_add 用的就是加盘当时的 raid_disks（Takeover 例外，
    // 目标盘数已经先定下）。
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
    // 上游 Grow_reshape 对“已经降级”本身没有任何门：Grow.c 只查两次 spare 预算
    //（1944-1956 的 “Need %d spare%s to avoid degraded array” 和 3144-3157 的
    // “Need %d spare%s to create working array”），降级阵列上的改盘数、加盘都照做。
    // VM parity-v48 growr1-cut 两侧真值：raid1 先 `--grow --raid-devices 3 --force` 把
    // 两台盘抬成三台（随即 degraded=1），再 `--grow --raid-devices 2` 上游退 0 并打
    // “raid_disks for /dev/md124 set to 2”，候选原先那道“降级不许 grow”直接拦在捷径
    // 之前，这里删掉，改由 backup_blocks == 0 捷径自己处理。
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
            // 上游 Grow.c:3414-3423 的 “Need to backup …K” 只在走到 started: 且数据盘数
            // 变化时打。显式给了 --backup-file 就一定走 started:；没给时 Grow.c:3346-3357
            // 先试 set_new_data_offset() 把 data_offset 前移，成功就直接交给内核的
            // new_offset 重塑路径，这一行提示根本不会输出（VM g120 C/D 两侧真值：C 不带
            // backup 无此行、D 带 backup 有同一行）。候选没有 new_offset 快路，自动备份只在
            // 盘上等效，提示按上游只在显式 --backup-file 时给。
            if command.option("--backup-file").is_some()
                && level_data_disks(info.level, old_disks)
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
            // Grow.c:1985 的进入条件是 s->size > 0 && (max || s->size != array.size)，
            // 上面的 size_will_apply 已经按同一判据筛过，所以进到这里的都无条件施加一次
            // 变更：`--size max` 即便算出来的容量与现状相同，上游也照样走一次
            // SET_ARRAY_INFO，而内核在 update_array_info() 末尾总是
            // md_update_sb(mddev, 1)（md.c:7730）——VM g136 T6 两侧真值：上游成员超级块
            // Events=1、跳写版候选=0。
            // Grow.c:2040-2057：先把每台成员的 sysfs size 写成目标值（max 写 0），
            // 这一串 sysfs_set_num 的返回值上游一个都不看；真正定盘的是下面的
            // array.size（上游走 SET_ARRAY_INFO，两者都进 update_size）。
            let size_kb = if size_is_max { 0 } else { sectors / 2 };
            for member in members.iter() {
                if let Some(sysfs) = member.sysfs.as_ref() {
                    let _ = write_sysfs_path(&sysfs.join("size"), size_kb.to_string());
                }
            }
            // Grow.c:2096-2111：只有超过 int32（KiB）的容量才改写 component_size sysfs，
            // 正常走 SET_ARRAY_INFO；读不到 array info 时退回 sysfs（内核同样进
            // update_size + md_update_sb）。
            let applied = match get_array_info(&file) {
                Ok(mut shape) if size_kb <= i32::MAX as u64 => {
                    shape.size = size_kb as i32;
                    set_array_info_full_error(&file, shape)
                }
                _ => fs::write(
                    &md_sysfs(&name).join("component_size"),
                    format!("{size_kb}").as_bytes(),
                ),
            };
            if let Err(error) = applied {
                // Grow.c:2123-2135：失败只报 Cannot set device size for %s: %s，
                // EBUSY 且位图在位时再续一句。候选不支持 --size 与其他几何变更
                // 同时给（Grow.c:1883 早就退了），因此没有几何需要回滚。
                let mut stderr = format!(
                    "{}mdadm: Cannot set device size for {}: {}\n",
                    notes.concat(),
                    array.display(),
                    os_error_text(&error)
                );
                if error.raw_os_error() == Some(libc::EBUSY) && info.state & SB_BITMAP_PRESENT != 0
                {
                    // cont_err 不带 “mdadm: ” 前缀，紧接上一行（Grow.c:2131-2133）。
                    stderr.push_str("       Bitmap must be removed before size can be changed\n");
                }
                // Grow.c:2135 是 goto release，release:（3226）末尾 `if (!forked) unfreeze(st)`
                // 总会被执行；这里不解冻会把用户 I/O 始终卡在 frozen 上。
                let _ = unfreeze_array(&name);
                return Ok(CommandOutput {
                    stdout: String::new(),
                    stderr,
                    exit_code: 1,
                });
            }
            if command.is_flag("--assume-clean")
                && write_sysfs(&name, "resync_start", "none").is_err()
            {
                // Grow.c:2137-2143：写不进 resync_start 只提示，不改退出码。
                notes.push(
                    "mdadm: --assume-clean not supported with --grow on this kernel\n".into(),
                );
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

        // 容量段生效后上游才走 reshape_array → analyse_change（Grow.c:1985 的容量段在前，
        // 3065 的 analyse_change 在后），所以推后的级别门只能排在这里；已生效的容量
        // 变更不回滚（上游 release: 只 unfreeze），但解冻必须做。
        if let Some(problem) = level_problem.filter(|_| size_will_apply) {
            let _ = unfreeze_array(&name);
            return Ok(CommandOutput {
                stdout: String::new(),
                stderr: format!("{}mdadm: {problem}\n", notes.concat()),
                exit_code: 1,
            });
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

        // 上游 Grow.c:3229-3280 的 backup_blocks == 0 捷径：raid1 改盘数既不需要备份也
        // 不需要重塑，检查点、stripe cache 与 monitor 全程不参与，只做 layout/raid_disks
        // 两次 SET_ARRAY_INFO 就 unfreeze 返回；三行 “… set to …” 是 printf，走 stdout。
        if no_restripe_shape {
            let mut stdout = String::new();
            let mut shape = get_array_info(&file)?;
            if target_layout != current_layout {
                shape.layout = target_layout as i32;
                if set_array_info_full_error(&file, shape).is_err() {
                    let _ = unfreeze_array(&name);
                    return Ok(CommandOutput {
                        stdout: String::new(),
                        stderr: format!("{}mdadm: failed to set new layout\n", notes.concat()),
                        exit_code: 1,
                    });
                }
                if verbosity(command) >= 0 {
                    stdout.push_str(&format!(
                        "layout for {} set to {target_layout}\n",
                        array.display()
                    ));
                }
                // 上游 md_set_array_info 失败才 goto release，成功时 array 仍是刚写过的值；
                // 重新读一次与内核保持一致（raid_disks 必须算上刚生效的变更）。
                shape = get_array_info(&file)?;
            }
            if target_disks as i32 != shape.raid_disks {
                shape.raid_disks = target_disks as i32;
                if set_array_info_full_error(&file, shape).is_err() {
                    // Grow.c:3255-3259 → reshape_array 的 release:（3652）退 1，已加的盘
                    // 不回滚（VM g136 T9/T10 两侧真值：raid1 3→2 只有这一句 + rc1）。
                    let _ = unfreeze_array(&name);
                    return Ok(CommandOutput {
                        stdout,
                        stderr: format!("{}mdadm: failed to set raid disks\n", notes.concat()),
                        exit_code: 1,
                    });
                }
                if verbosity(command) >= 0 {
                    stdout.push_str(&format!(
                        "raid_disks for {} set to {target_disks}\n",
                        array.display()
                    ));
                }
            }
            let _ = unfreeze_array(&name);
            return Ok(CommandOutput {
                stdout,
                stderr: notes.concat(),
                exit_code: 0,
            });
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
        // stripe cache 需求要用上游 `update_cache_size()` 的入参，也就是 LCM 值；内置 monitor
        // 的 critical section 用了放大值，两者混用会把需求从 512 页抬到 1026 页（VM 实测
        // 这一次 sysfs 写多花 11.5ms，内核侧多占一倍条带缓存）。
        let cache_backup_blocks = reshape_lcm_backup_blocks(
            current_chunk,
            target_chunk,
            level_data_disks(info.level, old_disks),
            level_data_disks(target_level, target_disks),
        )
        .unwrap_or(0);
        ensure_reshape_stripe_cache(
            &name,
            current_chunk_bytes.max(target_chunk_bytes),
            u64::from(reshape_data_disks),
            cache_backup_blocks,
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
                    let _ = hot_remove_disk(&file, numbers, true);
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
    // 运行期只需要 Superblock::recovery_start() 的折算结果，只有单测直接摆这个特征位。
    use crate::superblock::FEATURE_RECOVERY_OFFSET;

    #[test]
    fn version_and_help_are_mode_independent() {
        // 上游 mdadm.c:124-128：-V/--version 在模式无关分支里立即 exit(0)，
        // 组合短选项（-qV）里同样生效，不会因为“缺少参数值”先报错。
        let output = execute_args(&["--detail".into(), "-V".into(), "/dev/md0".into()]).unwrap();
        assert_eq!(output.exit_code, 0);
        assert!(output.stderr.contains("raidman-mdadm"));
        assert!(output.stdout.is_empty());
        let combined = execute_args(&["-qV".into(), "--grow".into()]).unwrap();
        assert_eq!(combined.exit_code, 0);
        assert!(combined.stderr.contains("native"));
        // print_help 要等 getopt 循环走完才生效（mdadm.c:1196），所以循环里更晚的
        // 解析错误先赢：-h 之后的 --bogus 仍是 Usage + exit 2。
        let bogus = execute_args(&["--detail".into(), "-h".into(), "--bogus".into()]).unwrap_err();
        assert_eq!(bogus.exit_code(), 2);
        // mode_help[] 按最终模式选文本（ReadMe.c:649-659）。
        assert_eq!(
            execute_args(&["--detail".into(), "-h".into()])
                .unwrap()
                .stdout,
            crate::help::HELP_MISC
        );
        assert_eq!(
            execute_args(&["--create".into(), "--help".into()])
                .unwrap()
                .stdout,
            crate::help::HELP_CREATE
        );
        // 模式未定就是 ReadMe.c:225 的 Help；--auto-detect 果 mode_help==NULL 也回落它。
        assert_eq!(
            execute_args(&["-h".into()]).unwrap().stdout,
            crate::help::HELP_GENERAL
        );
        assert_eq!(
            execute_args(&["--auto-detect".into(), "-h".into()])
                .unwrap()
                .stdout,
            crate::help::HELP_GENERAL
        );
        // mdadm.c:1257 的 “只给设备名就当 --query” 排在 print_help 之后，
        // 所以 `mdadm /dev/md0 -h` 上游打的是 Help，不是 Help_misc。
        assert_eq!(
            execute_args(&["/dev/md0".into(), "-h".into()])
                .unwrap()
                .stdout,
            crate::help::HELP_GENERAL
        );
        // --help-options 是 OptionHelp，但 print_help 是赋值，后面的 -h 会把它顶掉。
        assert_eq!(
            execute_args(&["--help-options".into()]).unwrap().stdout,
            crate::help::OPTION_HELP
        );
        assert_eq!(
            execute_args(&["--help-options".into(), "-h".into()])
                .unwrap()
                .stdout,
            crate::help::HELP_GENERAL
        );
        // mdadm.c:282-290：只有模式未定时的 -c --help 命中 Help_config，它又优先于
        // 已经置位的 print_help；模式已定时 -c 是普通选项，--help 就回到 mode_help[]。
        assert_eq!(
            execute_args(&["-c".into(), "--help".into()])
                .unwrap()
                .stdout,
            crate::help::HELP_CONFIG
        );
        assert_eq!(
            execute_args(&["--help".into(), "--config=-h".into()])
                .unwrap()
                .stdout,
            crate::help::HELP_CONFIG
        );
        let detail_config =
            execute_args(&["--detail".into(), "-c".into(), "--help".into()]).unwrap_err();
        assert_eq!(detail_config.exit_code(), 2);
        // 前一个 -c 已经卡在“不能当第一个选项”的门上，后面的 -c --help 根本轮不到。
        let twice = execute_args(&["-c".into(), "/tmp/a".into(), "-c".into(), "--help".into()])
            .unwrap_err();
        assert_eq!(twice.exit_code(), 2);
        assert!(twice
            .to_string()
            .contains("-c does not set the mode, and so cannot be the first option."));
    }

    #[test]
    fn examine_badblocks_opens_like_upstream_dev_open() {
        // 上游 ExamineBadblocks 用 dev_open(devname, O_RDONLY)（Examine.c:196），而
        // util.c:1086 给所有路径都加上 O_DIRECT：字符设备（/dev/null）在打开这一步就
        // EINVAL → Examine.c:198 的 “cannot open”；普通文件能打开、guess_super 认不出
        // 超级块 → Examine.c:208 那句不带句点的 “No md superblock detected on %s”
        //（Examine.c:106 的同类句才有句点）。
        let null = execute_args(&["--examine-badblocks".into(), "/dev/null".into()]).unwrap();
        assert_eq!(null.exit_code, 1);
        assert_eq!(
            null.stderr,
            "mdadm: cannot open /dev/null: Invalid argument\n"
        );

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("no-super.img");
        fs::write(&path, vec![0xa5u8; 4096]).unwrap();
        let plain = execute_args(&[
            "--examine-badblocks".into(),
            path.to_string_lossy().to_string(),
        ])
        .unwrap();
        assert_eq!(plain.exit_code, 1);
        // 只有不支持 O_DIRECT 的文件系统（tmpfs 等）才走 cannot open 那一支，
        // 两支都不能把 --examine 的带句点文案拿过来。
        assert!(
            plain.stderr == format!("mdadm: No md superblock detected on {}\n", path.display())
                || plain
                    .stderr
                    .starts_with(&format!("mdadm: cannot open {}: ", path.display())),
            "unexpected: {}",
            plain.stderr
        );
    }

    #[test]
    fn badblocks_report_matches_upstream_super1_format() {
        // 上游 super1.c:897 examine_badblocks_super1 的三种状态与列格式。
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("member.img");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .unwrap();
        file.set_len(64 * 1024).unwrap();

        let mut superblock = Superblock::create(
            [0x11; 16],
            "0".into(),
            5,
            0,
            131072,
            512,
            3,
            3,
            2048,
            2,
            &[],
        );
        // choose_bm_space(131072)=8：1.2 的 bblog 在超级块起点后第 16 扇区。
        assert_eq!((superblock.bblog_size, superblock.bblog_offset), (8, 16));
        superblock.feature_map |= FEATURE_BAD_BLOCKS;
        superblock.refresh_checksum();

        // feature_map 有 BAD_BLOCKS 但表项还没写入时不算“未配置”。先验证无预留的情形。
        let mut unconfigured = superblock.clone();
        unconfigured.bblog_size = 0;
        let (text, errors) = badblocks_report(&file, &path, &unconfigured);
        assert!(errors.is_empty());
        assert_eq!(
            text,
            format!("No bad-blocks list configured on {}\n", path.display())
        );
        // 有预留区但 feature 位未置 → 上游的 empty 文案。
        let mut empty = superblock.clone();
        empty.feature_map &= !FEATURE_BAD_BLOCKS;
        let (text, errors) = badblocks_report(&file, &path, &empty);
        assert!(errors.is_empty());
        assert_eq!(
            text,
            format!("Bad-blocks list is empty in {}\n", path.display())
        );

        // 两项坏块 + 全 1 哨兵：哨兵之后的数据必须被忽略，扇区号按 20 列右对齐。
        let entries = [
            (1000u64 << 10) | 8,
            (4_000_000u64 << 10) | 1_023,
            u64::MAX,
            (9_000u64 << 10) | 1,
        ];
        let mut blob = Vec::new();
        for entry in entries {
            blob.extend_from_slice(&entry.to_le_bytes());
        }
        blob.resize(
            usize::try_from(superblock.bblog_size as u64 * 512).unwrap(),
            0xff,
        );
        let bblog_start =
            (superblock.super_offset as i64 + i64::from(superblock.bblog_offset)) << 9;
        file.seek(SeekFrom::Start(bblog_start as u64)).unwrap();
        file.write_all(&blob).unwrap();
        let (text, errors) = badblocks_report(&file, &path, &superblock);
        assert!(errors.is_empty(), "{errors}");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[0], format!("Bad-blocks on {}:", path.display()));
        assert_eq!(lines[1], format!("{:>20} for 8 sectors", 1000));
        assert_eq!(lines[2], format!("{:>20} for 1023 sectors", 4_000_000));

        // bblog_shift=1（4K 扇区设备）时起始扇区与长度都要左移一位。
        let mut shifted = superblock.clone();
        shifted.bblog_shift = 1;
        let (text, _) = badblocks_report(&file, &path, &shifted);
        assert!(
            text.contains(&format!("{:>20} for 16 sectors", 2000)),
            "{text}"
        );
    }

    #[test]
    fn examine_bitmap_dump_matches_upstream_format() {
        // 普通文件没有块设备大小，上游 bitmap_file_open() 会把它当裸位图文件从 0 读，
        // 正好用来逐字校验 ExamineBitmap() 的输出格式与 UUID 字节序。
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bitmap.img");
        let sync_size = 134_217_728u64; // 64 GiB 的扇区数
        let chunksize = 128u32 * 1024 * 1024;
        let mut header = [0u8; BITMAP_SUPER_BYTES];
        header[0..4].copy_from_slice(&BITMAP_MAGIC.to_le_bytes());
        header[4..8].copy_from_slice(&4u32.to_le_bytes());
        header[8..24].copy_from_slice(&[
            0xde, 0xad, 0xbe, 0xef, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
        ]);
        header[24..32].copy_from_slice(&4243u64.to_le_bytes());
        header[32..40].copy_from_slice(&4200u64.to_le_bytes());
        header[40..48].copy_from_slice(&sync_size.to_le_bytes());
        header[52..56].copy_from_slice(&chunksize.to_le_bytes());
        header[56..60].copy_from_slice(&20u32.to_le_bytes());
        // 位图从 bitmap_super 之后连续排布：第 0 块与第 100 块置位。
        let mut blob = header.to_vec();
        let mut bits = vec![0u8; 8192];
        bits[0] = 0b0000_0001;
        bits[12] = 0b0001_0000;
        blob.extend_from_slice(&bits);
        fs::write(&path, &blob).unwrap();

        let output = execute_args(&[
            "--examine-bitmap".into(),
            path.to_string_lossy().to_string(),
        ])
        .unwrap();
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        assert!(output.stderr.is_empty(), "{}", output.stderr);
        let lines: Vec<&str> = output.stdout.lines().collect();
        assert_eq!(lines.len(), 12, "{}", output.stdout);
        assert_eq!(lines[0], format!("        Filename : {}", path.display()));
        assert_eq!(lines[1], "           Magic : 6d746962");
        assert_eq!(lines[2], "         Version : 4");
        assert_eq!(
            lines[3],
            "            UUID : deadbeef:01020304:05060708:090a0b0c"
        );
        assert_eq!(lines[4], "          Events : 4243");
        assert_eq!(lines[5], "  Events Cleared : 4200");
        assert_eq!(lines[6], "           State : OK");
        assert_eq!(lines[7], "       Chunksize : 128 MB");
        assert_eq!(lines[8], "          Daemon : 20s flush period");
        assert_eq!(lines[9], "      Write Mode : Normal");
        assert_eq!(
            lines[10],
            "       Sync Size : 67108864 (64.00 GiB 68.72 GB)"
        );
        // total = 64GiB / 128MiB = 512 位，2 个脏块 → 100*2/512 = 0.4%。
        assert_eq!(
            lines[11],
            "          Bitmap : 512 bits (chunks), 2 dirty (0.4%)"
        );

        // --brief 只压掉最后的 Bitmap 行（上游 goto free_info）。
        let brief = execute_args(&[
            "--examine-bitmap".into(),
            "--brief".into(),
            path.to_string_lossy().to_string(),
        ])
        .unwrap();
        assert_eq!(brief.stdout.lines().count(), 11);
        assert!(!brief.stdout.contains("Bitmap :"));
    }

    #[test]
    fn examine_bitmap_reports_invalid_content_like_upstream() {
        // 全零内容：magic 与 version 都不合法，上游先给四行“这是 md 阵列”提示、
        // 再给两行 invalid magic，最后因版本越界以退出码 1 结束。
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("zero.img");
        fs::write(&path, vec![0u8; 8192]).unwrap();
        let output = execute_args(&["-X".into(), path.to_string_lossy().to_string()]).unwrap();
        assert_eq!(output.exit_code, 1);
        assert_eq!(
            output.stderr,
            "mdadm: This is an md array.  To view a bitmap you need to examine\n\
             mdadm: a member device, not the array.\n\
             mdadm: Reporting bitmap that would be used if this array were used\n\
             mdadm: as a member of some other array\n\
             mdadm: invalid bitmap magic 0x0, the bitmap file appears\n\
             mdadm: to be corrupted or missing.\n\
             mdadm: unknown bitmap version 0, either the bitmap file\n\
             mdadm: is corrupted or you need to upgrade your tools\n"
        );
        assert_eq!(
            output.stdout,
            format!(
                "        Filename : {}\n           Magic : 00000000\n         Version : 0\n",
                path.display()
            )
        );

        // 节点上的位图区域读不到时走 bitmap_file_open() 的文案，而不是 cannot open。
        let missing = execute_args(&["-X".into(), "/definitely/not/there".into()]).unwrap();
        assert_eq!(missing.exit_code, 1);
        assert!(
            missing
                .stderr
                .starts_with("mdadm: failed to open bitmap file /definitely/not/there: "),
            "{}",
            missing.stderr
        );
    }

    #[test]
    fn dump_and_restore_metadata_follow_dump_c() {
        // Dump.c:23-156/158-319：转储目录必须已存在（否则退 16 并中断剩下的设备），
        // 文件名取设备名的 basename、O_EXCL 防撞；还原侧先比尺寸再逐段抄回。
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let dump = root.join("dump");
        fs::create_dir(&dump).unwrap();
        let member = root.join("member.img");
        let spare = root.join("spare.img");
        let tiny = root.join("tiny.img");
        for path in [&member, &spare, &tiny] {
            let file = fs::File::create(path).unwrap();
            file.set_len(if path == &tiny {
                1024 * 1024
            } else {
                2 * 1024 * 1024
            })
            .unwrap();
            let superblock =
                Superblock::create([3u8; 16], "9".into(), 1, 0, 4096, 0, 2, 2, 2048, 2, &[]);
            superblock.write_to_file(&file).unwrap();
        }
        // 转储目录里故意不放 tiny.img，另拷一份尺寸不同的同名文件用来验证尺寸门。
        fs::write(&tiny, vec![0u8; 1024 * 1024]).unwrap();
        let member_text = member.to_string_lossy().to_string();
        let spare_text = spare.to_string_lossy().to_string();
        let tiny_text = tiny.to_string_lossy().to_string();
        let dump_text = dump.to_string_lossy().to_string();

        // 没元数据的文件先过不了 guess_super_type()（Dump.c:61）。
        let blank = root.join("blank.img");
        fs::write(&blank, vec![0u8; 1024 * 1024]).unwrap();
        let output = execute_args(&[
            "--detail".into(),
            format!("--dump={dump_text}"),
            blank.to_string_lossy().to_string(),
        ])
        .unwrap();
        assert_eq!(output.exit_code, 1, "{output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            format!("mdadm: Cannot find RAID metadata on {}\n", blank.display())
        );

        let output = execute_args(&[
            "--detail".into(),
            format!("--dump={dump_text}"),
            member_text.clone(),
        ])
        .unwrap();
        assert_eq!(output.exit_code, 0, "{output:?}");
        assert_eq!(
            output.stdout,
            format!("{member_text} saved as {dump_text}/member.img.\n")
        );
        let copied = fs::metadata(dump.join("member.img")).unwrap();
        assert_eq!(copied.len(), 2 * 1024 * 1024);

        // O_CREAT|O_EXCL：同一个目录里重转同一台设备只能拿到 “File exists”。
        let again = execute_args(&[
            "--detail".into(),
            format!("--dump={dump_text}"),
            member_text.clone(),
        ])
        .unwrap();
        assert_eq!(again.exit_code, 1);
        assert_eq!(
            again.stderr,
            format!("mdadm: Cannot create dump file {dump_text}/member.img: File exists\n")
        );

        // 目录不存在/不是目录都是 exit 16，而且 misc_list() 会就此中断后面的设备。
        let missing_dir = root.join("nosuch").to_string_lossy().to_string();
        let blocked = execute_args(&[
            "--detail".into(),
            format!("--dump={missing_dir}"),
            member_text.clone(),
            spare_text.clone(),
        ])
        .unwrap();
        assert_eq!(blocked.exit_code, 16);
        assert_eq!(
            blocked.stderr,
            format!("mdadm: --dump requires an existing directory, not: {missing_dir}\n")
        );

        // 还原：目录里靠 basename 命中（无 /dev/disk/by-id 同名项时的退回分支）。
        let dumped = execute_args(&[
            "--detail".into(),
            format!("--dump={dump_text}"),
            spare_text.clone(),
        ])
        .unwrap();
        assert_eq!(dumped.exit_code, 0, "{dumped:?}");
        fs::copy(dump.join("member.img"), dump.join("tiny.img")).unwrap();
        let restored = execute_args(&[
            "--detail".into(),
            format!("--restore={dump_text}"),
            spare_text.clone(),
        ])
        .unwrap();
        assert_eq!(restored.exit_code, 0, "{restored:?}");
        assert_eq!(
            restored.stdout,
            format!("{spare_text} restored from {dump_text}/spare.img.\n")
        );
        let left = fs::read(dump.join("spare.img")).unwrap();
        let right = fs::read(&spare).unwrap();
        assert_eq!(left[4096..4096 + 4096], right[4096..4096 + 4096]);

        // 尺寸不同不能还原（Dump.c:280），目标文件不会被改到。
        let mismatch = execute_args(&[
            "--detail".into(),
            format!("--restore={dump_text}"),
            tiny_text.clone(),
        ])
        .unwrap();
        assert_eq!(mismatch.exit_code, 1);
        assert_eq!(
            mismatch.stderr,
            format!("mdadm: {dump_text}/tiny.img is not the same size as {tiny_text} - cannot restore.\n")
        );

        // 还原源不存在：stat() 失败走 Dump.c:177，也是 exit 16。
        let ghost = root.join("ghost").to_string_lossy().to_string();
        let absent = execute_args(&[
            "--detail".into(),
            format!("--restore={ghost}"),
            tiny_text.clone(),
        ])
        .unwrap();
        assert_eq!(absent.exit_code, 16);
        assert_eq!(
            absent.stderr,
            format!("mdadm: {ghost} does not exist: cannot restore from there.\n")
        );

        // 多台设备时 --restore 只能指目录（Dump.c:180）。
        let multi = execute_args(&[
            "--detail".into(),
            format!("--restore={dump_text}/member.img"),
            member_text.clone(),
            spare_text.clone(),
        ])
        .unwrap();
        assert_eq!(multi.exit_code, 16);
        assert_eq!(
            multi.stderr,
            "mdadm: --restore requires a directory when multiple devices given\n"
        );
    }

    #[test]
    fn human_chunksize_and_bitmap_state_follow_upstream_tables() {
        assert_eq!(human_chunksize(512), "512 B");
        assert_eq!(human_chunksize(64 * 1024), "64 KB");
        assert_eq!(human_chunksize(128 * 1024 * 1024), "128 MB");
        assert_eq!(human_chunksize(2 * 1024 * 1024 * 1024), "2 GB");
        assert_eq!(bitmap_state_text(0), "OK");
        assert_eq!(bitmap_state_text(2), "Out of date");
        assert_eq!(bitmap_state_text(1), "Unknown");
    }

    #[test]
    fn bitmap_dirty_bits_skips_super_and_flags_truncation() {
        // 上游 bitmap_fd_read()：首块 8192 字节里前 256 字节是 bitmap_super，位图位从
        // 256 开始数，不够再读下一块；读到尽头还没数满就是“位图被截断”。
        let path = std::env::temp_dir().join(format!("raidman-bits-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("创建位图测试文件");
        let mut content = vec![0u8; 16384];
        content[0..4].copy_from_slice(&BITMAP_MAGIC.to_le_bytes());
        // 首块内 2 个置位字节 + 第二块（越过 8192）里 1 个
        content[BITMAP_SUPER_BYTES] = 0b0000_0011;
        content[BITMAP_SUPER_BYTES + 1] = 0x80;
        content[8192] = 0b0001_0000;
        file.write_all(&content).expect("写入位图测试数据");
        file.flush().expect("刷新位图测试数据");
        let first = aligned_read(&file, 0, BITMAP_READ_BYTES).expect("对齐读首块");
        assert_eq!(first.len(), BITMAP_READ_BYTES);
        // 文件只够两个 8192 块：能数到的位数是 (8192-256)*8 + 8192*8 = 129024，
        // 比它多 8 位就按上游口径报“位图被截断”。
        let (dirty, read, truncated) = bitmap_dirty_bits(&file, 0, &first, 129024 + 8);
        assert_eq!((dirty, read, truncated), (4, 129024, true));
        // 只需首块尾部就能数完时不再补读，也不会误报截断
        let (dirty, read, truncated) = bitmap_dirty_bits(&file, 0, &first, 32);
        assert_eq!((dirty, read, truncated), (3, 32, false));
        let _ = fs::remove_file(&path);
    }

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
    fn linear_grow_add_picks_first_free_slot_like_super1() {
        // super1.c:1300-1307：第一个 dev_roles >= FAULTY 的下标就是新盘槽号，
        // 全满时落到 max_dev（此时 Grow.c 那一侧 i != info->disk.number → -2）。
        let roles = [0u16, 1, ROLE_FAULTY, ROLE_SPARE];
        assert_eq!(linear_first_free_slot(&roles, 4), 2);
        let roles = [0u16, 1, 2, ROLE_SPARE];
        assert_eq!(linear_first_free_slot(&roles, 4), 3);
        // 只看 max_dev 以内的槽位：越界的空位不算（上层的 dev_roles 数组可能更长）。
        let roles = [0u16, 1, ROLE_SPARE, ROLE_SPARE];
        assert_eq!(linear_first_free_slot(&roles, 2), 2);
        let roles = [0u16, 1, 2];
        assert_eq!(linear_first_free_slot(&roles, 3), 3);
    }

    #[test]
    fn linear_grow_add_data_geometry_follows_super_offset_position() {
        // super1.c:1318-1333：1.1/1.2 的超级块在数据区之前，data_size = 盘容量 - data_offset。
        assert_eq!(linear_new_data_geometry(8, 2048, 524288), (8, 522240));
        // 1.0 的超级块在盘尾：先 ds -= 16 再 &~7 对齐到 4KiB，data_size 取到该位置为止。
        assert_eq!(
            linear_new_data_geometry(8192, 2048, 524288),
            (524272, 522224)
        );
        // 非 8 扇区整的容量被 &~7 抹回 4KiB 边界。
        assert_eq!(
            linear_new_data_geometry(8192, 2048, 524290),
            (524272, 522224)
        );
        // 盘比 data_offset 还小时只能饱和到 0，不能下溢出成天文数字。
        assert_eq!(linear_new_data_geometry(8, 2048, 8), (8, 0));
    }

    #[test]
    fn grow_analyse_problem_matches_upstream_level_switch() {
        // Grow.c:1285-1292：LINEAR 只支持 --add，给没给 --raid-devices 决定哪一句。
        assert_eq!(
            grow_analyse_problem(LEVEL_LINEAR, true),
            Some("Only --add is supported for LINEAR, setting --raid-disks is not needed")
        );
        assert_eq!(
            grow_analyse_problem(LEVEL_LINEAR, false),
            Some("Only --add is supported for LINEAR, other --grow options are not meaningful")
        );
        // 0/1/4/5/6/10 在 switch 里都有 case，不能被级别门提前拒掉。
        for level in [0, 1, 4, 5, 6, 10] {
            assert_eq!(grow_analyse_problem(level, true), None, "level {level}");
            assert_eq!(grow_analyse_problem(level, false), None, "level {level}");
        }
        // 没有 case 的级别走 Grow.c:1286 的 default（原文就是这样少一个 -）。
        for level in [LEVEL_MULTIPATH, -5, -1000000] {
            assert_eq!(
                grow_analyse_problem(level, true),
                Some("No reshape is possibly for this RAID level"),
                "level {level}"
            );
        }
    }

    #[test]
    fn grow_spare_shortfall_matches_upstream_plural_and_indent() {
        // Grow.c:1952-1956：缺口为 1 时是 “spare”，大于 1 才是 “spares”，have 只报实有数；
        // 第二行前的七个空格是上游源码里的字面缩进，少一个都会让 parity 报差异。
        let tail = "\n       Use --force to over-ride this check.\n";
        assert_eq!(
            grow_spare_shortfall(1, 0),
            format!("mdadm: Need 1 spare to avoid degraded array, and only have 0.{tail}")
        );
        assert_eq!(
            grow_spare_shortfall(2, 1),
            format!("mdadm: Need 2 spares to avoid degraded array, and only have 1.{tail}")
        );
        // 上游没有 need=0 的调用路径（have < need 才会进来），但复数规则不能反过来。
        assert!(grow_spare_shortfall(3, 0).starts_with("mdadm: Need 3 spares "));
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
        // Manage.c:867-877 的空槽判定是“有设备号且没打 REMOVED”，所以这里每台都要带
        // 真 major/minor，否则又成了一个只比号码的假模型。
        fn member(number: i32, state: i32) -> KernelMember {
            KernelMember {
                disk: KernelDiskInfo {
                    number,
                    raid_disk: -1,
                    major: 7,
                    minor: 20 + number,
                    state,
                    ..KernelDiskInfo::default()
                },
                path: None,
                sysfs: None,
            }
        }

        let members = vec![member(0, 0), member(1, 0), member(2, 0)];
        assert_eq!(next_member_number(&members, 3).unwrap(), 3);
        assert_eq!(next_member_number(&members, 4).unwrap(), 4);
        // 盘上超级块里的旧号码不参与：VM g92 M5 的上游把旧 role 0 成员加回到号码 2。
        assert_eq!(next_member_number(&members, 2).unwrap(), 3);

        let mut full = members;
        full.push(member(3, 0));
        // state 带 REMOVED 的槽位算空槽（Manage.c:875 的 disc.state & 8）。
        full.push(member(4, DISK_REMOVED));
        assert_eq!(next_member_number(&full, 2).unwrap(), 4);
        assert_eq!(next_member_number(&full, 5).unwrap(), 5);
        assert!(next_member_number(&full, 1920).is_err());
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
            brief_detail_line(
                false,
                "/dev/md100",
                &info,
                "1.2",
                info.level,
                &devices,
                0,
                uuid,
                false
            ),
            format!("ARRAY /dev/md100 metadata=1.2 UUID={uuid}\n")
        );
        // 降级/非活动阵列关键字切换为 INACTIVE-ARRAY；spare 按 disk.state==0 计数。
        assert_eq!(
            brief_detail_line(
                true,
                "/dev/md100",
                &info,
                "1.2",
                info.level,
                &devices,
                1,
                uuid,
                false
            ),
            format!("INACTIVE-ARRAY /dev/md100 metadata=1.2 spares=1 UUID={uuid}\n")
        );
        // -v 追加 level/num-devices，并另起一行输出排序后的 devices=。
        assert_eq!(
            brief_detail_line(false, "/dev/md100", &info, "1.2", info.level, &devices, 1, uuid, true),
            format!(
                "ARRAY /dev/md100 level=raid1 num-devices=2 metadata=1.2 spares=1 UUID={uuid}\n   devices=/dev/loop17,/dev/loop18,/dev/loop19\n"
            )
        );
        // 无超级块（拿不到 UUID）时仍输出可用的前缀字段。
        assert_eq!(
            brief_detail_line(
                false,
                "/dev/md100",
                &info,
                "1.2",
                info.level,
                &[],
                0,
                "",
                false
            ),
            "ARRAY /dev/md100 metadata=1.2\n"
        );
        // create/build 失败残留的空壳：raid_disks=0 不走 -v 的 level=，VM 实测
        // 真实 mdadm 只给 num-devices=0 metadata=1.2。
        let shell = ArrayInfo {
            major_version: 1,
            minor_version: 2,
            ..ArrayInfo::default()
        };
        assert_eq!(
            brief_detail_line(true, "/dev/md126", &shell, "1.2", 5, &[], 0, "", true),
            "INACTIVE-ARRAY /dev/md126 num-devices=0 metadata=1.2\n"
        );
        // --build 阵列的 sysfs metadata_version 是 "none"，上游给空的 metadata=。
        assert_eq!(
            brief_detail_line(false, "/dev/md127", &shell, "", 0, &[], 0, "", false),
            "ARRAY /dev/md127 metadata=\n"
        );
    }

    #[test]
    fn detail_inactive_keyword_follows_kernel_array_state() {
        // util.c:276-282：clear 与 inactive 都是非活动；suspended/read-auto/broken 仍是
        // 活动态；sysfs 读不到时 sysfs_read 失败（sra==NULL），上游不算 inactive。
        assert!(!detail_state_is_inactive(Some("clean")));
        assert!(!detail_state_is_inactive(Some("active")));
        assert!(!detail_state_is_inactive(Some("active-idle")));
        assert!(!detail_state_is_inactive(Some("readonly")));
        assert!(!detail_state_is_inactive(Some("read-auto")));
        assert!(!detail_state_is_inactive(Some("suspended")));
        assert!(!detail_state_is_inactive(Some("write-pending")));
        assert!(!detail_state_is_inactive(Some("broken")));
        assert!(detail_state_is_inactive(Some("clear")));
        assert!(detail_state_is_inactive(Some("inactive")));
        // 不在 maps.c:155-166 表里的状态（内核的 free）走 map_name 的
        // ARRAY_UNKNOWN_STATE 兜底，同样算非活动。
        assert!(detail_state_is_inactive(Some("free")));
        assert!(!detail_state_is_inactive(None));
    }

    #[test]
    fn sysfs_metadata_version_maps_to_upstream_versions() {
        // sysfs.c:147-164 的 GET_VERSION：none/unknown 是 -1/-1，“external:X” 是 -1/-2，
        // 其余按 “%d.%d” 解析；detail 的 ENODEV 分支靠它决定能否继续输出。
        assert_eq!(sysfs_metadata_pair("none"), (-1, -1));
        assert_eq!(sysfs_metadata_pair("unknown\n"), (-1, -1));
        assert_eq!(sysfs_metadata_pair("external:imsm:0"), (-1, -2));
        assert_eq!(sysfs_metadata_pair("1.2"), (1, 2));
        assert_eq!(sysfs_metadata_pair("0.90"), (0, 90));
        // 解析不出两个数字时回到 -1/-1，仍按“没有元数据版本”处理。
        assert_eq!(sysfs_metadata_pair("junk"), (-1, -1));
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
    fn enough_slots_matches_upstream_enough() {
        let filled = |count: usize, disks: usize| -> Vec<bool> {
            (0..disks).map(|index| index < count).collect()
        };
        // raid1 只要一块在役就能读写；raid0 必须齐全。
        assert!(enough_slots(1, 5, 0, true, &filled(1, 5)));
        assert!(!enough_slots(0, 3, 0, true, &filled(2, 3)));
        assert!(enough_slots(0, 3, 0, true, &filled(3, 3)));
        // raid5 少一块（clean）/必须齐全（不 clean）；raid6 少两块/必须齐全。
        assert!(enough_slots(5, 4, 0, true, &filled(3, 4)));
        assert!(!enough_slots(5, 4, 0, false, &filled(3, 4)));
        assert!(enough_slots(5, 4, 0, false, &filled(4, 4)));
        assert!(enough_slots(6, 4, 0, true, &filled(2, 4)));
        assert!(!enough_slots(6, 4, 0, true, &filled(1, 4)));
        // raid4 只缺最后那台校验盘时不 clean 也算够（util.c:550-555）。
        assert!(enough_slots(4, 3, 0, false, &[true, true, false]));
        assert!(!enough_slots(4, 3, 0, false, &[true, false, true]));
        // raid10 看的是具体槽位：near 2 副本时同一副本对里不能两块都空（util.c:526-539）。
        let near2 = |slots: [bool; 4]| enough_slots(10, 4, 0x102, true, &slots);
        assert!(near2([true, false, true, false]));
        assert!(near2([true, false, false, true]));
        assert!(!near2([true, false, false, false]));
        // multipath 一块就够；槽位数与 raid_disks 不一致或空阵列都不算。
        assert!(enough_slots(LEVEL_MULTIPATH, 3, 0, true, &filled(1, 3)));
        assert!(!enough_slots(1, 2, 0, true, &[]));
        assert!(!enough_slots(1, 2, 0, true, &[true]));
    }

    #[test]
    fn assembly_counts_split_ok_rebuilding_spares_by_role() {
        fn member(device: u32, role: u16, recovering: bool) -> AssemblyMember {
            let mut superblock = Superblock::create(
                [9; 16],
                "md0".into(),
                5,
                0,
                262144,
                1024,
                3,
                4,
                2048,
                2,
                &[],
            );
            superblock.dev_number = device;
            superblock.roles[device as usize] = role;
            if recovering {
                superblock.feature_map |= FEATURE_RECOVERY_OFFSET;
                superblock.recovery_offset = 1024;
            }
            AssemblyMember {
                path: PathBuf::from(format!("/dev/test{device}")),
                superblock,
                metadata: "1.x",
            }
        }

        // 重建中的盘只进 rebuilding_cnt、不填 avail[]（Assemble.c:1702-1712），备盘槽的盘算
        // 备盘，ROLE_FAULTY 两者都不算。
        let members = [
            member(0, 0, false),
            member(1, 1, true),
            member(2, ROLE_SPARE, false),
            member(3, ROLE_FAULTY, false),
        ];
        let (ok, rebuilding, spares, slots) =
            assembly_counts(&assembly_order(&members, 4), &members, 4);
        assert_eq!((ok, rebuilding, spares), (1, 1, 1));
        assert_eq!(slots, vec![true, false, false, false]);
        // 没置 MD_FEATURE_RECOVERY_OFFSET 时盘上的 recovery_offset 不参与判定，
        // 健康阵列不会被错当成重建中（super1.c:1121-1123）。
        assert_eq!(member(0, 0, false).superblock.recovery_start(), MAX_SECTOR);
    }

    /// Assemble.c:794-856/1653-1745：best[] 的下标就是槽位（主盘 raid_disk*2、备盘从
    /// raid_disks*2 起递增），chosen_drive 取第一个 events 不小于 most_recent 的
    /// uptodate 主盘，ADD_NEW_DISK 要按这张表的次序加盘。
    #[test]
    fn assembly_order_sorts_slots_and_picks_chosen() {
        fn member(device: u32, role: u16, events: u64) -> AssemblyMember {
            let mut superblock = Superblock::create(
                [9; 16],
                "md0".into(),
                5,
                0,
                262144,
                1024,
                3,
                4,
                2048,
                2,
                &[],
            );
            superblock.dev_number = device;
            superblock.roles[device as usize] = role;
            superblock.events = events;
            AssemblyMember {
                path: PathBuf::from(format!("/dev/test{device}")),
                superblock,
                metadata: "1.x",
            }
        }

        // getinfo_super 的两张表（super1.c:1083-1101）：备盘/坏盘的 raid_disk 都是 -1，
        // state 分别是 0/FAULTY，在役盘是 ACTIVE|SYNC。
        assert_eq!(
            assembly_disk_identity(&member(0, ROLE_SPARE, 1).superblock, 2),
            (-1, 0)
        );
        assert_eq!(
            assembly_disk_identity(&member(0, ROLE_FAULTY, 1).superblock, 2),
            (-1, DISK_FAULTY)
        );
        assert_eq!(
            assembly_disk_identity(&member(0, 1, 1).superblock, 2),
            (1, DISK_ACTIVE | DISK_SYNC)
        );

        let members = [
            member(0, 1, 10),
            member(1, ROLE_SPARE, 9),
            member(2, 0, 10),
            member(3, ROLE_FAULTY, 8),
        ];
        let order = assembly_order(&members, 2);
        assert_eq!(order.best[0], Some(2), "role 0 占主盘槽 0");
        assert_eq!(order.best[2], Some(0), "role 1 占主盘槽 2");
        assert_eq!(order.best[4], Some(1), "备盘从 raid_disks*2 起");
        assert_eq!(
            order.best[5],
            Some(3),
            "坏盘也是 raid_disk -1，排下一个备盘槽"
        );
        assert_eq!(order.bestcnt, 12, "只在槽位超出表长时才扩到 i+10");
        // 非 ACTIVE 且不是坏盘 → 不看事件数就算 uptodate；坏盘永远不是。
        assert!(order.devices[1].uptodate);
        assert!(!order.devices[3].uptodate);
        // most_recent 是 events 最高的 ACTIVE|SYNC 盘（这里是下标 0），chosen_drive 从
        // 偶数槽往后找，第一个命中的是槽 0 的下标 2。
        assert_eq!(order.chosen, Some(2));

        // 掉队超过 1 的在役盘不算 uptodate，也就当不了 chosen_drive。
        let behind = [member(0, 0, 7), member(1, 1, 10)];
        let order = assembly_order(&behind, 2);
        assert!(!order.devices[0].uptodate);
        assert_eq!(order.chosen, Some(1));

        // 缺盘时的空槽位要留给 “no uptodate device for slot N” 那一句。
        let gaps = assembly_order(&[member(1, 1, 4)], 3);
        assert_eq!(gaps.best[0], None);
        assert_eq!(gaps.best[2], Some(0));
        assert_eq!(gaps.best[1], None, "奇数槽是 replacement 位，候选不建模");
    }

    #[test]
    fn front_metadata_note_keeps_upstream_indentation() {
        // Create.c:876-880：五行一整块走 stderr，第一行带 mdadm: 前缀，后四行是四个
        // 空格缩进（不是 cont_err 的七个空格），改一个空格就会让 VM parity 逐字比较挂掉。
        let lines: Vec<&str> = FRONT_METADATA_NOTE
            .trim_end_matches('\n')
            .split('\n')
            .collect();
        assert_eq!(lines.len(), 5, "{FRONT_METADATA_NOTE:?}");
        assert_eq!(
            lines[0],
            "mdadm: Note: this array has metadata at the start and"
        );
        assert_eq!(lines[4], "    --metadata=0.90");
        for line in &lines[1..] {
            assert!(
                line.starts_with("    ") && !line.starts_with("     "),
                "续行必须恰好四个空格: {line:?}"
            );
        }
        assert!(FRONT_METADATA_NOTE.ends_with('\n'));
    }

    #[test]
    fn array_size_values_follow_upstream_parser() {
        // max 在内核侧就是 "default"（按成员容量自动），不是字面 max。
        assert_eq!(parse_array_size("max").unwrap(), "default");
        assert_eq!(parse_array_size("64M").unwrap(), "65536");
        assert_eq!(parse_array_size("8s").unwrap(), "4");
        // 无后缀是 KiB，写 sysfs 时折半又回到同一个数字
        assert_eq!(parse_array_size("16384").unwrap(), "16384");
        assert_eq!(parse_array_size("+64K").unwrap(), "64");
        // 上游实测（.state/size-grammar-probe.sh）：mdadm.c:451 用 strcmp 比 "max"，所以
        // 大写 MAX 落到 parse_size；十六进制、小写后缀、尾随空格同理 —— 全是
        // “invalid array size” 退 2，且早于任何设备访问。
        for value in [
            "0", "min", "bogus", "-1", "4b", "MAX", "0x2000", "64k", " 16384 ",
        ] {
            let error = parse_array_size(value).unwrap_err();
            match error {
                RaidError::Command { code, stderr } => {
                    assert_eq!(code, 2, "{value}");
                    assert_eq!(stderr, format!("mdadm: invalid array size: {value}\n"));
                }
                other => panic!("{value} 应返回命令错误，实际为 {other:?}"),
            }
        }
    }

    #[test]
    fn build_bitmap_size_follows_upstream_unit_confusion() {
        // Build.c:137-139 用 get_dev_size()（字节）覆盖 s->size，165 行再 >>9，所以不给
        // --size 时位图按整盘扇区数算；给了 --size 时 s->size 已是 KiB，>>9 差 1024 倍。
        // 上游这个单位错是实测结论（VM parity bitmap-external-build-x），必须照抄。
        assert_eq!(build_bitmap_size_sectors(None, 524288), 524288);
        assert_eq!(build_bitmap_size_sectors(Some(65536), 524288), 128);
        assert_eq!(build_bitmap_size_sectors(Some(262144), 524288), 512);
        // dsize < s->size 比的是“字节 vs KiB”，所以只有声明值大到超过整盘字节数时
        // 才会被成员盘顶掉（--size 4T 在 256MiB 环回上就是这种情形）。
        assert_eq!(build_bitmap_size_sectors(Some(524288 << 9), 524288), 524288);
        assert_eq!(build_bitmap_size_sectors(Some(1 << 20), 524288), 2048);
        assert_eq!(build_bitmap_size_sectors(Some(1 << 40), 524288), 524288);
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
    fn backup_super_checksum_repeats_the_first_byte() {
        // Grow.c:750-757 的循环体是 buf[0]，所以只要首字节与长度相同，两份完全不同的
        // 备份头会算出同一个校验和。这不是候选的 bug，不能“修正”成逐字节累加。
        assert_eq!(
            backup_super_csum(b"md_backup_data-1", 64),
            backup_super_csum(b"md_backup_data-2", 64)
        );
        assert_ne!(
            backup_super_csum(b"md_backup_data-1", 64),
            backup_super_csum(b"nd_backup_data-1", 64)
        );
    }

    #[test]
    fn backup_super_gates_follow_grow_restart() {
        // Grow.c:4737-4845 的门链：读满 512 → magic → 两份校验和 → set_uuid → mtime →
        // nonew → 次副本。逐条改动看候选的播报与返回值。
        let dir = tempfile::tempdir().unwrap();
        let uuid = [7u8; 16];
        let utime = 1_700_000_000u32;
        let reshape = |progress: u64| ReshapeContent {
            active: 1,
            delta_disks: 1,
            level: 5,
            new_level: 5,
            raid_disks: 4,
            progress,
            chunk_sectors: 1024,
            new_chunk_sectors: 512,
            utime,
            uuid,
        };
        let build = |magic: &[u8],
                     set_uuid: [u8; 16],
                     mtime: u32,
                     devstart: u64,
                     arraystart: u64,
                     length: u64| {
            let mut raw = vec![0u8; 512];
            raw[0..16].copy_from_slice(magic);
            raw[16..32].copy_from_slice(&set_uuid);
            raw[32..40].copy_from_slice(&u64::to_le_bytes(u64::from(mtime)));
            raw[40..48].copy_from_slice(&u64::to_le_bytes(devstart));
            raw[48..56].copy_from_slice(&u64::to_le_bytes(arraystart));
            raw[56..64].copy_from_slice(&u64::to_le_bytes(length));
            let csum = backup_super_csum(&raw, 64);
            raw[64..68].copy_from_slice(&u32::to_le_bytes(csum));
            raw
        };
        let probe = |raw: &[u8], second: &[u8], second_at: u64, total: usize, progress: u64| {
            let path = dir.path().join("bsb");
            // 写完还要能被 aligned_read 读，所以不能是 File::create()（只写）。
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&path)
                .unwrap();
            file.write_all(raw).unwrap();
            file.seek(SeekFrom::Start(second_at)).unwrap();
            file.write_all(second).unwrap();
            file.set_len(total as u64).unwrap();
            let mut notes = String::new();
            let ok = backup_super_usable(&file, 0, "bk", &reshape(progress), true, &mut notes);
            (ok, notes)
        };
        let good = build(b"md_backup_data-1", uuid, utime, 16, 1000, 1);
        // devstart=16 → 次副本落在 16*512-4096 = 4096。
        let (ok, notes) = probe(&good, &good, 4096, 4608, 0);
        assert!(ok, "全过的备份应该报缺口而不是逐条门：{notes}");
        assert_eq!(notes, "");
        // magic 不是 -1/-2：“No backup metadata”，且只看 verbose。
        let junk = build(b"md_backup_data-0", uuid, utime, 16, 1000, 1);
        let (ok, notes) = probe(&junk, &junk, 4096, 4608, 0);
        assert!(!ok);
        assert_eq!(notes, "mdadm: No backup metadata on bk\n");
        // 校验和算错（Grow.c:4746-4751）。
        let mut bad_csum = good.clone();
        bad_csum[64] ^= 0xa5;
        let (ok, notes) = probe(&bad_csum, &good, 4096, 4608, 0);
        assert!(!ok);
        assert_eq!(notes, "mdadm: Bad backup-metadata checksum on bk\n");
        // set_uuid 与阵列不符（Grow.c:4757-4762）。
        let other = build(b"md_backup_data-1", [9u8; 16], utime, 16, 1000, 1);
        let (ok, notes) = probe(&other, &other, 4096, 4608, 0);
        assert!(!ok);
        assert_eq!(notes, "mdadm: Wrong uuid on backup-metadata on bk\n");
        // mtime 比 utime 早 3 小时：越出 2 小时区间，两句都不受 verbose 控制。
        let old = build(b"md_backup_data-1", uuid, utime - 3 * 60 * 60, 16, 1000, 1);
        let (ok, notes) = probe(&old, &old, 4096, 4608, 0);
        assert!(!ok);
        assert_eq!(
            notes,
            "mdadm: too-old timestamp on backup-metadata on bk\n\
             mdadm: If you think it is should be safe, try 'export MDADM_GROW_ALLOW_OLD=1'\n"
        );
        // 段落没盖住 reshape_progress（Grow.c:4789-4798）。
        let (ok, notes) = probe(&good, &good, 4096, 4608, 5000);
        assert!(!ok);
        assert_eq!(
            notes,
            "mdadm: backup-metadata found on bk but is not needed\n"
        );
        // v1 的 length==0 是静默 continue（Grow.c:4786）。
        let empty = build(b"md_backup_data-1", uuid, utime, 16, 1000, 0);
        let (ok, notes) = probe(&empty, &empty, 4096, 4608, 0);
        assert!(!ok);
        assert_eq!(notes, "");
        // 次副本没落在 4K 之前（devstart=7 → 3584-4096 为负，lseek EINVAL）。
        let misplaced = build(b"md_backup_data-1", uuid, utime, 7, 1000, 1);
        let (ok, notes) = probe(&misplaced, &misplaced, 4096, 4608, 0);
        assert!(!ok);
        assert_eq!(
            notes,
            "mdadm: Failed to verify secondary backup-metadata block on bk\n"
        );
        // 次副本内容不一致：v1 只比前 68 字节（Grow.c:4841-4845）。
        let mut differing = good.clone();
        differing[100] ^= 0xff;
        let (ok, notes) = probe(&good, &differing, 4096, 4608, 0);
        assert!(ok, "pad 之后的差异不在比对范围：{notes}");
        differing[..68].copy_from_slice(&good[..68]);
        differing[16] ^= 0xff;
        let (ok, notes) = probe(&good, &differing, 4096, 4608, 0);
        assert!(!ok);
        assert_eq!(
            notes,
            "mdadm: Failed to verify secondary backup-metadata block on bk\n"
        );
    }

    #[test]
    fn legacy_geometry_gates_match_super0() {
        // super0.c:1306/1312/1321 的三条 pr_err，顺序也是这个顺序。
        assert_eq!(
            legacy_geometry_error(1, 0, 28, 0, true).as_deref(),
            Some("mdadm: 0.90 metadata supports at most 27 devices per array\n")
        );
        // tbmax=4（内核 >= 3.1）：4TiB-1 的扇区数过，4TiB 整过不去。
        let edge = 4 * 2 * 1024 * 1024 * 1024;
        assert!(legacy_geometry_error(1, 0, 2, edge - 1, true).is_none());
        assert_eq!(
            legacy_geometry_error(1, 0, 2, edge, true).as_deref(),
            Some("mdadm: 0.90 metadata supports at most 4 terabytes per device\n")
        );
        // raid0 只要 layout 不是 UnSet 就报错，left-asymmetric（-l 0 的缺省）也一样。
        assert_eq!(
            legacy_geometry_error(0, 1, 2, 0, true).as_deref(),
            Some("mdadm: 0.90 metadata does not support layouts for RAID0\n")
        );
        assert!(legacy_geometry_error(0, LAYOUT_UNSET, 2, 0, true).is_none());
        // --quiet 只吞文案，退出码还得是失败。
        assert_eq!(
            legacy_geometry_error(0, 1, 2, 0, false).as_deref(),
            Some("")
        );
    }

    #[test]
    fn member_free_kib_follows_per_metadata_validate_geometry() {
        let path = PathBuf::from("/dev/loop16");
        // 256 MiB：0.90 是 MD_NEW_SIZE_SECTORS(524288)=524160 扇区 = 262080 KiB（g45 的
        // “Used Dev Size : 262080”），1.2 扣 data_offset，1.0 只扣尾部 8KiB+bblog+位图。
        assert_eq!(
            member_free_kib(&path, 524_288, 90, 2048),
            (Some(262_080), String::new())
        );
        assert_eq!(
            member_free_kib(&path, 524_288, 2, 2048),
            (Some(261_120), String::new())
        );
        assert_eq!(
            member_free_kib(&path, 524_288, 0, 2048),
            (Some(262_128), String::new())
        );
        // 0.90 盘太小（super0.c:1341）静默失败，由调用方补 “is not suitable”。
        assert_eq!(member_free_kib(&path, 127, 90, 2048), (None, String::new()));
        // 1.x 走 dev_too_small_err（super1.c:2935）：裸 fprintf，没有 “mdadm: ” 前缀。
        let (free, note) = member_free_kib(&path, 1024, 2, 2048);
        assert_eq!(free, None);
        assert_eq!(
            note,
            "device /dev/loop16 is too small (512K) for required metadata!\n"
        );
        // 1.0 的 devsize 先向下取到 4KiB（super1.c:2917），报的也是取整后的值；
        // 不足 64KiB 时 choose_bm_space 不预留位图，门槛就是 8+8+16=32 个扇区：
        // 33 个扇区取整到 32 刚好塞得下（剩 4KiB），23 个取整到 16 就不够了。
        let (free, note) = member_free_kib(&path, 33, 0, 0);
        assert_eq!((free, note.as_str()), (Some(4), ""));
        let (free, note) = member_free_kib(&path, 23, 0, 0);
        assert_eq!(free, None);
        assert_eq!(
            note,
            "device /dev/loop16 is too small (8K) for required metadata!\n"
        );
    }

    #[test]
    fn member_advisories_follow_util_c_filesystem_and_partition_checks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("member");
        // 既要写超级块又要读，所以不能是 File::create()（那是只写的）。
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .unwrap();
        // check_reiser() 要能 lseek 到 64KiB 再读满 1024 字节，盘至少要 65536+1024。
        file.set_len(256 * 1024).unwrap();
        // 全 0 的盘：四条 check 都不说话。
        assert!(ext2_warning(&file, &path).is_none());
        assert!(reiserfs_warning(&file, &path).is_none());
        assert!(partition_table_warning(&file, &path).is_none());
        assert_eq!(last_partition_end(&file), None);

        // util.c:608 check_ext2()：magic 在超级块内偏差 56，容量是 blocks<<log 的 KiB。
        file.write_at(&[0x53, 0xef], 1024 + 56).unwrap();
        file.write_at(&1024u32.to_le_bytes(), 1024 + 4).unwrap();
        file.write_at(&2u32.to_le_bytes(), 1024 + 24).unwrap();
        file.write_at(&0u32.to_le_bytes(), 1024 + 44).unwrap();
        let warning = ext2_warning(&file, &path).expect("0xEF53 应认定为 ext 超级块");
        assert!(warning.starts_with(&format!(
            "mdadm: {} appears to contain an ext2fs file system\n       size=4096K  mtime=",
            path.display()
        )));
        // 上游第二行靠 ctime() 自带的换行结尾，整条消息只有两行。
        assert!(warning.ends_with('\n') && warning.matches('\n').count() == 2);

        // util.c:640 check_reiser()：magic 在 64KiB + 52，容量是头部 le32 乘 4。
        file.write_at(b"ReIsErFs", 64 * 1024 + 52).unwrap();
        file.write_at(&100u32.to_le_bytes(), 64 * 1024).unwrap();
        assert_eq!(
            reiserfs_warning(&file, &path).expect("reiserfs magic"),
            format!(
                "mdadm: {} appears to contain a reiserfs file system\n       size = 400K\n",
                path.display()
            )
        );

        // util.c:1499 get_last_partition_end()：MBR 签名 + 第二项的 first_sect/blocks。
        file.write_at(&[0x83], 446 + 16 + 4).unwrap();
        file.write_at(&2048u32.to_le_bytes(), 446 + 16 + 8).unwrap();
        file.write_at(&1_048_576u32.to_le_bytes(), 446 + 16 + 12)
            .unwrap();
        file.write_at(&MBR_SIGNATURE.to_le_bytes(), 510).unwrap();
        assert_eq!(
            partition_table_warning(&file, &path),
            Some(format!(
                "mdadm: partition table exists on {}\n",
                path.display()
            ))
        );
        // 普通文件上 BLKSSZGET 会失败，util.c:1546 的换算被跳过，值就是原始扇区数。
        assert_eq!(last_partition_end(&file), Some(1_050_624));

        // util.c:1551 check_partitions()：freesize==0 先报“会丢”，其次是压到分区，
        // 最后是阵列容量盖不住分区；size==0（没给 --size）时第三条不成立。
        assert!(partition_warning(&file, &path, 0, 0)
            .expect("freesize 0")
            .starts_with(&format!(
                "mdadm: partition table exists on {} but will be lost or\n",
                path.display()
            )));
        assert_eq!(
            partition_warning(&file, &path, 4096, 0),
            Some(format!(
                "mdadm: metadata will over-write last partition on {}.\n",
                path.display()
            ))
        );
        assert_eq!(
            partition_warning(&file, &path, 4_000_000, 100),
            Some(format!(
                "mdadm: array size is too small to cover all partitions on {}.\n",
                path.display()
            ))
        );
        assert_eq!(partition_warning(&file, &path, 4_000_000, 0), None);

        // util.c:1470 的 GPT 支：第一项是 0xEE 时计算权交给 get_gpt_last_partition_end()，
        // 而它第一步就是 BLKSSZGET（util.c:1452），普通文件上直接 retval=0 → 不告警。
        file.write_at(&[MBR_GPT_PARTITION_TYPE], 446 + 4).unwrap();
        assert_eq!(last_partition_end(&file), None);
        file.write_at(&[0x83], 446 + 4).unwrap();

        // Create.c:849-881 的产出次序：check_ext2 → check_reiser → check_raid →
        // check_partitions，同一个带分区表的盘会连打两条 partition table。
        let (messages, warn) = member_advisories(&path, 1, 2, true, true, 262_080, 65_536);
        assert!(warn);
        assert_eq!(messages.len(), 4);
        assert!(messages[0].contains("ext2fs file system"));
        assert!(messages[1].contains("reiserfs file system"));
        assert_eq!(
            messages[2],
            format!("mdadm: partition table exists on {}\n", path.display())
        );
        assert!(messages[3].contains("but will be lost or"));

        // 0.90/1.0（元数据在盘尾）的 raid1 走 Create.c:866 那一支：endofpart 比得过
        // 本盘空闲扇区数就是 “metadata will over-write last partition”。
        let (messages, warn) = member_advisories(&path, 1, 2, true, false, 100, 0);
        assert!(warn);
        assert_eq!(
            messages.last().unwrap(),
            &format!(
                "mdadm: metadata will over-write last partition on {}.\n",
                path.display()
            )
        );
    }

    #[test]
    fn upstream_message_wording_matches_mdadm_pr_err_text() {
        // 256 MiB loop + 1 MiB data_offset → 261120 KiB 空闲，64 MiB 阵列触发 >1% 告警。
        let members = vec![
            (PathBuf::from("/dev/loop13"), 524_288u64),
            (PathBuf::from("/dev/loop14"), 524_288u64),
        ];
        let warning = largest_drive_warning(&members, 2048, 0, 1, 131_072, 2)
            .expect("64 MiB 阵列应触发大磁盘告警");
        assert_eq!(
            warning,
            "mdadm: largest drive (/dev/loop13) exceeds size (65536K) by more than 1%\n"
        );
        // RAID0 不检查；尺寸接近满容（差距 <1%）时也不提示。
        assert!(largest_drive_warning(&members, 2048, 0, 0, 131_072, 2).is_none());
        assert!(largest_drive_warning(&members, 2048, 0, 1, 522_176, 2).is_none());
        // chunk 对齐后仍超过 1%：raid5 默认 512 KiB chunk。
        assert!(largest_drive_warning(&members, 2048, 1024, 5, 131_072, 2).is_some());
        // 0.90 的 free 不扣 data_offset，只看尾部 MD_NEW_SIZE_SECTORS（Create.c:950）。
        assert_eq!(
            largest_drive_warning(&members, 2048, 0, 1, 131_072, 90),
            Some(
                "mdadm: largest drive (/dev/loop13) exceeds size (65536K) by more than 1%\n".into()
            )
        );

        let array = PathBuf::from("/dev/md124");
        // 上游打的都是 dv->devname，即命令行的原拼写（Manage.c:1052/683/1176/1683）；
        // `--add loop15` 实际会在 Manage.c:1509-1514 被“裸名只能配 -r/-f/-I”拦掉，到不了
        // 这句，但拼写规则仍以原名为准（add_faulty 展开出来的 `major:minor` 也一样）。
        assert_eq!(
            manage_message(Some("--add"), "loop15", None, &array, Some(2)),
            "added loop15"
        );
        assert_eq!(
            manage_message(Some("--add"), "7:7", None, &array, Some(2)),
            "added 7:7"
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
    fn remove_safe_follows_upstream_is_remove_safe() {
        // Manage.c:1297-1326：avail[] 只数 “raid_disk>=0 且 MD_DISK_SYNC 且不是目标” 的
        // 槽位，够不够交给 enough(clean=1)；看的是 SYNC 而不是 ACTIVE。
        fn member(minor: i32, role: i32, state: i32) -> KernelMember {
            KernelMember {
                disk: KernelDiskInfo {
                    number: role.max(0),
                    major: 7,
                    minor,
                    raid_disk: role,
                    state,
                },
                path: None,
                sysfs: None,
            }
        }
        let dev = |minor: u32| DeviceNumber { major: 7, minor };
        let raid1 = ArrayInfo {
            level: 1,
            raid_disks: 2,
            ..ArrayInfo::default()
        };
        let both = vec![
            member(13, 0, DISK_ACTIVE | DISK_SYNC),
            member(20, 1, DISK_ACTIVE | DISK_SYNC),
        ];
        // raid1 摘掉任一块都还有另一块 SYNC 占住槽位。
        assert!(remove_safe(&raid1, &both, dev(13)));
        assert!(remove_safe(&raid1, &both, dev(20)));
        // 另一台已经 faulty（SYNC 被清）时再摘就是自杀，上游拒绝（VM g94 A5）。
        let half = vec![
            member(13, 0, DISK_ACTIVE | DISK_SYNC),
            member(20, 1, DISK_FAULTY),
        ];
        assert!(!remove_safe(&raid1, &half, dev(13)));
        assert!(remove_safe(&raid1, &half, dev(20)));
        // 重建中的盘 In_sync 还没置上，同样救不了这道门。
        let rebuilding = vec![
            member(13, 0, DISK_ACTIVE | DISK_SYNC),
            member(20, 1, DISK_ACTIVE),
        ];
        assert!(!remove_safe(&raid1, &rebuilding, dev(13)));
        // raid5 四台可以少一台；备盘（raid_disk<0）不计入 avail。
        let raid5 = ArrayInfo {
            level: 5,
            raid_disks: 4,
            ..ArrayInfo::default()
        };
        let mut five = (0..4)
            .map(|role| member(20 + role, role, DISK_ACTIVE | DISK_SYNC))
            .collect::<Vec<_>>();
        five.push(member(99, -1, 0));
        assert!(remove_safe(&raid5, &five, dev(20)));
        // 已经缺了一台时再摘另一台就不够了（clean 也要 raid_disks-1 块）。
        assert!(!remove_safe(&raid5, &five[1..], dev(21)));
    }

    #[test]
    fn manage_keywords_expand_like_manage_subdevs() {
        // Manage.c:1431-1507：四个关键字先按 disposition 过门，再把合适的成员展开成
        // `major:minor` 单元（VM g95 F2：`--re-add failed` 展开成 7:7 与 7:20 两台）。
        let member = |minor: i32, role: i32, state: i32| KernelMember {
            disk: KernelDiskInfo {
                number: minor,
                major: 7,
                minor,
                raid_disk: role,
                state,
            },
            path: None,
            sysfs: None,
        };
        let members = vec![
            member(7, 0, DISK_ACTIVE | DISK_FAULTY),
            member(20, 1, DISK_ACTIVE | DISK_FAULTY),
            member(21, 2, DISK_ACTIVE | DISK_SYNC),
        ];
        let raid1 = ArrayInfo {
            level: 1,
            raid_disks: 2,
            ..ArrayInfo::default()
        };
        let op = |device: &str, action: &str| DeviceOperation {
            device: device.into(),
            action: Some(action.into()),
            flags: BTreeSet::new(),
        };
        let units = |device: &str, action: &str, info: &ArrayInfo| {
            manage_units(None, &members, info, "md0", "/dev/md0", &op(device, action))
        };
        let selectors = |device: &str, action: &str| {
            units(device, action, &raid1)
                .unwrap()
                .into_iter()
                .map(|unit| (unit.selector, unit.silent))
                .collect::<Vec<_>>()
        };
        let gate = |device: &str, action: &str| match units(device, action, &raid1) {
            Ok(_) => panic!("{device} {action} 应该被门拦住"),
            Err(RaidError::Command { code, stderr }) => {
                assert_eq!(code, 1, "{stderr}");
                stderr
            }
            Err(error) => panic!("意外错误: {error:?}"),
        };
        assert_eq!(
            selectors("failed", "--re-add"),
            vec![("7:7".to_string(), false), ("7:20".to_string(), false)]
        );
        assert_eq!(
            selectors("faulty", "--remove"),
            selectors("failed", "--remove")
        );
        assert_eq!(
            gate("failed", "--add"),
            "mdadm: failed only meaningful with -r or --re-add, not -a\n"
        );
        assert_eq!(
            gate("detached", "--re-add"),
            // 上游 Manage.c:1444 的 “of” 是原拼写，不是 “or”。
            "mdadm: detached only meaningful with -r of -f, not -A\n"
        );
        assert_eq!(
            gate("missing", "--add"),
            "mdadm: 'missing' only meaningful with --re-add\n"
        );
        assert_eq!(
            gate("set-A", "--re-add"),
            "mdadm: 'set-A' only meaningful with -r or -f\n"
        );
        assert_eq!(
            gate("set-A", "--fail"),
            "mdadm: 'set-A' only meaningful with RAID10 arrays\n"
        );
        // raid10 “n2” 的 layout = (far<<8)|near = 0x0102，copies=2；set-C 越过 'A'+copies
        // 就是 “not meaningful with this array”（Manage.c:1494-1501）。
        let raid10 = ArrayInfo {
            level: 10,
            raid_disks: 4,
            layout: 0x0102,
            ..ArrayInfo::default()
        };
        assert_eq!(
            manage_units(
                None,
                &members,
                &raid10,
                "md0",
                "/dev/md0",
                &op("set-C", "--remove")
            )
            .err()
            .map(|error| match error {
                RaidError::Command { stderr, .. } => stderr,
                other => format!("{other:?}"),
            }),
            Some("mdadm: 'set-C' not meaningful with this array\n".to_string())
        );
        // 裸内核块设备名只给 -r/-f/-I 用（Manage.c:1512-1516）。
        assert_eq!(
            gate("loop3", "--add"),
            "mdadm: loop3 only meaningful with -r, -f or -I, not -a\n"
        );
        // 带 '/' 或 ':' 的写法原样透传，display 仍是命令行原文（Manage.c:1052 的 dv->devname）。
        assert_eq!(
            selectors("/dev/loop21", "--add"),
            vec![("/dev/loop21".to_string(), false)]
        );
        assert_eq!(
            selectors("7:21", "--fail"),
            vec![("7:21".to_string(), false)]
        );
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
    fn detail_sysfs_array_counts_follow_sysfs_read() {
        // sysfs.c:323/369-385：nr_disks 在 block/dev 之前自增，working/active/spare 只统计
        // 真正入列的成员；slot 不是纯数字就是 raid_disk = -1（sysfs.c:320-321），
        // Detail.c 的成员表因此那一列打 “-”。
        let root =
            std::env::temp_dir().join(format!("raidman-detail-sysfs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let md = root.join("md");
        fs::create_dir_all(&md).unwrap();
        fs::write(md.join("raid_disks"), "0\n").unwrap();
        let make = |slot: &str, dev: &str, state: &str, block_state: &str, name: &str| {
            let block = root.join(format!("blk-{name}"));
            fs::create_dir_all(block.join("device")).unwrap();
            fs::write(block.join("dev"), format!("{dev}\n")).unwrap();
            fs::write(block.join("device/state"), format!("{block_state}\n")).unwrap();
            let dir = md.join(format!("dev-{name}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("slot"), format!("{slot}\n")).unwrap();
            fs::write(dir.join("state"), format!("{state}\n")).unwrap();
            std::os::unix::fs::symlink(&block, dir.join("block")).unwrap();
        };
        make("none", "7:19", "spare", "reachable", "loop19");
        make("1", "7:20", "in_sync", "reachable", "loop20");
        make("2", "7:21", "faulty", "reachable", "loop21");
        // 块设备自己转成 offline 的成员不进 devs，但 nr_disks 已经加过了
        //（sysfs.c:323 在 sysfs.c:337-345 之前）。
        make("4", "7:23", "in_sync", "offline", "loop23");
        // 已热摘的陈旧引用：block 下读不到 dev，同样只计 nr_disks。
        let stale = md.join("dev-loop22");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("slot"), "3\n").unwrap();
        let sra = detail_sysfs_array_in(&md);
        assert_eq!(sra.raid_disks, 0);
        assert_eq!(
            (
                sra.nr_disks,
                sra.working_disks,
                sra.active_disks,
                sra.spare_disks
            ),
            (5, 2, 1, 1)
        );
        let mut members = sra.members.clone();
        members.sort_by_key(|member| member.disk.minor);
        assert_eq!(members.len(), 3);
        assert_eq!(
            members
                .iter()
                .map(|member| {
                    (
                        member.disk.number,
                        member.disk.major,
                        member.disk.minor,
                        member.disk.raid_disk,
                        member.disk.state,
                    )
                })
                .collect::<Vec<_>>(),
            vec![
                (-1, 7, 19, -1, 0),
                (-1, 7, 20, 1, DISK_SYNC),
                (-1, 7, 21, 2, DISK_FAULTY),
            ]
        );
        // 临时目录里的伪块设备在 /dev 下没有名字，路径只能是 None（Detail.c 会打
        // “missing”，不拿 sysfs 目录名当设备路径）。
        assert!(members.iter().all(|member| member.path.is_none()));
        let _ = fs::remove_dir_all(&root);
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

    /// super1.c:1724-1734 add_to_super1() 的 state → dev_roles[slot] 映射。VM g130 A1-A4
    /// 两侧真值：裸 `--add` 与只给 `--failfast` 的新盘是 0xffff spare（sysfs
    /// `spare[,failfast]`），给了 `--write-mostly` 就掉进最后一支变 0xfffe FAULTY
    ///（sysfs `faulty,write_mostly[,failfast]`）。
    #[test]
    fn add_to_super1_maps_disk_state_to_dev_roles() {
        assert_eq!(role_for_disk_state(0, -1), ROLE_SPARE);
        assert_eq!(role_for_disk_state(DISK_FAILFAST, -1), ROLE_SPARE);
        assert_eq!(role_for_disk_state(DISK_ACTIVE, -1), ROLE_SPARE);
        assert_eq!(role_for_disk_state(DISK_WRITEMOSTLY, -1), ROLE_FAULTY);
        assert_eq!(
            role_for_disk_state(DISK_WRITEMOSTLY | DISK_FAILFAST, -1),
            ROLE_FAULTY
        );
        assert_eq!(role_for_disk_state(DISK_FAULTY, -1), ROLE_FAULTY);
        assert_eq!(role_for_disk_state(DISK_ACTIVE | DISK_SYNC, 2), 2);
        assert_eq!(
            role_for_disk_state(DISK_ACTIVE | DISK_SYNC | DISK_WRITEMOSTLY, 1),
            1
        );
        assert_eq!(
            role_for_disk_state(DISK_ACTIVE | DISK_SYNC | DISK_FAILFAST, 1),
            1
        );
        assert_eq!(role_for_disk_state(DISK_JOURNAL, 0), 0xfffd);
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
        assert_eq!(parse_size_sectors("1M", "size").unwrap(), 2048);
        assert_eq!(parse_size_sectors("512K", "size").unwrap(), 1024);
        // 无后缀按 KiB（上游 parse_size 的缺省单位），显式 `s` 才是扇区
        assert_eq!(parse_size_sectors("4096", "size").unwrap(), 8192);
        assert_eq!(parse_size_sectors("4096s", "size").unwrap(), 4096);
    }

    #[test]
    fn rounds_default_raid1_component_size_to_64kib() {
        // VM 实测：256MiB 环回 + --data-offset 32s 时上游 Used Dev Size 为 524160 扇区，
        // 即 (524288-32) 扇区向下取到 128 的整数倍。
        assert_eq!(default_component_sectors(1, 524256, 1024), 524160);
        assert_eq!(default_component_sectors(1, 524224, 1024), 524160);
        // 已是 64 KiB 整数倍时不变，所以默认 data-offset 的既有行为不受影响
        assert_eq!(default_component_sectors(1, 522240, 1024), 522240);
        // 其它级别不取整
        assert_eq!(default_component_sectors(5, 524256, 0), 524256);
        assert_eq!(default_component_sectors(10, 524257, 0), 524257);
        // Create.c:808-811 的 `freesize &= ~(s->chunk-1)` 以 KiB 为单位：g40 实测
        // --metadata=1.0 的 raid5（3×256MiB、默认 512KiB chunk）可用 524272 扇区
        // → 262136 KiB 向下取到 512 的倍数 261632 KiB = 523264 扇区。
        assert_eq!(default_component_sectors(5, 524272, 1024), 523264);
        assert_eq!(default_component_sectors(1, 524272, 1024), 524160);
    }

    #[test]
    fn new_arrays_only_start_clean_on_upstream_conditions() {
        // sentinel 就是 Create.c:504 的 subdevs*2，拿 99 代表“没缺盘”。
        let none = 99;
        // create_insert_point：只有 !assume_clean && !force && internal 元数据才改写。
        assert_eq!(create_insert_point(5, 3, true, none, none, 99), 2);
        assert_eq!(create_insert_point(4, 4, true, none, none, 99), 3);
        // --force / --assume-clean 下不再把在役盘当缺盘，insert_point 保持哨兵。
        assert_eq!(create_insert_point(5, 3, false, none, none, 99), 99);
        // raid4/5 已经有缺盘时不再抽盘（first_missing < raid_disks）。
        assert_eq!(create_insert_point(5, 3, true, 1, none, 99), 99);
        // raid6 只缺一块：把最后一块好盘转备盘，正好缺在最后一槽时再往前退一格。
        assert_eq!(create_insert_point(6, 4, true, 1, none, 99), 3);
        assert_eq!(create_insert_point(6, 4, true, 3, none, 99), 2);
        // raid6 缺两块及以上不抽盘，clean 判定改走 second_missing。
        assert_eq!(create_insert_point(6, 4, true, 1, 2, 99), 99);
        // raid1/raid10 不在这两处特例里。
        assert_eq!(create_insert_point(1, 2, true, none, none, 99), 99);
        assert_eq!(create_insert_point(10, 4, true, 0, none, 99), 99);

        // start_clean_after_create：不给 --assume-clean 的 raid1 必须是脏的。
        assert!(!start_clean_after_create(1, 2, false, 99, 99, 99));
        assert!(start_clean_after_create(1, 2, true, 99, 99, 99));
        // raid10 同样不在 clean 条件里（上游只能整盘 resync）。
        assert!(!start_clean_after_create(10, 4, false, 99, 99, 99));
        // raid4/5 无缺盘时 insert_point 被改成最后一槽，因此走 reconstruct 而算 clean。
        assert!(start_clean_after_create(5, 3, false, 2, 99, 99));
        // raid5 带 --force 不抽盘、也没缺盘 → 脏（上游行为，容易被误当成 force 豁免）。
        assert!(!start_clean_after_create(5, 3, false, 99, 99, 99));
        // raid5 有缺盘（first_missing < raid_disks）→ clean。
        assert!(start_clean_after_create(5, 3, false, 99, 1, 99));
        // raid6 满盘→脏；只缺一块→ insert_point 生效而 clean；缺两块→ second_missing 生效。
        assert!(!start_clean_after_create(6, 4, false, 99, 99, 99));
        assert!(start_clean_after_create(6, 4, false, 3, 1, 99));
        assert!(start_clean_after_create(6, 4, false, 99, 1, 2));
        // raid0/linear/multipath 没有冗余，level<=0 一律 clean。
        assert!(start_clean_after_create(0, 2, false, 99, 99, 99));
        assert!(start_clean_after_create(-1, 2, false, 99, 99, 99));
        assert!(start_clean_after_create(-4, 2, false, 99, 99, 99));
    }

    #[test]
    fn wait_clean_skips_internal_metadata_like_upstream() {
        // 内部元数据：sysfs.c:155-163 把 metadata_version 原样存进 text_version，“1.2”
        // 不以 '/' 或 '-' 开头 → !is_subarray → Monitor.c:1383-1386 直接 rv=0。
        assert!(wait_clean_is_noop("raid1", "1.2", 5));
        assert!(wait_clean_is_noop("raid5", "0.90", 5));
        // external 容器名不是 subarray，也是 no-op；只有子阵列路径才等。
        assert!(wait_clean_is_noop("raid1", "imsm", 5));
        assert!(!wait_clean_is_noop("raid1", "/dev/md127_0", 5));
        assert!(!wait_clean_is_noop("raid1", "-imsm", 5));
        // linear/multipath/raid0 与 safemode=0 两条规则优先级无关，命中即退。
        assert!(wait_clean_is_noop("raid0", "/dev/md127_0", 5));
        assert!(wait_clean_is_noop("linear", "/dev/md127_0", 5));
        assert!(wait_clean_is_noop("multipath", "/dev/md127_0", 5));
        assert!(wait_clean_is_noop("raid1", "/dev/md127_0", 0));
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

    /// Assemble.c:1653-1714：事件数不在 most_recent 的 [top-1, top] 区间里的盘不算
    /// okcnt/sparecnt（但照常 ADD_NEW_DISK），所以“差 5 个事件”只剩 D1 那 1 块在役盘；
    /// 只差 1 个事件的盘仍然算在役（event_margin=1，VM g111 A1 实测上游报
    /// “started with 2 drives (out of 3) and 1 rebuilding”）。
    #[test]
    fn assembly_counts_honours_event_margin_and_role_dedup() {
        fn member(device: u32, role: u16, events: u64) -> AssemblyMember {
            let mut superblock = Superblock::create(
                [7; 16],
                "md0".into(),
                5,
                0,
                262144,
                1024,
                3,
                4,
                2048,
                2,
                &[],
            );
            superblock.dev_number = device;
            superblock.roles[device as usize] = role;
            superblock.events = events;
            AssemblyMember {
                path: PathBuf::from(format!("/dev/test{device}")),
                superblock,
                metadata: "1.x",
            }
        }

        // 同一 role 只留事件数最大的那块（Assemble.c:843-846 的 best[] 择盘）。
        let deduped = select_assembly_members(vec![member(0, 0, 10), member(1, 0, 9)]).unwrap();
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].superblock.events, 10);

        let behind = [member(0, 0, 20), member(1, 1, 15), member(2, 2, 15)];
        let (ok, rebuilding, spares, slots) =
            assembly_counts(&assembly_order(&behind, 3), &behind, 3);
        assert_eq!((ok, rebuilding, spares), (1, 0, 0));
        assert_eq!(slots, vec![true, false, false]);

        let within_margin = [member(0, 0, 20), member(1, 1, 19), member(2, 2, 19)];
        let (ok, rebuilding, spares, slots) =
            assembly_counts(&assembly_order(&within_margin, 3), &within_margin, 3);
        assert_eq!((ok, rebuilding, spares), (3, 0, 0));
        assert_eq!(slots, vec![true, true, true]);
    }

    /// Assemble.c:868-1010 force_array() 的两道门：够数不进循环（VM g113 P6/P7 的 raid1
    /// 两行都没打）、recovery_start != MaxSector 的盘不抬（P1 的 raid5 因 D3 带
    /// MD_FEATURE_RECOVERY_OFFSET 只挑了 D2）。抬盘要写块设备，单测里没有真盘，正好停在
    /// Assemble.c:955 的 “Couldn't open %s for write - not updating” 门上；上游此后把该盘
    /// events 记 0 再 continue（同一块盘下一轮又被挑中，死循环），候选改成从名单里摘掉。
    /// “同批落伍一起抬”（Assemble.c:987-1007）只有真抬成才走到，由 P5 的 raid6 三行覆盖。
    #[test]
    fn force_assembly_events_follows_upstream_drive_gates() {
        fn member(level: i32, device: u32, events: u64, recovering: bool) -> AssemblyMember {
            let mut superblock = Superblock::create(
                [7; 16],
                "md0".into(),
                level,
                0,
                262144,
                1024,
                3,
                4,
                2048,
                2,
                &[],
            );
            superblock.dev_number = device;
            superblock.roles[device as usize] = device as u16;
            superblock.events = events;
            if recovering {
                superblock.feature_map |= FEATURE_RECOVERY_OFFSET;
                superblock.recovery_offset = 0;
            }
            AssemblyMember {
                path: PathBuf::from(format!("/dev/test{device}")),
                superblock,
                metadata: "1.x",
            }
        }

        fn command(args: &[&str]) -> MdCommand {
            MdCommand::parse(&args.iter().map(|item| item.to_string()).collect::<Vec<_>>())
                .unwrap_or_else(|error| panic!("{args:?} 应能解析: {error}"))
        }

        // raid1 剩一块在役就够数（util.c:530-535 enough 的 avail>=1），while 一次都不进。
        let raid1 = [member(1, 0, 20, false), member(1, 1, 15, false)];
        let order = assembly_order(&raid1, 2);
        let (ok, _, _, mut slots) = assembly_counts(&order, &raid1, 2);
        assert_eq!((ok, slots.as_slice()), (1, &[true, false][..]));
        let (notes, forced) = force_assembly_events(
            &command(&["--assemble", "--force"]),
            &order,
            &raid1,
            1,
            0,
            2,
            &mut slots,
        );
        assert_eq!((notes.as_str(), forced.as_slice()), ("", &[][..]));

        let raid5 = [
            member(5, 0, 20, false),
            member(5, 1, 15, false),
            member(5, 2, 15, true),
        ];
        let order = assembly_order(&raid5, 3);
        let (_, _, _, mut slots) = assembly_counts(&order, &raid5, 3);
        let (notes, forced) = force_assembly_events(
            &command(&["--assemble", "--force"]),
            &order,
            &raid5,
            5,
            0,
            3,
            &mut slots,
        );
        assert_eq!(
            notes,
            "mdadm: forcing event count in /dev/test1(1) from 15 up to 20\n\
             mdadm: Couldn't open /dev/test1 for write - not updating\n"
        );
        assert!(forced.is_empty());
        // 上游只抬盘，不改 avail[] 之外的槽位；这块盘没抬成，槽位仍空。
        assert_eq!(slots, vec![true, false, false]);

        // -q 只压 verbose>=0 的 forcing 行，pr_err 的失败行照打（mdadm.h:1896）。
        let (notes, _) = force_assembly_events(
            &command(&["--assemble", "--force", "-q"]),
            &order,
            &raid5,
            5,
            0,
            3,
            &mut slots.clone(),
        );
        assert_eq!(
            notes,
            "mdadm: Couldn't open /dev/test1 for write - not updating\n"
        );
    }

    #[test]
    fn assembly_rejects_ambiguous_roles_and_geometry() {
        fn member(device: u32, role: u16) -> AssemblyMember {
            let mut superblock = Superblock::create(
                [8; 16],
                "md0".into(),
                5,
                0,
                262144,
                1024,
                3,
                4,
                2048,
                2,
                &[],
            );
            superblock.dev_number = device;
            superblock.roles[device as usize] = role;
            superblock.events = 10;
            AssemblyMember {
                path: PathBuf::from(format!("/dev/test{device}")),
                superblock,
                metadata: "1.x",
            }
        }

        assert!(select_assembly_members(vec![member(0, 0), member(1, 0)]).is_err());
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
        let mut superblock = Superblock::create(
            [3; 16],
            "md127".into(),
            5,
            2,
            262144,
            1024,
            3,
            3,
            2048,
            2,
            &[],
        );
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
    fn stripe_cache_uses_upstream_lcm_not_monitor_backup_blocks() {
        // RAID5(3)→RAID6(4)、chunk 512K（1024 区块）：上游 compute_backup_blocks() 得
        // 1024×1024×2×2 / gcd(2048,2048) = 2048 区块，update_cache_size() 的地板项
        // 16 + 2048/2 = 1040 小于 4×chunk = 4096，所以需求是 512 页（上游写 513）。
        assert_eq!(reshape_lcm_backup_blocks(1024, 1024, 2, 2), Some(2048));
        // 内置 monitor 的 critical section 会把同一 LCM 放大到盖住阵列 1/32（16384 区块），
        // 这个放大值不能进 cache 换算：VM 实测会把需求抬到 1026 页，那一次 sysfs 写多花
        // 11.5ms，内核侧多占一倍条带缓存。
        assert_eq!(
            reshape_backup_blocks(524_288, 1024, 1024, 2, 2),
            Some(16_384)
        );
        // 形状变化（data_disks 2→3）时上游不放大，两个值一致。
        assert_eq!(reshape_lcm_backup_blocks(1024, 1024, 2, 3), Some(6144));
        assert_eq!(reshape_backup_blocks(524_288, 1024, 1024, 2, 3), Some(6144));
        // 备份量达到阵列一半以上时按“不需要 restripe”返回 None（4096 区块阵列，2048 已过半）。
        assert_eq!(reshape_backup_blocks(4096, 1024, 1024, 2, 2), None);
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
            container: false,
            external: false,
            level: 1,
            utime: 1,
            // sysfs 口径：两台正常 raid1 成员，无备用盘、无失败槽位
            working: 2,
            spare: 0,
            failed: 0,
            raid: 2,
            active: 2,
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
            numbers: (0, 0),
        }
    }

    // 带设备号的成员（上游 devid[]），供 spare-group 迁移的 choose_spare 使用
    fn numbered_disk(state: i32, device: &str, major: i32, minor: i32) -> MonitorDisk {
        MonitorDisk {
            numbers: (major, minor),
            ..monitored_disk(state, device)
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

    // 只取 monitor_transitions 的返回值（上游 check_array 的 retval），事件不关心
    fn degraded_now(track: &mut MonitorTrack, observed: &MonitorObservation) -> bool {
        monitor_transitions(track, observed, 20, false, &mut Vec::new())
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
    fn monitor_seed_name_uses_dev_md_dir_basename() {
        // Monitor.c:258 snprintf(st->devname, ..., DEV_MD_DIR "%s", basename(devname))
        assert_eq!(monitor_seed_name("/dev/md120"), "/dev/md/md120");
        assert_eq!(
            monitor_seed_name("/dev/md/hostname:name"),
            "/dev/md/hostname:name"
        );
        // conf 里写了不带 /dev/ 前缀的名字时 basename 就是本词
        assert_eq!(monitor_seed_name("md0"), "/dev/md/md0");
    }

    #[test]
    fn monitor_wrong_level_is_silent_for_conf_seeded_tracks() {
        // Monitor.c:800 “!st->err && !st->from_config”：conf ARRAY 行纳管的 raid0/linear
        // 只累 err，不报 Wrong-Level；显式设备与自动纳管的条目照旧报。
        let mut seeded = tracked();
        seeded.from_config = true;
        let mut raid0 = observation();
        raid0.level = 0;
        assert!(transitions(&mut seeded, &raid0, 20, false).is_empty());
        assert_eq!(seeded.err, 1);

        let mut explicit = tracked();
        assert_eq!(
            event_names(&transitions(&mut explicit, &raid0, 20, false)),
            vec!["DeviceDisappeared".to_string()]
        );
    }

    #[test]
    fn monitor_container_tracks_skip_disappearance_and_active_check() {
        // Monitor.c:944 “if (!st->err && !is_container)”：容器（mdstat 行没 level）
        // 打不开时不报 DeviceDisappeared。
        let mut track = tracked();
        let mut container = MonitorObservation::missing();
        container.container = true;
        assert!(transitions(&mut track, &container, 20, false).is_empty());
        assert_eq!(track.err, 1);
    }

    #[test]
    fn monitor_spares_missing_uses_conf_expected_spares() {
        // Monitor.c:833：只有 conf 给了 spares=N 且首轮 spare 不足才报 SparesMissing；
        // expected_spares = -1（显式设备无 conf 行）永远不报。
        let mut seeded = tracked();
        seeded.expected_spares = 2;
        let events = transitions(&mut seeded, &observation(), 20, false);
        assert!(event_names(&events).contains(&"SparesMissing".to_string()));

        let mut plain = tracked();
        assert!(
            !event_names(&transitions(&mut plain, &observation(), 20, false))
                .contains(&"SparesMissing".to_string())
        );
    }

    #[test]
    fn monitor_degraded_flag_matches_check_array_retval() {
        // Monitor.c:825-828/936-938：anydegraded 只看“active < raid && spare == 0”，
        // 且 “状态全无变化”的快速路径沿用上一轮刚写入的 active/raid/spare。
        let mut degraded = observation();
        degraded.active = 1;
        let mut track = tracked();
        assert!(degraded_now(&mut track, &degraded));
        // 第二轮与第一轮完全一致 → 走快速路径，仍用刚赋的 active=1/raid=2/spare=0
        assert!(degraded_now(&mut track, &degraded));

        let mut healthy = tracked();
        assert!(!degraded_now(&mut healthy, &observation()));
        // 降级但阵列里还留着备用盘：上游不认为需要去别的阵列搬盘
        let mut with_spare = observation();
        with_spare.active = 1;
        with_spare.spare = 1;
        let mut sparey = tracked();
        assert!(!degraded_now(&mut sparey, &with_spare));
    }

    #[test]
    fn sysfs_counts_abort_when_the_array_is_not_readable() {
        // sysfs.c:178-182：raid_disks 读不到就 goto abort，check_array 收到 NULL 后
        // 走 disappeared，不能退化成“一台零成员的阵列”。
        assert_eq!(sysfs_array_counts("md-does-not-exist-42"), None);
    }

    /// spare-group 迁移 fixture：一条已降级无备用的迁入方 + 一条满员带备用的迁出方。
    fn migration_pair(group_to: Option<&str>, group_from: Option<&str>) -> Vec<MonitorTrack> {
        let mut to = MonitorTrack::new("/dev/md0".to_string(), false);
        to.active = 1;
        to.raid = 2;
        to.spare_group = group_to.map(str::to_string);
        let mut from = MonitorTrack::new("/dev/md1".to_string(), false);
        from.active = 2;
        from.raid = 2;
        from.spare = 1;
        from.spare_group = group_from.map(str::to_string);
        from.disks.insert(0, numbered_disk(7, "loop1", 7, 1));
        from.disks.insert(1, numbered_disk(7, "loop2", 7, 2));
        // 备用盘在 raid_disks 之后的槽位，state 全 0
        from.disks.insert(2, numbered_disk(0, "loop3", 7, 3));
        vec![from, to]
    }

    #[test]
    fn spare_migration_requires_matching_spare_group() {
        // Monitor.c:1204-1217 的 “if (!domlist) continue” 与 choose_spare 里的
        // domain_test == 1：两边必须写了同一个 spare-group。
        let pair = migration_pair(Some("grp"), Some("grp"));
        assert_eq!(spare_migration_targets(&pair), vec![(1, vec![(0, (7, 3))])]);
        // 迁出方没写 spare-group（pol 无 domain → domain_test 返 -1）、两边不同名、
        // 迁入方没写 spare-group，三种都不得迁移。
        assert!(spare_migration_targets(&migration_pair(Some("grp"), None)).is_empty());
        assert!(spare_migration_targets(&migration_pair(Some("grp"), Some("other"))).is_empty());
        assert!(spare_migration_targets(&migration_pair(None, Some("grp"))).is_empty());
    }

    #[test]
    fn spare_migration_rejects_unusable_ends() {
        // 迁入方：Monitor.c:1175 要 active < raid && spare == 0 && !err
        let mut pair = migration_pair(Some("grp"), Some("grp"));
        pair[1].spare = 1;
        assert!(spare_migration_targets(&pair).is_empty());
        let mut pair = migration_pair(Some("grp"), Some("grp"));
        pair[1].err = 1;
        assert!(spare_migration_targets(&pair).is_empty());
        let mut pair = migration_pair(Some("grp"), Some("grp"));
        pair[1].active = 2;
        assert!(spare_migration_targets(&pair).is_empty());
        // 迁出方：check_donor 要无 err、无降级、有备用盘
        let mut pair = migration_pair(Some("grp"), Some("grp"));
        pair[0].spare = 0;
        assert!(spare_migration_targets(&pair).is_empty());
        let mut pair = migration_pair(Some("grp"), Some("grp"));
        pair[0].active = 1;
        assert!(spare_migration_targets(&pair).is_empty());
        let mut pair = migration_pair(Some("grp"), Some("grp"));
        pair[0].err = 2;
        assert!(spare_migration_targets(&pair).is_empty());
        // external（容器/子阵列）走 container_choose_spare，候选不支持
        let mut pair = migration_pair(Some("grp"), Some("grp"));
        pair[1].external = true;
        assert!(spare_migration_targets(&pair).is_empty());
        let mut pair = migration_pair(Some("grp"), Some("grp"));
        pair[0].external = true;
        assert!(spare_migration_targets(&pair).is_empty());
    }

    #[test]
    fn choose_spare_scans_slots_past_raid_disks() {
        // Monitor.c:1067-1069：从 from->raid 号盘位往后找第一块
        // devid > 0 && devstate == 0 的盘，raid 内的空闲槽位不当备用盘。
        let mut from = MonitorTrack::new("/dev/md1".to_string(), false);
        from.raid = 2;
        from.active = 2;
        from.spare = 2;
        from.spare_group = Some("grp".to_string());
        from.disks.insert(1, numbered_disk(0, "loopA", 7, 10));
        from.disks
            .insert(2, numbered_disk(DISK_FAULTY, "loopB", 7, 11));
        from.disks.insert(3, numbered_disk(0, "loopC", 0, 0));
        from.disks
            .insert(4, numbered_disk(DISK_SYNC, "loopD", 7, 12));
        from.disks.insert(5, numbered_disk(0, "loopE", 7, 13));
        // 槽 1 在 raid 内、2 faulty、3 没设备号、4 已同步，只有 5 合格
        assert_eq!(choose_migratable_spare(&from), Some((7, 13)));
        // 把唯一的合格盘标成 faulty 后就没得搬了
        from.disks
            .insert(5, numbered_disk(DISK_FAULTY, "loopE", 7, 13));
        assert_eq!(choose_migratable_spare(&from), None);
    }

    #[test]
    fn spare_migration_lists_donors_in_statelist_order() {
        // Monitor.c:1218 的 for (from = statelist; ...) 按链序试，搬败才下一个；
        // 候选先把候选列出来，顺序与“每轮每台至多搬一块”都必须保留。
        let mut tracks = migration_pair(Some("grp"), Some("grp"));
        let mut second = MonitorTrack::new("/dev/md2".to_string(), false);
        second.active = 2;
        second.raid = 2;
        second.spare = 1;
        second.spare_group = Some("grp".to_string());
        second.disks.insert(2, numbered_disk(0, "loop9", 7, 9));
        let moved = second.disks.get(&2).map(|disk| disk.numbers).unwrap();
        tracks.push(second);
        let targets = spare_migration_targets(&tracks);
        assert_eq!(targets.len(), 1);
        let donors = &targets[0].1;
        assert_eq!(donors.len(), 2);
        // 链序：md1(index 0) 在 md2(index 2) 之前
        assert_eq!(donors[0].0, 0);
        assert_eq!(donors[1].0, 2);
        assert_eq!(donors[1].1, moved);
    }

    #[test]
    fn config_alarms_follow_upstream_config_c() {
        // 逐字对照 VM 上 /sbin/mdadm.probe 的 g58conf 真值：pr_err 进 stderr，
        // ident_log(cmdline=false) 的 pr_info 进 stdout。
        let lines = [
            "BOGUS rest of the line",
            "DEVICE /dev/loop1 bogus partitions",
            "ARRAY",
            "ARRAY /dev/md9",
            "ARRAY /dev/md10 uuid=zz",
            "ARRAY /dev/md11 uuid=11112222.33334444.55556666.77778888 uuid=11112222",
            "ARRAY /dev/md12 super-minor=x",
            "ARRAY /dev/md13 bitmap=/x bitmap=/y",
            "ARRAY /dev/md14 devices=/a devices=/b",
            "ARRAY /dev/md15 spare-group=g spare-group=h",
            "ARRAY /dev/md16 uuid=11112222.33334444.55556666.77778888 metadata=9.9 bogus=1",
            "CREATE owner= group= mode= mode=zz metadata=zzz names=bogus",
        ];
        let notes = conf_notes_in_lines(&lines);
        assert_eq!(
            notes.stderr,
            "mdadm: Unknown keyword BOGUS\n\
             mdadm: unreconised word on DEVICE line: bogus\n\
             mdadm: ARRAY line (null) has no identity information.\n\
             mdadm: ARRAY line /dev/md9 has no identity information.\n\
             mdadm: bad uuid: uuid=zz\n\
             mdadm: ARRAY line /dev/md10 has no identity information.\n\
             mdadm: only specify uuid once, uuid=11112222 ignored.\n\
             mdadm: invalid super-minor number: super-minor=x\n\
             mdadm: ARRAY line /dev/md12 has no identity information.\n\
             mdadm: only specify bitmap file once. bitmap=/y ignored\n\
             mdadm: ARRAY line /dev/md13 has no identity information.\n\
             mdadm: only specify devices once (use a comma separated list). devices=/b ignored\n\
             mdadm: only specify one spare group per array. spare-group=h ignored.\n\
             mdadm: ARRAY line /dev/md15 has no identity information.\n\
             mdadm: metadata format 9.9 unknown, ignored.\n\
             mdadm: unrecognised word on ARRAY line: bogus=1\n\
             mdadm: missing owner name\n\
             mdadm: missing group name\n\
             mdadm: missing CREATE mode\n\
             mdadm: unrecognised CREATE mode zz\n\
             mdadm: metadata format zzz unknown, ignoring\n\
             mdadm: unrecognised word on CREATE line: names=bogus\n"
        );
        assert_eq!(notes.stdout, "");
        assert!(!notes.fatal);
        // 只有带身份的四行进 mddevlist（config.c:633-645）
        assert_eq!(
            notes
                .arrays
                .iter()
                .map(|array| array.devname.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["/dev/md11", "/dev/md14", "/dev/md16"]
        );
    }

    #[test]
    fn create_line_values_reach_createinfo() {
        // config.c:443-514 createline() 不只 pr_err，六类词都会改写全局 createinfo；
        // 取值规则跟 strtoul 的“吃多少算多少”绑定，所以 “owner=12abc” 是 uid=12 + 告警。
        let lines = ["CREATE owner=42 group=7 mode=777 metadata=1.0 names=yes bbl=no"];
        let notes = conf_notes_in_lines(&lines);
        assert_eq!(notes.stderr, "");
        assert_eq!(
            notes.create,
            ConfCreate {
                uid: 42,
                gid: 7,
                autof: 2,
                mode: 0o777,
                names: true,
                bblist: false,
                metadata: Some("1.0".to_string()),
            }
        );
        // 多条 CREATE 行叠加（createinfo 是全局的，后行只覆盖自己提到的字段）；
        // auto= 走 config.c:450 parse_auto(config=1)，“mdp” 是 6|(4<<3)=38。
        let lines = [
            "CREATE owner=12abc",
            "CREATE auto=mdp mode=0644 names=no bbl=yes",
        ];
        let notes = conf_notes_in_lines(&lines);
        assert_eq!(notes.stderr, "mdadm: CREATE user 12abc not found\n");
        assert_eq!(
            notes.create,
            ConfCreate {
                uid: 12,
                gid: 6,
                autof: 38,
                mode: 0o644,
                names: false,
                bblist: true,
                metadata: None,
            }
        );
        // 八进制没吃满整串时 mode 退回 0600（config.c:486-492），但 owner/group 是
        // 无条件先赋值，两者不能写反。
        let notes = conf_notes_in_lines(&["CREATE mode=9x owner=5x group=6x"]);
        assert_eq!(
            notes.stderr,
            "mdadm: unrecognised CREATE mode 9x\n\
             mdadm: CREATE user 5x not found\n\
             mdadm: CREATE group 6x not found\n"
        );
        assert_eq!(
            (notes.create.uid, notes.create.gid, notes.create.mode),
            (5, 6, 0o600)
        );
    }

    #[test]
    fn config_devname_alarm_words_go_to_stdout() {
        // config.c:209-256 的三门：Already defined 用原词、Not POSIX compatible 用
        // 剥前缀后的名字、Invalid length 用原始 devname（VM g58 w5 实测）。
        let long = format!("ARRAY /dev/md/{}", "a".repeat(33));
        let notes = conf_notes_in_lines(&[
            "ARRAY /dev/md/0 extra",
            "ARRAY bad!name uuid=11112222.33334444.55556666.77778888",
            long.as_str(),
        ]);
        assert_eq!(
            notes.stdout,
            format!(
                "mdadm: Value \"extra\" cannot be set as devname. Reason: Already defined. Value ignored.\n\
                 mdadm: Value \"bad!name\" cannot be set as devname. Reason: Not POSIX compatible. Value ignored.\n\
                 mdadm: Value \"{}\" cannot be set as devname. Reason: Invalid length. Value ignored.\n",
                &long[6..]
            )
        );
        assert_eq!(
            notes.stderr,
            "mdadm: ARRAY line /dev/md/0 has no identity information.\n\
             mdadm: ARRAY line (null) has no identity information.\n"
        );
        // 第二行靠 uuid 拿到身份，但 devname 三门都没过 → Monitor.c:246 会跳过它。
        assert_eq!(notes.arrays.len(), 1);
        assert_eq!(notes.arrays[0].devname, None);
    }

    #[test]
    fn config_parse_auto_keeps_number_and_fatal_line_stops_parsing() {
        // config.c:436 autof |= num << 3；config.c:428-431 认不出来就是 pr_err + exit(2)，
        // 后面的行不再解析（notes.fatal）。
        let mut notes = ConfNotes::default();
        assert_eq!(conf_parse_auto("", "auto type", false, &mut notes), Some(2));
        assert_eq!(
            conf_parse_auto("no", "auto type", false, &mut notes),
            Some(1)
        );
        assert_eq!(
            conf_parse_auto("md", "auto type", false, &mut notes),
            Some(3)
        );
        assert_eq!(conf_parse_auto("md", "auto=", true, &mut notes), Some(5));
        assert_eq!(
            conf_parse_auto("md-2", "auto type", false, &mut notes),
            Some(3 | (2 << 3))
        );
        assert_eq!(
            conf_parse_auto("yes4", "auto type", false, &mut notes),
            Some(2 | (4 << 3))
        );
        assert_eq!(
            conf_parse_auto("part", "auto type", false, &mut notes),
            Some(6 | (4 << 3))
        );
        assert_eq!(
            conf_parse_auto("mdp-0", "auto type", false, &mut notes),
            Some(4 | (1 << 3))
        );
        assert_eq!(notes.stderr, "");
        assert_eq!(
            conf_parse_auto("bad2", "auto type", false, &mut notes),
            None
        );
        assert_eq!(
            notes.stderr,
            "mdadm: auto type arg of \"bad2\" unrecognised: use no,yes,md,mdp,part\n        optionally followed by a number.\n"
        );

        // exit(2) 那一行之后的 ARRAY 行不会再产生告警，也不会进 mddevlist。
        let notes = conf_notes_in_lines(&["ARRAY /dev/md1 auto=bad", "BOGUS"]);
        assert!(notes.fatal);
        assert_eq!(
            notes.stderr,
            "mdadm: auto type arg of \"bad\" unrecognised: use no,yes,md,mdp,part\n        optionally followed by a number.\n"
        );
        assert!(notes.arrays.is_empty());
    }

    #[test]
    fn policy_lines_follow_upstream_policy_c() {
        // policy.c:479-503 policyline()：path/type/metadata/action/domain/auto 六个键之外
        // 逐词 pr_err；try_rule 用 strncmp 所以大小写敏感；头插链表 → policies 存的是
        // 文件倒序；find_rule 取链表首个命中 → 同名键取行内最后一次出现的值。
        let notes = conf_notes_in_lines(&[
            "POLICY action=spare path=/dev/disk/by-path/pci-1",
            "POLICY junk=1 action=force-spare path=/dev/disk/by-path/pci-2 metadata=9.9",
            "PART-POLICY action=force-spare type=disk path=/dev/disk/by-path/pci-3",
            "POLICY pathx=1 PATH=/dev/disk/by-path/pci-4",
            "POLICY action=force-spare path=/dev/disk/by-path/pci-A path=/dev/disk/by-path/pci-B",
        ]);
        assert_eq!(
            notes.stderr,
            "mdadm: policy rule junk=1 unrecognised and ignored\n\
             mdadm: policy rule pathx=1 unrecognised and ignored\n\
             mdadm: policy rule PATH=/dev/disk/by-path/pci-4 unrecognised and ignored\n"
        );
        assert_eq!(notes.policies.len(), 5);
        // 头插：文件里最后一条排在最前；metadata=9.9 在本阶段不报错（pol_new 的那句
        // “metadata=%s unrecognised” 只在 path_policy() 里跑，与 --udev-rules 无关）。
        assert_eq!(
            notes.policies[0].path.as_deref(),
            Some("/dev/disk/by-path/pci-B")
        );
        assert_eq!(notes.policies[0].action.as_deref(), Some("force-spare"));
        assert!(!notes.policies[0].part);
        assert!(notes.policies[2].part);
        assert_eq!(notes.policies[2].kind.as_deref(), Some("disk"));
        // PATH= 不等于 path=（policy.c:463-468 的 strncmp + ‘=’ 双重判定）。
        assert_eq!(notes.policies[1].path, None);
        assert_eq!(notes.policies[1].action, None);
    }

    #[test]
    fn udev_rule_entries_mirror_generate_entries() {
        // 与 VM g85 的 full.conf 前 11 行同构：action 不过门（include/spare/re-add）、
        // 缺 action、缺 path 都不出；未知 action 反而过门（act_err=6 >= 4）；同 path 只留
        // 链表上第一个；POLICY 不与 PART-POLICY 比重、PART-POLICY 与全部比重。
        let notes = conf_notes_in_lines(&[
            "POLICY action=spare-same-slot path=/dev/disk/by-path/pci-1",
            "POLICY action=force-spare path=/dev/disk/by-path/pci-2 type=disk",
            "POLICY action=include path=/dev/disk/by-path/pci-3",
            "POLICY action=spare path=/dev/disk/by-path/pci-4",
            "POLICY action=bogus path=/dev/disk/by-path/pci-5",
            "POLICY path=/dev/disk/by-path/pci-6",
            "POLICY action=force-spare",
            "POLICY action=force-spare path=/dev/disk/by-path/pci-2",
            "PART-POLICY action=force-spare path=/dev/disk/by-path/pci-7",
            "PART-POLICY action=force-spare path=/dev/disk/by-path/pci-1",
            "POLICY action=FORCE-SPARE path=/dev/disk/by-path/pci-8",
        ]);
        assert_eq!(notes.stderr, "");
        assert_eq!(
            udev_rule_entries(&notes.policies),
            "ACTION==\"add\", SUBSYSTEM==\"block\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-8\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n\
             ACTION==\"add\", SUBSYSTEM==\"block\", ENV{DEVTYPE}==\"part\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-1\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n\
             ACTION==\"add\", SUBSYSTEM==\"block\", ENV{DEVTYPE}==\"part\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-7\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n\
             ACTION==\"add\", SUBSYSTEM==\"block\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-2\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n\
             ACTION==\"add\", SUBSYSTEM==\"block\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-5\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n\
             ACTION==\"add\", SUBSYSTEM==\"block\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-1\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n"
        );
        // POLICY 行的 type= 原样进 ENV{DEVTYPE}；PART-POLICY 行的 force_part 会盖掉它
        // （policy.c:833-834），g85 的 pci-19 就是这条。
        let notes = conf_notes_in_lines(&[
            "POLICY action=spare-same-slot type=disk path=/dev/disk/by-path/pci-16",
            "PART-POLICY action=force-spare type=disk path=/dev/disk/by-path/pci-19",
            "POLICY action=force-spare path=/dev/disk/by-path/pci-18 domain=a,b",
        ]);
        assert_eq!(
            udev_rule_entries(&notes.policies),
            "ACTION==\"add\", SUBSYSTEM==\"block\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-18\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n\
             ACTION==\"add\", SUBSYSTEM==\"block\", ENV{DEVTYPE}==\"part\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-19\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n\
             ACTION==\"add\", SUBSYSTEM==\"block\", ENV{DEVTYPE}==\"disk\", ENV{ID_PATH}==\"/dev/disk/by-path/pci-16\", RUN+=\"/sbin/mdadm --incremental $env{DEVNAME}\"\n"
        );
    }

    #[test]
    fn udev_rule_text_is_capped_at_1022_bytes() {
        // policy.c:826-841 的 `char line[1024]` + snprintf(line, sizeof(line)-1, ...)：
        // 上限 1022 字节，被截时连行尾换行都没了 → 下一条规则接在同一行（g85 maxlen=1144）。
        let long = "a".repeat(1200);
        let notes = conf_notes_in_lines(&[
            "POLICY action=force-spare path=/dev/disk/by-path/pci-1",
            &format!("POLICY action=force-spare path=/dev/disk/by-path/{long}"),
        ]);
        let text = udev_rule_entries(&notes.policies);
        let full = format!(
            "ACTION==\"add\", SUBSYSTEM==\"block\", ENV{{ID_PATH}}==\"/dev/disk/by-path/{long}"
        );
        assert_eq!(&text[..1022], &full[..1022]);
        assert!(text[1022..].starts_with("ACTION==\"add\""));
        assert_eq!(
            text.len(),
            1022 + udev_rule_text(&PolicyRule {
                path: Some("/dev/disk/by-path/pci-1".into()),
                ..Default::default()
            })
            .len()
        );
        // 被截的那条连自己的 RUN+ 都没写到，合并行上只剩第二条规则的 RUN+（g85 同理）。
        assert_eq!(text.matches("RUN+").count(), 1);
    }

    /// policy.c:260-298 pol_match() + 365-380 path_policy() 的 `auto=` 消耗：候选把
    /// 它扫出的清单直接喂给 conf_test_metadata，g87 的 R/R2/R3/V/W 四例就靠这一段。
    #[test]
    fn policy_auto_follows_pol_match() {
        reset_policy_bad_metadata();
        let yes = crate::superblock::AUTO_YES;
        let no = crate::superblock::AUTO_NO;
        // 两个键都没写 → pathok/typeok 停在 0 → 匹配一切设备；metadata= 缺省时按
        // SUPERLIST 四个版本各发一条（等价于 pol_for_each 的 `!p->metadata`）。
        let notes = conf_notes_in_lines(&["POLICY auto=yes"]);
        let mut out = String::new();
        assert_eq!(
            policy_auto_for_rules(&notes.policies, None, "disk", &mut out),
            vec![("0.90", yes), ("1.x", yes), ("imsm", yes), ("ddf", yes)]
        );
        assert_eq!(out, "");
        // notes.policies 是 config_rules 的遍历序（文件倒序）：第 0 条是 type=disk。
        // paths=NULL 时写过 path= 的行永远匹配不上，而 type= 的行照样生效。
        let notes =
            conf_notes_in_lines(&["POLICY path=g87link auto=yes", "POLICY type=disk auto=no"]);
        let mut out = String::new();
        assert_eq!(
            policy_auto_for_rules(&notes.policies, None, "disk", &mut out),
            vec![("0.90", no), ("1.x", no), ("imsm", no), ("ddf", no)]
        );
        // disk_paths() 存的是裸符号链接名，所以两条都能命中；conf_test_metadata 见到
        // 任意 yes 就短路（config.c:1173-1176），于是 POLICY auto=yes 能反过来放行被
        // AUTO 拒掉的版本，而 auto=no 永久被隐式 yes 压住（g86）。
        let paths = vec!["g87link".to_string()];
        let mut out = String::new();
        let merged = policy_auto_for_rules(&notes.policies, Some(&paths), "disk", &mut out);
        assert_eq!(merged.len(), 8);
        assert_eq!(merged[0], ("0.90", no));
        assert_eq!(merged[4], ("0.90", yes));
        assert_eq!(out, "");
        // 全路径写法对不上裸名（g87 R2）；fnmatch 的 flags 是 0，`*` 能吃掉任意字符
        // 但不吃 `/`，所以 `path=g87*` 能命中同一目录里的两台设施（g87 R3）。
        let notes = conf_notes_in_lines(&[
            "POLICY path=/dev/disk/by-path/g87link auto=yes",
            "POLICY path=g87* auto=no",
        ]);
        let mut out = String::new();
        let merged = policy_auto_for_rules(&notes.policies, Some(&paths), "disk", &mut out);
        assert!(merged.iter().all(|(_, value)| *value == no));
        assert_eq!(merged.len(), 4);
        // 同一行里写两个 path= 是“或”关系：pol_match 只在 pathok 还是 0 时才置 -1，
        // 已经命中的不会被后面那条洗掉。
        let notes = conf_notes_in_lines(&["POLICY path=nomatch path=g87link auto=yes"]);
        let mut out = String::new();
        assert_eq!(
            policy_auto_for_rules(&notes.policies, Some(&paths), "disk", &mut out).len(),
            4
        );
        // type= 比的是 disk_type()（/sys/dev/block/M:m/partition），part 的盘才能命中。
        let notes = conf_notes_in_lines(&["POLICY type=part auto=yes"]);
        let mut out = String::new();
        assert!(policy_auto_for_rules(&notes.policies, None, "disk", &mut out).is_empty());
        assert_eq!(
            policy_auto_for_rules(&notes.policies, None, "part", &mut out).len(),
            4
        );
        // PART-POLICY 行走 pol_merge_part()，它只合 action/domain，不合 auto。
        let notes = conf_notes_in_lines(&["PART-POLICY path=g87link auto=yes"]);
        let mut out = String::new();
        assert!(policy_auto_for_rules(&notes.policies, Some(&paths), "disk", &mut out).is_empty());
        // auto= 的取值只在 conf_test_metadata 里 strcmp 三个字面值，其余等价于没写。
        let notes = conf_notes_in_lines(&["POLICY auto=bogus"]);
        let mut out = String::new();
        assert!(policy_auto_for_rules(&notes.policies, None, "disk", &mut out).is_empty());
        assert_eq!(out, "");
        // 不认识的词只是逐词 pr_err，同一行的 auto= 仍然生效（g87 N）。
        let notes = conf_notes_in_lines(&["POLICY junk=1 auto=yes"]);
        assert_eq!(
            notes.stderr,
            "mdadm: policy rule junk=1 unrecognised and ignored\n"
        );
        let mut out = String::new();
        assert_eq!(
            policy_auto_for_rules(&notes.policies, None, "disk", &mut out).len(),
            4
        );
    }

    /// policy.c:43-76 pol_new() 的 metadata 归一：strcmp 大小写敏感，只认 superlist
    /// 四个名字加 “1/1.0/1.1/1.2”；其余 pr_err 一句并把这条规则钉死在 "unknown"。
    #[test]
    fn policy_auto_normalises_metadata_names() {
        reset_policy_bad_metadata();
        let yes = crate::superblock::AUTO_YES;
        let notes = conf_notes_in_lines(&["POLICY metadata=0.90 auto=yes"]);
        let mut out = String::new();
        assert_eq!(
            policy_auto_for_rules(&notes.policies, None, "disk", &mut out),
            vec![("0.90", yes)]
        );
        assert_eq!(out, "");
        // “1.2” 不在 superlist 里，走第二条 fallback → super1.name，也就是 "1.x"；
        // “imsm” 是 superlist 的名字，而 strcmp 不看大小写 → IMSM 算不认识。
        let notes = conf_notes_in_lines(&[
            "POLICY metadata=1.2 auto=yes",
            "POLICY metadata=1.x auto=yes",
            "POLICY metadata=imsm auto=yes",
            "POLICY metadata=IMSM auto=yes",
        ]);
        let mut out = String::new();
        let merged = policy_auto_for_rules(&notes.policies, None, "disk", &mut out);
        assert_eq!(merged, vec![("imsm", yes), ("1.x", yes), ("1.x", yes),]);
        assert_eq!(out, "mdadm: metadata=IMSM unrecognised - ignoring rule\n");
        // 同一条规则反复扫掠只报一句（上游 `static const char *prev` 比的是指针）；
        // 两条规则写同样文本则指针不同，要各报一句。
        reset_policy_bad_metadata();
        let notes = conf_notes_in_lines(&["POLICY metadata=9.9 auto=yes"]);
        let mut out = String::new();
        assert!(policy_auto_for_rules(&notes.policies, None, "disk", &mut out).is_empty());
        assert!(policy_auto_for_rules(&notes.policies, None, "disk", &mut out).is_empty());
        assert_eq!(out, "mdadm: metadata=9.9 unrecognised - ignoring rule\n");
        reset_policy_bad_metadata();
        let notes = conf_notes_in_lines(&[
            "POLICY metadata=9.9 auto=yes",
            "POLICY metadata=9.9 auto=no",
        ]);
        let mut out = String::new();
        assert!(policy_auto_for_rules(&notes.policies, None, "disk", &mut out).is_empty());
        assert_eq!(out.matches("unrecognised").count(), 2);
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

    /// mdadm.c:1396-1411 的四个阵列级判定分属两套变量：MANAGE 读 c.readonly/c.runstop，
    /// misc 家族读 dv->disposition（mdadm.c:1944-1962）。关键差别是 `c.readonly < 0` 这个
    /// 死分支：MANAGE 的 --readwrite 不会 RESTART_ARRAY_RW，MISC 的 -w 会。
    #[test]
    fn manage_array_actions_keep_manage_and_misc_variables_separate() {
        fn actions(args: &[&str]) -> (bool, bool, bool, bool) {
            let command =
                MdCommand::parse(&args.iter().map(|item| item.to_string()).collect::<Vec<_>>())
                    .unwrap();
            let actions = manage_actions(&command);
            (
                actions.readonly,
                actions.writable,
                actions.run,
                actions.stop,
            )
        }
        // MANAGE：--readonly / --run / --stop 碰阵列，--readwrite 只改成员标记。
        assert_eq!(
            actions(&["--manage", "/dev/md0", "--readonly"]),
            (true, false, false, false)
        );
        assert_eq!(
            actions(&["--manage", "/dev/md0", "--run"]),
            (false, false, true, false)
        );
        assert_eq!(
            actions(&["--manage", "/dev/md0", "--stop"]),
            (false, false, false, true)
        );
        assert_eq!(
            actions(&["--manage", "/dev/md0", "-S"]),
            (false, false, false, true)
        );
        assert_eq!(
            actions(&["--manage", "/dev/md0", "--readwrite"]),
            (false, false, false, false)
        );
        assert_eq!(
            actions(&["--manage", "/dev/md0", "--add", "/dev/sda"]),
            (false, false, false, false)
        );
        // MISC 家族：-o/-w/-R 落在 devmode 上，-w 因此有阵列级动作。
        assert_eq!(
            actions(&["--readonly", "/dev/md0"]),
            (true, false, false, false)
        );
        assert_eq!(
            actions(&["--readwrite", "/dev/md0"]),
            (false, true, false, false)
        );
        assert_eq!(actions(&["--run", "/dev/md0"]), (false, false, true, false));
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
            // mdadm.c:346-349：GROW 下第二个裸设备名必须先给 -a/--add，否则 parse 阶段就
            // 退 2，所以这里要把成员盘写成 --add 的形式。
            vec!["--grow", "/dev/md0", "--continue", "--add", "/dev/sda"],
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
    fn auto_array_names_follow_upstream_minor_order() {
        let empty: BTreeSet<String> = BTreeSet::new();
        // 没有 mdstat 条目时上游从 127 往下找（VM g51 场景 7：REF 起 md127，候选起了 md255）。
        assert_eq!(
            next_md_array_path(&empty).unwrap(),
            PathBuf::from("/dev/md127")
        );
        let busy: BTreeSet<String> = (0..=127).map(|minor| format!("md{minor}")).collect();
        // 128 本身被循环条件跳过，127→0 走完后从 511 接着数。
        assert_eq!(
            next_md_array_path(&busy).unwrap(),
            PathBuf::from("/dev/md511")
        );
        // 0.90 的 name 是纯数字（super0.c:466），要按 mdopen.c:272-289 落回原次设备号。
        assert_eq!(
            preferred_md_array_path("9", &empty).unwrap(),
            PathBuf::from("/dev/md9")
        );
        assert_eq!(
            preferred_md_array_path("md127", &empty).unwrap(),
            PathBuf::from("/dev/md127")
        );
        // 已经出现在 /proc/mdstat 里（哪怕只是 inactive 壳）就放弃，交给自动命名。
        let md9: BTreeSet<String> = ["md9".to_string()].into_iter().collect();
        assert_eq!(preferred_md_array_path("9", &md9), None);
        // 1.x 的 host:label 与残缺数字名一样不产生 preferred minor（strtoul 的 ep 停在原地）。
        for name in ["host:label", "host:9", "md9x", "", "d9"] {
            assert_eq!(preferred_md_array_path(name, &empty), None, "{name}");
        }
        // mdopen.c:272-289 只用 strtoul + mddev_busy()，没有 255 上限，所以 /dev/md/300
        // 这类高位编号也要按 preferred minor 落回原编号。
        assert_eq!(
            preferred_md_array_path("300", &empty).unwrap(),
            PathBuf::from("/dev/md300")
        );
    }

    /// udev.c:161/165-193 的阻塞文件语义：单槽位、只记最后一个、失败时两句 pr_err。
    /// 槽位是进程级全局，这个测试必须串行跑。
    #[test]
    fn udev_block_file_follows_upstream_single_slot() {
        use std::os::unix::fs::PermissionsExt;
        static SLOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _serial = SLOT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("raidman-udev-block-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        // udev.c:171：open(O_CREAT|O_RDWR, 0600) 的空文件，名字是 creating-<devnm>。
        udev_block_in(&dir, "md127").expect("first block");
        let first = dir.join("creating-md127");
        assert!(first.is_file());
        assert_eq!(
            fs::metadata(&first).unwrap().permissions().mode() & 0o077,
            0
        );
        // 第二次 block 直接覆盖 unblock_path，前一个文件不会被删。
        udev_block_in(&dir, "md126").expect("second block");
        assert!(first.is_file());
        assert!(dir.join("creating-md126").is_file());
        // udev_unblock() 只 unlink 最后记下的那一个（udev.c:188-193）。
        udev_unblock();
        assert!(!dir.join("creating-md126").exists());
        assert!(first.is_file());
        // 目录不存在时上游连打两句 pr_err（第二句是 strerror: path）并让
        // create_mddev 直接 return -1，槽位也不记。
        let missing = dir.join("missing");
        assert_eq!(
            udev_block_in(&missing, "md0").unwrap_err(),
            format!(
                "mdadm: Cannot block udev, error creating blocking file.\nmdadm: No such file or directory: {}/missing/creating-md0\n",
                dir.display()
            )
        );
        assert!(!missing.join("creating-md0").exists());
        // 失败不占槽位，所以紧接着的 unblock 不会误删上一个成功 block 的路径。
        *udev_unblock_slot() = Some(first.clone());
        udev_unblock();
        assert!(!first.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn assembly_naming_follows_mdopen_chosen_name() {
        let empty: BTreeSet<String> = BTreeSet::new();
        let no_map: Vec<MapEntry> = Vec::new();
        let zero = [0u8; 16];
        let md9: BTreeSet<String> = ["md9".to_string()].into_iter().collect();
        // `any:` 前缀等同本机（Assemble.c:1535-1537 的 match_home(st, "any")），剥掉前缀
        // 后的纯数字名就是 preferred minor，而 chosen 始终是 /dev/md/<name>。
        assert_eq!(
            assembly_naming("1.x", "any:9", &zero, &empty, false, &no_map).unwrap(),
            (PathBuf::from("/dev/md9"), "/dev/md/9".to_string())
        );
        // 编号被占（含只剩空壳的阵列）时退回 find_free_devnm，chosen 不变。
        assert_eq!(
            assembly_naming("1.x", "any:9", &zero, &md9, false, &no_map).unwrap(),
            (PathBuf::from("/dev/md127"), "/dev/md/9".to_string())
        );
        // 既不是本机前缀、又没给身份（auto_assem）时不剥前缀，也不走 preferred minor。
        let (array, chosen) =
            assembly_naming("1.x", "zzzhost:9", &zero, &empty, false, &no_map).unwrap();
        assert_eq!(array, PathBuf::from("/dev/md127"));
        assert_eq!(chosen, "/dev/md/zzzhost:9");
        // 命令行/conf 给了身份 → !auto_assem → 一律当 LOCAL，前缀照剥（Assemble.c:1550-1568）。
        assert_eq!(
            assembly_naming("1.x", "zzzhost:9", &zero, &empty, true, &no_map).unwrap(),
            (PathBuf::from("/dev/md9"), "/dev/md/9".to_string())
        );
        // 非数字名不产生 preferred minor，只影响 chosen 展示名；'/' 换成 '-'、空白换成 '_'
        // （mdopen.c:296-306）。
        assert_eq!(
            assembly_naming("1.x", "a/b c\td", &zero, &empty, true, &no_map).unwrap(),
            (PathBuf::from("/dev/md127"), "/dev/md/a-b_c_d".to_string())
        );
        // 空名没有 cname，chosen 就是实际节点（mdopen.c:377-381 的 cname[0]==0 分支）。
        assert_eq!(
            assembly_naming("1.x", "", &zero, &empty, true, &no_map).unwrap(),
            (PathBuf::from("/dev/md127"), "/dev/md127".to_string())
        );
        // 0.90 的 name 只是 md_minor 的十进制（super0.c:466），本机性靠 uuid[8..16] 里
        // sha1(homehost) 的前 8 字节（super0.c:382-395），和 ':' 前缀完全无关。
        let host = home_host();
        if let Some(host) = host.name.as_deref().filter(|host| !host.is_empty()) {
            let mut uuid = [0u8; 16];
            uuid[8..16].copy_from_slice(&crate::sha1::sha1(host.as_bytes())[..8]);
            assert_eq!(
                assembly_naming("0.90", "112", &uuid, &empty, false, &no_map).unwrap(),
                (PathBuf::from("/dev/md112"), "/dev/md/112".to_string())
            );
            // 后 8 字节对不上 sha1(homehost) 也不是 "any" 的摘要时就是 FOREIGN：编号
            // 不参与 preferred minor，而且 FOREIGN 的无名阵列要无条件加 `_N` 后缀
            // （mdopen.c:313-331）—— g87 的 REF 能拿到 /dev/md/112，正说明它是 LOCAL。
            let foreign = assembly_naming("0.90", "112", &zero, &empty, false, &no_map).unwrap();
            assert_eq!(foreign.0, PathBuf::from("/dev/md127"));
            assert_eq!(foreign.1, "/dev/md/112_0");
        }
        // mdopen.c:313-333：展示名已被别的活阵列占用时逐个加数字后缀；那台已不在
        // mdstat 里的 map 条目不算占用（map_by_name 的 mddev_busy 门）。
        let taken = vec![MapEntry {
            devnm: "md3".to_string(),
            metadata: "1.2".to_string(),
            uuid: [1, 2, 3, 4],
            path: Some("/dev/md/9".to_string()),
        }];
        let live: BTreeSet<String> = ["md3".to_string()].into_iter().collect();
        assert_eq!(
            assembly_naming("1.x", "any:9", &zero, &live, false, &taken).unwrap(),
            (PathBuf::from("/dev/md9"), "/dev/md/9_0".to_string())
        );
        // 那台已不在 mdstat 里 → map_by_name 不命中，展示名直接可用。
        assert_eq!(
            assembly_naming("1.x", "any:9", &zero, &empty, false, &taken)
                .unwrap()
                .1,
            "/dev/md/9"
        );
        // 带后缀的候选也被占就继续往上加（mdopen.c:322-331 的 unum++ 循环）。
        let mut both = taken.clone();
        both.push(MapEntry {
            devnm: "md4".to_string(),
            metadata: "1.2".to_string(),
            uuid: [5, 6, 7, 8],
            path: Some("/dev/md/9_0".to_string()),
        });
        let both_live: BTreeSet<String> =
            ["md3".to_string(), "md4".to_string()].into_iter().collect();
        assert_eq!(
            assembly_naming("1.x", "any:9", &zero, &both_live, false, &both)
                .unwrap()
                .1,
            "/dev/md/9_1"
        );
    }

    /// mdopen.c:195-251 把命令行设备名拆成 (cname, num, use_mdp) 的三个分支与三道门。
    #[test]
    fn mddev_dev_parts_follows_mdopen_dev_split() {
        // mdopen.c:196-197：“/dev/md/” 前缀只取后半段，num/use_mdp 仍是未决定。
        assert_eq!(
            mddev_dev_parts("/dev/md/home").unwrap(),
            ("home".to_string(), -1, None)
        );
        // mdopen.c:233-251：数字 cname 反过来决定 num，0 与“未决定”的 -1 必须区分。
        assert_eq!(
            mddev_dev_parts("/dev/md/0").unwrap(),
            ("0".to_string(), 0, Some(false))
        );
        assert_eq!(
            mddev_dev_parts("/dev/md/d1").unwrap(),
            ("d1".to_string(), 1, Some(true))
        );
        // mdopen.c:198-218：/dev/mdNNN 只认 md / md_d 两种 stem，cname 重拼成 “d”+num。
        assert_eq!(
            mddev_dev_parts("/dev/md127").unwrap(),
            ("127".to_string(), 127, Some(false))
        );
        assert_eq!(
            mddev_dev_parts("/dev/md_d1").unwrap(),
            ("d1".to_string(), 1, Some(true))
        );
        // mdopen.c:219-220：相对名原样进 cname，不带任何数字推断以外的处理。
        assert_eq!(
            mddev_dev_parts("keep").unwrap(),
            ("keep".to_string(), -1, None)
        );
        // MD_NAME_MAX=32 的 snprintf 截断（mdopen.c:197）。
        let long = format!("/dev/md/{}", "x".repeat(40));
        assert_eq!(mddev_dev_parts(&long).unwrap().0.chars().count(), 31);
        // 三道 pr_err：stem 不是 md/md_d（两个空格 + Try /dev/md/…）、cname 带 /、空名。
        let stem = mddev_dev_parts("/dev/mdx").unwrap_err();
        assert!(matches!(stem, RaidError::Command { code: 1, .. }));
        assert_eq!(
            match stem {
                RaidError::Command { stderr, .. } => stderr,
                other => other.to_string(),
            },
            "mdadm: /dev/mdx is an invalid name for an md device.  Try /dev/md/mdx\n"
        );
        let slash = match mddev_dev_parts("/dev/md/a/b").unwrap_err() {
            RaidError::Command { stderr, .. } => stderr,
            other => other.to_string(),
        };
        assert_eq!(
            slash,
            "mdadm: /dev/md/a/b is an invalid name for an md device.\n"
        );
        let empty = match mddev_dev_parts("/dev/").unwrap_err() {
            RaidError::Command { stderr, .. } => stderr,
            other => other.to_string(),
        };
        // /dev/ 的 stem 是空串，先过 “not md/md_d” 那一关，所以拿到的是 Try 文案。
        assert_eq!(
            empty,
            "mdadm: /dev/ is an invalid name for an md device.  Try /dev/md/\n"
        );
        // “/dev/md/” 本身才是 (empty!) 那一关。
        let dir = match mddev_dev_parts("/dev/md/").unwrap_err() {
            RaidError::Command { stderr, .. } => stderr,
            other => other.to_string(),
        };
        assert_eq!(
            dir,
            "mdadm: /dev/md/ is an invalid name for an md device (empty!).\n"
        );
    }

    /// mdopen.c:186-290：autof 归一、mdp 默认、container 门与 --name 数字取号。
    #[test]
    fn mddev_naming_follows_mdopen_gates() {
        let empty: BTreeSet<String> = BTreeSet::new();
        let md7: BTreeSet<String> = ["md7".to_string()].into_iter().collect();
        // --auto=mdp 在 config.c:397-441 是 4|(4<<3)=36：低三位让 use_mdp 默认成 1，
        // 高位就是 make_parts 的个数。
        let naming = mddev_naming("home", None, 36, TRUSTWORTHY_LOCAL, &empty).unwrap();
        assert_eq!(
            naming,
            MddevNaming {
                cname: "home".to_string(),
                num: -1,
                use_mdp: true,
                parts: 4,
            }
        );
        // mdopen.c:270-289：--name 是纯数字且那台不忙时，它就是 preferred minor。
        let naming = mddev_naming("home", Some("7"), 3, TRUSTWORTHY_LOCAL, &empty).unwrap();
        assert_eq!(
            (naming.cname.as_str(), naming.num, naming.use_mdp),
            ("home", 7, false)
        );
        // 那台已经在 /proc/mdstat 里就放弃取号（mddev_busy 门）。
        let naming = mddev_naming("home", Some("7"), 3, TRUSTWORTHY_LOCAL, &md7).unwrap();
        assert_eq!(naming.num, -1);
        // /dev/md/7 已经从 cname 推出 num，--name 不再参与（mdopen.c:270 的 num < 0 门）。
        let naming = mddev_naming("/dev/md/7", Some("9"), 3, TRUSTWORTHY_LOCAL, &empty).unwrap();
        assert_eq!((naming.cname.as_str(), naming.num), ("7", 7));
        // mdopen.c:258-261：METADATA 档才有的 container 门，报的是命令行原拼写与 num。
        let error = mddev_naming(
            "/dev/md_d1",
            Some("container"),
            3,
            TRUSTWORTHY_METADATA,
            &empty,
        )
        .unwrap_err();
        assert_eq!(
            match error {
                RaidError::Command { stderr, .. } => stderr,
                other => other.to_string(),
            },
            "mdadm: /dev/md_d1 is not allowed for a container container. Consider /dev/md1.\n"
        );
        // 同一档下非 mdp 的名字会把 use_mdp 压回 0（mdopen.c:262-263）。
        let naming = mddev_naming("home", Some("x"), 36, TRUSTWORTHY_METADATA, &empty).unwrap();
        assert!(!naming.use_mdp);
        // 空串 --name 当没给（mdopen.c:256-257）。
        let naming = mddev_naming("home", Some(""), 3, TRUSTWORTHY_LOCAL, &empty).unwrap();
        assert_eq!(naming.num, -1);
    }

    /// Create.c:1104-1126 的缺省阵列名推导，以及 mdopen.c:379-382/427-439 的 chosen。
    #[test]
    fn mddev_chosen_and_default_name_follow_upstream() {
        // 上游注释里的六个例子。
        assert_eq!(array_name_from_chosen("/dev/md0"), "0");
        assert_eq!(array_name_from_chosen("/dev/md_d0"), "d0");
        assert_eq!(array_name_from_chosen("/dev/md_foo"), "foo");
        assert_eq!(array_name_from_chosen("/dev/md/1"), "1");
        assert_eq!(array_name_from_chosen("/dev/md/d1"), "d1");
        assert_eq!(array_name_from_chosen("/dev/md/home"), "home");
        // (name - chosen_name) == 5 才剥前缀：/dev/mdhome 保留 mdhome。
        assert_eq!(array_name_from_chosen("/dev/mdhome"), "mdhome");
        // mdopen.c:379-382：绝对路径的命令行设备原样就是 chosen，相对名挂到 /dev/md/ 下。
        assert_eq!(mddev_chosen("/dev/md_d1", "d1"), "/dev/md_d1");
        assert_eq!(mddev_chosen("home", "home"), "/dev/md/home");
        // 绝对 dev 不会被 exists-ignoring 改写；不存在的相对名也保持 /dev/md/<cname>。
        let naming = MddevNaming {
            cname: "raidman-unit-absent".to_string(),
            num: -1,
            use_mdp: false,
            parts: 0,
        };
        assert_eq!(
            mddev_predict_chosen("/dev/md127", &naming, "md127"),
            "/dev/md127"
        );
    }

    #[test]
    fn map_entries_parse_and_format_like_mapfile() {
        // mapfile.c:91 的 %08x:%08x:%08x:%08x，以及 mapfile.c:196 需要 7 次转换才认一行。
        assert_eq!(
            map_uuid_text([0x1234_5678, 0, 0xffff_ffff, 1]),
            "12345678:00000000:ffffffff:00000001"
        );
        assert_eq!(
            map_uuid_words("12345678:00000000:ffffffff:00000001"),
            Some([0x1234_5678, 0, 0xffff_ffff, 1])
        );
        for bad in ["", "12345678", "12345678:1:2", "x:2:3:4", "1:2:3:4:5"] {
            assert_eq!(map_uuid_words(bad), None, "{bad}");
        }
        // %x 不关心前导零的位数，四段就算一行（mapfile.c:196）。
        assert_eq!(
            map_uuid_words("0:0:0:0"),
            Some([0u32; 4]),
            "zeroed uuid (Build.c:47 的非持久阵列)"
        );
        // mapfile.c:85-94 的行格式：四个字段各带一个尾随空格，path 为空就留空串。
        let entries = vec![
            MapEntry {
                devnm: "md127".to_string(),
                metadata: "1.2".to_string(),
                uuid: [1, 2, 3, 4],
                path: Some("/dev/md/127".to_string()),
            },
            MapEntry {
                devnm: "md4".to_string(),
                metadata: "none".to_string(),
                uuid: [0; 4],
                path: None,
            },
        ];
        assert_eq!(
            map_text(&entries),
            "md127 1.2 00000001:00000002:00000003:00000004 /dev/md/127\n\
             md4 none 00000000:00000000:00000000:00000000 \n"
        );
        // 写了再读得回到同一张表；path 为空的那行只有 6 次转换，上游直接丢。
        assert_eq!(map_parse(&map_text(&entries[..1])), entries[..1].to_vec());
        assert_eq!(map_parse(&map_text(&entries[1..])), Vec::new());
        // 多余空白与行尾垃圾不影响前四个字段，缺 uuid 的行不算一条记录。
        assert_eq!(
            map_parse("  md9 1.0 aaaaaaaa:bbbbbbbb:cccccccc:dddddddd /dev/md/9  junk\n")
                .into_iter()
                .map(|entry| (entry.devnm, entry.metadata, entry.path))
                .collect::<Vec<_>>(),
            vec![(
                "md9".to_string(),
                "1.0".to_string(),
                Some("/dev/md/9".to_string())
            )]
        );
        assert_eq!(
            map_parse("junk\n\nmd1 1.2 not-a-uuid /dev/md/1\n"),
            Vec::new()
        );
        // 三个查找都要那台还在 /proc/mdstat 里（util.c mddev_busy）。
        let live: BTreeSet<String> = ["md127".to_string()].into_iter().collect();
        assert!(map_by_uuid(&entries, [1, 2, 3, 4], &live).is_some());
        assert!(map_by_uuid(&entries, [1, 2, 3, 4], &BTreeSet::new()).is_none());
        assert!(map_by_uuid(&entries, [9, 9, 9, 9], &live).is_none());
        assert!(map_by_devnm(&entries, "md127", &live).is_some());
        assert!(map_by_devnm(&entries, "md4", &live).is_none());
        assert!(map_by_name(&entries, "127", &live).is_some());
        // map_by_name 只收 /dev/md/<name> 形式的 path，/dev/mdN 不算。
        let plain = vec![MapEntry {
            devnm: "md5".to_string(),
            metadata: "1.2".to_string(),
            uuid: [7; 4],
            path: Some("/dev/md5".to_string()),
        }];
        let plain_live: BTreeSet<String> = ["md5".to_string()].into_iter().collect();
        assert!(map_by_name(&plain, "md5", &plain_live).is_none());
        assert!(map_by_name(&plain, "5", &plain_live).is_none());
        // map_devname 只把 /dev/md/ 前缀的 path 当作 MD_DEVNAME 交出去。
        assert_eq!(map_devname(entries.first()), Some("127".to_string()));
        assert_eq!(map_devname(entries.get(1)), None);
        assert_eq!(map_devname(plain.first()), None);
        assert_eq!(map_devname(None), None);
        // metadata 版本串取自超级块头（Detail/Query 与 map 行都用它）。
        let superblock =
            Superblock::create([3u8; 16], "9".into(), 1, 0, 4096, 0, 2, 2, 2048, 2, &[]);
        assert_eq!(superblock_text_version(&superblock), "1.2");
        assert_eq!(superblock.metadata_version(), "1.2");
        let tail = Superblock::create([3u8; 16], "9".into(), 1, 0, 4096, 0, 2, 2, 0, 0, &[]);
        assert_eq!(superblock_text_version(&tail), "1.0");
        assert_eq!(tail.metadata_version(), "1.0");
        // 磁盘字节 → map 的四个 u32：小端折叠，所以每组是显示字节序的反转。
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&[0x50, 0x88, 0x5b, 0x49]);
        bytes[15] = 1;
        assert_eq!(
            map_superblock_uuid(&bytes),
            [0x495b_8850, 0, 0, 0x0100_0000]
        );
    }

    #[test]
    fn uuid_text_matching_follows_swapuuid() {
        // 1.x：super1.c:3023 的 swapuuid=1 让“文本拼写的字节”正好等于盘上 set_uuid 字节。
        let v1 = Superblock::create([3u8; 16], "9".into(), 1, 0, 4096, 0, 2, 2, 2048, 2, &[]);
        let spelling = crate::superblock::format_uuid(&v1.array_uuid);
        assert!(same_uuid_text(&v1, &parse_uuid(&spelling).unwrap()));
        assert!(!same_uuid_text(&v1, &[0u8; 16]));
        // 0.90：supertype 没写 swapuuid（缺省 0），uuid.c:45-50 走逐字相等，也就只有
        // --examine 打的那套 %08x 拼写能装配回去；sysfs 的 md/uuid 拼法（字的 LE 字节）
        // 反而不匹配，尽管候选的 array_uuid 就是那个形状。
        let legacy = Super0::create(&Super0Create {
            uuid: [0xaabb_ccdd, 0x1122_3344, 0x5566_7788, 0x99aa_bbcc],
            level: 1,
            layout: 0,
            size_kib: 1024,
            chunk_bytes: 0,
            raid_disks: 2,
            nr_disks: 2,
            md_minor: 9,
            clean: true,
            active_disks: 2,
            working_disks: 2,
            failed_disks: 0,
            spare_disks: 0,
        })
        .expect("几何有效");
        assert_eq!(legacy.uuid_bytes()[0..4], [0xdd, 0xcc, 0xbb, 0xaa]);
        let v0 = legacy.to_assembly_superblock();
        assert_eq!(v0.major_version, 0);
        let words = "aabbccdd:11223344:55667788:99aabbcc";
        assert_eq!(words, legacy.uuid_string());
        assert!(same_uuid_text(&v0, &parse_uuid(words).unwrap()));
        assert!(!same_uuid_text(&v0, &legacy.uuid_bytes()));
    }

    #[test]
    fn conf_array_lines_follow_config_c_ident_rules() {
        // 全同字节的分组：parse_uuid 的 BE 折叠与 map_superblock_uuid 的 LE 折叠得出同一个
        // u32，单测里就不用再管组内字节逆序（uuid.c:83-112/super1.c:961-968）。
        let uuid = [0xaaaa_aaaau32, 0xbbbb_bbbb, 0xcccc_cccc, 0xdddd_dddd];
        let text = "aaaaaaaa:bbbbbbbb:cccccccc:dddddddd";
        let lines: Vec<String> = [
            format!("ARRAY /dev/md/9 metadata=1.2 name=host:9 UUID={text}"),
            "ARRAY /dev/md/data-0 devices=/dev/sda1,/dev/sdb1 name=data-0".to_string(),
            "ARRAY md_pretty super-minor=7".to_string(),
            "ARRAY /dev/md/3 super-minor=65534".to_string(),
        ]
        .into_iter()
        .collect();
        // conf_field：字段名大小写无关，取第一个命中值；不是字段时不算。
        let rest = "metadata=1.2 name=host:9 UUID=aaaa:bbbb";
        assert_eq!(conf_field(rest, "uuid").as_deref(), Some("aaaa:bbbb"));
        assert_eq!(conf_field(rest, "UUID"), conf_field(rest, "uuid"));
        assert_eq!(conf_field(rest, "metadata").as_deref(), Some("1.2"));
        assert_eq!(conf_field(rest, "level"), None);
        // conf_super_minor：config.c:558-566 要 strtol 吃完整串且非负，65534 又是 UnSet。
        for (field, want) in [
            ("super-minor=9", Some(9)),
            ("super-minor=0", Some(0)),
            ("super-minor=07", Some(7)),
            ("super-minor=", None),
            ("super-minor=9x", None),
            ("super-minor=-1", None),
            ("super-minor=65534", None),
        ] {
            assert_eq!(conf_super_minor(field), want, "{field}");
        }
        // conf_devname_token：config.c:546-548 的 “/开头或不含=” 不限于行首。
        assert_eq!(
            conf_devname_token("devices=/dev/sda /dev/md/9").as_deref(),
            Some("/dev/md/9")
        );
        assert_eq!(conf_devname_token("UUID=1").as_deref(), None);
        // conf_name_is_free：行首设备名与 super-minor= 占名，name= 不算（config.c:574-576）。
        assert!(!conf_name_is_free_in(&lines, "9"));
        assert!(!conf_name_is_free_in(&lines, "md9"));
        assert!(!conf_name_is_free_in(&lines, "/dev/md/9"));
        assert!(!conf_name_is_free_in(&lines, "data-0"));
        assert!(!conf_name_is_free_in(&lines, "7"), "super-minor=7 也算占");
        assert!(
            conf_name_is_free_in(&lines[3..4], "65534"),
            "super-minor=65534 就是没写"
        );
        assert!(
            !conf_name_is_free_in(&lines[3..4], "3"),
            "同一行的 /dev/md/3 仍占名"
        );
        assert!(conf_name_is_free_in(&lines, "host:9"), "name= 不参与占名");
        assert!(
            conf_name_is_free_in(&["POLICY domain=x".to_string()], "9"),
            "非 ARRAY 行不看"
        );
        // conf_match_path：uuid 不同、super-minor 不同、没身份信息都不算命中。
        assert_eq!(
            conf_match_path_in(&lines[..1], uuid, -1).as_deref(),
            Some("/dev/md/9")
        );
        assert_eq!(
            conf_match_path_in(&lines[..1], [0u32; 4], -1),
            None,
            "UUID 不匹配"
        );
        assert_eq!(
            conf_match_path_in(&lines[1..2], uuid, -1).as_deref(),
            Some("/dev/md/data-0"),
            "devices= 就是身份信息（devname 传 NULL 时那一关不比）"
        );
        assert_eq!(
            conf_match_path_in(&lines[2..3], uuid, 7),
            None,
            "相对路径不能当 path"
        );
        assert_eq!(
            conf_match_path_in(&lines[2..3], uuid, 8),
            None,
            "super-minor 不同"
        );
        assert_eq!(
            conf_match_path_in(&lines[3..4], uuid, 3),
            None,
            "只有 devname 而无 uuid/devices/super-minor 不算匹配"
        );
        let mut twice = lines[..1].to_vec();
        twice.push(format!("ARRAY /dev/md/10 UUID={text}"));
        assert_eq!(
            conf_match_path_in(&twice, uuid, -1),
            None,
            "config.c:1305 同时命中两行就放弃"
        );
    }

    #[test]
    fn size_chunk_and_layout_parsers_reject_malformed_input() {
        // 数量类参数：必须为正整数，缺省合法
        assert!(parse_count(Some("0"), "--raid-disks").is_err());
        assert!(parse_count(Some("abc"), "--raid-disks").is_err());
        assert_eq!(parse_count(None, "--raid-disks").unwrap(), None);
        // 大小解析：非法数字与非法单位被拒，单位换算正确
        assert!(parse_size_sectors("abc", "size").is_err());
        assert!(parse_size_sectors("12zz", "size").is_err());
        assert!(parse_size_sectors("18446744073709551616", "size").is_err());
        assert_eq!(parse_size_sectors("128", "size").unwrap(), 256);
        assert_eq!(parse_size_sectors("128s", "size").unwrap(), 128);
        // 后缀只有大写 K/M/G/T 和 s（util.c:351-390），小写 g 是非法值；前导空白被
        // strtoll 跳过，尾随空白会让 endptr 停在非法位置而判非法。
        assert_eq!(parse_size_sectors("4G", "size").unwrap(), 4 * 2048 * 1024);
        assert!(parse_size_sectors("4g", "size").is_err());
        assert_eq!(parse_size_sectors(" 16384", "size").unwrap(), 32768);
        assert!(parse_size_sectors("16384 ", "size").is_err());
        assert!(parse_size_sectors("0", "size").is_err());
        // chunk：解析阶段只保证≥ 8 扇区且为偶数（mdadm.c:371-387），非 2 的幂必须放行，
        // 由内核 RUN_ARRAY 拒绝并补上 chunk 提示（Create.c:1300）。
        assert!(parse_chunk(Some("3k"), 5).is_err());
        assert!(parse_chunk(Some("0"), 5).is_err());
        assert_eq!(parse_chunk(Some("100"), 5).unwrap(), 200);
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

    /// config.c:1192-1214 match_oneof()：逗号分隔的 fnmatch(pattern, name, FNM_PATHNAME)
    /// 列表，任一命中即算数。FNM_PATHNAME 下 ‘*’ 不跨 ‘/’，所以整条路径要按段比、段数
    /// 必须相等（Assemble.c:243-251 的 “%s is not one of %s” 就靠它）。
    #[test]
    fn match_oneof_follows_fnmatch_pathname() {
        assert!(match_oneof("/dev/loop19", "/dev/loop19"));
        assert!(match_oneof("/dev/loop*,/dev/sda", "/dev/loop201"));
        assert!(match_oneof("/dev/md/?", "/dev/md/3"));
        assert!(match_oneof("/dev/loop[0-9][0-9]", "/dev/loop19"));
        // ‘*’ 不跨 ‘/’：/dev/* 匹配不了 /dev/md/3，段数不同也不行。
        assert!(!match_oneof("/dev/*", "/dev/md/3"));
        assert!(!match_oneof("/dev/loop[0-9]", "/dev/loop19"));
        assert!(!match_oneof("/dev/loop19,", "/dev/loop20"));
        // config.c:582 对 `devices=` 是 xstrdup("")，非 NULL 也算身份，但什么盘都匹不上。
        assert!(match_oneof("", ""));
        assert!(!match_oneof("", "/dev/loop1"));
    }

    /// mdadm.c:1738-1739 传给 Assemble 的 ident 只来自 ARRAY 行：命令行的 --uuid/--name/
    /// --super-minor 不参与 ARRAY 行分派，阵列名换成行里第一个 token，autof 行内有值才
    /// 顶掉命令行（mdadm.c:1722-1723）。
    #[test]
    fn scan_line_command_replaces_command_line_identity() {
        fn command(args: &[&str]) -> MdCommand {
            MdCommand::parse(&args.iter().map(|item| item.to_string()).collect::<Vec<_>>()).unwrap()
        }
        let base = command(&[
            "--assemble",
            "--scan",
            "--uuid=11111111:22222222:33333333:44444444",
            "--super-minor=9",
            "-c",
            "/dev/null",
        ]);
        let array = ConfArray {
            devname: Some("/dev/md101".into()),
            uuid: Some([7u8; 16]),
            super_minor: Some(101),
            devices: Some("/dev/loop19,/dev/loop20".into()),
            bitmap_file: None,
            spare_group: None,
            spare_disks: 0,
            member: None,
            container: None,
            autof: 0,
        };
        let sub = scan_line_command(&base, &array);
        assert_eq!(sub.devices, vec!["/dev/md101".to_string()]);
        assert_eq!(sub.member_devices(), Vec::<&str>::new());
        assert_eq!(
            sub.option("--uuid"),
            Some("07070707:07070707:07070707:07070707")
        );
        assert_eq!(sub.option("--super-minor"), Some("101"));
        // 行里没写身份时只能靠阵列名，不能把命令行的 --uuid 漏进去。
        let bare = ConfArray {
            uuid: None,
            super_minor: None,
            ..array
        };
        let sub = scan_line_command(&base, &bare);
        assert_eq!(sub.option("--uuid"), None);
        assert_eq!(sub.option("--super-minor"), None);
    }

    /// 一次 Assemble 调用必须折叠成上游的 (rv, stdout, stderr)：候选的 RaidError 不能
    /// 打断 scan_assemble 的循环，非 Command 变体按 mdadm.rs 的渲染取文案。
    #[test]
    fn capture_assemble_folds_errors_into_upstream_triple() {
        fn command(args: &[&str]) -> MdCommand {
            MdCommand::parse(&args.iter().map(|item| item.to_string()).collect::<Vec<_>>()).unwrap()
        }
        // Assemble.c 之外的那道门（mdadm.c:1414-1416）：RaidError::Command 原样取文案。
        let (code, stdout, stderr) = capture_assemble(
            &command(&["--assemble", "/dev/md0", "--no-degraded"]),
            &mut AssemblyScope::default(),
        );
        assert_eq!((code, stdout.as_str()), (1, ""));
        assert_eq!(
            stderr,
            "mdadm: --no-degraded not meaningful without a --scan assembly.\n"
        );
        // --readonly 没配 --run/--scan 是候选自己的限制（RaidError::Usage → exit 2）。
        let (code, _, stderr) = capture_assemble(
            &command(&["--assemble", "/dev/md0", "--readonly"]),
            &mut AssemblyScope::default(),
        );
        assert_eq!(code, 2);
        assert!(stderr.starts_with("raidman-mdadm: "), "{stderr}");
    }

    #[test]
    fn conf_array_identity_gate_matches_arrayline() {
        // config.c:633-636：uuid/devices/super-minor/(container&&member) 四选一；name= 在
        // config.c:574-576 被丢弃，所以不算；非 32 位十六进制的 uuid 走 “bad uuid”，
        // uuid_set 仍为 0（uuid.c:83-112）。
        for (rest, want) in [
            // 24 个十六进制位 → parse_uuid 返 0，config.c:556 只打 “bad uuid”，uuid_set 仍为 0。
            ("/dev/md/0 uuid=aaaaaaaa:bbbb:cccc:dddd:eeee", false),
            ("/dev/md/0 uuid=aaaaaaaa:bbbbbbbb:cccccccc:dddddddd", true),
            ("/dev/md/0 UUID=AAAAAAAA-BBBBBBBB-CCCCCCCC-DDDDDDDD", true),
            ("/dev/md/0 devices=/dev/sda1", true),
            // config.c:582 是 xstrdup(w+8)，空串也非 NULL，所以 `devices=` 就算身份。
            ("/dev/md/0 devices=", true),
            ("/dev/md/0 super-minor=7", true),
            ("/dev/md/0 super-minor=65534", false),
            ("/dev/md/0 super-minor=x", false),
            ("/dev/md/0 name=host:0", false),
            ("/dev/md/0 level=raid1 disks=2", false),
            ("member=0 container=/dev/md0", true),
            ("member=0", false),
            ("container=/dev/md0", false),
        ] {
            assert_eq!(conf_array_has_identity(rest), want, "{rest}");
        }
    }

    #[test]
    fn conf_verify_devnames_reports_only_the_first_duplicate() {
        let good = "aaaaaaaa:bbbbbbbb:cccccccc:dddddddd".to_string();
        let other = "11111111:22222222:33333333:44444444".to_string();
        let lines: Vec<String> = [
            format!("ARRAY /dev/md/0 uuid={good}"),
            format!("ARRAY /dev/md/0 uuid={other}"),
            "ARRAY /dev/md/1 uuid=33333333:44444444:55555555:66666666".to_string(),
            "ARRAY /dev/md/1 uuid=77777777:88888888:99999999:aaaaaaaa".to_string(),
        ]
        .into_iter()
        .collect();
        // 两行都有 uuid= → 用 __fname_from_uuid 的 “UUID-” 形式，且第一对命中后就 return。
        assert_eq!(
            conf_duplicate_devname_note(&lines).as_deref(),
            Some(
                "mdadm: Devices UUID-aaaaaaaa:bbbbbbbb:cccccccc:dddddddd and \
                 UUID-11111111:22222222:33333333:44444444 have the same name: /dev/md/0\n"
            )
        );
        // 只有一行带 uuid → “Device <name> given twice in config file”。
        let one_uuid = vec![
            format!("ARRAY /dev/md/2 uuid={good}"),
            "ARRAY /dev/md/2 devices=/dev/sda1".to_string(),
        ];
        assert_eq!(
            conf_duplicate_devname_note(&one_uuid).as_deref(),
            Some("mdadm: Device /dev/md/2 given twice in config file\n")
        );
        // 无身份信息的行不入 mddevlist；<ignore> 不参与比对；非 ARRAY 行不看。
        assert_eq!(
            conf_duplicate_devname_note(&[
                "ARRAY /dev/md/3 name=x".to_string(),
                "ARRAY /dev/md/3 name=y".to_string(),
            ]),
            None
        );
        assert_eq!(
            conf_duplicate_devname_note(&[
                "ARRAY <ignore> devices=/dev/sda".to_string(),
                "ARRAY <ignore> devices=/dev/sdb".to_string(),
            ]),
            None
        );
        assert_eq!(
            conf_duplicate_devname_note(&[
                "ARRAY /dev/md/4 devices=/dev/sda".to_string(),
                "POLICY /dev/md/4 devices=/dev/sdb".to_string(),
            ]),
            None
        );
    }

    #[test]
    fn monitor_delay_falls_back_to_conf_before_sixty() {
        // config.c:722-730 + 1072-1076：static monitor_delay 只在 ==0 时赋值，所以多个
        // MONITORDELAY 行里只有第一个非零词生效；0 / 非数字都算没配（mdadm.c:1575 返 60）。
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("delay.conf");
        fs::write(
            &path,
            "MONITORDELAY 0\nMAILADDR root\nMonitordelay 13\nMONITORDELAY 99\n",
        )
        .unwrap();
        assert_eq!(config_monitor_delay(path.to_str()), Some(13));
        // config.c:105-121 match_keyword 是 “行首词是关键字的前缀”，所以下划线写法不认。
        let under = directory.path().join("under.conf");
        fs::write(&under, "monitor_delay 13\n").unwrap();
        assert_eq!(config_monitor_delay(under.to_str()), None);
        let zero = directory.path().join("zero.conf");
        fs::write(&zero, "MONITORDELAY abc\nMONITORDELAY 0\n").unwrap();
        assert_eq!(config_monitor_delay(zero.to_str()), None);
        assert_eq!(config_monitor_delay(Some("/dev/null")), None);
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

    #[test]
    fn mdstat_component_lookup_only_matches_devname_slots() {
        // 上游 mdstat_by_component()：只认 name[slot] 形态的成员，级别词、图案和
        // (W) 都不能误匹配。
        let text = "Personalities : [raid1] \nmd125 : inactive loop11[2]\n      64512 blocks super 1.2\n\nmd127 : active (W) raid1 loop2[0] sda[1](F)\n      64512 blocks super 1.2 [2/1] [U_]\n\nunused devices: <none>\n";
        assert_eq!(
            mdstat_array_of_component(text, "loop11").as_deref(),
            Some("md125")
        );
        assert_eq!(
            mdstat_array_of_component(text, "loop2").as_deref(),
            Some("md127")
        );
        assert_eq!(
            mdstat_array_of_component(text, "sda").as_deref(),
            Some("md127")
        );
        assert_eq!(mdstat_array_of_component(text, "raid1"), None);
        assert_eq!(mdstat_array_of_component(text, "W"), None);
        assert_eq!(mdstat_array_of_component(text, "md127"), None);
    }

    #[test]
    fn incremental_entry_gates_match_upstream_messages() {
        // 上游 mdadm.c:1653-1666 与 Incremental.c:1667 的四道前置校验：退出码都是 1，
        // 而不是选项阶段的 2。
        let with_device = execute_args(&[
            "--incremental".into(),
            "--scan".into(),
            "--run".into(),
            "/dev/md0".into(),
        ])
        .unwrap_err();
        assert_eq!(with_device.exit_code(), 1);
        assert!(with_device
            .to_string()
            .contains("In --incremental mode, a device cannot be given with --scan."));

        let without_run = execute_args(&["--incremental".into(), "--scan".into()]).unwrap_err();
        assert_eq!(without_run.exit_code(), 1);
        assert!(without_run
            .to_string()
            .contains("--incremental --scan meaningless without --run."));

        let scan_fail = execute_args(&[
            "--incremental".into(),
            "--scan".into(),
            "--run".into(),
            "--fail".into(),
        ])
        .unwrap_err();
        assert_eq!(scan_fail.exit_code(), 1);
        assert!(scan_fail
            .to_string()
            .contains("--incremental --scan --fail not supported."));

        let as_file = execute_args(&["--incremental".into(), "--fail".into(), "/dev/sdb".into()])
            .unwrap_err();
        assert_eq!(as_file.exit_code(), 1);
        assert!(as_file
            .to_string()
            .contains("incremental removal requires a kernel device name, not a file: /dev/sdb"));

        // mdadm.c:912-917：短 -f 与 --remove 在 incremental 里和 --fail 同属 devmode='f'，
        // 都该进 IncrementalRemove()（长 --force 则在解析期就被拒，见 cli-compat）。
        for alias in ["-f", "--remove"] {
            let aliased = execute_args(&["--incremental".into(), alias.into(), "/dev/sdb".into()])
                .unwrap_err();
            assert_eq!(aliased.exit_code(), 1, "{alias} 应走 incremental 判坏分支");
            assert!(
                aliased.to_string().contains(
                    "incremental removal requires a kernel device name, not a file: /dev/sdb"
                ),
                "{alias} 没被当成 --fail: {aliased}"
            );
        }
        let scan_removed = execute_args(&[
            "--incremental".into(),
            "--scan".into(),
            "--run".into(),
            "--remove".into(),
        ])
        .unwrap_err();
        assert_eq!(scan_removed.exit_code(), 1);
        assert!(scan_removed
            .to_string()
            .contains("--incremental --scan --fail not supported."));

        // --run 在 monitor 模式里不被接受（mdadm.c:1185-1192 的名单门，退 2），
        // 单独给出时是 misc 的启动阵列动作而不是用法错误。
        let monitor = execute_args(&[
            "--monitor".into(),
            "--run".into(),
            "/dev/md0".into(),
            "--oneshot".into(),
            "--test".into(),
        ])
        .unwrap_err();
        assert_eq!(monitor.exit_code(), 2);
        assert!(monitor
            .to_string()
            .contains(":option --run not valid in monitor mode"));
    }

    /// count_active 的 devmap 行距来自**调用方**，不是元数据自己：super1.c:979 与
    /// super0.c:417 的 `map_disks = info->array.raid_disks` 取的是 memset 之前的值。两边
    /// 下标含义还不同（1.x 用 role、0.90 用盘表位置），clamp 与错位都要锁住。
    #[test]
    fn inc_slot_row_clamps_to_caller_raid_disks() {
        let members = (0..4u16)
            .map(|role| NewMember {
                dev_number: role as u32,
                role: Some(role),
                device_uuid: [0; 16],
                devflags: 0,
            })
            .collect::<Vec<_>>();
        let v1 = Superblock::create(
            [1u8; 16],
            "x".into(),
            5,
            0,
            1024,
            512,
            4,
            4,
            2048,
            2,
            &members,
        );
        let meta = IncMeta {
            superblock: v1,
            legacy: None,
            minor: 2,
            clustered: false,
        };
        assert_eq!(meta.slot_row(4), vec![1, 1, 1, 1]);
        // 行距被第一台设备钉成 2 时，角色 2/3 写不进这一行（上游是真越界写，候选 clamp）。
        assert_eq!(meta.slot_row(2), vec![1, 1]);
        assert_eq!(meta.slot_row(0), Vec::<u8>::new());

        let legacy = Super0::create(&Super0Create {
            uuid: [1, 2, 3, 4],
            level: 1,
            layout: 0,
            size_kib: 1024,
            chunk_bytes: 0,
            raid_disks: 2,
            nr_disks: 2,
            md_minor: 9,
            clean: true,
            active_disks: 2,
            working_disks: 2,
            failed_disks: 0,
            spare_disks: 0,
        })
        .expect("几何有效")
        .for_device(&Super0Disk {
            number: 0,
            raid_disk: 0,
            state: DISK0_ACTIVE | DISK0_SYNC,
            ..Default::default()
        })
        // 只写 SYNC 不写 ACTIVE 的那一格不算（super0.c:471 要求两位都在）。
        .for_device(&Super0Disk {
            number: 1,
            raid_disk: 1,
            state: DISK0_SYNC,
            ..Default::default()
        })
        // raid_disk 写 0 但盘表下标是 4：0.90 的行按盘表下标落格，不按 raid_disk。
        .for_device(&Super0Disk {
            number: 4,
            raid_disk: 0,
            state: DISK0_ACTIVE | DISK0_SYNC,
            ..Default::default()
        });
        let meta = IncMeta {
            superblock: legacy.to_assembly_superblock(),
            legacy: Some(legacy),
            minor: 90,
            clustered: false,
        };
        assert_eq!(meta.slot_row(6), vec![1, 0, 0, 0, 1, 0]);
        assert_eq!(meta.slot_row(2), vec![1, 0]);
        // 比盘表还宽的行，多出来那几格保持 calloc 的 0（super0.c:468 的循环只到 MD_SB_DISKS）。
        assert_eq!(meta.slot_row(29).len(), 29);
    }

    /// guess_super_type() 返回后 st 的版本就钉死了（super1.c:2246-2253 的 bestvers、
    /// super0.c:1072-1077 的盘上 minor_version），count_active/find_reject 再读别的盘也不
    /// 会换版本；0.90 盘上写 9 时后续 load_super0 要先整块反序。
    #[test]
    fn inc_pinned_layout_keeps_the_guessed_version() {
        let v1 = Superblock::create([1u8; 16], "x".into(), 1, 0, 1024, 512, 2, 2, 2048, 0, &[]);
        let meta = IncMeta {
            superblock: v1,
            legacy: None,
            minor: 1,
            clustered: false,
        };
        assert!(matches!(meta.pinned_layout(), ForcedLayout::Super1(1)));

        let mut legacy = Super0::create(&Super0Create {
            uuid: [1, 2, 3, 4],
            level: 1,
            layout: 0,
            size_kib: 1024,
            chunk_bytes: 0,
            raid_disks: 2,
            nr_disks: 2,
            md_minor: 9,
            clean: true,
            active_disks: 2,
            working_disks: 2,
            failed_disks: 0,
            spare_disks: 0,
        })
        .expect("几何有效");
        assert_eq!(legacy.minor_version, 90);
        let meta = IncMeta {
            superblock: legacy.to_assembly_superblock(),
            legacy: Some(legacy.clone()),
            minor: 90,
            clustered: false,
        };
        assert!(matches!(meta.pinned_layout(), ForcedLayout::Super0(90)));
        // 盘上是 -e 0.9 那套反序写法时，钉住的版本也要跟着是 9，不能退回 90。
        legacy.minor_version = 9;
        let meta = IncMeta {
            superblock: legacy.to_assembly_superblock(),
            legacy: Some(legacy),
            minor: 90,
            clustered: false,
        };
        assert!(matches!(meta.pinned_layout(), ForcedLayout::Super0(9)));
    }

    /// sysfs_init(mdi, fd, NULL)（sysfs.c:100-124）：不是块设备、或者
    /// /sys/block/<devnm>/md 不是目录都算失败，整次 sysfs_read 给 NULL；
    /// Incremental.c:387 的 `if (!sra) { rv = 2; }` 就是这么落地的。
    #[test]
    fn inc_sysfs_read_needs_an_md_block_device() {
        let path = std::env::temp_dir().join(format!("raidman-inc-sysfs-{}", std::process::id()));
        fs::write(&path, b"x").expect("临时文件");
        let file = File::open(&path).expect("打开临时文件");
        assert!(inc_devnm(&file).is_none());
        assert!(inc_sysfs_read(&file).is_none());
        let _ = fs::remove_file(&path);
    }
}
