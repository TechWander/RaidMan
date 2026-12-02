use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use chrono::{DateTime, Local, Utc};

use crate::error::{RaidError, Result};
use crate::md_ioctl::{
    block_device_path, block_size_sectors, open_block, open_block_readonly, LEVEL_LINEAR,
    LEVEL_MULTIPATH, ROLE_JOURNAL, SB_BITMAP_PRESENT, SB_CLEAN,
};
use crate::sha1::sha1;

pub const MD_SB_MAGIC: u32 = 0xa92b4efc;
pub const ROLE_SPARE: u16 = 0xffff;
pub const ROLE_FAULTY: u16 = 0xfffe;
const SUPERBLOCK_BYTES: usize = 4096;
const SUPERBLOCK_HEADER: usize = 256;
const MAX_SECTOR: u64 = u64::MAX;
/// md_p.h 的 feature_map 位值（注意是位值而不是位序）：bit0 表示 bitmap_offset
/// 有意义（内部位图），上游 super-1.x.c 正是按这一位决定是否打印 Internal Bitmap。
pub const FEATURE_BITMAP_OFFSET: u32 = 1;
pub const FEATURE_RECOVERY_OFFSET: u32 = 1 << 1;
pub const FEATURE_RESHAPE_ACTIVE: u32 = 1 << 2;
pub const FEATURE_BAD_BLOCKS: u32 = 1 << 3;
pub const FEATURE_REPLACEMENT: u32 = 1 << 4;
pub const FEATURE_NEW_OFFSET: u32 = 1 << 6;
pub const FEATURE_RAID0_LAYOUT: u32 = 1 << 12;

#[derive(Debug, Clone)]
pub struct Superblock {
    pub magic: u32,
    pub major_version: u32,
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
    raw: Vec<u8>,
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

impl Superblock {
    pub fn read(path: &Path) -> Result<Self> {
        let file = open_block_readonly(path)?;
        Self::read_from_file(&file, path)
    }

    pub fn read_from_file(file: &File, path: &Path) -> Result<Self> {
        Self::read_optional_from_file(file)?.ok_or_else(|| {
            RaidError::InvalidSuperblock(format!("{} 上没有有效的 md 超级块", path.display()))
        })
    }

    pub(crate) fn read_optional_from_file(file: &File) -> Result<Option<Self>> {
        let sectors = block_size_sectors(file)?;
        let mut candidates = Vec::new();
        if sectors > 8 {
            candidates.push(8 * 512);
        }
        candidates.push(0);
        if sectors > 16 {
            candidates.push(((sectors - 16) & !7) * 512);
        }
        for offset in candidates {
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
            if u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != MD_SB_MAGIC
                || u32::from_le_bytes(bytes[4..8].try_into().unwrap()) != 1
            {
                continue;
            }
            let mut superblock = Self::parse(&bytes)?;
            if superblock.super_offset == 0 {
                superblock.super_offset = offset / 512;
            }
            return Ok(Some(superblock));
        }
        Ok(None)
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
            new_level: le32(bytes, 96) as i32,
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
        // （超级块起点即 1.2 的 sb_offset=8 之后算起），预留区放不下时才退到
        // data_offset 前 8 扇区，两处都放不下才整体禁用 bblog。
        let bm_space = choose_bm_space(size);
        let (bblog_size, bblog_offset) = if data_offset >= 8 + 8 + bm_space + 8 {
            (8, 8 + bm_space as i32)
        } else if data_offset >= 8 + 16 {
            (8, (data_offset - 8 - 8) as i32)
        } else {
            (0, 0)
        };
        let mut superblock = Self {
            magic: MD_SB_MAGIC,
            major_version: 1,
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
            new_level: level,
            reshape_position: 0,
            delta_disks: 0,
            new_layout: layout,
            new_chunk: chunksize,
            new_offset: 0,
            data_offset,
            data_size: 0,
            super_offset: 8,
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
            raw: vec![0; SUPERBLOCK_BYTES],
        };
        superblock.refresh_checksum();
        superblock
    }

