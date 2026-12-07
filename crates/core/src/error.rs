use thiserror::Error;

#[derive(Debug, Error)]
pub enum RaidError {
    #[error("I/O 错误: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON 错误: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("参数错误: {0}")]
    Validation(String),

    #[error("参数错误: {0}")]
    Usage(String),

    #[error("设备不存在: {0}")]
    DeviceNotFound(String),

    #[error("不是块设备: {0}")]
    NotBlockDevice(String),

    #[error("权限不足: {0}")]
    PermissionDenied(String),

    #[error("阵列已经处于活动状态: {0}")]
    ArrayActive(String),

    #[error("超级块无效: {0}")]
    InvalidSuperblock(String),

    #[error("不支持: {0}")]
    Unsupported(String),

    #[error("未找到资源: {0}")]
    NotFound(String),

    #[error("无法启动 {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },

    #[error("命令执行失败（退出码 {code}）: {stderr}")]
    Command { code: i32, stderr: String },

    #[error("后端错误: {0}")]
    Backend(String),
}

pub type Result<T> = std::result::Result<T, RaidError>;

/// 权限类错误的统一建议：native 后端需要 ioctl 与 sysfs 写权限。
pub const ROOT_HINT: &str = "native 后端要写 sysfs 并发 ioctl，请用 sudo 或以 root 运行";

impl RaidError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Command { code, .. } => *code,
            _ => 1,
        }
    }

    /// 面向运维的“下一步建议”。注意：`raidman-mdadm` 兼容入口不得输出该文本（必须与
    /// 上游逐字一致），只有高级 `raidman` CLI 在非 `--quiet` 时追加一行提示。
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::Io(error) => match error.kind() {
                std::io::ErrorKind::PermissionDenied => Some(ROOT_HINT.into()),
                // NotFound 不单独写死文案：它既可能来自块设备节点缺失，也可能来自配置文件/
                // backup-file 路径不存在，交给下面按 os error 文本匹配的更宽泛建议。
                _ => hint_for_text(&error.to_string()).map(str::to_string),
            },
            Self::Spawn { program, .. } => Some(format!(
                "确认 {program} 已安装并在 PATH 中（分区与文件系统操作依赖系统工具链）"
            )),
            // 该变体的文案不一定带 “Permission denied”（如 mknod 路径），所以按变体兜底。
            Self::PermissionDenied(_) => Some(ROOT_HINT.into()),
            Self::Usage(text) => Some(match hint_for_text(text) {
                Some(hint) => format!("{hint}；参数详情见 --help"),
                None => "参数详情见 --help".into(),
            }),
            other => hint_for_text(&other.to_string()).map(str::to_string),
        }
    }
}

