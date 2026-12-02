use raidman_core::{BackendKind, MdCommand, RaidBackend, RaidError, SimulationBackend};
use std::process::ExitCode;

const USAGE: &str = r#"Usage: raidman-mdadm [mode] <raiddevice> [options] <component-devices>

Modes:
  -C, --create              create a new array
  -A, --assemble            assemble a previously created array
  -B, --build               build an array without metadata
  --manage                  manage an array (add/remove/fail/replace)
  -G, --grow                grow/reshape an array
  -E, --examine             examine metadata on component devices
  -D, --detail              print details of an active array
  -Q, --query               query whether a device is an active array
  --stop                    stop an active array
  --wait                    wait for resync/recovery to complete
  --wait-clean              wait until array state is clean
  --action=check            start/stop a consistency check
  -I, --incremental         incremental assembly (udev integration)

This implementation uses Linux md ioctls, sysfs and its own v1.2 metadata codec.
It does not execute or require the mdadm program.
"#;

fn main() -> ExitCode {
    if let Some(code) = raidman_core::maybe_run_reshape_monitor() {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    // 兼容入口是“一条命令一个进程”的短命 CLI：原生后端全程只是 ioctl/sysfs，
    // 走 tokio + spawn_blocking 会让每条命令多付一次线程创建与调度交接
    // （VM 实测 --examine 单次 +~1.5ms，clone3/futex/epoll_wait 计数是上游的
    // 5–26 倍），因此只有仿真后端（异步状态文件 IO）才建运行时。
    let result = if BackendKind::from_env() == BackendKind::Simulation {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(run(&args)),
            Err(error) => {
                eprintln!("raidman-mdadm: 无法创建异步运行时: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        run_native(&args)
    };
    match result {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(error) => match error {
            RaidError::Command { code, stderr } => {
                if !stderr.is_empty() {
                    eprintln!("{stderr}");
                }
                ExitCode::from(code.clamp(0, 255) as u8)
            }
            other => {
                eprintln!("raidman-mdadm: {other}");
                ExitCode::from(other.exit_code().clamp(0, 255) as u8)
            }
        },
    }
}

/// 原生后端的同步执行入口，错误退出码与 SystemBackend::execute 保持一致。
fn run_native(args: &[String]) -> Result<i32, RaidError> {
    if args.iter().any(|arg| arg.contains('\0')) {
        return Err(RaidError::Validation("参数不能包含 NUL 字符".into()));
    }
    let output =
        raidman_core::execute_native(&raidman_core::CommandRequest::new(args.iter().cloned()))?;
    print!("{}", output.stdout);
    eprint!("{}", output.stderr);
    Ok(output.exit_code)
}

async fn run(args: &[String]) -> Result<i32, RaidError> {
    let simulation = BackendKind::from_env() == BackendKind::Simulation;
    if simulation {
        if args.is_empty() {
            eprint!("{USAGE}");
            return Ok(1);
        }
        if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h") {
            print!("{USAGE}");
            return Ok(0);
        }
    }
    let backend: std::sync::Arc<dyn RaidBackend> = if simulation {
        if let Some(path) = std::env::var_os("RAIDMAN_STATE_FILE") {
            std::sync::Arc::new(SimulationBackend::persistent(path))
        } else {
            std::sync::Arc::new(SimulationBackend::in_memory())
        }
    } else {
        std::sync::Arc::new(raidman_core::SystemBackend::from_env())
    };

    if simulation {
        MdCommand::parse(args)?.validate()?;
    }
    let output = backend
        .execute(&raidman_core::CommandRequest::new(args.iter().cloned()))
        .await?;
    print!("{}", output.stdout);
    eprint!("{}", output.stderr);
    Ok(output.exit_code)
}
