use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::error::{RaidError, Result};

// libc::ioctl 的 request 参数是 libc 按目标 libc 定好的 Ioctl 别名：glibc 侧 c_ulong、
// musl 侧 c_int。ioctl 号按内核 md_u.h 的 _IO 编码算，始终落在 32 位内，所以先降到
// u32 再转该别名，四种 Linux 发布目标（x86_64/aarch64/armv7 的 gnu + x86_64 的 musl）共用。
const MD_MAJOR: u64 = 9;
const IOC_NRBITS: u64 = 8;
const IOC_TYPEBITS: u64 = 8;
const IOC_SIZEBITS: u64 = 14;
const IOC_NRSHIFT: u64 = 0;
const IOC_TYPESHIFT: u64 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u64 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u64 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_NONE: u64 = 0;
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;

const fn ioctl_request(direction: u64, number: u64, size: u64) -> libc::Ioctl {
    let raw = (direction << IOC_DIRSHIFT)
        | (size << IOC_SIZESHIFT)
        | (MD_MAJOR << IOC_TYPESHIFT)
        | (number << IOC_NRSHIFT);
    (raw as u32) as libc::Ioctl
}

pub const GET_ARRAY_INFO: libc::Ioctl = ioctl_request(IOC_READ, 0x11, 72);
pub const GET_DISK_INFO: libc::Ioctl = ioctl_request(IOC_READ, 0x12, 20);
// GET_BITMAP_FILE 的 cmd 编码带结构体长度：内核 md_p.h 的 mdu_bitmap_file_info 是
// char pathname[4096] + __u32 unknown[15] = 4156 字节。内核 md_ioctl_valid() 按完整
// cmd 比对，长度不符会直接 ENOTTY，所以这里必须用 4156 而不是 pathname 的 64。
pub const GET_BITMAP_FILE: libc::Ioctl = ioctl_request(IOC_READ, 0x15, 4156);
// md_u.h:32 SET_BITMAP_FILE = _IOW(MD_MAJOR, 0x2b, int)：参数直接是位图文件的 fd，-1 摘除。
pub const SET_BITMAP_FILE: libc::Ioctl = ioctl_request(IOC_WRITE, 0x2b, 4);
pub const ADD_NEW_DISK: libc::Ioctl = ioctl_request(IOC_WRITE, 0x21, 20);
pub const HOT_REMOVE_DISK: libc::Ioctl = ioctl_request(IOC_NONE, 0x22, 0);
pub const SET_ARRAY_INFO: libc::Ioctl = ioctl_request(IOC_WRITE, 0x23, 72);
pub const SET_DISK_FAULTY: libc::Ioctl = ioctl_request(IOC_NONE, 0x29, 0);
pub const RUN_ARRAY: libc::Ioctl = ioctl_request(IOC_WRITE, 0x30, 12);
pub const STOP_ARRAY: libc::Ioctl = ioctl_request(IOC_NONE, 0x32, 0);
pub const STOP_ARRAY_RO: libc::Ioctl = ioctl_request(IOC_NONE, 0x33, 0);
pub const RESTART_ARRAY_RW: libc::Ioctl = ioctl_request(IOC_NONE, 0x34, 0);
const BLKGETSIZE64: libc::Ioctl = 0x80081272u32 as libc::Ioctl;
const BLKSSZGET: libc::Ioctl = 0x1268u32 as libc::Ioctl;
// linux/blkpg.h:34 的 BLKPG = _IO(0x12,105)，子功能由 blkpg_ioctl_arg.op 选。
const BLKPG: libc::Ioctl = 0x1269u32 as libc::Ioctl;
const BLKPG_DEL_PARTITION: libc::c_int = 2;

/// util.c:1398 get_dev_sector_size()：BLKSSZGET 打不开就既不写 *sectsizep 也不返回 1，
/// 调用方（util.c:1533/1546 的分区表换算）于是跳过“按扇区大小折成 512 字节块”这一步。
pub fn device_sector_size(file: &File) -> Option<u64> {
    let mut size: libc::c_uint = 0;
    let result =
        unsafe { libc::ioctl(file.as_raw_fd(), BLKSSZGET, &mut size as *mut libc::c_uint) };
    (result == 0).then_some(u64::from(size))
}

/// util.c:1398 get_dev_sector_size() 的带 errno 版本：super-gpt.c:84 的 load_gpt()
/// 把 devname 原样传下来，ioctl 失败时要拿 `strerror(errno)` 补一句
/// “Cannot get sector size of %s: %s”，Option 版本给不出这个 errno。
pub fn device_sector_size_error(file: &File) -> std::result::Result<u64, io::Error> {
    let mut size: libc::c_uint = 0;
    let result =
        unsafe { libc::ioctl(file.as_raw_fd(), BLKSSZGET, &mut size as *mut libc::c_uint) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(size))
}

/// util.c:1421-1440 test_partition()：拿 BLKPG/BLKPG_DEL_PARTITION 删一个
/// `pno = 1<<30` 的假分区。整盘回 ENXIO（分区号不存在）、不支持该 ioctl 的
/// 普通文件回 ENOTTY，这两支都算“不是分区”；分区回 EINVAL 才算。与
/// policy.c:228-238 靠 `/sys/dev/block/M:m/partition` 的判法同果，但
/// super-intel-43.c:5395 的 load_super_imsm() 用的就是这条 ioctl。
pub fn test_partition(file: &File) -> bool {
    let mut partition = BlkpgPartition {
        start: 0,
        length: 0,
        pno: 1 << 30,
        devname: [0; 64],
        volname: [0; 64],
    };
    let mut arg = BlkpgIoctlArg {
        op: BLKPG_DEL_PARTITION,
        flags: 0,
        datalen: std::mem::size_of::<BlkpgPartition>() as libc::c_int,
        data: &mut partition as *mut BlkpgPartition as *mut libc::c_void,
    };
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            BLKPG,
            &mut arg as *mut BlkpgIoctlArg as *mut libc::c_void,
        )
    };
    if result == 0 {
        return false;
    }
    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    errno != libc::ENXIO && errno != libc::ENOTTY
}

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

