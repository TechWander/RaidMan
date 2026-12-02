use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::error::{RaidError, Result};

const MD_MAJOR: libc::c_ulong = 9;
const IOC_NRBITS: libc::c_ulong = 8;
const IOC_TYPEBITS: libc::c_ulong = 8;
const IOC_SIZEBITS: libc::c_ulong = 14;
const IOC_NRSHIFT: libc::c_ulong = 0;
const IOC_TYPESHIFT: libc::c_ulong = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: libc::c_ulong = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: libc::c_ulong = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_NONE: libc::c_ulong = 0;
const IOC_WRITE: libc::c_ulong = 1;
const IOC_READ: libc::c_ulong = 2;

const fn ioctl_request(
    direction: libc::c_ulong,
    number: libc::c_ulong,
    size: libc::c_ulong,
) -> libc::c_ulong {
    (direction << IOC_DIRSHIFT)
        | (size << IOC_SIZESHIFT)
        | (MD_MAJOR << IOC_TYPESHIFT)
        | (number << IOC_NRSHIFT)
}

pub const GET_ARRAY_INFO: libc::c_ulong = ioctl_request(IOC_READ, 0x11, 72);
pub const GET_DISK_INFO: libc::c_ulong = ioctl_request(IOC_READ, 0x12, 20);
// mdu_bitmap_file_t 只有一个 char pathname[64]，Detail.c 用它区分外部位图文件。
pub const GET_BITMAP_FILE: libc::c_ulong = ioctl_request(IOC_READ, 0x15, 64);
pub const ADD_NEW_DISK: libc::c_ulong = ioctl_request(IOC_WRITE, 0x21, 20);
pub const HOT_REMOVE_DISK: libc::c_ulong = ioctl_request(IOC_NONE, 0x22, 0);
pub const SET_ARRAY_INFO: libc::c_ulong = ioctl_request(IOC_WRITE, 0x23, 72);
pub const SET_DISK_FAULTY: libc::c_ulong = ioctl_request(IOC_NONE, 0x29, 0);
pub const RUN_ARRAY: libc::c_ulong = ioctl_request(IOC_WRITE, 0x30, 12);
pub const STOP_ARRAY: libc::c_ulong = ioctl_request(IOC_NONE, 0x32, 0);
pub const STOP_ARRAY_RO: libc::c_ulong = ioctl_request(IOC_NONE, 0x33, 0);
pub const RESTART_ARRAY_RW: libc::c_ulong = ioctl_request(IOC_NONE, 0x34, 0);
const BLKGETSIZE64: libc::c_ulong = 0x80081272;

pub const LEVEL_MULTIPATH: i32 = -4;
pub const LEVEL_LINEAR: i32 = -1;
pub const DISK_FAULTY: i32 = 1 << 0;
pub const DISK_ACTIVE: i32 = 1 << 1;
pub const DISK_SYNC: i32 = 1 << 2;
pub const DISK_REMOVED: i32 = 1 << 3;
pub const DISK_WRITEMOSTLY: i32 = 1 << 9;
pub const DISK_FAILFAST: i32 = 1 << 10;
pub const DISK_JOURNAL: i32 = 1 << 18;
pub const ROLE_JOURNAL: i32 = 0xfffd;

/// GET_ARRAY_INFO 返回的 array.state 位序（md_p.h）：Detail.c 按这几位判断
/// 阵列是否 clean、是否集群、以及有没有内部位图。
pub const SB_CLEAN: i32 = 1 << 0;
pub const SB_CLUSTERED: i32 = 1 << 5;
pub const SB_BITMAP_PRESENT: i32 = 1 << 8;

#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct ArrayInfo {
    pub major_version: i32,
    pub minor_version: i32,
    pub patch_version: i32,
    pub ctime: u32,
    pub level: i32,
    pub size: i32,
    pub nr_disks: i32,
    pub raid_disks: i32,
    pub md_minor: i32,
    pub not_persistent: i32,
    pub utime: u32,
    pub state: i32,
    pub active_disks: i32,
    pub working_disks: i32,
    pub failed_disks: i32,
    pub spare_disks: i32,
    pub layout: i32,
    pub chunk_size: i32,
}

