use crate::error::{RaidError, Result};
use crate::model::{DiskInfo, MappingStatus, SlotBinding, SlotMapping, SlotRegistry};
use chrono::Utc;
use std::path::{Path, PathBuf};

impl SlotRegistry {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        match std::fs::read(path.as_ref()) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(self)?;
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&temporary)?;
            use std::io::Write;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        std::fs::rename(temporary, path)?;
        Ok(())
    }

    pub fn bind(&mut self, disk: &DiskInfo, slot: impl Into<String>) {
        let slot = slot.into();
        let now = Utc::now();
        self.bindings.insert(
            disk.stable_key(),
            SlotBinding {
                identity: disk.stable_key(),
                serial: disk.serial.clone(),
                wwn: disk.wwn.clone(),
                slot,
                last_path: disk.path.clone(),
                updated_at: now,
            },
        );
        self.updated_at = Some(now);
    }
}

pub struct SlotResolver {
    pub path: PathBuf,
    pub registry: SlotRegistry,
}

impl SlotResolver {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let registry = SlotRegistry::load(&path)?;
        Ok(Self { path, registry })
    }

    pub fn reconcile(&mut self, disks: &[DiskInfo]) -> Vec<SlotMapping> {
        let mut mappings = Vec::new();
        let mut seen = std::collections::BTreeSet::new();

        for disk in disks {
            let identity = disk.stable_key();
            seen.insert(identity.clone());
            if let Some(binding) = self.registry.bindings.get(&identity) {
                let previous_slot = binding.slot.clone();
                let current_slot = disk.slot.clone();
                let path_changed = binding.last_path != disk.path;
                let slot_changed = current_slot
                    .as_ref()
                    .is_some_and(|slot| slot != &previous_slot);
                let status = if path_changed {
                    MappingStatus::PathChanged
                } else if slot_changed {
                    MappingStatus::SlotChanged
                } else {
                    MappingStatus::Unchanged
                };
                mappings.push(SlotMapping {
                    identity,
                    slot: previous_slot,
                    previous_path: Some(binding.last_path.clone()),
                    current_path: Some(disk.path.clone()),
                    status,
                });
            } else {
                mappings.push(SlotMapping {
                    identity,
                    slot: disk.slot.clone().unwrap_or_else(|| "unassigned".into()),
                    previous_path: None,
                    current_path: Some(disk.path.clone()),
                    status: MappingStatus::New,
                });
            }
        }

        for (identity, binding) in &self.registry.bindings {
            if !seen.contains(identity) {
                mappings.push(SlotMapping {
                    identity: identity.clone(),
                    slot: binding.slot.clone(),
                    previous_path: Some(binding.last_path.clone()),
                    current_path: None,
                    status: MappingStatus::Missing,
                });
            }
        }
        mappings
    }

    pub fn resolve(&self, selector: &str, disks: &[DiskInfo]) -> Result<DiskInfo> {
        let matches: Vec<&DiskInfo> = disks
            .iter()
            .filter(|disk| {
                disk.path == selector
                    || disk.name == selector.trim_start_matches("/dev/")
                    || disk.stable_key() == selector
                    || disk.serial.as_deref() == Some(selector)
                    || disk.wwn.as_deref() == Some(selector)
                    || disk.uuid.as_deref() == Some(selector)
                    || disk.slot.as_deref() == Some(selector)
                    || self
                        .registry
                        .bindings
                        .get(&disk.stable_key())
                        .is_some_and(|binding| binding.slot == selector)
            })
            .collect();
        match matches.as_slice() {
            [disk] => Ok((*disk).clone()),
            [] => Err(RaidError::NotFound(format!(
                "无法解析磁盘选择器: {selector}"
            ))),
            _ => Err(RaidError::Validation(format!(
                "磁盘选择器 {selector} 匹配到多个设备，请使用 UUID、序列号或 WWN"
            ))),
        }
    }

    pub fn bind_and_save(&mut self, disk: &DiskInfo, slot: impl Into<String>) -> Result<()> {
        self.registry.bind(disk, slot);
        self.registry.save(&self.path)
    }

    pub fn apply_reconciliation(&mut self, disks: &[DiskInfo]) -> Result<Vec<SlotMapping>> {
        let mappings = self.reconcile(disks);
        let now = Utc::now();
        for disk in disks {
            if let Some(binding) = self.registry.bindings.get_mut(&disk.stable_key()) {
                binding.last_path = disk.path.clone();
                binding.updated_at = now;
            }
        }
        self.registry.updated_at = Some(now);
        self.registry.save(&self.path)?;
        Ok(mappings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(path: &str, serial: &str, slot: Option<&str>) -> DiskInfo {
        DiskInfo {
            name: path.trim_start_matches("/dev/").into(),
            path: path.into(),
            size_bytes: 1_000_000_000,
            dev_id: None,
            serial: Some(serial.into()),
            wwn: None,
            uuid: None,
            model: Some("test".into()),
            transport: Some("sata".into()),
            by_path: None,
            vendor: None,
            rotational: Some(false),
            removable: false,
            mounted: false,
            member_of: None,
            slot: slot.map(str::to_string),
            partitions: Vec::new(),
            healthy: true,
        }
    }

    #[test]
    fn detects_hotplug_path_change_without_using_path_as_identity() {
        let directory = tempfile::tempdir().unwrap();
        let mut resolver = SlotResolver::new(directory.path().join("slots.json")).unwrap();
        resolver
            .bind_and_save(&disk("/dev/sda", "SERIAL-1", Some("A")), "A")
            .unwrap();
        let moved = disk("/dev/sdc", "SERIAL-1", Some("C"));
        let mappings = resolver.reconcile(&[moved.clone()]);
        assert_eq!(mappings[0].status, MappingStatus::PathChanged);
        assert_eq!(resolver.resolve("A", &[moved]).unwrap().path, "/dev/sdc");
    }

    #[test]
    fn rejects_ambiguous_slot() {
        let directory = tempfile::tempdir().unwrap();
        let resolver = SlotResolver::new(directory.path().join("slots.json")).unwrap();
        let disks = vec![
            disk("/dev/sda", "S1", Some("A")),
            disk("/dev/sdb", "S2", Some("A")),
        ];
        assert!(resolver.resolve("A", &disks).is_err());
    }
}
