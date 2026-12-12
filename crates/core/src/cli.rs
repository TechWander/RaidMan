use crate::backend::CommandOutput;
use crate::error::{RaidError, Result};
use crate::native::{md_open_error, os_error_text};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{FileTypeExt, MetadataExt};

thread_local! {
    /// 上游在 getopt 循环里有些判定只 pr_err 不退出（mdadm.c:337-340 的重复控制器、
    /// mdadm.c:1023-1034 的 --udev-rules 两例），这些行要出现在最终 stderr 最前面，
    /// 所以候选用线程局部缓冲把它们带出 `parse()`。
    static PARSE_NOTES: RefCell<Vec<String>> = RefCell::new(Vec::new());
}

/// 记录一条解析期 pr_err（带 “mdadm: ” 前缀与换行）。
fn note_parse(message: impl Into<String>) {
    PARSE_NOTES.with(|notes| notes.borrow_mut().push(message.into()));
}

/// 取走并清空解析期 pr_err，由 native 后端前置到最终 stderr。
pub fn take_parse_notes() -> Vec<String> {
    PARSE_NOTES.with(|notes| notes.take())
}

/// glibc major()（sysmacros.h 的 64 位 dev_t 布局），等价于上游 stat 后判断
/// MD_MAJOR 时用的 `major(stb.st_rdev)`。
fn dev_major(rdev: u64) -> u32 {
    (((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff)) as u32
}

/// mdadm.c:1369 的 `geteuid()`。本 crate 的单元测试跑在非 root 的开发机上，而大多数
/// 用例要的是“解析完再走一遍后端”，真取 euid 会让它们全部堵在 1366 的门上；所以这里
/// 在 cfg(test) 下固定成 0，门本身的判定由 `MdCommand::permits_non_root()` 的单测、
/// 以及 scripts/cli-compat.sh 的 expect_gate_case（真实二进制、真实身份）覆盖。
fn effective_euid() -> u32 {
    #[cfg(test)]
    {
        0
    }
    #[cfg(not(test))]
    {
        // SAFETY: geteuid() 无参数、不改动任何状态，任意上下文可调。
        unsafe { libc::geteuid() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Create,
    Assemble,
    Build,
    Manage,
    Grow,
    Examine,
    /// 上游 `--examine-badblocks`：只读列出成员盘 v1 超级块里的坏块日志。
    ExamineBadblocks,
    /// 上游 `--examine-bitmap`（`-X`）：只读解析成员盘的 v1/0.90 内部位图或裸位图文件。
    ExamineBitmap,
    Detail,
    Query,
    Stop,
    Wait,
    WaitClean,
    Action,
    Incremental,
    /// 上游 `--auto-detect` 是 maps.c:120 里的第九个模式（mdadm.c:225-226 无条件把
    /// newmode 设成 AUTODETECT），主 switch 里没有任何 `O(AUTODETECT, …)` 分支，所以
    /// 除模式无关选项外一律落进 mdadm.c:1185-1192 的 “not valid in auto-detect mode”。
    AutoDetect,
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
    /// 写在第一个设备名之前的最后一个 misc 动作（mdadm.c:353 设备名继承当时的
    /// devmode、mdadm.c:1529-1557 又按 devlist 是否为空决定分派），native 侧靠它区分
    /// --detail-platform/--kill-subarray/--update-subarray/--udev-rules 与普通的 -R/-o/-w。
    pub misc_action: Option<String>,
    /// mdadm.c:100/1014-1021 的 `dump_directory`：--dump 与 --restore 共用同一个变量，
    /// 第二次赋值在解析期就 exit(2)，所以 native 侧只需拿到最后一个（也是唯一一个）值。
    pub dump_directory: Option<String>,
    /// 与 `devices` 下标对齐：mdadm.c:353 `dv->disposition = devmode`，设备名只继承解析到
    /// 它那一刻的 misc 动作，所以 `--detail @A --dump=DIR @B` 在上游是一台 detail、
    /// 一台 dump。None 表示那台设备入列时还没有任何 misc 动作。
    pub device_misc_actions: Vec<Option<String>>,
    /// mdadm.c:102/1196-1206 的 `print_help`：`-h`/`--help` 记 1、`--help-options` 记 2，
    /// 都在 getopt 循环走完后才按最终模式打印并 exit(0)，所以循环里更晚出现的解析错误
    /// （`--bogus`、模式冲突）会先把它顶掉。
    pub print_help: u8,
    /// mdadm.c:282-290 的 “special case of -c --help”：只在模式还没定时命中，命中就
    /// 立刻 `fputs(Help_config, stdout); exit(0)`，所以候选在循环里当场 break。
    pub config_help: bool,
    /// mdadm.c:124-128 的 `case 'V'`：`fputs(Version, stderr); exit(0)`，同样是当场生效。
    pub show_version: bool,
}

impl MdCommand {
    pub fn parse(raw: &[String]) -> Result<Self> {
        let mut mode = None;
        // mdadm.c:995-1012 的 `devmode`：misc 家族里设备名之前的最后一个动作，候选用它
        // 决定实际分派哪个动作（`--detail --run dev` 走上游的 Manage_run）。
        let mut misc_devmode: Option<MiscDevmode> = None;
        let mut options: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut flags = BTreeSet::new();
        let mut devices = Vec::new();
        let mut device_flags = BTreeMap::new();
        let mut positional_operations = Vec::new();
        let mut pending_member_flags = BTreeSet::new();
        let mut pending_action = None;
        // mdadm.c:54 的 `devmode`：MANAGE/GROW 下只有 -a/-r/-f 那批动作会给后续设备
        // 定下 disposition（mdadm.c:886-933），没定就给第二个设备会报
        // “Must give …”（mdadm.c:337-345）。
        let mut action_devmode = false;
        // mdadm 的 mode 一旦落定就不会再改（mdadm.c:261-281），候选把 --manage 后的
        // --stop 改写成 Mode::Stop 分派，所以单独记住“这一路走的是 MANAGE”，
        // mdadm.c:337-341 的 devmode 门才不会漏。
        let mut manage_locked = false;
        // 第一个设备名之前的最后一个 misc 动作，见 MdCommand::misc_action。
        let mut misc_action: Option<String> = None;
        // 与 devices 下标对齐的 dv->disposition，见 MdCommand::device_misc_actions。
        let mut device_misc_actions: Vec<Option<String>> = Vec::new();
        // 解析到当前位置的最后一个 misc 动作，不管设备名有没有出现过，所以它比
        // misc_action 更能代表“下一台设备会拿到哪个 disposition”。
        let mut current_misc_action: Option<String> = None;
        // mdadm.c:100 的 `dump_directory`：--dump/--restore 共用的那一个目录。
        let mut dump_directory: Option<String> = None;
        // mdadm.c:102 的 print_help，与 mdadm.c:282-290/124 的两个当场退出标志。
        let mut print_help: u8 = 0;
        let mut config_help = false;
        let mut show_version = false;
        // 上游 mdadm 4.3 在确定模式后切换 getopt 短选项表（ReadMe.c 的
        // short_options / short_bitmap_options / short_bitmap_auto_options /
        // short_monitor_options），候选同步切换，避免 `-b internal`、`-a md`、
        // `-d 60 --monitor` 这类上游可用的写法被误判为“未知选项”。
        let mut shorts = ShortTable::Base;
        let mut index = 0;

        while index < raw.len() {
            let argument = &raw[index];
            if argument == "--" {
                // glibc 见到 `--` 就结束取参并把 optind 推到末尾，而 mdadm 的
                // mdadm.c:117 循环是唯一入口、从不读 argv[optind..]，所以后面的
                // 参数全部丢弃（没模式就落到 mdadm.c:1263 的 Usage + exit 2）。
                break;
            }
            if argument.starts_with("--") {
                let (typed, inline) = match argument.split_once('=') {
                    Some((name, value)) => (name, Some(value.to_string())),
                    None => (argument.as_str(), None),
                };
                // glibc 的 has_arg/前缀缩写先于 mdadm 的一切语义判定（mdadm.c:174-177 的
                // `:` 与 `?` 都是 Usage + exit 2），所以先把表内规范名解出来。
                let (option, has_arg, val) = resolve_long_option(typed, argument)?;
                let name = format!("--{option}");
                let inline = if has_arg == 0 {
                    if inline.is_some() {
                        return Err(getopt_error(&format!(
                            "option '{name}' doesn't allow an argument"
                        )));
                    }
                    None
                } else {
                    inline
                };
                // mdadm.c:122-134 的第一个 switch 早于模式判定，命中就 continue/exit，
                // 永远轮不到 “does not set the mode…” 那道门；print_help 是赋值而不是
                // 取大，所以 `--help-options -h` 最终回落成 1（mdadm.c:124-128）。
                if val == "h" {
                    print_help = 1;
                    index += 1;
                    continue;
                }
                if val == "HelpOptions" {
                    print_help = 2;
                    index += 1;
                    continue;
                }
                if val == "V" {
                    show_version = true;
                    break;
                }
                // 上游是一个 getopt_long 单遍循环（mdadm.c:117-135）：getopt 先取走选项值，
                // 然后才轮到模式判定与主 switch，所以缺值报错排在 “not valid in … mode” 之前。
                let value = if has_arg == 1 || (has_arg == 2 && inline.is_some()) {
                    match inline {
                        Some(value) => Some(value),
                        None => {
                            index += 1;
                            Some(raw.get(index).cloned().ok_or_else(|| {
                                getopt_error(&format!("option '{name}' requires an argument"))
                            })?)
                        }
                    }
                } else {
                    None
                };
                // mdadm.c:282-290 的 “special case of -c --help”：它坐在“模式未定”的
                // else 分支里、又排在 mdadm.c:312-318 的报错之前，所以 --config=-h 跟在任何
                // 选项后面都行、但跟在别的 -c 后面就会被前一个 -c 的门挡住。
                if mode.is_none()
                    && matches!(val, "ConfigFile" | "c")
                    && value
                        .as_deref()
                        .is_some_and(|v| v.starts_with("--h") || v.starts_with("-h"))
                {
                    config_help = true;
                    break;
                }
                gate_option(mode, val, &name, false)?;
                let mode_before = mode;
                if let Some(value) = value {
                    validate_option_value(mode_before, val, &value, &ident_state(&options))?;
                    // mdadm.c:1023-1034：两句判定都只 pr_err 不退出，但都不记文件名——
                    // 撞了别的 devmode 时 udev_filename 保持原值，撞了“只给一个规则文件名”
                    // 时第二个值被丢弃。“must be the only option.” 这句由 note_misc_action
                    // 统一打（带值与裸写两条路径共用一处），这里只决定要不要留值。
                    let keep_value = if val == "UdevRules" {
                        if misc_devmode.is_some_and(|previous| !previous.is_udev_rules()) {
                            false
                        } else if options.contains_key("--udev-rules") {
                            note_parse(format!(
                                "mdadm: only specify one udev rule filename. {value} ignored.\n"
                            ));
                            false
                        } else {
                            true
                        }
                    } else {
                        true
                    };
                    if keep_value {
                        options
                            .entry(canonical_long(&name))
                            .or_default()
                            .push(value.clone());
                    }
                    // mdadm.c:1154-1170：--write-journal 的设备是当场插进 devlist 的（末尾
                    // 追加），所以它跟在阵列名之前时会成为 devlist 首项，后续
                    // ident_set_devname()（mdadm.c:1286）校验的就是它。
                    if val == "WriteJournal" {
                        devices.push(value.clone());
                        // 上游给 journal 设备定的是 disposition 'j'（mdadm.c:1162），
                        // 不是 misc 动作，这里只占位保持下标对齐。
                        device_misc_actions.push(None);
                    }
                    // mdadm.c:229-255：Action/Dump/Restore 强制进 MISC，KillSubarray/
                    // UpdateSubarray 只在模式未定时进 MISC，都要走同一套冲突与 devmode 判定。
                    if let Some(next) = value_mode_of(&name) {
                        check_mode_conflict(mode_before, next, &name)?;
                        reject_misc_after_device(mode_before, &devices, next)?;
                        note_misc_action(
                            &mut mode,
                            &mut misc_devmode,
                            &mut misc_action,
                            &mut current_misc_action,
                            &devices,
                            next,
                            &name,
                        )?;
                        // mdadm.c:1014-1021：--dump 与 --restore 共用同一个 dump_directory，
                        // 第二次赋值直接 exit(2)，而且排在 -E 冲突判定之后。
                        if matches!(val, "Dump" | "Restore") {
                            if let Some(previous) = &dump_directory {
                                return Err(RaidError::Command {
                                    code: 2,
                                    stderr: format!(
                                        "mdadm: dump/restore directory specified twice: {previous} and {value}\n"
                                    ),
                                });
                            }
                            dump_directory = Some(value.clone());
                        }
                        shorts = ShortTable::from_mode(mode);
                    }
                } else if mode == Some(Mode::Manage) && matches!(name.as_str(), "--stop" | "--run")
                {
                    // mdadm.c:241-255：-R/-S 只在模式未定时才把模式定成 MISC。模式已经是
                    // MANAGE 时它们是 c.runstop 的两次赋值（mdadm.c:935/945），不改模式，
                    // 所以 `--manage ARRAY --stop` 留在 manage 里走 mdadm.c:1293 的
                    // open_mddev 前置（本机 g70 与上游逐条对拍）。
                    note_manage_runstop(&mut flags, &canonical_long(&name))?;
                } else if let Some(parsed_mode) = mode_from_long(&name) {
                    check_mode_conflict(mode, parsed_mode, &name)?;
                    reject_misc_after_device(mode, &devices, parsed_mode)?;
                    note_misc_action(
                        &mut mode,
                        &mut misc_devmode,
                        &mut misc_action,
                        &mut current_misc_action,
                        &devices,
                        parsed_mode,
                        &name,
                    )?;
                    shorts = ShortTable::from_mode(mode);
                    manage_locked |= mode == Some(Mode::Manage);
                } else {
                    let canonical = canonical_long(&name);
                    if DEVICE_ACTION_VALS.contains(&val) {
                        action_devmode = true;
                        // mdadm.c:190-205：mode 未定时这批动作直接把模式定成 MANAGE
                        // 并切到 short_bitmap_options。
                        if mode.is_none() {
                            mode = Some(Mode::Manage);
                            manage_locked = true;
                            shorts = ShortTable::Bitmap;
                        }
                    }
                    flags.insert(canonical.clone());
                    update_pending_member_flags(&mut pending_member_flags, &canonical);
                    if is_action_flag(&canonical) {
                        // mdadm.c:927-933：--with 只是给下一个设备打 'W' 标记，此时
                        // devmode 必须还是 'R'（即上一个动作是 --replace）。
                        if canonical == "--with" && pending_action.as_deref() != Some("--replace") {
                            return Err(RaidError::Command {
                                code: 2,
                                stderr: "mdadm: --with must follow --replace\n".into(),
                            });
                        }
                        pending_action = Some(canonical.clone());
                        pending_member_flags.clear();
                    } else if canonical == "--readwrite" {
                        pending_action.get_or_insert_with(|| canonical.clone());
                    }
                    // 上游 has_arg=2 的长选项不带值时当标记用：--write-behind 缺省取
                    // DEFAULT_MAX_WRITE_BEHIND=256（mdadm.c:1135）。
                    if canonical == "--write-behind" {
                        options
                            .entry("--write-behind".into())
                            .or_default()
                            .push(DEFAULT_MAX_WRITE_BEHIND.to_string());
                    }
                    // 上游把 manage 动作类选项视同“模式未定时进入 manage”，随之
                    // 把短选项表换到 short_bitmap_options（-b 从此是 --bitmap 带值）。
                    if mode.is_none() && is_manage_trigger(&canonical) {
                        shorts = ShortTable::Bitmap;
                    }
                    // 上游 mdadm.c:241-255：-R/-o/-w 只在模式未定时把模式设成 MISC；模式
                    // 已是 misc 家族时它们仍会走 mdadm.c:995-1012 覆盖 devmode，最终由
                    // mdadm.c:1945-1962 的 Manage_run/Manage_ro 接手。
                    if matches!(canonical.as_str(), "--run" | "--readonly" | "--readwrite")
                        && mode.map_or(true, MdCommand::is_misc_mode)
                    {
                        reject_misc_after_device(mode, &devices, Mode::Misc)?;
                        note_misc_action(
                            &mut mode,
                            &mut misc_devmode,
                            &mut misc_action,
                            &mut current_misc_action,
                            &devices,
                            Mode::Misc,
                            &canonical,
                        )?;
                    }
                    // 上游 mdadm.c:257-259：--no-sharing 属于“强制 MONITOR”那一批，
                    // 模式已定时要报 mode 冲突，没定模式时直接进入 monitor。
                    if canonical == "--no-sharing" {
                        check_mode_conflict(mode, Mode::Monitor, &name)?;
                        mode = Some(Mode::Monitor);
                    }
                }
            } else if argument.starts_with('-') && argument.len() > 1 {
                let short = &argument[1..];
                let mut chars = short.char_indices();
                while let Some((offset, character)) = chars.next() {
                    let name = format!("-{character}");
                    let mode_before = mode;
                    let val = character.to_string();
                    // 四张短选项表（ReadMe.c:84-89）的字母集相同，表外字母在 glibc 就是
                    // “invalid option -- 'x'”，mdadm.c:174-177 接 Usage + exit 2，早于
                    // 下面两道模式门。
                    if !SHORT_LETTERS.contains(character) {
                        return Err(getopt_error(&format!("invalid option -- '{character}'")));
                    }
                    let takes_value = short_option_takes_value(character, shorts);
                    // 上游 mdadm.c:122-134：-h/-V 同在模式无关的第一个 switch 里，
                    // 早于两道模式门；-V 是 exit(0)，所以整个循环当场结束。
                    if character == 'h' {
                        print_help = 1;
                        continue;
                    }
                    if character == 'V' {
                        show_version = true;
                        break;
                    }
                    // mdadm.c:282-317/1185-1192：不带值的短选项在分支开头就能过两道门；
                    // 带值的要等 getopt 取完值再门，否则 `-u`（缺值）的语法错会被顶掉。
                    if !takes_value {
                        gate_option(mode_before, &val, &name, true)?;
                    }
                    // 上游 mdadm.c:197：-f 在模式未定时是 manage 的 set-faulty，
                    // 只有已经确定为其它模式时才是 --force。
                    if character == 'f' && mode.is_none() {
                        mode = Some(Mode::Manage);
                        shorts = ShortTable::Bitmap;
                        manage_locked = true;
                    }
                    // mdadm.c:935-950：MANAGE 模式里的 -R/-S 是 c.runstop，不改模式。
                    if mode == Some(Mode::Manage) && matches!(character, 'S' | 'R') {
                        note_manage_runstop(
                            &mut flags,
                            if character == 'R' { "--run" } else { "--stop" },
                        )?;
                        continue;
                    }
                    // mdadm.c:407-415：-W 只在模式未定或 misc 家族里是 --wait，
                    // create/build/grow/manage 里它是 --writemostly，不能当模式用。
                    let as_wait =
                        character != 'W' || mode_before.map_or(true, MdCommand::is_misc_mode);
                    if let Some(parsed_mode) = mode_from_short(character).filter(|_| as_wait) {
                        check_mode_conflict(mode, parsed_mode, &name)?;
                        reject_misc_after_device(mode, &devices, parsed_mode)?;
                        note_misc_action(
                            &mut mode,
                            &mut misc_devmode,
                            &mut misc_action,
                            &mut current_misc_action,
                            &devices,
                            parsed_mode,
                            &name,
                        )?;
                        shorts = ShortTable::from_mode(mode);
                    } else if takes_value {
                        let remainder = &short[offset + character.len_utf8()..];
                        let value = if !remainder.is_empty() {
                            remainder.to_string()
                        } else {
                            index += 1;
                            // glibc 对短选项缺值是 “option requires an argument -- 'x'”，
                            // 与长选项的语序不同（mdadm.c:174-177 之后一律 Usage + exit 2）。
                            raw.get(index).cloned().ok_or_else(|| {
                                getopt_error(&format!(
                                    "option requires an argument -- '{character}'"
                                ))
                            })?
                        };
                        // mdadm.c:282-290：模式未定时的 -c --help 特例，与长选项同一位置。
                        if mode_before.is_none()
                            && character == 'c'
                            && (value.starts_with("--h") || value.starts_with("-h"))
                        {
                            config_help = true;
                            break;
                        }
                        gate_option(mode_before, &val, &name, true)?;
                        validate_option_value(mode_before, &val, &value, &ident_state(&options))?;
                        options
                            .entry(canonical_short(character, mode, shorts))
                            .or_default()
                            .push(value);
                        break;
                    } else {
                        let canonical = canonical_short(character, mode, shorts);
                        if !known_long_flag(&canonical) {
                            // 四张短选项表里都没有的字母（含 `-b=x` 与 `-Q=x` 里那个 `=`）
                            // 在 glibc 是 “invalid option -- 'x'”。
                            return Err(getopt_error(&format!("invalid option -- '{character}'")));
                        }
                        if DEVICE_ACTION_VALS.contains(&val.as_str()) {
                            action_devmode = true;
                            if mode.is_none() {
                                mode = Some(Mode::Manage);
                                manage_locked = true;
                                shorts = ShortTable::Bitmap;
                            }
                        }
                        flags.insert(canonical.clone());
                        update_pending_member_flags(&mut pending_member_flags, &canonical);
                        if is_action_flag(&canonical) {
                            pending_action = Some(canonical.clone());
                            pending_member_flags.clear();
                        } else if canonical == "--readwrite" {
                            pending_action.get_or_insert_with(|| canonical.clone());
                        }
                        if mode.is_none() && is_manage_trigger(&canonical) {
                            shorts = ShortTable::Bitmap;
                        }
                        if mode.map_or(true, MdCommand::is_misc_mode)
                            && matches!(canonical.as_str(), "--run" | "--readonly" | "--readwrite")
                        {
                            reject_misc_after_device(mode, &devices, Mode::Misc)?;
                            note_misc_action(
                                &mut mode,
                                &mut misc_devmode,
                                &mut misc_action,
                                &mut current_misc_action,
                                &devices,
                                Mode::Misc,
                                &canonical,
                            )?;
                        }
                    }
                }
                // 短选项簇里命中 -V / -c --help 就是当场 exit，外层循环跟着结束。
                if show_version || config_help {
                    break;
                }
            } else {
                // mdadm.c:296-302：模式还没定就出现第二个裸设备名，上游直接拒掉。
                if mode.is_none() && !devices.is_empty() {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!(
                            "mdadm: An option must be given to set the mode before a second device\n       ({argument}) is listed\n"
                        ),
                    });
                }
                // mdadm.c:337-345：设备名之后的动作必须已经给过 disposition。
                if !devices.is_empty() && !action_devmode {
                    if manage_locked {
                        return Err(RaidError::Command {
                            code: 2,
                            stderr: format!(
                                "mdadm: Must give one of -a/-r/-f for subsequent devices at {argument}\n"
                            ),
                        });
                    }
                    if mode == Some(Mode::Grow) {
                        return Err(RaidError::Command {
                            code: 2,
                            stderr: format!(
                                "mdadm: Must give -a/--add for devices to add: {argument}\n"
                            ),
                        });
                    }
                }
                // 上游 mdadm.c:337-340：devmode 已是 DetailPlatform 时，第二个及以后的
                // 裸设备名只报一句就被丢弃（continue），不能进 devlist。
                if !devices.is_empty() && misc_action.as_deref() == Some("--detail-platform") {
                    note_parse(format!(
                        "mdadm: controller may only be specified once. {argument} ignored\n"
                    ));
                } else {
                    devices.push(argument.clone());
                    device_misc_actions.push(current_misc_action.clone());
                    positional_operations.push((
                        argument.clone(),
                        pending_action.clone(),
                        pending_member_flags.clone(),
                    ));
                    if !pending_member_flags.is_empty() {
                        device_flags.insert(argument.clone(), pending_member_flags.clone());
                    }
                }
            }
            index += 1;
        }

        // 上游的三个当场退出口（mdadm.c:282-290 的 -c --help、mdadm.c:124 的 -V、
        // mdadm.c:1196-1206 的 print_help）都排在 mdadm.c:1241-1257 的模式补齐之前，
        // 所以命中后直接返回：`mdadm /dev/md0 -h` 用得上的是 mode==0 的 Help，
        // 而不是后面会被补成 MISC/'Q' 的 Help_misc。
        if print_help != 0 || config_help || show_version {
            return Ok(Self {
                raw: raw.to_vec(),
                mode,
                options,
                flags,
                devices,
                device_misc_actions,
                device_flags,
                device_operations: Vec::new(),
                misc_action,
                dump_directory,
                print_help,
                config_help,
                show_version,
            });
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
            ]
            .iter()
            .any(|flag| flags.contains(*flag))
        {
            mode = Some(Mode::Manage);
        }

        // 上游 {"with", 0, 0, With} 是个标记，替换盘走位置参数（mdadm.c:927-933），
        // 候选内部的 --replace 分支从 option("--with") 取值，这里把位置设备补上并把它
        // 从动作列表里消掉（那个设备是操作数，不是独立动作）。
        if flags.contains("--with") && !options.contains_key("--with") {
            let replacement = positional_operations
                .iter()
                .find(|(_, action, _)| action.as_deref() == Some("--with"))
                .map(|(device, _, _)| device.clone());
            positional_operations.retain(|(_, action, _)| action.as_deref() != Some("--with"));
            if let Some(device) = replacement {
                options.entry("--with".into()).or_default().push(device);
            }
        }

        // 上游 mdadm.c:1257：只给了设备名、没给任何动作时，mode 取 MISC、devmode 取
        // 'Q'，等价于 --query。
        if mode.is_none() && !devices.is_empty() {
            mode = Some(Mode::Query);
        }

        // 上游 mdadm.c 主 switch 的 case 'p'(3391) / 'm'(3389) / 'd'(3385) / 'i'(3392) 只在
        // 首次给值时落变量，后续重复都当场 pr_err "only specify ... <new> ignored." 并保留
        // 原值；候选老实现把后一个值归入同一个 Vec，option() 取 last 会把上游本应 ignored
        // 的那个错当生效值，非 root/无告警出口等分支因此会错错地进入下游。这里在 parse
        // 收尾时截断到首值并补上 parse 期告警，保证行为与上游一致。
        for (key, template) in [
            (
                "--program",
                "mdadm: only specify one alter program. {value} ignored.\n",
            ),
            (
                "--mail",
                "mdadm: only specify one mailaddress. {value} ignored.\n",
            ),
            (
                "--delay",
                "mdadm: only specify delay once. {value} ignored.\n",
            ),
            (
                "--pid-file",
                "mdadm: only specify one pid file. {value} ignored.\n",
            ),
        ] {
            if let Some(values) = options.get_mut(key) {
                if values.len() > 1 {
                    for extra in values.split_off(1) {
                        note_parse(template.replace("{value}", &extra));
                    }
                }
            }
        }

        let mut command = Self {
            raw: raw.to_vec(),
            mode,
            options,
            flags,
            devices,
            device_misc_actions,
            device_flags,
            device_operations: Vec::new(),
            misc_action,
            dump_directory,
            print_help,
            config_help,
            show_version,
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
                | Mode::Action
                | Mode::Misc,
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
            Some(Mode::Examine | Mode::ExamineBadblocks | Mode::ExamineBitmap) => {
                self.devices.iter().map(String::as_str).collect()
            }
            Some(Mode::ZeroSuperblock) => self.devices.iter().map(String::as_str).collect(),
            _ => Vec::new(),
        }
    }

    /// mdadm.c:1277-1285：MANAGE/BUILD/CREATE/GROW 以及不带 --scan 的 ASSEMBLE 只要一个
    /// 设备都没给（`devs_found < 1`）就是这句 exit(2)，与它是不是 md 设备无关。
    fn require_md_device(&self) -> Result<()> {
        if !self.devices.is_empty() {
            return Ok(());
        }
        if self.mode == Some(Mode::Assemble) && self.is_flag("--scan") {
            return Ok(());
        }
        Err(RaidError::Command {
            code: 2,
            stderr: "mdadm: an md device must be given in this mode\n".into(),
        })
    }

    /// config.c:209-256（由 mdadm.c:1286 在 MANAGE/BUILD/CREATE/GROW 与不带 --scan 的
    /// ASSEMBLE 里调用，早于模式内的 -n/level 核对）：第一个设备名要过
    /// ident_set_devname()，失败是 exit(1)。`/dev/md<N>`、`/dev/md_d<N>`（parse_num 后
    /// N<=127）直接放行；其余剥掉 `/dev/md/`、`/dev/md_` 前缀后按 POSIX 字符集（字母数
    /// 字加 `-_.`、不得以 `-` 开头）与 MD_NAME_MAX=32 检查。“Not POSIX compatible” 打印
    /// 剥前缀后的名字，“Invalid length” 打印原始 devname。
    fn validate_devname(&self) -> Result<()> {
        let Some(devname) = self.devices.first() else {
            return Ok(());
        };
        if devname.eq_ignore_ascii_case("<ignore>") {
            return Err(devname_error(
                devname,
                "Special keyword is invalid in this context",
            ));
        }
        if Self::is_md_numbered(devname, "/dev/md") || Self::is_md_numbered(devname, "/dev/md_d") {
            return Ok(());
        }
        let name = devname
            .strip_prefix("/dev/md/")
            .or_else(|| devname.strip_prefix("/dev/md_"))
            .unwrap_or(devname);
        if !Self::is_posix_name(name) {
            return Err(devname_error(name, "Not POSIX compatible"));
        }
        // util.c 里的两次 is_string_lq()：NAME_MAX=255 已由字符集检查覆盖，这里只
        // 关心 MD_NAME_MAX=32（含结尾 NUL，所以合法长度是 1..=32）。
        if name.is_empty() || name.len() > 32 {
            return Err(devname_error(devname, "Invalid length"));
        }
        Ok(())
    }

    /// util.c:982-998 is_devname_numbered()：前缀后必须是纯数字、至少一位且 <=127。
    pub(crate) fn is_md_numbered(devname: &str, prefix: &str) -> bool {
        let Some(digits) = devname.strip_prefix(prefix) else {
            return false;
        };
        !digits.is_empty()
            && digits.chars().all(|character| character.is_ascii_digit())
            && digits.parse::<u32>().is_ok_and(|value| value <= 127)
    }

    /// lib.c:482-500 is_name_posix_compatible()：只允许字母、数字与 `-_.`，且不得以
    /// `-` 开头（空串不算 POSIX 兼容，因为 strnlen 必须 > 0）。
    pub(crate) fn is_posix_name(name: &str) -> bool {
        !name.is_empty()
            && !name.starts_with('-')
            && name.len() < 255
            && name.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
            })
    }

    pub fn validate(&self) -> Result<()> {
        if self.raw.iter().any(|argument| argument.contains('\0')) {
            return Err(RaidError::Usage("参数不能包含 NUL 字符".into()));
        }
        // 上游把“在 getopt 循环里就地校验”的语法检查都排在模式分派之前
        // （mdadm.c:485-512/546-572/985-994），候选的等价检查也必须先于“暂不支持”
        // 判定，否则 `--create -k ppl --level=bogus` 会先报后端限制。
        self.validate_size_options()?;
        // mdadm.c:1072-1075：--backup-file 的重复赋值发生在 getopt 循环里（只有
        // ASSEMBLE/GROW 能走到这一支），比模式分派与后面的兼性门都早。
        self.validate_backup_file_repeat()?;
        self.validate_level()?;
        self.validate_layout()?;
        self.validate_action()?;
        self.validate_shape_checks()?;
        // mdadm.c:1278-1290 的 ident_set_devname/“an md device must be given” 在模式
        // 分派之前，所以我们自己的“后端未实现”判定不能抢在它前面。
        self.validate_md_device_identity()?;
        self.validate_cluster_checks()?;
        self.reject_unsupported_options()?;
        // 位图取值、--delay 这类检查在上游发生在 getopt 循环里（mdadm.c:1091-1160），
        // 而 CREATE/BUILD 的 -n/级别门在模式分派里（mdadm.c:1476/1521），所以前者必须
        // 排在下面的 match 之前；VM g36 实测两句的先后。
        self.validate_mode_options()?;
        // mdadm.c:1366-1371 的 euid 门排在 getopt 循环与集群/backup-file 各门之后、
        // 模式 switch 之前，所以上面这些纯语法检查仍然先于它出来。
        self.validate_super_user(effective_euid())?;
        match self.mode {
            Some(Mode::Create | Mode::Build) => {
                // 上游 mdadm.c:1476/1521：CREATE/BUILD 都在进 Build()/Create() 前先查
                // -n，没给就是这句 exit(1)（语法本身在解析期已由 validate_option_value
                // 的 "n" 分支管掉）。
                if self.option("--raid-devices").is_none() {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: "mdadm: no raid-devices specified.\n".into(),
                    });
                }
                // mdadm.c:1481-1488：BUILD 的 internal/clustered 门排在 -n 之后、
                // Build() 的级别检查（Build.c:53）之前，VM g36 实测两句的先后。
                if self.mode == Some(Mode::Build)
                    && matches!(
                        self.options("--bitmap").last().copied(),
                        Some("internal") | Some("clustered")
                    )
                {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr:
                            "mdadm: 'internal' and 'clustered' bitmaps not supported with --build\n"
                                .into(),
                    });
                }
                // 上游的级别检查在 Build.c:53/Create.c:537，紧跟在 -n 之后、
                // 设备数量核对之前，两句都是 exit(1)。
                if self.option("--level").is_none() {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: if self.mode == Some(Mode::Create) {
                            "mdadm: a RAID level is needed to create an array.\n".into()
                        } else {
                            "mdadm: a RAID level is needed to Build an array.\n".into()
                        },
                    });
                }
                let count = self
                    .option("--raid-devices")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_default();
                let spares = self
                    .option("--spare-devices")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_default();
                // Create.c:541-551 的三道级别/盘数门排在设备数量核对（Create.c:596-604）
                // 之前，所以 `-l6 -n3` 只列一块盘时报的是盘数而不是 “haven't given
                // enough devices”；`-l5 -n2` 上游根本不拒（Create.c:548 只查 `raiddisks < 2`），
                // 候选原先自造的“raid5 至少需要 3 个活动设备”把 VM g224 L16 那一例
                //（raid5/2/parity-last → raid1）整族挡在建阵阶段。BUILD 不走这里：
                // Build.c:53-117 只有级别与 “-n 恰好等于列出的设备数” 两道门。
                if self.mode == Some(Mode::Create) {
                    let level = level_number(self.option("--level").unwrap_or_default());
                    if level == 6 {
                        if count < 4 {
                            return Err(RaidError::Command {
                                code: 1,
                                stderr: "mdadm: at least 4 raid-devices needed for level 6\n"
                                    .into(),
                            });
                        }
                        if count > 256 {
                            return Err(RaidError::Command {
                                code: 1,
                                stderr:
                                    "mdadm: no more than 256 raid-devices supported for level 6\n"
                                        .into(),
                            });
                        }
                    }
                    if level >= 4 && count < 2 {
                        return Err(RaidError::Command {
                            code: 1,
                            stderr: format!(
                                "mdadm: at least 2 raid-devices needed for level {level}\n"
                            ),
                        });
                    }
                    // Create.c:552-555：level <= 0 的所有形态（raid0/linear/multipath/
                    // faulty/container，mdadm.h:1908-1912 给的都是非正数）都不接受备盘，
                    // 这句仍排在设备数量核对（Create.c:596-604）之前。
                    if level <= 0 && spares > 0 {
                        return Err(RaidError::Command {
                            code: 1,
                            stderr: "mdadm: This level does not support spare devices\n".into(),
                        });
                    }
                }
                let listed = self.member_devices().len();
                if self.mode == Some(Mode::Build) {
                    // Build.c:67：BUILD 只接受 -n 恰好等于列出的设备数（missing 占位
                    // 已在上面计入）。
                    if count != listed {
                        return Err(RaidError::Command {
                            code: 1,
                            stderr: format!(
                                "mdadm: requested {count} devices in array but listed {listed}\n"
                            ),
                        });
                    }
                } else if listed > count + spares {
                    // Create.c:599/601：先报“列多了”，再报“给少了”，都是 exit(1)。
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: format!(
                            "mdadm: You have listed more devices ({listed}) than are in the array({})!\n",
                            count + spares
                        ),
                    });
                } else if listed < count + spares {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: "mdadm: You haven't given enough devices (real or missing) to create this array\n".into(),
                    });
                }
                if self.mode == Some(Mode::Create) {
                    // Create.c:615-623：raid10 的 near×far 必须装得进 -n。默认布局
                    //（util.c:422-441 的 0x102，near=2×far=1）只在 -n<2 时越界，而那种
                    // 情形已被上面的 Create.c:548 挡掉，所以未给 --layout 时不必查。
                    // 布局数值按 util.c:402-421 的 parse_layout_10：nN=0x100+N、
                    // fN=1+(N<<8)、oN=0x10000+(N<<8)+1，取 (layout&255)*((layout>>8)&255)。
                    let level = level_number(self.option("--level").unwrap_or_default());
                    if level == 10 {
                        if let Some(copies) = self
                            .option("--layout")
                            .and_then(|value| raid10_layout_copies(value))
                        {
                            if copies > count {
                                return Err(RaidError::Command {
                                    code: 1,
                                    stderr: format!(
                                        "mdadm: that layout requires at least {copies} devices\n"
                                    ),
                                });
                            }
                        }
                    }
                }
            }
            Some(Mode::Assemble) => {}
            Some(Mode::Manage) => {
                // 上游 mdadm.c:1396-1411：MANAGE 入口先 open_mddev()（候选在 native 侧），
                // 然后 readonly/subdevs/run/stop 任一命中才动手，全都没给就是静默
                // exit(0)，所以这里既不能要求“必须有动作”也不能要求“必须有成员盘”。
            }
            Some(Mode::Grow) => {}
            Some(mode) if Self::is_misc_mode(mode) => {
                // 上游 mdadm.c:1529-1557：misc 家族没给设备时，只有 -E --scan
                // （conf_get_devs）、-D/--wait-clean/-S 的 --scan 和 --udev-rules 能继续，
                // 其余一律 “No devices given.” 退 2；-E 连 --scan 都没有时是
                // “No devices to examine”（mdadm.c:1530-1534）。
                if mode == Mode::Examine {
                    if self.devices.is_empty() && !self.is_flag("--scan") {
                        return Err(RaidError::Command {
                            code: 2,
                            stderr: "mdadm: No devices to examine\n".into(),
                        });
                    }
                } else if self.devices.is_empty()
                    && !(matches!(mode, Mode::Detail | Mode::Stop | Mode::WaitClean)
                        && self.is_flag("--scan"))
                    && !matches!(
                        self.misc_action.as_deref(),
                        Some("--detail-platform") | Some("--udev-rules")
                    )
                {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: "mdadm: No devices given.\n".into(),
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn reject_unsupported_options(&self) -> Result<()> {
        // “未实现”只能拦住真正被分派的那个动作：写在设备名之后的 misc 动作会被前一个
        // 动作盖掉（mdadm.c:353/1529-1557），而模式内的错误（如 --consistency-policy
        // 在 grow 下靠后的设备打开失败）也比候选的限制更早。
        let mut blocked: Vec<&str> = Vec::new();
        // --nodes 不再需要候选级拦截：模式门由 OPTION_VALIDITY 按 mdadm.c:612-614 的
        // O(ASSEMBLE|GROW|CREATE, Nodes) 给出解析期文案，CREATE 与 GROW 又都卡死在
        // validate_cluster_checks 的集群门（GROW 拿不到 --home-cluster，mdadm.c:621-622
        // 只认领 CREATE/ASSEMBLE；CREATE 的 clustered 位图在 mdadm.c:1381 退 dlm），
        // 唯一能走到执行期的 ASSEMBLE 已经接上 Assemble.c:698 的 NodeNumUpdate。
        // --update 的模式门与语法（mdadm.c:723-780）都在 validate_update 里，候选现在
        // 能落地 ASSEMBLE 模式的 1.x 取值（Assemble.c:649-740 + super1.c:1184-1616），
        // 以及 MANAGE --re-add 的四值白名单 devicesize/bbl/no-bbl/force-no-bbl
        //（mdadm.c:768-786 + Manage.c:642-678 + super1.c:1366-1427/1484-1495）。
        // MISC 的 --subarray 未接，继续拦住；validate_update 已按模式与取值筛过一遍。
        if self.option("--update").is_some()
            && !matches!(self.mode, Some(Mode::Assemble | Mode::Manage))
        {
            blocked.push("--update");
        }
        // --path 只有一个消费端：mdadm.c:1682 把它交给 IncrementalRemove()，
        // 由 policy_save_path()（policy.c:746-768）写 /run/mdadm/failed-slots 饼干；
        // 不带 --fail 时上游连提都不提。两条都已在 native 落地（g151 Q5）。
        if self.option("--consistency-policy").is_some() && self.mode == Some(Mode::Create) {
            blocked.push("--consistency-policy");
        }
        if self.option("--write-journal").is_some() {
            blocked.push("--write-journal");
        }
        // --config 是上游的全局选项（MISC=0，manage 家族也算 MISC）：值交给
        // config.c:866-870 set_conffile()，BUILD/GROW/AUTODETECT 没有这个选项，已由模式
        // 选项表按 “unrecognised option” 拦下。
        for flag in ["--sparc2.2", "--add-journal", "--write-zeroes"] {
            if self.is_flag(flag) {
                blocked.push(flag);
            }
        }
        if let Some(option) = blocked.first() {
            return Err(RaidError::Unsupported(format!(
                "原生后端暂不支持选项 {option}"
            )));
        }
        Ok(())
    }

    /// mdadm.c:1154-1160/1208-1256 的收尾检查：--write-journal 只认第一个、必须配
    /// 4/5/6 级，CREATE 的 consistency policy 还要查级别、位图与 journal 的组合。
    /// s.level 的初值是 UnSet（mdadm.h:605，65534），所以“没写 --level”不会落进
    /// `s.level <= 0` 那一句（VM 实测 `--create -k ppl /dev/md9` 直接报 PPL）。
    fn validate_shape_checks(&self) -> Result<()> {
        let journals = self.options("--write-journal");
        // mdadm.c:1155-1160：重复的 --write-journal 先打两句再忽略，不退出。
        let mut prefix = String::new();
        if journals.len() > 1 {
            prefix = format!(
                "mdadm: Please specify only one journal device for the array.\nmdadm: Ignoring --write-journal {}...\n",
                journals[journals.len() - 1]
            );
        }
        let level = self
            .option("--level")
            .map(level_number)
            .unwrap_or(UNSET_LEVEL);
        let policy = self.option("--consistency-policy");
        if !journals.is_empty() {
            if !(4..=6).contains(&level) {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "{prefix}mdadm: --write-journal is only supported for RAID level 4/5/6.\n"
                    ),
                });
            }
            if let Some(policy) = policy.filter(|value| *value != "journal") {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: --write-journal is not supported with consistency policy: {policy}\n"
                    ),
                });
            }
        }
        // mdadm.c:1221-1249：只有 CREATE 会检查 policy 与级别/位图的搭配。
        if self.mode == Some(Mode::Create) {
            if let Some(policy) = policy {
                let bitmaps = self.options("--bitmap");
                let bitmap = bitmaps.last().copied();
                let has_bitmap = bitmap.is_some_and(|value| value != "none");
                if level <= 0 {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!(
                            "mdadm: --consistency-policy not meaningful with level {}.\n",
                            level_name(level)
                        ),
                    });
                }
                if policy == "journal" && journals.is_empty() {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!(
                            "mdadm: --write-journal is required for consistency policy: {policy}\n"
                        ),
                    });
                }
                if policy == "ppl" && level != 5 {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr:
                            "mdadm: PPL consistency policy is only supported for RAID level 5.\n"
                                .into(),
                    });
                }
                if policy == "bitmap" && !has_bitmap {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!(
                            "mdadm: --bitmap is required for consistency policy: {policy}\n"
                        ),
                    });
                }
                if has_bitmap && !matches!(policy, "bitmap" | "journal") {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!(
                            "mdadm: --bitmap is not compatible with consistency policy: {policy}\n"
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// mdadm.c:1278-1290：MANAGE/BUILD/CREATE/GROW 与不带 --scan 的 ASSEMBLE 在进模式
    /// 分派前先过 “an md device must be given” 与 ident_set_devname()，先于候选自己的
    /// “后端未实现”判定，也先于 CREATE 的 `no raid-devices specified`（mdadm.c:1521）。
    fn validate_md_device_identity(&self) -> Result<()> {
        let needs_ident = matches!(
            self.mode,
            Some(Mode::Create | Mode::Build | Mode::Manage | Mode::Grow)
        ) || (self.mode == Some(Mode::Assemble) && !self.is_flag("--scan"));
        if !needs_ident {
            return Ok(());
        }
        self.require_md_device()?;
        self.validate_devname()?;
        // mdadm.c:1288-1291：super_minor 在解析期被 `-m dev` 写成 -2（int），与 --auto
        // 的 autof 标记互斥，两句都在进模式分支之前，exit(2)。
        if self
            .option("--super-minor")
            .is_some_and(|value| value == "dev")
            && self.option("--auto").is_some()
        {
            return Err(RaidError::Command {
                code: 2,
                stderr: "mdadm: --super-minor=dev is incompatible with --auto\n".into(),
            });
        }
        self.validate_devname_exists()?;
        // mdadm.c:1320-1327 的 “'1' is an unusual number of drives” 门排在 devname 的
        // stat() 之后、模式 switch 之前；MANAGE/GROW 的 open_mddev()（mdadm.c:1293）却更
        // 早，所以 GROW 由 native::grow() 在 md_open_error() 之后补这一步。
        if matches!(self.mode, Some(Mode::Create | Mode::Build)) {
            self.reject_unusual_drives()?;
        }
        Ok(())
    }

    /// mdadm.c:1320-1327：`-n 1` 且没给 --force、级别又不是 faulty 时，三行文案 exit(2)。
    /// `-n` 的语法在解析期已经过 validate_option_value 的 "n" 分支，这里只需比数值。
    pub fn reject_unusual_drives(&self) -> Result<()> {
        if self.option("--raid-devices").and_then(parse_num) != Some(1) {
            return Ok(());
        }
        if self.is_flag("--force") {
            return Ok(());
        }
        if self.option("--level").map(str::to_ascii_lowercase) == Some("faulty".into()) {
            return Ok(());
        }
        Err(RaidError::Command {
            code: 2,
            stderr: "mdadm: '1' is an unusual number of drives for an array, so it is probably\n     a mistake.  If you really mean it you will need to specify --force before\n     setting the number of drives.\n".into(),
        })
    }

    /// mdadm.c:1304-1317：CREATE/BUILD/ASSEMBLE（非 --scan）走 `else` 分支，对
    /// ident.devname 做一次 stat()：给了 `--super-minor=dev` 而设备不存在，或者设备
    /// 存在但不是 md 块设备，都是 pr_err+exit(1)。MANAGE/GROW 走上面的 open_mddev()，
    /// 文案是 mdopen.c:459 的 “%s does not appear to be an md device”，不在这里。
    fn validate_devname_exists(&self) -> Result<()> {
        if !matches!(self.mode, Some(Mode::Create | Mode::Build | Mode::Assemble)) {
            return Ok(());
        }
        let Some(devname) = self.devices.first() else {
            return Ok(());
        };
        let metadata = match std::fs::metadata(devname) {
            Ok(metadata) => metadata,
            Err(_) => {
                // super_minor == -2（`dev`）时上游要靠这个 stat 拿到 minor。
                if self
                    .option("--super-minor")
                    .is_some_and(|value| value == "dev")
                {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: format!(
                            "mdadm: --super-minor=dev given, and listed device {devname} doesn't exist.\n"
                        ),
                    });
                }
                return Ok(());
            }
        };
        // util.c:stat_is_md_dev() == S_ISBLK(st_mode) && major(st_rdev) == MD_MAJOR(9)。
        if !metadata.file_type().is_block_device() || dev_major(metadata.rdev()) != 9 {
            return Err(RaidError::Command {
                code: 1,
                stderr: format!("mdadm: device {devname} exists but is not an md array.\n"),
            });
        }
        Ok(())
    }

    /// mdadm.c:1070-1077 的 `case O(ASSEMBLE, BackupFile)/case O(GROW, BackupFile)`：
    /// 第二个 --backup-file 在 getopt 循环里就被拒（exit 2），后面那个取值原样进
    /// “rejecting %s”。其它模式的 --backup-file 先被 :option ... not valid in X mode
    /// 拦下（mdadm.c:1182），所以这一支只在 ASSEMBLE/GROW 里跑。
    fn validate_backup_file_repeat(&self) -> Result<()> {
        if !matches!(self.mode, Some(Mode::Assemble | Mode::Grow)) {
            return Ok(());
        }
        let values = self.options("--backup-file");
        if let Some(second) = values.get(1) {
            return Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: backup file already specified, rejecting {second}\n"),
            });
        }
        Ok(())
    }

    /// mdadm.c:1366-1371：只有 MISC 的 `--examine`（devmode=='E'）和 MONITOR 的
    /// `spare_sharing == 0`（`-1/--oneshot` 或 `--no-sharing` 才能满足）允许非 root 走到
    /// 分派，其余一律 “must be super-user to perform this action” 退 1。这道门排在
    /// devname（MANAGE/GROW 的 open_mddev 就在里面）、`'1' is an unusual number of drives`
    /// 与集群/backup-file 各门之后、模式 switch 之前，所以纯语法的拦截仍然先于它出来。
    fn validate_super_user(&self, euid: u32) -> Result<()> {
        if euid == 0 || self.permits_non_root() {
            return Ok(());
        }
        // mdadm.c:1293-1296：MANAGE/GROW 在同一个 devname 块里就 open_mddev()，打不开直接
        // exit(1)，比 1366 的门更早（VM g67 普通用户轮实测：`--grow /dev/md4
        // --bitmap=internal` 上游给 “error opening /dev/md4: No such file or directory”）。
        // 放在只有非 root 才会走到的分支里，root 下仍然由 native 的同名检查报同一句：
        // 上游的 :option --update not valid in grow mode（mdadm.c:1185-1192）在 getopt 循环
        // 里，比 1293 更早，所以这道 open 不能下移到 validate() 的更前面。
        if matches!(self.mode, Some(Mode::Manage | Mode::Grow)) {
            if let Some(devname) = self.devices.first() {
                if let Some(error) = md_open_error(std::path::Path::new(devname)) {
                    return Err(error);
                }
            }
        }
        Err(RaidError::Command {
            code: 1,
            stderr: "mdadm: must be super-user to perform this action\n".into(),
        })
    }

    /// 上游那两支豁免（mdadm.c:1366-1367）：`mode == MISC && devmode == 'E'` 在候选里
    /// 就是 Mode::Examine（-E/--examine/--sparse 共用同一个 devmode），`mode == MONITOR
    /// && spare_sharing == 0` 只能由 -1/--oneshot（mdadm.c:869-871）或 --no-sharing
    ///（mdadm.c:880-881）达成。VM g67 普通用户轮实测：-X/--examine-badblocks 也在这道门
    /// 后面（devmode 不是 'E'），只有纯 --examine 能过。
    pub fn permits_non_root(&self) -> bool {
        match self.mode {
            Some(Mode::Examine) => true,
            Some(Mode::Monitor) => self.is_flag("--oneshot") || self.is_flag("--no-sharing"),
            _ => false,
        }
    }

    /// mdadm.c:1366-1371 的 super-user 门是否会在本命令上进模式前把非 root 拦下。
    /// `native_dispatch` 里的 `--scan` 前置门（mdadm.c:1458-1466）必须排在它之后，
    /// 所以非 root 的 `--assemble --scan --update=...` 要先报 “must be super-user”
    /// 而不是 “--update not meaningful with a --scan assembly.”（VM g177 两侧实测：
    /// root 两侧都是 scan 门那一句，非 root 上游报 super-user）。
    pub(crate) fn super_user_denied(&self) -> bool {
        effective_euid() != 0 && !self.permits_non_root()
    }

    /// mdadm.c:1345-1392 的集群门，紧跟在 devname 之后。非集群主机上
    /// conf_get_homecluster() 与 get_cluster_name() 都会失败，只能报集群名那一句；
    /// 只有 CREATE 会在其后拿 dlm 锁（util.c:137 的 dlm_funs_ready()）。
    fn validate_cluster_checks(&self) -> Result<()> {
        // mdadm.c:1107-1115：--bitmap=clustered 在没显式 --nodes 时把 c.nodes 兜到 4，
        // 所以它和 --nodes 一样会撞上 “拿不到集群名”。ASSEMBLE 的 -b 走另一个
        // case（mdadm.c:1047），不改 nodes。
        let clustered =
            self.option("--bitmap") == Some("clustered") && self.mode != Some(Mode::Assemble);
        // MANAGE/GROW 的 open_mddev()（mdadm.c:1293-1296）排在 1346 的集群门之前，
        // 所以 `--grow /dev/md9 --nodes=4` 在上游先报“打不开”，不会先到集群名；
        // 没带集群选项时这里直接放行，同样的文案由 native.rs 的 md_open_error 给出。
        if (self.option("--nodes").is_some() || clustered)
            && matches!(self.mode, Some(Mode::Manage | Mode::Grow))
        {
            if let Some(devname) = self.devices.first() {
                if let Err(error) = std::fs::metadata(devname) {
                    return Err(RaidError::Command {
                        code: 1,
                        stderr: format!(
                            "mdadm: error opening {devname}: {}\n",
                            os_error_text(&error)
                        ),
                    });
                }
            }
        }
        if self.option("--homecluster").is_none() && (self.option("--nodes").is_some() || clustered)
        {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: The md can't get cluster name\n".into(),
            });
        }
        // mdadm.c:1356-1359：--update=nodes 必须同时给 --nodes。
        if self.option("--update") == Some("nodes") && self.option("--nodes").is_none() {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: Please specify nodes number with --nodes\n".into(),
            });
        }
        // mdadm.c:1380-1385：CREATE + clustered 位图先取 dlm 锁，本构建没链接
        // libdlm → util.c:138 这句后 exit(1)，比 mode switch 里的级别门更早。
        if self.mode == Some(Mode::Create) && clustered {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: Something wrong with dlm library\n".into(),
            });
        }
        // mdadm.c:1482-1488 的 BUILD internal/clustered 门在模式 switch 里、-n 门之后，
        // 已经下移到 validate() 的 Create|Build 分支；这里不能再抢先报它。
        // mdadm.c:1496-1502：CREATE 下 --nodes 只能配 --bitmap=clustered。
        if self.mode == Some(Mode::Create) && self.option("--nodes").is_some() && !clustered {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: --nodes argument only compatible with --bitmap=clustered\n".into(),
            });
        }
        Ok(())
    }

    /// `--level` 的取值照上游 maps.c:88 pers[] 表逐字接受，语法与 BUILD 限制都在
    /// mdadm.c:485-512 的同一个 case 里：先报重复赋值、再报非法级别、最后才是
    /// `--build` 的级别白名单，三句都用原始 optarg 文本且 exit(2)。
    fn validate_level(&self) -> Result<()> {
        let mode = self.mode.unwrap_or(Mode::Misc);
        if !matches!(mode, Mode::Create | Mode::Build | Mode::Grow) {
            return Ok(());
        }
        let values = self.options("--level");
        if values.len() > 1 {
            return Err(RaidError::Command {
                code: 2,
                stderr: format!(
                    "mdadm: raid level may only be set once.  Second value is {}.\n",
                    values[1]
                ),
            });
        }
        let Some(level) = self.option("--level") else {
            return Ok(());
        };
        // maps.c:89-107：stripe/mirror 是 raid0/raid1 的别名，旧实现漏了；
        // err/error 属于 faultmap 而非 pers，`--level=err` 上游同样判非法。
        if !matches!(
            level,
            "linear"
                | "raid0"
                | "0"
                | "stripe"
                | "raid1"
                | "1"
                | "mirror"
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
            return Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: invalid raid level: {level}\n"),
            });
        }
        // mdadm.c:498-505：BUILD 只能免超级块地拼出 0/linear/1/multipath/faulty/10。
        if mode == Mode::Build
            && !matches!(
                level,
                "0" | "raid0"
                    | "stripe"
                    | "linear"
                    | "1"
                    | "raid1"
                    | "mirror"
                    | "multipath"
                    | "mp"
                    | "faulty"
                    | "10"
                    | "raid10"
            )
        {
            return Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: Raid level {level} not permitted with --build.\n"),
            });
        }
        // mdadm.c:506-510：反过来的次序（-x 在前、--level 在后）一进门就被挡，文案带的是
        // 原始 optarg（不是数字），与“-x 在后”那一句（mdadm.c:636，带数字）不同形。上游
        // 看的是 `s.sparedisks > 0`，即只有先前那枚 -x 令牌解析成非零才算；又因为 -x 只在
        // CREATE 有 case（ReadMe.c:136-137 两个拼写都是 val 'x'，mdadm.c:629 只挂
        // O(CREATE,'x')），level 令牌先于 -x 时这里才能命中，否则在解析期已经被
        // validate_option_value 的 "x" 分支拦下。
        let spare_precedes_level = matches!(
            (
                first_option_index(&self.raw, &["--spare-devices", "--spare-disks"], 'x'),
                first_option_index(&self.raw, &["--level"], 'l'),
            ),
            (Some(spare), Some(level)) if spare < level
        );
        if spare_precedes_level
            && mode == Mode::Create
            && self
                .option("--spare-devices")
                .and_then(parse_num)
                .is_some_and(|count| count > 0)
            && matches!(level_number(level), 0 | -1)
        {
            return Err(RaidError::Command {
                code: 2,
                stderr: format!(
                    "mdadm: raid level {level} is incompatible with spare-devices setting.\n"
                ),
            });
        }
        Ok(())
    }

    /// mdadm.c:507-579 的 --layout/--parity/-p 解析期门：CREATE/BUILD 按 s.level 查表，
    /// GROW 只把值存进 layout_str（mdadm.c:513-522，取值留给 Grow.c），但重复赋值在
    /// 四个模式里都是 exit(2)。VM g39 实测 `--build --level=faulty --layout=bogus`
    /// 退 2 而不是 1，所以这一整套必须排在模式 switch 的 -n 门之前。
    fn validate_layout(&self) -> Result<()> {
        let Some(mode) = self.mode else {
            return Ok(());
        };
        if !matches!(mode, Mode::Create | Mode::Build | Mode::Grow) {
            return Ok(());
        }
        let values = self.options("--layout");
        if values.len() > 1 {
            return Err(RaidError::Command {
                code: 2,
                stderr: format!(
                    "mdadm: layout may only be sent once.  Second value was {}\n",
                    values[1]
                ),
            });
        }
        if mode == Mode::Grow {
            return Ok(());
        }
        let Some(layout) = values.first() else {
            return Ok(());
        };
        // 上游是在 getopt 循环里查表的，“level 还没解析” 取决于参数先后而不是
        // --level 有没有出现过（`--layout=far --level=1` 同样退 2）。
        let level_position = first_option_index(&self.raw, &["--level"], 'l');
        let layout_position = first_option_index(&self.raw, &["--layout", "--parity"], 'p');
        let level_given_first = match (level_position, layout_position) {
            (Some(level), Some(layout)) => level < layout,
            (Some(_), None) => true,
            _ => false,
        };
        if !level_given_first {
            return Err(RaidError::Command {
                code: 2,
                stderr: "mdadm: raid level must be given before layout.\n".into(),
            });
        }
        let level = self
            .option("--level")
            .map(level_number)
            .unwrap_or(UNSET_LEVEL);
        // map_name() 用的是 strcmp，取值大小写敏感，这里不能顺手做归一。
        match level {
            0 => {
                if !matches!(*layout, "original" | "alternate" | "1" | "2" | "dangerous") {
                    return Err(layout_not_understood(layout, "raid0"));
                }
            }
            5 => {
                if !R5_LAYOUTS.contains(layout) {
                    return Err(layout_not_understood(layout, "raid5"));
                }
            }
            6 => {
                if !R6_LAYOUTS.contains(layout) {
                    return Err(layout_not_understood(layout, "raid6"));
                }
            }
            // util.c:402-420 parse_layout_10：只有 n/f/o 加 1..=200 的数字，
            // near/far/offset 这些全名上游一律拒绝。
            10 => {
                if !raid10_layout_valid(layout) {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!(
                            "mdadm: layout for raid10 must be 'nNN', 'oNN' or 'fNN' where NN is a number, not {layout}\n"
                        ),
                    });
                }
            }
            LEVEL_FAULTY => {
                if !faulty_layout_valid(layout) {
                    return Err(layout_not_understood(layout, "faulty"));
                }
            }
            _ => {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: layout not meaningful for {} arrays.\n",
                        level_name(level)
                    ),
                });
            }
        }
        Ok(())
    }

    /// maps.c:171 update_options[] 的合法拼写（num 升序，跳过不在表里的
    /// UOPT_SUBARRAY_ONLY=6），前 5 个即 `--update-subarray` 可用的全部取值。
    const UPDATE_OPTIONS: &'static [&'static str] = &[
        "name",
        "ppl",
        "no-ppl",
        "bitmap",
        "no-bitmap",
        "sparc2.2",
        "super-minor",
        "summaries",
        "resync",
        "uuid",
        "homehost",
        "home-cluster",
        "nodes",
        "devicesize",
        "bbl",
        "no-bbl",
        "force-no-bbl",
        "metadata",
        "revert-reshape",
        "layout-original",
        "layout-alternate",
        "layout-unspecified",
        "byteorder",
    ];

    /// ReadMe.c:666 fprint_update_options()：行首一个制表符、每 5 个换行，收尾是 “\r”
    /// 而不是换行，照抄否则 --update=? 的输出与上游逐字节对不上。
    fn format_update_options(subarray_only: bool) -> String {
        let names = if subarray_only {
            &Self::UPDATE_OPTIONS[..5]
        } else {
            Self::UPDATE_OPTIONS
        };
        let mut text = String::from(if subarray_only {
            "Valid --update options for update-subarray are:\n\t"
        } else {
            "Valid --update options are:\n\t"
        });
        for (index, name) in names.iter().enumerate() {
            text.push_str(&format!("'{name}', "));
            if (index + 1) % 5 == 0 {
                text.push_str("\n\t");
            }
        }
        if names.len() % 5 != 0 {
            text.push('\n');
        }
        text.push('\r');
        text
    }

    /// 对齐上游 mdadm.c:757 的 `case 'U': if (... == UOPT_BYTEORDER && c.metadata)`：
    /// `c.metadata` 只在 getopt 单遍循环里 `--metadata`/`-e` 令牌已先于本条 `--update`
    /// 令牌被解析时才非零，所以这条互斥是 argv 顺序相关的——`-e 1.2 --update=byteorder`
    /// 报错、`--update=byteorder -e 1.2` 放行（VM g177 两侧实测：前者都 rc=2 逐字一致，
    /// 后者上游退 1 继续装配）。返回是否存在严格早于 `--update` 令牌的 `--metadata` 令牌。
    fn metadata_precedes_update(&self) -> bool {
        match (
            first_option_index(&self.raw, &["--metadata"], 'e'),
            first_option_index(&self.raw, &["--update"], 'U'),
        ) {
            (Some(metadata), Some(update)) => metadata < update,
            _ => false,
        }
    }

    /// mdadm.c:723-786 的 -U 语法。上游顺序是：模式判定（其余模式在 mdadm.c:1182 以
    /// “:option --update not valid in <mode> mode” exit 2）→ 重复赋值 → misc 模式必须有
    /// --subarray → map_name → invalid/help → byteorder 不得与 --metadata 同用。Manage 的
    /// -U 是另一个 case：只允许配 --re-add（退 1），且只认 devicesize/bbl/no-bbl/force-no-bbl。
    /// 返回 Ok(Some(output)) 表示 `--update=help|?`：清单走 stdout、退出码 0。
    pub fn validate_update(&self) -> Result<Option<CommandOutput>> {
        let values = self.options("--update");
        if values.is_empty() {
            return Ok(None);
        }
        let mode = self.mode.unwrap_or(Mode::Misc);
        // 上游的 -U 只有 O(ASSEMBLE,'U')/O(MISC,'U')/O(MANAGE,'U') 三个分支；
        // --zero-superblock（KillOpt）不带模式，所以它跟 -U 同用时走 MISC 那一句。
        let manage = mode == Mode::Manage;
        if !matches!(mode, Mode::Assemble | Mode::Manage) && !Self::is_misc_mode(mode) {
            return Err(RaidError::Command {
                code: 2,
                stderr: format!(
                    "mdadm: :option --update not valid in {} mode\n",
                    mode_label(mode)
                ),
            });
        }
        // mdadm.c:740：--update-subarray 把可用值裁到前 5 个，报错文案里的 option 名也跟着变。
        let subarray = self.option("--update-subarray").is_some();
        let addon = if subarray {
            "update-subarray option"
        } else {
            "update option"
        };
        if manage && !self.is_flag("--re-add") {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: --update in Manage mode only allowed with --re-add.\n".into(),
            });
        }
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: Can only update one aspect of superblock, both {} and {value} given.\n",
                        values[0]
                    ),
                });
            }
            if Self::is_misc_mode(mode) && !subarray && self.option("--kill-subarray").is_none() {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: "mdadm: Only subarrays can be updated in misc mode\n".into(),
                });
            }
            let known = Self::UPDATE_OPTIONS
                .iter()
                .position(|name| name == value)
                .filter(|position| !subarray || *position < 5);
            if manage {
                // mdadm.c:772-785：Manage 的 -U 没有 invalid 清单分支，越白名单就是那句固定文案。
                if !matches!(*value, "devicesize" | "bbl" | "no-bbl" | "force-no-bbl") {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: "mdadm: only 'devicesize', 'bbl', 'no-bbl', and 'force-no-bbl' can be updated with --re-add\n".into(),
                    });
                }
                continue;
            }
            match *value {
                "help" | "?" => {
                    return Ok(Some(CommandOutput {
                        stdout: Self::format_update_options(subarray),
                        stderr: String::new(),
                        exit_code: 0,
                    }))
                }
                _ if known.is_some() => {
                    // mdadm.c:757-761：--update=byteorder 与“已在 argv 里先出现的” --metadata
                    // 互斥。上游是在 case 'U' 处读 `c.metadata`，而 c.metadata 只有在 `-e`/`--metadata`
                    // 令牌先于本条 `-U` 被 getopt 解析时才置位，故按 argv 顺序判定（见
                    // metadata_precedes_update 与 g177 两侧实测）。
                    if *value == "byteorder" && self.metadata_precedes_update() {
                        return Err(RaidError::Command {
                            code: 2,
                            stderr: "mdadm: must not set metadata type with --update=byteorder.\n"
                                .into(),
                        });
                    }
                }
                _ => {
                    // mdadm.c:752-756：先给一句不带换行的 pr_err，再接清单，最后 exit 2。
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!(
                            "mdadm: '--update={value}' is invalid {addon}. {}",
                            Self::format_update_options(subarray)
                        ),
                    });
                }
            }
        }
        Ok(None)
    }

    /// 上游 mdadm.c:238-262 把 -D/-E/-X/-Q/-R/-S/-o/-w/-W/--wait-clean/--action/--dump/
    /// --restore/--update-subarray 等都归到 MISC 模式，候选把这些拆成了独立 Mode。
    pub fn is_misc_mode(mode: Mode) -> bool {
        matches!(
            mode,
            Mode::Misc
                | Mode::Detail
                | Mode::Examine
                | Mode::ExamineBadblocks
                | Mode::ExamineBitmap
                | Mode::Query
                | Mode::Stop
                | Mode::Wait
                | Mode::WaitClean
                | Mode::Action
                | Mode::ZeroSuperblock
        )
    }

    /// 上游只有 `devmode == 'E'` 时才把整条 devlist 交给 Examine()（mdadm.c:1541），
    /// 其余 misc 动作一律走 misc_list()（mdadm.c:1879-1967）按 `dv->disposition`
    /// 逐台分派。候选的独立 Mode 执行函数只取 `command.array()`（第一台），所以
    /// 这一批多设备时必须先拆开（VM g36/g38/g39 实测 `-D @A @B`、`--query @A @B`、
    /// `-S @A @B` 都是逐台输出）。
    pub fn is_per_device_misc_mode(mode: Mode) -> bool {
        matches!(
            mode,
            Mode::Detail
                | Mode::Query
                | Mode::Stop
                | Mode::Wait
                | Mode::WaitClean
                | Mode::Action
                | Mode::ZeroSuperblock
        )
    }

    /// mdadm.c:982-996 的 --action：只有 MISC 模式认领，取值必须是 idle/frozen/check/repair，
    /// 重复赋值与非法取值都在解析期 exit 2，早于任何设备访问。
    fn validate_action(&self) -> Result<()> {
        let values = self.options("--action");
        if values.is_empty() {
            return Ok(());
        }
        if !Self::is_misc_mode(self.mode.unwrap_or(Mode::Misc)) {
            return Err(RaidError::Command {
                code: 2,
                stderr: "mdadm: :option --action not valid in this mode\n".into(),
            });
        }
        if values.len() > 1 {
            return Err(RaidError::Command {
                code: 2,
                stderr: "mdadm: Only one --action can be specified\n".into(),
            });
        }
        if !matches!(
            *values.first().unwrap(),
            "idle" | "frozen" | "check" | "repair"
        ) {
            return Err(RaidError::Command {
                code: 2,
                stderr: "mdadm: action must be one of idle, frozen, check, repair\n".into(),
            });
        }
        Ok(())
    }

    /// 数值选项的取值校验照上游：mdadm.c:371-482 在 getopt 循环里就调 util.c:351
    /// parse_size()，非法值直接 exit(2)，早于任何设备访问与模式分发。只在上游认领该
    /// 选项的模式里校验（上游 switch 用 O(mode,opt)，其它模式走到 default 分支）；重复
    /// 赋值的那句 pr_err 也在同一个 case 里，所以同样受模式门控。
    fn validate_size_options(&self) -> Result<()> {
        let mode = self.mode.unwrap_or(Mode::Misc);
        let claims = |modes: &[Mode]| modes.contains(&mode);
        // mdadm.c:434/451/470 与 374：重复赋值先报 “may only be specified once”（
        // --data-offset 那句上游漏了 ed，是 “specified one”，原样保留）。
        let reject_repeat = |name: &str, label: &str| -> Result<()> {
            let values = self.options(name);
            if values.len() > 1 {
                let word = if name == "--data-offset" {
                    "one"
                } else {
                    "once"
                };
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: {label} may only be specified {word}. Second value is {}.\n",
                        values[1]
                    ),
                });
            }
            Ok(())
        };
        // mdadm.c:431-450：--size 只被 CREATE/BUILD/GROW 认领，“max” 是 strcmp 严格
        // 比较的哨兵（大写 MAX 仍然走 parse_size 判非法），其余取值折半前不得小于 8 扇区。
        if claims(&[Mode::Create, Mode::Build, Mode::Grow]) {
            reject_repeat("--size", "size")?;
            if let Some(value) = self.option("--size") {
                if value != "max" && !parse_size_sectors(value).is_some_and(|sectors| sectors >= 8)
                {
                    return Err(invalid_size_error("size", value));
                }
            }
        }
        // mdadm.c:371-387：--chunk/-c 还要 ≥8 扇区且是偶数扇区（“s.chunk & 1”）；2 的幂不在
        // 解析阶段查，由内核在 RUN_ARRAY 阶段拒绝（Create.c:1299/Build.c:187）。
        if claims(&[Mode::Create, Mode::Build, Mode::Grow]) {
            reject_repeat("--chunk", "chunk/rounding")?;
            if let Some(value) = self.option("--chunk") {
                if !parse_size_sectors(value)
                    .is_some_and(|sectors| sectors >= 8 && sectors & 1 == 0)
                {
                    return Err(invalid_size_error("chunk/rounding value", value));
                }
            }
        }
        // mdadm.c:451-465：--array-size 仅 GROW，除 INVALID_SECTORS 还拒 0，没有扇区下限。
        if claims(&[Mode::Grow]) {
            reject_repeat("--array-size", "array-size")?;
            if let Some(value) = self.option("--array-size") {
                if value != "max" && !parse_size_sectors(value).is_some_and(|sectors| sectors != 0)
                {
                    return Err(invalid_size_error("array size", value));
                }
            }
        }
        // mdadm.c:466-481：--data-offset 仅 CREATE/GROW，“variable” 只在 mode == CREATE
        // 时被认，GROW 下会落到 parse_size 判非法（VM 实测拒绝）。
        if claims(&[Mode::Create, Mode::Grow]) {
            reject_repeat("--data-offset", "data-offset")?;
            if let Some(value) = self.option("--data-offset") {
                if matches!(mode, Mode::Create) && value == "variable" {
                    return Ok(());
                }
                if parse_size_sectors(value).is_none() {
                    return Err(invalid_size_error("data-offset", value));
                }
            }
        }
        Ok(())
    }

    /// 位图相关选项的校验时机与文案照上游：mdadm.c:1047-1146 在参数解析阶段就把非法取值
    /// 以 exit(2) 结束（重复设置、非 internal/none/clustered/路径、chunk 非 2 的幂、
    /// write-behind 越界），mdadm.c:1469-1525 再在 dispatch 里给 “write-behind 需要位图”
    /// 与 “--build 不支持 internal/clustered”，这两条是 rv=1 而不是用法错误。
    fn validate_bitmap_options(&self) -> Result<()> {
        let mode = self.mode;
        // 上游 -b/--bitmap 只被 BUILD/CREATE/GROW/ASSEMBLE 四个模式认领
        let bitmaps = self.options("--bitmap");
        if bitmaps.len() > 1 {
            return Err(RaidError::Command {
                code: 2,
                stderr: format!(
                    "mdadm: bitmap cannot be set twice. Second value: {}.\n",
                    bitmaps[1]
                ),
            });
        }
        if let Some(bitmap) = bitmaps.first() {
            if !matches!(
                mode,
                Some(Mode::Create | Mode::Build | Mode::Grow | Mode::Assemble)
            ) {
                return Err(self.option_not_valid("--bitmap"));
            }
            // 上游把 ASSEMBLE 的 -b/--bitmap 放在解析阶段单独处理（mdadm.c:1047）：
            // internal/clustered 只给一句提示，其它值一律当文件路径去 open，所以
            // 装配模式不能套用下面“必须是 internal/none 或带 / 的名字”的校验。
            if matches!(mode, Some(Mode::Assemble)) {
                return Ok(());
            }
            // 上游 mdadm.c:1096 用 strcmp 严格比较，大写拼写会被当成文件名（没有
            // “/” 就在同一处退 2），这里不能顺手做大小写归一。
            let known = matches!(*bitmap, "internal" | "none" | "clustered");
            if !known && !bitmap.contains('/') {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: bitmap file must contain a '/', or be 'internal', or be 'clustered', or 'none'\n       not '{bitmap}'\n"
                    ),
                });
            }
            // mdadm.c:1481-1488 的 BUILD internal/clustered 门在模式 switch 里，已移到
            // validate() 的 -n 门之后；这里只能继续把 --bitmap-chunk 等解析期检查走完。
            // clustered 位图的两条后续文案（集群名门与 BUILD 的 internal/clustered
            // 提示）都排在 mdadm.c:1346 之后，交给 validate_cluster_checks()；这里不能
            // 抢先报 “后端不支持”，否则 --build --bitmap=clustered 会先撞位图文案。
            if *bitmap == "clustered" {
                return Ok(());
            }
        }
        if let Some(chunks) = self.options("--bitmap-chunk").first().copied() {
            if !matches!(mode, Some(Mode::Create | Mode::Build | Mode::Grow)) {
                return Err(self.option_not_valid("--bitmap-chunk"));
            }
            // mdadm.c:1121-1133：parse_size 缺省 KiB（结果是扇区数），必须非 0 且是 2 的幂
            let sectors = match parse_size_sectors(chunks) {
                Some(sectors) if sectors != 0 && sectors & (sectors - 1) == 0 => sectors,
                _ => {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!("mdadm: invalid bitmap chunksize: {chunks}\n"),
                    })
                }
            };
            if sectors > u64::from(u32::MAX / 512) {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!("mdadm: invalid bitmap chunksize: {chunks}\n"),
                });
            }
        }
        if let Some(values) = self.options.get("--write-behind") {
            if !matches!(mode, Some(Mode::Create | Mode::Build | Mode::Grow)) {
                return Err(self.option_not_valid("--write-behind"));
            }
            let last = values.last().map(String::as_str).unwrap_or_default();
            // 裸 --write-behind 在解析阶段已经补成 DEFAULT_MAX_WRITE_BEHIND=256
            if last.parse::<i32>().is_err()
                || (last.parse::<i32>().unwrap_or(-1)) < 0
                || last.parse::<i32>().unwrap_or(0) > 16383
            {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: Invalid value for maximum outstanding write-behind writes: {last}.\n\tMust be between 0 and 16383.\n"
                    ),
                });
            }
        }
        // mdadm.c:1471/1516：write-behind 必须先有位图（这里的判定早于 Create.c 的自动启用）
        if !self.options("--write-behind").is_empty() && bitmaps.is_empty() {
            return Err(RaidError::Command {
                code: 1,
                stderr: "mdadm: write-behind mode requires a bitmap.\n".into(),
            });
        }
        Ok(())
    }

    /// 上游 map_num_s(modes, mode)（maps.c:111）+ mdadm.c:1185-1192：模式已定但本模式
    /// 没有对应的 `O(MODE,opt)` 分支时的统一文案。长选项带一个前导冒号
    /// （`pr_err(":option --%s not valid in %s mode\n")`），短选项是 `option -%c`，
    /// 两者都是退出码 2。
    fn option_not_valid(&self, canonical: &str) -> RaidError {
        let typed = self.typed_option(canonical);
        let option = if typed.starts_with("--") {
            format!(":option {typed}")
        } else {
            format!("option {typed}")
        };
        RaidError::Command {
            code: 2,
            stderr: format!(
                "mdadm: {option} not valid in {} mode\n",
                mode_label(self.mode.unwrap_or(Mode::Misc))
            ),
        }
    }

    /// 用户实际写下的拼写：优先原样长选项（含 `--x=y`），其次回落到 ReadMe.c:91-230
    /// 里等价的短选项字母，都没有就用规范名。
    fn typed_option(&self, canonical: &str) -> String {
        if self
            .raw
            .iter()
            .any(|argument| argument == canonical || argument.starts_with(&format!("{canonical}=")))
        {
            return canonical.to_string();
        }
        if let Some(character) = short_equivalent(canonical) {
            if self.raw.iter().any(|argument| {
                argument.starts_with('-')
                    && !argument.starts_with("--")
                    && argument.contains(character)
            }) {
                return format!("-{character}");
            }
        }
        canonical.to_string()
    }

    /// 选项归属性已经由解析期的 gate_option()（mdadm.c:282-317/1185-1192）按上游
    /// 184 条 `case O(MODE,val)` 逐条判定，这里只剩下与模式无关的两件事：
    /// 位图取值与 --delay 的数值。
    fn validate_mode_options(&self) -> Result<()> {
        self.validate_bitmap_options()?;
        // --delay（-d）在上游同时属于 monitor 与 create/build/grow（mdadm.c:847-857）：
        // 前者是监控轮询间隔，后者是位图回写间隔（没给时取 DEFAULT_BITMAP_DELAY=5）。
        if let Some(value) = self.option("--delay") {
            // 上游 parse_num 只接受十进制正整数，且 <1 直接判非法
            let number = value.parse::<i32>();
            if !matches!(number, Ok(number) if number >= 1) {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!("mdadm: invalid delay: {value}\n"),
                });
            }
        }
        Ok(())
    }
}

