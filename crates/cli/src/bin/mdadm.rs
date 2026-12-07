use raidman_core::{
    BackendKind, CommandOutput, MdCommand, RaidBackend, RaidError, SimulationBackend,
};
use std::io::Write as _;
use std::process::ExitCode;

const USAGE: &str = r#"Usage: raidman-mdadm [mode] <raiddevice> [options] <component-devices>

Modes:
  -C, --create              create a new array
  -A, --assemble            assemble a previously created array
  -B, --build               build an array without metadata
  -I, --incremental         incremental assembly (udev integration); with
                            --scan --run starts arrays that are assembled but
                            not running, with --fail removes a hot-unplugged
                            member from its array
  --manage                  manage an array (add/remove/fail/replace)
  -G, --grow                grow/reshape an array
  -E, --examine             examine metadata on component devices
  --examine-badblocks       list the bad-block log on component devices
  -X, --examine-bitmap      examine the internal/external bitmap of a device
  -D, --detail              print details of an active array
  -Q, --query               query whether a device is an active array; also
                            the default when only a device name is given
  -S, --stop                stop an active array (--scan stops every array)
  -R, --run                 start an assembled array in read-auto mode
  -W, --wait                wait for resync/recovery to complete
  --wait-clean              wait until array state is clean (--scan does
                            every array listed in /proc/mdstat)
  --action=check            start/stop a consistency check
  -F, --monitor             report md state changes
  --zero-superblock         erase a persistent md superblock
  -V, --version             print version and exit

Common options: -a/--add, -b/--brief, -c/--chunk, -e/--metadata, -f/--force,
-l/--level, -n/--raid-devices (--raid-disks), -p/--layout (--parity),
-r/--remove, -s/--scan, -t/--test, -u/--uuid, -v/--verbose, -q/--quiet,
-x/--spare-devices (--spare-disks), -Y/--export, --no-devices, --offroot.
Recognised but unimplemented options report 不支持 (exit 1).

This implementation uses Linux md ioctls, sysfs and its own v1.2 metadata codec.
It does not execute or require the mdadm program.
"#;

fn main() -> ExitCode {
    // glibc getopt 的语法诊断拿 argv[0] 当页首（上游以 /sbin/mdadm 调用时就打
    // “/sbin/mdadm: unrecognized option ...”），所以要在任何解析之前登记调用名。
    raidman_core::init_program_name();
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
                // Command.stderr 存的是复刻上游 pr_err 的逐字文本，有的自带换行
                // （多数消息抄的是 C 源码里的 "...\n"）、有的不带（解析类短消息）。
                // 用 eprintln! 会给带换行的那条再补一个空行，与上游输出差一行。
                if !stderr.is_empty() {
                    eprint!("{stderr}");
                    if !stderr.ends_with('\n') {
                        eprintln!();
                    }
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

/// 上游只用 C stdio：pr_err 写 stderr（无缓冲，立刻落地），pr_info 写 stdout（非 TTY
/// 时全缓冲，进程退出才 flush）。所以 `2>&1` 合并到同一个管道或文件时，所有 stderr
/// 行必然排在所有 stdout 行之前——g44 的 metadata-default-verbose 就是这个次序分叉：
/// 候选先 print!(stdout) 会让 “Defaulting to version 1.2 metadata”“array … started.”
/// 抢在 “Note: this array has metadata at the start …”“size set to …” 之前。
/// 分开重定向（scripts/mdadm-parity.sh 的 capture）比较不到次序，两边都安全。
fn emit(output: &CommandOutput) {
    eprint!("{}", output.stderr);
    let _ = std::io::stderr().flush();
    print!("{}", output.stdout);
    let _ = std::io::stdout().flush();
}

/// 原生后端的同步执行入口，错误退出码与 SystemBackend::execute 保持一致。
fn run_native(args: &[String]) -> Result<i32, RaidError> {
    if args.iter().any(|arg| arg.contains('\0')) {
        return Err(RaidError::Validation("参数不能包含 NUL 字符".into()));
    }
    let output =
        raidman_core::execute_native(&raidman_core::CommandRequest::new(args.iter().cloned()))?;
    emit(&output);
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
    emit(&output);
    Ok(output.exit_code)
}