/// 只取 strerror 文本：上游 pr_err 一律用 `strerror(errno)`，不带 Rust io::Error 的
/// “(os error N)” 后缀。自定义错误（没有 raw_os_error）退回 Display 文本。
pub(crate) fn strerror(error: &io::Error) -> String {
    let Some(errno) = error.raw_os_error() else {
        return error.to_string();
    };
    // SAFETY: strerror 对已知 errno 返回静态字符串，未知值返回 “Unknown error nnn”。
    let pointer = unsafe { glibc_strerror(errno) };
    if pointer.is_null() {
        return error.to_string();
    }
    unsafe { std::ffi::CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned()
}

/// RUN_ARRAY 的失败文案在上游是三处各写各的（Create.c:1294、Build.c:185、
/// Assemble.c:1288），共用 ioctl_error 的通用文本会泄露成 “raidman-mdadm: RUN_ARRAY: …”，
/// 所以把调用点差异收进参数。
pub enum RunArraySite {
    /// Create/Build：`mdadm: RUN_ARRAY failed: %s`，再按 chunk 是否 2 的幂追加一行
    /// cont_err（mdadm.h:1898 的 7 个空格前缀）。
    Create { chunk_sectors: u64, level: i32 },
    /// Assemble：`mdadm: failed to RUN_ARRAY %s: %s`，不看 chunk。
    Assemble { dev: String, level: i32 },
}

fn run_array_error(error: &io::Error, site: &RunArraySite) -> RaidError {
    let mut stderr = match site {
        RunArraySite::Create { .. } => format!("mdadm: RUN_ARRAY failed: {}\n", strerror(error)),
        RunArraySite::Assemble { dev, .. } => {
            format!("mdadm: failed to RUN_ARRAY {dev}: {}\n", strerror(error))
        }
    };
    // 上游两处都写了 `errno == 524 /* ENOTSUP */` 的 level 0 提示，但 Linux 的 ENOTSUP
    // 是 95，这个分支实际永不命中；为了逐字对齐仍按 524 比较。
    if error.raw_os_error() == Some(524) && site.level() == 0 {
        stderr.push_str(match site {
            RunArraySite::Create { .. } => {
                "       Please use --layout=original or --layout=alternate\n"
            }
            RunArraySite::Assemble { .. } => {
                "       Please use --update=layout-original or --update=layout-alternate\n"
            }
        });
    }
    if let RunArraySite::Create {
        chunk_sectors,
        level: _,
    } = site
    {
        // Create.c:1300/Build.c:187 用的是 `chunk & (chunk - 1)`，chunk_size 为 0 时
        // 表达式是 0，不会追加提示，所以这里也要先排掉 0。
        if *chunk_sectors != 0 && !chunk_sectors.is_power_of_two() {
            stderr.push_str("       Problem may be that chunk size is not a power of 2\n");
        }
    }
    RaidError::Command { code: 1, stderr }
}

impl RunArraySite {
    fn level(&self) -> i32 {
        match self {
            RunArraySite::Create { level, .. } | RunArraySite::Assemble { level, .. } => *level,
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
    // 内核只写 pathname[4096]，后面的 unknown[15] 是保留字段，只需保证缓冲区不小
    // 于 pathname 即可。
    let mut buffer = [0u8; 4096];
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

/// SET_BITMAP_FILE：把已经打开（O_RDWR）的位图文件挂到阵列上，fd 为 -1 时摘除外部位图。
/// 内核要求该文件只有传进来的这一个写引用（md.c:7380），否则返回 EBUSY；阵列正在
/// 同步/reshape 时也是 EBUSY（md.c:7343）。
pub fn set_bitmap_file(file: &File, fd: libc::c_int) -> std::result::Result<(), io::Error> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), SET_BITMAP_FILE, fd) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn get_array_info(file: &File) -> Result<ArrayInfo> {
    get_array_info_os(file).map_err(|error| ioctl_error("GET_ARRAY_INFO", error))
}

/// 保留 errno 的 GET_ARRAY_INFO：上游 Detail.c:101 用 ENODEV 区分“节点只是残留空壳”，
/// 其它 errno 走另一条文案，调用方需要原始 io::Error。
pub fn get_array_info_os(file: &File) -> std::result::Result<ArrayInfo, io::Error> {
    let mut info = ArrayInfo::default();
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            GET_ARRAY_INFO,
            &mut info as *mut ArrayInfo,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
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

pub fn set_array_info_full(file: &File, info: ArrayInfo) -> Result<()> {
    set_array_info_full_error(file, info).map_err(|error| ioctl_error("SET_ARRAY_INFO", error))
}

/// 同 `set_array_info_full`，但把 io::Error 交回调用方：Create.c:1216-1220 与
/// Build.c:109-111 的失败文案是两个不同的拼写，都要自己拼 strerror(errno)。
pub fn set_array_info_full_error(
    file: &File,
    mut info: ArrayInfo,
) -> std::result::Result<(), io::Error> {
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            SET_ARRAY_INFO,
            &mut info as *mut ArrayInfo,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 同上，只给超级块风格两个字段：start_array 的失败文案是
/// pr_err("failed to set array info for %s: %s")（Assemble.c:1048-1051）。
pub fn set_array_info_error(
    file: &File,
    major_version: i32,
    minor_version: i32,
) -> std::result::Result<(), io::Error> {
    set_array_info_full_error(
        file,
        ArrayInfo {
            major_version,
            minor_version,
            ..ArrayInfo::default()
        },
    )
}

pub fn add_new_disk(file: &File, disk: DiskInfo) -> Result<()> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), ADD_NEW_DISK, &disk as *const DiskInfo) };
    ioctl_result("ADD_NEW_DISK", result)
}