/// mdadm.h DEFAULT_MAX_WRITE_BEHIND：裸用 --write-behind 时的缺省并发数。
const DEFAULT_MAX_WRITE_BEHIND: u32 = 256;

/// 上游 util.c:351 parse_size()：strtoll(base=10) 取十进制数字，可跟一个单位字符
/// K/M/G/T（大写）或 s，无后缀按 KiB，结果以扇区计；数字不大于 0、单位字符之后还有
/// 残留都是 INVALID_SECTORS（返回 None）。strtoll 会跳过前导空白，所以 “ 16384” 合法
/// 而 “16384 ” 非法；小写 k/m/g/t 与 kb/sec 这类多字母后缀上游也不认。
pub(crate) fn parse_size_sectors(value: &str) -> Option<u64> {
    let text = value.strip_prefix('+').unwrap_or(value.trim_start());
    let split = text
        .char_indices()
        .find(|(_, character)| !character.is_ascii_digit())
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(split);
    let number = number.parse::<u64>().ok()?;
    if number == 0 {
        return None;
    }
    let multiplier = match suffix {
        "" | "K" => 2,
        "M" => 2 * 1024,
        "G" => 2 * 1024 * 1024,
        "T" => 2 * 1024 * 1024 * 1024,
        "s" => 1,
        _ => return None,
    };
    number.checked_mul(multiplier)
}