impl ArrayInfo {
    pub fn chunk_size_sectors(&self) -> u32 {
        self.chunk_size.max(0) as u32 / 512
    }
}

#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct DiskInfo {
    pub number: i32,
    pub major: i32,
    pub minor: i32,
    pub raid_disk: i32,
    pub state: i32,
}

#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct ArrayParam {
    pub personality: i32,
    pub chunk_size: i32,
    pub max_fault: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceNumber {
    pub major: u32,
    pub minor: u32,
}

fn device_path_error(path: &Path, action: &str, error: io::Error) -> RaidError {
    match error.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR) => RaidError::DeviceNotFound(path.display().to_string()),
        Some(libc::EACCES | libc::EPERM) => {
            RaidError::PermissionDenied(format!("无法{action} {}: {error}", path.display()))
        }
        _ => RaidError::Validation(format!("无法{action} {}: {error}", path.display())),
    }
}

fn block_metadata(path: &Path) -> Result<fs::Metadata> {
    let metadata = fs::metadata(path).map_err(|error| device_path_error(path, "访问", error))?;
    if !metadata.file_type().is_block_device() {
        return Err(RaidError::NotBlockDevice(path.display().to_string()));
    }
    Ok(metadata)
}

fn ioctl_error(operation: &str, error: io::Error) -> RaidError {
    if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
        RaidError::PermissionDenied(format!("{operation}: {error}"))
    } else {
        RaidError::Command {
            code: 1,
            stderr: format!("raidman-mdadm: {operation}: {error}"),
        }
    }
}

impl DeviceNumber {
    pub fn from_path(path: &Path) -> Result<Self> {
        let metadata = block_metadata(path)?;
        Self::from_rdev(metadata.rdev())
    }

    pub fn from_rdev(device: u64) -> Result<Self> {
        Ok(Self {
            major: (((device & 0x00000000000fff00) >> 8) | ((device >> 32) & !0xfff)) as u32,
            minor: ((device & 0x00000000000000ff) | ((device >> 12) & !0xff)) as u32,
        })
    }

    pub fn as_dev_t(self) -> libc::dev_t {
        libc::makedev(self.major, self.minor)
    }
}

pub fn open_block(path: &Path, exclusive: bool) -> Result<File> {
    block_metadata(path)?;
    let mut flags = libc::O_RDWR | libc::O_CLOEXEC;
    if exclusive {
        flags |= libc::O_EXCL;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|error| device_path_error(path, "以读写方式打开", error))
}

pub fn open_block_readonly(path: &Path) -> Result<File> {
    block_metadata(path)?;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| device_path_error(path, "读取", error))
}

pub fn open_block_readonly_direct(path: &Path) -> Result<File> {
    block_metadata(path)?;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECT)
        .open(path)
        .map_err(|error| device_path_error(path, "直接读取", error))
}

pub fn open_block_readonly_exclusive(path: &Path) -> Result<File> {
    block_metadata(path)?;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_CLOEXEC | libc::O_EXCL)
        .open(path)
        .map_err(|error| device_path_error(path, "独占读取", error))
}

pub fn block_size_sectors(file: &File) -> Result<u64> {
    let numbers = DeviceNumber::from_rdev(file.metadata()?.rdev())?;
    let sysfs = format!("/sys/dev/block/{}:{}/size", numbers.major, numbers.minor);
    if let Ok(value) = fs::read_to_string(sysfs) {
        if let Ok(sectors) = value.trim().parse::<u64>() {
            return Ok(sectors);
        }
    }
    let mut bytes: u64 = 0;
    let result = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut bytes as *mut u64) };
    if result < 0 {
        return Err(RaidError::Io(io::Error::last_os_error()));
    }
    Ok(bytes / 512)
}

