use crate::model::{ArrayMember, DiskInfo, PartitionInfo, RaidArray};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub(crate) fn read_trim(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) fn read_number<T>(path: impl AsRef<Path>) -> Option<T>
where
    T: std::str::FromStr,
{
    read_trim(path).and_then(|value| value.parse().ok())
}

// sysfs 的 sync_speed 形如 "75688 K/sec"，只取开头的数值部分。
fn read_leading_number<T>(path: impl AsRef<Path>) -> Option<T>
where
    T: std::str::FromStr,
{
    read_trim(path).and_then(|value| {
        value
            .split_whitespace()
            .next()
            .and_then(|head| head.parse().ok())
    })
}

fn link_name(path: &Path) -> Option<String> {
    fs::read_link(path).ok().and_then(|target| {
        target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    })
}

fn disk_identity(name: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut serial = None;
    let mut wwn = None;
    let mut by_path = None;
    for (directory, kind) in [
        (Path::new("/dev/disk/by-id"), "id"),
        (Path::new("/dev/disk/by-path"), "path"),
    ] {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if fs::canonicalize(&path)
                .ok()
                .and_then(|target| {
                    target
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .as_deref()
                != Some(name)
            {
                continue;
            }
            let identifier = entry.file_name().to_string_lossy().into_owned();
            match kind {
                "path" => by_path = Some(by_path.unwrap_or(identifier)),
                _ if identifier.starts_with("wwn-") => wwn = Some(wwn.unwrap_or(identifier)),
                _ if identifier.starts_with("nvme-")
                    || identifier.starts_with("ata-")
                    || identifier.starts_with("scsi-")
                    || identifier.starts_with("usb-")
                    || identifier.starts_with("virtio-") =>
                {
                    serial = Some(serial.unwrap_or(identifier));
                }
                _ => {}
            }
        }
    }
    (serial, wwn, by_path)
}

/// sd 盘的 transport 取决于 SCSI host 的驱动：libata 是 SATA、usb-storage/uas 是 USB，
/// 其余按 SAS/FC 等归为 scsi。物理机上区分这三类才能正确判断盘是否适合做 RAID 成员。
fn scsi_transport(sysfs: &Path) -> Option<&'static str> {
    let device = fs::canonicalize(sysfs.join("device")).ok()?;
    let host = device.ancestors().find_map(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .filter(|name| name.starts_with("host") && name.len() > 4)
            .map(str::to_string)
    })?;
    let proc_name = read_trim(Path::new("/sys/class/scsi_host").join(&host))?;
    Some(match proc_name.as_str() {
        "ahci" | "ahci_platform" | "libata" | "ata_piix" | "sata_nv" | "sata_sil" => "ata",
        "usb-storage" | "uas" => "usb",
        _ => "scsi",
    })
}

fn transport_for(sysfs: &Path, name: &str) -> &'static str {
    if name.starts_with("nvme") {
        "nvme"
    } else if name.starts_with("mmcblk") {
        "mmc"
    } else if name.starts_with("vd") {
        "virtio"
    } else if name.starts_with("xvd") {
        "xen"
    } else if name.starts_with("loop") {
        "loop"
    } else if name.starts_with("sd") {
        scsi_transport(sysfs).unwrap_or("scsi")
    } else {
        "block"
    }
}

/// 没有 udev（/dev/disk/by-id 不存在）时，sysfs 仍带着内核已知的型号与序列号：
/// nvme 放在 device/{model,serial,firmware_rev}，virtio-blk 把 serial 挂在磁盘自身，
/// sd 盘则是 device/{vendor,model,rev}。逐个回退取第一个非空值。
fn first_attr(sysfs: &Path, names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|attr| read_trim(sysfs.join("device").join(attr)))
        .or_else(|| names.iter().find_map(|attr| read_trim(sysfs.join(attr))))
}

/// sysfs 顶层 vendor 对 PCI 设备是裸厂商号（virtio-blk 常见 `0x1af4`），而 SCSI/SATA 盘的
/// device/vendor 是 `ATA`、`SEAGATE` 这类文本。把常见虚拟控制器翻成可读名，磁盘卡片
/// 里才不会只显示只有内核认识的十六进制数。
fn clean_vendor(value: Option<String>) -> Option<String> {
    let text = value?.trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(match text.to_ascii_lowercase().as_str() {
        "0x1af4" => "Red Hat virtio".to_string(),
        "0x8086" => "Intel".to_string(),
        "0x1022" => "AMD".to_string(),
        "0x144d" => "Samsung".to_string(),
        "0x15ad" => "VMware".to_string(),
        "0x1ab8" => "Parallels".to_string(),
        "0x5853" => "Xen".to_string(),
        _ => text,
    })
}