/// --assemble 的加盘不能走 ioctl_error 的通用文本：Assemble.c:1094-1097 拿到失败后只
/// 用 strerror(errno) 拼一句 “failed to add %s to %s: %s”，然后继续加下一台盘，errno
/// 本身还要参与 1098-1102 的 RAID0 layout 判定，所以这里把 io::Error 原样交回调用方。
pub fn add_new_disk_error(file: &File, disk: DiskInfo) -> std::result::Result<(), io::Error> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), ADD_NEW_DISK, &disk as *const DiskInfo) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn run_array(file: &File, site: RunArraySite) -> Result<()> {
    let mut parameter = ArrayParam::default();
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            RUN_ARRAY,
            &mut parameter as *mut ArrayParam,
        )
    };
    if result < 0 {
        return Err(run_array_error(&io::Error::last_os_error(), &site));
    }
    Ok(())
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

/// Manage.c:31-111 Manage_ro()：native 阵列的读写切换就是这两个 ioctl，上游把失败
/// 原因直接拼成 `strerror(errno)`，所以这里返回裸 errno 文本而不是候选自己的包装。
pub fn set_array_ro(file: &File, readonly: bool) -> std::result::Result<(), String> {
    let request = if readonly {
        STOP_ARRAY_RO
    } else {
        RESTART_ARRAY_RW
    };
    let result = unsafe { libc::ioctl(file.as_raw_fd(), request) };
    if result == 0 {
        return Ok(());
    }
    Err(strerror(&io::Error::last_os_error()))
}

pub fn set_disk_faulty(file: &File, device: DeviceNumber) -> Result<()> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), SET_DISK_FAULTY, device.as_dev_t()) };
    ioctl_result("SET_DISK_FAULTY", result)
}

/// Manage.c:1667-1677 的 'f' 分支要拿 errno 自己拼文案（还要区分 EBUSY 与否决定退 1 还是
/// 退 2），所以把 io::Error 原样交回调用方，不走 ioctl_error 的通用文本。
pub fn set_disk_faulty_error(
    file: &File,
    device: DeviceNumber,
) -> std::result::Result<(), io::Error> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), SET_DISK_FAULTY, device.as_dev_t()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// util.c:1862-1877 hot_remove_disk()：HOT_REMOVE_DISK 撞上在途 IO 会以 EBUSY 失败，
/// 上游按 force 决定重试预算（force=0 → 5 次、force=1 → 500 次，每次 10ms，即注释
/// 里的 50ms / 5s）后把 errno 原样留给调用方拼 “hot remove failed for %s: %s”。
/// force 取自 mdadm.c:1404 的 c.force（MANAGE 的 -f/--force）与 Grow.c:2986 的常量 1。
/// 上游的 `cnt-- > 0` 在最后一次失败后不再睡，所以是 6 次 ioctl + 5/500 次 sleep。
pub fn hot_remove_disk(
    file: &File,
    device: DeviceNumber,
    force: bool,
) -> std::result::Result<(), String> {
    let retries = if force { 500 } else { 5 };
    for attempt in 0..=retries {
        let result = unsafe { libc::ioctl(file.as_raw_fd(), HOT_REMOVE_DISK, device.as_dev_t()) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EBUSY) {
            return Err(strerror(&error));
        }
        if attempt == retries {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // 能走到这里说明最后一次 ioctl 就是 EBUSY（否则已提前返回）
    Err(String::from("Device or resource busy"))
}

/// linux/blkpg.h:53 blkpg_partition：start/length 是 long long、pno 是 int，两个名字
/// 字段各 64 字节，一共 152 字节。内核在 DEL_PARTITION 里只读 pno，但 `datalen` 要按
/// 上游的 `sizeof(p)` 传，否则 blkpg_do_ioctl_checks 会先按长度拒掉。
#[repr(C)]
struct BlkpgPartition {
    start: i64,
    length: i64,
    pno: libc::c_int,
    devname: [u8; 64],
    volname: [u8; 64],
}

/// linux/blkpg.h:37 blkpg_ioctl_arg。
#[repr(C)]
struct BlkpgIoctlArg {
    op: libc::c_int,
    flags: libc::c_int,
    datalen: libc::c_int,
    data: *mut libc::c_void,
}

/// util.c:453-470 remove_partitions()：把成员盘上内核认得的 1..15 号分区逐个删掉，
/// 返回值一个都不看（分区不存在是 ENXIO）。--incremental 在拿到成员的 O_EXCL fd 后、
/// close 之前调它（Incremental.c:279），之后那块盘才能当裸成员盘用。
pub fn remove_partitions(file: &File) {
    let mut partition = BlkpgPartition {
        start: 0,
        length: 0,
        pno: 0,
        devname: [0; 64],
        volname: [0; 64],
    };
    for number in 0..16 {
        partition.pno = number;
        // 上游的 `a` 在循环外一次性填好（data 始终指同一个 p）；Rust 里每轮重取一次
        // 地址，语义等价（BLKPG_DEL_PARTITION 只用 pno）。
        let mut arg = BlkpgIoctlArg {
            op: BLKPG_DEL_PARTITION,
            flags: 0,
            datalen: std::mem::size_of::<BlkpgPartition>() as libc::c_int,
            data: &mut partition as *mut BlkpgPartition as *mut libc::c_void,
        };
        unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                BLKPG,
                &mut arg as *mut BlkpgIoctlArg as *mut libc::c_void,
            )
        };
    }
}

/// Incremental.c:324/336 的 `ioctl(mdfd, STOP_ARRAY, 0)`：回滚用，一次成败、失败也
/// 不看返回值。候选现有的 stop_array 是 `--stop` 的语义（EBUSY 重试 25 次 + 包装文案），
/// 用在这里会把回滚变成用户可见的错误。
pub fn stop_array_raw(file: &File) {
    unsafe { libc::ioctl(file.as_raw_fd(), STOP_ARRAY) };
}

/// Incremental.c:581 的 `rv = ioctl(mdfd, RUN_ARRAY, NULL)`：errno 既是判定（rv==0）也
/// 是文案（Incremental.c:608 的 `strerror(errno)`），所以只能回裸 io::Error。
pub fn run_array_errno(file: &File) -> std::result::Result<(), io::Error> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), RUN_ARRAY) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// util.c:1848-1860 remove_disk() 的非 external 分支：一次 HOT_REMOVE_DISK，参数是
/// makedev(disk.major, disk.minor)，返回值只被调用方忽略。跟 hot_remove_disk()（带
/// EBUSY 重试）不是一个原语。
pub fn hot_remove_raw(file: &File, device: DeviceNumber) {
    unsafe { libc::ioctl(file.as_raw_fd(), HOT_REMOVE_DISK, device.as_dev_t()) };
}