/// mdadm.c 里 parse_size 失败的五句文案只差选项名，都是 pr_err + exit(2)。
pub(crate) fn invalid_size_error(label: &str, value: &str) -> RaidError {
    RaidError::Command {
        code: 2,
        stderr: format!("mdadm: invalid {label}: {value}\n"),
    }
}

/// ReadMe.c:91-230 的 long_options[]：`(名字, has_arg, val)`。has_arg 0/1/2 = 不接受值/
/// 必须带值/可选值；val 用上游的符号名（共用同一个 val 的拼写在 glibc 里视为同一个
/// 选项，所以 `--raid` 不是歧义、`--home` 才是）。表序必须与上游一致：glibc 前缀
/// 匹配取第一个命中，歧义提示也按表序列出候选（VM 实测 `--d`、`--fa`、`--exa`、
/// `--home`、`--bitm` 五条输出验证了下面的顺序）。
const LONG_OPTIONS: &[(&str, u8, &str)] = &[
    ("manage", 0, "ManageOpt"),
    ("misc", 0, "MiscOpt"),
    ("assemble", 0, "A"),
    ("build", 0, "B"),
    ("create", 0, "C"),
    ("detail", 0, "D"),
    ("examine", 0, "E"),
    ("follow", 0, "F"),
    ("grow", 0, "G"),
    ("incremental", 0, "I"),
    ("zero-superblock", 0, "KillOpt"),
    ("query", 0, "Q"),
    ("examine-bitmap", 0, "X"),
    ("auto-detect", 0, "AutoDetect"),
    ("detail-platform", 0, "DetailPlatform"),
    ("kill-subarray", 1, "KillSubarray"),
    ("update-subarray", 1, "UpdateSubarray"),
    ("udev-rules", 2, "UdevRules"),
    ("offroot", 0, "OffRootOpt"),
    ("examine-badblocks", 0, "ExamineBB"),
    ("dump", 1, "Dump"),
    ("restore", 1, "Restore"),
    ("monitor", 0, "F"),
    ("help", 0, "h"),
    ("help-options", 0, "HelpOptions"),
    ("version", 0, "V"),
    ("verbose", 0, "v"),
    ("quiet", 0, "q"),
    ("chunk", 1, "ChunkSize"),
    ("rounding", 1, "ChunkSize"),
    ("level", 1, "l"),
    ("parity", 1, "Layout"),
    ("layout", 1, "Layout"),
    ("raid-disks", 1, "n"),
    ("raid-devices", 1, "n"),
    ("spare-disks", 1, "x"),
    ("spare-devices", 1, "x"),
    ("size", 1, "z"),
    ("auto", 1, "Auto"),
    ("assume-clean", 0, "AssumeClean"),
    ("write-zeroes", 0, "WriteZeroes"),
    ("metadata", 1, "e"),
    ("bitmap", 1, "Bitmap"),
    ("bitmap-chunk", 1, "BitmapChunk"),
    ("write-behind", 2, "WriteBehind"),
    ("write-mostly", 0, "WriteMostly"),
    ("failfast", 0, "FailFast"),
    ("nofailfast", 0, "NoFailFast"),
    ("re-add", 0, "ReAdd"),
    ("homehost", 1, "HomeHost"),
    ("data-offset", 1, "DataOffset"),
    ("nodes", 1, "Nodes"),
    ("home-cluster", 1, "ClusterName"),
    ("write-journal", 1, "WriteJournal"),
    ("consistency-policy", 1, "k"),
    ("uuid", 1, "u"),
    ("super-minor", 1, "SuperMinor"),
    ("name", 1, "N"),
    ("config", 1, "ConfigFile"),
    ("scan", 0, "s"),
    ("force", 0, "Force"),
    ("update", 1, "U"),
    ("freeze-reshape", 0, "FreezeReshape"),
    ("add", 0, "Add"),
    ("add-spare", 0, "AddSpare"),
    ("add-journal", 0, "AddJournal"),
    ("remove", 0, "Remove"),
    ("fail", 0, "Fail"),
    ("set-faulty", 0, "Fail"),
    ("replace", 0, "Replace"),
    ("with", 0, "With"),
    ("run", 0, "R"),
    ("stop", 0, "S"),
    ("readonly", 0, "o"),
    ("readwrite", 0, "w"),
    ("no-degraded", 0, "NoDegraded"),
    ("wait", 0, "WaitOpt"),
    ("wait-clean", 0, "Waitclean"),
    ("action", 1, "Action"),
    ("cluster-confirm", 0, "ClusterConfirm"),
    ("brief", 0, "Brief"),
    ("no-devices", 0, "NoDevices"),
    ("export", 0, "Y"),
    ("sparc2.2", 0, "Sparc22"),
    ("test", 0, "t"),
    ("prefer", 1, "Prefer"),
    ("mail", 1, "EMail"),
    ("program", 1, "ProgramOpt"),
    ("alert", 1, "ProgramOpt"),
    ("increment", 1, "Increment"),
    ("delay", 1, "d"),
    ("daemonise", 0, "Fork"),
    ("daemonize", 0, "Fork"),
    ("oneshot", 0, "1"),
    ("pid-file", 1, "i"),
    ("syslog", 0, "y"),
    ("no-sharing", 0, "NoSharing"),
    ("backup-file", 1, "BackupFile"),
    ("invalid-backup", 0, "InvalidBackup"),
    ("array-size", 1, "Z"),
    ("continue", 0, "Continue"),
    ("rebuild-map", 0, "RebuildMapOpt"),
    ("path", 1, "IncrementalPath"),
];