/// nvme0n1p1 → nvme0n1、sda1 → sda；整盘名本身（sda、nvme0n1、loop13）返回 None。
pub(crate) fn parent_disk_name(name: &str) -> Option<&str> {
    if name.starts_with("nvme") || name.starts_with("mmcblk") {
        let index = name.rfind('p')?;
        let tail = &name[index + 1..];
        (!tail.is_empty() && tail.chars().all(|char| char.is_ascii_digit()))
            .then_some(&name[..index])
    } else if name.starts_with("loop") {
        // loop13 是整设备，不是名为 loop 的盘的分区。
        None
    } else {
        let end = name
            .trim_end_matches(|char: char| char.is_ascii_digit())
            .len();
        (end > 0 && end < name.len()).then_some(&name[..end])
    }
}

/// 已被挂载的块设备名（含分区）。分区挂载意味着整盘也不能安全地
/// 重画分区表或做 RAID 成员；snap 的 squashfs loop 挂载也靠此过滤。
fn mounted_block_names() -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    let Ok(text) = fs::read_to_string("/proc/mounts") else {
        return names;
    };
    for line in text.lines() {
        let Some(source) = line.split_whitespace().next() else {
            continue;
        };
        if !source.starts_with("/dev/") {
            continue;
        }
        let resolved = fs::canonicalize(source).unwrap_or_else(|_| Path::new(source).to_path_buf());
        let Some(name) = resolved
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        names.insert(name.clone());
        if let Some(parent) = parent_disk_name(&name) {
            names.insert(parent.to_string());
        }
    }
    names
}

fn ignored_block_prefix(name: &str, include_loop_devices: bool) -> bool {
    ["ram", "zram", "dm-", "md"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || name.starts_with("sr")
        || (name.starts_with("loop") && !include_loop_devices)
}

/// 按数字块自然排序，避免 sda、sdaa、sdab 以及 loop1、loop10、loop2 这类字典序错排。
fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut a = left.chars().peekable();
    let mut b = right.chars().peekable();
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let digits_a: String = a.by_ref().take_while(|c| c.is_ascii_digit()).collect();
                let digits_b: String = b.by_ref().take_while(|c| c.is_ascii_digit()).collect();
                let ordering = digits_a
                    .parse::<u64>()
                    .unwrap_or_default()
                    .cmp(&digits_b.parse::<u64>().unwrap_or_default());
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                a.next();
                b.next();
            }
        }
    }
}

