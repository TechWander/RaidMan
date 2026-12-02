use crate::error::{RaidError, Result};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Create,
    Assemble,
    Build,
    Manage,
    Grow,
    Examine,
    Detail,
    Query,
    Stop,
    Wait,
    WaitClean,
    Action,
    Incremental,
    Misc,
    ZeroSuperblock,
    Monitor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceOperation {
    pub device: String,
    pub action: Option<String>,
    pub flags: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdCommand {
    pub raw: Vec<String>,
    pub mode: Option<Mode>,
    pub options: BTreeMap<String, Vec<String>>,
    pub flags: BTreeSet<String>,
    pub devices: Vec<String>,
    pub device_flags: BTreeMap<String, BTreeSet<String>>,
    pub device_operations: Vec<DeviceOperation>,
}

impl MdCommand {
    pub fn parse(raw: &[String]) -> Result<Self> {
        let mut mode = None;
        let mut options: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut flags = BTreeSet::new();
        let mut devices = Vec::new();
        let mut device_flags = BTreeMap::new();
        let mut positional_operations = Vec::new();
        let mut pending_member_flags = BTreeSet::new();
        let mut pending_action = None;
        let mut index = 0;

        while index < raw.len() {
            let argument = &raw[index];
            if argument == "--" {
                for device in &raw[index + 1..] {
                    devices.push(device.clone());
                    positional_operations.push((
                        device.clone(),
                        pending_action.clone(),
                        pending_member_flags.clone(),
                    ));
                    if !pending_member_flags.is_empty() {
                        device_flags.insert(device.clone(), pending_member_flags.clone());
                    }
                }
                break;
            }
            if argument.starts_with("--") {
                let (name, inline) = match argument.split_once('=') {
                    Some((name, value)) => (name, Some(value.to_string())),
                    None => (argument.as_str(), None),
                };
                if name == "--auto" {
                    mode = Some(Mode::Assemble);
                    flags.insert("--scan".into());
                    flags.insert("--run".into());
                    if let Some(value) = inline {
                        if !matches!(
                            value.to_ascii_lowercase().as_str(),
                            "yes" | "md" | "mdp" | "part"
                        ) {
                            return Err(RaidError::Usage(format!("不支持的 --auto 模式: {value}")));
                        }
                        options.entry("--auto".into()).or_default().push(value);
                    }
                } else if long_option_takes_value(name) {
                    let value = match inline {
                        Some(value) => value,
                        None => {
                            index += 1;
                            raw.get(index)
                                .cloned()
                                .ok_or_else(|| RaidError::Usage(format!("{name} 缺少参数值")))?
                        }
                    };
                    options.entry(canonical_long(name)).or_default().push(value);
                    if name == "--action" {
                        mode = Some(Mode::Action);
                    }
                } else if let Some(parsed_mode) = mode_from_long(name) {
                    mode = Some(parsed_mode);
                } else {
                    let canonical = canonical_long(name);
                    if !known_long_flag(&canonical) {
                        return Err(RaidError::Usage(format!("未知选项: {name}")));
                    }
                    flags.insert(canonical.clone());
                    update_pending_member_flags(&mut pending_member_flags, &canonical);
                    if is_action_flag(&canonical) {
                        pending_action = Some(canonical.clone());
                        pending_member_flags.clear();
                    } else if canonical == "--readwrite" {
                        pending_action.get_or_insert_with(|| canonical.clone());
                    }
                }
            } else if argument.starts_with('-') && argument.len() > 1 {
                let short = &argument[1..];
                let mut chars = short.char_indices().peekable();
                while let Some((offset, character)) = chars.next() {
                    let name = format!("-{character}");
                    if let Some(parsed_mode) = mode_from_short(character) {
                        mode = Some(parsed_mode);
                    } else if short_option_takes_value(character, mode) {
                        let remainder = &short[offset + character.len_utf8()..];
                        let value = if !remainder.is_empty() {
                            remainder.to_string()
                        } else {
                            index += 1;
                            raw.get(index)
                                .cloned()
                                .ok_or_else(|| RaidError::Usage(format!("{name} 缺少参数值")))?
                        };
                        options
                            .entry(canonical_short(character, mode))
                            .or_default()
                            .push(value);
                        break;
                    } else {
                        let canonical = canonical_short(character, mode);
                        if !known_long_flag(&canonical) {
                            return Err(RaidError::Usage(format!("未知选项: {name}")));
                        }
                        flags.insert(canonical.clone());
                        update_pending_member_flags(&mut pending_member_flags, &canonical);
                        if is_action_flag(&canonical) {
                            pending_action = Some(canonical.clone());
                            pending_member_flags.clear();
                        } else if canonical == "--readwrite" {
                            pending_action.get_or_insert_with(|| canonical.clone());
                        }
                    }
                }
            } else {
                devices.push(argument.clone());
                positional_operations.push((
                    argument.clone(),
                    pending_action.clone(),
                    pending_member_flags.clone(),
                ));
                if !pending_member_flags.is_empty() {
                    device_flags.insert(argument.clone(), pending_member_flags.clone());
                }
            }
            index += 1;
        }

        if mode.is_none()
            && devices.first().is_some()
            && [
                "--add",
                "--add-spare",
                "--remove",
                "--fail",
                "--replace",
                "--re-add",
                "--writemostly",
                "--failfast",
                "--nofailfast",
                "--readonly",
                "--readwrite",
            ]
            .iter()
            .any(|flag| flags.contains(*flag))
        {
            mode = Some(Mode::Manage);
        }

        let mut command = Self {
            raw: raw.to_vec(),
            mode,
            options,
            flags,
            devices,
            device_flags,
            device_operations: Vec::new(),
        };
        let array = command.array().map(str::to_string);
        command.device_operations = positional_operations
            .into_iter()
            .filter(|(device, _, _)| Some(device.as_str()) != array.as_deref())
            .map(|(device, action, flags)| DeviceOperation {
                device,
                action,
                flags,
            })
            .collect();
        Ok(command)
    }

    pub fn option(&self, name: &str) -> Option<&str> {
        self.options
            .get(name)
            .and_then(|values| values.last())
            .map(String::as_str)
    }

    pub fn options(&self, name: &str) -> Vec<&str> {
        self.options
            .get(name)
            .map(|values| values.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    pub fn is_flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    pub fn device_has_flag(&self, device: &str, flag: &str) -> bool {
        self.device_flags
            .get(device)
            .is_some_and(|flags| flags.contains(flag))
    }

    pub fn array(&self) -> Option<&str> {
        if let Some(array) = self.option("--array") {
            return Some(array);
        }
        match self.mode {
            Some(Mode::Assemble) => self
                .devices
                .first()
                .filter(|device| device.trim_start_matches("/dev/").starts_with("md"))
                .map(String::as_str),
            Some(
                Mode::Create
                | Mode::Build
                | Mode::Manage
                | Mode::Grow
                | Mode::Detail
                | Mode::Query
                | Mode::Stop
                | Mode::Wait
                | Mode::WaitClean
                | Mode::Action,
            ) => self.devices.first().map(String::as_str),
            _ => None,
        }
    }

    pub fn member_devices(&self) -> Vec<&str> {
        match self.mode {
            Some(Mode::Create | Mode::Build | Mode::Manage | Mode::Grow) => {
                let array = self.array();
                self.devices
                    .iter()
                    .filter(|device| Some(device.as_str()) != array)
                    .map(String::as_str)
                    .collect()
            }
            Some(Mode::Assemble) => self
                .devices
                .iter()
                .filter(|device| Some(device.as_str()) != self.array())
                .map(String::as_str)
                .collect(),
            Some(Mode::Examine) => self.devices.iter().map(String::as_str).collect(),
            Some(Mode::ZeroSuperblock) => self.devices.iter().map(String::as_str).collect(),
            _ => Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.raw.iter().any(|argument| argument.contains('\0')) {
            return Err(RaidError::Usage("参数不能包含 NUL 字符".into()));
        }
        self.reject_unsupported_options()?;
        match self.mode {
            Some(Mode::Create | Mode::Build) => {
                if self.array().is_none() || self.member_devices().is_empty() {
                    return Err(RaidError::Usage(
                        "创建阵列必须指定阵列设备以及至少一个成员设备".into(),
                    ));
                }
                if self.mode == Some(Mode::Build)
                    && (self.option("--metadata").is_some() || self.option("--bitmap").is_some())
                {
                    return Err(RaidError::Usage(
                        "--build 不支持持久 metadata 或 bitmap".into(),
                    ));
                }
                let level = self.option("--level").unwrap_or("raid1");
                if !matches!(
                    level,
                    "linear"
                        | "raid0"
                        | "0"
                        | "raid1"
                        | "1"
                        | "raid4"
                        | "4"
                        | "raid5"
                        | "5"
                        | "raid6"
                        | "6"
                        | "raid10"
                        | "10"
                        | "multipath"
                        | "mp"
                        | "faulty"
                        | "container"
                ) {
                    return Err(RaidError::Usage(format!("不支持的 RAID 级别: {level}")));
                }
                if let Some(devices) = self.option("--raid-devices") {
                    let count = devices
                        .parse::<usize>()
                        .map_err(|_| RaidError::Usage("--raid-devices 必须为正整数".into()))?;
                    let spares = self
                        .option("--spare-devices")
                        .map(|value| value.parse::<usize>())
                        .transpose()
                        .map_err(|_| RaidError::Usage("--spare-devices 必须为非负整数".into()))?
                        .unwrap_or_default();
                    if count == 0 || count + spares != self.member_devices().len() {
                        return Err(RaidError::Usage(
                            "--raid-devices 加 --spare-devices 必须与成员设备数量一致".into(),
                        ));
                    }
                }
            }
            Some(Mode::Assemble) => {
                if self.devices.is_empty()
                    && self.option("--uuid").is_none()
                    && !self.is_flag("--scan")
                {
                    return Err(RaidError::Usage(
                        "装配阵列需要成员设备、UUID 或 --scan".into(),
                    ));
                }
            }
            Some(Mode::Manage) => {
                if self.array().is_none() {
                    return Err(RaidError::Usage("管理阵列需要指定阵列设备".into()));
                }
                let has_action = [
                    "--add",
                    "--add-spare",
                    "--remove",
                    "--fail",
                    "--replace",
                    "--re-add",
                    "--readonly",
                    "--readwrite",
                    "--zero-superblock",
                    "--writemostly",
                    "--failfast",
                    "--nofailfast",
                ]
                .iter()
                .any(|flag| self.is_flag(flag));
                if !has_action && !self.is_flag("--test") {
                    return Err(RaidError::Usage(
                        "管理操作需要 --add、--remove、--fail、--replace、--re-add 或读写模式"
                            .into(),
                    ));
                }
                let needs_devices = [
                    "--add",
                    "--add-spare",
                    "--remove",
                    "--fail",
                    "--replace",
                    "--re-add",
                    "--zero-superblock",
                    "--writemostly",
                    "--failfast",
                    "--nofailfast",
                ]
                .iter()
                .any(|flag| self.is_flag(flag));
                if needs_devices && self.member_devices().is_empty() {
                    return Err(RaidError::Usage("管理操作需要至少一个成员设备".into()));
                }
                if self.is_flag("--replace") && self.option("--with").is_none() {
                    return Err(RaidError::Usage("--replace 需要 --with".into()));
                }
            }
            Some(Mode::Grow) => {
                if self.array().is_none() {
                    return Err(RaidError::Usage("扩容阵列需要指定阵列设备".into()));
                }
            }
            Some(
                Mode::Examine | Mode::Detail | Mode::Query | Mode::Stop | Mode::ZeroSuperblock,
            ) => {
                if self.array().is_none() && self.devices.is_empty() && !self.is_flag("--scan") {
                    return Err(RaidError::Usage("操作需要指定设备或 --scan".into()));
                }
            }
            _ => {}
        }
        self.validate_mode_options()?;
        Ok(())
    }

    fn reject_unsupported_options(&self) -> Result<()> {
        for option in [
            "--super-minor",
            "--home-host",
            "--prefer",
            "--nodes",
            "--homecluster",
            "--write-behind",
            "--update",
            "--member",
            "--slot",
            "--consistency-policy",
            "--parity",
        ] {
            if self.option(option).is_some() {
                return Err(RaidError::Unsupported(format!(
                    "原生后端暂不支持选项 {option}"
                )));
            }
        }
        // --config 在 monitor 模式取 PROGRAM/MAILADDR/MAILFROM，在 --scan 装配时
        // 取 ARRAY 行 devices= 成员清单；其余模式仍未实现。
        if !matches!(
            self.mode,
            Some(Mode::Monitor) | Some(Mode::Assemble) | Some(Mode::Incremental)
        ) && self.option("--config").is_some()
        {
            return Err(RaidError::Unsupported(
                "原生后端暂不支持选项 --config".into(),
            ));
        }
        for flag in ["--auto-detect", "--detail-platform"] {
            if self.is_flag(flag) {
                return Err(RaidError::Unsupported(format!(
                    "原生后端暂不支持选项 {flag}"
                )));
            }
        }
        Ok(())
    }

    fn validate_mode_options(&self) -> Result<()> {
        let mode = self.mode;
        let allowed = |flag: &str, modes: &[Mode]| {
            self.is_flag(flag) && mode.is_some_and(|current| !modes.contains(&current))
        };
        for (flag, modes) in [
            ("--run", vec![Mode::Create, Mode::Build, Mode::Assemble]),
            (
                "--scan",
                vec![Mode::Assemble, Mode::Examine, Mode::Detail, Mode::Monitor],
            ),
            ("--export", vec![Mode::Examine, Mode::Detail]),
            // --brief 输出 mdadm.conf 的 ARRAY 行；--no-degraded 仅用于 --scan 装配。
            ("--brief", vec![Mode::Examine, Mode::Detail]),
            ("--no-degraded", vec![Mode::Assemble]),
            (
                "--test",
                vec![
                    Mode::Create,
                    Mode::Build,
                    Mode::Assemble,
                    Mode::Manage,
                    Mode::Grow,
                    Mode::Detail,
                    Mode::Monitor,
                ],
            ),
            (
                "--assume-clean",
                vec![Mode::Create, Mode::Build, Mode::Grow],
            ),
            ("--continue", vec![Mode::Grow]),
            (
                "--readonly",
                vec![Mode::Create, Mode::Build, Mode::Assemble, Mode::Manage],
            ),
            ("--readwrite", vec![Mode::Manage]),
            (
                "--writemostly",
                vec![Mode::Create, Mode::Build, Mode::Manage, Mode::Grow],
            ),
            (
                "--failfast",
                vec![Mode::Create, Mode::Build, Mode::Manage, Mode::Grow],
            ),
            ("--nofailfast", vec![Mode::Manage]),
            ("--add", vec![Mode::Manage, Mode::Grow]),
            ("--add-spare", vec![Mode::Manage]),
            ("--remove", vec![Mode::Manage]),
            ("--fail", vec![Mode::Manage]),
            ("--replace", vec![Mode::Manage]),
            ("--re-add", vec![Mode::Manage]),
        ] {
            if allowed(flag, &modes) {
                return Err(RaidError::Usage(format!(
                    "选项 {flag} 不适用于当前操作模式"
                )));
            }
        }
        // --array-size 只在 --grow 下实现为调整阵列呈现容量（写 sysfs array_size）。
        if self.option("--array-size").is_some() && !matches!(mode, Some(Mode::Grow)) {
            return Err(RaidError::Usage(
                "原生后端的 --array-size 仅适用于 --grow 模式".into(),
            ));
        }
        if let Some(bitmap) = self.option("--bitmap") {
            if !matches!(mode, Some(Mode::Create | Mode::Grow)) {
                return Err(RaidError::Usage("--bitmap 仅适用于 create 或 grow".into()));
            }
            if !bitmap.eq_ignore_ascii_case("none") {
                return Err(RaidError::Unsupported(format!(
                    "原生后端暂不支持 --bitmap={bitmap}，仅支持 --bitmap=none"
                )));
            }
        }
        if self.option("--bitmap-chunk").is_some() {
            if !matches!(mode, Some(Mode::Create | Mode::Grow)) {
                return Err(RaidError::Usage(
                    "--bitmap-chunk 仅适用于 create 或 grow".into(),
                ));
            }
            return Err(RaidError::Unsupported(
                "原生后端暂不支持 --bitmap-chunk".into(),
            ));
        }
        Ok(())
    }
}

fn canonical_long(name: &str) -> String {
    match name {
        "--write-mostly" => "--writemostly",
        "--set-faulty" => "--fail",
        other => other,
    }
    .to_string()
}

fn canonical_short(character: char, mode: Option<Mode>) -> String {
    if mode == Some(Mode::Monitor) {
        // monitor 模式的短选项与 create/manage 完全不同（上游 -p/-d/-r/-m/-i/-y/-1/-f/-c）。
        match character {
            'p' => return "--program".to_string(),
            'm' => return "--mail".to_string(),
            'd' => return "--delay".to_string(),
            'r' => return "--increment".to_string(),
            'i' => return "--pid-file".to_string(),
            'y' => return "--syslog".to_string(),
            '1' => return "--oneshot".to_string(),
            'f' => return "--daemonise".to_string(),
            // 上游 O(MONITOR,'c') 是 --config，不是 --chunk
            'c' => return "--config".to_string(),
            _ => {}
        }
    }
    match character {
        'l' => "--level",
        'n' => "--raid-devices",
        'x' => "--spare-devices",
        'c' => "--chunk",
        'p' => "--layout",
        'e' => "--metadata",
        'u' => "--uuid",
        'N' => "--name",
        'a' => "--add",
        'r' => "--remove",
        'f' if mode == Some(Mode::Manage) => "--fail",
        'f' => "--force",
        'R' => "--run",
        's' => "--scan",
        't' => "--test",
        'v' => "--verbose",
        'q' => "--quiet",
        'b' => "--brief",
        'Y' => "--export",
        'o' => "--readonly",
        'w' => "--readwrite",
        'h' => "--help",
        'W' => "--wait",
        'Q' => "--query",
        'S' => "--stop",
        'z' => "--size",
        _ => return format!("-{character}"),
    }
    .to_string()
}

fn known_long_flag(name: &str) -> bool {
    matches!(
        name,
        "--help"
            | "--help-options"
            | "--version"
            | "--verbose"
            | "--quiet"
            | "--brief"
            | "--export"
            | "--force"
            | "--run"
            | "--readonly"
            | "--readwrite"
            | "--scan"
            | "--test"
            | "--auto"
            | "--assume-clean"
            | "--add"
            | "--add-spare"
            | "--remove"
            | "--fail"
            | "--replace"
            | "--re-add"
            | "--writemostly"
            | "--failfast"
            | "--nofailfast"
            | "--continue"
            | "--zero-superblock"
            | "--no-degraded"
            | "--auto-detect"
            | "--detail-platform"
            | "--monitor"
            | "--follow"
            | "--oneshot"
            | "--no-sharing"
            | "--syslog"
            | "--daemonise"
    )
}

fn update_pending_member_flags(flags: &mut BTreeSet<String>, canonical: &str) {
    match canonical {
        "--writemostly" => {
            flags.insert("--writemostly".into());
            flags.remove("--readwrite");
        }
        "--readwrite" => {
            flags.remove("--writemostly");
            flags.insert("--readwrite".into());
        }
        "--failfast" => {
            flags.insert("--failfast".into());
            flags.remove("--nofailfast");
        }
        "--nofailfast" => {
            flags.remove("--failfast");
            flags.insert("--nofailfast".into());
        }
        _ => {}
    }
}

fn is_action_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--add"
            | "--add-spare"
            | "--remove"
            | "--fail"
            | "--replace"
            | "--re-add"
            | "--readonly"
            | "--zero-superblock"
    )
}

fn long_option_takes_value(name: &str) -> bool {
    matches!(
        name,
        "--level"
            | "--raid-devices"
            | "--spare-devices"
            | "--chunk"
            | "--layout"
            | "--metadata"
            | "--uuid"
            | "--super-minor"
            | "--name"
            | "--bitmap"
            | "--array"
            | "--size"
            | "--array-size"
            | "--backup-file"
            | "--data-offset"
            | "--consistency-policy"
            | "--parity"
            | "--home-host"
            | "--prefer"
            | "--nodes"
            | "--homecluster"
            | "--bitmap-chunk"
            | "--write-behind"
            | "--update"
            | "--action"
            | "--member"
            | "--slot"
            | "--with"
            | "--config"
            | "--delay"
            | "--program"
            | "--alert"
            | "--mail"
            | "--increment"
            | "--pid-file"
    )
}

fn short_option_takes_value(character: char, mode: Option<Mode>) -> bool {
    if mode == Some(Mode::Monitor) {
        // 上游 monitor：--program/--mail/--delay/--increment/--pid-file/--config 带值。
        return matches!(character, 'p' | 'm' | 'd' | 'r' | 'i' | 'c');
    }
    matches!(
        character,
        'l' | 'n' | 'x' | 'c' | 'p' | 'e' | 'u' | 'N' | 'z'
    )
}

fn mode_from_long(name: &str) -> Option<Mode> {
    match name {
        "--create" => Some(Mode::Create),
        "--assemble" => Some(Mode::Assemble),
        "--build" => Some(Mode::Build),
        "--manage" => Some(Mode::Manage),
        "--grow" => Some(Mode::Grow),
        "--examine" => Some(Mode::Examine),
        "--detail" => Some(Mode::Detail),
        "--query" => Some(Mode::Query),
        "--stop" => Some(Mode::Stop),
        "--wait" => Some(Mode::Wait),
        "--wait-clean" => Some(Mode::WaitClean),
        "--action" => Some(Mode::Action),
        "--incremental" => Some(Mode::Incremental),
        "--misc" => Some(Mode::Misc),
        "--zero-superblock" => Some(Mode::ZeroSuperblock),
        "--monitor" | "--follow" => Some(Mode::Monitor),
        _ => None,
    }
}

fn mode_from_short(character: char) -> Option<Mode> {
    match character {
        'C' => Some(Mode::Create),
        'A' => Some(Mode::Assemble),
        'B' => Some(Mode::Build),
        'G' => Some(Mode::Grow),
        'E' => Some(Mode::Examine),
        'D' => Some(Mode::Detail),
        'Q' => Some(Mode::Query),
        'W' => Some(Mode::Wait),
        'I' => Some(Mode::Incremental),
        'F' => Some(Mode::Monitor),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(items: &[&str]) -> MdCommand {
        MdCommand::parse(
            &items
                .iter()
                .map(|item| item.to_string())
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn parses_create_aliases_and_devices() {
        let command = parse(&[
            "-C", "/dev/md0", "-l", "raid5", "-n3", "/dev/sda", "/dev/sdb", "/dev/sdc",
        ]);
        assert_eq!(command.mode, Some(Mode::Create));
        assert_eq!(command.array(), Some("/dev/md0"));
        assert_eq!(command.option("--level"), Some("raid5"));
        assert_eq!(command.option("--raid-devices"), Some("3"));
        assert_eq!(command.member_devices().len(), 3);
        command.validate().unwrap();
    }

    #[test]
    fn parses_manage_without_confusing_force() {
        let command = parse(&["--manage", "/dev/md0", "--force", "-f", "-r", "/dev/sdb"]);
        assert_eq!(command.mode, Some(Mode::Manage));
        assert!(command.is_flag("--force"));
        assert!(command.is_flag("--fail"));
        assert!(command.is_flag("--remove"));
        assert_eq!(command.member_devices(), vec!["/dev/sdb"]);
        command.validate().unwrap();
    }

    #[test]
    fn parses_common_aliases_and_rejects_unknown_options() {
        let command = parse(&["--detail", "-s", "-Y", "/dev/md0"]);
        assert!(command.is_flag("--scan"));
        assert!(command.is_flag("--export"));
        assert!(!command.is_flag("--simulate"));
        command.validate().unwrap();

        let error =
            MdCommand::parse(&["--detail".into(), "--not-a-real-option".into()]).unwrap_err();
        assert!(error.to_string().contains("未知选项"));
    }

    #[test]
    fn parses_auto_as_scanning_assembly() {
        let command = parse(&["--auto=md"]);
        assert_eq!(command.mode, Some(Mode::Assemble));
        assert!(command.is_flag("--scan"));
        assert!(command.is_flag("--run"));
        command.validate().unwrap();
    }

    #[test]
    fn tracks_ordered_operations_for_mixed_manage_commands() {
        let command = parse(&[
            "--manage",
            "/dev/md0",
            "--add",
            "--writemostly",
            "/dev/sda",
            "/dev/sdb",
            "--readwrite",
            "/dev/sdc",
            "--fail",
            "/dev/sdd",
            "--remove",
            "/dev/sdd",
        ]);
        assert_eq!(command.device_operations.len(), 5);
        assert_eq!(
            command.device_operations[0].action.as_deref(),
            Some("--add")
        );
        assert!(command.device_operations[0].flags.contains("--writemostly"));
        assert!(command.device_operations[1].flags.contains("--writemostly"));
        assert_eq!(
            command.device_operations[2].action.as_deref(),
            Some("--add")
        );
        assert!(command.device_operations[2].flags.contains("--readwrite"));
        assert!(!command.device_operations[2].flags.contains("--writemostly"));
        assert_eq!(
            command.device_operations[3].action.as_deref(),
            Some("--fail")
        );
        assert_eq!(
            command.device_operations[4].action.as_deref(),
            Some("--remove")
        );
        command.validate().unwrap();
    }

    #[test]
    fn member_flag_order_determines_final_override() {
        let command = parse(&[
            "--manage",
            "/dev/md0",
            "--add",
            "--readwrite",
            "--writemostly",
            "--failfast",
            "--nofailfast",
            "/dev/sda",
        ]);
        let flags = &command.device_operations[0].flags;
        assert!(flags.contains("--writemostly"));
        assert!(!flags.contains("--readwrite"));
        assert!(flags.contains("--nofailfast"));
        assert!(!flags.contains("--failfast"));
    }

    #[test]
    fn tracks_flags_for_subsequent_member_devices() {
        let command = parse(&[
            "--create",
            "/dev/md0",
            "--level=raid1",
            "--writemostly",
            "/dev/sdb",
            "/dev/sdc",
        ]);
        assert!(command.device_has_flag("/dev/sdb", "--writemostly"));
        assert!(command.device_has_flag("/dev/sdc", "--writemostly"));
    }

    #[test]
    fn rejects_known_but_unimplemented_options() {
        let command = parse(&[
            "--create",
            "/dev/md0",
            "--config=/tmp/mdadm.conf",
            "missing",
        ]);
        assert!(command
            .validate()
            .unwrap_err()
            .to_string()
            .contains("暂不支持选项 --config"));
    }

    #[test]
    fn brief_no_degraded_and_array_size_follow_their_modes() {
        // --brief 输出 mdadm.conf 行，仅 detail/examine 可用；-b 是其短选项。
        parse(&["--detail", "--brief", "/dev/md0"])
            .validate()
            .unwrap();
        parse(&["--examine", "-b", "/dev/sda1"]).validate().unwrap();
        parse(&["--detail", "--scan", "--brief"])
            .validate()
            .unwrap();
        // --no-degraded 只约 --scan 装配；--array-size 只约 --grow。
        parse(&["--assemble", "--scan", "--no-degraded"])
            .validate()
            .unwrap();
        parse(&["--grow", "/dev/md0", "--array-size=max"])
            .validate()
            .unwrap();
        // 越界组合仍明确拒绝，不会静默忽略。
        assert!(parse(&["--detail", "--no-degraded", "/dev/md0"])
            .validate()
            .is_err());
        assert!(parse(&["--examine", "--no-degraded", "/dev/sda1"])
            .validate()
            .is_err());
        assert!(parse(&[
            "--create",
            "/dev/md0",
            "--level=1",
            "--raid-devices=2",
            "/dev/sda",
            "/dev/sdb",
            "--array-size=1024"
        ])
        .validate()
        .is_err());
        assert!(parse(&["--detail", "/dev/md0", "--brief"])
            .validate()
            .is_ok());
        // 其它未实现选项保持拒绝。
        assert!(parse(&["--detail", "/dev/md0", "--detail-platform"])
            .validate()
            .is_err());
    }

    #[test]
    fn parses_monitor_mode_and_mode_specific_short_options() {
        let command = parse(&[
            "--monitor",
            "--oneshot",
            "--delay=5",
            "--program=/usr/local/bin/handler",
            "/dev/md127",
        ]);
        assert_eq!(command.mode, Some(Mode::Monitor));
        assert!(command.is_flag("--oneshot"));
        assert_eq!(command.option("--delay"), Some("5"));
        assert_eq!(command.option("--program"), Some("/usr/local/bin/handler"));
        command.validate().unwrap();

        // monitor 模式下 -d/-r/-p/-y/-1/-f 的含义与 create/manage 完全不同。
        let short = parse(&[
            "-F",
            "-1",
            "-d",
            "3",
            "-r",
            "10",
            "-p",
            "/bin/true",
            "-y",
            "-i",
            "/tmp/mon.pid",
            "/dev/md127",
        ]);
        assert_eq!(short.mode, Some(Mode::Monitor));
        assert!(short.is_flag("--oneshot"));
        assert_eq!(short.option("--delay"), Some("3"));
        assert_eq!(short.option("--increment"), Some("10"));
        assert_eq!(short.option("--program"), Some("/bin/true"));
        assert_eq!(short.option("--pid-file"), Some("/tmp/mon.pid"));
        assert!(short.is_flag("--syslog"));
        assert!(!short.is_flag("--daemonise"));
        let background = parse(&["-F", "-f", "-i", "/tmp/mon.pid", "/dev/md127"]);
        assert!(background.is_flag("--daemonise"));
        assert_eq!(background.option("--pid-file"), Some("/tmp/mon.pid"));

        // 上游 monitor 的 -c 是 --config，--no-sharing 关闭 spare 共享。
        let sharing = parse(&["--monitor", "--scan", "--no-sharing", "-c", "/dev/null"]);
        assert!(sharing.is_flag("--no-sharing"));
        assert_eq!(sharing.option("--config"), Some("/dev/null"));
        sharing.validate().unwrap();
        // --assemble --scan 的 --config 现已放行（ARRAY 行 devices= 并入扫描候选）
        let assemble = parse(&["--assemble", "--scan", "--config=/tmp/x.conf"]);
        assemble.validate().unwrap();
        // 其余模式的 --config 仍按未实现拒绝
        let examine = parse(&["--examine", "--scan", "--config=/tmp/x.conf"]);
        assert!(examine
            .validate()
            .unwrap_err()
            .to_string()
            .contains("暂不支持选项 --config"));
        let create_chunk = parse(&[
            "-C", "/dev/md0", "-l", "raid1", "-n", "2", "-c", "4096", "missing", "missing",
        ]);
        assert_eq!(create_chunk.option("--chunk"), Some("4096"));

        // 非 monitor 模式的短选项不受影响。
        let manage = parse(&["--manage", "/dev/md0", "-r", "/dev/sdb"]);
        assert!(manage.is_flag("--remove"));
        let create = parse(&[
            "-C",
            "/dev/md0",
            "-l",
            "raid1",
            "-n2",
            "-p",
            "left-asym",
            "a",
            "b",
        ]);
        assert_eq!(create.option("--layout"), Some("left-asym"));

        let follow = parse(&["--follow", "--scan", "--test"]);
        assert_eq!(follow.mode, Some(Mode::Monitor));
        follow.validate().unwrap();
    }

    #[test]
    fn parses_action_without_treating_value_as_device() {
        let command = parse(&["--action=check", "/dev/md0"]);
        assert_eq!(command.mode, Some(Mode::Action));
        assert_eq!(command.option("--action"), Some("check"));
        assert_eq!(command.array(), Some("/dev/md0"));
    }

    #[test]
    fn supports_spare_devices_in_create_count() {
        let command = parse(&[
            "-C", "/dev/md0", "-l", "raid5", "-n3", "-x1", "missing", "/dev/sda", "/dev/sdb",
            "/dev/sdc",
        ]);
        command.validate().unwrap();
    }

    #[test]
    fn rejects_invalid_raid_device_count() {
        let command = parse(&[
            "--create",
            "/dev/md0",
            "--level=raid1",
            "--raid-devices=3",
            "/dev/sda",
            "/dev/sdb",
        ]);
        assert!(command.validate().is_err());
    }

    #[test]
    fn supports_long_equals_and_misc_flags() {
        let command = parse(&["--detail", "--scan", "--export", "/dev/md0"]);
        assert_eq!(command.mode, Some(Mode::Detail));
        assert!(command.is_flag("--scan"));
        assert!(command.is_flag("--export"));
        command.validate().unwrap();
    }

    #[test]
    fn usage_errors_return_exit_code_two() {
        let unknown =
            MdCommand::parse(&["--detail".into(), "--not-a-real-option".into()]).unwrap_err();
        assert!(matches!(unknown, RaidError::Usage(_)));
        assert_eq!(unknown.exit_code(), 2);

        let missing = MdCommand::parse(&["--create".into(), "/dev/md0".into(), "--level".into()])
            .unwrap_err();
        assert!(matches!(missing, RaidError::Usage(_)));
        assert_eq!(missing.exit_code(), 2);

        let command = parse(&["--detail", "--run", "/dev/md0"]);
        let error = command.validate().unwrap_err();
        assert!(matches!(error, RaidError::Usage(_)));
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn bitmap_none_is_accepted_but_unsupported_bitmaps_are_rejected() {
        let command = parse(&[
            "--create",
            "/dev/md0",
            "--level=raid1",
            "--bitmap=none",
            "/dev/sda",
            "/dev/sdb",
        ]);
        command.validate().unwrap();

        let command = parse(&[
            "--create",
            "/dev/md0",
            "--level=raid1",
            "--bitmap=internal",
            "/dev/sda",
            "/dev/sdb",
        ]);
        let error = command.validate().unwrap_err();
        assert!(matches!(error, RaidError::Unsupported(_)));
        assert_eq!(error.exit_code(), 1);

        let command = parse(&["--grow", "/dev/md0", "--bitmap-chunk=128"]);
        let error = command.validate().unwrap_err();
        assert!(matches!(error, RaidError::Unsupported(_)));
        assert_eq!(error.exit_code(), 1);
    }
}
