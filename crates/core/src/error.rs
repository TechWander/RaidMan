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

impl RaidError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Command { code, .. } => *code,
            _ => 1,
        }
    }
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
}
