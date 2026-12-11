use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};

use crate::error::{RaidError, Result};
use crate::md_ioctl::{
    block_device_path, block_size_sectors, open_block, open_block_readonly,
    open_block_readonly_direct, DISK_WRITEMOSTLY, LEVEL_LINEAR, LEVEL_MULTIPATH, ROLE_JOURNAL,
    SB_BITMAP_PRESENT, SB_CLEAN,
};
use crate::sha1::sha1;

pub const MD_SB_MAGIC: u32 = 0xa92b4efc;
pub const ROLE_SPARE: u16 = 0xffff;
pub const ROLE_FAULTY: u16 = 0xfffe;
const SUPERBLOCK_BYTES: usize = 4096;
pub const SUPERBLOCK_SIZE: usize = SUPERBLOCK_BYTES;
const SUPERBLOCK_HEADER: usize = 256;
pub const MAX_SECTOR: u64 = u64::MAX;
/// md_p.h 的 feature_map 位值（注意是位值而不是位序）：bit0 表示 bitmap_offset
/// 有意义（内部位图），上游 super-1.x.c 正是按这一位决定是否打印 Internal Bitmap。
pub const FEATURE_BITMAP_OFFSET: u32 = 1;
pub const FEATURE_RECOVERY_OFFSET: u32 = 1 << 1;
pub const FEATURE_RESHAPE_ACTIVE: u32 = 1 << 2;
pub const FEATURE_BAD_BLOCKS: u32 = 1 << 3;
pub const FEATURE_REPLACEMENT: u32 = 1 << 4;
/// super1.c:136：reshape 不改盘数但方向是往回退（--update=revert-reshape 在
/// delta_disks==0 时异或这一位）。
pub const FEATURE_RESHAPE_BACKWARDS: u32 = 1 << 5;
pub const FEATURE_NEW_OFFSET: u32 = 1 << 6;
/// super1.c:144 MD_FEATURE_JOURNAL（--write-journal 阵列），--update=ppl 要拦它。
pub const FEATURE_JOURNAL: u32 = 1 << 9;
pub const FEATURE_PPL: u32 = 1 << 10;
pub const FEATURE_MULTIPLE_PPLS: u32 = 1 << 11;
pub const FEATURE_RAID0_LAYOUT: u32 = 1 << 12;

#[derive(Debug, Clone)]
pub struct Superblock {
    pub magic: u32,
    pub major_version: u32,
    /// 1.x 的小版本号（0=超级块在盘尾、1=盘首、2=盘首 4KiB）。不落盘：
    /// super1.c:336-341 的 Version 行就是按 super_offset 反推的，这里用同一条规则
    /// （metadata_minor_from_super_offset），创建路径则直接记下 --metadata 的取值。
    pub minor: u32,
    pub feature_map: u32,
    pub array_uuid: [u8; 16],
    pub name: String,
    pub ctime: u64,
    pub level: i32,
    pub layout: u32,
    pub size: u64,
    pub chunksize: u32,
    pub raid_disks: u32,
    pub bitmap_offset: i32,
    pub new_level: i32,
    pub reshape_position: u64,
    pub delta_disks: i32,
    pub new_layout: u32,
    pub new_chunk: u32,
    pub new_offset: i32,
    pub data_offset: u64,
    pub data_size: u64,
    pub super_offset: u64,
    pub recovery_offset: u64,
    pub dev_number: u32,
    pub corrected_reads: u32,
    pub device_uuid: [u8; 16],
    pub devflags: u8,
    pub bblog_shift: u8,
    pub bblog_size: u16,
    pub bblog_offset: i32,
    pub utime: u64,
    pub events: u64,
    pub resync_offset: u64,
    pub checksum: u32,
    pub max_dev: u32,
    pub roles: Vec<u16>,
    /// super1.c:2339-2378 的 load_super1 除了超级块，还会把样本盘位区开头的
    /// `bitmap_super_s` 读进同一块缓冲区（`st->sb + MAX_SB_SIZE`）：magic 或阵列 UUID
    /// 对不上就地清掉 MD_FEATURE_BITMAP_OFFSET。write_init_super1（super1.c:2145-2149）
    /// 接着拿这份头给 --add 的新盘写整个位区，所以它必须跟着超级块一起走。
    /// 没有内部位图、或上游会清特征位时为 None。
    pub bitmap_header: Option<[u8; BITMAP_SUPER_BYTES]>,
    raw: Vec<u8>,
}

/// `--assemble --update=X` 在 1.x 上真正落地的取值（super1.c:1184-1616 那个 switch 里
/// 用户可见的一支，外加 super1.c:1484 的 devicesize）。上游还有 spec 内部值
/// （force-one/force-array/assemble）与 cluster 专用的 nodes/home-cluster，那几支由
/// native 的 update_member_super1 按取值报缺口，不会进到这里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssembleUpdate {
    Name,
    Homehost,
    Uuid,
    Resync,
    NoBitmap,
    DeviceSize,
    Bbl,
    NoBbl,
    ForceNoBbl,
    Ppl,
    NoPpl,
    LayoutOriginal,
    LayoutAlternate,
    LayoutUnspecified,
    /// super1.c:1496-1578：把在途 reshape 的“目标”状态换回“原”状态（盘数、layout、
    /// chunk、new_offset 全部取反）。
    RevertReshape,
    /// 同一个分支的 UOPT_SPEC_REVERT_RESHAPE_NOBACKUP 变体：Assemble.c:700-705 在
    /// `--update=revert-reshape --invalid-backup` 时走它，reshape 还没起步就只清特征位。
    RevertReshapeNoBackup,
}

/// Assemble.c:686-711 交给 update_super1() 的那份 `content` 加上下文。
#[derive(Debug)]
pub struct AssembleUpdateContext<'a> {
    /// ident->name（Assemble.c:689 strcpy 进来的，命令行没给 --name 时是空串）
    pub ident_name: &'a str,
    /// fstat(mdfd) 的次设备号（Assemble.c:690），--update=name 缺名字时用它
    pub md_minor: i32,
    /// content->uuid（Assemble.c:688 memcpy 的 ident->uuid；--update=uuid 没给 --uuid
    /// 时是 Assemble.c:657-658 现生成的随机值）
    pub uuid: [u8; 16],
    /// c->homehost，没识别出主机名时为 None
    pub homehost: Option<&'a str>,
    /// update_super 的 devname 参数，只进 layout-*/no-bbl 那两句 pr_err
    pub devname: &'a str,
    /// --update= 后面的原样取值，layout-* 的报错文案要用 map_num() 的名字
    pub label: &'a str,
    /// 盘上 bitmap_super 的 (sync_size 扇区, chunksize 字节)；super1.c:1194 把位图
    /// 超级块固定放在缓冲区里超级块之后 4KiB 处，只有真读到位图才有值
    pub bitmap: Option<(u64, u32)>,
    /// 同一份 bitmap_super 的 version。load_super1 没读位图时上游那块缓冲区是未初始化
    /// 的，实测取 0（新映射的页），候选也按 0 处理。
    pub bitmap_version: u32,
    /// bitmap.c:356 IsBitmapDirty() 的 “非 0” 结论：集群位图的任一节点槽查出脏位算脏，
    /// 中途打不开 / 读不满 256 字节 / magic 不对走的是上游那条 `return -1`，对
    /// super1.c:1362 的 `!IsBitmapDirty(devname)` 同样是假。--update=no-bitmap 那一支要用。
    pub bitmap_dirty: bool,
    /// load_super1 交给 `misc->device_size` 的整盘扇区数（super1.c:2341-2350），只有
    /// --update=devicesize 会读它
    pub device_sectors: u64,
}

/// update_super1 的两个负返回。Assemble.c:712-724 只在 -1 时补那句 not understood，
/// -2 说明 update_super1 自己已经 pr_err 过，调用方直接放弃装配。
#[derive(Debug, PartialEq, Eq)]
pub enum AssembleUpdateFailure {
    /// rv = -1，携带已经打出去的 stderr 文案（多数取值是空串）
    NotUnderstood(String),
    /// rv = -2
    Aborted(String),
}

/// super0.c:493-741 的 update_super0 里用户可见的取值。1.x 独有的 bbl/ppl/layout 那几支
/// 在 0.90 落到 default → rv=-1。`metadata`（super0.c:669-689）改的是 super1_make_v0 现造
/// 的那份 1.0 缓冲区，0.90 块一个字不动，所以不占一个枚举值，由 update_member_super0
/// 单独分派；`revert-reshape` 也在它那里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Super0Update {
    Uuid,
    Resync,
    NoBitmap,
    SuperMinor,
    Summaries,
    Sparc22,
}

/// update_super0 的入参。它改的是 load_super0 读进来的那块 4096 字节缓冲区，没建模的
/// recovery_cp/cp_events 等字必须原样留着，所以这里交回的是折成 u32 的四个 set_uuid。
/// 两句 verbose 播报用的设备名由调用方按 c->verbose 自己打（super0.c:540/545）。
#[derive(Debug)]
pub struct Super0UpdateContext {
    /// 已经按 super0_uuid_words() 折好（含 homehost 覆盖 set_uuid2/3）的新 uuid
    pub uuid_words: [u32; 4],
    /// minor(stb2.st_rdev)（Assemble.c:690），--update=super-minor 写进 sb->md_minor
    pub md_minor: i32,
    /// 盘上紧跟超级块的 4 个字节。--update=sparc2.2 的 memmove 长度是
    /// (MD_SB_WORDS-39)*4，会多读超级块之后的一个字再挪进最后一格（super0.c:543-545）
    pub after_super_word: u32,
    /// load_super0（super0.c:1075-1101）判定后盘上还算不算有内部位图：BITMAP_PRESENT
    /// 开着但紧跟那 4KiB 的 magic/uuid 对不上时上游就地清掉这一位，store_super0 随后
    /// 也就不再写位图区，update_super0 看到的已经是清过的值。
    pub bitmap_present: bool,
}

#[derive(Debug, Clone)]
pub struct NewMember {
    pub dev_number: u32,
    pub role: Option<u16>,
    pub device_uuid: [u8; 16],
    pub devflags: u8,
}

/// 上游 super1.c choose_bm_space()：按设备扇区数决定给（未来的）内部位图预留多少扇区。
/// 结果必须是 4K 的整数倍，否则 4K 扇区设备上会出问题。
pub fn choose_bm_space(device_sectors: u64) -> u64 {
    if device_sectors < 64 * 2 {
        0
    } else if device_sectors - 64 * 2 >= 200 * 1024 * 1024 * 2 {
        128 * 2
    } else if device_sectors - 4 * 2 > 8 * 1024 * 1024 * 2 {
        64 * 2
    } else {
        4 * 2
    }
}

/// super1.c:336-341（examine_super1 的 Version 行）与 locate 的共同判定：超级块在
/// 4 扇区以内算 1.1、8 扇区算 1.2，再往后就是 1.0 的尾部位置（store_super1 里
/// 的三个 switch 分支也是同一组常量）。
pub fn metadata_minor_from_super_offset(super_offset: u64) -> u32 {
    if super_offset <= 4 {
        1
    } else if super_offset <= 8 {
        2
    } else {
        0
    }
}

pub const BITMAP_MAGIC: u32 = 0x6d746962;
/// bitmap.h:13 BITMAP_MAJOR_HI，非 cluster-md 的位图版本；clustered 是 5。
pub const BITMAP_MAJOR_HI: u32 = 4;
/// bitmap.h:166 cluster_name[] 在 bitmap_super_s 里的偏移，紧跟 nodes（68）之后，
/// 定长 64 字节。examine_super1/detail_super1 的 Cluster Name 与 write_bitmap1 的
/// NameUpdate 都只动这一段。
pub(crate) const BITMAP_CLUSTER_NAME_OFFSET: usize = 72;
/// bitmap.h:165 nodes 在 bitmap_super_s 里的偏移，也是 examine_super1 那句
/// Cluster Name 的开关（`bms->nodes > 0`）。
pub(crate) const BITMAP_NODES_OFFSET: usize = 68;
/// bitmap.h:149 version 在 bitmap_super_s 里的偏移。
pub(crate) const BITMAP_VERSION_OFFSET: usize = 4;
/// bitmap.h:14 BITMAP_MAJOR_CLUSTERED，cluster-md 每节点一份位图的版本号。
/// super1.c:1362（--update=no-bitmap）与 super1.c:2704-2712（write_bitmap1）都拿它作门。
pub const BITMAP_MAJOR_CLUSTERED: u32 = 5;
/// bitmap.h:148 bitmap_super_s 的长度，位图区的开头 256 字节。公开给 `Superblock` 的
/// `bitmap_header` 字段当数组长度用（load_super1 读进 sb+4096 的正是这一段）。
pub const BITMAP_SUPER_BYTES: usize = 256;
/// md_p.h:416 PPL_HEADER_SIZE：--update=ppl 至少要留下 PPL 头部加一个 chunk，超出
/// super1.c:124 MULTIPLE_PPL_AREA_SIZE_SUPER1（1MiB）就按 multiple-PPL 面积截断。
const PPL_HEADER_SIZE: i64 = 4096;
const MULTIPLE_PPL_AREA_SIZE_SUPER1: i64 = 1024 * 1024;
/// super0.c:435 getinfo_super0 交回的位图扇区偏移：0.90 的内部位图紧跟尾部 4KiB
/// 超级块，内核 super_90_load 用的 bitmap_info.default_offset 也是同一个值（md.c:1454）。
/// 写进 sysfs `bitmap/location` 后内核回读显示为 “+8”。
pub const SUPER0_BITMAP_SECTORS: i32 = 8;
/// Create.c:1175：add_internal_bitmap() 返回任何非 0（空间不足或 chunk 不合法）都只报这一句。
const BITMAP_ADD_ERROR: &str = "mdadm: Given bitmap chunk size not supported.\n";
/// 上游 Grow.c:437 对同一个失败给的文案不一样，所以错误只在调用方才变成文案。
const BITMAP_ADD_INTERNAL: &str = "内部位图空间不足或 bitmap chunk 不合法";

/// Create.c:1175：add_internal_bitmap() 非 0 时 create 入口的固定文案。
pub fn bitmap_add_error() -> RaidError {
    RaidError::Command {
        code: 1,
        stderr: BITMAP_ADD_ERROR.into(),
    }
}

/// Grow.c:437：同一个失败在 --grow 入口的文案。
pub fn bitmap_grow_error() -> RaidError {
    RaidError::Command {
        code: 1,
        stderr: "mdadm: failed to create internal bitmap - chunksize problem.\n".into(),
    }
}

/// mdadm.h:1594 bitmap_bits()：阵列扇区数与位图 chunk（字节）换算需要多少个 bit。
fn bitmap_bits(array_size_sectors: u64, chunk_bytes: u64) -> u64 {
    if chunk_bytes == 0 {
        return 0;
    }
    (array_size_sectors * 512 + chunk_bytes - 1) / chunk_bytes
}

/// mdadm.h:99 DEFAULT_BITMAP_CHUNK：外部位图文件未给 --bitmap-chunk 时的起始 chunk，
/// 注意与内部位图的 64MiB 下限无关，这里从 4KiB 起步按 2 的幂翻倍。
const DEFAULT_BITMAP_CHUNK: u32 = 4096;

/// 上游 bitmap.c:428 CreateBitmap() 的产物：返回（实际写入的 chunk 字节数，文件内容）。
/// 外部位图不受盘上预留空间约束，没指定 chunk 时从 DEFAULT_BITMAP_CHUNK 起翻倍，
/// 直到 chunk 数不超过 2^20；位图区先按 512 字节的整块 0xff 写出（全部置脏），最后
/// 由 ftruncate 收到 256 + 位数字节的精确长度。uuid 为 None 时保持全 0（--build 路径）。
pub fn bitmap_file_contents(
    uuid: Option<[u8; 16]>,
    chunk_bytes: Option<u32>,
    delay: u32,
    write_behind: u32,
    array_size_sectors: u64,
    major: u32,
) -> (u32, Vec<u8>) {
    let mut chunk = chunk_bytes.unwrap_or(DEFAULT_BITMAP_CHUNK);
    while array_size_sectors > (chunk as u64) << (20 - 9) {
        chunk <<= 1;
    }
    let mut contents = vec![0u8; BITMAP_SUPER_BYTES];
    contents[0..4].copy_from_slice(&BITMAP_MAGIC.to_le_bytes());
    contents[4..8].copy_from_slice(&major.to_le_bytes());
    if let Some(uuid) = uuid {
        contents[8..24].copy_from_slice(&uuid);
    }
    contents[40..48].copy_from_slice(&array_size_sectors.to_le_bytes());
    contents[52..56].copy_from_slice(&chunk.to_le_bytes());
    contents[56..60].copy_from_slice(&delay.to_le_bytes());
    contents[60..64].copy_from_slice(&write_behind.to_le_bytes());
    let mut remaining = (bitmap_bits(array_size_sectors, chunk as u64) + 7) / 8;
    if remaining == 0 {
        // 上游 “if (!bytes) { rv = 0; goto out; }”：只留超级块，也不 ftruncate。
        return (chunk, contents);
    }
    let filesize = BITMAP_SUPER_BYTES as u64 + remaining;
    while remaining > 0 {
        contents.extend(vec![0xffu8; 512]);
        remaining -= 512.min(remaining);
    }
    contents.truncate(filesize as usize);
    (chunk, contents)
}

/// super1.c:177 calc_bitmap_size()：位图区总字节数 = 256 字节位图超级块 + 位图数据，
/// 再按 boundary（4096 或 512）向上取整。
pub fn calc_bitmap_size(sync_size_sectors: u64, chunk_bytes: u32, boundary: u64) -> u64 {
    let bytes = (bitmap_bits(sync_size_sectors, u64::from(chunk_bytes)) + 7) / 8
        + BITMAP_SUPER_BYTES as u64;
    (bytes + boundary - 1) / boundary * boundary
}

/// 上游 super1.c:2484 add_internal_bitmap1()：按可用空间反推最小 bitmap chunk，
/// 返回 (chunk 字节数, 位图区字节数)。给定 chunk 装不下时返回 None（上游 -EINVAL）。
fn bitmap_chunk_bytes(
    requested: Option<u32>,
    room_sectors: i64,
    array_size_sectors: u64,
) -> Option<u32> {
    let mut room = room_sectors;
    if requested.is_none() && room > 128 * 2 {
        // 没指定 chunk 时最多留 128KiB 给位图
        room = 128 * 2;
    }
    if room <= 1 {
        // 放不下位图（上游 -ENOSPC）
        return None;
    }
    let max_bits = (room as u64 * 512 - BITMAP_SUPER_BYTES as u64) * 8;
    // 小于一页的 chunk 内核还不支持
    let mut min_chunk: u64 = 4096;
    let mut bits = (array_size_sectors * 512) / min_chunk + 1;
    while bits > max_bits {
        min_chunk *= 2;
        bits = (bits + 1) / 2;
    }
    let chunk = match requested {
        None => min_chunk.max(64 * 1024 * 1024),
        Some(value) if u64::from(value) >= min_chunk => u64::from(value),
        Some(_) => return None,
    };
    if chunk == 0 || chunk > u64::from(u32::MAX) {
        // 上游只处理 “rounding problem” 得到的 0；候选的 chunk 来自 parse_size，
        // 超出 u32 时同样按不支持处理（写进 bitmap_super 的字段本身就是 u32）。
        return None;
    }
    Some(chunk as u32)
}

/// 上游 align.c:239 aread() 的等价物：O_DIRECT 的 fd 要求缓冲区按页对齐、长度是
/// 512 的倍数，所以在普通 Vec 上取一段对齐切片再读，避免自己管堆内存。
/// 语义上是“单次读”：读到多少返多少（EOF 是短读而不是错误），与上游一样由
/// 调用方根据实际长度判定（bitmap_fd_read() 就是按 n 判 “failed to read superblock”）。
pub(crate) fn aligned_read(file: &File, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut padding = vec![0u8; len + 4096];
    let shift = (4096 - (padding.as_ptr() as usize % 4096)) % 4096;
    let size = file.read_at(&mut padding[shift..shift + len], offset)?;
    Ok(padding[shift..shift + size].to_vec())
}

/// aligned_read 的写侧对应：Dump.c 的 --restore 目标可能带 O_DIRECT（util.c:1076
/// dev_open 恒加这一位），所以缓冲区首地址也要对齐，写完再看实际写字节数。
pub(crate) fn aligned_write(file: &File, offset: u64, data: &[u8]) -> std::io::Result<usize> {
    let mut padding = vec![0u8; data.len() + 4096];
    let shift = (4096 - (padding.as_ptr() as usize % 4096)) % 4096;
    padding[shift..shift + data.len()].copy_from_slice(data);
    file.write_at(&padding[shift..shift + data.len()], offset)
}

impl Superblock {
    /// 上游只要读盘上超级块就走 dev_open()（util.c:1086 无条件加 O_DIRECT）：内核抬
    /// events、改位图是 md_super_write 直接下发 bio（md.c:2896），不碰块设备页缓存，
    /// 缓冲读会拿到旧副本（VM g102：--fail/--re-add 后盘上是 23，候选 --detail 仍报 17）。
    /// 唯一的例外是 Query.c:47/99 与 Monitor.c:970/1020 的普通 open()，它们用
    /// read_buffered。
    pub fn read(path: &Path) -> Result<Self> {
        let file = open_block_readonly_direct(path)?;
        Self::read_optional_from_direct_file(&file)?.ok_or_else(|| {
            RaidError::InvalidSuperblock(format!("{} 上没有有效的 md 超级块", path.display()))
        })
    }

    /// 普通 open() 的缓冲读法，只给 --query/--monitor 这两条上游不做 O_DIRECT 的路径用。
    pub fn read_buffered(path: &Path) -> Result<Self> {
        let file = open_block_readonly(path)?;
        Self::read_from_file(&file, path)
    }

    pub fn read_from_file(file: &File, path: &Path) -> Result<Self> {
        Self::read_optional_from_file(file)?.ok_or_else(|| {
            RaidError::InvalidSuperblock(format!("{} 上没有有效的 md 超级块", path.display()))
        })
    }

    pub(crate) fn read_optional_from_file(file: &File) -> Result<Option<Self>> {
        Self::scan_optional(file, false)
    }

    /// 与 read_optional_from_file 同一套候选偏移与判定，只是按 O_DIRECT 对齐读盘。
    /// 内核改位图、改 events 时是直接下发 bio 的，页缓存里可能是上一次读到的旧页，
    /// 旧副本的 feature_map 会让刚加上的内部位图看起来“不存在”。
    pub(crate) fn read_optional_from_direct_file(file: &File) -> Result<Option<Self>> {
        Self::scan_optional(file, true)
    }

    fn scan_optional(file: &File, direct: bool) -> Result<Option<Self>> {
        Self::scan(file, block_size_sectors(file)?, direct)
    }

    /// 候选偏移与判定同 scan_optional，只是扇区数由调用方给：Dump.c:60/286 的
    /// guess_super_type() 也会读普通文件（util.c:1370 get_dev_size() 对 S_ISREG 直接取
    /// st_size，不走块设备 ioctl），--restore 的转储文件因此不能靠 block_size_sectors()。
    pub(crate) fn scan(file: &File, sectors: u64, direct: bool) -> Result<Option<Self>> {
        let mut candidates = Vec::new();
        if sectors > 8 {
            candidates.push(8 * 512);
        }
        candidates.push(0);
        if sectors > 16 {
            candidates.push(((sectors - 16) & !7) * 512);
        }
        for offset in candidates {
            let bytes = if direct {
                match aligned_read(file, offset, SUPERBLOCK_BYTES) {
                    Ok(bytes) if bytes.len() >= 8 => bytes,
                    _ => continue,
                }
            } else {
                let mut bytes = vec![0u8; SUPERBLOCK_BYTES];
                let mut reader = file;
                if reader
                    .seek(SeekFrom::Start(offset))
                    .ok()
                    .and_then(|_| reader.read_exact(&mut bytes).ok())
                    .is_none()
                {
                    continue;
                }
                bytes
            };
            if u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != MD_SB_MAGIC
                || u32::from_le_bytes(bytes[4..8].try_into().unwrap()) != 1
            {
                continue;
            }
            let mut superblock = Self::parse(&bytes)?;
            if superblock.super_offset == 0 {
                superblock.super_offset = offset / 512;
            }
            // super1.c:2366-2382：特征位开着就再读一次位区开头的 bitmap_super，magic 或
            // 阵列 UUID 对不上走 no_bitmap 分支，就地清掉 MD_FEATURE_BITMAP_OFFSET（上游
            // 接下来写出的超级块也就没有内部位图了）。
            if superblock.feature_map & FEATURE_BITMAP_OFFSET != 0 {
                superblock.bitmap_header = superblock.read_bitmap_header(file, direct);
                if superblock.bitmap_header.is_none() {
                    superblock.feature_map &= !FEATURE_BITMAP_OFFSET;
                }
            }
            return Ok(Some(superblock));
        }
        Ok(None)
    }