pub fn discover_disks() -> Vec<DiskInfo> {
    let class_path = Path::new("/sys/class/block");
    let Ok(entries) = fs::read_dir(class_path) else {
        return Vec::new();
    };
    let include_loop_devices = std::env::var("RAIDMAN_INCLUDE_LOOP_DEVICES")
        .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes"));

    let mut disks: BTreeMap<String, DiskInfo> = BTreeMap::new();
    let mounted = mounted_block_names();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ignored_block_prefix(&name, include_loop_devices) {
            continue;
        }
        let sysfs = class_path.join(&name);
        let partition_number = read_number::<u32>(sysfs.join("partition"));
        let parent_name = if partition_number.is_some() {
            read_trim(sysfs.join("..")).and_then(|_| {
                fs::canonicalize(sysfs.join("..")).ok().and_then(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
            })
        } else {
            Some(name.clone())
        };
        let Some(parent_name) = parent_name else {
            continue;
        };
        if parent_name != name && !disks.contains_key(&parent_name) {
            continue;
        }

        if partition_number.is_none() {
            let sectors = read_number::<u64>(sysfs.join("size")).unwrap_or_default();
            // 未 attach 的 loop、隐藏设备等容量为 0，不是可用物理盘；
            // hidden=1 是内核标记为不呈现给用户的盘，一并跳过避免出现在选盘列表。
            if sectors == 0 || read_number::<u8>(sysfs.join("hidden")).unwrap_or_default() == 1 {
                continue;
            }
            let device_path = sysfs.join("device");
            let (serial, wwn, by_path) = disk_identity(&name);
            let model = first_attr(&sysfs, &["model"]);
            let serial = serial.or_else(|| first_attr(&sysfs, &["serial"]));
            let vendor = clean_vendor(first_attr(&sysfs, &["vendor"]));
            let healthy = read_trim(device_path.join("state"))
                .map(|state| state == "running")
                .unwrap_or(true);
            disks.insert(
                name.clone(),
                DiskInfo {
                    name: name.clone(),
                    path: format!("/dev/{name}"),
                    size_bytes: sectors.saturating_mul(512),
                    dev_id: read_trim(sysfs.join("dev")),
                    serial,
                    wwn,
                    uuid: None,
                    model,
                    transport: Some(transport_for(&sysfs, &name).into()),
                    by_path,
                    vendor,
                    rotational: read_number::<u8>(sysfs.join("queue/rotational"))
                        .map(|value| value == 1),
                    removable: read_number::<u8>(sysfs.join("removable")).unwrap_or_default() == 1,
                    mounted: mounted.contains(&name),
                    member_of: None,
                    slot: None,
                    partitions: Vec::new(),
                    healthy,
                },
            );
        }
    }

    let names: Vec<String> = disks.keys().cloned().collect();
    // 分区的 member_of 需要阵列成员名单；sysfs 里成员名就是分区设备名（如 sda1、loop13）。
    let member_arrays: std::collections::HashMap<String, String> = discover_arrays()
        .into_iter()
        .flat_map(|array| {
            array
                .members
                .into_iter()
                .map(move |member| (member.device, array.name.clone()))
        })
        .collect();
    for name in names {
        let sysfs = class_path.join(&name);
        let mut partitions = Vec::new();
        if let Ok(entries) = fs::read_dir(&sysfs) {
            for entry in entries.flatten() {
                let partition_name = entry.file_name().to_string_lossy().into_owned();
                if !partition_name.starts_with(&name) {
                    continue;
                }
                let partition_path = sysfs.join(&partition_name);
                let Some(number) = read_number::<u32>(partition_path.join("partition")) else {
                    continue;
                };
                let sectors = read_number::<u64>(partition_path.join("size")).unwrap_or_default();
                partitions.push(PartitionInfo {
                    number,
                    name: partition_name.clone(),
                    path: format!("/dev/{partition_name}"),
                    size_bytes: sectors.saturating_mul(512),
                    uuid: read_trim(partition_path.join("uuid")),
                    part_type: None,
                    member_of: member_arrays.get(&partition_name).cloned(),
                });
            }
        }
        partitions.sort_by_key(|partition| partition.number);
        if let Some(disk) = disks.get_mut(&name) {
            disk.partitions = partitions;
            disk.member_of = member_arrays.get(&name).cloned();
        }
    }

    let mut disks: Vec<DiskInfo> = disks.into_values().collect();
    disks.sort_by(|left, right| natural_cmp(&left.name, &right.name));
    disks
}