    pub fn for_device(&self, member: &NewMember, device_sectors: u64, events: u64) -> Self {
        let mut superblock = self.clone();
        superblock.dev_number = member.dev_number;
        superblock.device_uuid = member.device_uuid;
        superblock.devflags = member.devflags;
        superblock.data_size = device_sectors.saturating_sub(superblock.data_offset);
        superblock.events = events;
        superblock.resync_offset = MAX_SECTOR;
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

    pub fn refresh_checksum(&mut self) {
        self.raw = self.serialize();
        self.checksum = calculate_checksum(&self.raw, self.max_dev as usize);
        put_u32(&mut self.raw, 216, self.checksum);
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut bytes = vec![0u8; SUPERBLOCK_BYTES];
        put_u32(&mut bytes, 0, MD_SB_MAGIC);
        put_u32(&mut bytes, 4, 1);
        put_u32(
            &mut bytes,
            8,
            self.feature_map & !(FEATURE_REPLACEMENT | FEATURE_NEW_OFFSET),
        );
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
        if self.reshape_active() {
            put_u32(&mut bytes, 96, self.new_level as u32);
        } else {
            put_u32(&mut bytes, 96, self.bitmap_offset as u32);
        }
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

    /// 上游 super1.c 的 working_disks：dev_roles 中 role < raid_disks 的槽位数，
    /// 即超级块认为“这个阵列还该有几块在役盘”。--fail/--remove 之后会变小，
    /// --assemble --scan --no-degraded 就是拿它判定要不要启动。
    pub fn working_disks(&self) -> usize {
        self.roles
            .iter()
            .take(self.max_dev as usize)
            .filter(|role| **role < self.raid_disks as u16)
            .count()
    }

    pub fn checksum_valid(&self) -> bool {
        self.checksum == calculate_checksum(&self.raw, self.max_dev as usize)
    }

    pub fn reshape_active(&self) -> bool {
        self.feature_map & FEATURE_RESHAPE_ACTIVE != 0
    }

    /// 上游 super1.c 的 ddsks/ddsks_denom：容量 = size(扇区)×512×ddsks÷ddsks_denom。
    /// raid10 用副本数做分母而不是先除盘数，否则整数除法会丢精度。
    pub fn data_disk_ratio(&self) -> (u64, u64) {
        match self.level {
            1 | LEVEL_MULTIPATH => (1, 1),
            4 | 5 => (self.raid_disks.saturating_sub(1) as u64, 1),
            6 => (self.raid_disks.saturating_sub(2) as u64, 1),
            10 => {
                let copies = (((self.layout & 0xff) * ((self.layout >> 8) & 0xff)).max(1)) as u64;
                (self.raid_disks as u64, copies)
            }
            LEVEL_LINEAR | 0 | _ => (self.raid_disks as u64, 1),
        }
    }

    pub fn array_size_bytes(&self) -> u64 {
        let (disks, denom) = self.data_disk_ratio();
        if disks == 0 || denom == 0 {
            return 0;
        }
        self.size.saturating_mul(512).saturating_mul(disks) / denom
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
            state.push(match count {
                0 => '.',
                1 => 'A',
                2 if self.level > 0 => 'R',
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
        if self.level > 0 {
            let array_size = self.array_size_bytes();
            writeln!(
                output,
                "     Array Size : {} KiB{}",
                array_size / 1024,
                human_size(array_size as i64)
            )
            .ok();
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
        if self.level > 0 {
            let size = human_size_brief(self.array_size_bytes() as i64, true);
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
    let compact: String = value
        .chars()
        .filter(|character| *character != ':' && *character != '-')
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
        "raid0" | "0" => Some(0),
        "raid1" | "1" => Some(1),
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
        6 => match layout {
            0 | 16 => Some("left-asymmetric"),
            1 | 17 => Some("right-asymmetric"),
            2 | 18 => Some("left-symmetric"),
            3 | 19 => Some("right-symmetric"),
            4 | 20 => Some("parity-first"),
            5 => Some("parity-last"),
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
    name.unwrap_or("unknown").to_string()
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

/// 本机 homehost：上游 conf_get_homehost() 先读 mdadm.conf 的 HOMEHOST=，
/// 否则取 gethostname() 并截掉域名部分；拿不到主机名时用 “nohost”。
pub fn homehost() -> String {
    for path in ["/etc/mdadm/mdadm.conf", "/etc/mdadm.conf"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                let line = line.trim();
                if let Some(value) = line.strip_prefix("HOMEHOST=") {
                    let value = value.trim();
                    if !value.is_empty() {
                        return value.to_string();
                    }
                }
            }
        }
    }
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value != "(none)");
    match name {
        Some(name) => name.split('.').next().unwrap_or("nohost").to_string(),
        None => "nohost".into(),
    }
}

/// 上游 is_localname()：阵列名以 “<homehost>:” 开头时只是本机范围内的标签，
/// detail/examine 会在名字后补“(local to host X)”。返回 None 表示不加后缀。
pub fn local_host_suffix(name: &str) -> Option<String> {
    let host = homehost();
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
const SUPER0_DISKS: usize = 27;
const SUPER0_DISK_BYTES: usize = 128;
const SUPER0_DISKS_OFFSET: usize = 512;
const SUPER0_DESCRIPTOR_OFFSET: usize = 3968;
const SUPER0_CSUM_FIELD: usize = 152;
const DISK0_FAULTY: u32 = 1 << 0;
const DISK0_ACTIVE: u32 = 1 << 1;
const DISK0_SYNC: u32 = 1 << 2;
const DISK0_REMOVED: u32 = 1 << 3;
const DISK0_WRITEMOSTLY: u32 = 1 << 9;
const DISK0_FAILFAST: u32 = 1 << 10;

/// 0.90 超级块的盘描述符（mdp_disk_t 的前 5 个 u32）。
#[derive(Debug, Clone, Copy, Default)]
pub struct Super0Disk {
    pub number: u32,
    pub major: u32,
    pub minor: u32,
    pub raid_disk: u32,
    pub state: u32,
}

/// 0.90 超级块的只读视图。上游 super0.c 按 host-endian 的 u32 数组解析，字段全部
/// 是原生单位（size/chunk_size 为 KB/字节，reshape_position 为扇区）。目前写路径
/// 只产出 1.x，因此这里只服务 --detail/--examine 的读取。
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
    pub fn read(path: &Path) -> Result<Self> {
        let file = open_block_readonly(path)?;
        Self::read_optional_from_file(&file)?.ok_or_else(|| {
            RaidError::InvalidSuperblock(format!("{} 上没有有效的 0.90 超级块", path.display()))
        })
    }

    pub fn read_optional_from_file(file: &File) -> Result<Option<Self>> {
        let sectors = block_size_sectors(file)?;
        if sectors < MD_RESERVED_SECTORS {
            return Ok(None);
        }
        let offset = ((sectors & !(MD_RESERVED_SECTORS - 1)) - MD_RESERVED_SECTORS) * 512;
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
        // 0.90 与 1.x 共用魔数，靠 major_version 区分（1.x 固定为 1）。
        if le32(&bytes, 0) != MD_SB_MAGIC || le32(&bytes, 4) != 0 {
            return Ok(None);
        }
        Ok(Some(Self::parse(&bytes)))
    }

    fn parse(bytes: &[u8]) -> Self {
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

    pub fn events(&self) -> u64 {
        ((self.events_hi as u64) << 32) | self.events_lo as u64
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
    /// 该阵列只属于本机。
    fn homehost_note(&self) -> String {
        let host = homehost();
        let digest = sha1(host.as_bytes());
        let mut want = [0u8; 8];
        want[..4].copy_from_slice(&self.uuid[2].to_le_bytes());
        want[4..].copy_from_slice(&self.uuid[3].to_le_bytes());
        if digest[..8] == want[..] {
            format!(" (local to host {host})")
        } else {
            String::new()
        }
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

    #[test]
    fn working_disks_follows_the_superblock_role_map() {
        let mut superblock =
            Superblock::create([1; 16], "md101".into(), 1, 0, 131072, 0, 2, 4, 2048, &[]);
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
        let original =
            Superblock::create([1; 16], "md127".into(), 0, 1, 262144, 128, 2, 2, 2048, &[]);
        let alternate =
            Superblock::create([1; 16], "md127".into(), 0, 2, 262144, 128, 2, 2, 2048, &[]);
        let dangerous =
            Superblock::create([1; 16], "md127".into(), 0, 0, 262144, 128, 2, 2, 2048, &[]);

        assert_eq!(original.feature_map, FEATURE_RAID0_LAYOUT);
        assert_eq!(alternate.feature_map, FEATURE_RAID0_LAYOUT);
        assert_eq!(dangerous.feature_map, 0);
        assert!(Superblock::parse(&alternate.raw).unwrap().checksum_valid());
    }

    #[test]
    fn create_bblog_offset_follows_upstream_bitmap_space() {
        // 1.2：超级块在第 8 扇区，位图预留区紧随其后，bblog 落在预留区末尾（偏移 16）。
        let normal = Superblock::create([1; 16], "md0".into(), 1, 0, 129024, 0, 2, 2, 2048, &[]);
        assert_eq!((normal.bblog_size, normal.bblog_offset), (8, 16));
        // 200 GiB 以上设备预留 128K，bblog 偏移随之推到 264。
        let big = Superblock::create([1; 16], "md0".into(), 1, 0, 420_000_000, 0, 2, 2, 2048, &[]);
        assert_eq!((big.bblog_size, big.bblog_offset), (8, 264));
        // 位图预留区放不下时退到 data_offset 前 8 扇区（上游第二个分支）。
        let tight = Superblock::create([1; 16], "md0".into(), 1, 0, 129024, 0, 2, 2, 24, &[]);
        assert_eq!((tight.bblog_size, tight.bblog_offset), (8, 8));
        // 连超级块后 16 扇区都不够时整体禁用 bblog。
        let none = Superblock::create([1; 16], "md0".into(), 1, 0, 129024, 0, 2, 2, 20, &[]);
        assert_eq!((none.bblog_size, none.bblog_offset), (0, 0));
        // 写入盘上的字节与解析结果一致，防止偏移/字段错位回归。
        let round = Superblock::parse(&normal.raw).unwrap();
        assert_eq!((round.bblog_size, round.bblog_offset), (8, 16));
        assert!(round.checksum_valid());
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
        );
        superblock.refresh_checksum();
        let parsed = Superblock::parse(&superblock.raw).unwrap();
        assert_eq!(parsed.uuid_string(), "01010101:01010101:01010101:01010101");
        assert_eq!(parsed.roles[0], 0);
        assert_eq!(parsed.roles[1], ROLE_SPARE);
        assert!(parsed.checksum_valid());
    }

    #[test]
    fn reshape_superblock_serializes_new_level_union_field() {
        let mut superblock =
            Superblock::create([2; 16], "md127".into(), 5, 0, 262144, 1024, 3, 4, 2048, &[]);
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
            &members,
        )
        .for_device(&members[0], 524288, 7);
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
    fn raid1_array_size_counts_one_data_disk() {
        let superblock =
            Superblock::create([1; 16], "md0".into(), 1, 0, 262144, 0, 2, 2, 2048, &[]);
        assert_eq!(superblock.data_disk_ratio(), (1, 1));
        assert_eq!(superblock.array_size_bytes(), 262144 * 512);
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
            &members,
        )
        .for_device(&members[0], 524288, 7);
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
}