/// sysfs.c:74-96 + 255-260 `sysfs_read(fd, NULL, GET_ARRAY_STATE)`：devnm 是 NULL 时
/// 先 fstat 拿 devnm（不是块设备就返回 NULL，等价于“sysfs 读不到”），再读
/// /sys/block/<devnm>/md/array_state，值交给 map_name(sysfs_array_states)。
pub fn sysfs_array_state(file: &File) -> Option<String> {
    let metadata = file.metadata().ok()?;
    if !metadata.file_type().is_block_device() {
        return None;
    }
    let number = DeviceNumber::from_rdev(metadata.rdev() as u64).ok()?;
    let devnm = devid2devnm(number.major, number.minor)?;
    read_sysfs(&devnm, "array_state")
}

/// util.c:253-274 md_array_active()：sysfs 读得到 array_state 就按
/// md_array_is_active（maps.c:155-167 里 ARRAY_CLEAR/ARRAY_INACTIVE 和 map_name 认不出
/// 任何名字时回落到的 ARRAY_UNKNOWN_STATE 都算不活动），读不到才退回
/// `md_get_array_info(fd, &array)` 的裸 ioctl 结果 —— 上游注释写的是“raid_disks != 0”，
/// 但代码只看 ioctl 是否成功（成功 ret==0 → !ret==1），照代码走。
/// --incremental 的三道门（已活动、find_reject 的安全检查、IncrementalScan）都用它，
/// 而不是纯 sysfs。
pub fn md_array_active(file: &File) -> bool {
    match sysfs_array_state(file) {
        Some(state) => !matches!(state.as_str(), "clear" | "inactive" | "unknown"),
        None => get_array_info_os(file).is_ok(),
    }
}