    /// super1.c:978 `info->array.ctime = sb->ctime` 拿的是盘上完整的 64 位（低 40 位是
    /// 秒、高 24 位是微秒），而 `Superblock::ctime` 在 parse 时就砍掉了高 24 位
    /// （examine_super1 只打印秒）。compare_super1（super1.c:2185）与
    /// guess_super_type（util.c:1345）用的都是未砍的那个值。
    pub(crate) fn raw_ctime(&self) -> u64 {
        self.raw
            .get(64..72)
            .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
            .map(u64::from_le_bytes)
            .unwrap_or(self.ctime)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 512 {
            return Err(RaidError::InvalidSuperblock("超级块长度不足".into()));
        }
        let max_dev = le32(bytes, 220);
        if max_dev > 1920 || SUPERBLOCK_HEADER + max_dev as usize * 2 > bytes.len() {
            return Err(RaidError::InvalidSuperblock("超级块 max_dev 无效".into()));
        }
        let mut roles = Vec::with_capacity(max_dev as usize);
        for index in 0..max_dev as usize {
            roles.push(u16::from_le_bytes([
                bytes[SUPERBLOCK_HEADER + index * 2],
                bytes[SUPERBLOCK_HEADER + index * 2 + 1],
            ]));
        }
        let name_bytes = &bytes[32..64];
        let name_len = name_bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name_bytes.len());
        Ok(Self {
            magic: le32(bytes, 0),
            major_version: le32(bytes, 4),
            minor: metadata_minor_from_super_offset(le64(bytes, 144)),
            feature_map: le32(bytes, 8),
            array_uuid: bytes[16..32].try_into().unwrap(),
            name: String::from_utf8_lossy(&name_bytes[..name_len]).into_owned(),
            ctime: le64(bytes, 64) & 0xffffffffff,
            level: le32(bytes, 72) as i32,
            layout: le32(bytes, 76),
            size: le64(bytes, 80),
            chunksize: le32(bytes, 88),
            raid_disks: le32(bytes, 92),
            bitmap_offset: le32(bytes, 96) as i32,
            // super1.c:66：new_level 是 union{bitmap_offset;ppl} 之后的独立 __u32，
            // 不是同一个字（老内核 md_p.h 里它们是 union，mdadm 4.3 已分开）。
            new_level: le32(bytes, 100) as i32,
            reshape_position: le64(bytes, 104),
            delta_disks: le32(bytes, 112) as i32,
            new_layout: le32(bytes, 116),
            new_chunk: le32(bytes, 120),
            new_offset: le32(bytes, 124) as i32,
            data_offset: le64(bytes, 128),
            data_size: le64(bytes, 136),
            super_offset: le64(bytes, 144),
            recovery_offset: le64(bytes, 152),
            dev_number: le32(bytes, 160),
            corrected_reads: le32(bytes, 164),
            device_uuid: bytes[168..184].try_into().unwrap(),
            devflags: bytes[184],
            bblog_shift: bytes[185],
            bblog_size: u16::from_le_bytes([bytes[186], bytes[187]]),
            bblog_offset: le32(bytes, 188) as i32,
            utime: le64(bytes, 192) & 0xffffffffff,
            events: le64(bytes, 200),
            resync_offset: le64(bytes, 208),
            checksum: le32(bytes, 216),
            max_dev,
            roles,
            // 位图超级块要另外从位区读（scan 才知道 fd 与偏移），parse() 只拿到 4KiB 超级块
            bitmap_header: None,
            raw: bytes.to_vec(),
        })
    }

    pub fn create(
        array_uuid: [u8; 16],
        name: String,
        level: i32,
        layout: u32,
        size: u64,
        chunksize: u32,
        raid_disks: u32,
        total_slots: usize,
        data_offset: u64,
        minor: u32,
        members: &[NewMember],
    ) -> Self {
        let rounded = ((SUPERBLOCK_HEADER + total_slots * 2 + 511) / 512) * 512;
        let max_dev = ((rounded - SUPERBLOCK_HEADER) / 2) as u32;
        let mut roles = vec![ROLE_SPARE; max_dev as usize];
        for member in members {
            if let Some(role) = member.role {
                if (member.dev_number as usize) < roles.len() {
                    roles[member.dev_number as usize] = role;
                }
            }
        }
        let ctime = chrono::Utc::now().timestamp().max(0) as u64;
        // 上游 write_init_super1 的 1.1/1.2 分支：bad block log 放在位图预留区之后
        // （从超级块起点算起），预留区放不下时才退到 data_offset 前 8 扇区，两处都
        // 放不下才整体禁用 bblog。两个分支都以 sb_offset 为基（1.1 是 0、1.2 是 8）。
        let bm_space = choose_bm_space(size);
        let sb_offset: u64 = if minor == 2 { 8 } else { 0 };
        let (bblog_size, bblog_offset) = if minor == 0 {
            // write_init_super1 的 case 0（super1.c:2079-2093）：坏块日志固定贴在尾部
            // 超级块前 8 扇区，与位图预留区无关。
            (8, -8)
        } else if data_offset >= sb_offset + 8 + bm_space + 8 {
            (8, (8 + bm_space) as i32)
        } else if data_offset >= sb_offset + 16 {
            (8, (data_offset - 8 - sb_offset) as i32)
        } else {
            (0, 0)
        };
        let mut superblock = Self {
            magic: MD_SB_MAGIC,
            major_version: 1,
            minor,
            feature_map: if level == 0 && layout != 0 {
                FEATURE_RAID0_LAYOUT
            } else {
                0
            },
            array_uuid,
            name,
            ctime,
            level,
            layout,
            size,
            chunksize,
            raid_disks,
            bitmap_offset: 0,
            // init_super1（super1.c:1627-1631）拿到的是 SUPER1_SIZE 的清零缓冲，
            // write_init_super1 只填 level/layout/chunksize 本身，从不碰 new_* 与
            // reshape_position/delta_disks（super1.c:1959-2110 的赋值清单里没有这几
            // 个字段）——它们只由内核在 reshape 途中经 update_super1 写。parity-v52
            // 把这几列加进 save_super 后，所有 *-create 用例都栽在这里。
            new_level: 0,
            reshape_position: 0,
            delta_disks: 0,
            new_layout: 0,
            new_chunk: 0,
            new_offset: 0,
            data_offset,
            data_size: 0,
            // init_super1 只把 super_offset 置 0，真正的尾部位置要到 write_init_super1
            // 按每台设备的容量算（for_device）；1.2 的 8 扇区在这里就能定下来。
            super_offset: sb_offset,
            recovery_offset: 0,
            dev_number: 0,
            corrected_reads: 0,
            device_uuid: [0; 16],
            devflags: 0,
            bblog_shift: 0,
            bblog_size,
            bblog_offset,
            utime: ctime,
            events: 0,
            resync_offset: 0,
            checksum: 0,
            max_dev,
            roles,
            bitmap_header: None,
            raw: vec![0; SUPERBLOCK_BYTES],
        };
        superblock.refresh_checksum();
        superblock
    }

    /// 上游 super1.c:2484 add_internal_bitmap1() 的 1.1/1.2 两个分支（creating 由
    /// data_size==0 判定，与上游一致）：
    /// - 创建时（Create.c:1167）位图区固定在超级块后 4KiB（bitmap_offset=8 扇区，内核
    ///   md.c:1936 据此置 bitmap_info.offset），可用空间是预留的 choose_bm_space(size)，
    ///   并要按 write_init_super1 重排 bad block log。
    /// - 在线加位图时（Grow.c:415）可用空间从超级块算到 bblog 结尾，may_change（内核有
    ///   bitmap/location）同样留 4KiB 给超级块，否则只能从超级块后 1KiB 开始并留 1KiB；
    ///   上游这时不会 store_super，只写位图区。
    /// 未指定 chunk 时取 max(装得下的最小 chunk, 64MiB)。成功后置 FEATURE_BITMAP_OFFSET
    /// 并返回 write_bitmap1()（nodes=0）要写进位图区的完整缓冲：整片 0xFF，开头 256 字节
    /// 是 bitmap_super。失败由调用方按各自入口的文案报告。
    pub fn add_internal_bitmap(
        &mut self,
        chunk_bytes: Option<u32>,
        delay: u32,
        write_behind: u32,
        bitmap_size: u64,
        may_change: bool,
        major: u32,
    ) -> Result<Vec<u8>> {
        let creating = self.data_size == 0;
        let (mut offset, mut room, bbl_size) = if creating {
            // room = choose_bm_space(size) + 8，随后统一再减去 bbl_size=8；
            // 1.0 的 offset=0 是 super1.c:2545 的“可移动”哨兵，位图最终在超级块之前。
            (
                if self.minor == 0 { 0 } else { 4 * 2 },
                choose_bm_space(self.size) as i64 + 8,
                8i64,
            )
        } else {
            let mut room = self.data_offset as i64 - self.super_offset as i64;
            let mut bbl_size = i64::from(self.bblog_size);
            if bbl_size != 0 {
                room = i64::from(self.bblog_offset) + bbl_size;
            } else {
                bbl_size = 8;
            }
            if may_change {
                (4 * 2, room - 4 * 2, bbl_size)
            } else {
                // 没有 bitmap/location 的老内核：只能贴在超级块后面，且不再预留 bblog
                (2, room - 2, 0)
            }
        };
        room -= bbl_size;
        let chunk = bitmap_chunk_bytes(chunk_bytes, room, bitmap_size)
            .ok_or_else(|| RaidError::Validation(BITMAP_ADD_INTERNAL.into()))?;
        if creating && self.minor == 0 {
            // super1.c:2611-2618：哨兵还是 0 时按位图实际字节数向上取整到 4KiB，
            // 位图落在超级块前 room+bblog 扇区处（所以 offset 是负的）。
            let bits = (bitmap_size.saturating_mul(512)) / u64::from(chunk) + 1;
            let pages = ((bits + 7) / 8 + BITMAP_SUPER_BYTES as u64 + 4095) / 4096 * 8;
            offset = -(pages as i32 + bbl_size as i32);
        }
        self.bitmap_offset = offset;
        self.feature_map |= FEATURE_BITMAP_OFFSET;
        if creating && self.minor != 0 {
            // write_init_super1()（super1.c:2050）用实际位图大小重算 bad block log 位置
            let bm_space = calc_bitmap_size(bitmap_size, chunk, 4096) >> 9;
            if self.data_offset >= self.super_offset + 8 + bm_space + 8 {
                self.bblog_size = 8;
                self.bblog_offset = (8 + bm_space) as i32;
            } else if self.data_offset >= self.super_offset + 16 {
                self.bblog_size = 8;
                self.bblog_offset = (self.data_offset - 8 - self.super_offset) as i32;
            } else {
                self.bblog_size = 0;
                self.bblog_offset = 0;
            }
        }
        let mut header = [0u8; BITMAP_SUPER_BYTES];
        header[0..4].copy_from_slice(&BITMAP_MAGIC.to_le_bytes());
        header[4..8].copy_from_slice(&major.to_le_bytes());
        header[8..24].copy_from_slice(&self.array_uuid);
        header[40..48].copy_from_slice(&bitmap_size.to_le_bytes());
        header[52..56].copy_from_slice(&chunk.to_le_bytes());
        header[56..60].copy_from_slice(&delay.to_le_bytes());
        header[60..64].copy_from_slice(&write_behind.to_le_bytes());
        // nodes（offset 68）保持 0：候选不支持 cluster-md
        let boundary = if self.bitmap_offset as u32 & 7 != 0 {
            512
        } else {
            4096
        };
        // 上游按 calc_bitmap_size 的实际字节数写，不多不少：bitmap_offset 不 aligned
        // 到 8 扇区（在线加位图的老内核退化路径）时只有 512 字节，写满 4K 会盖掉超级块尾部。
        let mut towrite = calc_bitmap_size(bitmap_size, chunk, boundary) as usize;
        let mut buffer = Vec::new();
        while towrite > 0 {
            let length = towrite.min(4096);
            // 节点 0 的位图整片置脏，装配后内核按位图做一次完整 resync
            buffer.extend(vec![0xff; length]);
            towrite -= length;
        }
        buffer[..BITMAP_SUPER_BYTES].copy_from_slice(&header);
        // 上游 add_internal_bitmap1 把同一份头留在 st->sb+4096 里，后续任何一次
        // write_bitmap（包括 --add 新盘）都抄它，不重算几何。
        self.bitmap_header = Some(header);
        if creating {
            self.refresh_checksum();
        }
        Ok(buffer)
    }

    /// 位图区在盘上的绝对字节偏移（locate_bitmap1：super_offset + bitmap_offset 扇区），
    /// 没有内部位图时为 None。
    pub fn internal_bitmap_position(&self) -> Option<u64> {
        if self.feature_map & FEATURE_BITMAP_OFFSET == 0 {
            return None;
        }
        // 1.0 的 bitmap_offset 是负数（位图在尾部超级块之前），必须按有符号加法算。
        Some((self.super_offset as i64 + i64::from(self.bitmap_offset)).max(0) as u64 * 512)
    }

    /// load_super1 的那次位图头检查（super1.c:2370-2377）：上游 `aread(&afd, bsb, 512)`
    /// 读的是对齐缓冲区开头，这里同样按整页读再截 bitmap_super_s 的 256 字节；magic 不是
    /// BITMAP_MAGIC 或 UUID 不是阵列 UUID 都算无效（返回 None，调用方按 no_bitmap 处理）。
    fn read_bitmap_header(&self, file: &File, direct: bool) -> Option<[u8; BITMAP_SUPER_BYTES]> {
        let position = self.internal_bitmap_position()?;
        let bytes = if direct {
            aligned_read(file, position, SUPERBLOCK_BYTES).ok()?
        } else {
            let mut bytes = vec![0u8; SUPERBLOCK_BYTES];
            let mut reader = file;
            if reader
                .seek(SeekFrom::Start(position))
                .ok()
                .and_then(|_| reader.read_exact(&mut bytes).ok())
                .is_none()
            {
                return None;
            }
            bytes
        };
        if bytes.len() < BITMAP_SUPER_BYTES
            || le32(&bytes, 0) != BITMAP_MAGIC
            || bytes[8..24] != self.array_uuid[..]
        {
            return None;
        }
        let mut header = [0u8; BITMAP_SUPER_BYTES];
        header.copy_from_slice(&bytes[..BITMAP_SUPER_BYTES]);
        Some(header)
    }

    /// bms->version（bitmap.h:150）。盘上没有有效的内部位图超级块时返 0：上游
    /// load_super1 不读位图时根本不动那块缓冲区，实测（VM g168）拿到的是新映射页的 0。
    pub fn bitmap_version(&self) -> u32 {
        self.bitmap_header
            .as_ref()
            .map_or(0, |header| le32(header, BITMAP_VERSION_OFFSET))
    }

    /// examine_super1（super1.c:358-360）与 detail_super1（super1.c:856-858）那句
    /// Cluster Name 的共同门：`bms->nodes > 0 && (feature_map & MD_FEATURE_BITMAP_OFFSET)`。
    /// 交回 (nodes, cluster_name)；名字按 C 字符串截到第一个 NUL，`%-64s` 的向右补齐
    /// 由调用方做。
    pub fn cluster_bitmap(&self) -> Option<(u32, String)> {
        let header = self.bitmap_header.as_ref()?;
        if self.feature_map & FEATURE_BITMAP_OFFSET == 0 {
            return None;
        }
        let nodes = le32(header, BITMAP_NODES_OFFSET);
        if nodes == 0 {
            return None;
        }
        let name = &header[BITMAP_CLUSTER_NAME_OFFSET..BITMAP_CLUSTER_NAME_OFFSET + 64];
        let len = name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name.len());
        Some((nodes, String::from_utf8_lossy(&name[..len]).into_owned()))
    }

    /// super1.c:1378 `calc_bitmap_size(bms, 4096) >> 9` 需要的位图几何：从已读入的
    /// bitmap_super 取 sync_size@40（扇区）与 chunksize@52（字节）。没有内部位图头或
    /// chunk 为 0 时返 None，调用方按“无位图、bm_sectors=0”处理。
    pub(crate) fn bitmap_geometry(&self) -> Option<(u64, u32)> {
        let header = self.bitmap_header?;
        let chunksize = le32(&header, 52);
        if chunksize == 0 {
            return None;
        }
        Some((le64(&header, 40), chunksize))
    }

    /// write_bitmap1(NodeNumUpdate)（super1.c:2682-2818）给 --add 新盘写的那整段位区：
    /// 长度是 calc_bitmap_size(sync_size, chunksize, boundary)，boundary 按 bitmap_offset
    /// 有没有 8 扇区对齐取 4096/512；内容是整片 0xFF（新位图全脏），只有开头 256 字节换成
    /// 从样本盘抄来的那份 bitmap_super（上游的 `memcpy(buf, bms, sizeof(bitmap_super_t))`）。
    /// 没有内部位图、或位图头无效（scan 已清掉特征位）时返回 None，调用方一个字都不写。
    pub fn copied_bitmap_payload(&self) -> Option<Vec<u8>> {
        let header = self.bitmap_header?;
        let chunksize = le32(&header, 52);
        if chunksize == 0 {
            return None;
        }
        let boundary = if (self.bitmap_offset as u32) & 7 != 0 {
            512
        } else {
            4096
        };
        let length = calc_bitmap_size(le64(&header, 40), chunksize, boundary) as usize;
        let mut buffer = vec![0xffu8; length];
        buffer[..BITMAP_SUPER_BYTES].copy_from_slice(&header);
        Some(buffer)
    }

    /// super1.c:712-843 copy_metadata1() 要原样抄走的区段：超级块本身 4KiB，加上
    /// feature_map 指出的内部位图区（长度按 calc_bitmap_size(…, 512)，不是向上取整到
    /// 4KiB）和坏块日志（bblog_size * 512）。偏移都是 super_offset 之上的扇区增量，
    /// 与上游的 `(int32_t)` 有符号加法一致；任一段读不出来即等价于上游 goto err。
    pub(crate) fn copy_regions(&self, file: &File) -> Option<Vec<(u64, usize)>> {
        // super1.c:756-760：拷元数据前先算一次 calc_sb_1_csum，不等就 goto err。
        // 这是整条读侧链里唯一比校验和的地方——load_super1 只看 magic/major_version/
        // super_offset（super1.c:2315-2337），所以 --dump 对坏了 csum 的盘会先建好
        // 转储文件、再在 copy_metadata 处失败（Dump.c:104，g90 D1）。
        if !self.checksum_valid() {
            return None;
        }
        let base = self.super_offset * 512;
        let mut regions = vec![(base, SUPERBLOCK_BYTES)];
        if self.feature_map & FEATURE_BITMAP_OFFSET != 0 {
            let offset =
                (self.super_offset as i64 + i64::from(self.bitmap_offset)).max(0) as u64 * 512;
            // super1.c:772 先按 “bytes = 4096 的估计值”读一满页再算真正的位图长度；
            // 只读 256 字节在 O_DIRECT 下不是 512 的倍数，pread 会直接 EINVAL。
            let header = aligned_read(file, offset, SUPERBLOCK_BYTES).ok()?;
            if header.len() < BITMAP_SUPER_BYTES {
                return None;
            }
            let length = calc_bitmap_size(le64(&header, 40), le32(&header, 52), 512);
            regions.push((offset, usize::try_from(length).ok()?));
        }
        if self.bblog_size != 0
            && self.bblog_size <= 100
            && self.bblog_offset != 0
            && self.feature_map & FEATURE_BAD_BLOCKS != 0
        {
            let offset =
                (self.super_offset as i64 + i64::from(self.bblog_offset)).max(0) as u64 * 512;
            regions.push((offset, usize::from(self.bblog_size) * 512));
        }
        Some(regions)
    }

    /// `resync_offset` 由调用方给，对应上游 super1.c:1690-1694：`info->state &
    /// (1<<MD_SB_CLEAN)` 才写 MaxSector（已同步），否则写 0，内核 RUN_ARRAY 后随即跑一遍
    /// 完整 recovery。判定条件在 Create.c:1057-1066。
    pub fn for_device(
        &self,
        member: &NewMember,
        device_sectors: u64,
        events: u64,
        resync_offset: u64,
    ) -> Self {
        let mut superblock = self.clone();
        superblock.dev_number = member.dev_number;
        superblock.device_uuid = member.device_uuid;
        superblock.devflags = member.devflags;
        if superblock.minor == 0 {
            // write_init_super1 的 case 0（super1.c:2079-2093）：超级块按本盘容量取尾部
            // 4KiB 对齐位置，data_size 是“超级块位置减位图/bblog 预留”，而不是
            // 1.1/1.2 那种“盘容量减 data_offset”。
            let sb_offset = device_sectors.saturating_sub(16) & !7;
            superblock.super_offset = sb_offset;
            let mut bm_space = if superblock.feature_map & FEATURE_BITMAP_OFFSET != 0 {
                (-i64::from(superblock.bitmap_offset)).max(0)
            } else {
                choose_bm_space(self.size) as i64 + 8
            };
            if (sb_offset as i64) < self.size as i64 + bm_space {
                bm_space = (sb_offset as i64) - self.size as i64;
            }
            superblock.data_size = (sb_offset as i64 - bm_space).max(0) as u64;
            if bm_space >= 8 {
                superblock.bblog_size = 8;
                superblock.bblog_offset = -8;
            } else {
                superblock.bblog_size = 0;
                superblock.bblog_offset = 0;
            }
        } else {
            superblock.data_size = device_sectors.saturating_sub(superblock.data_offset);
        }
        superblock.events = events;
        superblock.resync_offset = resync_offset;
        superblock.recovery_offset = 0;
        if superblock.max_dev <= member.dev_number && superblock.max_dev < 1920 {
            superblock.max_dev = member.dev_number + 1;
            superblock
                .roles
                .resize(superblock.max_dev as usize, ROLE_SPARE);
        }
        if let Some(role) = member.role {
            if (member.dev_number as usize) < superblock.roles.len() {
                superblock.roles[member.dev_number as usize] = role;
            }
        } else if (member.dev_number as usize) < superblock.roles.len() {
            superblock.roles[member.dev_number as usize] = ROLE_SPARE;
        }
        superblock.refresh_checksum();
        superblock
    }

    /// super1.c:2120-2130：write_init_super1 在算完 bblog 位置、store_super1 之前，遇到
    /// `conf_get_create_info()->bblist == 0`（mdadm.conf 的 CREATE 行写了 `bbl=no`）就把
    /// 坏块日志整体关掉。data_size 与位图位置都不受影响（它们在 switch 里已经定死），
    /// 只有这两个字段归零并重算校验和。cluster-md（st->nodes > 0）也走同一句，但候选
    /// 不支持 cluster，所以只由 CREATE 行触发。
    pub fn disable_bblog(&mut self) {
        if self.bblog_size == 0 && self.bblog_offset == 0 {
            return;
        }
        self.bblog_size = 0;
        self.bblog_offset = 0;
        self.refresh_checksum();
    }

    /// super1.c:2942-2990 的 `super1_make_v0`：`--assemble --update=metadata` 在 0.90 成员
    /// 上现造一份 1.0 超级块塞进 `st->other`，字段全部来自那份 0.90（`info` 就是
    /// getinfo_super0 的产物），只有三处额外动作：ctime 加一（super1.c:2959，guess_super
    /// 靠它挑中这份 1.0）、device_uuid 随机（super1.c:2979，由调用方给以便单测确定）、
    /// events 留 0（memset 之后没再赋值）。
    /// chunksize 按 super1.c:2963 的 `/512` 算 —— 0.90 的 chunk_size 是字节、1.x 的
    /// chunksize 字段是 512 字节扇区（内核 super_1_validate 直接当 chunk_sectors 用），
    /// 所以这个除法正好是需要的单位换算。
    /// array_uuid 走 super1.c:2957 的 `copy_uuid(..., super1.swapuuid=1)`：0.90 的
    /// info->uuid 是主机序的四个字（super0.c:395-409 uuid_from_super0），落成 1.x 盘上那
    /// 16 个字节时每个字是大端，这样 examine_super1 的 %02x 拼出来才和 examine_super0 的
    /// %08x 是同一个字符串（swapuuid 这个开关存在的全部意义）。
    /// feature_map/bitmap_offset/reshape 族/bblog/data_offset 都不写，保持 memset 的 0；
    /// 落盘只写这 1024 字节（super0.c:881-897），盘上那份 0.90 一个字都不动。
    pub fn from_super0_metadata(
        source: &Super0,
        device_sectors: u64,
        device_uuid: [u8; 16],
    ) -> Self {
        let size = u64::from(source.size) * 2;
        let roles = source
            .disks
            .iter()
            .map(|disk| {
                if disk.state & DISK0_SYNC != 0 && disk.state & DISK0_FAULTY == 0 {
                    disk.raid_disk as u16
                } else {
                    ROLE_SPARE
                }
            })
            .collect();
        // copy_uuid 的 swapuuid 分支（mdadm.h:1290：1.x 的 uuid 是 network byte order）。
        let mut array_uuid = [0u8; 16];
        for (index, word) in source.uuid.iter().enumerate() {
            array_uuid[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        let mut superblock = Self {
            magic: MD_SB_MAGIC,
            major_version: 1,
            minor: 0,
            feature_map: 0,
            array_uuid,
            name: source.md_minor.to_string(),
            ctime: u64::from(source.ctime) + 1,
            level: source.level,
            layout: source.layout,
            size,
            chunksize: source.chunk_size / 512,
            raid_disks: source.raid_disks,
            bitmap_offset: 0,
            new_level: 0,
            reshape_position: 0,
            delta_disks: 0,
            new_layout: 0,
            new_chunk: 0,
            new_offset: 0,
            data_offset: 0,
            // super1.c:2965-2968：level>0 时 data_size 直接抄 size，raid0/linear 才问
            // avail_size0（super0.c:1138-1146），它返回的就是 MD_NEW_SIZE_SECTORS。
            data_size: if source.level > 0 {
                size
            } else {
                Super0::super_offset_sectors(device_sectors).unwrap_or(0)
            },
            super_offset: device_sectors.saturating_sub(16) & !7,
            recovery_offset: 0,
            dev_number: source.this_disk.number,
            corrected_reads: 0,
            device_uuid,
            devflags: 0,
            bblog_shift: 0,
            bblog_size: 0,
            bblog_offset: 0,
            utime: u64::from(source.utime),
            events: 0,
            resync_offset: MAX_SECTOR,
            checksum: 0,
            max_dev: SUPER0_DISKS as u32,
            roles,
            bitmap_header: None,
            raw: Vec::new(),
        };
        superblock.refresh_checksum();
        superblock
    }

    /// super1.c:130/59-61：ppl 与 bitmap_offset 共用同一个 __le32（union），低 16 位是
    /// ppl.offset（相对超级块起点的带符号扇区数），高 16 位是 ppl.size（扇区数）。
    pub(crate) fn ppl_pair(&self) -> (i16, u16) {
        let packed = self.bitmap_offset as u32;
        ((packed as u16) as i16, (packed >> 16) as u16)
    }

    fn set_ppl(&mut self, offset: i16, size: u16) {
        self.bitmap_offset = ((u32::from(size) << 16) | u32::from(offset as u16)) as i32;
    }

    /// super1.c:308 md_feature_any_ppl_on()：PPL 与 multiple-PPL 两个位任一置位。
    pub(crate) fn any_ppl_on(&self) -> bool {
        self.feature_map & (FEATURE_PPL | FEATURE_MULTIPLE_PPLS) != 0
    }

    /// Assemble.c:651-742 的 `--assemble --update=X`：create_mddev 之后逐台重读成员
    /// 超级块、按 X 改字段再 store_super1 写回。这里是 super1.c:1184-1616 的可落地
    /// 子集，Ok 表示字段已改并重算过校验和（位图超级块的 uuid 同步由调用方做）。
    pub fn update_for_assemble(
        &mut self,
        update: AssembleUpdate,
        context: &AssembleUpdateContext,
    ) -> std::result::Result<(), AssembleUpdateFailure> {
        // super1.c:1196-1209：homehost 是一次“改名”，新名字取盘上 set_name 去掉 host:
        // 前缀的那一段；c->homehost 为空时根本进不了 switch，落 default 得 rv=-1。
        let mut name = context.ident_name.to_string();
        let kind = match update {
            AssembleUpdate::Homehost => {
                if context.homehost.is_none() {
                    return Err(AssembleUpdateFailure::NotUnderstood(String::new()));
                }
                name = match self.name.find(':') {
                    Some(index) => self.name[index + 1..].to_string(),
                    None => self.name.clone(),
                };
                AssembleUpdate::Name
            }
            other => other,
        };
        match kind {
            // super1.c:1212-1233：没名字就用 md 节点的次设备号，homehost 已知且拼得下
            // 就写 “host:name”（MD_NAME_MAX=32，含结尾 NUL 所以截到 31 字节）。上面已经
            // 把 homehost 换算成一次普通改名，这里再接一次只是为了让 match 全覆盖。
            AssembleUpdate::Name | AssembleUpdate::Homehost => {
                if name.is_empty() {
                    name = format!("{}", context.md_minor);
                }
                self.name = match context.homehost {
                    Some(host)
                        if !name.contains(':')
                            && host.chars().count().min(32) + 1 + name.chars().count().min(32)
                                < 32 =>
                    {
                        format!("{host}:{name}")
                    }
                    _ => name.chars().take(31).collect(),
                };
            }
            // super1.c:1355-1360：盘上位图超级块的 uuid 也要跟着改，store_super1 是按
            // locate_bitmap1 的位置写回的，所以那一步留给拿着 fd 的调用方。
            AssembleUpdate::Uuid => self.array_uuid = context.uuid,
            // super1.c:1351-1354：让内核重做 resync。
            AssembleUpdate::Resync => self.resync_offset = 0,
            // super1.c:1361-1365：位图版本是 BITMAP_MAJOR_CLUSTERED(5) 且盘上不脏时，除
            // 了清特征位还要把 resync_offset 推回 MaxSector，装配后就不做整阵 resync。
            // 候选自己只写 version 4，进这一支要靠 crafted 现场（VM g168-S10：漏掉它会让
            // 第二台盘的 events 比上游多 1，因为内核真去做了一次 resync）。
            AssembleUpdate::NoBitmap => {
                self.feature_map &= !FEATURE_BITMAP_OFFSET;
                if context.bitmap_version == BITMAP_MAJOR_CLUSTERED && !context.bitmap_dirty {
                    self.resync_offset = MAX_SECTOR;
                }
            }
            // super1.c:1484-1495：超级块在数据区之前（1.1/1.2）才把 data_size 改成
            // “整盘扇区数减 data_offset”，1.0 直接什么都不做（校验和仍会重算）。
            AssembleUpdate::DeviceSize => {
                if self.super_offset < self.data_offset {
                    self.data_size = context.device_sectors.saturating_sub(self.data_offset);
                }
            }
            // super1.c:1366-1412：重新划一块坏块日志。bitmap_offset 在这里是“相对超级块
            // 起点”的增量，而上游把它和绝对位置混着比（1.2 时 sb_offset=8 恰好近似），
            // 照抄才能对得上 bblog_offset。
            AssembleUpdate::Bbl => {
                let sb_offset = self.super_offset as i64;
                let data_offset = self.data_offset as i64;
                let mut bitmap_offset = 0i64;
                let mut bm_sectors = 0i64;
                if self.feature_map & FEATURE_BITMAP_OFFSET != 0 {
                    bitmap_offset = i64::from(self.bitmap_offset);
                    let (sync_size, chunk_bytes) = context.bitmap.unwrap_or((0, 0));
                    bm_sectors = (calc_bitmap_size(sync_size, chunk_bytes, 4096) >> 9) as i64;
                } else if self.any_ppl_on() {
                    let (offset, size) = self.ppl_pair();
                    bitmap_offset = i64::from(offset);
                    bm_sectors = i64::from(size);
                }
                if sb_offset < data_offset {
                    let mut bb_offset = sb_offset + 8;
                    if bm_sectors != 0 && bitmap_offset > 0 {
                        bb_offset = bitmap_offset + bm_sectors;
                    }
                    while bb_offset < sb_offset + 8 + 32 * 2 && bb_offset + 16 <= data_offset {
                        bb_offset += 8;
                    }
                    if bb_offset + 8 <= data_offset {
                        self.bblog_size = 8;
                        self.bblog_offset = bb_offset as i32;
                    }
                } else {
                    let space = if bm_sectors != 0 && bitmap_offset < 0 {
                        -bitmap_offset - bm_sectors
                    } else {
                        sb_offset - data_offset - self.data_size as i64
                    };
                    if space >= 8 {
                        self.bblog_size = 8;
                        self.bblog_offset = -8;
                    }
                }
            }
            AssembleUpdate::NoBbl => {
                if self.feature_map & FEATURE_BAD_BLOCKS != 0 {
                    return Err(AssembleUpdateFailure::Aborted(format!(
                        "mdadm: Cannot remove active bbl from {}\n",
                        context.devname
                    )));
                }
                self.bblog_size = 0;
                self.bblog_shift = 0;
                self.bblog_offset = 0;
            }
            AssembleUpdate::ForceNoBbl => {
                self.feature_map &= !FEATURE_BAD_BLOCKS;
                self.bblog_size = 0;
                self.bblog_shift = 0;
                self.bblog_offset = 0;
            }
            // super1.c:1428-1478：bblog_offset 走的是 `long = __le32_to_cpu(...)`，1.0 那个
            // -8 会被当成 4294967288 参与运算，这里同样按无符号拓宽抄一遍。
            AssembleUpdate::Ppl => {
                if self.feature_map & FEATURE_BITMAP_OFFSET != 0 {
                    return Err(AssembleUpdateFailure::Aborted(
                        "mdadm: Cannot add PPL to array with bitmap\n".into(),
                    ));
                }
                if self.feature_map & FEATURE_JOURNAL != 0 {
                    return Err(AssembleUpdateFailure::Aborted(
                        "mdadm: Cannot add PPL to array with journal\n".into(),
                    ));
                }
                let sb_offset = self.super_offset as i64;
                let data_offset = self.data_offset as i64;
                let bb_offset = self.bblog_offset as u32 as i64;
                let offset;
                if sb_offset < data_offset {
                    offset = 8;
                } else {
                    let mut value =
                        -(sb_offset - data_offset - self.data_size as i64) as i32 as i64;
                    if value < i16::MIN as i64 {
                        value = i16::MIN as i64;
                    }
                    offset = value;
                }
                // C 侧的 space/offset 都是 int：bb_offset 那个无符号拓宽的大数在
                // `space = -(offset - bb_offset)` 之后被截回 32 位变成负数，1.0 的
                // --update=ppl 因此必然报“空间不够”。用 i64 一路算下去会写成 PPL。
                let mut space = if sb_offset < data_offset {
                    if bb_offset != 0 {
                        bb_offset - 8
                    } else {
                        data_offset - sb_offset - 8
                    }
                } else {
                    -(offset - bb_offset)
                } as i32 as i64;
                if space < (PPL_HEADER_SIZE >> 9) + 8 {
                    return Err(AssembleUpdateFailure::Aborted(
                        "mdadm: Not enough space to add ppl\n".into(),
                    ));
                }
                if space >= MULTIPLE_PPL_AREA_SIZE_SUPER1 >> 9 {
                    space = MULTIPLE_PPL_AREA_SIZE_SUPER1 >> 9;
                } else {
                    // super1.c:314 choose_ppl_space()：位图头 8 扇区 + max(chunk, 64KiB)，
                    // chunk 在这里是超级块里的扇区数（128*2 = 256 扇区）。
                    let optimal = 8 + i64::from(self.chunksize.max(128 * 2));
                    if space > optimal {
                        space = optimal;
                    }
                    if space > u16::MAX as i64 {
                        space = u16::MAX as i64;
                    }
                }
                self.set_ppl(offset as i16, space as u16);
                self.feature_map |= FEATURE_PPL;
            }
            AssembleUpdate::NoPpl => self.feature_map &= !(FEATURE_PPL | FEATURE_MULTIPLE_PPLS),
            // super1.c:1594-1608：raid0 之外先 pr_err 再 rv=-1，所以调用方那句
            // “not understood for 1.x metadata” 会跟在后面一起打出来。
            AssembleUpdate::LayoutOriginal
            | AssembleUpdate::LayoutAlternate
            | AssembleUpdate::LayoutUnspecified => {
                if self.level != 0 {
                    return Err(AssembleUpdateFailure::NotUnderstood(format!(
                        "mdadm: {}: {} only supported for RAID0\n",
                        context.devname, context.label
                    )));
                }
                if kind == AssembleUpdate::LayoutUnspecified {
                    self.feature_map &= !FEATURE_RAID0_LAYOUT;
                    self.layout = 0;
                } else {
                    self.feature_map |= FEATURE_RAID0_LAYOUT;
                    self.layout = if kind == AssembleUpdate::LayoutOriginal {
                        1
                    } else {
                        2
                    };
                }
            }
            // super1.c:1496-1578：revert-reshape。
            // 1) 没在途 reshape → pr_err + rv=-2（仍会走到 1613 重算校验和，但调用方
            //    Assemble.c:712 见到 err<0 直接放弃装配，不会 store_super）。
            // 2) NOBACKUP 变体 + reshape_position==0 + delta 非零（或 delta==0 且没标
            //    BACKWARDS）：reshape 根本没起步，只需清掉 RESHAPE_ACTIVE 并把盘数退回
            //    delta_disks（super1.c:1515-1525）。注意上游比的是
            //    `__le32_to_cpu(sb->delta_disks) > 0`，而 delta_disks 在超级块里是
            //    __u32（super1.c:45），所以缩容途中的 -1（盘上 0xFFFFFFFF）也算“> 0”，
            //    捷径对 delta<0 同样成立；只有 delta==0 且带 BACKWARDS 才落普通反转分支。
            //    VM g143 s5 实测：上游把 raid=3/delta=-1 直接写成 raid=4/delta=0/fm=0，
            //    layout/chunk 一律不换向。
            // 3) 其余情况按 level456 的对齐门检验后“取反”：盘数减去 delta、delta 取反
            //    （delta==0 时改成异或 RESHAPE_BACKWARDS）、layout/chunk 与新旧互换、
            //    NEW_OFFSET 开着时把 data_offset/data_size/new_offset 三笔一起翻。
            AssembleUpdate::RevertReshape | AssembleUpdate::RevertReshapeNoBackup => {
                if self.feature_map & FEATURE_RESHAPE_ACTIVE == 0 {
                    return Err(AssembleUpdateFailure::Aborted(format!(
                        "mdadm: No active reshape to revert on {}\n",
                        context.devname
                    )));
                }
                if matches!(kind, AssembleUpdate::RevertReshapeNoBackup)
                    && self.reshape_position == 0
                    && (self.delta_disks != 0 || self.feature_map & FEATURE_RESHAPE_BACKWARDS == 0)
                {
                    self.feature_map &= !FEATURE_RESHAPE_ACTIVE;
                    self.raid_disks = (self.raid_disks as i32 - self.delta_disks) as u32;
                    self.delta_disks = 0;
                } else {
                    // mdadm.h:885 is_level456()。
                    if matches!(self.level, 4 | 5 | 6) {
                        // super1.c:1539-1551：reshape_position 必须是“新布局下每个
                        // stripe 的数据区长度”的整数倍，否则只能搬块，上游直接拒。
                        // 减数是 raid6 两路校验、其它 level456 一路（super1.c:1544-1546）。
                        let data_disks = self.raid_disks as i64
                            - i64::from(self.delta_disks)
                            - (i64::from(self.level == 6) + 1);
                        let step = i64::from(self.new_chunk).checked_mul(data_disks);
                        let misaligned = match step {
                            Some(step) if step != 0 => (self.reshape_position as i64) % step != 0,
                            // 上游这里会除零崩溃；内核写的 reshape 超级块在 level456 上
                            // new_chunk 恒非零（md.c:2168），走不到这一支。
                            _ => true,
                        };
                        if misaligned {
                            return Err(AssembleUpdateFailure::Aborted(
                                "mdadm: Reshape position is not suitably aligned.\n\
                                 mdadm: Try normal assembly and stop again\n"
                                    .into(),
                            ));
                        }
                    }
                    self.raid_disks = (self.raid_disks as i32 - self.delta_disks) as u32;
                    if self.delta_disks == 0 {
                        self.feature_map ^= FEATURE_RESHAPE_BACKWARDS;
                    } else {
                        self.delta_disks = -self.delta_disks;
                    }
                    std::mem::swap(&mut self.new_layout, &mut self.layout);
                    std::mem::swap(&mut self.new_chunk, &mut self.chunksize);
                    if self.feature_map & FEATURE_NEW_OFFSET != 0 {
                        let delta = i64::from(self.new_offset);
                        self.data_offset = (self.data_offset as i64 + delta) as u64;
                        self.new_offset = -self.new_offset;
                        self.data_size = (self.data_size as i64 - delta) as u64;
                    }
                }
            }
        }
        // super1.c:1613：switch 出来无论改没改成都要重算校验和。
        self.refresh_checksum();
        Ok(())
    }

    pub fn refresh_checksum(&mut self) {
        self.raw = self.serialize();
        self.checksum = calculate_checksum(&self.raw, self.max_dev as usize);
        put_u32(&mut self.raw, 216, self.checksum);
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut bytes = vec![0u8; SUPERBLOCK_BYTES];
        put_u32(&mut bytes, 0, MD_SB_MAGIC);
        put_u32(&mut bytes, 4, 1);
        // super1.c:1764-1830 的 store_super1 原样写回缓冲区，用户态从不清理特征位：
        // MD_FEATURE_REPLACEMENT/NEW_OFFSET 是内核在 reshape/replace 期间写的
        // （md.c:2162/2177），掩掉会让在途状态在 mdadm 重写超级块后凭空消失。
        put_u32(&mut bytes, 8, self.feature_map);
        bytes[16..32].copy_from_slice(&self.array_uuid);
        let name = self.name.as_bytes();
        let count = name.len().min(31);
        bytes[32..32 + count].copy_from_slice(&name[..count]);
        put_u64(&mut bytes, 64, self.ctime & 0xffffffffff);
        put_u32(&mut bytes, 72, self.level as u32);
        put_u32(&mut bytes, 76, self.layout);
        put_u64(&mut bytes, 80, self.size);
        put_u32(&mut bytes, 88, self.chunksize);
        put_u32(&mut bytes, 92, self.raid_disks);
        put_u32(&mut bytes, 96, self.bitmap_offset as u32);
        put_u32(&mut bytes, 100, self.new_level as u32);
        put_u64(&mut bytes, 104, self.reshape_position);
        put_u32(&mut bytes, 112, self.delta_disks as u32);
        put_u32(&mut bytes, 116, self.new_layout);
        put_u32(&mut bytes, 120, self.new_chunk);
        put_u32(&mut bytes, 124, self.new_offset as u32);
        put_u64(&mut bytes, 128, self.data_offset);
        put_u64(&mut bytes, 136, self.data_size);
        put_u64(&mut bytes, 144, self.super_offset);
        put_u64(&mut bytes, 152, self.recovery_offset);
        put_u32(&mut bytes, 160, self.dev_number);
        put_u32(&mut bytes, 164, self.corrected_reads);
        bytes[168..184].copy_from_slice(&self.device_uuid);
        bytes[184] = self.devflags;
        bytes[185] = self.bblog_shift;
        bytes[186..188].copy_from_slice(&self.bblog_size.to_le_bytes());
        put_u32(&mut bytes, 188, self.bblog_offset as u32);
        put_u64(&mut bytes, 192, self.utime & 0xffffffffff);
        put_u64(&mut bytes, 200, self.events);
        put_u64(&mut bytes, 208, self.resync_offset);
        put_u32(&mut bytes, 220, self.max_dev);
        for (index, role) in self.roles.iter().take(self.max_dev as usize).enumerate() {
            let offset = SUPERBLOCK_HEADER + index * 2;
            bytes[offset..offset + 2].copy_from_slice(&role.to_le_bytes());
        }
        bytes
    }

    pub fn raw_bytes(&self) -> &[u8] {
        &self.raw
    }

    pub fn write_to_file(&self, file: &File) -> Result<()> {
        let mut writer = file;
        writer
            .seek(SeekFrom::Start(self.super_offset * 512))
            .map_err(RaidError::Io)?;
        writer.write_all(&self.raw).map_err(RaidError::Io)?;
        writer.sync_all().map_err(RaidError::Io)?;
        Ok(())
    }

    pub fn zero(path: &Path) -> Result<()> {
        let superblock = Self::read(path)?;
        // 与上游 zero-superblock 一致：擦除不需排他持有，dm/loop holder 不应阻断。
        let file = open_block(path, false)?;
        Self::zero_from_file(&file, superblock.super_offset)
    }

    pub fn zero_from_file(file: &File, super_offset: u64) -> Result<()> {
        let mut writer = file;
        writer
            .seek(SeekFrom::Start(super_offset * 512))
            .map_err(RaidError::Io)?;
        writer
            .write_all(&vec![0u8; SUPERBLOCK_BYTES])
            .map_err(RaidError::Io)?;
        writer.sync_all().map_err(RaidError::Io)?;
        Ok(())
    }

    pub fn uuid_string(&self) -> String {
        format_uuid(&self.array_uuid)
    }

    pub fn device_uuid_string(&self) -> String {
        format_uuid(&self.device_uuid)
    }

    pub fn metadata_version(&self) -> String {
        // 上游 super-1.x.c 不存小版本号，按超级块与数据区的相对位置推导：数据区从
        // 0 扇区起的是 1.0（元数据在盘尾），超级块落在 0 扇区的是 1.1，其余在盘首的
        // 按 1.2 处理（1.3 与 1.2 的位置特征相同，只能沿用同一判定）。
        if self.data_offset == 0 {
            "1.0".into()
        } else if self.super_offset == 0 {
            "1.1".into()
        } else {
            "1.2".into()
        }
    }

    pub fn level_name(&self) -> &'static str {
        level_name(self.level)
    }

    pub fn role(&self) -> u16 {
        self.roles
            .get(self.dev_number as usize)
            .copied()
            .unwrap_or(ROLE_FAULTY)
    }

    /// super1.c:1125-1136 getinfo_super1：RESHAPE_ACTIVE 开着且 delta_disks<0 时，盘上的
    /// raid_disks 记的是“缩容完成后”的新值，getinfo 要先 `-= delta_disks` 抬回当前盘数；
    /// 后面 dev_roles 计数、best[] 槽位、enough() 用的都是这个折后的值（Assemble.c:1641/1784）。
    /// 扩容途中（delta>0）盘上已是新值，不再调整；0.90 没有 reshape 概念，恒返回原值。
    pub fn assembly_raid_disks(&self) -> u32 {
        if self.feature_map & FEATURE_RESHAPE_ACTIVE != 0 && self.delta_disks < 0 {
            return (self.raid_disks as i32 - self.delta_disks) as u32;
        }
        self.raid_disks
    }

    /// 上游 super1.c 的 working_disks：dev_roles 中 role < raid_disks 的槽位数，
    /// 即超级块认为“这个阵列还该有几块在役盘”。--fail/--remove 之后会变小，
    /// --assemble --scan --no-degraded 就是拿它判定要不要启动。计数用的 raid_disks
    /// 是 super1.c:1136 折过的那一个（`role < info->array.raid_disks`，1146）。
    pub fn working_disks(&self) -> usize {
        let raid_disks = self.assembly_raid_disks();
        self.roles
            .iter()
            .take(self.max_dev as usize)
            .filter(|role| **role < raid_disks as u16)
            .count()
    }

    /// super1.c:1121-1123 getinfo_super1：只有 feature_map 置了
    /// MD_FEATURE_RECOVERY_OFFSET 才看盘上的 recovery_offset，否则一律 MaxSector
    ///（“已同步完”）。0.90 的 getinfo_super0（super0.c:451）永远给 MaxSector，
    /// to_assembly_superblock 的转换结果里也没有那一位。
    pub fn recovery_start(&self) -> u64 {
        if self.feature_map & FEATURE_RECOVERY_OFFSET != 0 {
            self.recovery_offset
        } else {
            MAX_SECTOR
        }
    }

    pub fn checksum_valid(&self) -> bool {
        self.checksum == calculate_checksum(&self.raw, self.max_dev as usize)
    }

    pub fn reshape_active(&self) -> bool {
        self.feature_map & FEATURE_RESHAPE_ACTIVE != 0
    }

    /// super1.c:370-388（examine）与 667-690（--export）两处同源判据：
    /// `__le32_to_cpu(sb->level) > 0` 是无符号比较，LINEAR/MULTIPATH/FAULTY 这些负级别
    /// 存的是 0xFFFFxxxx，也算“大于 0”；但里边的 switch 只认 1/4/5/6/10（raid10 用
    /// 副本数做分母），其余级别 ddsks 仍为 0 → 上游不打 Array Size / MD_ARRAY_SIZE。
    /// 返回 None 即“该行不存在”；raid0 由外层 `level > 0` 排除。
    pub fn examine_array_size_bytes(&self) -> Option<u64> {
        if self.level == 0 {
            return None;
        }
        let mut ddsks: u64 = 0;
        let mut ddsks_denom: u64 = 1;
        match self.level {
            1 => ddsks = 1,
            4 | 5 => ddsks = self.raid_disks.saturating_sub(1) as u64,
            6 => ddsks = self.raid_disks.saturating_sub(2) as u64,
            10 => {
                let layout = self.layout as u32;
                ddsks = self.raid_disks as u64;
                ddsks_denom = u64::from((layout & 255) * ((layout >> 8) & 255)).max(1);
            }
            _ => {}
        }
        if ddsks == 0 {
            return None;
        }
        Some(
            self.size
                .saturating_mul(512)
                .saturating_mul(ddsks)
                .saturating_div(ddsks_denom),
        )
    }

    pub fn array_state(&self) -> String {
        let delta_extra = if self.delta_disks < 0 {
            -self.delta_disks as u32
        } else {
            0
        };
        let mut state = String::new();
        for role in 0..self.raid_disks + delta_extra {
            let count = self
                .roles
                .iter()
                .filter(|candidate| **candidate == role as u16)
                .count();
            // super1.c:567 同样是 `__le32_to_cpu(sb->level) > 0` 的无符号比较，LINEAR(-1)
            // 这类负级别也算“大于 0”，所以同槽双盘要打 R 而不是 ?。
            state.push(match count {
                0 => '.',
                1 => 'A',
                2 if self.level != 0 => 'R',
                _ => '?',
            });
        }
        state
    }

    pub fn examine_output(&self, path: &Path) -> Result<String> {
        let file = open_block_readonly(path)?;
        let sectors = block_size_sectors(&file)?;
        Ok(self.format_examine(path, sectors))
    }

    fn format_examine(&self, path: &Path, sectors: u64) -> String {
        let mut output = String::new();
        use std::fmt::Write;
        writeln!(output, "{}:", path.display()).ok();
        writeln!(output, "          Magic : {:08x}", self.magic).ok();
        writeln!(output, "        Version : {}", self.metadata_version()).ok();
        writeln!(output, "    Feature Map : 0x{:x}", self.feature_map).ok();
        writeln!(output, "     Array UUID : {}", self.uuid_string()).ok();
        writeln!(
            output,
            "           Name : {}{}",
            self.name,
            local_host_note(&self.name)
        )
        .ok();
        // super1.c:358-360：只有 cluster-md 位图（bms->nodes > 0）才多这一行，%-64s 向右
        // 补到 64 列，行尾那串空格是真在 stdout 上的。
        if let Some((_, name)) = self.cluster_bitmap() {
            writeln!(output, "   Cluster Name : {name:<64}").ok();
        }
        writeln!(output, "  Creation Time : {}", format_time(self.ctime)).ok();
        writeln!(output, "     Raid Level : {}", self.level_name()).ok();
        writeln!(output, "   Raid Devices : {}", self.raid_disks).ok();
        writeln!(output).ok();
        // 上游直接打印超级块的 data_size，不做“设备大小减 data_offset”的推算。
        writeln!(
            output,
            " Avail Dev Size : {} sectors{}",
            self.data_size,
            human_size((self.data_size as i64) << 9)
        )
        .ok();
        // super1.c:370 的 `__le32_to_cpu(sb->level) > 0` 是无符号比较：LINEAR(-1)、
        // MULTIPATH、FAULTY、容器这些负级别存的是 0xFFFFxxxx，同样进这一段。但里面的
        // switch 只认 1/4/5/6/10（super1.c:372-381），其余级别 ddsks 仍为 0 → 不打
        // Array Size；VM g137 两侧真值：linear 阵列的 --examine 有 Used Dev Size 而无
        // Array Size，跳 sign 判 `level > 0` 会把整段丢掉。
        if self.level != 0 {
            if let Some(array_size) = self.examine_array_size_bytes() {
                writeln!(
                    output,
                    "     Array Size : {} KiB{}",
                    array_size / 1024,
                    human_size(array_size as i64)
                )
                .ok();
            }
            if self.size != self.data_size {
                writeln!(
                    output,
                    "  Used Dev Size : {} sectors{}",
                    self.size,
                    human_size((self.size as i64) << 9)
                )
                .ok();
            }
        }
        if self.data_offset != 0 {
            writeln!(output, "    Data Offset : {} sectors", self.data_offset).ok();
        }
        // 上游：只有带 MD_FEATURE_NEW_OFFSET 时才打印，且值是相对 data_offset 的
        // 带符号增量（reshape 期间的目标位置）。
        if self.new_offset != 0 && self.feature_map & FEATURE_NEW_OFFSET != 0 {
            let offset = self.data_offset as i64 + self.new_offset as i64;
            writeln!(output, "     New Offset : {} sectors", offset).ok();
        }
        writeln!(output, "   Super Offset : {} sectors", self.super_offset).ok();
        if self.feature_map & FEATURE_RECOVERY_OFFSET != 0 {
            writeln!(output, "Recovery Offset : {} sectors", self.recovery_offset).ok();
        }
        let (unused_before, unused_after) = self.unused_space(sectors);
        let truncated = unused_after < 0;
        if unused_after != 1 && self.feature_map & FEATURE_NEW_OFFSET == 0 {
            // 上游 space_after 是无符号回绕值，超过 INT64_MAX 代表设备比阵列要求的
            // 小，额外输出 DEVICE TOO SMALL。
            let tail = if truncated {
                format!("after={} sectors DEVICE TOO SMALL", -unused_after)
            } else {
                format!("after={unused_after} sectors")
            };
            writeln!(
                output,
                "   Unused Space : before={unused_before} sectors, {tail}"
            )
            .ok();
        }
        writeln!(
            output,
            "          State : {}{}",
            if self.resync_offset == MAX_SECTOR {
                "clean"
            } else {
                "active"
            },
            if truncated { " TRUNCATED DEVICE" } else { "" }
        )
        .ok();
        writeln!(output, "    Device UUID : {}", self.device_uuid_string()).ok();
        writeln!(output).ok();
        if self.feature_map & FEATURE_BITMAP_OFFSET != 0 {
            writeln!(
                output,
                "Internal Bitmap : {} sectors from superblock",
                self.bitmap_offset
            )
            .ok();
        }
        // 上游 detail_super 的 reshape 块：位置用扇区/2 打印 KiB，后续几行都只在
        // 与当前值不同时才出现，New Layout 的映射表按原 level 选，末尾固定一个空行。
        if self.feature_map & FEATURE_RESHAPE_ACTIVE != 0 {
            writeln!(
                output,
                "  Reshape pos'n : {}{}",
                self.reshape_position / 2,
                human_size(self.reshape_position as i64 * 512)
            )
            .ok();
            if self.delta_disks != 0 {
                writeln!(
                    output,
                    "  Delta Devices : {} ({}->{})",
                    self.delta_disks,
                    self.raid_disks as i32 - self.delta_disks,
                    self.raid_disks
                )
                .ok();
            }
            if self.new_level != self.level {
                writeln!(output, "      New Level : {}", level_name(self.new_level)).ok();
            }
            if self.new_layout != self.layout {
                match self.level {
                    5 | 6 => {
                        writeln!(
                            output,
                            "     New Layout : {}",
                            layout_name(self.level, self.new_layout)
                        )
                        .ok();
                    }
                    10 => {
                        write!(output, "     New Layout :").ok();
                        output.push_str(&r10_layout(self.new_layout));
                        writeln!(output).ok();
                    }
                    _ => {}
                }
            }
            if self.new_chunk != self.chunksize {
                writeln!(output, "  New Chunksize : {}K", self.new_chunk / 2).ok();
            }
            writeln!(output).ok();
        }
        if self.devflags != 0 {
            let mut flags = Vec::new();
            if self.devflags & 1 != 0 {
                flags.push("write-mostly");
            }
            if self.devflags & 2 != 0 {
                flags.push("failfast");
            }
            writeln!(output, "          Flags : {}", flags.join(" ")).ok();
        }
        writeln!(output, "    Update Time : {}", format_time(self.utime)).ok();
        if self.bblog_size != 0 && self.bblog_offset != 0 {
            // 上游直接打印 bblog_offset 原值：md_p.h 说明它是“相对超级块起点的带符号
            // 扇区偏移”，1.2 为正、1.0 为负，不做任何换算。
            let present = if self.feature_map & FEATURE_BAD_BLOCKS != 0 {
                " - bad blocks present."
            } else {
                ""
            };
            writeln!(
                output,
                "  Bad Block Log : {} entries available at offset {} sectors{present}",
                self.bblog_size as u32 * 512 / 8,
                self.bblog_offset,
            )
            .ok();
        }
        let expected_checksum = calculate_checksum(&self.raw, self.max_dev as usize);
        if self.checksum_valid() {
            writeln!(output, "       Checksum : {:x} - correct", self.checksum).ok();
        } else {
            writeln!(
                output,
                "       Checksum : {:x} - expected {expected_checksum:x}",
                self.checksum
            )
            .ok();
        }
        writeln!(output, "         Events : {}", self.events).ok();
        writeln!(output).ok();
        // 上游 detail_super1：raid0 只有带 MD_FEATURE_RAID0_LAYOUT 时才打印 Layout，
        // raid10 走 print_r10_layout()，返回串自带上游 printf 的前导空格。
        let show_layout = matches!(self.level, 5 | 6)
            || (self.level == 0 && self.feature_map & FEATURE_RAID0_LAYOUT != 0)
            || self.level == 10;
        if show_layout {
            write!(output, "         Layout :").ok();
            output.push_str(&layout_text(self.level, self.layout));
            writeln!(output).ok();
        }
        if matches!(self.level, 0 | 4 | 5 | 6 | 10) {
            writeln!(output, "     Chunk Size : {}K", self.chunksize / 2).ok();
        } else if self.level == LEVEL_LINEAR {
            writeln!(output, "       Rounding : {}K", self.chunksize / 2).ok();
        }
        writeln!(output).ok();
        let role = self.role();
        let device_role = if role == ROLE_SPARE || role == ROLE_FAULTY {
            "spare".to_string()
        } else if role == ROLE_JOURNAL as u16 {
            "Journal".into()
        } else if self.feature_map & FEATURE_REPLACEMENT != 0 {
            format!("Replacement device {role}")
        } else {
            format!("Active device {role}")
        };
        writeln!(output, "   Device Role : {device_role}").ok();
        writeln!(
            output,
            "   Array State : {} ('A' == active, '.' == missing, 'R' == replacing)",
            self.array_state()
        )
        .ok();
        output
    }

    /// 上游 super1.c getinfo_super1 的 space_before/space_after：1.0（data_offset 在
    /// 超级块之前）与 1.1/1.2 走两条不同的分支，内部位图与 bad-block log 都参与边界。
    /// 两者都为 0 时上游把 space_after 置 1，examine 据此整行不打印。
    fn unused_space(&self, sectors: u64) -> (u64, i64) {
        let used = if self.level <= 0 {
            self.data_size
        } else {
            self.size
        };
        let bblog = self.bblog_offset != 0 && self.bblog_size != 0;
        let super_offset = self.super_offset as i64;
        let (before, after) = if self.data_offset < self.super_offset {
            // 1.0：元数据在设备尾部，end 取超级块、bblog、位图中最靠前的扇区。
            let mut end = super_offset;
            if bblog {
                end = end.min(super_offset + self.bblog_offset as i64);
            }
            end = end.min(super_offset + self.bitmap_offset as i64);
            let after = if self.data_offset + used < end as u64 {
                end - used as i64 - self.data_offset as i64
            } else {
                0
            };
            (self.data_offset, after)
        } else {
            // 1.1/1.2：earliest 从“超级块 + 72 扇区”起算（(32+4)*2，与内核一致）。
            let mut earliest = self.super_offset + 72;
            if bblog {
                let end = super_offset + self.bblog_offset as i64 + self.bblog_size as i64;
                earliest = earliest.max(end.max(0) as u64);
            }
            let before = self.data_offset.saturating_sub(earliest);
            // 上游用的是无符号回绕减法，设备比阵列要求的小时得到一个巨大值，
            // 这里用带符号结果表达同样的语义（负数即 DEVICE TOO SMALL）。
            let after = (sectors as i64)
                .wrapping_sub(used as i64)
                .wrapping_sub(self.data_offset as i64);
            (before, after)
        };
        if before == 0 && after == 0 {
            // 上游注释：看起来像不支持 data_offset 改动，其实只是没空间。
            (0, 1)
        } else {
            (before, after)
        }
    }

    pub fn examine_export_output(&self) -> String {
        let mut output = String::new();
        use std::fmt::Write;
        writeln!(output, "MD_LEVEL={}", self.level_name()).ok();
        writeln!(output, "MD_DEVICES={}", self.raid_disks).ok();
        if !self.name.is_empty() {
            writeln!(output, "MD_NAME={}", self.name).ok();
        }
        // 与 examine 共用同一判据（super1.c:667-690）：级别为 0 或 switch 认不出的
        // 负级别都没有 MD_ARRAY_SIZE 这一行。
        if let Some(array_size) = self.examine_array_size_bytes() {
            let size = human_size_brief(array_size as i64, true);
            if !size.is_empty() {
                writeln!(output, "MD_ARRAY_SIZE={size}").ok();
            }
        }
        writeln!(output, "MD_UUID={}", self.uuid_string()).ok();
        writeln!(output, "MD_UPDATE_TIME={}", self.utime).ok();
        writeln!(output, "MD_DEV_UUID={}", self.device_uuid_string()).ok();
        writeln!(output, "MD_EVENTS={}", self.events).ok();
        output
    }
}