/// 按错误文案子串匹配建议，表顶优先；所有候选都是命令级可执行动作，
/// 不重复错误本身已经说清的原因。
pub fn hint_for_text(text: &str) -> Option<&'static str> {
    // 同一条 ENOENT 建议要覆盖两种书写：真实 syscall 的 `Repr::Os` 文本，以及
    // `io::Error::from(ErrorKind::NotFound)` 经 `as_str()` 得到的 "entity not found"。
    const ENOENT_HINT: &str = "路径不存在：块设备用 lsblk 确认并先装配阵列，输入文件先确认路径存在";
    const TABLE: &[(&str, &str)] = &[
        ("必须显式确认破坏性分区", "复核 `raidman partition plan` 输出后再加 --confirm-destructive"),
        ("未找到阵列", "先用 `raidman list` 或 /proc/mdstat 确认选择器；超级块在位但未装配时用 `raidman recover` 生成装配计划"),
        ("未找到磁盘", "用 `raidman disks` 看当前可发现设备；热插拔后下一轮请求自动刷新，路径变更用 `raidman slots --reconcile`"),
        ("已有 md 超级块", "确认要覆盖时加 --force，否则先 `--zero-superblock`"),
        ("容量不足", "换更大的成员盘，或用 --size 指定不超过最小成员的容量"),
        ("超过最小成员可用空间", "用 --size 指定不超过最小成员的容量，或先扩容成员"),
        ("不是块设备", "用 lsblk 确认路径；分区成员请传 /dev/xxxN 或 /dev/disk/by-id/…"),
        ("阵列已经处于活动状态", "先停止该阵列，或改用 --grow/--manage 做在线调整"),
        ("超级块无效", "用 `raidman-mdadm --examine` 逐盘核对，必要时 `--assemble --force`"),
        ("不支持的文件系统", "改成已支持的类型，或先自行 mkfs 再挂载"),
        ("smartctl", "安装 smartmontools 才能拿 SMART 属性；否则只看内核状态与 md 坏块"),
        ("reshape", "保留 --backup-file 检查点，用 `raidman diagnose` 观察进度；reshape 期间不要并发其它形状变更"),
        ("停滞", "检查成员盘是否离线：`raidman health`、/proc/mdstat 与内核日志；停滞记录见 /var/lib/raidman/sync-watchdog.json"),
        ("Device or resource busy", "阵列正被其它操作占用，等待当前同步/reshape 或并发的 mdadm 任务结束"),
        ("Permission denied", ROOT_HINT),
        ("No such file or directory", ENOENT_HINT),
        ("entity not found", ENOENT_HINT),
        ("必须为正整数", "该选项只接受不带单位的正整数，详情见 --help"),
        ("无效的大小", "大小取值支持无后缀/KiB/MiB/GiB/TiB 与显式 `s` 后缀（扇区）"),
    ];
    TABLE
        .iter()
        .find(|(needle, _)| text.contains(needle))
        .map(|(_, hint)| *hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_distinguish_usage_from_runtime_errors() {
        assert_eq!(RaidError::Usage("missing option".into()).exit_code(), 2);
        assert_eq!(RaidError::DeviceNotFound("/dev/md0".into()).exit_code(), 1);
        assert_eq!(RaidError::NotBlockDevice("/dev/null".into()).exit_code(), 1);
        assert_eq!(RaidError::PermissionDenied("denied".into()).exit_code(), 1);
        assert_eq!(RaidError::ArrayActive("/dev/md0".into()).exit_code(), 1);
        assert_eq!(
            RaidError::InvalidSuperblock("checksum".into()).exit_code(),
            1
        );
        assert_eq!(RaidError::Unsupported("bitmap".into()).exit_code(), 1);
        assert_eq!(
            RaidError::Command {
                code: 7,
                stderr: String::new(),
            }
            .exit_code(),
            7
        );
    }

    #[test]
    fn hints_point_to_actionable_next_steps() {
        // 变体自身的提示
        assert!(RaidError::Usage("参数错误示例".into()).hint().is_some());
        assert!(RaidError::Spawn {
            program: "sfdisk".into(),
            source: std::io::Error::from(std::io::ErrorKind::NotFound),
        }
        .hint()
        .unwrap()
        .contains("sfdisk"));
        // 文案驱动的命令级建议
        assert!(RaidError::NotFound("未找到阵列: md9".into())
            .hint()
            .unwrap()
            .contains("raidman list"));
        assert!(RaidError::Validation("必须显式确认破坏性分区操作".into())
            .hint()
            .unwrap()
            .contains("--confirm-destructive"));
        assert!(
            RaidError::Validation("请求的阵列容量超过最小成员可用空间".into())
                .hint()
                .unwrap()
                .contains("--size")
        );
        // 没命中表时不编造提示
        assert!(RaidError::Validation("未知内部错误".into())
            .hint()
            .is_none());
        // ENOENT 走宽泛文案，不能假定一定是块设备问题
        assert!(
            RaidError::Io(std::io::Error::from(std::io::ErrorKind::NotFound))
                .hint()
                .unwrap()
                .contains("lsblk")
        );
    }
}