/// util.c:1892-1910 set_array_info() 的非 external 分支：只填 major/minor_version，
/// 其余字段 memset 成 0。候选现有的 set_array_info_full 会带完整几何，那是 create 的
/// 用法；Incremental.c:311 只要这一份“认领格式”的最小信息。
pub fn set_array_versions(
    file: &File,
    major: i32,
    minor: i32,
) -> std::result::Result<(), io::Error> {
    let mut info = ArrayInfo::default();
    info.major_version = major;
    info.minor_version = minor;
    let result =
        unsafe { libc::ioctl(file.as_raw_fd(), SET_ARRAY_INFO, &info as *const ArrayInfo) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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

/// mdopen.c:105-131 create_named_array()：把 devnm 写进
/// /sys/module/md_mod/parameters/new_array，让内核先把 mddev 建出来。打不开该文件
/// 时上游先 modprobe md_mod 再试一次；写入长度不等于 devnm 长度也算失败，调用方
/// （create_mddev）随后打印“fallback to creation via node”并改用 mknod 的节点。
pub fn create_named_array(devnm: &str) -> bool {
    use std::io::Write;
    const PARAMETER: &str = "/sys/module/md_mod/parameters/new_array";
    let mut file = match OpenOptions::new().write(true).open(PARAMETER) {
        Ok(file) => file,
        Err(_) => {
            ensure_md_module();
            match OpenOptions::new().write(true).open(PARAMETER) {
                Ok(file) => file,
                Err(_) => return false,
            }
        }
    };
    match file.write(devnm.as_bytes()) {
        Ok(written) => written == devnm.len(),
        Err(_) => false,
    }
}

/// udev.c:42-54 udev_is_available()：`/dev/.udev` 与 `/run/udev` 两个都 stat 不着就算
/// 没有 udev；否则再看 lib.c:503-511 的 check_env("MDADM_NO_UDEV")—— 它要求 getenv
/// 拿到值且 `atoi(val) == 1`，所以 `MDADM_NO_UDEV=yes` 在 upstream 里是不算的。
pub fn udev_is_available() -> bool {
    if !Path::new("/dev/.udev").exists() && !Path::new("/run/udev").exists() {
        return false;
    }
    // check_env() 取不到环境变量算 0，所以只有 atoi 恰好等于 1 才当 udev 不在位。
    std::env::var("MDADM_NO_UDEV")
        .ok()
        .map(|value| atoi_strict(&value))
        .unwrap_or(0)
        != 1
}

/// lib.c 的 atoi()：跳过前导空白与一个符号后取十进制前缀，碰不到数字就是 0。
fn atoi_strict(value: &str) -> i32 {
    let text = value.trim_start();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(tail) => (true, tail),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(digits.len());
    let parsed = digits[..end].parse::<i32>().unwrap_or(0);
    if negative {
        -parsed
    } else {
        parsed
    }
}

/// mdadm.h:102 DEV_NUM_PREF：!udev 时 create_mddev 放符号链接的目录。
const DEV_NUM_PREF: &str = "/dev/md";

/// lib.c:63-92 get_mdp_major()：/proc/devices 的 “Block devices:” 段里 “mdp” 前面那个
/// 数字。上游找不到时返 -1（再被 makedev 拼成荒谬的设备号），这里用 None 表示，
/// 调用方按 devnm2devid() 的 (0,0) 兜底。
fn get_mdp_major() -> Option<u32> {
    let text = fs::read_to_string("/proc/devices").ok()?;
    let mut have_block = false;
    let mut have_devices = false;
    let mut last_num: Option<u32> = None;
    for word in text.split_whitespace() {
        if have_block && word == "devices:" {
            have_devices = true;
        }
        have_block = word == "Block";
        if word
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            // atoi()：只吃十进制前缀，吃不动就是 0。
            let end = word
                .find(|character: char| !character.is_ascii_digit())
                .unwrap_or(word.len());
            last_num = word[..end].parse::<u32>().ok();
        }
        if have_devices && word == "mdp" {
            return last_num;
        }
    }
    None
}

/// lib.c:138-175 devid2devnm()：devnm2devid 的反方向。先读 /sys/dev/block/MAJ:MIN 的
/// symlink，取第一个 “/block/” 之后的那一段（`…/block/md127/md127p1` → md127、
/// `…/block/md_home3` → md_home3）；链接里没有 “/block/” 时才按主设备号拼名：
/// MD_MAJOR → md<minor>、mdp → md_d<minor >> MdpMinorShift(6)，其它主设备号返回 None。
/// stat2devnm()（lib.c:177-183）就是“是块设备 + 这一段”的合写，上游 misc 命令取 devnm
/// 全靠它，所以 /dev/md/<name> 这类符号链接也能解到真正的 md127。
pub fn devid2devnm(major: u32, minor: u32) -> Option<String> {
    if let Ok(link) = fs::read_link(format!("/sys/dev/block/{major}:{minor}")) {
        let text = link.to_string_lossy().into_owned();
        if let Some(name) = text
            .split_once("/block/")
            .map(|(_, tail)| tail.split('/').next().unwrap_or(tail))
            .filter(|name| !name.is_empty())
        {
            return Some(name.to_string());
        }
    }
    if major == MD_MAJOR as u32 {
        return Some(format!("md{minor}"));
    }
    if get_mdp_major() == Some(major) {
        return Some(format!("md_d{}", minor >> 6));
    }
    None
}

/// util.c:940-974 devnm2devid()：先读 /sys/block/<devnm>/dev 的 “%d:%d”，读不到再按
/// 名字推 —— md_d<N> 是 mdp 主设备号 + `<N> << MdpMinorShift`（mdadm.h:92 的 6），
/// md<N> 是 9:<N>，两条都不成立就是 (0,0)（上游的 devid==0，表示“这个 devnm 没有
/// 可用的节点号”，create_mddev 会拿它去 mknod 出一个 0:0 的怪节点）。
pub fn devnm2devid(devnm: &str) -> (u32, u32) {
    if let Ok(text) = fs::read_to_string(format!("/sys/block/{devnm}/dev")) {
        if let Some((major, minor)) = text.trim().split_once(':') {
            if let (Ok(major), Ok(minor)) =
                (major.trim().parse::<u32>(), minor.trim().parse::<u32>())
            {
                return (major, minor);
            }
        }
    }
    // strtoul 的 “必须是纯数字” 门（*ep == 0）与 int 截断都收在 digits_value() 里。
    if let Some(rest) = devnm.strip_prefix("md_d") {
        if let Some(value) = digits_value(rest) {
            if let Some(major) = get_mdp_major() {
                return (major, (value as u32) << 6);
            }
        }
    }
    if let Some(rest) = devnm.strip_prefix("md") {
        if let Some(value) = digits_value(rest) {
            return (MD_MAJOR as u32, value as u32);
        }
    }
    (0, 0)
}

/// 上游 `isdigit(x[0]) && strtoul(...) 且 *ep == 0 && mnr >= 0` 那一串条件的合写：
/// 整串都是十进制数字才给值，超出 u64 时按 C 的截断返回 None 之外的最小风险处理
/// （直接 None，等价于上游算出个荒谬 num 后各门自己拦）。
fn digits_value(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok().map(|value| value as i64)
}

/// util.c:1076-1111 dev_open() 的 “%d:%d” 分支：mknod 一个 .tmp.md.PID:major:minor
/// 临时节点、open 之后马上 unlink，/dev 只读时退到 /tmp 再试一次。上游对 md 阵列
/// 一律走这条路，`O_DIRECT` 是 dev_open 无条件补的（1084），`O_EXCL` 则由调用点决定
/// （open_dev_excl 带、open_dev 不带），所以候选把它做成参数。
fn dev_open_numbered(major: u32, minor: u32, writable: bool, exclusive: bool) -> io::Result<File> {
    let mut last = io::Error::from_raw_os_error(libc::ENOENT);
    let device = libc::makedev(major, minor);
    let pid = std::process::id();
    for directory in ["/dev", "/tmp"] {
        let path = format!("{directory}/.tmp.md.{pid}:{major}:{minor}");
        let Ok(c_path) = std::ffi::CString::new(path.as_str()) else {
            continue;
        };
        if unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFBLK | 0o600, device) } != 0 {
            last = io::Error::last_os_error();
            continue;
        }
        let mut flags = if writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        };
        // util.c:1084 的 `flags |= O_DIRECT` 是无条件的，O_EXCL 只有 open_dev_excl()
        // 那一支才加；O_CLOEXEC 是候选自己的加固，上游没有。
        flags |= libc::O_DIRECT | libc::O_CLOEXEC;
        if exclusive {
            flags |= libc::O_EXCL;
        }
        let opened = OpenOptions::new()
            .read(true)
            .write(writable)
            .custom_flags(flags)
            .open(&path);
        // 上游在 open 之后无条件 unlink，已经拿到的 fd 仍可用。
        let _ = fs::remove_file(&path);
        match opened {
            Ok(file) => return Ok(file),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// util.c:1128-1152 open_dev_excl()：O_RDWR|O_EXCL 打不开时 EACCES 降级只读重试，
/// EBUSY 按 1ms 起指数退避（单次上限 200ms）重试 25 次，其余 errno 立刻放弃。
pub fn open_md_array(devnm: &str) -> Option<File> {
    let (major, minor) = devnm2devid(devnm);
    let mut writable = true;
    let mut delay = 1u32;
    for _ in 0..25 {
        match dev_open_numbered(major, minor, writable, true) {
            Ok(file) => return Some(file),
            Err(error) => {
                if error.raw_os_error() == Some(libc::EACCES) && writable {
                    writable = false;
                    continue;
                }
                if error.raw_os_error() != Some(libc::EBUSY) {
                    return None;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(u64::from(delay)));
        if delay < 200 {
            delay *= 2;
        }
    }
    None
}

/// util.c:2278-2290 reopen_mddev()：先 close 掉 open_dev_excl 那个带 O_EXCL 的 fd，再按
/// open_dev()（util.c:1123-1126，O_RDONLY|O_DIRECT，不带 O_EXCL）重开同一个 MAJ:MIN，
/// 最后 dup2 回原 fd 号。Assemble.c:1210 在 RUN_ARRAY/Grow_continue 之后无条件调它，
/// 目的是把独占让出去（udev、后续 mdadm 都能再开这台阵列），fd 本身仍然握着，所以
/// mddev->openers 不变。上游重开失败时留着已 close 的 fd 号（后续 ioctl 全 EBADF），
/// 候选在重开失败时留着旧 fd —— 该差异只在 /dev 与 /tmp 都建不出节点时才可观察，
/// VM 实测打不出来，不复刻。
pub fn reopen_md_array(devnm: &str) -> Option<File> {
    let (major, minor) = devnm2devid(devnm);
    dev_open_numbered(major, minor, false, false).ok()
}

/// util.c:1168-1190 wait_for()：Create.c:1256/1321、Build.c:195、Assemble.c:1923/2218 在
/// 报完 “array … started.” 之后等 chosen 那个名字出现（udev 建节点是异步的），同样
/// 是 25 次 1ms 起指数退避；等不到就打一行 “timeout waiting for %s”。
pub fn wait_for_node(dev: &str, file: &File) -> Option<String> {
    let want = file.metadata().ok()?;
    if !want.file_type().is_block_device() {
        return None;
    }
    let mut delay = 1u32;
    for _ in 0..25 {
        if let Ok(found) = fs::metadata(dev) {
            if found.file_type().is_block_device() && found.rdev() == want.rdev() {
                return None;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(u64::from(delay)));
        if delay < 200 {
            delay *= 2;
        }
    }
    Some(format!("mdadm: timeout waiting for {dev}\n"))
}

/// mdopen.c:30-104 make_parts()：给带分区的阵列（md_dN 及其符号链接名）补 p1..pN。
/// 目标是块节点时 mknod 并按已有/目标节点的属主权限补 chown/chmod，是符号链接时
/// 照抄链接指向的拼写；cnt==0 时上游固定做 4 个。返回 perror 落 stderr 的行。
fn make_parts(dev: &str, cnt: i32) -> Vec<String> {
    let mut notes = Vec::new();
    let count = if cnt == 0 { 4 } else { cnt };
    // lstat(dev)：不是块设备也不是符号链接就什么都不做。
    let Ok(base) = fs::symlink_metadata(dev) else {
        return notes;
    };
    let block = base.file_type().is_block_device();
    if !block && !base.file_type().is_symlink() {
        return notes;
    }
    let numbers = DeviceNumber::from_rdev(base.rdev()).ok();
    let (major_num, minor_num) = match numbers {
        Some(number) => (number.major as i64, number.minor as i64),
        None => (-1, -1),
    };
    let orig = if block {
        None
    } else {
        fs::read_link(dev)
            .ok()
            .and_then(|target| target.to_str().map(str::to_string))
    };
    let dig = dev
        .chars()
        .last()
        .is_some_and(|character| character.is_ascii_digit());
    let odig = orig
        .as_deref()
        .and_then(|text| text.chars().last())
        .is_some_and(|character| character.is_ascii_digit());
    for index in 1..=count {
        let name = format!("{dev}{}{index}", if dig { "p" } else { "" });
        // 上游的 stb2：名字已经存在时沿用它的属主/权限，不存在才拿目标节点的。
        let mut owner = (base.uid(), base.gid());
        let mut mode = base.mode() & 0o7777;
        if let Ok(found) = fs::metadata(&name) {
            // 非块设备，或者目标本身只是 chosen 那个符号链接（拿不到主/次设备号），
            // 都不许覆盖这个名字；设备号已经对上的同样跳过。
            if !found.file_type().is_block_device() || !block {
                continue;
            }
            if found.rdev()
                == libc::makedev(major_num as u32, (minor_num + i64::from(index)) as u32)
            {
                continue;
            }
            owner = (found.uid(), found.gid());
            mode = found.mode() & 0o7777;
            let _ = fs::remove_file(&name);
        }
        let c_name = match std::ffi::CString::new(name.as_str()) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let mut failed = None;
        if block {
            let device = libc::makedev(major_num as u32, (minor_num + i64::from(index)) as u32);
            if unsafe { libc::mknod(c_name.as_ptr(), libc::S_IFBLK | 0o600, device) } != 0 {
                failed = Some(("mknod", io::Error::last_os_error()));
            }
            if failed.is_none() && unsafe { libc::chown(c_name.as_ptr(), owner.0, owner.1) } != 0 {
                failed = Some(("chown", io::Error::last_os_error()));
            }
            if failed.is_none()
                && unsafe { libc::chmod(c_name.as_ptr(), mode as libc::mode_t) } != 0
            {
                failed = Some(("chmod", io::Error::last_os_error()));
            }
        } else if let Some(target) = orig.as_deref() {
            let sym = format!("{target}{}{index}", if odig { "p" } else { "" });
            let Ok(c_target) = std::ffi::CString::new(sym.as_str()) else {
                continue;
            };
            if unsafe { libc::symlink(c_target.as_ptr(), c_name.as_ptr()) } != 0 {
                failed = Some(("symlink", io::Error::last_os_error()));
            }
        }
        if let Some((operation, error)) = failed {
            // perror(operation) 不带 “mdadm: ” 前缀，且只打 strerror(errno)（没有 Rust 的
            // “(os error N)” 后缀），上游也不因为失败中断循环。
            notes.push(format!("{operation}: {}\n", strerror(&error)));
        }
        // 上游最后 add_dev(name, &stb2, 0, NULL) 只热内部的设备名缓存，候选没有那份
        // 缓存，跳过的就是这一步本身。
    }
    notes
}

/// mdopen.c:388-446 create_mddev() 的 !udev_is_available() 分支：mdadm 自己负责
/// /dev/<devnm> 节点、按 createinfo 补属主权限、为 md_d 阵列补分区节点，并把 chosen
/// 做成指向节点的符号链接（名字已被非链接占用时打 “exists - ignoring” 并把 chosen
/// 改回节点路径）。`perms` 为 None 就是 udev 在位，这一段整个跳过。
/// 上游 add_dev() 只是热设备名缓存，候选没有等价物。
pub fn md_node_setup(
    devnm: &str,
    dev: &str,
    chosen: &str,
    use_mdp: bool,
    parts: i32,
    perms: Option<(i32, i32, u32)>,
) -> MdNode {
    let mut node = MdNode {
        chosen: chosen.to_string(),
        notes: Vec::new(),
        error: None,
    };
    let Some((uid, gid, mode)) = perms else {
        return node;
    };
    let devname = format!("/dev/{devnm}");
    let (major, minor) = devnm2devid(devnm);
    let device = libc::makedev(major, minor);
    let c_devname = match std::ffi::CString::new(devname.as_str()) {
        Ok(value) => value,
        Err(_) => {
            node.error = Some(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: failed to create {devname}\n"),
            });
            return node;
        }
    };
    match fs::symlink_metadata(&devname) {
        // mdopen.c:390-397：节点必须在，而且是设备号对得上的块设备。
        Ok(metadata) => {
            if !metadata.file_type().is_block_device() || metadata.rdev() != device {
                node.notes.push(format!(
                    "mdadm: {devname} exists but looks wrong, please fix\n"
                ));
                node.error = Some(RaidError::Command {
                    code: 1,
                    stderr: String::new(),
                });
                return node;
            }
        }
        Err(_) => {
            if unsafe { libc::mknod(c_devname.as_ptr(), libc::S_IFBLK | 0o600, device) } != 0 {
                node.notes
                    .push(format!("mdadm: failed to create {devname}\n"));
                node.error = Some(RaidError::Command {
                    code: 1,
                    stderr: String::new(),
                });
                return node;
            }
            if unsafe { libc::chown(c_devname.as_ptr(), uid as libc::uid_t, gid as libc::gid_t) }
                != 0
            {
                node.notes.push(format!(
                    "chown: {}\n",
                    strerror(&io::Error::last_os_error())
                ));
            }
            if unsafe { libc::chmod(c_devname.as_ptr(), mode as libc::mode_t) } != 0 {
                node.notes.push(format!(
                    "chmod: {}\n",
                    strerror(&io::Error::last_os_error())
                ));
            }
        }
    }
    if use_mdp {
        node.notes.extend(make_parts(&devname, parts));
    }
    if node.chosen == devname {
        return node;
    }
    // mdopen.c:416-421：/dev/md 目录不存在时按 ci->mode 放宽出可执行位来建。
    let c_pref = std::ffi::CString::new(DEV_NUM_PREF).ok();
    if let Some(c_pref) = c_pref.as_ref() {
        if unsafe { libc::mkdir(c_pref.as_ptr(), 0o700) } == 0 {
            if unsafe { libc::chown(c_pref.as_ptr(), uid as libc::uid_t, gid as libc::gid_t) } != 0
            {
                node.notes.push(format!(
                    "chown {DEV_NUM_PREF}: {}\n",
                    strerror(&io::Error::last_os_error())
                ));
            }
            if unsafe {
                libc::chmod(
                    c_pref.as_ptr(),
                    (mode | ((mode >> 2) & 0o111)) as libc::mode_t,
                )
            } != 0
            {
                node.notes.push(format!(
                    "chmod {DEV_NUM_PREF}: {}\n",
                    strerror(&io::Error::last_os_error())
                ));
            }
        }
    }
    if !dev.is_empty() && node.chosen == dev {
        // 命令行原本就是这个绝对路径，说明这个名字归本次使用。
        let _ = fs::remove_file(&node.chosen);
    }
    let chosen = node.chosen.clone();
    match fs::symlink_metadata(&chosen) {
        Ok(metadata) => {
            let target = fs::read_link(&chosen).ok();
            if !metadata.file_type().is_symlink()
                || target.as_deref() != Some(Path::new(devname.as_str()))
            {
                node.notes
                    .push(format!("mdadm: {chosen} exists - ignoring\n"));
                node.chosen = devname.clone();
            }
        }
        Err(_) => {
            let c_chosen = std::ffi::CString::new(chosen.as_str()).ok();
            let linked = c_chosen.as_ref().is_some_and(
                |c_chosen| unsafe { libc::symlink(c_devname.as_ptr(), c_chosen.as_ptr()) } == 0,
            );
            if !linked {
                node.notes.push(format!(
                    "mdadm: failed to create {chosen}: {}\n",
                    strerror(&io::Error::last_os_error())
                ));
            }
        }
    }
    if use_mdp && node.chosen != devname {
        node.notes.extend(make_parts(&node.chosen, parts));
    }
    node
}

/// `md_node_setup()` 的返回：最终 chosen（可能被 exists-ignoring 改写）、要落 stderr 的
/// 提示行，以及 create_mddev 返回 -1 对应的那个失败。
pub struct MdNode {
    pub chosen: String,
    pub notes: Vec<String>,
    pub error: Option<RaidError>,
}

/// mdopen.c:388-410 create_mddev() 的 !udev_is_available() 分支：目标编号节点不存在时
/// 按 devnm2devid() 补一个 0600 的块设备节点，并且紧跟 chown(ci->uid, ci->gid) +
/// chmod(ci->mode)，两步失败各打一行 libc perror —— perror 不经过 pr_err，所以没有
/// “mdadm: ” 前缀。已经存在的节点上游只校验 S_IFBLK/rdev，不会改权限，所以这里也只
/// 在新建时套用 `perms`。`perms` 为 None 就是 udev 在位：整段一个字节都不动（节点和
/// /dev/md/<name> 链接都归 udev），调用方后面拿的是 open_md_array() 的 MAJ:MIN 临时
/// 节点，不依赖 /dev/<devnm> 存在。返回需要落到 stderr 的 perror 行。
pub fn ensure_md_device(path: &Path, perms: Option<(i32, i32, u32)>) -> Result<Vec<String>> {
    let Some((uid, gid, mode)) = perms else {
        return Ok(Vec::new());
    };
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
    // mdopen.c:272-289 对数字名只用 strtoul + mddev_busy()，没有 255 上限；find_free_devnm
    // 的扫描范围是 0..=511，所以这里也只要求是一串数字。
    let minor = minor_text
        .parse::<u32>()
        .ok()
        .filter(|minor| *minor <= 511)
        .ok_or_else(|| RaidError::Validation(format!("无效的 md 次设备号: {name}")))?;
    if path.exists() {
        return Ok(Vec::new());
    }
    ensure_md_module();
    let device = libc::makedev(MD_MAJOR as u32, minor);
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| RaidError::Validation("设备路径包含 NUL 字符".into()))?;
    let result = unsafe { libc::mknod(path_c.as_ptr(), libc::S_IFBLK | 0o600, device) };
    let mut notes = Vec::new();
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
    } else {
        let uid_arg = libc::uid_t::try_from(uid).unwrap_or(u32::MAX);
        let gid_arg = libc::gid_t::try_from(gid).unwrap_or(u32::MAX);
        if unsafe { libc::chown(path_c.as_ptr(), uid_arg, gid_arg) } != 0 {
            notes.push(format!(
                "chown: {}\n",
                strerror(&io::Error::last_os_error())
            ));
        }
        if unsafe { libc::chmod(path_c.as_ptr(), mode as libc::mode_t) } != 0 {
            notes.push(format!(
                "chmod: {}\n",
                strerror(&io::Error::last_os_error())
            ));
        }
    }
    Ok(notes)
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

/// sysfs.c:sysfs_init() 能成的第二个条件：`/sys/block/<devnm>/md` 必须存在且是目录
/// （第一个条件 fd2devnm() 由 devid2devnm() 承担，见 lib.c:138-175/197-205）。根目录做成
/// 参数是为了让单测能造出“内核已把 mddev 连 fd 一起销毁”那一支（Assemble.c:1764 的门）。
pub fn md_sysfs_dir_ready(root: &Path, devnm: &str) -> bool {
    root.join(devnm).join("md").is_dir()
}

/// musl 与 glibc 的 `strerror()` 文案不一致：把同一份遍历 errno 1..133 的程序分别在
/// musl-gcc 与 gcc 下跑一遍对拼，块设备/文件路径上会碰到的差异是 EIO、ENOMEM、EBUSY、
/// EXDEV、EMFILE、ENOTTY、ESPIPE、ENAMETOOLONG、ELOOP、EOVERFLOW、EOPNOTSUPP、EDQUOT
/// 这 12 项（44-59、117-120 那种 XENIX/socket 号段 musl 直接回 “No error information”，
/// 本项目取不到）。上游参照二进制是 glibc 构建的，输出契约按它的措辞逐字节对齐，所以
/// musl 构建命中该表时直接返回 glibc 的静态串，表外的 errno 回落 musl 自己的 strerror。
#[cfg(target_env = "musl")]
fn glibc_strerror_bytes(errno: i32) -> Option<&'static [u8]> {
    Some(match errno {
        libc::EIO => b"Input/output error\0",
        libc::ENOMEM => b"Cannot allocate memory\0",
        libc::EBUSY => b"Device or resource busy\0",
        libc::EXDEV => b"Invalid cross-device link\0",
        libc::EMFILE => b"Too many open files\0",
        libc::ENOTTY => b"Inappropriate ioctl for device\0",
        libc::ESPIPE => b"Illegal seek\0",
        libc::ENAMETOOLONG => b"File name too long\0",
        libc::ELOOP => b"Too many levels of symbolic links\0",
        libc::EOVERFLOW => b"Value too large for defined data type\0",
        libc::EOPNOTSUPP => b"Operation not supported\0",
        libc::EDQUOT => b"Disk quota exceeded\0",
        _ => return None,
    })
}

#[cfg(target_env = "musl")]
unsafe fn glibc_strerror(errno: i32) -> *const libc::c_char {
    match glibc_strerror_bytes(errno) {
        Some(bytes) => bytes.as_ptr().cast(),
        None => libc::strerror(errno),
    }
}

/// 同一张表的取词版本：native.rs 的 os_error_text() 走的是 io::Error 的 Display 文本，
/// 拿不到指针，只能要 &str。
#[cfg(target_env = "musl")]
pub(crate) fn glibc_strerror_word(errno: i32) -> Option<&'static str> {
    glibc_strerror_bytes(errno)
        .and_then(|bytes| std::str::from_utf8(&bytes[..bytes.len() - 1]).ok())
}