pub fn calculate_checksum(bytes: &[u8], max_dev: usize) -> u32 {
    let length = SUPERBLOCK_HEADER + max_dev * 2;
    let mut sum = 0u64;
    let mut offset = 0;
    while offset + 4 <= length {
        let word = if offset == 216 {
            0
        } else {
            u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
        };
        sum += word as u64;
        offset += 4;
    }
    if offset + 2 <= length {
        sum += u16::from_le_bytes([bytes[offset], bytes[offset + 1]]) as u64;
    }
    ((sum & 0xffffffff) + (sum >> 32)) as u32
}

pub fn format_uuid(bytes: &[u8; 16]) -> String {
    let mut output = String::with_capacity(47);
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 && index % 4 == 0 {
            output.push(':');
        }
        use std::fmt::Write;
        write!(output, "{byte:02x}").ok();
    }
    output
}

pub fn parse_uuid(value: &str) -> Result<[u8; 16]> {
    // uuid.c:83-112 的跳字表是 ":. -" 四个，候选得同样宽容，否则 `--uuid=aa.bb...`
    // 这种合法写法会在语法门之后被当成无效值。
    let compact: String = value
        .chars()
        .filter(|character| !matches!(character, ':' | '.' | ' ' | '-'))
        .collect();
    if compact.len() != 32 {
        return Err(RaidError::Usage(format!("无效的 UUID: {value}")));
    }
    let mut bytes = [0u8; 16];
    for index in 0..16 {
        let text = &compact[index * 2..index * 2 + 2];
        bytes[index] = u8::from_str_radix(text, 16)
            .map_err(|_| RaidError::Usage(format!("无效的 UUID: {value}")))?;
    }
    Ok(bytes)
}

pub fn level_number(level: &str) -> Option<i32> {
    match level.to_ascii_lowercase().as_str() {
        "linear" => Some(LEVEL_LINEAR),
        // maps.c:88 pers[] 里 raid0/raid1 还各有一个惯用别名，上游 -l 认这两个拼写。
        "raid0" | "0" | "stripe" => Some(0),
        "raid1" | "1" | "mirror" => Some(1),
        "raid4" | "4" => Some(4),
        "raid5" | "5" => Some(5),
        "raid6" | "6" => Some(6),
        "raid10" | "10" => Some(10),
        "multipath" | "mp" => Some(LEVEL_MULTIPATH),
        "faulty" => Some(-5),
        _ => None,
    }
}

pub fn level_name(level: i32) -> &'static str {
    match level {
        LEVEL_LINEAR => "linear",
        0 => "raid0",
        1 => "raid1",
        4 => "raid4",
        5 => "raid5",
        6 => "raid6",
        10 => "raid10",
        LEVEL_MULTIPATH => "multipath",
        -5 => "faulty",
        _ => "unknown",
    }
}

pub fn layout_name(level: i32, layout: u32) -> String {
    let name = match level {
        0 => ["dangerous", "original", "alternate"]
            .get(layout as usize)
            .copied(),
        4 | 5 => [
            "left-asymmetric",
            "right-asymmetric",
            "left-symmetric",
            "right-symmetric",
            "parity-first",
            "parity-last",
        ]
        .get(layout as usize)
        .copied(),
        // maps.c:49-76 r6layout：16..20 是五个带 `-6` 后缀的独立条目，map_num()
        // 按表序取第一个同编号的名字，所以 18 不会回落成 “left-symmetric”
        //（VM g188 两侧真值：--detail 与 --examine 都打 left-symmetric-6）。8..10
        // 是 r6layout 独占的三个 ddf 名（VM g189 两侧真值：layout 8 打
        // ddf-zero-restart）；r5layout 里同名条目占用 0/1/2，map_num 命中的是
        // 前面的形状名，所以 level 5 那侧不需要变。
        6 => match layout {
            0 => Some("left-asymmetric"),
            1 => Some("right-asymmetric"),
            2 => Some("left-symmetric"),
            3 => Some("right-symmetric"),
            4 => Some("parity-first"),
            5 => Some("parity-last"),
            8 => Some("ddf-zero-restart"),
            9 => Some("ddf-N-restart"),
            10 => Some("ddf-N-continue"),
            16 => Some("left-asymmetric-6"),
            17 => Some("right-asymmetric-6"),
            18 => Some("left-symmetric-6"),
            19 => Some("right-symmetric-6"),
            20 => Some("parity-first-6"),
            _ => None,
        },
        10 => {
            let near = (layout & 0xff).max(1);
            let far = ((layout >> 8) & 0xff).max(1);
            let mode = if layout & 0x10000 != 0 {
                "offset"
            } else {
                "far"
            };
            return format!("near={near}, {mode}={far}");
        }
        _ => None,
    };
    // 上游所有 Layout/New Layout 打印都是 map_num(...) ?: "-unknown-"（Detail.c:547-559、
    // super1.c:461-522），带两侧连字符，不是裸 "unknown"。
    name.unwrap_or("-unknown-").to_string()
}

/// 上游 util.c print_r10_layout()：near 或 far 等于 1 时省略对应项，两者乘积为 1
/// 时只输出 NO REDUNDANCY。返回串保留上游 printf 的前导空格，便于直接拼接。
pub fn r10_layout(layout: u32) -> String {
    let near = (layout & 0xff) as i32;
    let far = ((layout >> 8) & 0xff) as i32;
    let mode = if layout & 0x10000 != 0 {
        "offset"
    } else {
        "far"
    };
    let mut out = String::new();
    if near != 1 {
        out.push_str(&format!(" near={near}"));
        if far != 1 {
            out.push(',');
        }
    }
    if far != 1 {
        out.push_str(&format!(" {mode}={far}"));
    }
    if near * far == 1 {
        out.push_str("NO REDUNDANCY");
    }
    out
}

/// Detail 那一行用的是内核 GET_ARRAY_INFO 的有符号 layout，不能夹成非负：md.c:7478-7482
/// 在 level==0 时故意把 mddev->layout 写成 -1（“Cannot trust RAID0 layout info here”），
/// 上游 Detail.c:551-554 走 map_num(r0layout, -1) 查不到于是印 `-unknown-`；若夹成 0 就
/// 会命中 r0layout 的 0 号名 “dangerous”（maps.c:84）。level 10 上游不经 map_num，保持
/// near/far 位运算原样。
pub fn layout_display(level: i32, layout: i32) -> String {
    if layout < 0 && level != 10 {
        return " -unknown-".into();
    }
    layout_text(level, layout as u32)
}

/// Detail/Examine 拼接 Layout 行用的值文本（含上游的前导空格）。
pub fn layout_text(level: i32, layout: u32) -> String {
    if level == 10 {
        r10_layout(layout)
    } else {
        format!(" {}", layout_name(level, layout))
    }
}

pub fn format_time(seconds: u64) -> String {
    let Some(timestamp) = DateTime::<Utc>::from_timestamp(seconds as i64, 0) else {
        return "unknown".into();
    };
    timestamp
        .with_timezone(&Local)
        .format("%a %b %e %T %Y")
        .to_string()
}

/// 上游 util.c human_size()：不足 5MiB 返回空串（整行就没有括号），否则返回
/// “ (255.00 MiB 267.39 MB)”。取整必须照抄 centi 算法：先换算成 1/100 单位、
/// +1 再除 2，浮点 {:.2} 的舍入结果与之不一致。
fn centi_binary(bytes: i64, scale: i64) -> (i64, i64) {
    let centi = (bytes.saturating_mul(200) / scale + 1) / 2;
    (centi / 100, centi % 100)
}

fn centi_decimal(bytes: i64, scale: i64) -> (i64, i64) {
    // 上游写成 bytes / (scale/200)，MB/GB/TB 都能被 200 整除，所以先除后加一致。
    let centi = (bytes / (scale / 200) + 1) / 2;
    (centi / 100, centi % 100)
}

/// 词头选择与上游一致：2GiB 以下用 M，2TiB 以下用 G，其余用 T。
fn size_units(bytes: i64) -> (i64, &'static str, &'static str, i64) {
    if bytes < 2 * (1 << 30) {
        (1 << 20, "MiB", "MB", 1_000_000)
    } else if bytes < 2 * (1 << 40) {
        (1 << 30, "GiB", "GB", 1_000_000_000)
    } else {
        (1 << 40, "TiB", "TB", 1_000_000_000_000)
    }
}

pub fn human_size(bytes: i64) -> String {
    if bytes < 5000 * 1024 {
        return String::new();
    }
    let (scale, binary, decimal, decimal_scale) = size_units(bytes);
    let (bi, bf) = centi_binary(bytes, scale);
    let (di, df) = centi_decimal(bytes, decimal_scale);
    format!(" ({bi}.{bf:02} {binary} {di}.{df:02} {decimal})")
}

/// 上游 human_size_brief()：--query 用 IEC（MiB/GiB/TiB），--examine --export 的
/// MD_ARRAY_SIZE 用 JEDEC（MB/GB/TB）；同样不足 5MiB 返回空串。
pub fn human_size_brief(bytes: i64, jedec: bool) -> String {
    if bytes < 5000 * 1024 {
        return String::new();
    }
    let (scale, binary, decimal, decimal_scale) = size_units(bytes);
    let (value, fraction) = if jedec {
        centi_decimal(bytes, decimal_scale)
    } else {
        centi_binary(bytes, scale)
    };
    let unit = if jedec { decimal } else { binary };
    format!("{value}.{fraction:02}{unit}")
}

/// 上游 main() 把命令行 --homehost、mdadm.conf 的 HOMEHOST= 与 gethostname() 归一成
/// 一份 c.homehost / c.require_homehost（mdadm.c:1329-1341），Create/Detail/Examine/
/// Assemble 全都复用这一份。候选同样是“一个进程只跑一条命令”，所以解析完就写进
/// 进程级的 HOME_HOST，格式化函数不必再层层传参。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeHost {
    /// 可用作 “<host>:<name>” 前缀的主机名；None 对应上游的 c.homehost == NULL。
    pub name: Option<String>,
    /// c.require_homehost：--homehost=<ignore>（或 conf 里同值）会把它关掉。
    pub require: bool,
}

static HOME_HOST: std::sync::OnceLock<HomeHost> = std::sync::OnceLock::new();

/// 命令入口调用一次；重复调用取首次，避免测试里的并发写覆盖。
pub fn set_home_host(value: HomeHost) {
    let _ = HOME_HOST.set(value);
}

pub fn home_host() -> HomeHost {
    HOME_HOST
        .get()
        .cloned()
        .unwrap_or_else(|| resolve_home_host(None))
}

/// config.c:976-981 的三个编译期默认值（Makefile:92-94 只在 Debian 包里改 CONFFILE）。
/// conffile 打不开时只换主文件，confdir 跟着换。
pub const DEFAULT_CONF_FILE: &str = "/etc/mdadm.conf";
const DEFAULT_CONF_DIR: &str = "/etc/mdadm.conf.d";
const ALT_CONF_FILE: &str = "/etc/mdadm/mdadm.conf";
const ALT_CONF_DIR: &str = "/etc/mdadm/mdadm.conf.d";

/// mdadm.c:805-811 的 -c/--config 就是 config.c:866-870 的 set_conffile()：写一个进程
/// 级变量，之后每个 conf_get_* 都只认那一个位置（load_conffile 的 `loaded` 缓存更是
/// 让整个进程只解析一次）。候选同样一次进程只跑一条命令。
static CONFIG_FILE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// 命令入口调用一次；重复调用取首次，避免测试里的并发写覆盖。
pub fn set_config_file(value: Option<&str>) {
    let _ = CONFIG_FILE.set(value.map(str::to_string));
}

/// 当前生效的 conffile 原值；没给 -c 时是 NULL（load_conffile 会填 DefaultConfFile）。
fn configured_conffile(explicit: Option<&str>) -> Option<String> {
    explicit
        .map(str::to_string)
        .or_else(|| CONFIG_FILE.get().and_then(|value| value.clone()))
}

/// mdadm.h:2047-2053 str_is_none()：以 “none” 开头的配置路径表示“不读任何配置”。
fn config_is_none(value: &str) -> bool {
    value.starts_with("none")
}

/// config.c:996-1002：conffile 恰好等于 “partitions” 时不读任何文件，只往 cdevlist 塞
/// 一个 partitions 词（load_conffile 用 dl_add 接在表尾，所以顺序与写文件时一致）。
pub fn conf_is_partitions_only(explicit: Option<&str>) -> bool {
    configured_conffile(explicit).is_some_and(|value| value == "partitions")
}

/// mdadm.c:1538 的 “No devices listed in %s” 用的是命令行的 configfile 原值，没给就
/// 用 DefaultConfFile——注意它不看 load_conffile 里被换成 CONFFILE2 的那个 conffile。
pub fn conf_source_name(explicit: Option<&str>) -> String {
    configured_conffile(explicit).unwrap_or_else(|| DEFAULT_CONF_FILE.to_string())
}

/// config.c:77-79 + 984-1016 的取文件顺序：-c 给定时只认那一个路径（它可以是目录，
/// 见 conf_file_or_dir）；没给时 conffile=CONFFILE、confdir=CONFFILE.d，且只有 CONFFILE
/// 打不开才整套换成 CONFFILE2/CONFFILE2.d。两个位置都只 fopen 一次，失败就跳过。
pub fn conf_read_paths(explicit: Option<&str>) -> Vec<PathBuf> {
    let Some(file) = configured_conffile(explicit) else {
        if Path::new(DEFAULT_CONF_FILE).exists() {
            return [DEFAULT_CONF_FILE, DEFAULT_CONF_DIR]
                .into_iter()
                .map(PathBuf::from)
                .collect();
        }
        if Path::new(ALT_CONF_FILE).exists() {
            return [ALT_CONF_FILE, ALT_CONF_DIR]
                .into_iter()
                .map(PathBuf::from)
                .collect();
        }
        // 两个主文件都不在时 confdir 仍是 DefaultConfDir，上游照样 fopen 它。
        return vec![PathBuf::from(DEFAULT_CONF_DIR)];
    };
    if config_is_none(&file) || file == "partitions" {
        return Vec::new();
    }
    vec![PathBuf::from(file)]
}

/// config.c:928-960 conf_file_or_dir()：目录就只吃其中名字不以 ‘.’ 开头、长度 ≥6 且以
/// “.conf” 结尾的项，按 strcmp 排序；普通文件直接读，打不开就算了。
fn conf_file_list(path: &Path) -> Vec<PathBuf> {
    let Ok(metadata) = std::fs::metadata(path) else {
        return Vec::new();
    };
    if !metadata.is_dir() {
        return vec![path.to_path_buf()];
    }
    let mut names: Vec<PathBuf> = std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|entry| {
                    entry
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            !name.starts_with('.') && name.len() >= 6 && name.ends_with(".conf")
                        })
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// lib.c:523-552 conf_line() 的词法：一个逻辑行 = 一个关键字 + 后续词，空行与 # 注释行
/// 跳过，缩进的续行并入同一逻辑行；引号只保护空格，本身不留在词里。上游还带了个
/// 针对旧内核 mdstat 的 ‘(auto-read-only)’ 补丁，与配置文件无关，这里不复刻。
struct ConfReader<'a> {
    chars: &'a [char],
    at: usize,
    pushed: Option<char>,
}