/// ReadMe.c:232 的 `Usage[]`：getopt 报语法错后，mdadm.c:174-177 对 `:` 与 `?` 都是打
/// 这三行再 exit(2)。
const GETOPT_USAGE: &str = "Usage: mdadm --help\n  for help\n";

/// glibc getopt_long 的诊断行前缀是 argv[0] 原拼（posix/getopt.c 的
/// `fprintf(stderr, "%s: %s...", argv[0], ...)`），而 mdadm 自己的 pr_err 用的是
/// 编译期常量 `Name[] = "mdadm"`（mdadm.c:41 + mdadm.h:1896）——只有 getopt 那
/// 两类诊断跟着调用名走，其余“mdadm: ”文案不会。入口未登记时（库内调用/单测）
/// 退回上游的安装名。
static PROGRAM_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// 命令入口调一次：把 argv[0] 原串交给 getopt 诊断行，重复调用取首次。
pub fn set_program_name(name: &str) {
    let _ = PROGRAM_NAME.set(name.to_string());
}

/// 从进程自己的 argv 取 argv[0]（拿不到时什么都不做，保留默认名）。
pub fn init_program_name() {
    if let Some(name) = std::env::args_os().next() {
        set_program_name(&name.to_string_lossy());
    }
}

fn program_name() -> &'static str {
    PROGRAM_NAME.get().map(String::as_str).unwrap_or("mdadm")
}

/// glibc getopt_long 的诊断行用 argv[0] 作前缀，后跟 Usage 两行、退出码 2。
fn getopt_error(diagnostic: &str) -> RaidError {
    RaidError::Command {
        code: 2,
        stderr: format!("{0}: {diagnostic}\n{GETOPT_USAGE}", program_name()),
    }
}

/// glibc 的长选项解析（posix/getopt.c:process_long_option）：先查全等名，命中即用；
/// 否则按表序做前缀匹配，第一个命中是 pfound，后续命中只有在
/// `(has_arg, flag, val)` 与 **pfound** 不同才被记入歧义集合——所以 `--raid`
/// （raid-disks/raid-devices 同 val 'n'）解析成表里更靠前的 raid-disks，而 `--s`
/// 的候选列表里 spare-devices 会被挤掉、`--d` 的列表里 daemonize 却保留（它跟首个
/// 命中 detail 的 val 不同）。VM 上用同表的最小 C 探针逐字验证过这条规则。
fn resolve_long_option(name: &str, element: &str) -> Result<(&'static str, u8, &'static str)> {
    let typed = name.trim_start_matches('-');
    if let Some(entry @ (option, has_arg, _)) =
        LONG_OPTIONS.iter().find(|(option, _, _)| *option == typed)
    {
        return Ok((option, *has_arg, entry.2));
    }
    let hits: Vec<usize> = LONG_OPTIONS
        .iter()
        .enumerate()
        .filter(|(_, (option, _, _))| !typed.is_empty() && option.starts_with(typed))
        .map(|(index, _)| index)
        .collect();
    let Some(&first) = hits.first() else {
        return Err(getopt_error(&format!("unrecognized option '{element}'")));
    };
    let mut marked = vec![first];
    marked.extend(hits.iter().skip(1).copied().filter(|&index| {
        LONG_OPTIONS[index].1 != LONG_OPTIONS[first].1
            || LONG_OPTIONS[index].2 != LONG_OPTIONS[first].2
    }));
    if marked.len() > 1 {
        let possibilities = marked
            .iter()
            .map(|&index| format!("'--{}'", LONG_OPTIONS[index].0))
            .collect::<Vec<_>>()
            .join(" ");
        return Err(getopt_error(&format!(
            "option '{element}' is ambiguous; possibilities: {possibilities}"
        )));
    }
    let (option, has_arg, val) = LONG_OPTIONS[first];
    Ok((option, has_arg, val))
}

/// 带值选项里会（条件性）把模式定下来的那批：mdadm.c:229-255 把 Action/Dump/Restore 放进
/// 强制 MISC 名单，KillSubarray/UpdateSubarray 只在模式未定时才进 MISC。
fn value_mode_of(name: &str) -> Option<Mode> {
    match name {
        "--action" => Some(Mode::Action),
        "--dump" | "--restore" => Some(Mode::Misc),
        "--kill-subarray" | "--update-subarray" => Some(Mode::Misc),
        // mdadm.c:246-255：--udev-rules 属于“只在模式未定时把模式定成 MISC”那一批，
        // 带不带值都走 mdadm.c:1023-1034 的 O(MISC,UdevRules)。
        "--udev-rules" => Some(Mode::Misc),
        _ => None,
    }
}

/// config.c:397-441 parse_auto() 的取值部分（config==0，即命令行那一支）：先比
/// no/yes/md 三个全等名，否则剥掉尾部的（可选以 '-' 分隔的）数字后比对 md/yes/mdp/
/// p/part 前缀，并把数字放进高位当分区个数。认不出来是 None，由调用方报错。
pub fn auto_flag(value: &str) -> Option<i32> {
    let lower = value.to_ascii_lowercase();
    if lower.is_empty() || lower == "yes" {
        return Some(2);
    }
    if lower == "no" {
        return Some(1);
    }
    if lower == "md" {
        return Some(3);
    }
    let bytes = lower.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_digit() {
        end -= 1;
    }
    // atoi(e) 只在真的扫到数字时才覆盖缺省的 4，算出 0（例如 "md-0"）时上游顶回 1。
    let mut num = 4;
    if end < bytes.len() {
        num = lower[end..].parse::<i32>().unwrap_or(0).max(1);
    }
    if end > 0 && bytes[end - 1] == b'-' {
        end -= 1;
    }
    let head = &lower[..end];
    let base = if head == "md" {
        3
    } else if head == "yes" {
        2
    } else if head == "mdp" {
        4
    } else if head == "p" || head.starts_with("part") {
        6
    } else {
        return None;
    };
    // 四个分支落定后上游统一 `autof |= num << 3`（config.c:438）。
    Some(base | (num << 3))
}

/// config.c:397 parse_auto(optarg, "--auto flag", 0)：先比 no/yes/md 三个全等名，否则
/// 剥掉尾部的（可选以 '-' 分隔的）数字后比对 md/yes/mdp/p/part 前缀，不成则 exit 2。
fn validate_auto_value(value: &str) -> Result<()> {
    let lower = value.to_ascii_lowercase();
    if lower.is_empty() || matches!(lower.as_str(), "no" | "yes" | "md") {
        return Ok(());
    }
    let bytes = lower.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_digit() {
        end -= 1;
    }
    if end < bytes.len() && end > 0 && bytes[end - 1] == b'-' {
        end -= 1;
    }
    let head = &lower[..end];
    let known = (end == 2 && head == "md")
        || (end == 3 && (head == "yes" || head == "mdp"))
        || (end == 1 && head == "p")
        || (end >= 4 && head.starts_with("part"));
    if known {
        return Ok(());
    }
    Err(RaidError::Command {
        code: 2,
        stderr: format!(
            "mdadm: --auto flag arg of \"{value}\" unrecognised: use no,yes,md,mdp,part\n        optionally followed by a number.\n"
        ),
    })
}

/// ReadMe.c:84-89 四张短选项表的字母全集（只有 `a`/`b` 是否带值不同）。表外字母
/// 由 glibc 报 “invalid option -- 'x'”，跟模式无关。
const SHORT_LETTERS: &str = "ABCDEFGIQhVXYWZvqbcilpmnxucdzUNsarfRSow1tyek";

/// mdadm.c:886-933：只有这批动作会给后续设备定下 devmode，mdadm.c:337-345 的
/// “Must give one of -a/-r/-f” / “Must give -a/--add” 就是查它；--writemostly、
/// --failfast、-o/-w 只改标记，不算动作。
const DEVICE_ACTION_VALS: &[&str] = &[
    "a",
    "Add",
    "AddSpare",
    "AddJournal",
    "ReAdd",
    "r",
    "Remove",
    "f",
    "Fail",
    "ClusterConfirm",
    "Replace",
    "With",
];

/// lib.c:575 parse_num()：strtol(base 10) 必须把整串吃完，负数、超过 INT_MAX、
/// 溢出都算失败（前导空白与单个 '+' 会被 strtol 吞掉）。
fn parse_num(value: &str) -> Option<i64> {
    let text = value.trim_start().strip_prefix('+').unwrap_or(value);
    let number = text.parse::<i64>().ok()?;
    (0..=i64::from(i32::MAX))
        .contains(&number)
        .then_some(number)
}

/// mdadm.h:605 的 UnSet，maps.c:88-108 pers[] 查不到名字时也回落它。
const UNSET_LEVEL: i32 = 0xfffe;

/// mdadm.h:1916 的 LEVEL_FAULTY，maps.c:124-142 faultylayout[] 对应的级别。
pub const LEVEL_FAULTY: i32 = -5;

/// maps.c:29-46 r5layout（含 la/ra/ls/rs/default/ddf-* 这些简写）。
const R5_LAYOUTS: &[&str] = &[
    "left-asymmetric",
    "right-asymmetric",
    "left-symmetric",
    "right-symmetric",
    "default",
    "la",
    "ra",
    "ls",
    "rs",
    "parity-first",
    "parity-last",
    "ddf-zero-restart",
    "ddf-N-restart",
    "ddf-N-continue",
];

/// maps.c:49-76 r6layout，比 r5 多三个 `-6` 后缀的算法。
const R6_LAYOUTS: &[&str] = &[
    "left-asymmetric",
    "right-asymmetric",
    "left-symmetric",
    "right-symmetric",
    "default",
    "la",
    "ra",
    "ls",
    "rs",
    "parity-first",
    "parity-last",
    "ddf-zero-restart",
    "ddf-N-restart",
    "ddf-N-continue",
    "left-asymmetric-6",
    "right-asymmetric-6",
    "left-symmetric-6",
    "right-symmetric-6",
    "parity-first-6",
];

/// maps.c:124-142 faultylayout，mdadm.h:2038 的 STR_COMMON_NONE 是 "none"。
const FAULTY_LAYOUTS: &[&str] = &[
    "write-transient",
    "wt",
    "read-transient",
    "rt",
    "write-persistent",
    "wp",
    "read-persistent",
    "rp",
    "write-all",
    "wa",
    "read-fixable",
    "rf",
    "clear",
    "flush",
    "none",
    "default",
];

/// maps.c:15-142 的布局表成员关系（Grow.c:2281-2300 同样靠这几张表判定）：
/// map_name() 是 strcmp，所以这里也不能大小写归一。
pub fn layout_table_has(level: i32, value: &str) -> bool {
    match level {
        5 => R5_LAYOUTS.contains(&value),
        6 => R6_LAYOUTS.contains(&value),
        10 => raid10_layout_valid(value),
        LEVEL_FAULTY => faulty_layout_valid(value),
        _ => false,
    }
}

/// mdadm.c:541/548/555/575 的同一条文案，只是级别名不同。
fn layout_not_understood(layout: &str, level: &str) -> RaidError {
    RaidError::Command {
        code: 2,
        stderr: format!("mdadm: layout {layout} not understood for {level}.\n"),
    }
}

/// util.c:402-420 parse_layout_10()：首字母 n/f/o，后面必须是 1..=200 的纯数字
/// （strtoul 吃掉的部分之后不能再有字符）。
fn raid10_layout_valid(layout: &str) -> bool {
    let Some(digits) = layout.strip_prefix(|character| matches!(character, 'n' | 'f' | 'o')) else {
        return false;
    };
    !digits.is_empty()
        && digits.chars().all(|character| character.is_ascii_digit())
        && digits
            .parse::<u32>()
            .is_ok_and(|copies| (1..=200).contains(&copies))
}

/// Create.c:617-623 要的 near×far：先按 util.c:402-421 parse_layout_10() 把字符串折成
/// 布局数（nN=256+N、fN=1+(N<<8)、oN=0x10000+(N<<8)+1），再取
/// `(layout&255) * ((layout>>8)&255)`。语法不合法时返回 None——那道门在上游发生在
/// 解析期（mdadm.c OPT_layout），到不了这里。
fn raid10_layout_copies(layout: &str) -> Option<usize> {
    if !raid10_layout_valid(layout) {
        return None;
    }
    let number = layout[1..].parse::<u32>().ok()?;
    let value = match layout.as_bytes()[0] as char {
        'n' => 256 + number,
        'o' => 0x10000 + (number << 8) + 1,
        _ => 1 + (number << 8),
    };
    Some(((value & 255) * ((value >> 8) & 255)) as usize)
}

/// util.c:422-441 parse_layout_faulty()：数字前的那段名字查 faultylayout[]，
/// 查不到（map_name 落到表尾的 UnSet）就是 -1。
fn faulty_layout_valid(layout: &str) -> bool {
    let split = layout
        .find(|character: char| character.is_ascii_digit())
        .unwrap_or(layout.len());
    FAULTY_LAYOUTS.contains(&&layout[..split])
}

/// 参数里第一次出现某个选项的下标，用来复刻 getopt 循环里 “按先后生效” 的
/// 判定（mdadm.c:534-537 的 level/layout 先后）。长选项认 `--name` 与 `--name=`，
/// 短选项认字母簇里的字符。
fn first_option_index(raw: &[String], longs: &[&str], short: char) -> Option<usize> {
    raw.iter().position(|argument| {
        if let Some(body) = argument.strip_prefix("--") {
            let name = body.split('=').next().unwrap_or(body);
            longs
                .iter()
                .any(|long| long.trim_start_matches('-') == name)
        } else {
            argument.starts_with('-') && argument.len() > 1 && argument[1..].contains(short)
        }
    })
}

/// maps.c:88-108 pers[] 的级别编号（mdadm 自己的编号，不是内核的）：raid0=0、
/// raid1=1、raid10=10，linear/multipath/faulty/container 是 mdadm.h:1907-1916 的负数。
fn level_number(level: &str) -> i32 {
    match level {
        "linear" => -1,
        "raid0" | "0" | "stripe" => 0,
        "raid1" | "1" | "mirror" => 1,
        "raid4" | "4" => 4,
        "raid5" | "5" => 5,
        "raid6" | "6" => 6,
        "raid10" | "10" => 10,
        "multipath" | "mp" => -4,
        "faulty" => -5,
        "container" => -100,
        _ => UNSET_LEVEL,
    }
}

/// map_num_s(pers, level)（maps.c:111-121）按表序取第一个同值项，所以 0 是
/// “raid0”而不是“stripe”，-1 是“linear”。
fn level_name(level: i32) -> &'static str {
    match level {
        -1 => "linear",
        0 => "raid0",
        1 => "raid1",
        4 => "raid4",
        5 => "raid5",
        6 => "raid6",
        10 => "raid10",
        -4 => "multipath",
        -5 => "faulty",
        -100 => "container",
        _ => "unset",
    }
}

/// 主 switch 里“同一个 ident 槽位只能写一次”那批判定需要的解析期状态。上游只在
/// 校验通过后才写 ident 字段（mdadm.c:682/700/711），所以候选也以“已成功入表”为准。
#[derive(Debug, Default)]
struct IdentState {
    subarray: bool,
    uuid: bool,
    name: bool,
    super_minor: bool,
    metadata: bool,
    raid_devices: Option<i64>,
    /// mdadm.c:630 的 `if (s.sparedisks)`：非零才算已设，`--spare-devices=0` 之后再来一条
    /// 不会触发 “set twice”。
    spare_devices: Option<i64>,
    /// mdadm.c:492 的 `s.level = map_name(pers, optarg)`，只统计更靠前的 --level 令牌。
    /// `level_texts` 是同一批令牌的原始文本，供 “may only be set once”/“invalid raid level”
    /// 两句重放用（见 "x" 分支的注释）。
    level: Option<i32>,
    level_texts: Vec<String>,
    /// mdadm.c:805 的 `if (configfile)`：`-c`/`--config` 只要成功给过一次就算已设。
    config: bool,
}

/// mdadm.h:605 的 UnSet：--super-minor=65534 在上游就是“没给”，后面的
/// “cannot be set twice” 与 mdadm.c:1417 的 ident 门都不会命中。
pub(crate) const SUPER_MINOR_UNSET: &str = "65534";

fn ident_state(options: &BTreeMap<String, Vec<String>>) -> IdentState {
    IdentState {
        subarray: options.contains_key("--kill-subarray")
            || options.contains_key("--update-subarray"),
        uuid: options.contains_key("--uuid"),
        name: options.contains_key("--name"),
        super_minor: options
            .get("--super-minor")
            .and_then(|values| values.last())
            .map_or(false, |value| value != SUPER_MINOR_UNSET),
        // mdadm.c:394 的 `if (ss)`：-e/--metadata 只要成功匹配过一个 supertype 就算已给，
        // 非法值走 mdadm.c:401 直接 exit(2)，不会置位。
        metadata: options.contains_key("--metadata"),
        // mdadm.c:599 的 `if (s.raiddisks)`：重复文案要带上上一次解析出的数字。
        raid_devices: options
            .get("--raid-devices")
            .and_then(|values| values.last())
            .and_then(|value| parse_num(value)),
        // mdadm.c:630/634：-x 的两道门都要读更靠前的令牌值，非法数字按“没设过”算
        // （上游 parse_num 失败即 exit(2)，s.sparedisks/s.level 不会被写进去）。
        spare_devices: options
            .get("--spare-devices")
            .and_then(|values| values.last())
            .and_then(|value| parse_num(value))
            .filter(|value| *value != 0),
        level: options
            .get("--level")
            .and_then(|values| values.last())
            .map(|value| level_number(value)),
        level_texts: options.get("--level").cloned().unwrap_or_default(),
        config: options.contains_key("--config"),
    }
}

/// mdadm.c:398-405 把 optarg 交给 superlist[] 里每个 supertype 的 match_metadata_desc，
/// 全都不认才是 “unrecognised metadata identifier”。候选没有外部元数据，但取值集合
/// 要照抄：super0.c:1318（成对剥前导 0，认 0/0.90/0.91/0.9/0.swap/空串）、
/// super1.c:2392（剥全部前导 0，认 1/1.0/1.00/1.1/1.01/1.2/1.02/default）与
/// super-intel/super-ddf/super-gpt/super-mbr 的四个精确名。
pub(crate) fn metadata_layout(value: &str) -> Option<i32> {
    // super0：while (arg[0] == '0' && arg[1] == '0') arg++ —— 每轮只吃一个 0，
    // 所以 "00.90" 归一化成 "0.90"。
    let mut text = value;
    while let Some(rest) = text.strip_prefix('0') {
        if !rest.starts_with('0') {
            break;
        }
        text = rest;
    }
    if matches!(text, "0" | "0.90" | "" | "0.91") {
        return Some(if text == "0.91" { 91 } else { 90 });
    }
    if matches!(text, "0.swap" | "0.9") {
        return Some(9);
    }
    // super1：while (*arg == '0') arg++ —— 逐个剥掉前导 0（--detail 打出的 01.2 也能用）。
    let trimmed = value.trim_start_matches('0');
    if matches!(trimmed, "1.0" | "1.00") {
        return Some(0);
    }
    if matches!(trimmed, "1.1" | "1.01") {
        return Some(1);
    }
    if matches!(trimmed, "1.2" | "1.02" | "default") {
        return Some(2);
    }
    if trimmed == "1" {
        return Some(-1);
    }
    // 外部元数据：候选只认名字、不实现读写，交给上层按“未支持的外部布局”处理。
    matches!(value, "imsm" | "ddf" | "gpt" | "mbr").then_some(i32::MIN)
}

/// uuid.c:83-112 parse_uuid()：只接受十六进制数字与 `:. -` 四种分隔符，且十六进制
/// 位数必须恰好 32 个（多于 32 位仍计数，最终失败）。
fn parse_uuid_text(value: &str) -> bool {
    let mut hits = 0usize;
    for character in value.chars() {
        if character.is_ascii_hexdigit() {
            hits += 1;
        } else if !matches!(character, ':' | '.' | ' ' | '-') {
            return false;
        }
    }
    hits == 32
}