/// gnu 构建不需要覆盖任何文案：libc::strerror 就是上游参照用的那一份。
#[cfg(not(target_env = "musl"))]
#[inline]
unsafe fn glibc_strerror(errno: i32) -> *const libc::c_char {
    libc::strerror(errno)
}

/// io::Error 的 Display 文本在 musl 下用的也是 musl 措辞，native.rs 的 os_error_text()
/// 拿的是这段文本而不是指针，所以同一张表再包一个取词入口；gnu 侧就是 error.to_string()。
#[cfg(target_env = "musl")]
pub(crate) fn io_error_text(error: &io::Error) -> String {
    match error.raw_os_error().and_then(glibc_strerror_word) {
        Some(word) => word.to_string(),
        None => error.to_string(),
    }
}

#[cfg(not(target_env = "musl"))]
#[inline]
pub(crate) fn io_error_text(error: &io::Error) -> String {
    error.to_string()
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
    fn sysfs_init_requires_the_md_directory() {
        // sysfs.c:sysfs_init() 的目录那一半：`/sys/block/<devnm>/md` 不是目录就返回非 0。
        // 内核把 mddev 连 fd 一起销毁时（本机 7.0.0-30，g218 E1/E5）上游就是在这里失败，
        // 只打一句 “Unable to initialize sysfs”，不会走到 SET_ARRAY_INFO 的 ENXIO。
        let root = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(root.path().join("md7").join("md")).expect("md dir");
        assert!(md_sysfs_dir_ready(root.path(), "md7"));
        assert!(!md_sysfs_dir_ready(root.path(), "md8"));
        fs::remove_dir(root.path().join("md7").join("md")).expect("drop md dir");
        fs::write(root.path().join("md7").join("md"), b"").expect("plain file");
        assert!(!md_sysfs_dir_ready(root.path(), "md7"));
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