impl<'a> ConfReader<'a> {
    fn getc(&mut self) -> Option<char> {
        self.pushed.take().or_else(|| {
            let current = self.chars.get(self.at).copied();
            self.at += 1;
            current
        })
    }

    fn ungetc(&mut self, value: char) {
        self.pushed = Some(value);
    }
}

/// lib.c:554-604 conf_word()：allow_key 为真时（取关键字）允许跨过空行与注释行。
fn conf_word(reader: &mut ConfReader<'_>, allow_key: bool) -> Option<String> {
    let mut word = String::new();
    let mut found = false;
    while !found {
        let mut c = reader.getc()?;
        if c == '#' {
            while c != '\n' {
                let Some(next) = reader.getc() else { break };
                c = next;
            }
        }
        if c == '\n' {
            continue;
        }
        if c != ' ' && c != '\t' && !allow_key {
            reader.ungetc(c);
            break;
        }
        // 先跳掉词前的空白，再决定这个词要不要吃引号。
        while c == ' ' || c == '\t' {
            match reader.getc() {
                Some(next) => c = next,
                None => break,
            }
        }
        if c != '\n' && c != '#' {
            let mut quote: Option<char> = None;
            loop {
                found = true;
                if quote == Some(c) {
                    quote = None;
                } else if quote.is_none() && (c == '\'' || c == '"') {
                    quote = Some(c);
                } else {
                    word.push(c);
                }
                match reader.getc() {
                    Some(next)
                        if next != '\n' && (quote.is_some() || (next != ' ' && next != '\t')) =>
                    {
                        c = next;
                    }
                    other => {
                        if let Some(next) = other {
                            reader.ungetc(next);
                        }
                        break;
                    }
                }
            }
        }
    }
    found.then_some(word)
}

/// 把一个配置文件（或目录集合）拆成逻辑行的词向量：首词是关键字，其余是该行的值。
/// POLICY 行的值可以带空格（lib.c:336-413 conf_word 只在引号外切词），所以这一层必须
/// 保留词边界，不能先拼成字符串再切。
pub fn conf_word_lines(explicit: Option<&str>) -> Vec<Vec<String>> {
    let mut lines = Vec::new();
    for path in conf_read_paths(explicit) {
        for file in conf_file_list(&path) {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let chars: Vec<char> = text.chars().collect();
            let mut reader = ConfReader {
                chars: &chars,
                at: 0,
                pushed: None,
            };
            while let Some(keyword) = conf_word(&mut reader, true) {
                let mut words = vec![keyword];
                while let Some(word) = conf_word(&mut reader, false) {
                    words.push(word);
                }
                lines.push(words);
            }
        }
    }
    lines
}

/// conf_word_lines() 的字符串视图，词之间用单个空格连接，于是调用方 split_whitespace
/// 拿到的词序与上游 dl_next 完全一致。
pub fn conf_lines(explicit: Option<&str>) -> Vec<String> {
    conf_word_lines(explicit)
        .into_iter()
        .map(|words| words.join(" "))
        .collect()
}

/// config.c:105-121 match_keyword()：忽略大小写、至少 3 个字符的前缀，按 keywords[]
/// 的声明顺序取第一个命中；长度 <3 或不匹配任何关键字都算 “Unknown keyword”。
const CONF_KEYWORDS: [&str; 13] = [
    "devices",
    "array",
    "mailaddr",
    "mailfrom",
    "program",
    "create",
    "homehost",
    "homecluster",
    "auto",
    "policy",
    "part-policy",
    "sysfs",
    "monitordelay",
];

/// 行首词命中的关键字下标；None 表示上游会打 “Unknown keyword %s”。
pub fn conf_keyword(word: &str) -> Option<usize> {
    let lower = word.to_ascii_lowercase();
    if lower.len() < 3 {
        return None;
    }
    CONF_KEYWORDS
        .iter()
        .position(|keyword| keyword.starts_with(&lower))
}

pub const CONF_DEVICES: usize = 0;
pub const CONF_ARRAY: usize = 1;
pub const CONF_MAILADDR: usize = 2;
pub const CONF_MAILFROM: usize = 3;
pub const CONF_PROGRAM: usize = 4;
pub const CONF_CREATE: usize = 5;
pub const CONF_HOMEHOST: usize = 6;
/// AUTO 行的下标（config.c:83-98 的 AutoMode，处理体在 config.c:901-902/737-862）。
pub const CONF_AUTO: usize = 8;
/// config.c:904-909 交给 policyline()（policy.c:479-503）的两行。
pub const CONF_POLICY: usize = 9;
pub const CONF_PART_POLICY: usize = 10;
/// config.c:910-911 交给 sysfsline()（sysfs.c:1041-1101）的那一行。
pub const CONF_SYSFS: usize = 11;
pub const CONF_MONITORDELAY: usize = 12;

/// config.c:732-734 的三个 auto 取值。
pub const AUTO_YES: &str = "yes";
pub const AUTO_NO: &str = "no";
pub const AUTO_HOMEHOST: &str = "homehost";

/// platform.c:superlist[] 的元数据版本名（顺序照抄 `&super0, &super1, &imsm, &ddf`）。
/// autoline() 给表里每一个版本都建一条 auto= 规则，所以 `AUTO -all` 也会顺手关掉
/// imsm/ddf，而 `AUTO +1.2` 这种写法靠 config.c:842-844 落到 “1.x” 那一条。
/// policy.c:43-76 pol_new() 的 metadata 归一 strcmp 的也是这一份表。
pub const SUPERLIST: [&str; 4] = ["0.90", "1.x", "imsm", "ddf"];

/// config.c:833-845 的版本词匹配：整名相等（`-0.90`、`+imsm`）、`version[1]=='.'` 时
/// 单字符别名（`0`→0.90、`1`→1.x），以及 `1.anything` 一律算 1.x。第三条的 "1."
/// 前缀上游用的是 strncmp，大小写敏感。
fn superlist_word_matches(version: &str, word: &str) -> bool {
    if word.eq_ignore_ascii_case(version) {
        return true;
    }
    if version.as_bytes().get(1) == Some(&b'.')
        && word.len() == 1
        && word.as_bytes()[0] == version.as_bytes()[0]
    {
        return true;
    }
    version == "1.x" && word.starts_with("1.")
}

/// config.c:737-862 autoline() 的产物：每个元数据版本一条 `(metadata, auto)` 规则。
/// `auto_seen` 让第一条 AUTO 行胜出（后面的行直接 return），conf 里一条都没有时
/// load_conffile 末尾还会补一条空的 AUTO 行（config.c:1029-1035），所以
/// MDADM_CONF_AUTO 单独设置也生效；它的词是拼在这一行最前面的（config.c:779-795），
/// 于是同版本上环境变量赢过文件里的写法。
pub fn conf_auto_rules(config: Option<&str>) -> Vec<(&'static str, &'static str)> {
    let mut words: Vec<String> = Vec::new();
    for line in conf_lines(config) {
        let mut iter = line.split_whitespace();
        let Some(keyword) = iter.next() else { continue };
        if conf_keyword(keyword) != Some(CONF_AUTO) {
            continue;
        }
        words = iter.map(str::to_string).collect();
        break;
    }
    // strtok(" \t") 逐词 dl_insert 到行首，插入顺序即词序，因此环境变量在前。
    let words: Vec<String> = std::env::var("MDADM_CONF_AUTO")
        .unwrap_or_default()
        .split([' ', '\t'])
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .chain(words)
        .collect();
    auto_rules_from_words(&words)
}

/// autoline() 的词表处理体（config.c:797-859），单测直接喂词，不碰环境变量与文件。
fn auto_rules_from_words(words: &[String]) -> Vec<(&'static str, &'static str)> {
    let mut rules = Vec::new();
    let mut seen = [false; SUPERLIST.len()];
    let mut dflt: &'static str = AUTO_YES;
    let mut homehost = false;
    for word in words {
        if word.eq_ignore_ascii_case("yes") {
            dflt = AUTO_YES;
            break;
        }
        if word.eq_ignore_ascii_case("no") {
            dflt = if homehost { AUTO_HOMEHOST } else { AUTO_NO };
            break;
        }
        if word.eq_ignore_ascii_case("homehost") {
            homehost = true;
            continue;
        }
        // 既不是 yes/no/homehost，又没有 +/- 前缀的词上游直接跳过（config.c:826-827）。
        let value = match word.as_bytes().first() {
            Some(b'+') => AUTO_YES,
            Some(b'-') => {
                if homehost {
                    AUTO_HOMEHOST
                } else {
                    AUTO_NO
                }
            }
            _ => continue,
        };
        let rest = &word[1..];
        if rest.eq_ignore_ascii_case("all") {
            dflt = value;
            break;
        }
        let Some(index) = SUPERLIST
            .iter()
            .position(|version| superlist_word_matches(version, rest))
        else {
            // config.c:846-848：认不出的版本名（`+ddf-foo`、`+foo`）整词忽略。
            continue;
        };
        if seen[index] {
            // config.c:849-851：同一版本只记第一次，后面的 +/- 词不再覆盖。
            continue;
        }
        seen[index] = true;
        rules.push((SUPERLIST[index], value));
    }
    for (index, version) in SUPERLIST.iter().enumerate() {
        if !seen[index] {
            rules.push((version, dflt));
        }
    }
    rules
}

/// config.c:1165-1190 conf_test_metadata()：只看 pol_auto 里 metadata 条件命中当前版本
/// 的条目（pol_for_each 比的是 superlist 名字指针，等价于字符串相等）。有一条 yes 立即
/// 放行；否则 “阵列属于本机 + 有条 homehost 规则” 放行；再有一条 no 就拒绝；什么都没
/// 写仍然放行。POLICY 行上的 auto= 规则要等 POLICY 子系统接完才会混进这一份清单。
pub fn conf_test_metadata(version: &str, is_homehost: bool, rules: &[(&str, &str)]) -> bool {
    let mut no = false;
    let mut found_homehost = false;
    for (metadata, value) in rules {
        if *metadata != version {
            continue;
        }
        if *value == AUTO_YES {
            return true;
        }
        if *value == AUTO_HOMEHOST {
            found_homehost = true;
        }
        if *value == AUTO_NO {
            no = true;
        }
    }
    if is_homehost && found_homehost {
        return true;
    }
    !no
}

/// super1.c:952-960 match_home1()：set_name 在第 strlen(homehost) 个字节处是 `:`，且前
/// 缀就是 homehost。c.homehost 为 NULL（--homehost=<none>）时长度是 0，上游同样返 0。
pub fn match_home1(name: &str, homehost: &str) -> bool {
    let length = homehost.len();
    length > 0
        && length < 32
        && name.as_bytes().get(length) == Some(&b':')
        && name.as_bytes()[..length] == homehost.as_bytes()[..]
}

/// Assemble.c:312 / Incremental.c:226 调用 `ss->match_home(tst, c->homehost)` 时手里只有
/// 折成 mdinfo 之后的超级块，所以候选按版本名分派到两个等价实现：1.x 看 set_name 前缀，
/// 0.90 看 uuid 里 sha1(homehost) 那 8 个字节（Super0::uuid_bytes 的 [8..16] 就是
/// set_uuid2/set_uuid3 的原盘字节）。homehost 为 None 时两者都返 0。
pub fn metadata_matches_homehost(
    version: &str,
    name: &str,
    array_uuid: &[u8; 16],
    homehost: Option<&str>,
) -> bool {
    let Some(host) = homehost.filter(|host| !host.is_empty()) else {
        return false;
    };
    if version == "0.90" {
        let digest = sha1(host.as_bytes());
        return digest[..8] == array_uuid[8..16];
    }
    match_home1(name, host)
}

/// mdadm.conf 的 HOMEHOST 行（config.c:688-704）：关键字后的词逐个扫描，`<ignore>`
/// 只影响 require_homehost，第一个非 `<ignore>` 词成为 home_host，`<none>` 存成空串。
/// 注意上游是 “HOMEHOST 名字” 而不是 “HOMEHOST=名字”，后者会落到 Unknown keyword。
fn conf_home_host() -> (Option<String>, bool) {
    let mut host: Option<String> = None;
    let mut require = true;
    for line in conf_lines(None) {
        let mut words = line.split_whitespace();
        let Some(keyword) = words.next() else {
            continue;
        };
        if conf_keyword(keyword) != Some(CONF_HOMEHOST) {
            continue;
        }
        for word in words {
            if word.eq_ignore_ascii_case("<ignore>") {
                require = false;
            } else if host.is_none() {
                host = Some(if word.eq_ignore_ascii_case("<none>") {
                    String::new()
                } else {
                    word.to_string()
                });
            }
        }
    }
    (host, require)
}

/// mdadm.c:1329-1341 的归一顺序：命令行 --homehost 优先；没给且仍 require_homehost
/// 时读 conf（conf 里也可能关掉 require）；结果为 NULL 或 “<system>” 时用
/// gethostname()（上游 s_gethostname 不截域名）；空串或 “<none>” 最终退化成
/// “无 homehost 且不再要求”。
pub fn resolve_home_host(cli: Option<&str>) -> HomeHost {
    let mut require = true;
    let mut name = match cli {
        Some(value) if value.eq_ignore_ascii_case("<ignore>") => {
            require = false;
            None
        }
        Some(value) => Some(value.to_string()),
        None => None,
    };
    if name.is_none() && require {
        let (conf, conf_require) = conf_home_host();
        require = conf_require;
        name = conf;
    }
    if name.is_none()
        || name
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("<system>"))
    {
        name = system_hostname();
    }
    if name
        .as_ref()
        .is_some_and(|v| v.is_empty() || v.eq_ignore_ascii_case("<none>"))
    {
        name = None;
        require = false;
    }
    HomeHost { name, require }
}

fn system_hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value != "(none)")
}

/// 上游 is_localname()：阵列名以 “<homehost>:” 开头时只是本机范围内的标签，
/// detail/examine 会在名字后补“(local to host X)”。返回 None 表示不加后缀。
pub fn local_host_suffix(name: &str) -> Option<String> {
    // detail_super1()：homehost 为空则跳过，且前缀长度必须 < 32 才可能匹配 set_name。
    let host = home_host().name?;
    if host.len() >= 32 {
        return None;
    }
    if name.strip_prefix(&host)?.contains(':') {
        return Some(format!("local to host {host}"));
    }
    None
}

pub fn local_host_note(name: &str) -> String {
    match local_host_suffix(name) {
        Some(note) => format!("  ({note})"),
        None => String::new(),
    }
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// 0.90（super0）超级块位置：设备尾部 64 KiB 预留区的起始处，即
/// MD_NEW_SIZE_SECTORS(sectors) = (sectors & ~127) - 128。
pub const MD_RESERVED_SECTORS: u64 = 128;
pub(crate) const SUPER0_DISKS: usize = 27;
const SUPER0_DISK_BYTES: usize = 128;
const SUPER0_DISKS_OFFSET: usize = 512;
const SUPER0_DESCRIPTOR_OFFSET: usize = 3968;
const SUPER0_CSUM_FIELD: usize = 152;
pub(crate) const DISK0_FAULTY: u32 = 1 << 0;
pub(crate) const DISK0_ACTIVE: u32 = 1 << 1;
pub(crate) const DISK0_SYNC: u32 = 1 << 2;
const DISK0_REMOVED: u32 = 1 << 3;
const DISK0_WRITEMOSTLY: u32 = 1 << 9;
const DISK0_FAILFAST: u32 = 1 << 10;

/// 0.90 超级块的盘描述符（mdp_disk_t 的前 5 个 u32）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Super0Disk {
    pub number: u32,
    pub major: u32,
    pub minor: u32,
    pub raid_disk: u32,
    pub state: u32,
}

/// 0.90 超级块。上游 super0.c 按 host-endian 的 u32 数组解析，字段全部是原生单位
/// （size/chunk_size 为 KiB/字节，reshape_position 为扇区）。读路径服务
/// --detail/--examine，写路径服务 --create/--grow --bitmap=internal 的 0.90 分支。
#[derive(Debug, Clone)]
pub struct Super0 {
    pub magic: u32,
    pub minor_version: u32,
    pub patch_version: u32,
    pub uuid: [u32; 4],
    pub ctime: u32,
    pub level: i32,
    pub size: u32,
    pub nr_disks: u32,
    pub raid_disks: u32,
    pub md_minor: u32,
    pub not_persistent: u32,
    pub utime: u32,
    pub state: u32,
    pub active_disks: u32,
    pub working_disks: u32,
    pub failed_disks: u32,
    pub spare_disks: u32,
    pub checksum: u32,
    pub events_lo: u32,
    pub events_hi: u32,
    pub reshape_position: u64,
    pub new_level: i32,
    pub delta_disks: i32,
    pub new_layout: u32,
    pub new_chunk: u32,
    pub layout: u32,
    pub chunk_size: u32,
    pub disks: Vec<Super0Disk>,
    pub this_disk: Super0Disk,
    raw: Vec<u8>,
}

impl Super0 {
    /// 同 Superblock::read：上游 load_super0 的 fd 也来自 dev_open()（Examine.c:71、
    /// Detail.c:177 等），必须 O_DIRECT，否则读到的是页缓存里的旧 0.90 超级块。
    pub fn read(path: &Path) -> Result<Self> {
        let file = open_block_readonly_direct(path)?;
        Self::read_optional_from_direct_file(&file)?.ok_or_else(|| {
            RaidError::InvalidSuperblock(format!("{} 上没有有效的 0.90 超级块", path.display()))
        })
    }

    /// Query.c:47/99 用普通 open() 拿 fd 再 load_super，那条链上的 0.90 读法要跟着缓冲。
    pub fn read_buffered(path: &Path) -> Result<Self> {
        let file = open_block_readonly(path)?;
        Self::read_optional_from_file(&file)?.ok_or_else(|| {
            RaidError::InvalidSuperblock(format!("{} 上没有有效的 0.90 超级块", path.display()))
        })
    }

    /// 上游 super0.c locate_bitmap0()：0.90 的内部位图紧跟在尾部 4K 超级块之后，
    /// 且不查 feature_map（没位图时那片区域就是空洞，由调用方按 magic 判定）。
    /// 设备小于 1MiB 保留区时上游定位失败，等价于“没有位图”。
    pub fn bitmap_offset_from_file(file: &File) -> Option<u64> {
        let sectors = block_size_sectors(file).ok()?;
        Self::bitmap_offset_at_sectors(sectors)
    }

    /// super0.c:306-349 copy_metadata0() 只抄尾部 MD_NEW_SIZE_SECTORS 处的整片 64KiB
    /// （不管有没有内部位图，位图就在那 64KiB 里）。校验不过时仍返回区段，但由
    /// 调用方按 “抄写失败” 处理，因为上游正是在 copy_metadata0 里才比对 csum。
    pub(crate) fn copy_regions(&self, sectors: u64) -> Option<Vec<(u64, usize)>> {
        if !self.checksum_valid() {
            return None;
        }
        Some(self.tail_regions(sectors))
    }

    /// 尾部 64KiB 区的偏移与长度（super0.c:326-332）。
    pub(crate) fn tail_regions(&self, sectors: u64) -> Vec<(u64, usize)> {
        let offset = Self::bitmap_offset_at_sectors(sectors)
            .map(|value| value - SUPERBLOCK_BYTES as u64)
            .unwrap_or(0);
        vec![(offset, 64 * 1024)]
    }

    /// super0.c:899 store_super0 的落盘扇区（MD_NEW_SIZE_SECTORS）。--zero-superblock
    /// 擦 0.90 时要往这里写 4KiB 零，与 load_super0 的探测位置必须一致。
    pub(crate) fn super_offset_sectors(sectors: u64) -> Option<u64> {
        if sectors < MD_RESERVED_SECTORS {
            return None;
        }
        Some((sectors & !(MD_RESERVED_SECTORS - 1)) - MD_RESERVED_SECTORS)
    }

    /// super0.c 的 MD_NEW_SIZE_SECTORS(sectors) * 512 + 4096，即紧跟超级块的位图区起点。
    fn bitmap_offset_at_sectors(sectors: u64) -> Option<u64> {
        Self::super_offset_sectors(sectors).map(|value| value * 512 + SUPERBLOCK_BYTES as u64)
    }

    pub fn read_optional_from_file(file: &File) -> Result<Option<Self>> {
        Self::scan_optional(file, false)
    }

    /// 0.90 超级块位于 8MiB 对齐处，天然满足 O_DIRECT 的对齐要求，这里只需要把
    /// 读法换成对齐缓冲（与 1.x 同一理由：-X 的 fd 是 O_RDONLY|O_DIRECT）。
    pub(crate) fn read_optional_from_direct_file(file: &File) -> Result<Option<Self>> {
        Self::scan_optional(file, true)
    }

    fn scan_optional(file: &File, direct: bool) -> Result<Option<Self>> {
        Self::scan(file, block_size_sectors(file)?, direct)
    }

    /// 同 Superblock::scan，扇区数由调用方给，--restore 的转储文件靠这一条。
    pub(crate) fn scan(file: &File, sectors: u64, direct: bool) -> Result<Option<Self>> {
        if sectors < MD_RESERVED_SECTORS {
            return Ok(None);
        }
        let offset = ((sectors & !(MD_RESERVED_SECTORS - 1)) - MD_RESERVED_SECTORS) * 512;
        let bytes = if direct {
            match aligned_read(file, offset, SUPERBLOCK_BYTES) {
                Ok(bytes) if bytes.len() >= 8 => bytes,
                _ => return Ok(None),
            }
        } else {
            let mut bytes = vec![0u8; SUPERBLOCK_BYTES];
            let mut reader = file;
            if reader
                .seek(SeekFrom::Start(offset))
                .ok()
                .and_then(|_| reader.read_exact(&mut bytes).ok())
                .is_none()
            {
                return Ok(None);
            }
            bytes
        };
        // 0.90 与 1.x 共用魔数，靠 major_version 区分（1.x 固定为 1）。
        if le32(&bytes, 0) != MD_SB_MAGIC || le32(&bytes, 4) != 0 {
            return Ok(None);
        }
        Ok(Some(Self::parse(&bytes)))
    }

    /// super0.c:999-1101 load_super0() 里 `-e 0.9`/`-e 0.swap` 那一支的字节序翻转：
    /// 0.90 是 host-endian 格式，所以要把整片 MD_SB_BYTES 里每个 4 字节组反序；events 与
    /// cp_events 这两对在 md_p.h:166-176 的小端分支里是 lo 在前（156/160、164/168），反序
    /// 后它们的语义正好颠倒，super0.c:69-75 再把两对字换回来。
    pub(crate) fn swap_endian_bytes(bytes: &mut [u8]) {
        let head = SUPERBLOCK_BYTES.min(bytes.len());
        for chunk in bytes[..head].chunks_exact_mut(4) {
            chunk.reverse();
        }
        for (low, high) in [(156, 160), (164, 168)] {
            if high + 4 > bytes.len() {
                continue;
            }
            for offset in 0..4 {
                bytes.swap(low + offset, high + offset);
            }
        }
    }

    pub(crate) fn parse(bytes: &[u8]) -> Self {
        let disk_at = |base: usize| Super0Disk {
            number: le32(bytes, base),
            major: le32(bytes, base + 4),
            minor: le32(bytes, base + 8),
            raid_disk: le32(bytes, base + 12),
            state: le32(bytes, base + 16),
        };
        Self {
            magic: le32(bytes, 0),
            minor_version: le32(bytes, 8),
            patch_version: le32(bytes, 12),
            uuid: [
                le32(bytes, 20),
                le32(bytes, 52),
                le32(bytes, 56),
                le32(bytes, 60),
            ],
            ctime: le32(bytes, 24),
            level: le32(bytes, 28) as i32,
            size: le32(bytes, 32),
            nr_disks: le32(bytes, 36),
            raid_disks: le32(bytes, 40),
            md_minor: le32(bytes, 44),
            not_persistent: le32(bytes, 48),
            utime: le32(bytes, 128),
            state: le32(bytes, 132),
            active_disks: le32(bytes, 136),
            working_disks: le32(bytes, 140),
            failed_disks: le32(bytes, 144),
            spare_disks: le32(bytes, 148),
            checksum: le32(bytes, SUPER0_CSUM_FIELD),
            // 小端布局下 events_lo 在前（md_p.h 的 __BYTE_ORDER 分支）。
            events_lo: le32(bytes, 156),
            events_hi: le32(bytes, 160),
            reshape_position: le64(bytes, 176),
            new_level: le32(bytes, 184) as i32,
            delta_disks: le32(bytes, 188) as i32,
            new_layout: le32(bytes, 192),
            new_chunk: le32(bytes, 196),
            layout: le32(bytes, 256),
            chunk_size: le32(bytes, 260),
            disks: (0..SUPER0_DISKS)
                .map(|index| disk_at(SUPER0_DISKS_OFFSET + index * SUPER0_DISK_BYTES))
                .collect(),
            this_disk: disk_at(SUPER0_DESCRIPTOR_OFFSET),
            raw: bytes.to_vec(),
        }
    }

    pub fn uuid_string(&self) -> String {
        if self.minor_version >= 90 {
            format!(
                "{:08x}:{:08x}:{:08x}:{:08x}",
                self.uuid[0], self.uuid[1], self.uuid[2], self.uuid[3]
            )
        } else {
            format!("{:08x}", self.uuid[0])
        }
    }

    /// 内核 super_90_load() 是把 set_uuid0..3 四个字按主机序 memcpy 进 mddev->uuid 的，
    /// sysfs 的 md/uuid（`%pU`）和 uuid_from_super0（super0.c:397）拿到的都是这块内存，
    /// 所以与 1.x 的 set_uuid 字节串同序。VM g47 实测：set_uuid0=0x7e8b1cc5 对应
    /// sysfs 的 “c51c8b7e-...”，与 uuid_string() 的拼写正好差一个字节序。
    pub fn uuid_bytes(&self) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        for (index, word) in self.uuid.iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    pub fn events(&self) -> u64 {
        ((self.events_hi as u64) << 32) | self.events_lo as u64
    }

    /// 上游 select_devices() 不管盘上是 0.90 还是 1.x，都把超级块折成同一个
    /// mdinfo（getinfo_super0 / getinfo_super1），后续的 ident 比对、几何校验、
    /// ADD_NEW_DISK 全走同一套。候选用这个转换把 0.90 接进 --assemble 的通用
    /// 判定链，字段取值逐条对得上 super0.c:412-478：
    /// - name 是 md_minor 的十进制串（super0.c:466），没有 1.x 的 host: 前缀；
    /// - data_offset 固定 0（super0.c:444），size 是 KiB、chunk_size 是字节，而 1.x 的
    ///   size/chunksize 是扇区（super1.c:2962-2963 的换算与 super1_make_v0 同一条）；
    /// - role 取 this_disk.raid_disk，盘表里没被用过的空项置 ROLE_SPARE，否则
    ///   working_disks() 会把它们当成在役盘（super0.c:468-472 同时要求
    ///   SYNC+ACTIVE 且不是 FAULTY）；
    /// - 0.90 没有 per-device UUID，只有 this_disk 的 major:minor 能当扫描期的
    ///   “同一块盘” 去重键（device_uuid），不能让多台共用一个值。
    /// 只读侧适配：raw/checksum 仍是 0.90 的字节，Superblock::checksum_valid、
    /// store_super1、format_examine 都不适用于转换结果，校验必须由调用方用
    /// Super0::checksum_valid 先做过。
    pub fn to_assembly_superblock(&self) -> Superblock {
        let mut roles = vec![ROLE_SPARE; SUPER0_DISKS];
        for disk in &self.disks {
            let index = disk.number as usize;
            if index >= roles.len() {
                continue;
            }
            if disk.state & DISK0_FAULTY != 0 {
                roles[index] = ROLE_FAULTY;
            } else if disk.major != 0 || disk.minor != 0 || disk.state != 0 {
                roles[index] = disk.raid_disk as u16;
            }
        }
        let mut device_uuid = [0u8; 16];
        device_uuid[0..4].copy_from_slice(&self.this_disk.major.to_le_bytes());
        device_uuid[4..8].copy_from_slice(&self.this_disk.minor.to_le_bytes());
        let size = u64::from(self.size) * 2;
        Superblock {
            magic: self.magic,
            major_version: 0,
            minor: self.minor_version,
            feature_map: if self.state & SB_BITMAP_PRESENT as u32 != 0 {
                FEATURE_BITMAP_OFFSET
            } else {
                0
            },
            array_uuid: self.uuid_bytes(),
            name: self.md_minor.to_string(),
            ctime: u64::from(self.ctime),
            level: self.level,
            layout: self.layout,
            size,
            chunksize: self.chunk_size / 512,
            raid_disks: self.raid_disks,
            bitmap_offset: if self.state & SB_BITMAP_PRESENT as u32 != 0 {
                SUPER0_BITMAP_SECTORS
            } else {
                0
            },
            new_level: self.new_level,
            reshape_position: self.reshape_position,
            delta_disks: self.delta_disks,
            new_layout: self.new_layout,
            new_chunk: self.new_chunk,
            new_offset: 0,
            data_offset: 0,
            data_size: size,
            super_offset: 0,
            recovery_offset: 0,
            dev_number: self.this_disk.number,
            corrected_reads: 0,
            device_uuid,
            devflags: if self.this_disk.state & DISK0_WRITEMOSTLY != 0 {
                0x01
            } else if self.this_disk.state & DISK0_FAILFAST != 0 {
                0x02
            } else {
                0
            },
            bblog_shift: 0,
            bblog_size: 0,
            bblog_offset: 0,
            utime: u64::from(self.utime),
            events: self.events(),
            resync_offset: if self.state & SB_CLEAN as u32 != 0 {
                MAX_SECTOR
            } else {
                0
            },
            checksum: self.checksum,
            max_dev: SUPER0_DISKS as u32,
            roles,
            // 0.90 的位图头由 Super0 自己那套字段描述，转成分配用的 1.x 视图时不带过来：
            // 这条转换只服务 --assemble/--detail 的读侧，--add 的新盘超级块走不到 0.90。
            bitmap_header: None,
            raw: self.raw.clone(),
        }
    }

    /// 上游 detail_super0 的 Events 行用 “%d.%d” 分别打印高低 32 位。
    pub fn events_pair(&self) -> String {
        format!("{}.{}", self.events_hi as i32, self.events_lo as i32)
    }

    /// super0.c calc_sb0_csum()：把 sb_csum 清零后累加整个 4096 字节。
    pub fn calculate_checksum(&self) -> u32 {
        let mut sum = 0u64;
        for index in 0..SUPERBLOCK_BYTES / 4 {
            let word = if index * 4 == SUPER0_CSUM_FIELD {
                0
            } else {
                le32(&self.raw, index * 4)
            };
            sum += word as u64;
        }
        ((sum & 0xffff_ffff) + (sum >> 32)) as u32
    }

    pub fn checksum_valid(&self) -> bool {
        self.calculate_checksum() == self.checksum
    }

    /// 上游只对 set_uuid2 起始的 8 字节与 sha1(homehost) 前 8 字节比较，命中即说明
    /// 该阵列只属于本机；c.homehost 为 NULL 时（--homehost= / <none>）这两处判定
    /// 都被跳过（super0.c:93、super0.c:360）。
    fn homehost_note(&self) -> String {
        let host = match home_host().name {
            Some(host) => host,
            None => return String::new(),
        };
        if self.match_home0(&host) {
            format!(" (local to host {host})")
        } else {
            String::new()
        }
    }

    /// super0.c:382-395 match_home0()：只比 sha1(homehost) 的前 8 个原始字节，不要求
    /// homehost 非空以外的任何形式（上游 `if (!homehost) return 0`）。
    pub fn match_home0(&self, homehost: &str) -> bool {
        if homehost.is_empty() {
            return false;
        }
        let digest = sha1(homehost.as_bytes());
        let mut want = [0u8; 8];
        want[..4].copy_from_slice(&self.uuid[2].to_le_bytes());
        want[4..].copy_from_slice(&self.uuid[3].to_le_bytes());
        digest[..8] == want[..]
    }

    /// Detail.c 里 `st->ss->detail_super()` 对 0.90 输出的两行（自带结尾空行）。
    pub fn detail_text(&self) -> String {
        use std::fmt::Write;
        let mut output = String::new();
        writeln!(
            output,
            "              UUID : {}{}",
            self.uuid_string(),
            self.homehost_note()
        )
        .ok();
        writeln!(output, "            Events : {}\n", self.events_pair()).ok();
        output
    }

    pub fn examine_export_output(&self) -> String {
        use std::fmt::Write;
        let mut output = String::new();
        writeln!(output, "MD_LEVEL={}", level_name(self.level)).ok();
        writeln!(output, "MD_DEVICES={}", self.raid_disks).ok();
        writeln!(output, "MD_UUID={}", self.uuid_string()).ok();
        // 上游 export_examine_super0 这里用的是 ctime 而非 utime，照抄以保持兼容。
        writeln!(output, "MD_UPDATE_TIME={}", self.ctime).ok();
        writeln!(output, "MD_EVENTS={}", self.events()).ok();
        output
    }