pub fn discover_arrays() -> Vec<RaidArray> {
    let block_path = Path::new("/sys/block");
    let Ok(entries) = fs::read_dir(block_path) else {
        return Vec::new();
    };
    let mut arrays = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("md") {
            continue;
        }
        let md_path = entry.path().join("md");
        if !md_path.is_dir() {
            continue;
        }
        let level = read_trim(md_path.join("level")).unwrap_or_else(|| "unknown".into());
        let uuid = read_trim(md_path.join("uuid")).unwrap_or_default();
        let array_state =
            read_trim(md_path.join("array_state")).unwrap_or_else(|| "unknown".into());
        if matches!(array_state.as_str(), "clear" | "inactive") {
            continue;
        }
        let degraded = read_number::<u32>(md_path.join("degraded")).unwrap_or_default();
        let raid_disks = read_number::<u32>(md_path.join("raid_disks"));
        let state = if degraded > 0 && !array_state.contains("degraded") {
            format!("{array_state}, degraded")
        } else {
            array_state
        };
        let metadata =
            read_trim(md_path.join("metadata_version")).unwrap_or_else(|| "external".into());
        let sync_action = read_trim(md_path.join("sync_action"));
        // /sys 的 sync_completed 形如 "131072 / 1048512"（扇区）或 "none"，
        // 模型里统一换算成 0..=100 的百分比，与 /proc/mdstat 和前端进度条同语义。
        let (sync_completed, sync_total_sectors) = match read_trim(md_path.join("sync_completed"))
            .as_deref()
            .and_then(|value| value.split_once('/'))
        {
            Some((done, total)) => {
                let done = done.trim().parse::<f64>().ok();
                let total = total.trim().parse::<u64>().ok();
                let percent = match (done, total) {
                    (Some(done), Some(total)) if total > 0 => {
                        Some((done / total as f64 * 100.0).clamp(0.0, 100.0))
                    }
                    _ => None,
                };
                (percent, total)
            }
            // idle/none 表示没有同步在跑；frozen 等状态无法换算，保持 None
            _ => (
                matches!(sync_action.as_deref(), None | Some("idle") | Some("none"))
                    .then_some(100.0),
                None,
            ),
        };
        let sync_speed_kib = read_leading_number::<u64>(md_path.join("sync_speed"));
        let mismatch_count = read_number::<u64>(md_path.join("mismatch_cnt"));

        let mut members = Vec::new();
        if let Ok(member_entries) = fs::read_dir(&md_path) {
            for member_entry in member_entries.flatten() {
                let member_name = member_entry.file_name().to_string_lossy().into_owned();
                if !member_name.starts_with("dev-") {
                    continue;
                }
                let member_path = md_path.join(&member_name);
                let device = link_name(&member_path.join("block"))
                    .or_else(|| member_name.strip_prefix("dev-").map(str::to_string))
                    .unwrap_or_else(|| member_name.clone());
                members.push(ArrayMember {
                    device,
                    slot: read_number(member_path.join("slot")),
                    state: read_trim(member_path.join("state")).unwrap_or_else(|| "unknown".into()),
                    role: if read_trim(member_path.join("flags"))
                        .map(|flags| flags.contains("write_mostly"))
                        .unwrap_or(false)
                    {
                        "write-mostly".into()
                    } else {
                        "active".into()
                    },
                });
            }
        }
        members.sort_by_key(|member| member.slot.unwrap_or(u32::MAX));
        arrays.push(RaidArray {
            name: name.clone(),
            path: format!("/dev/{name}"),
            uuid,
            level,
            state,
            degraded,
            raid_disks,
            members,
            chunk_size: read_number(md_path.join("chunk_size")),
            metadata,
            sync_completed,
            sync_action,
            sync_speed_kib,
            sync_total_sectors,
            mismatch_count,
        });
    }
    arrays.sort_by(|left, right| left.name.cmp(&right.name));
    arrays
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_non_raid_virtual_devices() {
        let sysfs = Path::new("/sys/class/block");
        assert_eq!(transport_for(sysfs, "nvme0n1"), "nvme");
        assert_eq!(transport_for(sysfs, "vda"), "virtio");
        assert_eq!(transport_for(sysfs, "loop9"), "loop");
        // 没有 scsi_host 信息可查时 sd 仍归为 scsi 家族而不是笼统的 block。
        assert_eq!(transport_for(sysfs, "sda"), "scsi");
        assert!(ignored_block_prefix("loop0", false));
        assert!(!ignored_block_prefix("loop0", true));
        assert!(ignored_block_prefix("ram0", true));
        assert!(!ignored_block_prefix("sda", true));
    }

    #[test]
    fn maps_partition_to_parent_disk() {
        assert_eq!(parent_disk_name("sda1"), Some("sda"));
        assert_eq!(parent_disk_name("sdaa2"), Some("sdaa"));
        assert_eq!(parent_disk_name("vdb1"), Some("vdb"));
        assert_eq!(parent_disk_name("nvme0n1p2"), Some("nvme0n1"));
        assert_eq!(parent_disk_name("mmcblk0p1"), Some("mmcblk0"));
        assert_eq!(parent_disk_name("sda"), None);
        assert_eq!(parent_disk_name("nvme0n1"), None);
        assert_eq!(parent_disk_name("loop13"), None);
    }

    #[test]
    fn translates_pci_vendor_numbers() {
        assert_eq!(
            clean_vendor(Some("0x1af4".into())).as_deref(),
            Some("Red Hat virtio")
        );
        // SCSI/SATA 的文本厂商名保持原样，不能被小写化或丢弃。
        assert_eq!(clean_vendor(Some("  ATA ".into())).as_deref(), Some("ATA"));
        assert_eq!(clean_vendor(Some("".into())), None);
        assert_eq!(clean_vendor(None), None);
    }

    #[test]
    fn sorts_device_names_by_numeric_value() {
        let mut names = vec!["loop10", "loop2", "sdaa", "sda", "nvme1n1", "nvme0n1"];
        names.sort_by(|left, right| natural_cmp(left, right));
        assert_eq!(
            names,
            vec!["loop2", "loop10", "nvme0n1", "nvme1n1", "sda", "sdaa"]
        );
    }
}