/// 上游 map_dev() 的等价物：按内核设备号反查块设备名并拼成 /dev 路径。上游会遍历
/// /dev 取最短名字，这里走 /sys/dev/block 符号链接，结果与常规设备节点一致。
pub fn block_device_path(major: u32, minor: u32) -> Option<String> {
    if major == 0 && minor == 0 {
        return None;
    }
    let target = fs::read_link(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    let label = target.file_name()?.to_str()?;
    (!label.is_empty()).then(|| format!("/dev/{label}"))
}

fn ioctl_result(operation: &str, result: libc::c_int) -> Result<()> {
    if result < 0 {
        Err(ioctl_error(operation, io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

/// GET_BITMAP_FILE：外部位图文件路径。内核不支持、未启用外部位图或
/// 0.90.00 这类无该 ioctl 的阵列都返回 None，调用方按“没有外部位图”处理。
pub fn bitmap_file(file: &File) -> Option<String> {
    let mut buffer = [0u8; 64];
    let result = unsafe { libc::ioctl(file.as_raw_fd(), GET_BITMAP_FILE, buffer.as_mut_ptr()) };
    if result < 0 {
        return None;
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

pub fn get_array_info(file: &File) -> Result<ArrayInfo> {
    let mut info = ArrayInfo::default();
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            GET_ARRAY_INFO,
            &mut info as *mut ArrayInfo,
        )
    };
    ioctl_result("GET_ARRAY_INFO", result)?;
    Ok(info)
}

pub fn get_disk_info(file: &File, number: i32) -> Result<DiskInfo> {
    let mut disk = DiskInfo {
        number,
        ..DiskInfo::default()
    };
    let result =
        unsafe { libc::ioctl(file.as_raw_fd(), GET_DISK_INFO, &mut disk as *mut DiskInfo) };
    ioctl_result("GET_DISK_INFO", result)?;
    Ok(disk)
}

pub fn set_array_info(file: &File, major_version: i32, minor_version: i32) -> Result<()> {
    set_array_info_full(
        file,
        ArrayInfo {
            major_version,
            minor_version,
            ..ArrayInfo::default()
        },
    )
}

pub fn set_array_info_full(file: &File, info: ArrayInfo) -> Result<()> {
    let mut info = info;
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            SET_ARRAY_INFO,
            &mut info as *mut ArrayInfo,
        )
    };
    ioctl_result("SET_ARRAY_INFO", result)
}

pub fn add_new_disk(file: &File, disk: DiskInfo) -> Result<()> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), ADD_NEW_DISK, &disk as *const DiskInfo) };
    ioctl_result("ADD_NEW_DISK", result)
}

pub fn run_array(file: &File) -> Result<()> {
    let mut parameter = ArrayParam::default();
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            RUN_ARRAY,
            &mut parameter as *mut ArrayParam,
        )
    };
    ioctl_result("RUN_ARRAY", result)
}

pub fn stop_array(file: &File, readonly: bool) -> Result<()> {
    let request = if readonly { STOP_ARRAY_RO } else { STOP_ARRAY };
    for attempt in 0..25 {
        let result = unsafe { libc::ioctl(file.as_raw_fd(), request) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if request == STOP_ARRAY && error.raw_os_error() == Some(libc::EBUSY) && attempt + 1 < 25 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            continue;
        }
        return Err(ioctl_error("STOP_ARRAY", error));
    }
    unreachable!("STOP_ARRAY retry loop must return")
}

pub fn restart_array_rw(file: &File) -> Result<()> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), RESTART_ARRAY_RW) };
    ioctl_result("RESTART_ARRAY_RW", result)
}

pub fn set_disk_faulty(file: &File, device: DeviceNumber) -> Result<()> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), SET_DISK_FAULTY, device.as_dev_t()) };
    ioctl_result("SET_DISK_FAULTY", result)
}