    /// 上游 super0.c examine_super0() 的完整输出。
    pub fn format_examine(&self, path: &Path) -> String {
        let mut output = String::new();
        use std::fmt::Write;
        writeln!(output, "{}:", path.display()).ok();
        writeln!(output, "          Magic : {:08x}", self.magic).ok();
        writeln!(
            output,
            "        Version : {}.{}.{:02}",
            0, self.minor_version, self.patch_version
        )
        .ok();
        writeln!(
            output,
            "           UUID : {}{}",
            self.uuid_string(),
            self.homehost_note()
        )
        .ok();
        if self.not_persistent != 0 {
            writeln!(output, "           Eedk : not persistent").ok();
        }
        writeln!(
            output,
            "  Creation Time : {}",
            format_time(self.ctime as u64)
        )
        .ok();
        writeln!(output, "     Raid Level : {}", level_text(self.level)).ok();
        if self.level > 0 {
            writeln!(
                output,
                "  Used Dev Size : {}{}",
                self.size as i32,
                human_size((self.size as i64) << 10)
            )
            .ok();
            let (ddsks, denom) = match self.level {
                1 => (1, 1),
                4 | 5 => (self.raid_disks as i32 - 1, 1),
                6 => (self.raid_disks as i32 - 2, 1),
                10 => (
                    self.raid_disks as i32,
                    ((self.layout & 255) * ((self.layout >> 8) & 255)) as i32,
                ),
                _ => (0, 1),
            };
            if ddsks != 0 {
                let asize =
                    ((self.size as i64) << 10).saturating_mul(ddsks as i64) / denom.max(1) as i64;
                writeln!(
                    output,
                    "     Array Size : {}{}",
                    asize >> 10,
                    human_size(asize)
                )
                .ok();
            }
        }
        writeln!(output, "   Raid Devices : {}", self.raid_disks).ok();
        writeln!(output, "  Total Devices : {}", self.nr_disks).ok();
        writeln!(output, "Preferred Minor : {}", self.md_minor).ok();
        writeln!(output).ok();
        // 0.90 的 reshape 块只在 0.91（minor>90）且 reshape_position != -1 时出现，
        // New Chunksize 用字节且不带 K 后缀，与 1.x 不同。delta_extra 会放大后面
        // 盘表要遍历的槽位数，因此声明在块外。
        let mut delta_extra = 0usize;
        if self.minor_version > 90 && self.reshape_position + 1 != 0 {
            writeln!(
                output,
                "  Reshape pos'n : {}{}",
                self.reshape_position / 2,
                human_size(self.reshape_position as i64 * 512)
            )
            .ok();
            if self.delta_disks != 0 {
                writeln!(
                    output,
                    "  Delta Devices : {} ({}->{})",
                    self.delta_disks,
                    self.raid_disks as i32 - self.delta_disks,
                    self.raid_disks
                )
                .ok();
                if self.delta_disks < 0 {
                    delta_extra = (-self.delta_disks) as usize;
                }
            }
            if self.new_level != self.level {
                writeln!(output, "      New Level : {}", level_text(self.new_level)).ok();
            }
            if self.new_layout != self.layout {
                match self.level {
                    5 | 6 => {
                        writeln!(
                            output,
                            "     New Layout : {}",
                            layout_name(self.level, self.new_layout)
                        )
                        .ok();
                    }
                    10 => {
                        writeln!(
                            output,
                            "     New Layout : near={}, {}={}",
                            self.new_layout & 255,
                            if self.new_layout & 0x10000 != 0 {
                                "offset"
                            } else {
                                "far"
                            },
                            (self.new_layout >> 8) & 255
                        )
                        .ok();
                    }
                    _ => {}
                }
            }
            if self.new_chunk != self.chunk_size {
                writeln!(output, "  New Chunksize : {}", self.new_chunk).ok();
            }
            writeln!(output).ok();
        }
        writeln!(
            output,
            "    Update Time : {}",
            format_time(self.utime as u64)
        )
        .ok();
        writeln!(
            output,
            "          State : {}",
            if self.state & SB_CLEAN as u32 != 0 {
                "clean"
            } else {
                "active"
            }
        )
        .ok();
        if self.state & SB_BITMAP_PRESENT as u32 != 0 {
            writeln!(output, "Internal Bitmap : present").ok();
        }
        writeln!(output, " Active Devices : {}", self.active_disks).ok();
        writeln!(output, "Working Devices : {}", self.working_disks).ok();
        writeln!(output, " Failed Devices : {}", self.failed_disks).ok();
        writeln!(output, "  Spare Devices : {}", self.spare_disks).ok();
        if self.checksum_valid() {
            writeln!(output, "       Checksum : {:x} - correct", self.checksum).ok();
        } else {
            writeln!(
                output,
                "       Checksum : {:x} - expected {:x}",
                self.checksum,
                self.calculate_checksum()
            )
            .ok();
        }
        writeln!(output, "         Events : {}", self.events()).ok();
        writeln!(output).ok();
        if matches!(self.level, 5 | 6) {
            writeln!(
                output,
                "         Layout : {}",
                layout_name(self.level, self.layout)
            )
            .ok();
        }
        if self.level == 10 {
            write!(output, "         Layout :").ok();
            output.push_str(&r10_layout(self.layout));
            writeln!(output).ok();
        }
        match self.level {
            0 | 4 | 5 | 6 | 10 => {
                writeln!(output, "     Chunk Size : {}K", self.chunk_size / 1024).ok();
            }
            LEVEL_LINEAR => {
                writeln!(output, "       Rounding : {}K", self.chunk_size / 1024).ok();
            }
            _ => {}
        }
        writeln!(output).ok();
        writeln!(output, "      Number   Major   Minor   RaidDevice State").ok();
        // 上游从 -1 开始，先打印 this_disk 再补一个空行；槽位越界时上游会读越界内存，
        // 这里按 27 个盘描述符的上限收敛。
        let total = (self.raid_disks as usize)
            .saturating_add(delta_extra)
            .saturating_add(self.spare_disks as usize)
            .min(SUPER0_DISKS);
        for index in 0..=total {
            let disk = if index == 0 {
                self.this_disk
            } else {
                match self.disks.get(index - 1) {
                    Some(disk) => *disk,
                    None => break,
                }
            };
            let label = if index == 0 {
                "this".to_string()
            } else {
                format!("{:>4}", index as i32 - 1)
            };
            write!(
                output,
                "{} {:>5}   {:>5}    {:>5}    {:>5}     ",
                label,
                disk.number as i32,
                disk.major as i32,
                disk.minor as i32,
                disk.raid_disk as i32
            )
            .ok();
            let wonly = disk.state & DISK0_WRITEMOSTLY != 0;
            let failfast = disk.state & DISK0_FAILFAST != 0;
            let state = disk.state & !(DISK0_WRITEMOSTLY | DISK0_FAILFAST);
            if state & DISK0_FAULTY != 0 {
                write!(output, " faulty").ok();
            }
            if state & DISK0_ACTIVE != 0 {
                write!(output, " active").ok();
            }
            if state & DISK0_SYNC != 0 {
                write!(output, " sync").ok();
            }
            if state & DISK0_REMOVED != 0 {
                write!(output, " removed").ok();
            }
            if wonly {
                write!(output, " write-mostly").ok();
            }
            if failfast {
                write!(output, " failfast").ok();
            }
            if state == 0 {
                write!(output, " spare").ok();
            }
            if let Some(dev) = block_device_path(disk.major, disk.minor) {
                write!(output, "   {dev}").ok();
            }
            writeln!(output).ok();
            if index == 0 {
                writeln!(output).ok();
            }
        }
        output
    }

    /// init_super0（super0.c:748-830）：只填数组级字段，events_lo 固定为 1、utime 取
    /// ctime。0.90 的 size 是 KiB 且落在 u32，超出即建阵失败（调用方按上游 “Failed to
    /// create metadata” 一类文案处理）；盘表要等 for_device 逐台填。
    pub fn create(params: &Super0Create) -> Option<Self> {
        let size = u32::try_from(params.size_kib).ok()?;
        let ctime = chrono::Utc::now().timestamp().max(0) as u32;
        let mut superblock = Self {
            magic: MD_SB_MAGIC,
            minor_version: 90,
            patch_version: 0,
            uuid: params.uuid,
            ctime,
            level: params.level,
            size,
            nr_disks: params.nr_disks,
            raid_disks: params.raid_disks,
            md_minor: params.md_minor,
            not_persistent: 0,
            utime: ctime,
            state: if params.clean { SB_CLEAN as u32 } else { 0 },
            active_disks: params.active_disks,
            working_disks: params.working_disks,
            failed_disks: params.failed_disks,
            spare_disks: params.spare_disks,
            checksum: 0,
            events_lo: 1,
            events_hi: 0,
            reshape_position: 0,
            new_level: 0,
            delta_disks: 0,
            new_layout: 0,
            new_chunk: 0,
            layout: params.layout,
            chunk_size: params.chunk_bytes,
            disks: vec![Super0Disk::default(); SUPER0_DISKS],
            this_disk: Super0Disk::default(),
            raw: vec![0u8; SUPERBLOCK_BYTES],
        };
        superblock.refresh_checksum();
        Some(superblock)
    }

    /// add_to_super0（super0.c:839-866）：把 disks[number] 的五个字填成这台设备，再把
    /// 整 128 字节的 disks[number] 拷成 this_disk，最后重算 sb_csum。0.90 只保留
    /// ACTIVE|SYNC 两位（super0.c:847-848），writemostly/failfast 不进超级块（1.x 是靠
    /// devflags 存的）。上游既不 memset 那 128 字节也不动其它字段，所以候选同样就地改
    /// 缓冲区（VM g180 A：新盘的 recovery_cp=0xffffffff 是从样本盘原样带过来的）。
    pub fn for_device(&self, disk: &Super0Disk) -> Self {
        let mut raw = self.buffer();
        let number = (disk.number as usize).min(SUPER0_DISKS - 1);
        let base = SUPER0_DISKS_OFFSET + number * SUPER0_DISK_BYTES;
        Self::put_disk(&mut raw, base, disk);
        raw.copy_within(base..base + SUPER0_DISK_BYTES, SUPER0_DESCRIPTOR_OFFSET);
        Self::from_raw_recomputed(raw)
    }

    /// super0.c:586-597 的 UOPT_SPEC_FORCE_ONE：--force 把落伍盘的事件数抬到 most_recent，
    /// 其余字段一个不动，落盘时由 store_super0 重算的 sb_csum 跟着变。
    pub fn with_forced_events(&self, events: u64) -> Self {
        let mut next = self.clone();
        next.events_hi = ((events >> 32) & 0xffff_ffff) as u32;
        next.events_lo = (events & 0xffff_ffff) as u32;
        next.refresh_checksum();
        next
    }