/// lib.c:482 is_name_posix_compatible()：POSIX 可移植字符集只到字母、数字与 `-_ .`，
/// 且首字符不能是 '-'。
fn is_posix_name(name: &str) -> bool {
    !name.starts_with('-')
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

/// config.c:269-295 _ident_set_name()：三条判定按 Already defined → Too long or empty
/// （lib.c:37 is_string_lq，长度 1..=MD_NAME_MAX）→ Not POSIX compatible 的顺序开火；
/// mdadm.c:697-699 失败即 exit(2)。
fn ident_name_error(defined: bool, value: &str) -> Option<RaidError> {
    let reason = if defined {
        "Already defined"
    } else if value.is_empty() || value.len() > 32 {
        "Too long or empty"
    } else if !is_posix_name(value) {
        "Not POSIX compatible"
    } else {
        return None;
    };
    Some(RaidError::Command {
        code: 2,
        stderr: format!("mdadm: Value \"{value}\" cannot be set as name. Reason: {reason}.\n"),
    })
}

/// 主 switch 里 `case O(MODE,val)` 自带的取值校验，都排在模式门之后、真正使用
/// 该值之前：--auto 走 config.c:397 parse_auto（mdadm.c:647-655），--nodes 走
/// mdadm.c:612-618，-k/--consistency-policy 走 mdadm.c:1172-1180，-N/--name 在
/// MISC 里必须有 subarray（mdadm.c:692-696）。
fn validate_option_value(
    mode_before: Option<Mode>,
    val: &str,
    value: &str,
    ident: &IdentState,
) -> Result<()> {
    match val {
        "Auto" | "a" => validate_auto_value(value),
        // mdadm.c:796-811：-c/--config 落在 ASSEMBLE/INCREMENTAL/MISC/MONITOR/CREATE 的同一个
        // case 里，重复给就是 “cannot be set twice” + exit(2)（句内两个空格）。例外是
        // CREATE/BUILD/GROW 的 -c：那是 O(*,'c') 的 --chunk（mdadm.c:369-373），没这道门。
        "ConfigFile" | "c"
            if ident.config
                && (val == "ConfigFile"
                    || !matches!(
                        mode_before,
                        Some(Mode::Create) | Some(Mode::Build) | Some(Mode::Grow)
                    )) =>
        {
            Err(RaidError::Command {
                code: 2,
                stderr: format!(
                    "mdadm: configfile cannot be set twice.  Second value is {value}.\n"
                ),
            })
        }
        // mdadm.c:391-405：-e/--metadata 先看是否已给过（`if (ss)`），再交给 superlist[]
        // 的 match_metadata_desc，全不命中就是 unrecognised，两句都 exit(2)。
        "e" => {
            if ident.metadata {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: "mdadm: metadata information already given\n".into(),
                });
            }
            if metadata_layout(value).is_some() {
                return Ok(());
            }
            Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: unrecognised metadata identifier: {value}\n"),
            })
        }
        // mdadm.c:597-609：先报 “set twice”（带上一次解析出的数字），再按 lib.c:575
        // parse_num（十进制、不许负数、必须整串消费完）报 invalid，两句都是 exit(2)。
        "n" => {
            if let Some(existing) = ident.raid_devices {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!("mdadm: raid-devices set twice: {existing} and {value}\n"),
                });
            }
            if parse_num(value).is_some_and(|number| number > 0) {
                return Ok(());
            }
            Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: invalid number of raid devices: {value}\n"),
            })
        }
        // mdadm.c:629-645：-x/--spare-devices 的三道解析期门，都是 exit(2)。顺序照上游：
        // 先 `if (s.sparedisks)`（非零才算已设，文案带上次解析出的数字），再
        // `s.level != UnSet && s.level <= 0 && s.level >= -1`（即 raid0/linear，与本次给的
        // 数值无关，所以 `--level=0 --spare-devices=0` 同样出局），最后才是 parse_num
        // （lib.c 的 parse_num 不许负数与非数字尾巴，`-2`/`1x` 都落这一句）。真值见
        // VM g190 round4 的 sp-* 探针（§36.7）。
        "x" if mode_before == Some(Mode::Create) => {
            // mdadm.c:630-634：`if (s.sparedisks)` 只在非零时算已设，所以
            // `--spare-devices=0 --spare-devices=1` 不会报 “set twice”。
            if let Some(previous) = ident.spare_devices {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!("mdadm: spare-devices set twice: {previous} and {value}\n"),
                });
            }
            // mdadm.c:488-497 的门重放：上游是单遍 getopt 循环，这两句必然早于后来的 -x
            // 令牌；候选把它们放在 validate_level()（validate 期），不重放就会让
            // `--level=bogus --spare-devices=junk` 报成 spare-devices 那一句。
            match ident.level_texts.as_slice() {
                [_, second, ..] => {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!(
                            "mdadm: raid level may only be set once.  Second value is {second}.\n"
                        ),
                    })
                }
                [text] if ident.level == Some(UNSET_LEVEL) => {
                    return Err(RaidError::Command {
                        code: 2,
                        stderr: format!("mdadm: invalid raid level: {text}\n"),
                    })
                }
                _ => {}
            }
            // mdadm.c:635-639：文案带的是数字级别（`s.level`，不是 optarg），且跟本次
            // 给的数值无关。非法级别是 UnSet=0xfffe，落不进 `<= 0 && >= -1`。
            if let Some(level) = ident.level.filter(|level| *level <= 0 && *level >= -1) {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: spare-devices setting is incompatible with raid level {level}\n"
                    ),
                });
            }
            if parse_num(value).is_some() {
                return Ok(());
            }
            Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: invalid number of spare-devices: {value}\n"),
            })
        }
        // mdadm.c:1047-1064：ASSEMBLE 的 -b/--bitmap 在解析阶段就要能以 O_RDWR 打开，
        // internal/clustered 只给一句提示，其余打不开（含空串）都是 exit(2)。
        "b" | "Bitmap" if mode_before == Some(Mode::Assemble) => {
            if matches!(value, "internal" | "clustered") {
                note_parse(
                    "mdadm: no need to specify --bitmap when assembling arrays with internal or clustered bitmap\n",
                );
                return Ok(());
            }
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(value)
            {
                Ok(_) => Ok(()),
                Err(error) => Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: cannot open bitmap file {value}: {}\n",
                        os_error_text(&error)
                    ),
                }),
            }
        }
        "Nodes" => {
            if parse_num(value).is_some_and(|number| number >= 2) {
                return Ok(());
            }
            Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: clustered array needs two nodes at least: {value}\n"),
            })
        }
        // mdadm.c:621-627：先存 optarg 再比长度，超过 64 直接 exit(2)。
        "ClusterName" => {
            if value.chars().count() > 64 {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: "mdadm: Cluster name too big.\n".into(),
                });
            }
            Ok(())
        }
        // maps.c:145-153 的 map_name() 是 strcmp 精确匹配，查不到回落到
        // CONSISTENCY_POLICY_UNKNOWN(0)，小于 CONSISTENCY_POLICY_RESYNC(2) 的都算非法。
        "k" => {
            if matches!(value, "resync" | "bitmap" | "journal" | "ppl") {
                return Ok(());
            }
            Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: Invalid consistency policy: {value}\n"),
            })
        }
        "KillSubarray" | "UpdateSubarray" => {
            // mdadm.c:976-980：subarray 只能给一次（两个拼写共用 c.subarray）。
            if ident.subarray {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: "mdadm: subarray can only be specified once\n".into(),
                });
            }
            Ok(())
        }
        // mdadm.c:676-688（O(CREATE,'u')/O(ASSEMBLE,'u')）：先报重复赋值，再报非法值，
        // 两句都 exit(2)；重复那句的句内有两个连续空格。
        "u" => {
            if ident.uuid {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!("mdadm: uuid cannot be set twice.  Second value {value}.\n"),
                });
            }
            if parse_uuid_text(value) {
                return Ok(());
            }
            Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: Bad uuid: {value}\n"),
            })
        }
        // mdadm.c:704-712：-m/--super-minor 只在 ASSEMBLE 下合法（其余模式的 -m 在
        // MONITOR 是 --mail，由模式门处理）。
        "m" | "SuperMinor" if mode_before == Some(Mode::Assemble) => {
            if ident.super_minor {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: format!(
                        "mdadm: super-minor cannot be set twice.  Second value: {value}.\n"
                    ),
                });
            }
            if value == "dev" || parse_num(value).is_some() {
                return Ok(());
            }
            Err(RaidError::Command {
                code: 2,
                stderr: format!("mdadm: Bad super-minor number: {value}.\n"),
            })
        }
        "N" => {
            if mode_before.is_some_and(MdCommand::is_misc_mode) && !ident.subarray {
                return Err(RaidError::Command {
                    code: 2,
                    stderr: "mdadm: -N/--name only valid with --update-subarray in misc mode\n"
                        .into(),
                });
            }
            if let Some(error) = ident_name_error(ident.name, value) {
                return Err(error);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// mdadm.c 主 `switch (O(mode, opt))` 里全部 184 条 `case O(MODE,val)` 的集合（脚本从
/// 源码提取）。某个 val 不在当前模式的名单里，就会落进 mdadm.c:1185-1192 的兜底：
/// 长选项报 `:option --%s not valid in %s mode`，短选项报 `option -%c not valid in %s
/// mode`，都是 exit 2。长选项的 val 取 LONG_OPTIONS 第三列，短选项的 val 就是那个字母
/// （上游 -b/--bitmap、-W/--writemostly、-a/--add 这类长短不同 val 的写法因此天然分开）。
const OPTION_VALIDITY: &[(&str, &[&str])] = &[
    (
        "ASSEMBLE",
        &[
            "N",
            "R",
            "U",
            "a",
            "b",
            "c",
            "e",
            "f",
            "m",
            "o",
            "s",
            "u",
            "Auto",
            "BackupFile",
            "Bitmap",
            "ClusterName",
            "ConfigFile",
            "Force",
            "FreezeReshape",
            "InvalidBackup",
            "NoDegraded",
            "Nodes",
            "SuperMinor",
        ],
    ),
    (
        "BUILD",
        &[
            "R",
            "W",
            "a",
            "b",
            "c",
            "d",
            "f",
            "l",
            "n",
            "p",
            "z",
            "AssumeClean",
            "Auto",
            "Bitmap",
            "BitmapChunk",
            "ChunkSize",
            "Force",
            "Layout",
            "WriteBehind",
            "WriteMostly",
        ],
    ),
    (
        "CREATE",
        &[
            "N",
            "R",
            "W",
            "a",
            "b",
            "c",
            "d",
            "e",
            "f",
            "k",
            "l",
            "n",
            "o",
            "p",
            "u",
            "x",
            "z",
            "AssumeClean",
            "Auto",
            "Bitmap",
            "BitmapChunk",
            "ChunkSize",
            "ClusterName",
            "ConfigFile",
            "DataOffset",
            "FailFast",
            "Force",
            "Layout",
            "Nodes",
            "WriteBehind",
            "WriteJournal",
            "WriteMostly",
            "WriteZeroes",
        ],
    ),
    (
        "GROW",
        &[
            "Z",
            "a",
            "b",
            "c",
            "d",
            "f",
            "k",
            "l",
            "n",
            "p",
            "z",
            "Add",
            "AssumeClean",
            "BackupFile",
            "Bitmap",
            "BitmapChunk",
            "ChunkSize",
            "Continue",
            "DataOffset",
            "Force",
            "Layout",
            "Nodes",
            "WriteBehind",
        ],
    ),
    (
        "INCREMENTAL",
        &[
            "R",
            "a",
            "c",
            "e",
            "f",
            "r",
            "s",
            "Auto",
            "ConfigFile",
            "Fail",
            "FreezeReshape",
            "IncrementalPath",
            "NoDegraded",
            "RebuildMapOpt",
            "Remove",
        ],
    ),
    (
        "MANAGE",
        &[
            "R",
            "S",
            "U",
            "W",
            "a",
            "f",
            "o",
            "r",
            "t",
            "w",
            "Add",
            "AddJournal",
            "AddSpare",
            "c",
            "ClusterConfirm",
            "ConfigFile",
            "Fail",
            "FailFast",
            "Force",
            "NoFailFast",
            "ReAdd",
            "Remove",
            "Replace",
            "With",
            "WriteMostly",
        ],
    ),
    (
        "MISC",
        &[
            "D",
            "E",
            "N",
            "Q",
            "R",
            "S",
            "U",
            "W",
            "X",
            "Action",
            "c",
            "e",
            "f",
            "o",
            "s",
            "t",
            "w",
            "ConfigFile",
            "DetailPlatform",
            "Dump",
            "ExamineBB",
            "Force",
            "KillOpt",
            "KillSubarray",
            "Restore",
            "Sparc22",
            "UdevRules",
            "UpdateSubarray",
            "WaitOpt",
            "Waitclean",
        ],
    ),
    (
        "MONITOR",
        &[
            "1",
            "c",
            "d",
            "f",
            "i",
            "m",
            "p",
            "r",
            "s",
            "t",
            "y",
            "ConfigFile",
            "EMail",
            "Fork",
            "Increment",
            "NoSharing",
            "ProgramOpt",
        ],
    ),
    // 上游对 AUTODETECT 没有任何 `case O(AUTODETECT, val)`，空名单让所有非豁免选项
    // 都落到 mdadm.c:1185-1192 的 “not valid in auto-detect mode”。
    ("AUTODETECT", &[]),
];

/// mdadm.c:122-178（模式无关、先 continue）加上 mdadm.c:321-331（定完模式就 continue）
/// 的那批 val：它们既不会触发 “cannot be the first option”，也不会触发 “not valid in”。
const OPTION_EXEMPT_VALS: &[&str] = &[
    "HelpOptions",
    "h",
    "V",
    "v",
    "q",
    "Brief",
    "NoDevices",
    "Y",
    "HomeHost",
    "OffRootOpt",
    "Prefer",
    "ManageOpt",
    "MiscOpt",
    "A",
    "B",
    "C",
    "F",
    "G",
    "I",
    "AutoDetect",
];

/// mdadm.c:184-259 的 newmode switch：会把模式定下来（或维持不变）的 val，mdadm.c:282
/// 的 “does not set the mode” 只对其余选项开火。
const MODE_SETTING_VALS: &[&str] = &[
    "ManageOpt",
    "MiscOpt",
    "A",
    "B",
    "C",
    "F",
    "G",
    "I",
    "AutoDetect",
    "NoSharing",
    "D",
    "E",
    "X",
    "Q",
    "ExamineBB",
    "Dump",
    "Restore",
    "Action",
    "a",
    "Add",
    "AddSpare",
    "AddJournal",
    "r",
    "Remove",
    "Replace",
    "With",
    "f",
    "Fail",
    "ReAdd",
    "ClusterConfirm",
    "R",
    "S",
    "o",
    "w",
    "W",
    "WaitOpt",
    "Waitclean",
    "DetailPlatform",
    "KillSubarray",
    "UpdateSubarray",
    "UdevRules",
    "KillOpt",
];

/// mdadm.c:139-144：`case 'b'` 只在 ASSEMBLE/BUILD/CREATE/GROW/INCREMENTAL/MANAGE 六个
/// 模式下 `break` 出去走 bitmap，其余模式里 -b 仍是模式无关的 --brief。但 manage 与
/// incremental 的短选项表已换成 short_bitmap_options/auto，-b 带值却落进 mdadm.c:1185
/// 的兜底（上游实测 `--manage -b internal dev` 报 `option -b not valid in manage mode`），
/// 所以不能按 Brief 放行。
fn is_mode_independent(val: &str, mode: Option<Mode>) -> bool {
    if val == "b" {
        return !matches!(
            mode,
            Some(
                Mode::Assemble
                    | Mode::Build
                    | Mode::Create
                    | Mode::Grow
                    | Mode::Incremental
                    | Mode::Manage
            )
        );
    }
    OPTION_EXEMPT_VALS.contains(&val)
}

fn upstream_mode_key(mode: Mode) -> &'static str {
    match mode {
        Mode::Create => "CREATE",
        Mode::Build => "BUILD",
        Mode::Assemble => "ASSEMBLE",
        Mode::Manage => "MANAGE",
        Mode::Grow => "GROW",
        Mode::Monitor => "MONITOR",
        Mode::Incremental => "INCREMENTAL",
        Mode::AutoDetect => "AUTODETECT",
        _ => "MISC",
    }
}

/// mdadm.c:184-239 的“无条件改模式”那批 val：它们进不了主 switch 的歧义，因为
/// mdadm.c:263-273 的模式冲突判定先开火；只有它们把模式定成本身那一个时才继续，
/// 而那必然在 OPTION_VALIDITY 名单里（Dump/Restore/Action 只在 MISC 下被处理）。
const FORCED_MODE_VALS: &[&str] = &[
    "NoSharing",
    "D",
    "E",
    "X",
    "Q",
    "ExamineBB",
    "Dump",
    "Restore",
    "Action",
];

/// mdadm.c:282-317 与 1185-1192 两道门。`before` 是处理这个选项之前的模式：
/// 模式还没定时，只有能定模式的选项可以出现在最前面（裸设备名走的是另一条分支）；
/// 模式已定时，选项必须属于该模式的主 switch。
fn gate_option(before: Option<Mode>, val: &str, spelling: &str, short: bool) -> Result<()> {
    if is_mode_independent(val, before) {
        return Ok(());
    }
    let Some(mode) = before else {
        if MODE_SETTING_VALS.contains(&val) {
            return Ok(());
        }
        return Err(RaidError::Command {
            code: 2,
            stderr: format!(
                "mdadm: {spelling} does not set the mode, and so cannot be the first option.\n"
            ),
        });
    };
    if FORCED_MODE_VALS.contains(&val) {
        return Ok(());
    }
    let valid = OPTION_VALIDITY
        .iter()
        .find(|(key, _)| *key == upstream_mode_key(mode))
        .is_some_and(|(_, vals)| vals.contains(&val));
    if valid {
        return Ok(());
    }
    Err(RaidError::Command {
        code: 2,
        stderr: if short {
            format!(
                "mdadm: option {spelling} not valid in {} mode\n",
                mode_label(mode)
            )
        } else {
            format!(
                "mdadm: :option {spelling} not valid in {} mode\n",
                mode_label(mode)
            )
        },
    })
}

fn canonical_long(name: &str) -> String {
    // 上游 ReadMe.c long_options[] 里共用同一个 val 的拼写都是真别名，候选必须
    // 接受；其中 --parity/--rounding/--raid-disks/--spare-disks 以前会被当成未知选项。
    match name {
        "--write-mostly" => "--writemostly",
        "--set-faulty" => "--fail",
        "--alert" => "--program",
        "--parity" => "--layout",
        "--rounding" => "--chunk",
        "--raid-disks" => "--raid-devices",
        "--spare-disks" => "--spare-devices",
        "--daemonize" => "--daemonise",
        "--homehost" => "--home-host",
        "--home-cluster" => "--homecluster",
        other => other,
    }
    .to_string()
}

/// 上游的4 张 getopt 短选项表（ReadMe.c）：确定模式后 `-a`/`-b`/`-c`/`-p`/`-r` 的
/// 含义会变化（例如 create 系列模式下 `-b internal` 是 --bitmap，其它模式下是 --brief）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ShortTable {
    /// 模式尚未确定（上游 short_options）。
    Base,
    /// manage/grow（上游 short_bitmap_options）。
    Bitmap,
    /// create/build/assemble/incremental（上游 short_bitmap_auto_options）。
    BitmapAuto,
    /// monitor（上游 short_monitor_options）。
    Monitor,
}

impl ShortTable {
    fn from_mode(mode: Option<Mode>) -> Self {
        match mode {
            Some(Mode::Monitor) => Self::Monitor,
            Some(Mode::Create | Mode::Build | Mode::Assemble | Mode::Incremental) => {
                Self::BitmapAuto
            }
            Some(Mode::Grow | Mode::Manage) => Self::Bitmap,
            _ => Self::Base,
        }
    }
}

/// 上游 mdadm.c:120-275 把模式选项分成两类：`-A/-B/-C/-F/-G/-I`、`-D/-E/-X/-Q`、
/// `--misc/--action/--auto-detect` 等强制切换模式（newmode 无条件赋值），与已确定的
/// 模式冲突时走 mdadm.c:263-273 的 “would set mdadm mode to …”；`-S/-R/-o/-w/-W/
/// --wait-clean/--zero-superblock/--kill` 等只在模式未定时才设模式（`if (!mode)`），
/// 模式已定时它们只是本模式下的一个动作，本模式没有对应的 `O(MODE,opt)` 分支就落到
/// mdadm.c:1185-1192 的 “not valid in … mode”。两句都是退出码 2，长选项在前者按
/// `--名字`、在后者带一个前导冒号（上游 pr_err 后再打 `:option --%s` 的既有格式）。
fn check_mode_conflict(current: Option<Mode>, next: Mode, name: &str) -> Result<()> {
    let Some(existing) = current else {
        return Ok(());
    };
    if mode_family(existing) == mode_family(next) {
        // 上游把 detail/examine/query/stop/wait/action/zero-superblock 归入同一个 MISC
        // 模式，候选按“同族内后一个覆盖前一个”保持原有行为。
        return Ok(());
    }
    if is_conditional_mode_option(next) {
        // 跨模式家族只有一条成立的组合：O(MANAGE,'S')（mdadm.c:945），也就是
        // `mdadm --manage /dev/md0 --stop` 与 `mdadm --stop /dev/md0` 等价。
        if matches!(existing, Mode::Manage) && next == Mode::Stop {
            return Ok(());
        }
        let option = if name.starts_with("--") {
            format!(":option {name}")
        } else {
            format!("option {name}")
        };
        return Err(RaidError::Command {
            code: 2,
            stderr: format!(
                "mdadm: {option} not valid in {} mode\n",
                mode_label(existing)
            ),
        });
    }
    Err(mode_conflict(name, next, existing))
}

/// 上游对强制切换模式的选项报 “--X would set mdadm mode to …”（mdadm.c:263-273），
/// 候选需要把名字原样带上（长选项不带前导冒号，与 mdadm.c:1186 那句不同）。
fn mode_conflict(name: &str, next: Mode, existing: Mode) -> RaidError {
    RaidError::Command {
        code: 2,
        stderr: format!(
            "mdadm: {name} would set mdadm mode to \"{}\", but it is already set to \"{}\".\n",
            mode_label(next),
            mode_label(existing)
        ),
    }
}

/// config.c:134-165 ident_log()（cmdline=true 走 pr_err）：ident_set_devname 失败时上游
/// 打这句并 exit(1)（mdadm.c:1286-1287）。
fn devname_error(value: &str, reason: &str) -> RaidError {
    RaidError::Command {
        code: 1,
        stderr: format!("mdadm: Value \"{value}\" cannot be set as devname. Reason: {reason}.\n"),
    }
}

/// mdadm.c:274-281：misc 家族的动作选项如果直到设备名之后才把模式定下来（`!mode &&
/// newmode == MISC && devs_found`），上游直接拒掉：misc 的动作必须写在设备名前面。
/// 模式已经定在 misc 家族时不再受这条限制（`-D dev -E dev2` 只会走到下面的 devmode
/// 冲突判定）。pr_err 的第一句带设备名（取第一个设备，等价于 `devlist->devname`），第二
/// 句是 cont_err（mdadm.h:1898 固定七个空格前缀），两句一起 exit(2)。
fn reject_misc_after_device(current: Option<Mode>, devices: &[String], next: Mode) -> Result<()> {
    if current.is_some() || !MdCommand::is_misc_mode(next) {
        return Ok(());
    }
    let Some(first) = devices.first() else {
        return Ok(());
    };
    Err(RaidError::Command {
        code: 2,
        stderr: format!(
            "mdadm: No action given for {first} in --misc mode\n       Action options must come before device names\n"
        ),
    })
}

/// mdadm.c:956-1012 的 `devmode = opt`：MISC 模式下每个动作带着自己的 getopt 取值，
/// 候选把它折成 (Mode, 字母)。`Option<char>` 是 None 代表上游 `isalpha(devmode)` 为假的
/// 那批枚举 val（WaitOpt/Waitclean/KillOpt/Action/ExamineBB/MiscOpt/…）；第三个字段单独
/// 区分 UdevRules，它和 KillSubarray/UpdateSubarray/Dump/Restore 一样是非字母 val，但
/// mdadm.c:1023 的 “devmode != opt” 必须只认出它自己。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MiscDevmode(Mode, Option<char>, bool);

impl MiscDevmode {
    /// 字母取自 ReadMe.c:91-145 的长选项 val：`--detail 'D'`、`--examine 'E'`、
    /// `--query 'Q'`、`--examine-bitmap 'X'`、`--stop 'S'`、`--run 'R'`、`--readonly 'o'`、
    /// `--readwrite 'w'`；短 `-W` 的 val 就是字母 `'W'`，而 `--wait` 是 WaitOpt。
    /// `--misc`（MiscOpt）不在 mdadm.c:956-975 的 devmode 名单里，由调用方排除。
    fn new(mode: Mode, spelling: &str) -> Self {
        let character = match mode {
            Mode::Detail => Some('D'),
            Mode::Examine => Some('E'),
            Mode::Query => Some('Q'),
            Mode::ExamineBitmap => Some('X'),
            Mode::Stop => Some('S'),
            Mode::Wait => (spelling == "-W").then_some('W'),
            Mode::Misc => match spelling {
                "--run" | "-R" => Some('R'),
                "--readonly" | "-o" => Some('o'),
                "--readwrite" | "-w" => Some('w'),
                _ => None,
            },
            _ => None,
        };
        Self(mode, character, false)
    }

    /// ReadMe.c:109 的 `{"udev-rules", 2, 0, UdevRules}`：非字母 devmode，tail() 同
    /// “previous option” 处理。
    fn udev_rules() -> Self {
        Self(Mode::Misc, None, true)
    }

    fn is_udev_rules(self) -> bool {
        self.2
    }

    fn is_examine(self) -> bool {
        self.0 == Mode::Examine
    }

    fn is_query(self) -> bool {
        self.0 == Mode::Query
    }

    /// 上一条动作作为报错尾串的写法：`isalpha(devmode)` 时是 `-%c`，否则上游打
    /// “previous option”。
    fn tail(self) -> String {
        match self.1 {
            Some(character) => format!("-{character}"),
            None => "previous option".to_string(),
        }
    }
}

/// mdadm.c:995-1011：misc 家族里唯一会互相冲突的是 `-E`。尾串在 devmode 已是 'E' 时
/// 取本条选项的拼写（长选项 `--%s`、短选项 `-%c`），否则取上一条的 devmode 字符。
/// `-Q` 是例外：`-Q -E` 合法（devmode 收为 'E'），`-E -Q` 仍报错。
fn examine_conflict(other: &str) -> RaidError {
    RaidError::Command {
        code: 2,
        stderr: format!("mdadm: --examine/-E cannot be given with {other}\n"),
    }
}