pub fn hot_remove_disk(file: &File, device: DeviceNumber) -> Result<()> {
    for _ in 0..50 {
        let result = unsafe { libc::ioctl(file.as_raw_fd(), HOT_REMOVE_DISK, device.as_dev_t()) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EBUSY) {
            return Err(ioctl_error("HOT_REMOVE_DISK", error));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(RaidError::Command {
        code: 1,
        stderr: "raidman-mdadm: HOT_REMOVE_DISK: 设备仍忙".into(),
    })
}

pub fn ensure_md_module() {
    if Path::new("/sys/module/md_mod").exists() || Path::new("/sys/module/md").exists() {
        return;
    }
    for program in ["/sbin/modprobe", "/usr/sbin/modprobe", "modprobe"] {
        if Path::new(program).exists() || program == "modprobe" {
            let _ = std::process::Command::new(program).arg("md_mod").status();
            return;
        }
    }
}

pub fn ensure_md_device(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RaidError::Validation("阵列设备路径无效".into()))?;
    let Some(minor_text) = name.strip_prefix("md") else {
        return Err(RaidError::Validation(format!(
            "不支持的 md 设备路径: {}",
            path.display()
        )));
    };
    let minor = minor_text
        .parse::<u32>()
        .ok()
        .filter(|minor| *minor <= 255)
        .ok_or_else(|| RaidError::Validation(format!("无效的 md 次设备号: {name}")))?;
    if path.exists() {
        return Ok(path.to_path_buf());
    }
    ensure_md_module();
    let device = libc::makedev(MD_MAJOR as u32, minor);
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| RaidError::Validation("设备路径包含 NUL 字符".into()))?;
    let result = unsafe { libc::mknod(path_c.as_ptr(), libc::S_IFBLK | 0o600, device) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EEXIST) {
            if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
                return Err(RaidError::PermissionDenied(format!(
                    "无法创建 {}: {error}",
                    path.display()
                )));
            }
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("raidman-mdadm: 无法创建 {}: {error}", path.display()),
            });
        }
    }
    Ok(path.to_path_buf())
}

pub fn md_sysfs(name: &str) -> PathBuf {
    Path::new("/sys/block").join(name).join("md")
}

pub fn write_sysfs(name: &str, attribute: &str, value: impl AsRef<str>) -> Result<()> {
    write_sysfs_path(&md_sysfs(name).join(attribute), value)
}

pub fn write_sysfs_path(path: &Path, value: impl AsRef<str>) -> Result<()> {
    fs::write(path, value.as_ref().as_bytes()).map_err(|error| sysfs_write_error(path, error))
}

fn sysfs_write_error(path: &Path, error: io::Error) -> RaidError {
    if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
        RaidError::PermissionDenied(format!("写入 {} 失败: {error}", path.display()))
    } else {
        RaidError::Command {
            code: 1,
            stderr: format!("raidman-mdadm: 写入 {} 失败: {error}", path.display()),
        }
    }
}