    /// mdp_super_t 的 4096 字节序列化（md_p.h 的字段顺序）：盘表 27×128 字节从 512 起，
    /// 当前设备描述符在 3968，校验和在 152。
    fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = vec![0u8; SUPERBLOCK_BYTES];
        self.write_fields(&mut bytes);
        bytes
    }

    /// 只把建模到的那几个字写进缓冲区。0.90 还有 gvalid_words（字 4）、gtime_cchars
    /// （字 16）、cp_events（字 41/42）、recovery_cp（字 43）以及盘表里每个 128 字节条目
    /// 后半段的 name/错误计数这些候选不解释的字，而上游 store_super0 是把 load_super0 读
    /// 回来的整块 4096 字节原样写回去的，所以重写时必须留住它们。
    fn write_fields(&self, bytes: &mut [u8]) {
        put_u32(bytes, 0, self.magic);
        // major_version 在 0.90 恒为 0（Super0 结构体里没留字段，探测时靠它区分 1.x）。
        put_u32(bytes, 8, self.minor_version);
        put_u32(bytes, 12, self.patch_version);
        put_u32(bytes, 20, self.uuid[0]);
        put_u32(bytes, 24, self.ctime);
        put_u32(bytes, 28, self.level as u32);
        put_u32(bytes, 32, self.size);
        put_u32(bytes, 36, self.nr_disks);
        put_u32(bytes, 40, self.raid_disks);
        put_u32(bytes, 44, self.md_minor);
        put_u32(bytes, 48, self.not_persistent);
        put_u32(bytes, 52, self.uuid[1]);
        put_u32(bytes, 56, self.uuid[2]);
        put_u32(bytes, 60, self.uuid[3]);
        put_u32(bytes, 128, self.utime);
        put_u32(bytes, 132, self.state);
        put_u32(bytes, 136, self.active_disks);
        put_u32(bytes, 140, self.working_disks);
        put_u32(bytes, 144, self.failed_disks);
        put_u32(bytes, 148, self.spare_disks);
        put_u32(bytes, SUPER0_CSUM_FIELD, self.checksum);
        put_u32(bytes, 156, self.events_lo);
        put_u32(bytes, 160, self.events_hi);
        put_u64(bytes, 176, self.reshape_position);
        put_u32(bytes, 184, self.new_level as u32);
        put_u32(bytes, 188, self.delta_disks as u32);
        put_u32(bytes, 192, self.new_layout);
        put_u32(bytes, 196, self.new_chunk);
        put_u32(bytes, 256, self.layout);
        put_u32(bytes, 260, self.chunk_size);
        for (index, disk) in self.disks.iter().take(SUPER0_DISKS).enumerate() {
            Self::put_disk(bytes, SUPER0_DISKS_OFFSET + index * SUPER0_DISK_BYTES, disk);
        }
        Self::put_disk(bytes, SUPER0_DESCRIPTOR_OFFSET, &self.this_disk);
    }

    /// 重写用的工作缓冲区：盘上读回来的 4096 字节原样拿来，没有就退化成全零。
    fn buffer(&self) -> Vec<u8> {
        if self.raw.len() == SUPERBLOCK_BYTES {
            self.raw.clone()
        } else {
            self.to_bytes()
        }
    }

    fn put_disk(bytes: &mut [u8], offset: usize, disk: &Super0Disk) {
        put_u32(bytes, offset, disk.number);
        put_u32(bytes, offset + 4, disk.major);
        put_u32(bytes, offset + 8, disk.minor);
        put_u32(bytes, offset + 12, disk.raid_disk);
        put_u32(bytes, offset + 16, disk.state);
    }

    /// util.c:782 calc_csum 的落盘版：sb_csum 记 0 累加整 4096 字节，高低 32 位再折叠。
    /// 累加的是**缓冲区本身**而不是重新序列化出来的那份：上游 update_super0 /
    /// add_to_super0 都是在 load_super0 读回来的 4096 字节上就地改几个字，没建模的那些字
    /// 必须原样留着（VM g180 A：上游新盘 recovery_cp=0xffffffff，候选重序列化成了 0）。
    fn refresh_checksum(&mut self) {
        let mut bytes = self.buffer();
        self.checksum = 0;
        self.write_fields(&mut bytes);
        let mut sum = 0u64;
        for index in 0..SUPERBLOCK_BYTES / 4 {
            sum += u64::from(le32(&bytes, index * 4));
        }
        self.checksum = ((sum & 0xffff_ffff) + (sum >> 32)) as u32;
        put_u32(&mut bytes, SUPER0_CSUM_FIELD, self.checksum);
        self.raw = bytes;
    }

    /// add_internal_bitmap0（super0.c:1148-1197）+ write_bitmap0（super0.c:1219-1263）：
    /// 位图固定在 4KiB 超级块之后、最大 60KiB；chunk 缺省取 “装得下的最小值与 64MiB 的
    /// 较大者”，显式给的 chunk 小于该下限就是 -EINVAL（调用方报 “Given bitmap chunk size
    /// not supported.”）。成功后置 state 的 MD_SB_BITMAP_PRESENT 位，并返回要铺进位图区
    /// 的 60KiB：首页是 bitmap_super 加 0xFF 填充，其余页全 0xFF（新位图整片都是脏位）。
    pub fn add_internal_bitmap0(
        &mut self,
        chunk_bytes: Option<u32>,
        delay: u32,
        write_behind: u32,
        bitmap_size: u64,
        major: u32,
    ) -> Result<Vec<u8>> {
        // 60KiB = 120 扇区，与 bitmap_chunk_bytes 的 room 同一单位。
        let chunk = bitmap_chunk_bytes(chunk_bytes, 120, bitmap_size)
            .ok_or_else(|| RaidError::Validation(BITMAP_ADD_INTERNAL.into()))?;
        self.state |= SB_BITMAP_PRESENT as u32;
        self.refresh_checksum();
        let mut header = [0u8; BITMAP_SUPER_BYTES];
        put_u32(&mut header, 0, BITMAP_MAGIC);
        put_u32(&mut header, 4, major);
        for (index, word) in self.uuid.iter().enumerate() {
            put_u32(&mut header, 8 + index * 4, *word);
        }
        put_u64(&mut header, 40, bitmap_size);
        put_u32(&mut header, 52, chunk);
        put_u32(&mut header, 56, delay);
        put_u32(&mut header, 60, write_behind);
        let mut buffer = vec![0xffu8; 60 * 1024];
        buffer[..BITMAP_SUPER_BYTES].copy_from_slice(&header);
        Ok(buffer)
    }

    /// super0.c:493-741 的 `--assemble --update=X`：在原来那块 4096 字节上就地改字段，
    /// 末尾按 store_super0 的写法重算 sb_csum（util.c:782 calc_csum 的一次高低位折叠）。
    /// Ok 返的是改完的新对象，调用方拿它的 `raw` 写盘、拿 `to_assembly_superblock()` 接着装配。
    pub fn update_for_assemble(&self, update: Super0Update, context: &Super0UpdateContext) -> Self {
        let mut raw = self.raw.clone();
        // load_super0 的位图判定先落进缓冲区，switch 里的 UOPT_UUID 和 store_super0
        // 都以它为准（super0.c:1092-1101/884-887）。
        let state = le32(&raw, 132);
        put_u32(
            &mut raw,
            132,
            if context.bitmap_present {
                state | SB_BITMAP_PRESENT as u32
            } else {
                state & !(SB_BITMAP_PRESENT as u32)
            },
        );
        match update {
            // super0.c:518-533：四个 set_uuid 直接落盘。位图在位时还要把缓冲区里那份
            // bitmap_super 的 uuid 改掉，那是 store_super0 才写出去的第二个 4KiB，交给
            // 拿着 fd 的调用方（super0.c:526-531）。
            Super0Update::Uuid => {
                put_u32(&mut raw, 20, context.uuid_words[0]);
                put_u32(&mut raw, 52, context.uuid_words[1]);
                put_u32(&mut raw, 56, context.uuid_words[2]);
                put_u32(&mut raw, 60, context.uuid_words[3]);
            }
            // super0.c:660-665：清 MD_SB_CLEAN 并把 recovery_cp（字 43）归零，逼内核重算。
            // 注意它不动 utime，store_super0 写回的还是盘上原来那个时间。
            Super0Update::Resync => {
                let state = le32(&raw, 132);
                put_u32(&mut raw, 132, state & !(SB_CLEAN as u32));
                put_u32(&mut raw, 172, 0);
            }
            // super0.c:727-729：只清标志位，位图数据留在盘上（store_super0 不再写它）。
            Super0Update::NoBitmap => {
                let state = le32(&raw, 132);
                put_u32(&mut raw, 132, state & !(SB_BITMAP_PRESENT as u32));
            }
            // super0.c:537-541：sb->md_minor = info->array.md_minor，只有 -v 才报一句
            Super0Update::SuperMinor => put_u32(&mut raw, 44, context.md_minor as u32),
            // super0.c:543-571：按 disks[] 重算五个计数，顺带把 raid_disks 之后那些没
            // 用过也没填号位的空槽 state 清成 0（“extra slots aren't 'failed'”）。
            Super0Update::Summaries => {
                let mut counts = [0u32; 5];
                for index in 0..SUPER0_DISKS {
                    let base = SUPER0_DISKS_OFFSET + index * SUPER0_DISK_BYTES;
                    let number = le32(&raw, base);
                    let state = le32(&raw, base + 16);
                    if le32(&raw, base + 4) != 0 || le32(&raw, base + 8) != 0 {
                        if state & DISK0_REMOVED != 0 {
                            continue;
                        }
                        counts[0] += 1;
                        if state & DISK0_ACTIVE != 0 {
                            counts[1] += 1;
                        }
                        if state & DISK0_FAULTY != 0 {
                            counts[3] += 1;
                        } else {
                            counts[2] += 1;
                        }
                        if state == 0 {
                            counts[4] += 1;
                        }
                    } else if index >= le32(&raw, 40) as usize && number == 0 {
                        put_u32(&mut raw, base + 16, 0);
                    }
                }
                put_u32(&mut raw, 36, counts[0]);
                put_u32(&mut raw, 136, counts[1]);
                put_u32(&mut raw, 140, counts[2]);
                put_u32(&mut raw, 144, counts[3]);
                put_u32(&mut raw, 148, counts[4]);
            }
            // super0.c:535-551：2.2 的 sparc 把 events 写错了一格，把字 40 之后的整片
            // 往前挪一个字。memmove 的长度是 (MD_SB_WORDS-39)*4，多读了一个字，最后一
            // 格因此落在超级块之后那 4 个字节上（有内部位图时就是 bitmap magic）。
            Super0Update::Sparc22 => {
                raw.copy_within(160..SUPERBLOCK_BYTES, 156);
                put_u32(&mut raw, SUPERBLOCK_BYTES - 4, context.after_super_word);
            }
        }
        Self::from_raw_recomputed(raw)
    }

    /// update_for_assemble 的收尾：改过的字节先重算 sb_csum（super0.c:867-887 的
    /// store_super0 也是先 calc_sb0_csum 再写盘），再按原始字节 parse 回结构体。
    fn from_raw_recomputed(raw: Vec<u8>) -> Self {
        let mut sum = 0u64;
        for index in 0..SUPERBLOCK_BYTES / 4 {
            if index * 4 == SUPER0_CSUM_FIELD {
                continue;
            }
            sum += u64::from(le32(&raw, index * 4));
        }
        let mut raw = raw;
        put_u32(
            &mut raw,
            SUPER0_CSUM_FIELD,
            ((sum & 0xffff_ffff) + (sum >> 32)) as u32,
        );
        Self::parse(&raw)
    }

    /// super0.c:609-624 的比较面：chosen 超级块里第 index 项 disks[].state 的原值。
    pub fn disk_state_at(&self, index: usize) -> Option<u32> {
        if index >= SUPER0_DISKS || self.raw.len() < SUPERBLOCK_BYTES {
            return None;
        }
        Some(le32(
            &self.raw,
            SUPER0_DISKS_OFFSET + index * SUPER0_DISK_BYTES + 16,
        ))
    }

    /// super0.c:609-624 的写回面：`((sb->disks[d].state & ~mask) | add) != info->disk.state`
    /// 时把该项 state 换成 desired（保留它自己的 writemostly/failfast）并重算校验和；
    /// 一致就返回 None。add 只在 minor_version>=91（reshape 中途）时强制 MD_DISK_SYNC。
    pub fn spec_assemble_disk_state(&self, index: usize, desired: u32) -> Option<Self> {
        let current = self.disk_state_at(index)?;
        let mask = DISK0_WRITEMOSTLY | DISK0_FAILFAST;
        let add = if self.minor_version >= 91 {
            DISK0_SYNC
        } else {
            0
        };
        if ((current & !mask) | add) == desired {
            return None;
        }
        let mut raw = self.raw.clone();
        put_u32(
            &mut raw,
            SUPER0_DISKS_OFFSET + index * SUPER0_DISK_BYTES + 16,
            desired | (current & mask),
        );
        Some(Self::from_raw_recomputed(raw))
    }

    /// load_super0（super0.c:1075-1101）对紧跟尾部 4KiB 超级块那页位图的校验：magic 不是
    /// BITMAP_MAGIC、或者 uuid 对不上（minor_version<90 时只比 set_uuid0，同
    /// uuid_from_super0（super0.c:397-411）），就 `goto no_bitmap` 清掉 MD_SB_BITMAP_PRESENT
    /// 并重算 sb_csum。带回的 `Option<Vec<u8>>` 是盘上那原始 4096 字节 —— store_super0
    ///（super0.c:901-905）位图在位时会把超级块后面那一页原样再写一次，而 write_bitmap0
    /// 写的是重建过的 60KiB，两条链要的载荷不一样。
    pub fn with_validated_bitmap(&self, file: &File, sectors: u64) -> (Self, Option<Vec<u8>>) {
        let without_bitmap = || {
            let mut raw = self.raw.clone();
            if raw.len() >= 136 {
                let state = le32(&raw, 132);
                put_u32(&mut raw, 132, state & !(SB_BITMAP_PRESENT as u32));
            }
            (Self::from_raw_recomputed(raw), None)
        };
        if self.state & SB_BITMAP_PRESENT as u32 == 0 {
            return (self.clone(), None);
        }
        let Some(offset) = Self::bitmap_offset_at_sectors(sectors) else {
            return without_bitmap();
        };
        let Ok(page) = aligned_read(file, offset, SUPERBLOCK_BYTES) else {
            return without_bitmap();
        };
        if page.len() < SUPERBLOCK_BYTES {
            return without_bitmap();
        }
        if le32(&page, 0) != BITMAP_MAGIC {
            return without_bitmap();
        }
        let words = if self.minor_version >= 90 {
            self.uuid
        } else {
            [self.uuid[0], 0, 0, 0]
        };
        let mut expected = [0u8; 16];
        for (index, word) in words.iter().enumerate() {
            expected[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        if page[8..24] != expected {
            return without_bitmap();
        }
        (self.clone(), Some(page))
    }

    /// 采样盘的位图区→ write_init_super0（super0.c:938-940）的 `write_bitmap(st, fd,
    /// NoUpdate)` 要铺下去的 60KiB。add_internal_bitmap0（super0.c:1199-1218）先把首页填进
    /// 一个 memset(0xff) 的 4096 页，再把后续每页都填 0xFF，共 60KiB，所以副本的形状就是
    /// “样本盘那页的 bitmap_super（前 256 字节）+ 全 0xFF”（VM g180 G）。
    pub fn with_copied_bitmap(&self, file: &File, sectors: u64) -> (Self, Vec<u8>) {
        let (superblock, page) = self.with_validated_bitmap(file, sectors);
        let Some(page) = page else {
            return (superblock, Vec::new());
        };
        let mut buffer = vec![0xffu8; 60 * 1024];
        buffer[..BITMAP_SUPER_BYTES].copy_from_slice(&page[..BITMAP_SUPER_BYTES]);
        (superblock, buffer)
    }

    /// update_super0（super0.c:729-733）的 UOPT_SPEC_WRITEMOSTLY / UOPT_SPEC_READWRITE。
    /// 两句改的都是**阵列**的 `sb->state`（`1<<MD_DISK_WRITEMOSTLY` = 512），而不是
    /// `sb->disks[n].state` —— 上游笔误，`--re-add --writemostly` 落在 0.90 阵列上因此
    /// 既没把盘标成 writemostly（内核那份 disc.state 里是对的，只有盘下这份额外位丢了），
    /// 又把阵列 state 抬了一位。候选照搬，登记在 docs/feature-audit.md。
    pub fn with_readd_writemostly(&self, writemostly: bool) -> Self {
        let mut raw = self.buffer();
        let state = le32(&raw, 132);
        let bit = DISK_WRITEMOSTLY as u32;
        put_u32(
            &mut raw,
            132,
            if writemostly {
                state | bit
            } else {
                state & !bit
            },
        );
        Self::from_raw_recomputed(raw)
    }

    /// store_super0（super0.c:889-907）：写 4096 字节到 MD_NEW_SIZE_SECTORS 处，带内部
    /// 位图时紧接着再写位图区。落盘扇区返回给调用方做失败回滚（--zero-superblock 同处）。
    pub fn write_to_file(&self, file: &File, sectors: u64, bitmap: &[u8]) -> Result<u64> {
        let offset = Self::super_offset_sectors(sectors).ok_or_else(|| {
            RaidError::Validation(format!(
                "设备不足 {} KiB 预留区，写不下 0.90 超级块",
                MD_RESERVED_SECTORS / 2
            ))
        })?;
        let mut writer = file;
        writer
            .seek(SeekFrom::Start(offset * 512))
            .map_err(RaidError::Io)?;
        writer.write_all(&self.raw).map_err(RaidError::Io)?;
        if !bitmap.is_empty() {
            writer.write_all(bitmap).map_err(RaidError::Io)?;
        }
        writer.sync_all().map_err(RaidError::Io)?;
        Ok(offset)
    }
}

/// init_super0（super0.c:748-830）的入参。0.90 没有 data-offset、bad block log 和
/// feature_map，size 的单位是 KiB、chunk 是字节，盘表由 for_device 逐台补上。
pub struct Super0Create {
    pub uuid: [u32; 4],
    pub level: i32,
    pub layout: u32,
    /// sb->size：每个成员的分量容量，单位 KiB（init_super0 直接赋给 u32，溢出即建阵失败）。
    pub size_kib: u64,
    /// sb->chunk_size，单位字节；raid1 上游留 0。
    pub chunk_bytes: u32,
    pub raid_disks: u32,
    pub nr_disks: u32,
    pub md_minor: u32,
    pub clean: bool,
    pub active_disks: u32,
    pub working_disks: u32,
    pub failed_disks: u32,
    pub spare_disks: u32,
}

/// init_super0（super0.c:793-813）的 uuid 落盘规则。`--uuid` 走过 uuid.c:83 parse_uuid()
/// 得到 4 个按大端折叠的 u32，超级块里的 set_uuidN 就是这四个字（不经 copy_uuid 的
/// swapuuid，与 1.x 不同）；不给 --uuid 时上游用 random_uuid((__u8*)r) 铺 16 个随机
/// 字节再按主机序取字，所以是小端折叠。homehost 只在没给 --uuid 时覆盖 set_uuid2/3，
/// 覆盖的是 sha1(homehost) 的前 8 个原始字节（`memcpy(&sb->set_uuid2, hash, 8)`），与
/// homehost_note() 的 `uuid[2].to_le_bytes()` 判定对偶。
pub fn super0_uuid_words(array_uuid: &[u8; 16], explicit: bool) -> [u32; 4] {
    let fold: fn([u8; 4]) -> u32 = if explicit {
        u32::from_be_bytes
    } else {
        u32::from_le_bytes
    };
    let mut words = std::array::from_fn(|index| {
        fold(
            array_uuid[index * 4..index * 4 + 4]
                .try_into()
                .expect("16 字节正好分四组"),
        )
    });
    if explicit {
        return words;
    }
    if let Some(host) = home_host().name {
        let digest = sha1(host.as_bytes());
        if let (Some(head), Some(tail)) = (digest.get(0..4), digest.get(4..8)) {
            words[2] = u32::from_le_bytes(head.try_into().unwrap());
            words[3] = u32::from_le_bytes(tail.try_into().unwrap());
        }
    }
    words
}

/// update_super0 的 `--update=homehost` 换算（super0.c:506-533）：homehost 在 0.90 上是
/// 一次 uuid 改写，先把 info->uuid[0..1] 换成盘上自己的 set_uuid0/1，再把 uuid_set 强制
/// 清 0 让下面那支 `!uuid_set && homehost` 生效，用 sha1(homehost) 的前 8 个原始字节按
/// 主机序取字覆盖后两个 set_uuid。`--uuid` 在这一支完全不起作用。
pub fn super0_homehost_words(disk: [u32; 4], homehost: &str) -> [u32; 4] {
    let digest = sha1(homehost.as_bytes());
    [
        disk[0],
        disk[1],
        u32::from_le_bytes(digest[0..4].try_into().unwrap()),
        u32::from_le_bytes(digest[4..8].try_into().unwrap()),
    ]
}

/// map_num(pers, level) 的等价物：未知级别上游打印 “-unknown-”。
fn level_text(level: i32) -> String {
    let name = level_name(level);
    if name == "unknown" {
        "-unknown-".to_string()
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn super0_examine_matches_upstream_layout() {
        // 字段偏移取自 md_p.h 的 mdp_superblock_s，数据是 VM 上上游 mdadm 创建的
        // raid1/0.90 实测值，用于锁定 examine_super0() 的列位与空行结构。
        let mut bytes = vec![0u8; SUPERBLOCK_BYTES];
        fn word(bytes: &mut [u8], offset: usize, value: u32) {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        word(&mut bytes, 0, MD_SB_MAGIC);
        word(&mut bytes, 8, 90);
        word(&mut bytes, 20, 0xddc3_53b6);
        word(&mut bytes, 24, 1_764_033_778);
        word(&mut bytes, 28, 1);
        word(&mut bytes, 32, 262_080);
        word(&mut bytes, 36, 2);
        word(&mut bytes, 40, 2);
        word(&mut bytes, 44, 113);
        word(&mut bytes, 52, 0x284e_8b36);
        word(&mut bytes, 56, 0x38a3_6fb5);
        word(&mut bytes, 60, 0xd80f_f791);
        word(&mut bytes, 128, 1_764_033_778);
        word(&mut bytes, 132, SB_CLEAN as u32);
        word(&mut bytes, 136, 2);
        word(&mut bytes, 140, 2);
        word(&mut bytes, 156, 1);
        for (index, (number, minor, raid_disk)) in
            [(0u32, 13u32, 0u32), (1, 14, 1)].iter().enumerate()
        {
            let base = SUPER0_DISKS_OFFSET + index * SUPER0_DISK_BYTES;
            word(&mut bytes, base, *number);
            word(&mut bytes, base + 4, 7);
            word(&mut bytes, base + 8, *minor);
            word(&mut bytes, base + 12, *raid_disk);
            word(&mut bytes, base + 16, DISK0_ACTIVE | DISK0_SYNC);
        }
        word(&mut bytes, SUPER0_DESCRIPTOR_OFFSET, 0);
        word(&mut bytes, SUPER0_DESCRIPTOR_OFFSET + 4, 7);
        word(&mut bytes, SUPER0_DESCRIPTOR_OFFSET + 8, 13);
        word(&mut bytes, SUPER0_DESCRIPTOR_OFFSET + 12, 0);
        word(
            &mut bytes,
            SUPER0_DESCRIPTOR_OFFSET + 16,
            DISK0_ACTIVE | DISK0_SYNC,
        );
        let checksum = Super0::parse(&bytes).calculate_checksum();
        word(&mut bytes, SUPER0_CSUM_FIELD, checksum);

        let text = Super0::parse(&bytes).format_examine(Path::new("/dev/loop13"));
        for expected in [
            "          Magic : a92b4efc\n",
            "        Version : 0.90.00\n",
            "           UUID : ddc353b6:284e8b36:38a36fb5:d80ff791",
            "     Raid Level : raid1\n",
            "  Used Dev Size : 262080 (255.94 MiB 268.37 MB)\n",
            "     Array Size : 262080 (255.94 MiB 268.37 MB)\n",
            "   Raid Devices : 2\n",
            "  Total Devices : 2\n",
            "Preferred Minor : 113\n",
            "          State : clean\n",
            " Active Devices : 2\n",
            "Working Devices : 2\n",
            " Failed Devices : 0\n",
            "  Spare Devices : 0\n",
            " - correct\n",
            "         Events : 1\n",
            "      Number   Major   Minor   RaidDevice State\n",
            "this     0       7       13        0      active sync",
            "   0     0       7       13        0      active sync",
            "   1     1       7       14        1      active sync",
        ] {
            assert!(text.contains(expected), "缺少 {expected:?}：\n{text}");
        }
        // 0.90 的 examine 没有 Layout/Chunk Size（raid1），this_disk 后紧跟空行；
        // 末行是否带设备名取决于本机 /dev 节点，因此只比对列位部分。
        assert!(!text.contains("Layout :"), "{text}");
        assert!(
            text.contains("\n\n   0     0       7       13        0"),
            "{text}"
        );
        let export = Super0::parse(&bytes).examine_export_output();
        assert!(
            export.starts_with(
                "MD_LEVEL=raid1\nMD_DEVICES=2\nMD_UUID=ddc353b6:284e8b36:38a36fb5:d80ff791\n"
            ),
            "{export}"
        );
    }

    /// g45 在 VM 上用上游 mdadm 建 raid1/0.90 后读到的盘面真值：size 262080KiB、
    /// Preferred Minor 51、--assume-clean 落 state=1、Events 固定从 1 起、raid1 的
    /// layout/chunk 都留 0、盘表只有 ACTIVE|SYNC 两位。
    fn super0_raid1_params() -> Super0Create {
        Super0Create {
            uuid: [
                u32::from_be_bytes([0x7c, 0xdc, 0x50, 0x6d]),
                u32::from_be_bytes([0xd7, 0x61, 0x43, 0xfb]),
                u32::from_be_bytes([0x38, 0xa3, 0x6f, 0xb5]),
                u32::from_be_bytes([0xd8, 0x0f, 0xf7, 0x91]),
            ],
            level: 1,
            layout: 0,
            size_kib: 262_080,
            chunk_bytes: 0,
            raid_disks: 2,
            nr_disks: 2,
            md_minor: 51,
            clean: true,
            active_disks: 2,
            working_disks: 2,
            failed_disks: 0,
            spare_disks: 0,
        }
    }

    #[test]
    fn super0_create_matches_upstream_init_super0() {
        let base = Super0::create(&super0_raid1_params()).expect("262080KiB 落在 u32 内");
        assert_eq!(base.magic, MD_SB_MAGIC);
        assert_eq!(base.minor_version, 90);
        assert_eq!(base.patch_version, 0);
        assert_eq!(base.level, 1);
        assert_eq!(base.size, 262_080);
        assert_eq!(base.nr_disks, 2);
        assert_eq!(base.raid_disks, 2);
        assert_eq!(base.md_minor, 51);
        assert_eq!(base.not_persistent, 0);
        assert_eq!(base.utime, base.ctime);
        assert_eq!(base.state, SB_CLEAN as u32);
        // super0.c:822-823 —— 新阵列的事件号固定从 0.1 起（detail 打印 “%d.%d”）。
        assert_eq!((base.events_hi, base.events_lo), (0, 1));
        assert_eq!(base.events_pair(), "0.1");
        // raid1 不带 layout/chunk，Create.c:1101-1102 直接把 s->layout/s->chunk*1024 灌进去。
        assert_eq!((base.layout, base.chunk_size), (0, 0));
        assert_eq!(base.uuid_string(), "7cdc506d:d76143fb:38a36fb5:d80ff791");
        assert!(base.checksum_valid());

        // 盘表初始化成 27 个空槽，洞位全 0（上游 memset 整块 sb），g45 的 raid5/0.90
        // 刚建好时 disks[2] 就是这样，之后才被内核 md_update_sb 改写成 faulty removed。
        assert_eq!(base.disks.len(), SUPER0_DISKS);
        assert!(base.disks.iter().all(|disk| *disk == Super0Disk::default()));

        // 0.90 的 size 是 u32 KiB，4TiB 上溢即 init_super0 返回 0（建阵失败）。
        assert!(Super0::create(&Super0Create {
            size_kib: 1 << 32,
            ..super0_raid1_params()
        })
        .is_none());
    }

    #[test]
    fn super0_for_device_writes_this_disk_and_recomputes_csum() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let disks = [
            Super0Disk {
                number: 0,
                major: 7,
                minor: 51,
                raid_disk: 0,
                state: DISK0_ACTIVE | DISK0_SYNC,
            },
            Super0Disk {
                number: 1,
                major: 7,
                minor: 52,
                raid_disk: 1,
                // writemostly/failfast 不进 0.90 超级块，add_to_super0 只留两位。
                state: DISK0_ACTIVE | DISK0_SYNC | DISK0_WRITEMOSTLY,
            },
        ];
        let mut current = base;
        let mut checksums = Vec::new();
        for disk in disks {
            current = current.for_device(&disk);
            assert_eq!(current.disks[disk.number as usize], disk);
            // write_init_super0 逐台把 this_disk 换成当前设备，所以两台的校验和不同。
            assert_eq!(current.this_disk, disk);
            assert!(current.checksum_valid());
            checksums.push(current.checksum);
        }
        assert_ne!(checksums[0], checksums[1]);
        // 序列化往返：raw 重解析必须拿回同一份字段（to_bytes 的偏移与 parse 对齐）。
        let reparsed = Super0::parse(&current.raw);
        assert_eq!(reparsed.disks, current.disks);
        assert_eq!(reparsed.this_disk, current.this_disk);
        assert_eq!(reparsed.uuid, current.uuid);
        assert_eq!(reparsed.md_minor, current.md_minor);
        assert_eq!(reparsed.state, current.state);
        assert_eq!(reparsed.events_pair(), current.events_pair());
        assert_eq!(reparsed.calculate_checksum(), current.checksum);
    }

    /// 内核 super_90_load（md.c:1447-1450）是把 set_uuid0..3 逐字 memcpy 进 mddev->uuid，
    /// sysfs 的 md/uuid（`%pU`）拿到的就是这四个字的主机序内存字节。VM g47 实测：
    /// examine 的 “7e8b1cc5:de59007d:38a36fb5:d80ff791” 对应 sysfs 的
    /// “c51c8b7e-7d00-59de-b56f-a33891f70fd8”，与 uuid_string() 的拼写正好差一次组内
    /// 翻转。--assemble 的 uuid 分组与 --query 的成员归属都靠这一串与 1.x 对齐。
    #[test]
    fn super0_uuid_bytes_match_kernel_memcpy_order() {
        let base = Super0::create(&Super0Create {
            uuid: [0x7e8b1cc5, 0xde59007d, 0x38a36fb5, 0xd80ff791],
            ..super0_raid1_params()
        })
        .expect("valid params");
        assert_eq!(base.uuid_string(), "7e8b1cc5:de59007d:38a36fb5:d80ff791");
        assert_eq!(
            base.uuid_bytes(),
            [
                0xc5, 0x1c, 0x8b, 0x7e, 0x7d, 0x00, 0x59, 0xde, 0xb5, 0x6f, 0xa3, 0x38, 0x91, 0xf7,
                0x0f, 0xd8
            ]
        );
    }

    /// getinfo_super0（super0.c:412-478）折成 1.x 结构后的取值：size 由 KiB 变扇区、
    /// chunk 由字节变 KiB、data_offset 恒 0、name 是 md_minor 的十进制串、role 取
    /// this_disk.raid_disk（未用的空槽算备盘），有内部位图时 bitmap_offset 固定 8。
    /// 这几条决定了 0.90 能不能接进 --assemble 的通用判定链（VM g48 的 assemble 用例
    /// REF exit=0，候选此前直接报“没有有效的 md 超级块”）。
    #[test]
    fn super0_assembly_superblock_maps_getinfo_fields() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let current = base.for_device(&Super0Disk {
            number: 1,
            major: 7,
            minor: 52,
            raid_disk: 1,
            state: DISK0_ACTIVE | DISK0_SYNC,
        });
        let info = current.to_assembly_superblock();
        assert_eq!((info.major_version, info.minor), (0, 90));
        assert_eq!(info.name, "51");
        assert_eq!(info.array_uuid, current.uuid_bytes());
        assert_eq!(
            (info.data_offset, info.super_offset, info.new_offset),
            (0, 0, 0)
        );
        assert_eq!(info.size, 262_080 * 2);
        assert_eq!(info.data_size, info.size);
        // raid1 的 chunk_size 上游留 0（init_super0），折算成扇区也还是 0。
        assert_eq!(info.chunksize, 0);
        assert_eq!(info.dev_number, 1);
        // 0.90 没有 per-device UUID，去重键只能用这台设备的 major:minor。
        assert_eq!(&info.device_uuid[0..4], &7u32.to_le_bytes());
        assert_eq!(&info.device_uuid[4..8], &52u32.to_le_bytes());
        // disks[1] 是在役 1 号，disks[0] 还是空项 → 备盘，27 个槽不会被 working_disks()
        // 全算成在役盘（super0.c:468-472 同时要求 SYNC+ACTIVE）。
        assert_eq!(info.roles[1], 1);
        assert_eq!(info.roles[0], ROLE_SPARE);
        assert_eq!(info.roles.len(), SUPER0_DISKS);
        assert_eq!(info.max_dev, SUPER0_DISKS as u32);
        // SB_CLEAN → resync_offset = MaxSector，候选靠它判“新阵列是 clean”（a17）。
        assert_eq!(info.resync_offset, MAX_SECTOR);
        assert_eq!(
            (info.bitmap_offset, info.feature_map & FEATURE_BITMAP_OFFSET),
            (0, 0)
        );

        let faulty = current.for_device(&Super0Disk {
            number: 0,
            major: 7,
            minor: 51,
            raid_disk: 0,
            state: DISK0_FAULTY,
        });
        assert_eq!(faulty.to_assembly_superblock().roles[0], ROLE_FAULTY);

        // add_internal_bitmap0 置上 MD_SB_BITMAP_PRESENT 后，转换结果要能告诉调用方
        // 位图就在尾部超级块后 8 扇区（grow --bitmap=internal 写 sysfs 用的正是它）。
        let mut with_bitmap = current.clone();
        with_bitmap
            .add_internal_bitmap0(None, 5, 0, u64::from(current.size) * 2, BITMAP_MAJOR_HI)
            .expect("60KiB 装得下 262080KiB 阵列的位图");
        assert!(with_bitmap.checksum_valid());
        let info = with_bitmap.to_assembly_superblock();
        assert_eq!(info.bitmap_offset, SUPER0_BITMAP_SECTORS);
        assert_ne!(info.feature_map & FEATURE_BITMAP_OFFSET, 0);
    }

    #[test]
    fn super0_add_internal_bitmap_defaults_to_64mib_and_dirty_pages() {
        let mut superblock = Super0::create(&super0_raid1_params()).expect("valid params");
        // Create.c:1068 非 raid10 时 bitmapsize = s->size * 2（扇区）。
        let bitmap_size = u64::from(superblock.size) * 2;
        let buffer = superblock
            .add_internal_bitmap0(None, 5, 0, bitmap_size, 4)
            .expect("262080KiB 放得下 60KiB 位图");
        assert_eq!(
            superblock.state & SB_BITMAP_PRESENT as u32,
            SB_BITMAP_PRESENT as u32
        );
        assert!(superblock.checksum_valid());
        // add_internal_bitmap0 会把 chunk 回写给调用方（*chunkp），上游缺省夹到 64MiB。
        assert_eq!(buffer.len(), 60 * 1024);
        assert_eq!(le32(&buffer, 0), BITMAP_MAGIC);
        assert_eq!(le32(&buffer, 4), 4);
        assert_eq!(
            &buffer[8..24],
            superblock
                .uuid
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect::<Vec<u8>>()
        );
        assert_eq!(
            u64::from_le_bytes(buffer[40..48].try_into().unwrap()),
            bitmap_size
        );
        assert_eq!(le32(&buffer, 52), 64 * 1024 * 1024);
        assert_eq!(le32(&buffer, 56), 5);
        assert_eq!(le32(&buffer, 68), 0, "nodes 保持 0（不支持 cluster-md）");
        // write_bitmap0：首页是 bitmap_super 加 0xFF，其后各页全 0xFF（整片脏位）。
        assert!(buffer[256..].iter().all(|byte| *byte == 0xff));

        // 显式给的 chunk 小于装得下的最小值 → -EINVAL，由调用方报不支持。
        let mut rejected = Super0::create(&super0_raid1_params()).expect("valid params");
        assert!(rejected
            .add_internal_bitmap0(Some(2048), 5, 0, bitmap_size, 4)
            .is_err());
        assert_eq!(rejected.state & SB_BITMAP_PRESENT as u32, 0);
    }

    #[test]
    fn super0_write_offsets_follow_md_new_size_sectors() {
        // MD_NEW_SIZE_SECTORS(n) = (n & ~127) - 128；store_super0 只把“不足 64KiB 保留区”
        // （即 n < 128 扇区）当作写不下，对齐后剩下的空间够不够 4KiB 它并不检查。
        assert_eq!(
            Super0::super_offset_sectors(2 * 1024 * 1024),
            Some(2 * 1024 * 1024 - 128)
        );
        assert_eq!(Super0::super_offset_sectors(127), None);
        let superblock = Super0::create(&super0_raid1_params()).expect("valid params");
        let mut file = tempfile::tempfile().expect("tempfile");
        file.set_len(2 * 1024 * 1024 * 512).expect("set_len");
        let offset = superblock
            .write_to_file(&file, 2 * 1024 * 1024, &[])
            .expect("write");
        assert_eq!(offset, 2 * 1024 * 1024 - 128);
        let mut bytes = vec![0u8; SUPERBLOCK_BYTES];
        file.seek(SeekFrom::Start(offset * 512)).expect("seek");
        file.read_exact(&mut bytes).expect("read");
        assert_eq!(bytes, superblock.raw);
        // 位图紧跟超级块（write_bitmap0 的 offset + 4096）。
        assert_eq!(
            Super0::bitmap_offset_at_sectors(2 * 1024 * 1024),
            Some(offset * 512 + SUPERBLOCK_BYTES as u64)
        );
    }

    /// add_to_super0（super0.c:843-852）在 load_super0 读回来的缓冲区上只改
    /// disks[number]/this_disk/sb_csum，recovery_cp 这种没建模的字得原样回到盘上
    ///（VM g180 A：上游新盘 recovery_cp=0xffffffff，跟着样本盘走）。
    #[test]
    fn super0_for_device_preserves_the_unmodelled_words() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let mut raw = base.raw.clone();
        put_u32(&mut raw, 172, 0xffff_ffff); // recovery_cp（字 43）
        put_u32(&mut raw, 64, 0x0001_0002); // gtime_cchars（字 16）
        let slot = SUPER0_DISKS_OFFSET + 2 * SUPER0_DISK_BYTES;
        put_u32(&mut raw, slot + 32, 0x1234); // disks[2] 条目里 name/错误计数那一段
        let loaded = Super0::from_raw_recomputed(raw);
        // 空槽上内核回填的 raid_disk 是 -1，落盘就是 0xffffffff（Manage.c:883-889 从不给它赋值）。
        let next = loaded.for_device(&Super0Disk {
            number: 2,
            major: 7,
            minor: 21,
            raid_disk: u32::MAX,
            state: 0,
        });
        assert_eq!(le32(&next.raw, 172), 0xffff_ffff);
        assert_eq!(le32(&next.raw, 64), 0x0001_0002);
        assert_eq!(next.disks[2].raid_disk, u32::MAX);
        assert_eq!(next.this_disk, next.disks[2]);
        // this_disk 是整 128 字节的 `sb->this_disk = sb->disks[n]`，后半段一并跟过去。
        assert_eq!(
            &next.raw[SUPER0_DESCRIPTOR_OFFSET..SUPER0_DESCRIPTOR_OFFSET + SUPER0_DISK_BYTES],
            &next.raw[slot..slot + SUPER0_DISK_BYTES]
        );
        assert!(next.checksum_valid());
    }

    /// load_super0（super0.c:1075-1101）的位图页校验决定两件事：要不要清
    /// MD_SB_BITMAP_PRESENT，以及 add 链能不能拿到那 60KiB 副本。
    #[test]
    fn super0_bitmap_page_gate_decides_the_copied_payload() {
        let sectors = 2 * 1024 * 1024;
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let mut raw = base.raw.clone();
        put_u32(&mut raw, 132, base.state | SB_BITMAP_PRESENT as u32);
        let loaded = Super0::from_raw_recomputed(raw);
        let mut page = vec![0u8; SUPERBLOCK_BYTES];
        put_u32(&mut page, 0, BITMAP_MAGIC);
        for (index, word) in loaded.uuid.iter().enumerate() {
            put_u32(&mut page, 8 + index * 4, *word);
        }
        page[BITMAP_SUPER_BYTES..]
            .iter_mut()
            .for_each(|byte| *byte = 0xff);
        let mut tail = page.clone();
        tail.extend_from_slice(&vec![0xffu8; 60 * 1024 - SUPERBLOCK_BYTES]);

        let file = tempfile::tempfile().expect("tempfile");
        file.set_len(sectors * 512).expect("set_len");
        let offset = loaded
            .write_to_file(&file, sectors, &tail)
            .expect("write_to_file");
        let bitmap_start = offset * 512 + SUPERBLOCK_BYTES as u64;

        let (kept, copied) = loaded.with_copied_bitmap(&file, sectors);
        assert!(kept.checksum_valid());
        assert_eq!(kept.raw, loaded.raw);
        assert_eq!(copied.len(), 60 * 1024);
        assert_eq!(&copied[..BITMAP_SUPER_BYTES], &page[..BITMAP_SUPER_BYTES]);
        assert!(copied[BITMAP_SUPER_BYTES..]
            .iter()
            .all(|byte| *byte == 0xff));

        // magic 不对 → 清位 + 重算 csum，位图一个字节也不带。
        file.write_at(&vec![0u8; SUPERBLOCK_BYTES], bitmap_start)
            .expect("wipe magic");
        let (cleared, copied) = loaded.with_copied_bitmap(&file, sectors);
        assert_eq!(cleared.state & SB_BITMAP_PRESENT as u32, 0);
        assert!(cleared.checksum_valid());
        assert_ne!(cleared.raw, loaded.raw);
        assert!(copied.is_empty());

        // magic 对但 uuid 不符 → 同样走 no_bitmap。
        let mut foreign = page.clone();
        put_u32(&mut foreign, 8, !loaded.uuid[0]);
        file.write_at(&foreign, bitmap_start).expect("rewrite page");
        let (mismatched, copied) = loaded.with_validated_bitmap(&file, sectors);
        assert_eq!(mismatched.state & SB_BITMAP_PRESENT as u32, 0);
        assert!(copied.is_none());
    }

    /// super0.c:729-733：`--re-add --writemostly/--readwrite` 改的是阵列 state，不是盘表。
    #[test]
    fn super0_readd_writemostly_moves_the_array_state_word() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let bit = DISK_WRITEMOSTLY as u32;
        let marked = base.with_readd_writemostly(true);
        assert_eq!(marked.state, base.state | bit);
        assert_eq!(marked.disks, base.disks);
        assert_eq!(marked.this_disk, base.this_disk);
        assert!(marked.checksum_valid());
        assert_eq!(marked.with_readd_writemostly(false).state, base.state);
    }

    /// 上游两条 load_super 都不比超级块校验和：load_super1（super1.c:2315-2337）只查
    /// magic/major_version/super_offset，load_super0（super0.c:1055-1069）只查前两项。
    /// 全树读侧唯一比 csum 的地方是 copy_metadata1/0（super1.c:756-760、super0.c:340），
    /// 所以 csum 与内容不符的盘照样能被 examine/query/assemble/grow 认出身份，只有
    /// --dump 会在转储文件已建好之后才失败（Dump.c:104，VM g90 D1/A1/G3 实测）。
    #[test]
    fn broken_checksum_survives_load_but_blocks_copy_metadata() {
        let sectors = 2 * 1024 * 1024;
        let healthy = Superblock::create(
            [7; 16],
            "raidman:1".into(),
            1,
            0,
            131_072,
            0,
            2,
            4,
            2048,
            2,
            &[],
        );
        assert!(healthy.checksum_valid());
        let mut damaged_raw = healthy.raw.clone();
        damaged_raw[216..220].copy_from_slice(&[0; 4]);
        let damaged = Superblock::parse(&damaged_raw).expect("parse 1.x");
        assert!(!damaged.checksum_valid());
        assert_eq!(damaged.super_offset, healthy.super_offset);
        assert_eq!(damaged.array_uuid, healthy.array_uuid);

        let mut file = tempfile::tempfile().expect("tempfile");
        file.set_len(sectors * 512).expect("set_len");
        file.seek(SeekFrom::Start(healthy.super_offset * 512))
            .expect("seek");
        file.write_all(&damaged_raw).expect("write");
        file.flush().expect("flush");
        // scan 等价于 guess_super + load_super1：位置照样命中，csum 不参与判定。
        let found = Superblock::scan(&file, sectors, false)
            .expect("scan")
            .expect("damaged superblock is still loaded");
        assert_eq!(found.super_offset, 8);
        assert!(!found.checksum_valid());
        // copy_metadata1 在 super1.c:756-760 比 csum 后 goto err，因此没有区段清单；
        // 调用方（metadata_regions）仍然拿到区段并标记为“抄不成”，对应 Dump.c:104。
        assert!(found.copy_regions(&file).is_none());
        let regions = healthy
            .copy_regions(&file)
            .expect("healthy metadata is copyable");
        assert_eq!(regions[0], (healthy.super_offset * 512, SUPERBLOCK_BYTES));

        // 0.90 同一对判定：load_super0 不查 csum，copy_metadata0 才查（super0.c:340）。
        let super0 = Super0::create(&super0_raid1_params()).expect("valid params");
        assert!(super0.checksum_valid());
        let mut raw0 = super0.raw.clone();
        raw0[SUPER0_CSUM_FIELD..SUPER0_CSUM_FIELD + 4].copy_from_slice(&[0; 4]);
        let damaged0 = Super0::parse(&raw0);
        assert!(!damaged0.checksum_valid());
        assert_eq!(damaged0.md_minor, super0.md_minor);
        assert!(damaged0.copy_regions(sectors).is_none());
        assert!(super0.copy_regions(sectors).is_some());
    }

    /// load_super1 的位图头检查（super1.c:2366-2382）与 write_bitmap1(NodeNumUpdate)
    ///（super1.c:2764-2818）连起来看：头有效时 scan 把它带进内存，--add 的新盘位区就是
    /// “整片 0xFF + 开头那份头”；头被抹掉（magic/UUID 对不上）时上游走 no_bitmap 分支就地
    /// 清掉 MD_FEATURE_BITMAP_OFFSET，新盘位区一个字节都不写。VM parity-v48
    /// csumrun12-manage-add 的两侧真值就差在这一段位区（ref 能解析出位图、候选全零）。
    #[test]
    fn sample_bitmap_header_feeds_added_member_payload() {
        let sectors = 2 * 1024 * 1024;
        let mut superblock = Superblock::create(
            [7; 16],
            "raidman:1".into(),
            1,
            0,
            131_072,
            0,
            2,
            4,
            2048,
            2,
            &[],
        );
        let area = superblock
            .add_internal_bitmap(None, 5, 0, 262_144, true, BITMAP_MAJOR_HI)
            .expect("位图区算得出来");
        let mut file = tempfile::tempfile().expect("tempfile");
        file.set_len(sectors * 512).expect("set_len");
        let position = superblock
            .internal_bitmap_position()
            .expect("写完位图就该有位区");
        file.seek(SeekFrom::Start(superblock.super_offset * 512))
            .expect("seek super");
        file.write_all(&superblock.raw).expect("write super");
        file.seek(SeekFrom::Start(position)).expect("seek bitmap");
        file.write_all(&area).expect("write bitmap");
        file.flush().expect("flush");

        let loaded = Superblock::scan(&file, sectors, false)
            .expect("scan")
            .expect("超级块读得到");
        assert_ne!(loaded.feature_map & FEATURE_BITMAP_OFFSET, 0);
        let payload = loaded
            .copied_bitmap_payload()
            .expect("位图头有效，新盘要写位区");
        assert_eq!(payload.len(), area.len());
        assert_eq!(&payload[..BITMAP_SUPER_BYTES], &area[..BITMAP_SUPER_BYTES]);
        assert!(payload[BITMAP_SUPER_BYTES..]
            .iter()
            .all(|byte| *byte == 0xff));

        // 头换成别人的：load_super1 走 no_bitmap，上游写出的超级块也就没有位图特征位。
        file.seek(SeekFrom::Start(position)).expect("seek wipe");
        file.write_all(&[0u8; BITMAP_SUPER_BYTES])
            .expect("wipe header");
        file.flush().expect("flush");
        let foreign = Superblock::scan(&file, sectors, false)
            .expect("scan")
            .expect("超级块本身仍然有效");
        assert_eq!(foreign.feature_map & FEATURE_BITMAP_OFFSET, 0);
        assert!(foreign.copied_bitmap_payload().is_none());
    }

    /// update_super0 只改 switch 里点到的那几个字，位图在不在盘上却由 load_super0 先
    /// 判定过（magic/uuid 对不上就地清位，super0.c:1092-1101），所以进缓冲区的那一位以
    /// context 为准。--update=uuid 落的是 set_uuid0/1/2/3 四个字（super0.c:518-533），
    /// 0.90 没有 name 字段，detail 里的数组名永远是 md_minor。
    #[test]
    fn super0_update_uuid_rewrites_the_four_set_uuid_words() {
        let mut superblock = Super0::create(&super0_raid1_params()).expect("valid params");
        superblock
            .add_internal_bitmap0(None, 5, 0, u64::from(superblock.size) * 2, 4)
            .expect("60KiB 位图放得下");
        let words = [0x1122_3344u32, 0x5566_7788, 0x99aa_bbcc, 0xddee_ff00];
        let context = |bitmap_present| Super0UpdateContext {
            uuid_words: words,
            md_minor: 7,
            after_super_word: 0,
            bitmap_present,
        };
        let updated = superblock.update_for_assemble(Super0Update::Uuid, &context(true));
        assert_eq!(updated.uuid, words);
        assert_eq!(updated.uuid_string(), "11223344:55667788:99aabbcc:ddeeff00");
        assert_eq!(
            updated.state & SB_BITMAP_PRESENT as u32,
            SB_BITMAP_PRESENT as u32
        );
        // 超级块之外的字段一概不动（md_minor 只有 --update=super-minor 才改）。
        assert_eq!(
            (updated.md_minor, updated.size, updated.level),
            (51, 262_080, 1)
        );
        assert!(updated.checksum_valid());

        // 盘上那 4KiB 位图头校验失败时（load_super0 已清位），改完 uuid 也不会再写位图区。
        let cleared = superblock.update_for_assemble(Super0Update::Uuid, &context(false));
        assert_eq!(cleared.state & SB_BITMAP_PRESENT as u32, 0);
        assert_eq!(cleared.uuid, words);
        assert!(cleared.checksum_valid());
    }

    /// --update=resync 与 --update=no-bitmap 都是“最小改动”：前者清 MD_SB_CLEAN 并把
    /// recovery_cp（generic state 字 11）归零但不碰 utime，后者只清那一个标志位、位图
    /// 数据留在盘上（super0.c:660-665/727-729）。
    #[test]
    fn super0_update_resync_and_no_bitmap_touch_only_their_own_bits() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let mut dirty = base.clone();
        // recovery_cp 没进结构体字段，只能直接在缓冲区里垫个非 0 值（refresh_checksum 会
        // 用 to_bytes() 覆盖 raw，所以这里自己改 checksum）。
        put_u32(&mut dirty.raw, 172, 4096);
        dirty.checksum = dirty.calculate_checksum();
        assert_eq!(dirty.state & SB_CLEAN as u32, SB_CLEAN as u32);
        assert_eq!(le32(&dirty.raw, 172), 4096);

        let context = Super0UpdateContext {
            uuid_words: dirty.uuid,
            md_minor: 7,
            after_super_word: 0,
            bitmap_present: false,
        };
        let resynced = dirty.update_for_assemble(Super0Update::Resync, &context);
        assert_eq!(resynced.state & SB_CLEAN as u32, 0);
        assert_eq!(le32(&resynced.raw, 172), 0);
        assert_eq!(resynced.utime, dirty.utime, "super0.c:660-665 不碰 utime");
        assert_eq!(resynced.events_pair(), dirty.events_pair());
        assert!(resynced.checksum_valid());

        let mut with_bitmap = base.clone();
        with_bitmap
            .add_internal_bitmap0(None, 5, 0, u64::from(base.size) * 2, 4)
            .expect("internal bitmap");
        let dropped = with_bitmap.update_for_assemble(
            Super0Update::NoBitmap,
            &Super0UpdateContext {
                bitmap_present: true,
                ..context
            },
        );
        assert_eq!(
            dropped.state & (SB_BITMAP_PRESENT | SB_CLEAN) as u32,
            SB_CLEAN as u32
        );
        assert_eq!(dropped.uuid, with_bitmap.uuid);
        assert!(dropped.checksum_valid());
    }

    /// --update=super-minor 写 sb->md_minor（字 11），--update=summaries 按 disks[]
    /// 重算五个计数并把 raid_disks 之后没用过的空槽 state 清成 0（super0.c:537-571）。
    #[test]
    fn super0_update_summaries_recounts_from_the_disk_table() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let current = base
            .for_device(&Super0Disk {
                number: 0,
                major: 7,
                minor: 51,
                raid_disk: 0,
                state: DISK0_ACTIVE | DISK0_SYNC,
            })
            .for_device(&Super0Disk {
                number: 1,
                major: 7,
                minor: 52,
                raid_disk: 1,
                state: DISK0_FAULTY,
            })
            .for_device(&Super0Disk {
                number: 2,
                major: 7,
                minor: 53,
                raid_disk: 0xffff,
                state: 0,
            })
            .for_device(&Super0Disk {
                number: 3,
                major: 7,
                minor: 54,
                raid_disk: 0,
                state: DISK0_REMOVED,
            });
        // 槽 4 是“编号没填、状态却是脏的”多余槽位，summaries 会把它抹平。
        let mut current = current.clone();
        current.disks[4].state = DISK0_FAULTY;
        current.refresh_checksum();
        let context = Super0UpdateContext {
            uuid_words: current.uuid,
            md_minor: 9,
            after_super_word: 0,
            bitmap_present: false,
        };

        let bumped = current.update_for_assemble(Super0Update::SuperMinor, &context);
        assert_eq!(bumped.md_minor, 9);
        assert_eq!(bumped.nr_disks, current.nr_disks);
        assert!(bumped.checksum_valid());

        let counted = current.update_for_assemble(Super0Update::Summaries, &context);
        // 0/1/2 三台算数（3 号 REMOVED 跳过）：active 1、failed 1、working 2、spare 1。
        assert_eq!(
            (
                counted.nr_disks,
                counted.active_disks,
                counted.working_disks,
                counted.failed_disks,
                counted.spare_disks
            ),
            (3, 1, 2, 1, 1)
        );
        assert_eq!(counted.disks[4].state, 0);
        assert_eq!(counted.disks[1].state, DISK0_FAULTY, "盘表本身不改");
        assert!(counted.checksum_valid());
    }

    /// super0.c:609-624 的比较式：左边是 chosen 盘表项掩掉 writemostly/failfast 再并上
    /// add（只有 minor_version>=91 才强制 SYNC），右边是内核准备用的 disk.state（含成员
    /// 自己的 writemostly/failfast）。真要改写时 chosen 那两位仍然保留。
    #[test]
    fn super0_spec_assemble_state_gate_keeps_chosen_flags() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let current = base.for_device(&Super0Disk {
            number: 0,
            major: 7,
            minor: 51,
            raid_disk: 0,
            state: DISK0_ACTIVE | DISK0_SYNC | DISK0_WRITEMOSTLY,
        });
        assert_eq!(
            current.disk_state_at(0),
            Some(DISK0_ACTIVE | DISK0_SYNC | DISK0_WRITEMOSTLY)
        );
        assert!(current
            .spec_assemble_disk_state(0, DISK0_ACTIVE | DISK0_SYNC)
            .is_none());
        let changed = current
            .spec_assemble_disk_state(0, DISK0_ACTIVE)
            .expect("ACTIVE|SYNC 与 ACTIVE 不等");
        assert_eq!(
            changed.disk_state_at(0),
            Some(DISK0_ACTIVE | DISK0_WRITEMOSTLY),
            "写回保留 chosen 自己的 writemostly"
        );
        assert!(changed.checksum_valid());
        // 0.90（minor_version 90）不强制 SYNC：只写着 ACTIVE 的盘表跟 desired=ACTIVE 一致
        let bare = current.for_device(&Super0Disk {
            number: 0,
            major: 7,
            minor: 51,
            raid_disk: 0,
            state: DISK0_ACTIVE,
        });
        assert!(bare.spec_assemble_disk_state(0, DISK0_ACTIVE).is_none());
        assert!(bare
            .spec_assemble_disk_state(0, DISK0_ACTIVE | DISK0_SYNC)
            .is_some());
        // 改成 91（reshape 中途）后左边多并一个 SYNC，同一组取值正好反过来
        let mut reshape = bare.clone();
        reshape.minor_version = 91;
        reshape.refresh_checksum();
        assert!(reshape
            .spec_assemble_disk_state(0, DISK0_ACTIVE | DISK0_SYNC)
            .is_none());
        assert!(
            reshape.disk_state_at(SUPER0_DISKS).is_none(),
            "盘表外不比对"
        );
    }

    /// super1.c:2942-2990 的字段映射：ctime 加一、name 取 0.90 的 md_minor 十进制拼写、
    /// size 是 component_size（KiB*2 扇区）、chunksize 是字节/512（1.x 的 chunksize 字段
    /// 本来就是 512 字节扇区）、array_uuid 按 swapuuid=1 每字大端落盘、level>0 时
    /// data_size 直接抄 size、super_offset 在盘尾 (sectors-16)&~7、盘表按“SYNC 且非
    /// FAULTY”折成 dev_roles、events 留 0、max_dev 固定 MD_SB_DISKS。
    #[test]
    fn super0_metadata_update_builds_v1_superblock() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let with_roles = base.for_device(&Super0Disk {
            number: 0,
            major: 7,
            minor: 51,
            raid_disk: 0,
            state: DISK0_ACTIVE | DISK0_SYNC,
        });
        let source = with_roles.for_device(&Super0Disk {
            number: 2,
            major: 7,
            minor: 52,
            raid_disk: 1,
            // 只有 ACTIVE（没 SYNC）→ 上游给的是 SPARE，不是 raid_disk
            state: DISK0_ACTIVE | DISK0_FAULTY,
        });
        let v1 = Superblock::from_super0_metadata(&source, 262_144, [0xab; 16]);
        assert_eq!(v1.major_version, 1);
        assert_eq!(v1.metadata_version(), "1.0");
        assert_eq!(v1.name, "51");
        assert_eq!(v1.ctime, u64::from(source.ctime) + 1);
        // 盘上那 16 个字节是每字大端（super1.c:2957 copy_uuid + super1.swapuuid=1），
        // 与 0.90 的 %08x 显示读起来一致，不能照抄主机序的 uuid_bytes()。
        let mut expect_uuid = [0u8; 16];
        for (index, word) in source.uuid.iter().enumerate() {
            expect_uuid[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        assert_eq!(v1.array_uuid, expect_uuid);
        assert_eq!(v1.array_uuid[0..4], source.uuid[0].to_be_bytes());
        assert_eq!(v1.size, 262_080 * 2);
        assert_eq!(v1.data_size, 262_080 * 2, "level>0 时 data_size 就是 size");
        assert_eq!(v1.super_offset, (262_144 - 16) & !7);
        assert_eq!(v1.chunksize, 0);
        assert_eq!(v1.level, 1);
        assert_eq!(v1.raid_disks, 2);
        assert_eq!(v1.dev_number, source.this_disk.number);
        assert_eq!(v1.utime, u64::from(source.utime));
        assert_eq!(v1.max_dev, SUPER0_DISKS as u32);
        assert_eq!(v1.roles.len(), SUPER0_DISKS);
        assert_eq!(v1.roles[0], 0);
        assert_eq!(v1.roles[1], ROLE_SPARE, "盘表没填的槽位算备盘");
        assert_eq!(v1.roles[2], ROLE_SPARE, "FAULTY 一律 SPARE");
        assert_eq!(v1.events, 0, "super1_make_v0 不写 events");
        assert_eq!(v1.resync_offset, MAX_SECTOR);
        assert_eq!(v1.feature_map, 0, "memset 后没并任何 feature 位");
        assert_eq!(v1.device_uuid, [0xab; 16]);
        // 落盘只写前 1024 字节（super0.c:890），盘表之后到 1024 必须还是 0
        let raw = v1.raw_bytes();
        assert_eq!(raw.len(), SUPERBLOCK_BYTES);
        assert!(raw[SUPERBLOCK_HEADER + SUPER0_DISKS * 2..1024]
            .iter()
            .all(|byte| *byte == 0));
        assert_eq!(v1.checksum, calculate_checksum(raw, v1.max_dev as usize));
    }

    /// raid0/linear 走 avail_size0（super0.c:1138-1146）：data_size 是
    /// MD_NEW_SIZE_SECTORS(devsize)，与 size（component_size）脱钩；chunksize 也在这里
    /// 验一次（0.90 的 chunk_size 是字节，/512 正好折成 1.x 的扇区单位）。
    #[test]
    fn super0_metadata_update_uses_avail_size0_for_raid0() {
        let mut params = super0_raid1_params();
        params.level = 0;
        params.chunk_bytes = 4096;
        let source = Super0::create(&params).expect("valid params");
        let v1 = Superblock::from_super0_metadata(&source, 262_144, [0; 16]);
        assert_eq!(v1.size, 262_080 * 2);
        assert_eq!(
            v1.data_size,
            Super0::super_offset_sectors(262_144).expect("够大"),
            "avail_size0 就是 MD_NEW_SIZE_SECTORS"
        );
        assert_eq!(v1.chunksize, 4096 / 512);
        assert_eq!(v1.layout, 0);
        assert_eq!(v1.name, "51");
    }

    /// --update=sparc2.2 的 memmove 长度是 (MD_SB_WORDS-40)*4，比超级块少一个字，
    /// 于是最后一格落到紧跟超级块的那 4 个字节上（有内部位图时就是 bitmap magic，
    /// super0.c:535-551）。
    #[test]
    fn super0_update_sparc22_shifts_the_tail_up_one_word() {
        let base = Super0::create(&super0_raid1_params()).expect("valid params");
        let context = Super0UpdateContext {
            uuid_words: base.uuid,
            md_minor: base.md_minor as i32,
            after_super_word: BITMAP_MAGIC,
            bitmap_present: false,
        };
        let shifted = base.update_for_assemble(Super0Update::Sparc22, &context);
        assert_eq!(shifted.events_lo, base.events_hi);
        assert_eq!(shifted.events_hi, le32(&base.raw, 164));
        assert_eq!(le32(&shifted.raw, SUPERBLOCK_BYTES - 4), BITMAP_MAGIC);
        assert_eq!(shifted.uuid, base.uuid, "挪的是字 39 之后");
        assert!(shifted.checksum_valid());
    }

    /// 0.90 的 homehost 是一次 uuid 改写：前两字仍取盘上的 set_uuid0/1，后两字换成
    /// sha1(homehost) 前 8 个原始字节按主机序取字，且 --uuid 在这一支完全不起作用
    /// （super0.c:506-533）。
    #[test]
    fn super0_homehost_words_only_replace_the_last_two() {
        let disk = [0x7e8b_1cc5u32, 0xde59_007d, 0x38a3_6fb5, 0xd80f_f791];
        let words = super0_homehost_words(disk, "host.example.com");
        assert_eq!(&words[..2], &disk[..2]);
        let digest = sha1(b"host.example.com");
        assert_eq!(
            words[2..],
            [
                u32::from_le_bytes(digest[0..4].try_into().unwrap()),
                u32::from_le_bytes(digest[4..8].try_into().unwrap())
            ]
        );
        // 与 home_host() 写盘后的 uuid_bytes() 判定对偶：后两字的主机序字节就是 sha1 前 8 字节。
        let superblock = Super0::create(&Super0Create {
            uuid: words,
            ..super0_raid1_params()
        })
        .expect("valid params");
        assert_eq!(&superblock.uuid_bytes()[8..], &digest[..8]);
    }

    #[test]
    fn working_disks_follows_the_superblock_role_map() {
        let mut superblock =
            Superblock::create([1; 16], "md101".into(), 1, 0, 131072, 0, 2, 4, 2048, 2, &[]);
        superblock.roles[0] = 0;
        superblock.roles[1] = 1;
        assert_eq!(superblock.working_disks(), 2);
        // --fail/--remove 后写回的超级块会把被移除的槽位置为 spare/faulty，
        // 上游 --no-degraded 就是按这个新期望值决定要不要启动。
        superblock.roles[1] = ROLE_SPARE;
        assert_eq!(superblock.working_disks(), 1);
        superblock.roles[0] = ROLE_FAULTY;
        assert_eq!(superblock.working_disks(), 0);
    }

    #[test]
    fn raid0_nonzero_layout_sets_kernel_feature() {
        let original = Superblock::create(
            [1; 16],
            "md127".into(),
            0,
            1,
            262144,
            128,
            2,
            2,
            2048,
            2,
            &[],
        );
        let alternate = Superblock::create(
            [1; 16],
            "md127".into(),
            0,
            2,
            262144,
            128,
            2,
            2,
            2048,
            2,
            &[],
        );
        let dangerous = Superblock::create(
            [1; 16],
            "md127".into(),
            0,
            0,
            262144,
            128,
            2,
            2,
            2048,
            2,
            &[],
        );

        assert_eq!(original.feature_map, FEATURE_RAID0_LAYOUT);
        assert_eq!(alternate.feature_map, FEATURE_RAID0_LAYOUT);
        assert_eq!(dangerous.feature_map, 0);
        assert!(Superblock::parse(&alternate.raw).unwrap().checksum_valid());
    }

    #[test]
    fn create_bblog_offset_follows_upstream_bitmap_space() {
        // 1.2：超级块在第 8 扇区，位图预留区紧随其后，bblog 落在预留区末尾（偏移 16）。
        let normal = Superblock::create([1; 16], "md0".into(), 1, 0, 129024, 0, 2, 2, 2048, 2, &[]);
        assert_eq!((normal.bblog_size, normal.bblog_offset), (8, 16));
        // 200 GiB 以上设备预留 128K，bblog 偏移随之推到 264。
        let big = Superblock::create(
            [1; 16],
            "md0".into(),
            1,
            0,
            420_000_000,
            0,
            2,
            2,
            2048,
            2,
            &[],
        );
        assert_eq!((big.bblog_size, big.bblog_offset), (8, 264));
        // 位图预留区放不下时退到 data_offset 前 8 扇区（上游第二个分支）。
        let tight = Superblock::create([1; 16], "md0".into(), 1, 0, 129024, 0, 2, 2, 24, 2, &[]);
        assert_eq!((tight.bblog_size, tight.bblog_offset), (8, 8));
        // 连超级块后 16 扇区都不够时整体禁用 bblog。
        let none = Superblock::create([1; 16], "md0".into(), 1, 0, 129024, 0, 2, 2, 20, 2, &[]);
        assert_eq!((none.bblog_size, none.bblog_offset), (0, 0));
        // 写入盘上的字节与解析结果一致，防止偏移/字段错位回归。
        let round = Superblock::parse(&normal.raw).unwrap();
        assert_eq!((round.bblog_size, round.bblog_offset), (8, 16));
        assert!(round.checksum_valid());
    }

    #[test]
    fn add_internal_bitmap_matches_upstream_arithmetic() {
        // 128MiB 分量的 choose_bm_space 只给 8 扇区，扣掉 8 扇区 bblog 后
        // max_bits=(8*512-256)*8=24576，4KiB 起始 chunk 需翻一倍才装得下，
        // 未指定 chunk 时取 max(min_chunk, 64MiB)（super1.c:2484）。
        let mut superblock =
            Superblock::create([1; 16], "md0".into(), 1, 0, 262144, 0, 2, 2, 2048, 2, &[]);
        let area = superblock
            .add_internal_bitmap(None, 5, 0, 262144, true, BITMAP_MAJOR_HI)
            .unwrap();
        assert_eq!(superblock.bitmap_offset, 4 * 2);
        assert_eq!(superblock.feature_map & FEATURE_BITMAP_OFFSET, 1);
        // write_init_super1 用实际位图大小重排 bblog：位图占 4KiB（8 扇区），bblog 紧跟。
        assert_eq!((superblock.bblog_size, superblock.bblog_offset), (8, 16));
        assert_eq!(area.len(), 4096);
        // bitmap_super_s 字段偏移（bitmap.h:147）：magic/version/uuid/sync_size/chunksize/...
        assert_eq!(
            u32::from_le_bytes(area[0..4].try_into().unwrap()),
            BITMAP_MAGIC
        );
        assert_eq!(
            u32::from_le_bytes(area[4..8].try_into().unwrap()),
            BITMAP_MAJOR_HI
        );
        assert_eq!(&area[8..24], [1u8; 16].as_slice());
        assert_eq!(u64::from_le_bytes(area[40..48].try_into().unwrap()), 262144);
        assert_eq!(
            u32::from_le_bytes(area[52..56].try_into().unwrap()),
            64 * 1024 * 1024
        );
        assert_eq!(u32::from_le_bytes(area[56..60].try_into().unwrap()), 5);
        assert_eq!(u32::from_le_bytes(area[60..64].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(area[68..72].try_into().unwrap()), 0);
        // 节点 0 的位图整片置脏，只有开头 256 字节的 bitmap_super 不是 0xff。
        assert!(area[..256].iter().any(|byte| *byte != 0xff));
        assert!(area[256..].iter().all(|byte| *byte == 0xff));
        // locate_bitmap1：位图区从 (super_offset + bitmap_offset) 扇区开始，即 1.2 的第 16 扇区。
        assert_eq!(superblock.internal_bitmap_position(), Some(8192));
        assert!(Superblock::parse(&superblock.raw).unwrap().checksum_valid());
    }

    #[test]
    fn metadata_minor_one_and_zero_move_the_superblock() {
        // g40 VM 实测（2×256MiB raid1，--metadata=1.0/1.1/1.2）：三个落盘位置分别是
        // 尾部 (sectors-16)&~7、0、4KiB；1.1 与 1.2 只差 super_offset，Data Offset
        // 和 bblog 完全相同。
        let member = NewMember {
            dev_number: 0,
            role: Some(0),
            device_uuid: [7; 16],
            devflags: 0,
        };
        let tail = Superblock::create(
            [1; 16],
            "md0".into(),
            1,
            0,
            524160,
            0,
            2,
            2,
            0,
            0,
            &[member.clone()],
        )
        .for_device(&member, 524288, 1, 0);
        assert_eq!(tail.super_offset, (524288 - 16) & !7);
        // write_init_super1 case 0：数据从 0 扇区起，data_size = 超级块位置 - 位图预留
        // （choose_bm_space(524160)=8 再加 8 扇区 bblog）。
        assert_eq!((tail.data_offset, tail.data_size), (0, 524272 - 16));
        assert_eq!((tail.bblog_size, tail.bblog_offset), (8, -8));
        // 盘里的 super_offset 字段就是尾部扇区号，parse() 靠它反推 minor（super1.c:336-341）。
        assert_eq!(Superblock::parse(&tail.serialize()).unwrap().minor, 0);

        let head = Superblock::create(
            [1; 16],
            "md0".into(),
            1,
            0,
            522240,
            0,
            2,
            2,
            2048,
            1,
            &[member.clone()],
        )
        .for_device(&member, 524288, 1, 0);
        assert_eq!(
            (head.super_offset, head.data_offset, head.data_size),
            (0, 2048, 524288 - 2048)
        );
        assert_eq!((head.bblog_size, head.bblog_offset), (8, 16));
        assert_eq!(Superblock::parse(&head.serialize()).unwrap().minor, 1);
    }

    #[test]
    fn metadata_minor_zero_puts_the_internal_bitmap_before_the_superblock() {
        // 1.0 的 add_internal_bitmap1 用 offset=0 当“可移动”哨兵，算完 chunk 再取负
        // （super1.c:2611-2618）；g40 实测 256MiB raid1 是 Internal Bitmap -16 sectors。
        let member = NewMember {
            dev_number: 0,
            role: Some(0),
            device_uuid: [7; 16],
            devflags: 0,
        };
        let mut base = Superblock::create(
            [1; 16],
            "md0".into(),
            1,
            0,
            524160,
            0,
            2,
            2,
            0,
            0,
            &[member.clone()],
        );
        let area = base
            .add_internal_bitmap(None, 5, 0, 524160, true, BITMAP_MAJOR_HI)
            .unwrap();
        assert_eq!(base.bitmap_offset, -(4 * 2 + 8));
        // 1.0 的位图不占超级块与数据之间，而是超级块前 8KiB；for_device 的
        // bm_space 直接取 -bitmap_offset（= calc_bitmap_size>>9 + 8）。
        let placed = base.for_device(&member, 524288, 1, 0);
        assert_eq!(placed.internal_bitmap_position(), Some((524272 - 16) * 512));
        assert_eq!(placed.data_size, 524272 - 16);
        assert_eq!((placed.bblog_size, placed.bblog_offset), (8, -8));
        assert_eq!(area.len(), 4096);
    }

    #[test]
    fn disable_bblog_zeroes_geometry_and_checksum() {
        // super1.c:2126 的 `conf_get_create_info()->bblist == 0` 在 switch 之后、
        // store_super1 之前：1.2 的 bblog 在 (8, 16)，1.0 的 in for_device 是 (8, -8)，
        // 两者都要被归零；data_size / bitmap_offset 不变。
        let member = NewMember {
            dev_number: 0,
            role: Some(0),
            device_uuid: [9; 16],
            devflags: 0,
        };
        let mut template = Superblock::create(
            [1; 16],
            "md0".into(),
            1,
            0,
            524160,
            0,
            2,
            2,
            2048,
            2,
            &[member.clone()],
        );
        assert_eq!((template.bblog_size, template.bblog_offset), (8, 16));
        let checksum = template.checksum;
        template.disable_bblog();
        assert_eq!((template.bblog_size, template.bblog_offset), (0, 0));
        assert_ne!(template.checksum, checksum);
        assert!(template.checksum_valid());

        let mut legacy = Superblock::create(
            [1; 16],
            "md0".into(),
            1,
            0,
            524160,
            0,
            2,
            2,
            0,
            0,
            &[member.clone()],
        );
        let mut placed = legacy.for_device(&member, 524288, 1, 0);
        assert_eq!((placed.bblog_size, placed.bblog_offset), (8, -8));
        placed.disable_bblog();
        assert_eq!((placed.bblog_size, placed.bblog_offset), (0, 0));
        // 已经关掉的重复调用不应改变校验和（write_init_super1 只会归零一次）。
        let checksum = placed.checksum;
        legacy.disable_bblog();
        placed.disable_bblog();
        assert_eq!(placed.checksum, checksum);
    }

    /// Assemble.c:686-711 交给 update_super1 的那份 content；大部分取值只读其中的
    /// name/uuid/md_minor/homehost，所以其余字段统一用同一组常量。
    fn assemble_context<'a>(
        ident_name: &'a str,
        label: &'a str,
        homehost: Option<&'a str>,
    ) -> AssembleUpdateContext<'a> {
        AssembleUpdateContext {
            ident_name,
            md_minor: 7,
            uuid: [7; 16],
            homehost,
            devname: "/dev/md7",
            label,
            bitmap: None,
            bitmap_version: 0,
            bitmap_dirty: false,
            device_sectors: 2_097_152,
        }
    }

    #[test]
    fn assemble_update_name_falls_back_to_minor_and_homehost() {
        let mut superblock =
            Superblock::create([1; 16], "md0".into(), 1, 0, 524160, 0, 2, 2, 2048, 2, &[]);
        // super1.c:1215-1217：ident->name 是空串时用 md 节点的次设备号。
        superblock
            .update_for_assemble(AssembleUpdate::Name, &assemble_context("", "name", None))
            .expect("bare minor");
        assert_eq!(superblock.name, "7");

        // super1.c:1222-1227：homehost 已知、名字里没 ':' 且拼得下 MD_NAME_MAX 才加前缀。
        superblock
            .update_for_assemble(
                AssembleUpdate::Name,
                &assemble_context("data", "name", Some("host")),
            )
            .expect("prefixed");
        assert_eq!(superblock.name, "host:data");

        // 已经带 ':' 的名字不再叠加前缀（strchr(info->name, ':') 非空）。
        superblock
            .update_for_assemble(
                AssembleUpdate::Name,
                &assemble_context("a:b", "name", Some("host")),
            )
            .expect("keep colon");
        assert_eq!(superblock.name, "a:b");

        // strnlen(host,32)+1+strnlen(name,32) = 20+1+12 = 33 不再 < 32，走 else 截到 31 字节。
        let long = "n".repeat(12);
        let host = "h".repeat(20);
        superblock
            .update_for_assemble(
                AssembleUpdate::Name,
                &assemble_context(&long, "name", Some(&host)),
            )
            .expect("too long");
        assert_eq!(superblock.name, long);

        // 名字本身超长时按 MD_NAME_MAX-1 截断（memcpy 的 namelen = min(strnlen, 31)）。
        let huge = "x".repeat(40);
        superblock
            .update_for_assemble(AssembleUpdate::Name, &assemble_context(&huge, "name", None))
            .expect("truncated");
        assert_eq!(superblock.name.chars().count(), 31);
        assert!(superblock.checksum_valid());
    }

    #[test]
    fn assemble_update_homehost_reuses_the_name_branch() {
        let mut superblock = Superblock::create(
            [1; 16],
            "old:md0".into(),
            1,
            0,
            524160,
            0,
            2,
            2,
            2048,
            2,
            &[],
        );
        // super1.c:1196：c->homehost 为空时根本不换算成 UOPT_NAME，落 default 得 -1，
        // Assemble.c:712-718 再补一句 not understood。
        assert_eq!(
            superblock.update_for_assemble(
                AssembleUpdate::Homehost,
                &assemble_context("ignored", "homehost", None),
            ),
            Err(AssembleUpdateFailure::NotUnderstood(String::new()))
        );

        // 有 homehost 时是一次“改名”：新名字取盘上 set_name 去掉 host: 前缀的那一段，
        // 再由 UOPT_NAME 加回本机前缀（ident->name 完全不参与）。
        superblock
            .update_for_assemble(
                AssembleUpdate::Homehost,
                &assemble_context("ignored", "homehost", Some("newhost")),
            )
            .expect("renamed");
        assert_eq!(superblock.name, "newhost:md0");
    }

    #[test]
    fn assemble_update_uuid_resync_and_bitmap_flags() {
        let mut superblock =
            Superblock::create([1; 16], "md0".into(), 5, 0, 524160, 0, 2, 2, 2048, 2, &[]);
        superblock
            .add_internal_bitmap(None, 5, 0, 524160, true, BITMAP_MAJOR_HI)
            .expect("internal bitmap");
        assert_ne!(superblock.feature_map & FEATURE_BITMAP_OFFSET, 0);

        // super1.c:1355-1360：盘内位图超级块的 uuid 同步由拿着 fd 的调用方做。
        superblock
            .update_for_assemble(
                AssembleUpdate::Uuid,
                &assemble_context("md0", "uuid", Some("host")),
            )
            .expect("uuid");
        assert_eq!(superblock.array_uuid, [7; 16]);

        // super1.c:1351-1354：让内核重做 resync。
        superblock.resync_offset = superblock.size;
        superblock
            .update_for_assemble(
                AssembleUpdate::Resync,
                &assemble_context("md0", "resync", Some("host")),
            )
            .expect("resync");
        assert_eq!(superblock.resync_offset, 0);

        // super1.c:1361-1365：no-bitmap 只清 feature 位。
        superblock
            .update_for_assemble(
                AssembleUpdate::NoBitmap,
                &assemble_context("md0", "no-bitmap", Some("host")),
            )
            .expect("no-bitmap");
        assert_eq!(superblock.feature_map & FEATURE_BITMAP_OFFSET, 0);
        assert!(superblock.checksum_valid());
    }

    #[test]
    fn assemble_update_devicesize_only_applies_before_the_data_area() {
        let member = NewMember {
            dev_number: 0,
            role: Some(0),
            device_uuid: [9; 16],
            devflags: 0,
        };
        let head = Superblock::create([1; 16], "md0".into(), 5, 0, 524160, 0, 2, 2, 2048, 2, &[]);
        let mut leading = head.for_device(&member, 2_097_152, 1, 0);
        leading
            .update_for_assemble(
                AssembleUpdate::DeviceSize,
                &assemble_context("md0", "devicesize", Some("host")),
            )
            .expect("1.2 devicesize");
        assert_eq!(leading.data_size, 2_097_152 - leading.data_offset as u64);

        // 1.0 的超级块在盘尾，super_offset >= data_offset，上游直接 break（只重算校验和）。
        let tail = Superblock::create([1; 16], "md0".into(), 5, 0, 524160, 0, 2, 2, 0, 0, &[]);
        let mut legacy = tail.for_device(&member, 2_097_152, 1, 0);
        let before = legacy.data_size;
        legacy
            .update_for_assemble(
                AssembleUpdate::DeviceSize,
                &assemble_context("md0", "devicesize", Some("host")),
            )
            .expect("1.0 devicesize");
        assert!(legacy.super_offset >= legacy.data_offset);
        assert_eq!(legacy.data_size, before);
    }

    #[test]
    fn assemble_update_bbl_replaces_the_removed_log() {
        let mut superblock =
            Superblock::create([1; 16], "md0".into(), 5, 0, 524160, 0, 2, 2, 2048, 2, &[]);
        superblock.disable_bblog();
        assert_eq!((superblock.bblog_size, superblock.bblog_offset), (0, 0));
        // super1.c:1384-1400：1.2 从 sb_offset+8 起步，每轮 +8 直到留出 32KiB，
        // 8+8+64 = 80 正好是循环停下来的位置。
        superblock
            .update_for_assemble(
                AssembleUpdate::Bbl,
                &assemble_context("md0", "bbl", Some("host")),
            )
            .expect("bbl");
        assert_eq!((superblock.bblog_size, superblock.bblog_offset), (8, 80));

        // super1.c:1413-1421：坏块日志还在用（FEATURE_BAD_BLOCKS）时只报错不清，
        // 调用方据此放弃装配；没在用时才归零。
        superblock.feature_map |= FEATURE_BAD_BLOCKS;
        assert_eq!(
            superblock.update_for_assemble(
                AssembleUpdate::NoBbl,
                &assemble_context("md0", "no-bbl", Some("host")),
            ),
            Err(AssembleUpdateFailure::Aborted(
                "mdadm: Cannot remove active bbl from /dev/md7\n".into()
            ))
        );
        assert_eq!(superblock.bblog_size, 8);
        superblock
            .update_for_assemble(
                AssembleUpdate::ForceNoBbl,
                &assemble_context("md0", "force-no-bbl", Some("host")),
            )
            .expect("force-no-bbl");
        assert_eq!(superblock.bblog_size, 0);
        assert_eq!(superblock.feature_map & FEATURE_BAD_BLOCKS, 0);
    }

    #[test]
    fn assemble_update_ppl_shares_the_bitmap_offset_word() {
        let mut superblock =
            Superblock::create([1; 16], "md0".into(), 5, 0, 524160, 512, 2, 2, 2048, 2, &[]);
        // super1.c:1434-1438：位图与 journal 都直接 -2，调用方不再补 not-understood。
        superblock
            .add_internal_bitmap(None, 5, 0, 524160, true, BITMAP_MAJOR_HI)
            .expect("internal bitmap");
        assert_eq!(
            superblock.update_for_assemble(
                AssembleUpdate::Ppl,
                &assemble_context("md0", "ppl", Some("host")),
            ),
            Err(AssembleUpdateFailure::Aborted(
                "mdadm: Cannot add PPL to array with bitmap\n".into()
            ))
        );
        superblock.feature_map &= !FEATURE_BITMAP_OFFSET;
        superblock.feature_map |= FEATURE_JOURNAL;
        assert_eq!(
            superblock.update_for_assemble(
                AssembleUpdate::Ppl,
                &assemble_context("md0", "ppl", Some("host")),
            ),
            Err(AssembleUpdateFailure::Aborted(
                "mdadm: Cannot add PPL to array with journal\n".into()
            ))
        );

        // super1.c:1442-1478：bbl 没开时 space = data_offset - sb_offset - 8，再截到
        // choose_ppl_space(chunk) = 8 + max(chunk, 256)；offset 固定是 8。
        superblock.feature_map &= !FEATURE_JOURNAL;
        superblock.disable_bblog();
        superblock
            .update_for_assemble(
                AssembleUpdate::Ppl,
                &assemble_context("md0", "ppl", Some("host")),
            )
            .expect("ppl");
        assert_eq!(superblock.ppl_pair(), (8, 8 + 512));
        assert_ne!(superblock.feature_map & FEATURE_PPL, 0);

        superblock
            .update_for_assemble(
                AssembleUpdate::NoPpl,
                &assemble_context("md0", "no-ppl", Some("host")),
            )
            .expect("no-ppl");
        assert_eq!(
            superblock.feature_map & (FEATURE_PPL | FEATURE_MULTIPLE_PPLS),
            0
        );
        assert!(superblock.checksum_valid());
    }

    #[test]
    fn assemble_update_layout_needs_raid0() {
        let mut mirrored =
            Superblock::create([1; 16], "md0".into(), 1, 0, 524160, 0, 2, 2, 2048, 2, &[]);
        // super1.c:1596-1602：非 raid0 先 pr_err 一句，rv=-1 后调用方还要补 not-understood，
        // 所以这里是两行而不是只返一个错。
        assert_eq!(
            mirrored.update_for_assemble(
                AssembleUpdate::LayoutAlternate,
                &assemble_context("md0", "layout-alternate", Some("host")),
            ),
            Err(AssembleUpdateFailure::NotUnderstood(
                "mdadm: /dev/md7: layout-alternate only supported for RAID0\n".into()
            ))
        );

        let mut striped =
            Superblock::create([1; 16], "md0".into(), 0, 1, 524160, 0, 2, 2, 2048, 2, &[]);
        striped
            .update_for_assemble(
                AssembleUpdate::LayoutAlternate,
                &assemble_context("md0", "layout-alternate", Some("host")),
            )
            .expect("alternate");
        assert_ne!(striped.feature_map & FEATURE_RAID0_LAYOUT, 0);
        assert_eq!(striped.layout, 2);
        striped
            .update_for_assemble(
                AssembleUpdate::LayoutUnspecified,
                &assemble_context("md0", "layout-unspecified", Some("host")),
            )
            .expect("unspecified");
        assert_eq!(striped.feature_map & FEATURE_RAID0_LAYOUT, 0);
        assert_eq!(striped.layout, 0);
        striped
            .update_for_assemble(
                AssembleUpdate::LayoutOriginal,
                &assemble_context("md0", "layout-original", Some("host")),
            )
            .expect("original");
        assert_eq!(striped.layout, 1);
        assert!(striped.checksum_valid());
    }

    #[test]
    fn add_internal_bitmap_rejects_impossible_chunks() {
        let mut superblock =
            Superblock::create([1; 16], "md0".into(), 1, 0, 262144, 0, 2, 2, 2048, 2, &[]);
        // 只有 24576 个 bit 可用，chunk 必须 >=8KiB；4KiB 在上游是 -EINVAL。
        assert!(superblock
            .add_internal_bitmap(Some(4096), 5, 0, 262144, true, BITMAP_MAJOR_HI)
            .is_err());
        // 小于 4KiB 的页内 chunk 同样装不下（min_chunk 从 4096 起跳）。
        assert!(superblock
            .add_internal_bitmap(Some(512), 5, 0, 262144, true, BITMAP_MAJOR_HI)
            .is_err());
        // 连一个位图页都放不下（room<=1）时不能留下半成品的 feature_map。
        let mut tiny = Superblock::create([1; 16], "md0".into(), 1, 0, 100, 0, 2, 2, 2048, 2, &[]);
        assert!(tiny
            .add_internal_bitmap(None, 5, 0, 100, true, BITMAP_MAJOR_HI)
            .is_err());
        assert_eq!(tiny.feature_map & FEATURE_BITMAP_OFFSET, 0);
        assert_eq!(tiny.bitmap_offset, 0);
        assert_eq!(tiny.internal_bitmap_position(), None);
    }

    #[test]
    fn add_internal_bitmap_grows_area_and_bblog() {
        // 200GiB 以上设备预留 128KiB；指定 256KiB chunk 时位图要 106496 字节（26 个 4KiB 页），
        // write_init_super1 随之把 bblog 推到 8+208=216 扇区。
        let mut superblock = Superblock::create(
            [1; 16],
            "md0".into(),
            1,
            0,
            420_000_000,
            0,
            2,
            2,
            2048,
            2,
            &[],
        );
        let area = superblock
            .add_internal_bitmap(Some(262_144), 5, 256, 420_000_000, true, BITMAP_MAJOR_HI)
            .unwrap();
        assert_eq!(area.len(), 106_496);
        assert_eq!((superblock.bblog_size, superblock.bblog_offset), (8, 216));
        assert_eq!(u32::from_le_bytes(area[60..64].try_into().unwrap()), 256);
        assert_eq!(
            u32::from_le_bytes(area[52..56].try_into().unwrap()),
            262_144
        );
        // 第二页起仍是整片脏位（只有 page0 开头是 bitmap_super）。
        assert!(area[4096..].iter().all(|byte| *byte == 0xff));
        assert_eq!(superblock.internal_bitmap_position(), Some(8192));
    }

    #[test]
    fn bitmap_file_contents_matches_create_bitmap() {
        // 1MiB 阵列：默认 4KiB chunk 已足够（256 个 chunk），位图只有 32 字节；上游
        // 是先整块写 512 字节的 0xff 再 ftruncate，所以文件长度不是 512 的整数倍。
        let (chunk, contents) =
            bitmap_file_contents(Some([7u8; 16]), None, 5, 256, 2048, BITMAP_MAJOR_HI);
        assert_eq!(chunk, 4096);
        assert_eq!(contents.len(), 256 + 32);
        assert_eq!(&contents[0..4], BITMAP_MAGIC.to_le_bytes().as_slice());
        assert_eq!(
            u32::from_le_bytes(contents[4..8].try_into().unwrap()),
            BITMAP_MAJOR_HI
        );
        assert_eq!(&contents[8..24], [7u8; 16].as_slice());
        assert_eq!(
            u64::from_le_bytes(contents[40..48].try_into().unwrap()),
            2048
        );
        assert_eq!(
            u32::from_le_bytes(contents[52..56].try_into().unwrap()),
            4096
        );
        assert_eq!(u32::from_le_bytes(contents[56..60].try_into().unwrap()), 5);
        assert_eq!(
            u32::from_le_bytes(contents[60..64].try_into().unwrap()),
            256
        );
        assert!(contents[BITMAP_SUPER_BYTES..]
            .iter()
            .all(|byte| *byte == 0xff));

        // 64GiB 阵列：chunk 要从 4KiB 翻倍到 64KiB 才把 chunk 数压到 2^20 以内。
        // uuid 传 None 时保持全 0，对应 Build.c:163 的 CreateBitmap(..., NULL, ...)。
        let (chunk, contents) =
            bitmap_file_contents(None, None, 5, 0, 134_217_728, BITMAP_MAJOR_HI);
        assert_eq!(chunk, 65_536);
        assert_eq!(contents.len(), 256 + 131_072);
        assert_eq!(&contents[8..24], [0u8; 16].as_slice());

        // 零容量：bitmap_bits() 算出 0 个 bit，上游 “if (!bytes) goto out” 只留 256 字节头。
        let (chunk, contents) = bitmap_file_contents(None, Some(4096), 5, 0, 0, BITMAP_MAJOR_HI);
        assert_eq!((chunk, contents.len()), (4096, BITMAP_SUPER_BYTES));
    }

    #[test]
    fn add_internal_bitmap_grow_offsets_follow_upstream() {
        // 在线加位图读的是盘上超级块（data_size 非 0），可用空间从超级块算到 bblog 末尾。
        let base = Superblock::create([1; 16], "md0".into(), 1, 0, 262144, 0, 2, 2, 2048, 2, &[]);
        let member = || {
            base.for_device(
                &NewMember {
                    dev_number: 0,
                    role: Some(0),
                    device_uuid: [7; 16],
                    devflags: 0,
                },
                262144 + 2048,
                3,
                MAX_SECTOR,
            )
        };
        let mut modern = member();
        let area = modern
            .add_internal_bitmap(None, 5, 0, 262144, true, BITMAP_MAJOR_HI)
            .unwrap();
        // 内核支持 bitmap/location：位图仍放在超级块后 4KiB，但要写满整个 4KiB 页。
        assert_eq!(modern.bitmap_offset, 8);
        assert_eq!(area.len(), 4096);
        assert_eq!(modern.internal_bitmap_position(), Some(8192));
        // 老内核没有 bitmap/location：只能贴在超级块后 1KiB，不再预留 bblog，
        // 并且只写 512 字节（写满 4K 会盖掉超级块尾部）。
        let mut legacy = member();
        let area = legacy
            .add_internal_bitmap(None, 5, 0, 262144, false, BITMAP_MAJOR_HI)
            .unwrap();
        assert_eq!(legacy.bitmap_offset, 2);
        assert_eq!(area.len(), 512);
        assert_eq!(legacy.internal_bitmap_position(), Some(5120));
        assert_eq!(
            u32::from_le_bytes(area[52..56].try_into().unwrap()),
            64 * 1024 * 1024
        );
        assert!(area[256..].iter().all(|byte| *byte == 0xff));
    }

    #[test]
    fn superblock_round_trip_preserves_roles_and_checksum() {
        let member = NewMember {
            dev_number: 0,
            role: Some(0),
            device_uuid: [7; 16],
            devflags: 0,
        };
        let mut superblock = Superblock::create(
            [1; 16],
            "md127".into(),
            5,
            2,
            262144,
            1024,
            3,
            3,
            2048,
            2,
            &[member],
        )
        .for_device(
            &NewMember {
                dev_number: 0,
                role: Some(0),
                device_uuid: [7; 16],
                devflags: 0,
            },
            524288,
            0,
            MAX_SECTOR,
        );
        superblock.refresh_checksum();
        let parsed = Superblock::parse(&superblock.raw).unwrap();
        assert_eq!(parsed.uuid_string(), "01010101:01010101:01010101:01010101");
        assert_eq!(parsed.roles[0], 0);
        assert_eq!(parsed.roles[1], ROLE_SPARE);
        assert!(parsed.checksum_valid());
    }

    #[test]
    fn create_superblock_leaves_reshape_fields_zero() {
        // super1.c:1627 的 init_super1 拿清零缓冲，write_init_super1（super1.c:1959-2110）
        // 从不写 new_level/new_layout/new_chunk/delta_disks/reshape_position：这几列
        // 只有内核在 reshape 途中才会填。候选以前把它们预置成阵列自己的
        // level/layout/chunk，parity-v52 的 save_super 一.dump 就暴露了。
        let superblock = Superblock::create(
            [3; 16],
            "md127".into(),
            5,
            2,
            262144,
            128,
            4,
            4,
            2048,
            2,
            &[],
        );
        let parsed = Superblock::parse(&superblock.raw).unwrap();
        assert_eq!(parsed.level, 5);
        assert_eq!(parsed.layout, 2);
        assert_eq!(parsed.chunksize, 128);
        assert_eq!(parsed.new_level, 0);
        assert_eq!(parsed.new_layout, 0);
        assert_eq!(parsed.new_chunk, 0);
        assert_eq!(parsed.delta_disks, 0);
        assert_eq!(parsed.reshape_position, 0);
        assert_eq!(parsed.new_offset, 0);
        assert!(!parsed.reshape_active());
    }

    #[test]
    fn reshape_superblock_serializes_new_level_union_field() {
        let mut superblock = Superblock::create(
            [2; 16],
            "md127".into(),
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
        superblock.raid_disks = 4;
        superblock.new_level = 6;
        superblock.new_layout = 16;
        superblock.delta_disks = 1;
        superblock.feature_map |= FEATURE_RESHAPE_ACTIVE;
        superblock.refresh_checksum();

        let parsed = Superblock::parse(&superblock.raw).unwrap();
        assert_eq!(parsed.level, 5);
        assert_eq!(parsed.new_level, 6);
        assert_eq!(parsed.raid_disks, 4);
        assert_eq!(parsed.delta_disks, 1);
        assert!(parsed.reshape_active());
        assert!(parsed.checksum_valid());
    }

    #[test]
    fn reshape_superblock_keeps_bitmap_word_and_kernel_feature_bits() {
        // 内核在 reshape/replacement 在途时会把 RESHAPE_ACTIVE、NEW_OFFSET、
        // REPLACEMENT 写进盘上超级块（md.c:2157-2180），而 store_super1 原样回写
        // 缓冲区（super1.c:1764）：候选重写时既不能掩这几位，也不能拿 new_level
        // 去占 bitmap_offset 那个字（两者在 super1.c:59/66 里是不同偏移）。
        let mut superblock = Superblock::create(
            [3; 16],
            "md127".into(),
            5,
            0,
            262144,
            1024,
            3,
            4,
            2048,
            2,
            &[NewMember {
                dev_number: 0,
                role: Some(0),
                device_uuid: [7; 16],
                devflags: 0,
            }],
        );
        superblock.bitmap_offset = 8;
        superblock.new_level = 6;
        superblock.delta_disks = 1;
        superblock.new_offset = 2048;
        superblock.feature_map |= FEATURE_BITMAP_OFFSET
            | FEATURE_RESHAPE_ACTIVE
            | FEATURE_NEW_OFFSET
            | FEATURE_REPLACEMENT;
        superblock.refresh_checksum();

        assert_eq!(
            u32::from_le_bytes(superblock.raw[96..100].try_into().unwrap()),
            8,
            "bitmap_offset 必须留在 96（super1.c:59）"
        );
        assert_eq!(
            u32::from_le_bytes(superblock.raw[100..104].try_into().unwrap()),
            6,
            "new_level 必须写在 100（super1.c:66）"
        );
        let parsed = Superblock::parse(&superblock.raw).unwrap();
        assert_eq!(parsed.bitmap_offset, 8);
        assert_eq!(parsed.new_level, 6);
        assert_eq!(parsed.new_offset, 2048);
        assert_eq!(
            parsed.feature_map,
            FEATURE_BITMAP_OFFSET
                | FEATURE_RESHAPE_ACTIVE
                | FEATURE_NEW_OFFSET
                | FEATURE_REPLACEMENT
        );
        assert!(parsed.checksum_valid());
    }

    /// 一份“reshape 在途”的 1.x 超级块：raid5、目标 3 盘、delta=-1（从 4 缩到 3），
    /// layout/chunk 也在换（super1.c:64-70 的 new_layout/new_chunk）。
    fn reshaping_superblock() -> Superblock {
        let mut superblock = Superblock::create(
            [4; 16],
            "md127".into(),
            5,
            2,
            131072,
            1024,
            3,
            4,
            2048,
            2,
            &[],
        );
        superblock.delta_disks = -1;
        superblock.new_layout = 0;
        superblock.new_chunk = 512;
        superblock.feature_map |= FEATURE_RESHAPE_ACTIVE;
        superblock.refresh_checksum();
        superblock
    }

    #[test]
    fn assemble_update_revert_reshape_needs_an_active_reshape() {
        // super1.c:1499-1501：特征位没开着就是 rv=-2，调者不再补 not-understood。
        let mut superblock = Superblock::create(
            [4; 16],
            "md127".into(),
            5,
            0,
            131072,
            1024,
            3,
            4,
            2048,
            2,
            &[],
        );
        let error = superblock
            .update_for_assemble(
                AssembleUpdate::RevertReshape,
                &assemble_context("", "revert-reshape", None),
            )
            .expect_err("no reshape");
        assert!(
            matches!(&error, AssembleUpdateFailure::Aborted(text) if text
            == "mdadm: No active reshape to revert on /dev/md7\n")
        );
        // 同一条门在 NOBACKUP 变体上一样先跑（super1.c:1497 两个 case 共用）。
        assert!(matches!(
            superblock.update_for_assemble(
                AssembleUpdate::RevertReshapeNoBackup,
                &assemble_context("", "revert-reshape", None),
            ),
            Err(AssembleUpdateFailure::Aborted(_))
        ));
    }

    #[test]
    fn assemble_update_revert_reshape_flips_geometry_and_keeps_reshape_active() {
        let mut superblock = reshaping_superblock();
        superblock
            .update_for_assemble(
                AssembleUpdate::RevertReshape,
                &assemble_context("", "revert-reshape", None),
            )
            .expect("revert");
        // super1.c:1549-1556：raid_disks 减 delta、delta 取反（== 0 时才改成异或
        // BACKWARDS）；reshape 仍然是“在途”，只是方向翻了过来。
        assert_eq!(superblock.raid_disks, 4);
        assert_eq!(superblock.delta_disks, 1);
        assert_eq!(
            superblock.feature_map & FEATURE_RESHAPE_ACTIVE,
            FEATURE_RESHAPE_ACTIVE
        );
        assert_eq!(superblock.feature_map & FEATURE_RESHAPE_BACKWARDS, 0);
        // super1.c:1558-1564：layout 与 chunk 各自和新值互换。
        assert_eq!(superblock.layout, 0);
        assert_eq!(superblock.new_layout, 2);
        assert_eq!(superblock.chunksize, 512);
        assert_eq!(superblock.new_chunk, 1024);
        assert!(superblock.checksum_valid());
    }

    #[test]
    fn assemble_update_revert_reshape_nobackup_stops_an_unstarted_grow() {
        // super1.c:1515-1525：--invalid-backup 把 revert 换成 NOBACKUP 变体后，只要
        // reshape 还没起步（position==0 且 delta>0，或 delta==0 且没 BACKWARDS），
        // 就只清特征位、把盘数退回 delta，其余字段一个不碰。
        let mut superblock = reshaping_superblock();
        superblock.delta_disks = 1;
        superblock.raid_disks = 3;
        superblock.refresh_checksum();
        superblock
            .update_for_assemble(
                AssembleUpdate::RevertReshapeNoBackup,
                &assemble_context("", "revert-reshape", None),
            )
            .expect("nobackup shortcut");
        assert_eq!(superblock.feature_map & FEATURE_RESHAPE_ACTIVE, 0);
        assert_eq!(superblock.raid_disks, 2);
        assert_eq!(superblock.delta_disks, 0);
        assert_eq!(superblock.layout, 2);
        assert_eq!(superblock.chunksize, 1024);
        assert_eq!(superblock.new_chunk, 512);
        assert!(superblock.checksum_valid());
    }

    #[test]
    fn assemble_update_revert_reshape_nobackup_treats_delta_as_unsigned() {
        // super1.c:45 的 delta_disks 是 __u32，super1.c:1517 又是 `__le32_to_cpu(..) > 0`，
        // 所以缩容途中的 -1（盘上 0xFFFFFFFF）在 upstream 眼里同样是 “> 0”，NOBACKUP
        // 照样走捷径（VM g143 s5：raid=3/delta=-1 revert+invalid-backup 后盘上是
        // fm=0 raid=4 delta=0，layout/chunk 完全没换）。
        let mut superblock = reshaping_superblock();
        superblock
            .update_for_assemble(
                AssembleUpdate::RevertReshapeNoBackup,
                &assemble_context("", "revert-reshape", None),
            )
            .expect("unsigned delta shortcut");
        assert_eq!(superblock.feature_map & FEATURE_RESHAPE_ACTIVE, 0);
        assert_eq!(superblock.raid_disks, 4);
        assert_eq!(superblock.delta_disks, 0);
        assert_eq!(superblock.layout, 2);
        assert_eq!(superblock.new_layout, 0);
        assert_eq!(superblock.chunksize, 1024);
        assert_eq!(superblock.new_chunk, 512);
        assert!(superblock.checksum_valid());
    }

    #[test]
    fn assembly_raid_disks_folds_a_shrinking_reshape() {
        // super1.c:1135-1136：只有 RESHAPE_ACTIVE 开着且 delta<0 才把盘数抬回当前值，
        // working_disks（super1.c:1146）也按抬完的那份数数。
        let mut superblock = Superblock::create(
            [4; 16],
            "md127".into(),
            5,
            2,
            131072,
            1024,
            3,
            4,
            2048,
            2,
            &[],
        );
        assert_eq!(superblock.assembly_raid_disks(), 3);
        superblock.delta_disks = -1;
        superblock.feature_map |= FEATURE_RESHAPE_ACTIVE;
        assert_eq!(superblock.assembly_raid_disks(), 4);
        superblock.roles = vec![0, 1, 2, 3];
        superblock.max_dev = 4;
        superblock.dev_number = 3;
        // role 3 在折后的 4 盘里算在役；没折叠就被当成越界备盘（VM g143 S 族多出的
        // 那句 “has wrong state in superblock” 就是这么来的）。
        assert_eq!(superblock.working_disks(), 4);
        // 扩容途中（delta>0）盘上已经是新值，不再折。
        superblock.delta_disks = 1;
        assert_eq!(superblock.assembly_raid_disks(), 3);
    }

    #[test]
    fn assemble_update_revert_reshape_nobackup_still_flips_a_backwards_reshape() {
        // super1.c:1519-1521：delta==0 且 BACKWARDS 开着时 reshape 已经动过，
        // NOBACKUP 也不能走捷径，只能进普通反转分支（super1.c:1553-1555 把
        // BACKWARDS 异或掉）。
        let mut superblock = reshaping_superblock();
        superblock.delta_disks = 0;
        superblock.feature_map |= FEATURE_RESHAPE_BACKWARDS;
        superblock.refresh_checksum();
        superblock
            .update_for_assemble(
                AssembleUpdate::RevertReshapeNoBackup,
                &assemble_context("", "revert-reshape", None),
            )
            .expect("nobackup fallthrough");
        assert_eq!(
            superblock.feature_map & FEATURE_RESHAPE_ACTIVE,
            FEATURE_RESHAPE_ACTIVE
        );
        assert_eq!(superblock.feature_map & FEATURE_RESHAPE_BACKWARDS, 0);
        assert_eq!(superblock.raid_disks, 3);
        assert_eq!(superblock.chunksize, 512);
    }

    #[test]
    fn assemble_update_revert_reshape_checks_level456_alignment() {
        // super1.c:1539-1552：reshape_position 必须是 new_chunk*(raid_disks-delta-1)
        // 的整数倍（raid6 再减 1），否则只能搬块，上游直接 rv=-2 退出。
        let mut superblock = reshaping_superblock();
        // (3 - (-1) - 1) * 512 == 1536，512 不是它的整数倍。
        superblock.reshape_position = 512;
        superblock.refresh_checksum();
        let error = superblock
            .update_for_assemble(
                AssembleUpdate::RevertReshape,
                &assemble_context("", "revert-reshape", None),
            )
            .expect_err("misaligned");
        assert!(
            matches!(&error, AssembleUpdateFailure::Aborted(text) if text
            == "mdadm: Reshape position is not suitably aligned.\n\
                mdadm: Try normal assembly and stop again\n")
        );
        // raid6 多减一路校验盘：(3 - (-1) - 2) * 512 == 1024，1024 正好对齐。
        let mut raid6 = reshaping_superblock();
        raid6.level = 6;
        raid6.reshape_position = 1024;
        raid6.refresh_checksum();
        raid6
            .update_for_assemble(
                AssembleUpdate::RevertReshape,
                &assemble_context("", "revert-reshape", None),
            )
            .expect("raid6 aligned");
        assert_eq!(raid6.raid_disks, 4);
    }

    #[test]
    fn assemble_update_revert_reshape_moves_new_offset_into_data_area() {
        // super1.c:1565-1573：NEW_OFFSET 开着时 data_offset/data_size/new_offset
        // 三笔一起翻（offset 往里挤一块，可用区反过来少一块）。
        let mut superblock = reshaping_superblock();
        superblock.new_offset = 1024;
        superblock.data_size = 65536;
        superblock.feature_map |= FEATURE_NEW_OFFSET;
        superblock.refresh_checksum();
        superblock
            .update_for_assemble(
                AssembleUpdate::RevertReshape,
                &assemble_context("", "revert-reshape", None),
            )
            .expect("new offset revert");
        assert_eq!(superblock.data_offset, 3072);
        assert_eq!(superblock.new_offset, -1024);
        assert_eq!(superblock.data_size, 64512);
        assert!(superblock.checksum_valid());
    }

    #[test]
    fn examine_formatting_and_export_include_mdadm_fields() {
        let members = vec![
            NewMember {
                dev_number: 0,
                role: Some(0),
                device_uuid: [4; 16],
                devflags: 1,
            },
            NewMember {
                dev_number: 1,
                role: Some(1),
                device_uuid: [5; 16],
                devflags: 2,
            },
        ];
        let mut superblock = Superblock::create(
            [3; 16],
            "md127".into(),
            5,
            2,
            262144,
            1024,
            3,
            4,
            2048,
            2,
            &members,
        )
        .for_device(&members[0], 524288, 7, MAX_SECTOR);
        superblock.feature_map |= FEATURE_BITMAP_OFFSET;
        superblock.bitmap_offset = 8;
        superblock.utime = 11;
        superblock.refresh_checksum();

        let text = superblock.format_examine(Path::new("/dev/loop0"), 524288);
        for expected in [
            "Device UUID : 04040404:04040404:04040404:04040404",
            "Internal Bitmap : 8 sectors from superblock",
            "Unused Space : before=",
            "State : clean",
            "Flags : write-mostly",
            "Layout : left-symmetric",
            "Chunk Size : 512K",
            "Device Role : Active device 0",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        let export = superblock.examine_export_output();
        for expected in [
            "MD_LEVEL=raid5\n",
            "MD_DEVICES=3\n",
            "MD_NAME=md127\n",
            "MD_UUID=03030303:03030303:03030303:03030303\n",
            "MD_DEV_UUID=04040404:04040404:04040404:04040404\n",
            "MD_EVENTS=7\n",
        ] {
            assert!(export.contains(expected), "{export}");
        }
    }

    #[test]
    fn examine_array_size_follows_upstream_ddisks_switch() {
        // super1.c:372-381 的 switch 只认 1/4/5/6/10：raid1 按单盘算，raid0 与
        // LINEAR(-1) 都没有 Array Size / MD_ARRAY_SIZE 这一行。
        let raid1 = Superblock::create([1; 16], "md0".into(), 1, 0, 262144, 0, 2, 2, 2048, 2, &[]);
        assert_eq!(raid1.examine_array_size_bytes(), Some(262144 * 512));
        let raid0 = Superblock::create([1; 16], "md0".into(), 0, 0, 262144, 0, 2, 2, 2048, 2, &[]);
        assert_eq!(raid0.examine_array_size_bytes(), None);
        let linear =
            Superblock::create([1; 16], "md0".into(), -1, 0, 262144, 0, 2, 2, 2048, 2, &[]);
        assert_eq!(linear.examine_array_size_bytes(), None);
    }

    #[test]
    fn human_size_matches_mdadm_centi_rounding() {
        // 261120 KiB = 255.00 MiB = 267.39 MB（VM 上上游 mdadm 4.3 实测值）。
        assert_eq!(human_size(267_386_880), " (255.00 MiB 267.39 MB)");
        assert_eq!(human_size(5_120_000_000), " (4.77 GiB 5.12 GB)");
        assert_eq!(human_size(5000 * 1024 - 1), "");
        assert_eq!(human_size_brief(267_386_880, false), "255.00MiB");
        assert_eq!(human_size_brief(267_386_880, true), "267.39MB");
    }

    #[test]
    fn r10_layout_omits_single_copy_terms() {
        assert_eq!(r10_layout(0x0202), " near=2, far=2");
        assert_eq!(r10_layout(0x0201), " far=2");
        assert_eq!(r10_layout(0x0102), " near=2");
        assert_eq!(r10_layout(0x0101), "NO REDUNDANCY");
        assert_eq!(r10_layout(0x010202), " near=2, offset=2");
    }

    #[test]
    fn unknown_layouts_print_upstream_dash_form() {
        // 上游一律 map_num(...) ?: "-unknown-"（Detail.c:547-559、super1.c:461-522）。
        assert_eq!(layout_name(5, 9), "-unknown-");
        assert_eq!(layout_name(0, 7), "-unknown-");
        assert_eq!(layout_name(0, 0), "dangerous");
        // 内核把 raid0 的 mddev->layout 强制成 -1（md.c:7478-7482），detail 要印
        // -unknown- 而不是夹成 0 号名 dangerous。
        assert_eq!(layout_display(0, -1), " -unknown-");
        assert_eq!(layout_display(0, 1), " original");
        assert_eq!(layout_display(5, 2), " left-symmetric");
        assert_eq!(layout_display(10, 0x0202), " near=2, far=2");
    }

    #[test]
    fn examine_prints_reshape_block() {
        let members = [NewMember {
            dev_number: 0,
            role: Some(0),
            device_uuid: [4; 16],
            devflags: 0,
        }];
        let mut superblock = Superblock::create(
            [3; 16],
            "md127".into(),
            5,
            2,
            262144,
            1024,
            3,
            4,
            2048,
            2,
            &members,
        )
        .for_device(&members[0], 524288, 7, MAX_SECTOR);
        superblock.feature_map |= FEATURE_RESHAPE_ACTIVE;
        superblock.reshape_position = 131072;
        superblock.delta_disks = 1;
        superblock.new_level = 6;
        superblock.new_layout = 4;
        superblock.new_chunk = 2048;
        superblock.refresh_checksum();

        let text = superblock.format_examine(Path::new("/dev/loop0"), 524288);
        for expected in [
            "Reshape pos'n : 65536",
            "Delta Devices : 1 (2->3)",
            "New Level : raid6",
            "New Layout : parity-first",
            "New Chunksize : 1024K",
        ] {
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn uuid_parser_accepts_mdadm_separators() {
        assert_eq!(
            parse_uuid("00112233:44556677:8899aabb:ccddeeff").unwrap(),
            [
                0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff
            ]
        );
    }

    #[test]
    fn auto_rules_match_upstream_word_semantics() {
        // config.c:797-859：词序处理、首个匹配胜出、seen[] 去重，未提到的版本套 dflt。
        let words =
            |text: &str| -> Vec<String> { text.split_whitespace().map(str::to_string).collect() };
        // 没给 AUTO 行（config.c:1029-1035 的空行）：每个版本都是 yes。
        assert_eq!(
            auto_rules_from_words(&words("")),
            vec![
                ("0.90", AUTO_YES),
                ("1.x", AUTO_YES),
                ("imsm", AUTO_YES),
                ("ddf", AUTO_YES)
            ]
        );
        // g77 i1/i9：-1.x 只关掉 1.x，且同版本后面的 +1.x 不再覆盖（seen[]）。
        assert_eq!(
            auto_rules_from_words(&words("-1.x +1.x"))
                .iter()
                .find(|(metadata, _)| *metadata == "1.x")
                .map(|(_, value)| *value),
            Some(AUTO_NO)
        );
        // g77 i8：单字符 `1` 靠 version[1]=='.' 的别名匹配到 1.x；`0` 同。
        assert!(auto_rules_from_words(&words("-1"))
            .iter()
            .any(|(metadata, value)| *metadata == "1.x" && *value == AUTO_NO));
        assert!(auto_rules_from_words(&words("-0"))
            .iter()
            .any(|(metadata, value)| *metadata == "0.90" && *value == AUTO_NO));
        // 1.anything 也算 1.x（config.c:842-844）。
        assert!(auto_rules_from_words(&words("-1.2"))
            .iter()
            .any(|(metadata, value)| *metadata == "1.x" && *value == AUTO_NO));
        // 认不出的词整词忽略（g77 i11 的 +ddf 只影响 ddf，1.x 仍是默认 yes）。
        assert_eq!(
            auto_rules_from_words(&words("+ddf"))
                .iter()
                .find(|(metadata, _)| *metadata == "1.x")
                .map(|(_, value)| *value),
            Some(AUTO_YES)
        );
        assert_eq!(
            auto_rules_from_words(&words("+ddf"))
                .iter()
                .find(|(metadata, _)| *metadata == "ddf")
                .map(|(_, value)| *value),
            Some(AUTO_YES)
        );
        assert_eq!(
            auto_rules_from_words(&words("+bogus"))
                .iter()
                .find(|(metadata, _)| *metadata == "1.x")
                .map(|(_, value)| *value),
            Some(AUTO_YES)
        );
    }

    #[test]
    fn auto_rules_break_on_yes_no_all_and_track_homehost_order() {
        let words =
            |text: &str| -> Vec<String> { text.split_whitespace().map(str::to_string).collect() };
        // yes/no/+all/-all 都会 break，后面的词不再处理（config.c:804-831）。
        assert_eq!(
            auto_rules_from_words(&words("no +1.x")),
            vec![
                ("0.90", AUTO_NO),
                ("1.x", AUTO_NO),
                ("imsm", AUTO_NO),
                ("ddf", AUTO_NO)
            ]
        );
        // g77 i3/i4：-all 把未提到的版本套上 dflt；homehost 在前时 val/dflt 都变成
        // homehost，在后（g77 i5 的 `-1.x homehost`）则 1.x 仍是 no。
        assert_eq!(
            auto_rules_from_words(&words("homehost -all"))
                .iter()
                .map(|(metadata, value)| (*metadata, *value))
                .collect::<Vec<_>>(),
            vec![
                ("0.90", AUTO_HOMEHOST),
                ("1.x", AUTO_HOMEHOST),
                ("imsm", AUTO_HOMEHOST),
                ("ddf", AUTO_HOMEHOST)
            ]
        );
        assert_eq!(
            auto_rules_from_words(&words("-1.x homehost -all"))
                .iter()
                .map(|(metadata, value)| (*metadata, *value))
                .collect::<Vec<_>>(),
            vec![
                ("1.x", AUTO_NO),
                ("0.90", AUTO_HOMEHOST),
                ("imsm", AUTO_HOMEHOST),
                ("ddf", AUTO_HOMEHOST)
            ]
        );
    }

    #[test]
    fn conf_test_metadata_follows_upstream_priority() {
        // config.c:1165-1190：yes 立即放行，其次 homehost+本机，再是 no，什么都没写仍放行。
        let rules = [("1.x", AUTO_HOMEHOST), ("0.90", AUTO_NO)];
        assert!(conf_test_metadata("1.x", true, &rules));
        // 上游的 homehost 条目只会“额外放行”，从不单独拒绝（no 仍然是 0），所以
        // 非本机阵列的 homehost 也返 1。这一类“意图与实现对不上”的行为照搬。
        assert!(conf_test_metadata("1.x", false, &rules));
        assert!(!conf_test_metadata("0.90", true, &rules));
        assert!(conf_test_metadata("imsm", false, &rules));
        let yes_first = [("1.x", AUTO_YES), ("1.x", AUTO_NO)];
        assert!(conf_test_metadata("1.x", false, &yes_first));
        // 多条同版本时 no 不短路，只要有一条 yes 就赢（“If anyone said 'yes', that sticks”）。
        let mixed = [("1.x", AUTO_NO), ("1.x", AUTO_YES)];
        assert!(conf_test_metadata("1.x", false, &mixed));
    }

    #[test]
    fn match_home_helpers_follow_super1_and_super0() {
        // super1.c:952-960：前缀长度必须 <32，且第 len 个字节正好是 `:`。
        assert!(match_home1("host.example:101", "host.example"));
        assert!(!match_home1("host.example:101", "other"));
        assert!(!match_home1("101", ""));
        assert!(!match_home1(
            &format!("{}x:1", "h".repeat(32)),
            &"h".repeat(32)
        ));
        // 0.90 看的是 sha1(homehost) 前 8 字节写进 set_uuid2/3（super0.c:382-395）。
        let host = "raidman-native";
        let digest = sha1(host.as_bytes());
        let mut uuid = [0u8; 16];
        uuid[8..16].copy_from_slice(&digest[..8]);
        assert!(metadata_matches_homehost("0.90", "101", &uuid, Some(host)));
        assert!(!metadata_matches_homehost(
            "0.90",
            "101",
            &uuid,
            Some("other")
        ));
        assert!(metadata_matches_homehost(
            "1.x",
            &format!("{host}:101"),
            &uuid,
            Some(host)
        ));
        assert!(!metadata_matches_homehost("1.x", "101", &uuid, Some(host)));
        assert!(!metadata_matches_homehost("1.x", "101", &uuid, None));
    }

    #[test]
    fn aligned_read_reports_short_read_instead_of_error() {
        // 上游 aread()/bitmap_fd_read() 都是单次读：不够一个整块时返回短读数，
        // 由调用方自己判定，这里不能把它当成错误吞掉。
        let path = std::env::temp_dir().join(format!("raidman-aligned-{}", std::process::id()));
        {
            let mut file = File::create(&path).expect("创建对齐读测试文件");
            file.write_all(&[0x5Au8; 1234]).expect("写入对齐读测试数据");
        }
        let file = File::open(&path).expect("重新打开对齐读测试文件");
        assert_eq!(aligned_read(&file, 0, 4096).unwrap().len(), 1234);
        assert_eq!(aligned_read(&file, 2048, 512).unwrap().len(), 0);
        std::fs::remove_file(&path).ok();
    }

    /// 按 bitmap_super_s 的字段布局现造一份集群位图头（候选自己只写 version 4、nodes 0，
    /// 进不了这一档）。sync_size/chunksize 用 262144 扇区 + 64MiB，与 add_internal_bitmap
    /// 的默认 chunk 一致，槽距以 4096 边界算刚好一页。
    fn clustered_bitmap_head(
        nodes: u32,
        name: &str,
        array_uuid: [u8; 16],
    ) -> [u8; BITMAP_SUPER_BYTES] {
        let mut header = [0u8; BITMAP_SUPER_BYTES];
        header[..4].copy_from_slice(&BITMAP_MAGIC.to_le_bytes());
        header[4..8].copy_from_slice(&BITMAP_MAJOR_CLUSTERED.to_le_bytes());
        header[8..24].copy_from_slice(&array_uuid);
        header[40..48].copy_from_slice(&262_144u64.to_le_bytes());
        header[52..56].copy_from_slice(&(64 * 1024 * 1024u32).to_le_bytes());
        header[68..72].copy_from_slice(&nodes.to_le_bytes());
        let bytes = name.as_bytes();
        let len = bytes.len().min(63);
        header[72..72 + len].copy_from_slice(&bytes[..len]);
        header
    }

    /// super1.c:358-360 与 856-858 的 Cluster Name 门：`bms->nodes > 0` 且特征位还开着。
    /// 名字按 C 字符串截到第一个 NUL，`%-64s` 向右补到 64 列（行尾那串空格真在 stdout 上）。
    #[test]
    fn cluster_bitmap_gate_and_examine_line() {
        let mut superblock =
            Superblock::create([1; 16], "md0".into(), 1, 0, 524160, 0, 2, 2, 2048, 2, &[]);
        superblock.feature_map |= FEATURE_BITMAP_OFFSET;
        // 候选自己写出来的位图：nodes 停在 0，不算集群位图。
        superblock.bitmap_header = Some(clustered_bitmap_head(0, "", superblock.array_uuid));
        assert_eq!(superblock.bitmap_version(), BITMAP_MAJOR_CLUSTERED);
        assert!(superblock.cluster_bitmap().is_none());
        // nodes > 0 才多那一行，并交出 (nodes, cluster_name) 给 detail_super1。
        superblock.bitmap_header = Some(clustered_bitmap_head(3, "g170", superblock.array_uuid));
        assert_eq!(superblock.cluster_bitmap(), Some((3, "g170".to_string())));
        let text = superblock.format_examine(Path::new("/dev/loop0"), 524288);
        assert!(
            text.contains(&format!("   Cluster Name : {:<64}\n", "g170")),
            "{text}"
        );
        // 特征位关掉（load_super1 读不到位图时就地清掉，super1.c:2378-2381）→ 这一行消失。
        superblock.feature_map &= !FEATURE_BITMAP_OFFSET;
        assert!(superblock.cluster_bitmap().is_none());
    }

    /// super1.c:1361-1365：--update=no-bitmap 只在位图版本是 BITMAP_MAJOR_CLUSTERED 且盘上
    /// 不脏时才顺手把 resync_offset 推回 MaxSector。VM g168-S10：漏掉它内核会多做一次整阵
    /// resync，第二台盘的 events 就比上游多 1。
    #[test]
    fn assemble_update_no_bitmap_keeps_clustered_clean_resync() {
        let mut context = assemble_context("", "no-bitmap", None);
        for (version, dirty, expected) in [
            (BITMAP_MAJOR_CLUSTERED, false, MAX_SECTOR),
            (BITMAP_MAJOR_CLUSTERED, true, 0),
            (BITMAP_MAJOR_HI, false, 0),
            (0, false, 0),
        ] {
            let mut superblock =
                Superblock::create([1; 16], "md0".into(), 1, 0, 524160, 0, 2, 2, 2048, 2, &[]);
            superblock.feature_map |= FEATURE_BITMAP_OFFSET;
            superblock.resync_offset = 0;
            context.bitmap_version = version;
            context.bitmap_dirty = dirty;
            superblock
                .update_for_assemble(AssembleUpdate::NoBitmap, &context)
                .expect("no-bitmap");
            assert_eq!(
                superblock.feature_map & FEATURE_BITMAP_OFFSET,
                0,
                "version {version} 该清特征位"
            );
            assert_eq!(
                superblock.resync_offset, expected,
                "version {version} dirty {dirty}"
            );
        }
    }
}