/// `--misc`（MiscOpt）只把模式定成 MISC，不在 mdadm.c:956-975 的 devmode 名单里，
/// 所以它既不参与 `-E` 冲突判定也不被设备名继承。
fn misc_devmode_of(mode: Mode, spelling: &str) -> Option<MiscDevmode> {
    if mode == Mode::Misc && spelling == "--misc" {
        return None;
    }
    if spelling == "--udev-rules" {
        return Some(MiscDevmode::udev_rules());
    }
    Some(MiscDevmode::new(mode, spelling))
}

/// mdadm.c:939-950 的 MANAGE runstop 门：`--run`/`--stop` 互相冲突时在解析期 exit(2)，
/// 而且两句文案的语序跟着先后走 —— 后到的 `--run` 报 “Cannot both Stop and Run”，
/// 后到的 `--stop` 报 “Cannot both Run and Stop”（本机 g70 与上游逐条对拍）。
fn note_manage_runstop(flags: &mut BTreeSet<String>, canonical: &str) -> Result<()> {
    let (previous, text) = if canonical == "--run" {
        ("--stop", "Cannot both Stop and Run an array")
    } else {
        ("--run", "Cannot both Run and Stop an array")
    };
    if flags.contains(previous) {
        return Err(RaidError::Command {
            code: 2,
            stderr: format!("mdadm: {text}\n"),
        });
    }
    flags.insert(canonical.to_string());
    Ok(())
}

/// 记录 misc 动作的 devmode。上游设备名是在解析到它的那一刻拿走当时的 devmode
/// （mdadm.c:353 `dv->disposition = devmode`），所以写在设备名之后的动作只改 devmode、
/// 不再改分派；设备名之前的最后一个动作才是实际执行的那一个。`seen` 则不论设备名
/// 有没有出现过都跟着 devmode 走，给 `device_misc_actions` 当快照用。
fn note_misc_action(
    current: &mut Option<Mode>,
    devmode: &mut Option<MiscDevmode>,
    action: &mut Option<String>,
    seen: &mut Option<String>,
    devices: &[String],
    next: Mode,
    spelling: &str,
) -> Result<()> {
    let Some(existing) = *current else {
        *current = Some(next);
        if MdCommand::is_misc_mode(next) {
            *devmode = misc_devmode_of(next, spelling);
            *seen = Some(canonical_long(spelling));
            if devices.is_empty() {
                *action = Some(canonical_long(spelling));
            }
        }
        return Ok(());
    };
    if !MdCommand::is_misc_mode(existing) || !MdCommand::is_misc_mode(next) {
        *current = Some(next);
        return Ok(());
    }
    if let Some(record) = misc_devmode_of(next, spelling) {
        // mdadm.c:1022-1034：--udev-rules 不在 mdadm.c:956-975 的 `-E` 冲突名单里，它
        // 自己的门只 pr_err 不退出，然后把 devmode 收为 UdevRules（设备名接下来按
        // mdadm.c:1871-1967 的开放缺省分支走 open_mddev）。
        if record.is_udev_rules() {
            if devmode.is_some_and(|previous| !previous.is_udev_rules()) {
                note_parse("mdadm: --udev-rules must be the only option.\n");
            }
            *devmode = Some(record);
            *seen = Some(canonical_long(spelling));
            if devices.is_empty() {
                *current = Some(next);
                *action = Some(canonical_long(spelling));
            }
            return Ok(());
        }
        if let Some(previous) = *devmode {
            if previous.0 != record.0
                && (previous.is_examine() || (record.is_examine() && !previous.is_query()))
            {
                let other = if previous.is_examine() {
                    spelling.to_string()
                } else {
                    previous.tail()
                };
                return Err(examine_conflict(&other));
            }
        }
        *devmode = Some(record);
        *seen = Some(canonical_long(spelling));
        // 分派跟着 devmode 走，所以只有带 devmode 的动作才能改写候选 Mode；`--misc`
        // 不带，它只能在没有其它 misc 动作时把模式定下来（None 分支已处理）。
        if devices.is_empty() {
            *current = Some(next);
            *action = Some(canonical_long(spelling));
        }
    }
    Ok(())
}

/// ReadMe.c:91-230：几个常用长选项的等价短选项，只用于还原上游的 `option -%c` 文案；
/// 有歧义的（-f 在 monitor 是 --daemonise、--bitmap 在部分短选项表里是 --brief）不列。
fn short_equivalent(canonical: &str) -> Option<char> {
    match canonical {
        "--run" => Some('R'),
        "--stop" => Some('S'),
        "--readonly" => Some('o'),
        "--readwrite" => Some('w'),
        "--scan" => Some('s'),
        "--export" => Some('Y'),
        "--test" => Some('t'),
        "--delay" => Some('d'),
        "--oneshot" => Some('1'),
        "--pid-file" => Some('i'),
        "--syslog" => Some('y'),
        "--array-size" => Some('Z'),
        "--fail" => Some('f'),
        "--add" => Some('a'),
        "--remove" => Some('r'),
        _ => None,
    }
}

/// mdadm.c:241-255：只在模式未定时才把模式设成 MISC 的那批选项，候选里对应
/// stop/wait/wait-clean/zero-superblock 四个枚举（`--run` 不是模式，另有判定）。
fn is_conditional_mode_option(mode: Mode) -> bool {
    matches!(
        mode,
        Mode::Stop | Mode::Wait | Mode::WaitClean | Mode::ZeroSuperblock
    )
}

fn mode_family(mode: Mode) -> &'static str {
    match mode {
        Mode::Create => "create",
        Mode::Build => "build",
        Mode::Assemble => "assemble",
        Mode::Incremental => "incremental",
        Mode::Manage => "manage",
        Mode::Grow => "grow",
        Mode::Monitor => "monitor",
        Mode::AutoDetect => "auto-detect",
        _ => "misc",
    }
}

/// 上游 map_num_s(modes, mode)（maps.c:111-121）只有九个模式名，misc 是 MISC 模式的
/// 名字；候选把 detail/examine/query/stop/wait/action 拆成了独立枚举，报错文案要收回
/// “misc”，否则 `--examine --build` 这类组合的第二句模式名就对不上。
fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Create => "create",
        Mode::Build => "build",
        Mode::Assemble => "assemble",
        Mode::Manage => "manage",
        Mode::Grow => "grow",
        Mode::Monitor => "monitor",
        Mode::AutoDetect => "auto-detect",
        Mode::Incremental => "incremental",
        _ => "misc",
    }
}

fn canonical_short(character: char, mode: Option<Mode>, table: ShortTable) -> String {
    let name = match character {
        // 模式无关的公共短选项。
        'v' => "--verbose",
        'q' => "--quiet",
        'h' => "--help",
        'Y' => "--export",
        't' => "--test",
        's' => "--scan",
        'R' => "--run",
        'o' => "--readonly",
        'w' => "--readwrite",
        // mdadm.c:407-415：-W 在 create/build/manage 里是 --writemostly 的别名（misc 家族
        // 才是 --wait，assemble/grow/incremental/monitor 由模式门直接拒掉）。
        'W' if matches!(mode, Some(Mode::Create | Mode::Build | Mode::Manage)) => "--writemostly",
        'f' if table == ShortTable::Monitor => "--daemonise",
        // mdadm.c:910-917 的 devmode='f' 组同时收 O(MANAGE,'f') 与 O(INCREMENTAL,'f')，
        // 两边都是“把这台盘判坏并摘掉”；INCREMENTAL 的长写法 --force 不在表里（657-667），
        // 只有短 -f 走这条别名。
        'f' if matches!(mode, Some(Mode::Manage | Mode::Incremental)) => "--fail",
        'f' => "--force",
        // 上游 -b 在 create/build/assemble/grow/manage 里是带值的 --bitmap，其它模式是 --brief。
        'b' if matches!(table, ShortTable::Bitmap | ShortTable::BitmapAuto) => "--bitmap",
        'b' => "--brief",
        // 上游 -a 在 create/build/assemble/incremental 里是带值的 --auto，其它模式是 --add。
        'a' if table == ShortTable::BitmapAuto => "--auto",
        'a' => "--add",
        'r' if table == ShortTable::Monitor => "--increment",
        // mdadm.c:1147 的 O(INCREMENTAL,'r') 不是 --remove，它和 --rebuild-map 同处理。
        'r' if mode == Some(Mode::Incremental) => "--rebuild-map",
        'r' => "--remove",
        'p' if table == ShortTable::Monitor => "--program",
        'p' => "--layout",
        // 上游 switch 的是 (mode<<16)|opt，MISC=0，所以 -c 在未定模式时也算 MISC：
        // O(ASSEMBLE/INCREMENTAL/MISC/MONITOR,'c') 是 --config（mdadm.c:796-802），只有
        // O(GROW/CREATE/BUILD,'c') 是 --chunk（mdadm.c:369-373）。
        'c' if !matches!(
            mode,
            Some(Mode::Create) | Some(Mode::Build) | Some(Mode::Grow)
        ) =>
        {
            "--config"
        }
        'c' => "--chunk",
        // 上游 monitor 专属：-m/--mail、-d/--delay、-i/--pid-file、-y/--syslog、-1/--oneshot。
        // 上游 -m 只在 MONITOR 表里是 --mail（O(MONITOR,'m')），其余能过模式门的
        // 只有 ASSEMBLE，那里它是 --super-minor 的短拼写（mdadm.c:704）。
        'm' if mode == Some(Mode::Monitor) => "--mail",
        'm' => "--super-minor",
        'd' => "--delay",
        'i' => "--pid-file",
        'y' => "--syslog",
        '1' => "--oneshot",
        'l' => "--level",
        'n' => "--raid-devices",
        'x' => "--spare-devices",
        'e' => "--metadata",
        'u' => "--uuid",
        'N' => "--name",
        'z' => "--size",
        'Z' => "--array-size",
        'U' => "--update",
        'k' => "--consistency-policy",
        _ => return format!("-{character}"),
    };
    name.to_string()
}

fn is_manage_trigger(flag: &str) -> bool {
    matches!(
        flag,
        "--add" | "--add-spare" | "--remove" | "--fail" | "--replace" | "--re-add" | "--with"
    )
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
            | "--with"
            | "--auto-detect"
            | "--detail-platform"
            | "--monitor"
            | "--follow"
            | "--oneshot"
            | "--no-sharing"
            | "--syslog"
            | "--daemonise"
            | "--no-devices"
            | "--offroot"
            | "--invalid-backup"
            | "--freeze-reshape"
            | "--write-zeroes"
            | "--add-journal"
            | "--cluster-confirm"
            | "--rebuild-map"
            | "--udev-rules"
            | "--write-behind"
            | "--sparc2.2"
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
            | "--with"
            | "--re-add"
            | "--readonly"
            | "--zero-superblock"
    )
}

fn short_option_takes_value(character: char, table: ShortTable) -> bool {
    // 上游 short_options 基表的带值集合是 N U Z c d e i k l m n p u x z（-U 在上游表里
    // 没有冒号，但 --update 实际需要值：两侧都只能以退出码 2 结束，候选按带值解析）。
    let base = matches!(
        character,
        'N' | 'Z' | 'U' | 'c' | 'd' | 'e' | 'i' | 'k' | 'l' | 'm' | 'n' | 'p' | 'u' | 'x' | 'z'
    );
    match table {
        ShortTable::Base => base,
        // 上游 short_bitmap_options：-b 从 --brief 变成带值的 --bitmap。
        ShortTable::Bitmap => base || character == 'b',
        // 上游 short_bitmap_auto_options：再加一个带值的 -a（--auto）。
        ShortTable::BitmapAuto => base || matches!(character, 'b' | 'a'),
        // 上游 short_monitor_options：-r 从 --remove 变成带值的 --increment。
        ShortTable::Monitor => base || character == 'r',
    }
}