pub fn write_sysfs_retry(
    name: &str,
    attribute: &str,
    value: impl AsRef<str>,
    attempts: usize,
) -> Result<()> {
    let path = md_sysfs(name).join(attribute);
    let attempts = attempts.max(1);
    for attempt in 0..attempts {
        match fs::write(&path, value.as_ref().as_bytes()) {
            Ok(()) => return Ok(()),
            Err(error) if attempt + 1 < attempts && error.raw_os_error() == Some(libc::EBUSY) => {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            Err(error) => return Err(sysfs_write_error(&path, error)),
        }
    }
    unreachable!("sysfs write attempts must be nonzero")
}

// 上游 Grow.c:2829 update_cache_size() 的需求量，三个单位换算必须逐级对齐：
// max(chunk, new_chunk) 字节 ×4 → /512 折成 512 字区块 → 与 critical section 地板值
// （16 + blocks/disks，同样是区块）取大 → /8 折成 4KiB 页。VM 实测 chunk=512K 的
// raid5 三盘扩四盘时内核回 `reshape: not enough stripes.  Needed 512` 与
// `couldn't update array info. -28`，512 正是 524288×4/512/8；把 /512 误写成 /512/512
// 会把需求压到 8 区块，使发起 reshape 的 sysfs/ioctl 写入被内核以 ENOSPC 拒绝。
fn reshape_stripe_cache_pages(chunk_size_bytes: u64, data_disks: u64, backup_blocks: u64) -> u64 {
    let mut cache = chunk_size_bytes.saturating_mul(4) / 512;
    if data_disks > 0 {
        cache = cache.max(16 + backup_blocks / data_disks);
    }
    cache / 8
}

pub fn ensure_reshape_stripe_cache(
    name: &str,
    chunk_size_bytes: u64,
    data_disks: u64,
    backup_blocks: u64,
) -> Result<()> {
    let required = reshape_stripe_cache_pages(chunk_size_bytes, data_disks, backup_blocks);
    let current = read_sysfs(name, "stripe_cache_size")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if current < required {
        // 上游同样写 cache+1，给内核留一页余量。
        write_sysfs(name, "stripe_cache_size", (required + 1).to_string())?;
    }
    Ok(())
}

pub fn read_sysfs(name: &str, attribute: &str) -> Option<String> {
    fs::read_to_string(md_sysfs(name).join(attribute))
        .ok()
        .map(|value| value.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_linux_device_numbers() {
        for (major, minor) in [(7, 9), (7, 10), (259, 0x12345)] {
            let device = libc::makedev(major, minor);
            let numbers = DeviceNumber::from_rdev(device as u64).unwrap();
            assert_eq!((numbers.major, numbers.minor), (major, minor));
            assert_eq!(numbers.as_dev_t(), device);
        }
    }

    #[test]
    fn converts_array_info_chunk_size_from_bytes_to_sectors() {
        let info = ArrayInfo {
            chunk_size: 524288,
            ..ArrayInfo::default()
        };
        assert_eq!(info.chunk_size_sectors(), 1024);
    }

    #[test]
    fn computes_reshape_stripe_cache_size() {
        // 上游 Grow.c:2839-2845：chunk 512K → 524288×4/512 = 4096 区块，已大于
        // 16 + 6144/3 = 2064，折成页 4096/8 = 512 —— 与 VM 内核报的
        // “reshape: not enough stripes.  Needed 512” 一致。
        assert_eq!(reshape_stripe_cache_pages(524_288, 3, 6144), 512);
        // critical section 更大时按备份量兜底：16 + 65536/4 = 16400 区块 = 2050 页。
        assert_eq!(reshape_stripe_cache_pages(524_288, 4, 65536), 2050);
        // 小 chunk（4K）时 chunk 项只有 4096×4/512 = 32 区块，仍按页折成 4。
        assert_eq!(reshape_stripe_cache_pages(4096, 4, 0), 4);
        assert_eq!(reshape_stripe_cache_pages(0, 0, 0), 0);
    }

    #[test]
    fn distinguishes_st_rdev_from_st_dev() {
        let metadata = fs::metadata("/dev/null").expect("/dev/null must exist");
        let numbers = DeviceNumber::from_rdev(metadata.rdev()).unwrap();
        assert_eq!((numbers.major, numbers.minor), (1, 3));
        assert_ne!(numbers.as_dev_t(), metadata.dev());
    }

    #[test]
    fn classifies_missing_and_non_block_devices() {
        let missing =
            DeviceNumber::from_path(Path::new("/dev/raidman-does-not-exist")).unwrap_err();
        assert!(matches!(missing, RaidError::DeviceNotFound(_)));

        let regular = open_block_readonly(Path::new("/dev/null")).unwrap_err();
        assert!(matches!(regular, RaidError::NotBlockDevice(_)));
    }
}