/// 把 `misc_action`/`device_misc_actions` 里的上游 disposition 名还原成候选的独立
/// Mode，供 native::misc_per_device 逐台分派使用；`-R/-o/-w/--dump/--restore` 这些
/// 不改变模式的动作返回 None，让调用方继续留在 MISC。
pub fn misc_action_mode(action: &str) -> Option<Mode> {
    mode_from_long(action)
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
        // mdadm.c:225-226 + 329：--auto-detect 属于“定完模式就 continue”那一批。
        "--auto-detect" => Some(Mode::AutoDetect),
        "--misc" => Some(Mode::Misc),
        // mdadm.c:248/969：--detail-platform 属于 newmode 那一批（模式未定时进 MISC），
        // 并且会把 devmode 设成 DetailPlatform，所以它跟 -R/-o/-w 一样是 misc 动作。
        "--detail-platform" => Some(Mode::Misc),
        // mdadm.c:253：--udev-rules 同样只在模式未定时把模式定成 MISC。
        "--udev-rules" => Some(Mode::Misc),
        "--zero-superblock" => Some(Mode::ZeroSuperblock),
        "--examine-badblocks" => Some(Mode::ExamineBadblocks),
        "--examine-bitmap" => Some(Mode::ExamineBitmap),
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
        'S' => Some(Mode::Stop),
        'X' => Some(Mode::ExamineBitmap),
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

    /// 上游把大量取值/模式门放在 getopt 阶段（mdadm.c:1185-1192），候选也一样在
    /// parse() 里就返回错误；这个 helper 合并 parse 与 validate，只关心最终拒绝。
    fn rejection(items: &[&str]) -> Option<RaidError> {
        let argv = items
            .iter()
            .map(|item| (*item).to_string())
            .collect::<Vec<_>>();
        match MdCommand::parse(&argv) {
            Err(error) => Some(error),
            Ok(command) => command.validate().err(),
        }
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
    fn parses_incremental_force_aliases() {
        // mdadm.c:910-917：INCREMENTAL 只从 devmode='f' 那一组里拿到 'f'，所以短 -f 是
        // --fail 的别名；长 --force 不在 657-667 的名单里，落 mdadm.c:1183-1191 退 2。
        for spelling in ["-f", "--remove", "--fail"] {
            let command = parse(&["--incremental", spelling, "loop3"]);
            assert_eq!(command.mode, Some(Mode::Incremental));
            assert!(
                command.is_flag("--fail") || command.is_flag("--remove"),
                "{spelling} 不该被当成 --force"
            );
            assert!(!command.is_flag("--force"), "{spelling} 不该置 --force");
            command.validate().unwrap();
        }

        let error = MdCommand::parse(&[
            "--incremental".into(),
            "--force".into(),
            "/dev/loop3".into(),
        ])
        .unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --force not valid in incremental mode"));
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
        assert!(error.to_string().contains("unrecognized option"));
    }

    #[test]
    fn parses_auto_as_scanning_assembly() {
        // mdadm.c:316：--auto 不建模式，写在最前就是一句 “cannot be the first option.”
        // 加 exit(2)；要扫描装配得先给 --assemble。
        let first = MdCommand::parse(&["--auto=md".into()]).unwrap_err();
        assert_eq!(first.exit_code(), 2);
        assert!(first
            .to_string()
            .contains("--auto does not set the mode, and so cannot be the first option."));

        let command = parse(&["--assemble", "--auto=md", "--scan"]);
        assert_eq!(command.mode, Some(Mode::Assemble));
        assert!(command.is_flag("--scan"));
        assert_eq!(command.option("--auto"), Some("md"));
        command.validate().unwrap();
    }

    /// config.c:397-441 parse_auto(str, msg, 0)：命令行支（config==0）的五个关键字与
    /// 尾部可选数字，数字进高位当分区个数。
    #[test]
    fn auto_flag_matches_parse_auto() {
        assert_eq!(auto_flag(""), Some(2));
        assert_eq!(auto_flag("no"), Some(1));
        assert_eq!(auto_flag("YES"), Some(2));
        assert_eq!(auto_flag("md"), Some(3));
        assert_eq!(auto_flag("md12"), Some(3 | (12 << 3)));
        assert_eq!(auto_flag("md-12"), Some(3 | (12 << 3)));
        assert_eq!(auto_flag("mdp"), Some(4 | (4 << 3)));
        assert_eq!(auto_flag("p5"), Some(6 | (5 << 3)));
        assert_eq!(auto_flag("partitions4"), Some(6 | (4 << 3)));
        // atoi() 算出 0 时顶回 1（config.c:417-418）。
        assert_eq!(auto_flag("md-0"), Some(3 | (1 << 3)));
        // 纯数字没有关键字，“p”/“part” 以外的前缀也认不出来。
        assert_eq!(auto_flag("8"), None);
        assert_eq!(auto_flag("mdx"), None);
        assert_eq!(auto_flag("px"), None);
        // 同一个门在解析期就是 exit(2) 的 “--auto flag arg of … unrecognised”。
        let error = MdCommand::parse(&["--create".into(), "/dev/md0".into(), "--auto=mdx".into()])
            .unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains("--auto flag arg of \"mdx\" unrecognised"));
    }

    #[test]
    fn tracks_ordered_operations_for_mixed_manage_commands() {
        // 上游 ReadMe.c:146 的拼写是 --write-mostly（无值），候选把它规范化成内部
        // 规范名 --writemostly，所以 argv 只能写带连字符的那个。
        let command = parse(&[
            "--manage",
            "/dev/md0",
            "--add",
            "--write-mostly",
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
            "--write-mostly",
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
    fn manage_runstop_options_keep_the_manage_mode() {
        // mdadm.c:241-255：-R/-S 只在模式未定时才把模式定成 MISC；MANAGE 下它们是
        // c.runstop 的两次赋值（mdadm.c:935/945），模式不变，所以
        // `--manage ARRAY --stop` 走的是 mdadm.c:1293 的 open_mddev 前置而不是 euid 门。
        for spelling in ["--stop", "-S"] {
            let command = parse(&["--manage", "/dev/md0", spelling]);
            assert_eq!(command.mode, Some(Mode::Manage));
            assert!(command.flags.contains("--stop"));
            assert_eq!(command.misc_action, None);
        }
        let run = parse(&["--manage", "/dev/md0", "--run"]);
        assert_eq!(run.mode, Some(Mode::Manage));
        assert!(run.flags.contains("--run"));
        // mdadm.c:718/417：MANAGE 的 --readonly 只置 c.readonly=1，--readwrite 只清
        // writemostly，两者都不设 devmode、不改模式。
        let rw = parse(&["--manage", "/dev/md0", "--readwrite"]);
        assert_eq!(rw.mode, Some(Mode::Manage));
        assert_eq!(rw.misc_action, None);
        assert!(rw.flags.contains("--readwrite"));
        // mdadm.c:939-950：两句冲突文案的语序跟着后到的那个选项走。
        let stop_then_run = rejection(&["--manage", "/dev/md0", "--stop", "--run"]).unwrap();
        assert_eq!(stop_then_run.exit_code(), 2);
        assert!(stop_then_run
            .to_string()
            .contains("Cannot both Stop and Run an array"));
        let run_then_stop = rejection(&["--manage", "/dev/md0", "-R", "-S"]).unwrap();
        assert_eq!(run_then_stop.exit_code(), 2);
        assert!(run_then_stop
            .to_string()
            .contains("Cannot both Run and Stop an array"));
        // MISC 模式下 -S 仍是 devmode（mdadm.c:960-1013），不会走进这套门。
        let misc = parse(&["--stop", "/dev/md0"]);
        assert_eq!(misc.mode, Some(Mode::Stop));
    }

    #[test]
    fn tracks_flags_for_subsequent_member_devices() {
        let command = parse(&[
            "--create",
            "/dev/md0",
            "--level=raid1",
            "--raid-devices=2",
            "--write-mostly",
            "/dev/sdb",
            "/dev/sdc",
        ]);
        assert!(command.device_has_flag("/dev/sdb", "--writemostly"));
        assert!(command.device_has_flag("/dev/sdc", "--writemostly"));
    }

    #[test]
    fn rejects_known_but_unimplemented_options() {
        // --write-zeroes 在 CREATE 选项表里（mdadm.c:1802），但候选尚未实现落盘。
        let command = parse(&[
            "--create",
            "/dev/md0",
            "-l",
            "raid1",
            "-n",
            "2",
            "--write-zeroes",
            "missing",
            "missing",
        ]);
        assert!(command
            .validate()
            .unwrap_err()
            .to_string()
            .contains("暂不支持选项 --write-zeroes"));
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
        // 越界组合在 mdadm.c:1185-1192 的兼容表里就退了（VM g32/g33 实测）。
        let error = rejection(&["--detail", "--no-degraded", "/dev/md0"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --no-degraded not valid in misc mode"));
        let error = rejection(&["--examine", "--no-degraded", "/dev/sda1"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --no-degraded not valid in misc mode"));
        // --array-size 只有 GROW 收（mdadm.c:450 只有 O(GROW,'Z')），CREATE 给出
        // 就落到 mdadm.c:1183 的 “:option … not valid in create mode” exit 2。
        let error = rejection(&[
            "--create",
            "/dev/md0",
            "--level=1",
            "--raid-devices=2",
            "/dev/sda",
            "/dev/sdb",
            "--array-size=1024",
        ])
        .unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --array-size not valid in create mode"));
        assert!(parse(&["--detail", "/dev/md0", "--brief"])
            .validate()
            .is_ok());
        // 上游 mdadm.c:140：--brief 是模式无关标记，其它模式接受但用不上。
        assert!(parse(&[
            "--create",
            "/dev/md0",
            "--level=1",
            "--raid-devices=2",
            "--brief",
            "/dev/sda",
            "/dev/sdb",
        ])
        .validate()
        .is_ok());
        assert!(parse(&["--examine-badblocks", "--brief", "/dev/sda1"])
            .validate()
            .is_ok());
        // --detail-platform 是 misc 动作，与 --detail 同族且最后胜出（mdadm.c:956-975
        // 的 `-E` 冲突组不含它），所以能被接受。
        assert!(parse(&["--detail", "/dev/md0", "--detail-platform"])
            .validate()
            .is_ok());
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
        // 其余 misc 家族（含 -S/-D/-E/manage）的 --config 也已放行，跟上游一样走
        // config.c 的同一条取文件路径。
        let examine = parse(&["--examine", "--scan", "--config=/tmp/x.conf"]);
        examine.validate().unwrap();
        assert_eq!(examine.option("--config"), Some("/tmp/x.conf"));
        // 短拼写 -c 只在 create/build/grow 里是 --chunk（mdadm.c:369-373），其余是
        // --config（mdadm.c:796-802）。
        let detail = parse(&["--detail", "-c", "/tmp/x.conf", "/dev/md0"]);
        assert_eq!(detail.option("--config"), Some("/tmp/x.conf"));
        let manage = parse(&[
            "--manage",
            "/dev/md0",
            "-c",
            "/tmp/x.conf",
            "--add",
            "/dev/sdb",
        ]);
        assert_eq!(manage.option("--config"), Some("/tmp/x.conf"));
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
    fn super_user_gate_keeps_the_upstream_exemptions() {
        // 非 root 时门的返回值：放行是空串，拦住是 mdadm.c:1370 那句。
        let gate = |args: &[&str]| -> String {
            match parse(args).validate_super_user(1000) {
                Ok(()) => String::new(),
                Err(RaidError::Command { stderr, .. }) => stderr,
                Err(other) => other.to_string(),
            }
        };
        const BLOCKED: &str = "mdadm: must be super-user to perform this action\n";
        // `mode == MISC && devmode == 'E'`：只有纯 --examine（-E/--examine）。
        assert_eq!(gate(&["--examine", "/dev/sda1"]), "");
        assert_eq!(gate(&["-E", "--scan"]), "");
        // `mode == MONITOR && spare_sharing == 0`：-1/--oneshot 与 --no-sharing。
        assert_eq!(gate(&["--monitor", "--scan", "-1"]), "");
        assert_eq!(gate(&["--monitor", "--no-sharing", "/dev/md0"]), "");
        assert_eq!(gate(&["--monitor", "--scan"]), BLOCKED);
        // 其余全部要 root：同样是 misc 家族，但 devmode 不是 'E'（VM g67 普通用户轮实测）。
        assert_eq!(gate(&["-X", "/tmp/bitmap"]), BLOCKED);
        assert_eq!(gate(&["--examine-badblocks", "/dev/sda1"]), BLOCKED);
        assert_eq!(gate(&["--detail", "/dev/md0"]), BLOCKED);
        assert_eq!(gate(&["/dev/md0"]), BLOCKED);
        assert_eq!(gate(&["--wait", "/dev/md0"]), BLOCKED);
        // 以及四个会真碰内核的模式。
        assert_eq!(
            gate(&["--create", "/dev/md0", "--level=raid1", "-n", "2", "a", "b"]),
            BLOCKED
        );
        assert_eq!(gate(&["--assemble", "/dev/md0", "a"]), BLOCKED);
        assert_eq!(gate(&["--incremental", "--scan", "--run"]), BLOCKED);
        // --stop/--run 是 MISC 的 devmode，open_mddev 在 misc_list（mdadm.c:1901）里，
        // 那是模式 switch 内部 → 非 root 先碰 1366 的门（g67 普通用户轮实测）。
        assert_eq!(gate(&["--stop", "/dev/md999"]), BLOCKED);
        // root 下门不存在。
        assert!(parse(&["--detail", "/dev/md0"])
            .validate_super_user(0)
            .is_ok());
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
        // getopt 阶段的三句上游文案（ReadMe.c:109 usage + exit(2)）在候选里都是
        // RaidError::Command{code:2}，不再是候选自己的中文 Usage 错误。
        let unknown =
            MdCommand::parse(&["--detail".into(), "--not-a-real-option".into()]).unwrap_err();
        assert_eq!(unknown.exit_code(), 2);
        assert!(unknown
            .to_string()
            .contains("mdadm: unrecognized option '--not-a-real-option'"));

        let missing = MdCommand::parse(&["--create".into(), "/dev/md0".into(), "--level".into()])
            .unwrap_err();
        assert_eq!(missing.exit_code(), 2);
        assert!(missing
            .to_string()
            .contains("mdadm: option '--level' requires an argument"));

        // --add 在 MISC 表里是 no_argument（ReadMe.c:160），带 `=` 就退 2。
        let add = MdCommand::parse(&[
            "--detail".into(),
            "--add=/dev/sda".into(),
            "/dev/md0".into(),
        ])
        .unwrap_err();
        assert_eq!(add.exit_code(), 2);
        assert!(add
            .to_string()
            .contains("mdadm: option '--add' doesn't allow an argument"));

        // 上游 mdadm.c:241 只在还没有模式时让 --run 建模式，所以 --detail 之后
        // 再给 --run 不会冲突，候选同样接受。
        let run = parse(&["--detail", "--run", "/dev/md0"]);
        assert!(run.is_flag("--run"));
        run.validate().unwrap();
    }

    #[test]
    fn run_and_incremental_scan_and_fail_are_manage_and_incremental_shapes() {
        // mdadm.c:960 的 `case O(MISC,'R')`：单独的 --run 属于 misc 动作族，不是 manage。
        let command = parse(&["--run", "/dev/md0"]);
        assert_eq!(command.mode, Some(Mode::Misc));
        assert_eq!(command.array().unwrap(), "/dev/md0");
        assert!(command.member_devices().is_empty());
        command.validate().unwrap();

        // --incremental --scan 必须带 --run（上游 mdadm.c:1659），识别层不拦。
        let scan = parse(&["--incremental", "--scan", "--run"]);
        assert_eq!(scan.mode, Some(Mode::Incremental));
        scan.validate().unwrap();

        // --incremental --fail <dev> 是上游的 IncrementalRemove（mdadm.c:912）。
        let remove = parse(&["--incremental", "--fail", "sdb"]);
        assert_eq!(remove.mode, Some(Mode::Incremental));
        remove.validate().unwrap();
    }

    #[test]
    fn bitmap_options_follow_upstream_parse_stage_errors() {
        // 上游 mdadm.c:1091-1146 的取值错误全部退 2，并逐字照抄两行提示。
        fn create<'a>(args: &'a [&'a str]) -> Vec<&'a str> {
            // 上游 CREATE 缺 -n 时先报 “no raid-devices specified.”（mdadm.c:1361），
            // 这里要测的是位图分支，所以把 -n 固定在基础参数里。
            let mut all = vec!["--create", "/dev/md0", "--level=raid1", "--raid-devices=2"];
            all.extend_from_slice(args);
            all.extend_from_slice(&["/dev/sda", "/dev/sdb"]);
            all
        }
        let command = parse(&create(&["--bitmap=none"]));
        command.validate().unwrap();
        let command = parse(&create(&["--bitmap=internal"]));
        command.validate().unwrap();
        let command = parse(&create(&[
            "--bitmap=internal",
            "--bitmap-chunk=128M",
            "--delay=10",
        ]));
        command.validate().unwrap();
        let command = parse(&create(&["--bitmap=internal", "--write-behind"]));
        assert_eq!(
            command.options("--write-behind").first().copied(),
            Some("256")
        );
        command.validate().unwrap();

        let command = parse(&create(&["--bitmap=bogus"]));
        let error = command.validate().unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains(
            "mdadm: bitmap file must contain a '/', or be 'internal', or be 'clustered', or 'none'\n       not 'bogus'"
        ));

        // 上游用 strcmp 认 internal/none/clustered，大写拼写落到“必须是文件名”
        // 那一支，同样退 2。
        let command = parse(&create(&["--bitmap=NONE"]));
        let error = command.validate().unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains("not 'NONE'"));

        let command = parse(&create(&["--bitmap=none", "--bitmap=internal"]));
        let error = command.validate().unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains("mdadm: bitmap cannot be set twice. Second value: internal."));

        // 其它模式不接受 --bitmap：MISC 名单里没有 Bitmap（mdadm.c:1185-1192），退 2。
        let error = rejection(&["--detail", "/dev/md0", "--bitmap=internal"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --bitmap not valid in misc mode"));

        // mdadm.c:1477-1488：BUILD 先查 --raid-devices（mdadm.c:1476），再查位图取值，
        // 所以这里必须给全 -n，才能撞到 “'internal' and 'clustered' …” 那句 rv|=1。
        let command = parse(&[
            "--build",
            "/dev/md0",
            "--level=raid1",
            "--raid-devices=2",
            "--bitmap=internal",
            "/dev/sda",
            "/dev/sdb",
        ]);
        let error = command.validate().unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .contains("mdadm: 'internal' and 'clustered' bitmaps not supported with --build"));

        // cluster-md 的 CREATE 在 mdadm.c:1346-1352 先卡在“拿不到集群名”
        // （--bitmap=clustered 会把 c.nodes 兜到 4），给了 --home-cluster 才轮到
        // mdadm.c:1380-1385 的 dlm 锁；外部位图文件路径则由 create/build/grow
        // 走 CreateBitmap + SET_BITMAP_FILE（mdadm.c:1102 的 strchr(optarg,'/')）。
        let error = parse(&create(&["--bitmap=clustered"]))
            .validate()
            .unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .contains("mdadm: The md can't get cluster name"));
        let error = parse(&create(&["--bitmap=clustered", "--home-cluster=c1"]))
            .validate()
            .unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .contains("mdadm: Something wrong with dlm library"));
        for argv in [
            create(&["--bitmap=/var/tmp/bitmap"]),
            vec![
                "--build",
                "/dev/md0",
                "--level=raid1",
                "--raid-devices=2",
                "--bitmap=/var/tmp/bitmap",
                "/dev/sda",
                "/dev/sdb",
            ],
            vec!["--grow", "/dev/md0", "--bitmap=/var/tmp/bitmap"],
        ] {
            assert!(
                parse(&argv).validate().is_ok(),
                "{argv:?} 应该接受外部位图路径"
            );
        }

        // mdadm.c:1121：--bitmap-chunk 必须是 2 的幂（按扇区算），后缀大小写敏感。
        for value in ["3", "64KB", "0"] {
            let command = parse(&create(&[
                "--bitmap=internal",
                &format!("--bitmap-chunk={value}"),
            ]));
            let error = command.validate().unwrap_err();
            assert_eq!(error.exit_code(), 2, "{value}");
            assert!(error
                .to_string()
                .contains(&format!("mdadm: invalid bitmap chunksize: {value}")));
        }

        // mdadm.c:1135-1146：--write-behind 范围 0..16383，越界退 2。
        let command = parse(&create(&["--bitmap=internal", "--write-behind=20000"]));
        let error = command.validate().unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains(
            "mdadm: Invalid value for maximum outstanding write-behind writes: 20000.\n\tMust be between 0 and 16383."
        ));
        // mdadm.c:1471/1516：没给位图时 write-behind 退 1。
        let command = parse(&create(&["--write-behind=8"]));
        let error = command.validate().unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .contains("mdadm: write-behind mode requires a bitmap."));

        // mdadm.c:847-857：--delay 属于 monitor/create/build/grow，<1 退 2。
        let command = parse(&create(&["--bitmap=internal", "--delay=0"]));
        let error = command.validate().unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains("mdadm: invalid delay: 0"));
        let error = rejection(&["--detail", "/dev/md0", "--delay=5"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --delay not valid in misc mode"));

        // --grow 的位图选项要能被识别（真正的位图增删在 native 层）。
        let command = parse(&[
            "--grow",
            "/dev/md0",
            "--bitmap=internal",
            "--bitmap-chunk=128M",
        ]);
        command.validate().unwrap();
        let command = parse(&["--grow", "/dev/md0", "--bitmap=none"]);
        command.validate().unwrap();
        // --assemble 只检查取值，internal/none/路径都放行，由 assemble() 按上游解析阶段文案处理。
        let command = parse(&["--assemble", "/dev/md0", "--bitmap=internal"]);
        command.validate().unwrap();
        // --bitmap 只属于 ASSEMBLE/BUILD/CREATE/GROW（mdadm.c:1048/1092/1094/1096），
        // INCREMENTAL 给出就落在 mdadm.c:1183 的兼容表错误。
        let error =
            rejection(&["--incremental", "--run", "--bitmap=internal", "/dev/sda"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --bitmap not valid in incremental mode"));
    }

    #[test]
    fn cluster_options_only_gate_on_mode_and_node_count() {
        // mdadm.c:612-622：O(ASSEMBLE|GROW|CREATE, Nodes) 与 O(CREATE|ASSEMBLE,
        // ClusterName)。两者都在 getopt 循环里判定（mdadm.c:1185-1192），所以比
        // mdadm.c:1346 的集群名门更早；VM g171 两侧逐字核对。
        let error = rejection(&["--detail", "/dev/md0", "--nodes=3"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --nodes not valid in misc mode"));
        let error = rejection(&["--grow", "/dev/md0", "--home-cluster=c1"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --home-cluster not valid in grow mode"));
        // mdadm.c:615-618：--nodes 的取值门也在解析期，且只看是否 >=2。
        for value in ["1", "0", "x"] {
            let error =
                rejection(&["--assemble", "/dev/md0", &format!("--nodes={value}")]).unwrap();
            assert_eq!(error.exit_code(), 2, "{value}");
            assert!(
                error.to_string().contains(&format!(
                    "clustered array needs two nodes at least: {value}"
                )),
                "{value}"
            );
        }
        // mdadm.c:624-627：集群名只卡长度，不查合法性；65 字节才退 2。
        let long = "c".repeat(65);
        let error =
            rejection(&["--assemble", "/dev/md0", &format!("--home-cluster={long}")]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains("mdadm: Cluster name too big."));
        // ASSEMBLE 的 --nodes 已被 Assemble.c:698 的 NodeNumUpdate 消费，不能再报“暂不
        // 支持”；CREATE/GROW 的 --nodes 在上游同样到不了执行期，候选也卡在集群门。
        let command = parse(&[
            "--assemble",
            "/dev/md0",
            "--update=nodes",
            "--nodes=3",
            "--home-cluster=c1",
        ]);
        command.validate().unwrap();
        let command = parse(&["--assemble", "/dev/md0", "--update=home-cluster"]);
        command.validate().unwrap();
        let error = parse(&["--assemble", "/dev/md0", "--update=nodes"])
            .validate()
            .unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .contains("mdadm: Please specify nodes number with --nodes"));
        // mdadm.c:1346-1352 早于 1356，但 --nodes 的取值门在更前面的 getopt 循环里：
        // `--update=nodes --nodes=1` 先退 “clustered array needs two nodes at least”。
        let error = rejection(&["--assemble", "/dev/md0", "--update=nodes", "--nodes=1"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains("mdadm: clustered array needs two nodes at least: 1"));
        // mdadm.c:1496-1502：CREATE 下 --nodes 必须配 --bitmap=clustered，且该门晚于
        // mdadm.c:1381 的 dlm 锁，所以 clustered 的 CREATE 始终拿不到这一句。
        let error = parse(&[
            "--create",
            "/dev/md0",
            "--level=raid1",
            "--raid-devices=2",
            "--bitmap=internal",
            "--nodes=3",
            "--home-cluster=c1",
            "/dev/sda",
            "/dev/sdb",
        ])
        .validate()
        .unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .contains("mdadm: --nodes argument only compatible with --bitmap=clustered"));
    }

    #[test]
    fn size_option_grammar_matches_upstream_parse_size() {
        // util.c:351 parse_size()：strtoll(base=10) 跳过前导空白但不接受尾随空白，后缀
        // 只认大写 K/M/G/T 和 s，无后缀按 KiB；0、负数、十六进制都是 INVALID_SECTORS。
        assert_eq!(parse_size_sectors("16384"), Some(32768));
        assert_eq!(parse_size_sectors(" 16384"), Some(32768));
        assert_eq!(parse_size_sectors("+64K"), Some(128));
        assert_eq!(parse_size_sectors("512s"), Some(512));
        assert_eq!(parse_size_sectors("4G"), Some(4 * 2048 * 1024));
        assert_eq!(parse_size_sectors("2T"), Some(2 * 2 * 1024 * 1024 * 1024));
        for value in [
            "4g", "0", "-1", "0x1000", "16384 ", "bogus", "1k", "4kb", "min",
        ] {
            assert_eq!(parse_size_sectors(value), None, "{value} 应判非法");
        }

        // VM 实测真值表（.state/size-grammar-probe.sh）：都是 exit(2) 且发生在碰设备之前。
        let create = |extra: &[&'static str]| -> Vec<&'static str> {
            let mut argv = vec!["--create", "/dev/md0", "--level=raid1", "--raid-devices=2"];
            argv.extend_from_slice(extra);
            argv.push("/dev/sda");
            argv.push("/dev/sdb");
            argv
        };
        for (args, expect) in [
            (create(&["--size=4g"]), "mdadm: invalid size: 4g\n"),
            (create(&["--size=1s"]), "mdadm: invalid size: 1s\n"),
            (create(&["--size=MAX"]), "mdadm: invalid size: MAX\n"),
            (create(&["--size=0"]), "mdadm: invalid size: 0\n"),
            (
                create(&["--chunk=4k"]),
                "mdadm: invalid chunk/rounding value: 4k\n",
            ),
            (
                create(&["--chunk=3s"]),
                "mdadm: invalid chunk/rounding value: 3s\n",
            ),
            (
                create(&["--chunk=1"]),
                "mdadm: invalid chunk/rounding value: 1\n",
            ),
            (
                create(&["--data-offset=0"]),
                "mdadm: invalid data-offset: 0\n",
            ),
            (
                create(&["--size=64", "--size=32"]),
                "mdadm: size may only be specified once. Second value is 32.\n",
            ),
            (
                create(&["--chunk=64K", "--chunk=128K"]),
                "mdadm: chunk/rounding may only be specified once. Second value is 128K.\n",
            ),
            (
                create(&["--data-offset=8s", "--data-offset=16s"]),
                "mdadm: data-offset may only be specified one. Second value is 16s.\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--array-size=MAX"],
                "mdadm: invalid array size: MAX\n",
            ),
            // --size 的门是 GROW/CREATE/BUILD 共用的 mdadm.c:431-450，扇区下限 8 在
            // 折半之后算（--size=4 是 4KiB = 8 扇区，合法；--size=1 只有 2 扇区）。
            (
                vec!["--grow", "/dev/md0", "--size=0"],
                "mdadm: invalid size: 0\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--size=1"],
                "mdadm: invalid size: 1\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--size=1s"],
                "mdadm: invalid size: 1s\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--size=64", "--size=32"],
                "mdadm: size may only be specified once. Second value is 32.\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--array-size=0"],
                "mdadm: invalid array size: 0\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--array-size=64k"],
                "mdadm: invalid array size: 64k\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--array-size=0x2000"],
                "mdadm: invalid array size: 0x2000\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--array-size=64", "--array-size=128"],
                "mdadm: array-size may only be specified once. Second value is 128.\n",
            ),
            // --data-offset variable 只在 CREATE 生效，GROW 下走 parse_size 判非法。
            (
                vec!["--grow", "/dev/md0", "--data-offset=variable"],
                "mdadm: invalid data-offset: variable\n",
            ),
            // mdadm.c:598-609：parse_num 失败或 <=0 都是 invalid number，GROW 与 CREATE 同一条。
            (
                vec!["--grow", "/dev/md0", "--raid-devices=0"],
                "mdadm: invalid number of raid devices: 0\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--raid-devices=1x"],
                "mdadm: invalid number of raid devices: 1x\n",
            ),
            (
                vec!["--grow", "/dev/md0", "--raid-devices=-2"],
                "mdadm: invalid number of raid devices: -2\n",
            ),
        ] {
            // 候选把 getopt 阶段的校验集中在 parse() 里，--size 太小这类门不会走到
            // validate()，所以这里用 rejection() 合并两个阶段。
            let error = rejection(&args).unwrap_or_else(|| panic!("{args:?} 应该被拒"));
            assert_eq!(error.exit_code(), 2, "{args:?}");
            assert!(error.to_string().contains(expect), "{args:?} → {error}");
        }

        // 上游接受的写法必须同样接受：--size max、--chunk 非 2 的幂（由内核 RUN_ARRAY 拒）、
        // 前导空白、--data-offset variable、--array-size max。
        for args in [
            create(&["--size=max"]),
            create(&["--size= 16384"]),
            create(&["--chunk=100"]),
            create(&["--chunk=512s"]),
            create(&["--data-offset=variable"]),
            create(&["--data-offset=8s"]),
            vec!["--grow", "/dev/md0", "--array-size=max"],
            vec!["--grow", "/dev/md0", "--array-size=8s"],
            vec!["--grow", "/dev/md0", "--size=max"],
            vec!["--grow", "/dev/md0", "--size=4"],
            vec!["--grow", "/dev/md0", "--size=+10M"],
            vec!["--grow", "/dev/md0", "--raid-devices=1"],
        ] {
            assert!(rejection(&args).is_none(), "{args:?} 应该由上游接受");
        }

        // 上游的 big switch 用 O(mode,opt) 分发，--size 只被 CREATE/GROW/AUTODETECT
        // 那些模式认领，MISC 名单里没有它（mdadm.c:1185-1192），所以退 2。
        let error = rejection(&["--detail", "/dev/md0", "--size=4g"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --size not valid in misc mode"));
    }

    #[test]
    fn level_grammar_and_build_whitelist_match_upstream() {
        let create = |extra: &[&'static str]| -> Vec<&'static str> {
            let mut args = vec![
                "--create",
                "/dev/md0",
                "--raid-devices=2",
                "/dev/sda",
                "/dev/sdb",
            ];
            args.extend_from_slice(extra);
            args
        };
        // Create.c:541-543 的 “raid6 至少 4 盘” 也落在解析阶段，级别合法性那一轮要给它
        // 一套能过盘数门的参数。
        let create6 = |extra: &[&'static str]| -> Vec<&'static str> {
            let mut args = vec![
                "--create",
                "/dev/md0",
                "--raid-devices=4",
                "/dev/sda",
                "/dev/sdb",
                "/dev/sdc",
                "/dev/sdd",
            ];
            args.extend_from_slice(extra);
            args
        };
        // mdadm.c:485-505：先报重复、再报非法、最后是 BUILD 白名单，三句都用原始 optarg。
        for (args, expect) in [
            (
                create(&["--level=bogus"]),
                "mdadm: invalid raid level: bogus\n",
            ),
            (create(&["--level=2"]), "mdadm: invalid raid level: 2\n"),
            // err/error 在 faultmap 里，不在 pers[]，--level=err 上游同样拒。
            (create(&["--level=err"]), "mdadm: invalid raid level: err\n"),
            (
                create(&["--level=raid1", "--level=raid5"]),
                "mdadm: raid level may only be set once.  Second value is raid5.\n",
            ),
            (
                vec!["--build", "/dev/md0", "--level=raid5", "--raid-devices=3"],
                "mdadm: Raid level raid5 not permitted with --build.\n",
            ),
            (
                vec![
                    "--build",
                    "/dev/md0",
                    "--level=6",
                    "--raid-devices=4",
                    "/dev/sda",
                ],
                "mdadm: Raid level 6 not permitted with --build.\n",
            ),
            (
                vec![
                    "--build",
                    "/dev/md0",
                    "--level=container",
                    "--raid-devices=2",
                    "/dev/sda",
                ],
                "mdadm: Raid level container not permitted with --build.\n",
            ),
        ] {
            let error = parse(&args).validate().unwrap_err();
            assert_eq!(error.exit_code(), 2, "{args:?}");
            assert!(error.to_string().contains(expect), "{args:?} → {error}");
        }

        // maps.c:88-108 的全部合法拼写 CREATE 都认（包括 container）。
        for level in [
            "linear",
            "raid0",
            "0",
            "stripe",
            "raid1",
            "1",
            "mirror",
            "raid4",
            "4",
            "raid5",
            "5",
            "raid6",
            "6",
            "raid10",
            "10",
            "multipath",
            "mp",
            "faulty",
            "container",
        ] {
            let args: Vec<&'static str> = if matches!(level, "raid6" | "6") {
                create6(&["--level", level])
            } else {
                create(&["--level", level])
            };
            assert!(
                parse(&args).validate().is_ok(),
                "--create --level={level} 应该被上游接受"
            );
        }
        // mdadm.c:498-501 的 BUILD 白名单只留 0/linear/1/multipath/faulty/10 及其别名。
        for level in [
            "linear",
            "raid0",
            "0",
            "stripe",
            "raid1",
            "1",
            "mirror",
            "multipath",
            "mp",
            "faulty",
            "raid10",
            "10",
        ] {
            let args: Vec<&'static str> = vec![
                "--build",
                "/dev/md0",
                "--level",
                level,
                "--raid-devices=2",
                "/dev/sda",
                "/dev/sdb",
            ];
            assert!(
                parse(&args).validate().is_ok(),
                "--build --level={level} 应该在白名单内"
            );
        }
        // 不给 --level 时不走该 case（上游 Build.c:57 的 level==UnSet 分支）：
        // “a RAID level is needed to Build an array.” 退 1（VM g33 实测）。
        let error = rejection(&[
            "--build",
            "/dev/md0",
            "--raid-devices=2",
            "/dev/sda",
            "/dev/sdb",
        ])
        .unwrap();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .contains("mdadm: a RAID level is needed to Build an array."));
        assert!(parse(&create(&["--level=container"])).validate().is_ok());
    }

    #[test]
    fn create_count_and_layout_gates_follow_create_c() {
        // 只跑 validate()，不碰真设备：这几道门全在 Create.c:533-623 的纯语法段。
        let counted =
            |level: &'static str, count: usize, extra: &[&'static str]| -> Vec<&'static str> {
                let mut args: Vec<&'static str> = vec![
                    "--create",
                    "/dev/md0",
                    "--level",
                    level,
                    "--raid-devices",
                    Box::leak(count.to_string().into_boxed_str()),
                ];
                args.extend_from_slice(extra);
                args
            };
        // Create.c:540-543：raid6 少于 4 盘只报盘数，不给 “haven't given enough devices”。
        let error = rejection(&counted("raid6", 3, &["/dev/sda"])).unwrap();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .contains("at least 4 raid-devices needed for level 6"));
        // Create.c:544-547：上限 256，句子里不带 “at least”。
        let error = rejection(&counted("raid6", 257, &["/dev/sda"])).unwrap();
        assert!(error
            .to_string()
            .contains("no more than 256 raid-devices supported for level 6"));
        // Create.c:548-551：level>=4 才查 2 盘下限；raid5/2 不拒（VM g224 L16 的出发形状）。
        assert!(rejection(&counted("raid5", 2, &["/dev/sda", "/dev/sdb"])).is_none());
        // -n1 先撞上 mdadm.c:1320-1326 的 “unusual number of drives”（只有 --force 或
        // LEVEL_FAULTY 能躲过），所以要带上 --force 才轮到 Create.c:548。
        let error = rejection(&counted("raid5", 1, &["--force", "missing"])).unwrap();
        assert!(
            error
                .to_string()
                .contains("at least 2 raid-devices needed for level 5"),
            "{error}"
        );
        // 编号非正且不落在 mdadm.c:635-639（0/-1）区间里的级别才能走到 Create.c:552-555；
        // raid0/linear 在解析期就被 “spare-devices setting is incompatible” 拦下（exit 2）。
        for level in ["multipath", "faulty", "container"] {
            let error = rejection(&counted(level, 2, &["--spare-devices=1"])).unwrap();
            assert_eq!(error.exit_code(), 1, "{level}");
            assert!(
                error
                    .to_string()
                    .contains("This level does not support spare devices"),
                "{level} → {error}"
            );
        }
        // raid1 的 level=1 不进这道门（Create.c:552 只看 s->level）；三块列出的盘 = 2 raid + 1 spare。
        assert!(rejection(&counted(
            "raid1",
            2,
            &["--spare-devices=1", "/dev/sda", "/dev/sdb", "/dev/sdc"]
        ))
        .is_none());
        // Create.c:617-623：near×far 装不进 -n 就退，且排在设备数量核对之后，所
        // 以盘的个数要先给齐。
        let error = rejection(&counted(
            "raid10",
            3,
            &["--layout=n4", "/dev/sda", "/dev/sdb", "/dev/sdc"],
        ))
        .unwrap();
        assert!(error
            .to_string()
            .contains("that layout requires at least 4 devices"));
        for layout in ["f3", "o3"] {
            let error = rejection(&counted(
                "raid10",
                2,
                &["--layout", layout, "/dev/sda", "/dev/sdb"],
            ))
            .unwrap();
            assert!(
                error
                    .to_string()
                    .contains("that layout requires at least 3 devices"),
                "{layout} → {error}"
            );
        }
        // 正好装得下（3×1 == -n3）时必须放行到下一道门，不能把合法布局也拦掉。
        assert!(rejection(&counted(
            "raid10",
            3,
            &["--layout=n3", "/dev/sda", "/dev/sdb", "/dev/sdc"],
        ))
        .is_none());
    }

    /// mdadm.c:629-645（-x 的三门）与 mdadm.c:506-510（-x 在前、--level 在后）：上游是
    /// 单遍 getopt 循环，两句拒绝文案不同形，必须按 argv 次序判定。
    #[test]
    fn spare_devices_and_level_gates_follow_argv_order() {
        let create = |extra: &[&'static str]| -> Vec<&'static str> {
            let mut args = vec!["--create", "/dev/md0"];
            args.extend_from_slice(extra);
            args.extend_from_slice(&["/dev/sda", "/dev/sdb", "/dev/sdc"]);
            args
        };
        for (args, expect) in [
            // mdadm.c:635-639：-x 在后，文案是数字级别（s.level，不是 optarg）。
            (
                create(&["--raid-devices=2", "--level=0", "--spare-devices=1"]),
                "mdadm: spare-devices setting is incompatible with raid level 0\n",
            ),
            (
                create(&["--raid-devices=2", "--level=linear", "--spare-devices=1"]),
                "mdadm: spare-devices setting is incompatible with raid level -1\n",
            ),
            // mdadm.c:635 排在 parse_num 之前，所以门与数值无关：--spare-devices=0 同样出局。
            (
                create(&["--raid-devices=2", "--level=0", "--spare-devices=0"]),
                "mdadm: spare-devices setting is incompatible with raid level 0\n",
            ),
            // mdadm.c:506-510：-x 在前，文案是原始 optarg（别名 --spare-disks 同样命中）。
            (
                create(&["--raid-devices=2", "--spare-devices=1", "--level=0"]),
                "mdadm: raid level 0 is incompatible with spare-devices setting.\n",
            ),
            (
                create(&["--raid-devices=2", "--spare-disks=1", "--level=stripe"]),
                "mdadm: raid level stripe is incompatible with spare-devices setting.\n",
            ),
            // mdadm.c:630-634：`if (s.sparedisks)` 非零才算已设，文案带上次解析出的数字。
            (
                create(&[
                    "--raid-devices=2",
                    "--level=1",
                    "--spare-devices=1",
                    "--spare-devices=2",
                ]),
                "mdadm: spare-devices set twice: 1 and 2\n",
            ),
            // mdadm.c:640-644：lib.c 的 parse_num 不许负数与非数字尾巴。
            (
                create(&["--raid-devices=2", "--level=1", "--spare-devices=1x"]),
                "mdadm: invalid number of spare-devices: 1x\n",
            ),
            (
                create(&["--raid-devices=2", "--level=1", "--spare-devices=-2"]),
                "mdadm: invalid number of spare-devices: -2\n",
            ),
            // mdadm.c:488-497 的两道门在 getopt 循环里早于后来的 -x 令牌，候选的
            // validate_level() 在 validate 期，所以靠 “x” 分支里的门重放保持次序。
            (
                create(&["--raid-devices=2", "--level=bogus", "--spare-devices=junk"]),
                "mdadm: invalid raid level: bogus\n",
            ),
            (
                create(&[
                    "--raid-devices=2",
                    "--level=raid1",
                    "--level=raid5",
                    "--spare-devices=junk",
                ]),
                "mdadm: raid level may only be set once.  Second value is raid5.\n",
            ),
            // -x 只在 CREATE 有 case（mdadm.c:629），BUILD 先被模式门拦下。
            (
                vec!["--build", "/dev/md0", "--level=0", "--spare-devices=1"],
                ":option --spare-devices not valid in build mode",
            ),
        ] {
            // 这两道门分别在 parse 期（-x）与 validate 期（--level），rejection() 合并两侧。
            let error = rejection(&args).unwrap_or_else(|| panic!("{args:?} 应该被拒"));
            assert_eq!(error.exit_code(), 2, "{args:?}");
            assert!(error.to_string().contains(expect), "{args:?} → {error}");
        }

        // 允许备盘的级别不受这两道门影响（三块盘刚好满足 raid-devices=2 + spare=1）。
        for extra in [
            ["--raid-devices=2", "--level=1", "--spare-devices=1"].as_slice(),
            ["--raid-devices=2", "--spare-devices=1", "--level=mirror"].as_slice(),
            ["--raid-devices=3", "--level=1", "--spare-devices=0"].as_slice(),
        ] {
            let outcome = parse(&create(&extra)).validate();
            assert!(
                outcome.is_ok(),
                "{extra:?} 不该撞上 spare↔level 门：{:?}",
                outcome.err()
            );
        }
    }

    #[test]
    fn layout_grammar_matches_upstream_parse_stage() {
        let create = |extra: &[&'static str]| -> Vec<&'static str> {
            let mut args = vec![
                "--create",
                "/dev/md0",
                "--raid-devices=2",
                "/dev/sda",
                "/dev/sdb",
            ];
            args.extend_from_slice(extra);
            args
        };
        let raid10 = |layout: &'static str| -> Vec<&'static str> {
            vec![
                "--create",
                "/dev/md0",
                "--raid-devices=4",
                "--level=raid10",
                "--layout",
                layout,
                "/dev/sda",
                "/dev/sdb",
                "/dev/sdc",
                "/dev/sdd",
            ]
        };
        // mdadm.c:507-579：dup 先报，然后按 s.level 查表；全部 exit(2)，连 -n 门之前
        // 的 `--build --level=faulty --layout=bogus` 也是 2（VM g39 实测）。
        for (args, expect) in [
            (
                create(&["--level=raid5", "--layout=ls", "--layout=rs"]),
                "mdadm: layout may only be sent once.  Second value was rs\n",
            ),
            (
                create(&["--layout=ls", "--level=raid5"]),
                "mdadm: raid level must be given before layout.\n",
            ),
            (
                vec!["--build", "/dev/md0", "--raid-devices=2", "--layout=ls"],
                "mdadm: raid level must be given before layout.\n",
            ),
            (
                create(&["--level=raid5", "--layout=far"]),
                "mdadm: layout far not understood for raid5.\n",
            ),
            // maps.c:15-28 r0layout 只有 original/alternate/1/2/dangerous。
            (
                create(&["--level=raid0", "--layout=near"]),
                "mdadm: layout near not understood for raid0.\n",
            ),
            (
                create(&["--level=raid6", "--layout=original"]),
                "mdadm: layout original not understood for raid6.\n",
            ),
            // util.c:402-420 parse_layout_10 只认 n/f/o + 1..=200，全名与越界都拒。
            (raid10("near2"), "mdadm: layout for raid10 must be 'nNN', 'oNN' or 'fNN' where NN is a number, not near2\n"),
            (raid10("n0"), "mdadm: layout for raid10 must be 'nNN', 'oNN' or 'fNN' where NN is a number, not n0\n"),
            (raid10("n201"), "mdadm: layout for raid10 must be 'nNN', 'oNN' or 'fNN' where NN is a number, not n201\n"),
            (
                vec![
                    "--build",
                    "/dev/md0",
                    "--level=faulty",
                    "--raid-devices=2",
                    "/dev/sda",
                    "/dev/sdb",
                    "--layout=bogus",
                ],
                "mdadm: layout bogus not understood for faulty.\n",
            ),
            (
                create(&["--level=raid1", "--layout=ls"]),
                "mdadm: layout not meaningful for raid1 arrays.\n",
            ),
            // map_name() 用 strcmp，大小写敏感（maps.c:234-240）。
            (
                create(&["--level=raid5", "--layout=LS"]),
                "mdadm: layout LS not understood for raid5.\n",
            ),
        ] {
            let error = rejection(&args).unwrap_or_else(|| panic!("{args:?} 应该被拒"));
            assert_eq!(error.exit_code(), 2, "{args:?}");
            assert!(
                error.to_string().contains(expect),
                "{args:?} → {error} 缺少 {expect}"
            );
        }

        // 合法拼写放行：r5/r6 别名、r10 数字、faulty 表（maps.c:15-142、util.c:422-441）。
        // raid6 那一例要 4 盘才过得了 Create.c:541-543。
        for args in [
            create(&["--level=raid5", "--parity=left-asymmetric"]),
            create(&["--level=raid5", "--layout=ddf-N-restart"]),
            vec![
                "--create",
                "/dev/md0",
                "--raid-devices=4",
                "--level=raid6",
                "--layout=right-symmetric-6",
                "/dev/sda",
                "/dev/sdb",
                "/dev/sdc",
                "/dev/sdd",
            ],
            raid10("f2"),
            create(&["--level=raid0", "--layout=dangerous"]),
            vec![
                "--build",
                "/dev/md0",
                "--level=faulty",
                "--raid-devices=2",
                "--layout=wp",
                "/dev/sda",
                "/dev/sdb",
            ],
        ] {
            parse(&args)
                .validate()
                .unwrap_or_else(|error| panic!("{args:?} → {error}"));
        }

        // mdadm.c:513-522：GROW 只查重复，取值留给 Grow.c（`--grow --layout=far`
        // 在上游是 exit(1) 的 “layout not meaningful with this level”）。
        let grow = rejection(&["--grow", "/dev/md0", "--layout=ls", "--layout=rs"]).unwrap();
        assert_eq!(grow.exit_code(), 2);
        assert!(grow
            .to_string()
            .contains("mdadm: layout may only be sent once.  Second value was rs"));
        parse(&["--grow", "/dev/md0", "--layout=near2"])
            .validate()
            .unwrap();
    }

    #[test]
    fn upstream_long_option_aliases_share_their_canonical_name() {
        // 上游 ReadMe.c long_options[] 里共用同一个 val 的拼写都是真别名，必须全部识别。
        let create = parse(&[
            "-C",
            "/dev/md0",
            "--level=raid5",
            "--parity=left-asymmetric",
            "--raid-disks=3",
            "--spare-disks=1",
            "--rounding=512",
            "/dev/sda",
            "/dev/sdb",
            "/dev/sdc",
            "missing",
        ]);
        assert_eq!(create.option("--layout"), Some("left-asymmetric"));
        assert_eq!(create.option("--raid-devices"), Some("3"));
        assert_eq!(create.option("--spare-devices"), Some("1"));
        assert_eq!(create.option("--chunk"), Some("512"));
        create.validate().unwrap();

        let manage = parse(&["--manage", "/dev/md0", "--set-faulty", "/dev/sda"]);
        assert!(manage.is_flag("--fail"));
        manage.validate().unwrap();

        let monitor = parse(&["--monitor", "--scan", "--alert=/bin/true", "--daemonize"]);
        assert_eq!(monitor.mode, Some(Mode::Monitor));
        assert_eq!(monitor.option("--program"), Some("/bin/true"));
        assert!(monitor.is_flag("--daemonise"));
        monitor.validate().unwrap();

        // --homehost/--home-cluster 的上游拼写先归一到候选内部名，再按
        // mdadm.c:1329-1341 的 host 比较语义实现，assemble 照常放行。
        let homehost = parse(&["--assemble", "--scan", "--homehost=host1"]);
        assert_eq!(homehost.option("--home-host"), Some("host1"));
        homehost.validate().unwrap();
        let cluster = parse(&["--assemble", "--scan", "--home-cluster=c1"]);
        assert_eq!(cluster.option("--homecluster"), Some("c1"));
        cluster.validate().unwrap();
        // --daemonise 等 monitor 专属标记在其它模式给 mdadm.c:1185 的兼容表错误。
        let error = rejection(&["--detail", "/dev/md0", "--daemonize"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains(":option --daemonize not valid in misc mode"));
    }

    #[test]
    fn stop_and_badblock_modes_are_recognized_from_both_spellings() {
        // -S/--stop 以前报“未知选项”：--stop 是模式项而不是标记，短选项必须走模式通道。
        for args in [["-S", "/dev/md0"], ["--stop", "/dev/md0"]].iter() {
            let command = parse(args);
            assert_eq!(command.mode, Some(Mode::Stop));
            assert_eq!(command.array(), Some("/dev/md0"));
            command.validate().unwrap();
        }

        let bad = parse(&["--examine-badblocks", "/dev/sda1", "/dev/sdb1"]);
        assert_eq!(bad.mode, Some(Mode::ExamineBadblocks));
        assert_eq!(bad.member_devices(), vec!["/dev/sda1", "/dev/sdb1"]);
        bad.validate().unwrap();

        // -X 上游是 examine-bitmap 动作：候选只读解析位图超级块，没设备时报用法错误。
        let bitmap = parse(&["-X", "/dev/sda1"]);
        assert_eq!(bitmap.mode, Some(Mode::ExamineBitmap));
        assert_eq!(bitmap.member_devices(), vec!["/dev/sda1"]);
        bitmap.validate().unwrap();
        assert!(parse(&["--examine-bitmap"]).validate().is_err());
    }

    #[test]
    fn short_option_tables_follow_the_upstream_mode_switch() {
        // -b 在 short_bitmap_auto_options 里是带值的 --bitmap，在 base 表里仍是 --brief。
        let create = parse(&[
            "-C", "/dev/md0", "-l", "raid1", "-n2", "-b", "none", "/dev/sda", "/dev/sdb",
        ]);
        assert_eq!(create.option("--bitmap"), Some("none"));
        create.validate().unwrap();
        let detail = parse(&["-D", "-b", "/dev/md0"]);
        assert!(detail.is_flag("--brief"));
        assert_eq!(detail.option("--bitmap"), None);
        detail.validate().unwrap();

        // -a 在 assemble（auto 表）里带值成为 --auto，在 manage 里仍是 --add 标记。
        let auto = parse(&["-A", "/dev/md0", "-a", "md"]);
        assert_eq!(auto.option("--auto"), Some("md"));
        let manage = parse(&["--manage", "/dev/md0", "-a", "/dev/sdb"]);
        assert!(manage.is_flag("--add"));

        // -f 在模式未定时是 manage 的 --fail，已确定为 create 时仍是 --force。
        let faulty = parse(&["-f", "/dev/md0", "/dev/sdb"]);
        assert_eq!(faulty.mode, Some(Mode::Manage));
        assert!(faulty.is_flag("--fail"));
        let force = parse(&[
            "-C", "/dev/md0", "-l", "raid1", "-n2", "-f", "/dev/sda", "/dev/sdb",
        ]);
        assert!(force.is_flag("--force"));
        // 模式未定时 manage 动作类标记把短选项表切到 bitmap 表（上游 mdadm.c:187），
        // 但 MANAGE 名单里没有 'b'（mdadm.c:893-934），所以仍是 `option -b not valid`。
        let error = rejection(&["--fail", "-b", "none", "/dev/md0", "/dev/sdb"]).unwrap();
        assert_eq!(error.exit_code(), 2);
        assert!(error
            .to_string()
            .contains("mdadm: option -b not valid in manage mode"));
    }

    #[test]
    fn cross_family_mode_options_conflict_like_upstream() {
        // 上游 mdadm.c:262-275：两个不同模式选项同时存在直接 exit(2)，文案带上
        // 两边的模式名（map_num_s(modes, …)）。
        let error = MdCommand::parse(&["--create".into(), "/dev/md0".into(), "--detail".into()])
            .unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains(
            "mdadm: --detail would set mdadm mode to \"misc\", but it is already set to \"create\"."
        ));
        // 同族（上游都归入 MISC）保持原有的“后者覆盖”行为。
        let misc = parse(&["--detail", "--stop", "/dev/md0"]);
        assert_eq!(misc.mode, Some(Mode::Stop));
        // 重复给出同一模式不报错。--level 的值也不能是 “2”：mdadm.c:485 把 GROW/CREATE/
        // BUILD 归到同一个 case，maps.c:88 pers[] 里没有 "2" 这个拼写，上游同样 exit(2)。
        parse(&["--grow", "/dev/md0", "-G", "--level=raid5"])
            .validate()
            .unwrap();
        // 上游四张 getopt 表都不包含的字母走 getopt 自己的报错（ReadMe.c 的 usage 附后）。
        for letter in ["-g", "-j", "-H", "-J", "-K", "-L", "-M", "-O", "-P", "-T"] {
            let error = MdCommand::parse(&[letter.into(), "--detail".into(), "/dev/md0".into()])
                .unwrap_err();
            assert!(
                error.to_string().contains("invalid option --"),
                "{letter} 应当报 invalid option: {error}"
            );
        }
    }

    #[test]
    fn prefer_option_is_accepted_and_carried() {
        // --prefer 是上游模式无关标记（mdadm.c:168），值交给 map_dev_preferred 决定
        // 成员/阵列显示名（lib.c:276）。候选必须接受它、不把值吞掉、也不报“暂不支持”。
        let command = parse(&["--detail", "--prefer=block", "/dev/md0"]);
        assert_eq!(command.mode, Some(Mode::Detail));
        assert_eq!(command.option("--prefer"), Some("block"));
        // 模式无关：换到 assemble 也照收（OPTION_EXEMPT_VALS 里那条）。
        let other = parse(&["--monitor", "--prefer=/dev/disk/by-id", "--scan"]);
        assert_eq!(other.option("--prefer"), Some("/dev/disk/by-id"));
        // validate 不应因 --prefer 报 Unsupported。
        command.validate().ok();
    }

    #[test]
    fn re_add_update_devicesize_passes_reject_gate() {
        // mdadm.c:768-786：MANAGE 的 -U 只在 --re-add 下允许，取值限在
        // devicesize/bbl/no-bbl/force-no-bbl 四个。validate_update 先把语法过完，
        // reject_unsupported_options 不再把 --update 拦成“暂不支持”。
        let ok = parse(&[
            "--manage",
            "/dev/md0",
            "--re-add",
            "/dev/sdb1",
            "--update=devicesize",
        ]);
        assert_eq!(ok.mode, Some(Mode::Manage));
        assert_eq!(ok.option("--update"), Some("devicesize"));
        ok.validate()
            .expect("--re-add --update=devicesize 不该被拦");
        // --add 配 --update：mdadm.c:770 报 only allowed with --re-add，validate_update 接。
        let add = parse(&[
            "--manage",
            "/dev/md0",
            "--add",
            "/dev/sdb1",
            "--update=devicesize",
        ]);
        let err = add.validate_update().expect_err("--add 配 --update 要拒");
        match err {
            RaidError::Command {
                code: 1,
                ref stderr,
            } => {
                assert!(stderr.contains("only allowed with --re-add"), "{stderr}");
            }
            other => panic!("非预期错误: {other:?}"),
        }
        // 白名单外：bogus 不是 --re-add 能用的 --update 取值。
        let bogus = parse(&[
            "--manage",
            "/dev/md0",
            "--re-add",
            "/dev/sdb1",
            "--update=bogus",
        ]);
        let err = bogus.validate_update().expect_err("bogus 要拒");
        match err {
            RaidError::Command {
                code: 2,
                ref stderr,
            } => {
                assert!(
                    stderr.contains("only 'devicesize', 'bbl', 'no-bbl', and 'force-no-bbl'"),
                    "{stderr}"
                );
            }
            other => panic!("非预期错误: {other:?}"),
        }
    }

    #[test]
    fn re_add_update_bbl_family_passes_reject_gate() {
        // N3：bbl/no-bbl/force-no-bbl 三个 --update 取值与 devicesize 同走
        // mdadm.c:772-785 的 MANAGE 白名单，不该被 reject_unsupported_options 拦成
        // “暂不支持”，也不该被 validate_update 拒。
        for value in ["bbl", "no-bbl", "force-no-bbl"] {
            let ok = parse(&[
                "--manage",
                "/dev/md0",
                "--re-add",
                "/dev/sdb1",
                &format!("--update={value}"),
            ]);
            assert_eq!(ok.option("--update"), Some(value), "{value}");
            ok.validate()
                .unwrap_or_else(|err| panic!("--re-add --update={value} 不该被拦: {err:?}"));
        }
        // --add 配 --update=bbl：仍报 only allowed with --re-add（rc=1）。
        let add = parse(&["--manage", "/dev/md0", "--add", "/dev/sdb1", "--update=bbl"]);
        let err = add.validate_update().expect_err("--add 配 --update 要拒");
        match err {
            RaidError::Command {
                code: 1,
                ref stderr,
            } => {
                assert!(stderr.contains("only allowed with --re-add"), "{stderr}");
            }
            other => panic!("非预期错误: {other:?}"),
        }
    }

    #[test]
    fn byteorder_metadata_exclusivity_is_argv_order_dependent() {
        // 上游 mdadm.c:757 的 case 'U' 读 c.metadata，只有 `-e`/`--metadata` 令牌先于本条
        // `-U byteorder` 被 getopt 解析才置位，所以这条互斥退 2 是 argv 顺序相关的（VM g177
        // 两侧实测）。
        // metadata 在前：退 2 逐字报错（parse 早于 super-user 门，root/非 root 一致）。
        let first = parse(&[
            "--assemble",
            "/dev/md0",
            "--metadata=1.2",
            "--update=byteorder",
        ]);
        match first
            .validate_update()
            .expect_err("--metadata 先于 --update=byteorder 要拒")
        {
            RaidError::Command {
                code: 2,
                ref stderr,
            } => assert!(
                stderr.contains("must not set metadata type with --update=byteorder"),
                "{stderr}"
            ),
            other => panic!("非预期错误: {other:?}"),
        }
        // byteorder 在前：上游 case 'U' 处 c.metadata 仍为 0，validate_update 不该报互斥。
        parse(&[
            "--assemble",
            "/dev/md0",
            "--update=byteorder",
            "--metadata=1.2",
        ])
        .validate_update()
        .expect("--update=byteorder 先于 --metadata 不该报互斥");
        // 单独 --update=byteorder（无 --metadata）同样不报。
        parse(&["--assemble", "/dev/md0", "--update=byteorder"])
            .validate_update()
            .expect("单独 --update=byteorder 不该报互斥");
        // 短选项 -e 也计入顺序：-e 先于 -U 时退 2。
        match parse(&["--assemble", "/dev/md0", "-e", "1.2", "-U", "byteorder"])
            .validate_update()
            .expect_err("-e 先于 -U byteorder 要拒")
        {
            RaidError::Command {
                code: 2,
                ref stderr,
            } => {
                assert!(stderr.contains("must not set metadata"), "{stderr}")
            }
            other => panic!("非预期错误: {other:?}"),
        }
    }

    #[test]
    fn recognised_upstream_options_report_unsupported_not_unknown() {
        // 上游接受、候选尚未实现的选项：只有真正被派发到才给“暂不支持”（退出码 1）。
        // --path 已经落地（native 的 policy_save_path），不再列在这里。
        for (args, option) in [
            (
                vec![
                    "--create",
                    "/dev/md0",
                    "--level=5",
                    "--raid-devices=2",
                    "--write-journal=/dev/sdx",
                    "/dev/sda",
                    "/dev/sdb",
                ],
                "--write-journal",
            ),
            (
                vec![
                    "--create",
                    "/dev/md0",
                    "--level=1",
                    "--raid-devices=2",
                    "--write-zeroes",
                    "/dev/sda",
                    "/dev/sdb",
                ],
                "--write-zeroes",
            ),
        ] {
            let raw: Vec<String> = args.iter().map(|item| (*item).to_string()).collect();
            let command = MdCommand::parse(&raw).unwrap();
            let error = command.validate().unwrap_err();
            assert!(
                matches!(error, RaidError::Unsupported(_)),
                "{option} 应给暂不支持: {error}"
            );
            assert!(error.to_string().contains(option), "{option}: {error}");
        }
        // 上游模式名单（mdadm.c:1185-1192）不含这些拼写，解析阶段就退 2。
        for (args, option) in [
            (
                vec!["--grow", "/dev/md0", "--write-journal=/dev/sdx"],
                ":option --write-journal not valid in grow mode",
            ),
            (
                vec!["--grow", "/dev/md0", "--kill-subarray=1"],
                ":option --kill-subarray not valid in grow mode",
            ),
            (
                vec!["--grow", "/dev/md0", "--update-subarray=1"],
                ":option --update-subarray not valid in grow mode",
            ),
            // mdadm.c:1151 只有 `case O(INCREMENTAL, IncrementalPath)`，其余模式一律
            // 落兜底（VM g151 Q5：--assemble 报 assemble mode、--detail 报 misc mode）。
            (
                vec!["--assemble", "--path=x", "/dev/md121"],
                ":option --path not valid in assemble mode",
            ),
            (
                vec!["--detail", "--path=x", "/dev/md121"],
                ":option --path not valid in misc mode",
            ),
        ] {
            let error = rejection(&args).unwrap();
            assert_eq!(error.exit_code(), 2, "{args:?}");
            assert!(error.to_string().contains(option), "{args:?} → {error}");
        }
        // 上游 CREATE 名单也不收的标记（mdadm.c:660-940）同样退 2，包括只在 MISC
        // 下合法的 --udev-rules。
        for flag in [
            "--sparc2.2",
            "--udev-rules",
            "--rebuild-map",
            "--cluster-confirm",
            "--invalid-backup",
            "--freeze-reshape",
            "--add-journal",
        ] {
            let raw = vec![
                "--create".to_string(),
                "/dev/md0".to_string(),
                "--level=1".to_string(),
                "--raid-devices=2".to_string(),
                flag.to_string(),
                "/dev/sda".to_string(),
                "/dev/sdb".to_string(),
            ];
            let error = rejection(&raw.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            assert_eq!(error.exit_code(), 2, "{flag}");
            assert!(
                error
                    .to_string()
                    .contains(&format!(":option {flag} not valid in create mode")),
                "{flag}: {error}"
            );
        }
        // --no-devices 已实现，--offroot 上游“Silently ignore”，两者都不报错。
        let ignored = parse(&["--detail", "--no-devices", "--offroot", "/dev/md0"]);
        assert!(ignored.is_flag("--no-devices"));
        assert!(ignored.is_flag("--offroot"));
        ignored.validate().unwrap();
    }

    #[test]
    fn dump_and_restore_directories_follow_the_parse_stage_gates() {
        // mdadm.c:972-973：--dump/--restore 是 MISC 的 devmode，设备名之前的写法才能
        // 成为实际分派的动作。
        let dump = parse(&["--detail", "--dump=/var/tmp/dumps", "/dev/md0"]);
        assert_eq!(dump.misc_action.as_deref(), Some("--dump"));
        assert_eq!(dump.dump_directory.as_deref(), Some("/var/tmp/dumps"));
        dump.validate().unwrap();
        // mdadm.c:353：设备名已经入列后，后面的动作只改 devmode，转储被忽略。
        let late = parse(&["--detail", "/dev/md0", "--dump=/var/tmp/dumps"]);
        assert_eq!(late.misc_action.as_deref(), Some("--detail"));
        late.validate().unwrap();

        for (args, text) in [
            (
                // mdadm.c:1014-1021：两者共用同一个 dump_directory，第二次赋值 exit(2)。
                vec![
                    "--detail",
                    "--dump=/var/tmp/a",
                    "--restore=/var/tmp/b",
                    "/dev/md0",
                ],
                "mdadm: dump/restore directory specified twice: /var/tmp/a and /var/tmp/b",
            ),
            (
                // mdadm.c:1004-1011 的 -E 冲突门排在 dump_directory 之前。
                vec!["--examine", "--dump=/var/tmp/a", "/dev/sda"],
                "mdadm: --examine/-E cannot be given with --dump",
            ),
            (
                // Dump 的枚举值 isalpha() 为假，尾串只能取“previous option”。
                vec!["--dump=/var/tmp/a", "--examine", "/dev/sda"],
                "mdadm: --examine/-E cannot be given with previous option",
            ),
            (
                // mdadm.c:1546-1557：MISC 没设备时先退用法错误。
                vec!["--dump=/var/tmp/a"],
                "mdadm: No devices given.",
            ),
        ] {
            let error = rejection(&args).unwrap();
            assert_eq!(error.exit_code(), 2, "{args:?}");
            assert!(error.to_string().contains(text), "{args:?} → {error}");
        }
    }

    #[test]
    fn monitor_repeated_program_mail_delay_pidfile_keeps_first_and_notes_rest() {
        // 上游 mdadm.c 主 switch 的 case 'p'/'m'/'d'/'i' 只在首次给值时落变量，后续
        // 重复都 pr_err "only specify ... <new> ignored." 并保留原值。候选 parse 收尾
        // 时截断到首值并补 parse 期告警，monitor 分支下 option() 拿到的就是上游生效
        // 那一个。
        let _ = take_parse_notes();
        let command = MdCommand::parse(&[
            "mdadm".into(),
            "--monitor".into(),
            "--oneshot".into(),
            "--program=/a".into(),
            "--alert=/b".into(),
            "--mail=x@y.z".into(),
            "--mail=p@q.r".into(),
            "--delay=10".into(),
            "--delay=20".into(),
            "--pid-file=/p1".into(),
            "--pid-file=/p2".into(),
            "/dev/md0".into(),
        ])
        .unwrap();
        let notes = take_parse_notes();
        let joined = notes.join("");
        assert!(
            joined.contains("mdadm: only specify one alter program. /b ignored."),
            "notes={notes:?}"
        );
        assert!(
            joined.contains("mdadm: only specify one mailaddress. p@q.r ignored."),
            "notes={notes:?}"
        );
        assert!(
            joined.contains("mdadm: only specify delay once. 20 ignored."),
            "notes={notes:?}"
        );
        assert!(
            joined.contains("mdadm: only specify one pid file. /p2 ignored."),
            "notes={notes:?}"
        );
        assert_eq!(command.option("--program"), Some("/a"));
        assert_eq!(command.option("--mail"), Some("x@y.z"));
        assert_eq!(command.option("--delay"), Some("10"));
        assert_eq!(command.option("--pid-file"), Some("/p1"));
    }
}
