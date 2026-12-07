use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use raidman_core::{
    BackendKind, CommandOutput, PartitionService, PartitionSpec, RaidService, SlotResolver,
};
use raidman_server::ServerConfig;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Parser)]
#[command(
    name = "raidman",
    version,
    about = "RAID 磁盘管理与 mdadm 兼容前端",
    after_help = "所有破坏性操作都需要相应权限；建议先通过 plan 子命令预览命令。"
)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    /// 只保留错误输出：供脚本/cron 调用，成功时不打印人读明细
    #[arg(long, short = 'q', global = true)]
    quiet: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 扫描阵列、物理磁盘与分区
    Discover,
    /// 基于 UUID/序列号/WWN 管理盘位映射
    Slots {
        #[command(subcommand)]
        action: SlotsAction,
    },
    /// 分析阵列健康、故障盘与降级原因
    Diagnose { array: String },
    /// 采集硬盘健康：内核状态、md 坏块与可选 SMART
    Health {
        /// 只看某块盘（设备名或 /dev 路径）
        disk: Option<String>,
    },
    /// 批量健康巡检报告：所有阵列 + 所有硬盘一次汇总
    Report(ReportArgs),
    /// 生成或执行数据恢复/成员重建计划
    Recover(RecoverArgs),
    /// 在线迁移 RAID 级别
    Migrate(MigrateArgs),
    /// 规划或应用跨磁盘分区 RAID
    Partitions {
        #[command(subcommand)]
        action: PartitionAction,
    },
    /// 启动 REST API 与 Web 管理端
    Serve,
    /// 透传参数到 mdadm 兼容执行器
    Compat {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SlotsAction {
    /// 列出盘位身份与路径变化
    List,
    /// 将最新设备路径写回身份注册表
    Reconcile,
    /// 绑定物理盘到逻辑槽位
    Bind {
        #[arg(long)]
        selector: String,
        #[arg(long)]
        slot: String,
    },
    /// 将槽位、UUID、序列号或路径解析为当前设备
    Resolve {
        #[arg(long)]
        selector: String,
    },
}

#[derive(Debug, Args)]
struct ReportArgs {
    /// 导出 JSON 报告到文件（- 表示标准输出）
    #[arg(long)]
    output: Option<PathBuf>,
    /// 存在 critical 结论时以退出码 2 结束，便于 cron/监控告警
    #[arg(long = "fail-on-critical")]
    fail_on_critical: bool,
}

#[derive(Debug, Args)]
struct RecoverArgs {
    #[arg(long)]
    array: String,
    #[arg(long)]
    replacement: Option<String>,
    #[arg(long)]
    verify_only: bool,
    #[arg(long)]
    execute: bool,
}

#[derive(Debug, Args)]
struct MigrateArgs {
    #[arg(long)]
    array: String,
    #[arg(long)]
    target_level: String,
    #[arg(long = "add-disk")]
    additional_disks: Vec<String>,
    #[arg(long)]
    backup_file: Option<String>,
    #[arg(long)]
    execute: bool,
}

#[derive(Debug, Subcommand)]
enum PartitionAction {
    /// 从 JSON 文件读取分区规格并预览
    Plan { spec_file: PathBuf },
    /// 应用破坏性分区计划
    Apply {
        spec_file: PathBuf,
        #[arg(long)]
        confirm_destructive: bool,
        #[arg(long)]
        wipe_signatures: bool,
    },
}

#[derive(Debug, Serialize)]
struct Discovery {
    backend: &'static str,
    arrays: Vec<raidman_core::RaidArray>,
    disks: Vec<raidman_core::DiskInfo>,
}

fn main() -> ExitCode {
    if let Some(code) = raidman_core::maybe_run_reshape_monitor() {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    let cli = Cli::parse();
    // 提示只给人看：--json 要机器可解析，--quiet 要纯净日志。
    let show_hint = !cli.quiet && !cli.json;
    if let Err(error) = init_tracing() {
        eprintln!("raidman: 日志初始化失败: {error}");
        return ExitCode::FAILURE;
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("raidman: {error:#}");
            if show_hint {
                if let Some(hint) = error_hint(&error) {
                    eprintln!("raidman: 提示：{hint}");
                }
            }
            ExitCode::FAILURE
        }
    }
}

/// 错误链上任意 `RaidError` 自带的建议优先；`anyhow::bail!` 的纯文案错误按子串兜底。
/// 兼容入口 `raidman-mdadm` 不走这里，它的输出必须与上游逐字一致。
fn error_hint(error: &anyhow::Error) -> Option<String> {
    for cause in error.chain() {
        if let Some(raid) = cause.downcast_ref::<raidman_core::RaidError>() {
            if let Some(hint) = raid.hint() {
                return Some(hint);
            }
        } else if let Some(hint) = raidman_core::hint_for_text(&cause.to_string()) {
            return Some(hint.to_string());
        }
    }
    None
}

use std::process::ExitCode;

fn init_tracing() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .compact()
        .init();
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建异步运行时失败")?;
    runtime.block_on(run_async(cli))
}

async fn run_async(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Serve => {
            let config = ServerConfig::from_env()?;
            raidman_server::serve(config).await?;
            return Ok(());
        }
        Command::Compat { args } => {
            if args.is_empty() {
                bail!("compat 至少需要一个 mdadm 参数");
            }
            print_output(
                &backend()
                    .execute(&raidman_core::CommandRequest::new(args))
                    .await?,
                cli.json,
            )?;
            return Ok(());
        }
        _ => {}
    }

    let backend = backend();
    let service = RaidService::new(backend.clone());
    match cli.command {
        Command::Discover => {
            emit(
                &Discovery {
                    backend: backend.name(),
                    arrays: backend.arrays().await?,
                    disks: backend.disks().await?,
                },
                cli.json,
                cli.quiet,
                render_discovery,
            )?;
        }
        Command::Slots { action } => {
            let mut slots = SlotResolver::new(slot_registry_path())?;
            let disks = backend.disks().await?;
            match action {
                SlotsAction::List => {
                    emit(&slots.reconcile(&disks), cli.json, cli.quiet, |mappings| {
                        render_slots(mappings)
                    })?
                }
                SlotsAction::Reconcile => {
                    let mappings = slots.apply_reconciliation(&disks)?;
                    emit(&mappings, cli.json, cli.quiet, |value| render_slots(value))?;
                }
                SlotsAction::Bind { selector, slot } => {
                    let disk = slots.resolve(&selector, &disks)?;
                    slots.bind_and_save(&disk, slot.clone())?;
                    emit(
                        &serde_json::json!({
                            "identity": disk.stable_key(),
                            "path": disk.path,
                            "slot": slot
                        }),
                        cli.json,
                        cli.quiet,
                        |value| format!("{}", serde_json::to_string(value).unwrap_or_default()),
                    )?;
                }
                SlotsAction::Resolve { selector } => {
                    emit(
                        &slots.resolve(&selector, &disks)?,
                        cli.json,
                        cli.quiet,
                        |disk| format!("{selector} → {}", disk.path),
                    )?;
                }
            }
        }
        Command::Diagnose { array } => {
            let (details, diagnostics) = service.diagnose(&array).await?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "array": details,
                        "diagnostics": diagnostics
                    }))?
                );
            } else if !cli.quiet {
                print_diagnosis(&details, &diagnostics)?;
            }
        }
        Command::Health { disk } => {
            let mut health = backend.disk_health().await?;
            if let Some(selector) = &disk {
                let name = selector.trim_start_matches("/dev/");
                health.retain(|item| item.name == name || item.path == *selector);
                if health.is_empty() {
                    bail!("{selector} 没有健康数据（loop 等虚拟盘不做采集，或盘不存在）");
                }
            }
            if cli.json {
                print_data(&health, true)?;
            } else if !cli.quiet {
                print_health(&health)?;
            }
        }
        Command::Report(args) => {
            let report = service.inspect().await?;
            let payload = serde_json::to_string_pretty(&report)?;
            match args.output.as_deref() {
                Some(path) if path == std::path::Path::new("-") => {
                    if cli.json {
                        println!("{payload}");
                    } else if !cli.quiet {
                        print_report(&report)?;
                    }
                }
                Some(path) => {
                    std::fs::write(path, format!("{payload}\n"))
                        .with_context(|| format!("写入巡检报告失败: {}", path.display()))?;
                    if !cli.json && !cli.quiet {
                        eprintln!("raidman: 巡检报告已写入 {}", path.display());
                    }
                }
                None => {
                    if cli.json {
                        println!("{payload}");
                    } else if !cli.quiet {
                        print_report(&report)?;
                    }
                }
            }
            // 巡检常用作定时任务：只有严重问题才让退出码非零，警告仍返回 0。
            if args.fail_on_critical && report.summary.critical > 0 {
                eprintln!("raidman: 巡检发现 {} 项严重问题", report.summary.critical);
                std::io::Write::flush(&mut std::io::stdout())?;
                std::process::exit(2);
            }
        }
        Command::Recover(args) => {
            let plan = service
                .recovery_plan(&args.array, args.replacement.as_deref(), args.verify_only)
                .await?;
            emit(&plan, cli.json, cli.quiet, render_recovery_plan)?;
            if args.execute {
                let outputs = service.execute_recovery(&plan).await?;
                if !cli.json && !cli.quiet {
                    println!("恢复计划执行完成。");
                }
                for output in outputs {
                    print_output(&output, false)?;
                }
            }
        }
        Command::Migrate(args) => {
            let plan = service
                .migration_plan(
                    &args.array,
                    &args.target_level,
                    &args.additional_disks,
                    args.backup_file.as_deref(),
                )
                .await?;
            emit(&plan, cli.json, cli.quiet, render_migration_plan)?;
            if args.execute {
                let outputs = service.execute_migration(&plan).await?;
                if !cli.json && !cli.quiet {
                    println!("迁移计划执行完成；请执行 raidman-mdadm --detail 确认状态。");
                }
                for output in outputs {
                    print_output(&output, false)?;
                }
            }
        }
        Command::Partitions { action } => {
            let partitions = PartitionService::new(backend);
            match action {
                PartitionAction::Plan { spec_file } => {
                    let specs = load_specs(&spec_file)?;
                    emit(
                        &partitions.plan(&specs).await?,
                        cli.json,
                        cli.quiet,
                        render_partition_plan,
                    )?;
                }
                PartitionAction::Apply {
                    spec_file,
                    confirm_destructive,
                    wipe_signatures,
                } => {
                    let specs = load_specs(&spec_file)?;
                    let outputs = partitions
                        .apply(&specs, confirm_destructive, wipe_signatures)
                        .await?;
                    emit(&outputs, cli.json, cli.quiet, render_outputs)?;
                }
            }
        }
        Command::Serve | Command::Compat { .. } => unreachable!(),
    }
    Ok(())
}

fn backend() -> Arc<dyn raidman_core::RaidBackend> {
    BackendKind::from_env().build()
}

fn slot_registry_path() -> PathBuf {
    std::env::var_os("RAIDMAN_SLOT_REGISTRY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/raidman/slots.json"))
}

fn load_specs(path: &PathBuf) -> Result<Vec<PartitionSpec>> {
    let bytes =
        std::fs::read(path).with_context(|| format!("读取分区规格失败: {}", path.display()))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// 硬盘健康的人读输出：状态 + SMART 指标 + 问题列表。
/// 统一输出出口：`--json` 给机器可读原文，`--quiet` 只在失败时出声，默认人读行式输出。
/// json 优先于 quiet：显式要 JSON 的脚本仍应拿到数据。
fn emit<T: Serialize>(
    value: &T,
    json: bool,
    quiet: bool,
    human: impl FnOnce(&T) -> String,
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else if !quiet {
        println!("{}", human(value));
    }
    Ok(())
}

/// discover 的人读输出：一行一个对象，沿用 health/report 的键值行风格，
/// 脚本可以直接 grep 取字段而不必先过 jq。
fn render_discovery(discovery: &Discovery) -> String {
    let mut out = format!("后端：{}\n", discovery.backend);
    out.push_str(&format!("阵列：{} 个\n", discovery.arrays.len()));
    for array in &discovery.arrays {
        let designed = array
            .raid_disks
            .map(|count| count.to_string())
            .unwrap_or_else(|| "?".into());
        let members: Vec<&str> = array
            .members
            .iter()
            .map(|member| {
                member
                    .device
                    .rsplit('/')
                    .next()
                    .filter(|short| !short.is_empty())
                    .unwrap_or(&member.device)
            })
            .collect();
        let mut line = format!(
            "  {}  {}  {}  成员 {}/{}  [{}]",
            array.path,
            array.level,
            array.state,
            array.active_members(),
            designed,
            members.join(" ")
        );
        if let (Some(action), Some(percent)) = (&array.sync_action, array.sync_completed) {
            if array.is_syncing() {
                line.push_str(&format!("  同步 {action} {percent:.1}%"));
            }
        }
        if !array.metadata.is_empty() {
            line.push_str(&format!("  元数据 {}", array.metadata));
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&format!("物理盘：{} 块\n", discovery.disks.len()));
    for disk in &discovery.disks {
        let mut line = format!(
            "  {}  {}  {}  阵列 {}  身份 {}",
            disk.path,
            format_bytes(disk.size_bytes),
            disk.media(),
            disk.member_of.clone().unwrap_or_else(|| "-".into()),
            disk.stable_key()
        );
        if let Some(slot) = &disk.slot {
            line.push_str(&format!("  槽位 {slot}"));
        }
        if !disk.partitions.is_empty() {
            line.push_str(&format!("  分区 {}", disk.partitions.len()));
        }
        if disk.mounted {
            line.push_str("  已挂载");
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

fn render_slots(mappings: &[raidman_core::SlotMapping]) -> String {
    if mappings.is_empty() {
        return "没有盘位绑定（先执行 raidman slots reconcile 建立注册表）。".into();
    }
    let mut lines = Vec::new();
    for mapping in mappings {
        let mut line = format!(
            "  {}  槽位 {}  当前 {}  {}",
            mapping.identity,
            mapping.slot,
            mapping
                .current_path
                .clone()
                .unwrap_or_else(|| "缺失".into()),
            slot_status_label(&mapping.status)
        );
        // 只在真的发生过变化时补上旧路径，避免把“无变化”误读成路径漂移。
        if !matches!(mapping.status, raidman_core::MappingStatus::Unchanged) {
            if let Some(previous) = &mapping.previous_path {
                line.push_str(&format!("  原 {previous}"));
            }
        }
        lines.push(line);
    }
    format!("盘位映射 {} 条：\n{}", lines.len(), lines.join("\n"))
}

fn slot_status_label(status: &raidman_core::MappingStatus) -> &'static str {
    match status {
        raidman_core::MappingStatus::Unchanged => "未变",
        raidman_core::MappingStatus::PathChanged => "路径变化",
        raidman_core::MappingStatus::SlotChanged => "槽位变化",
        raidman_core::MappingStatus::New => "新增",
        raidman_core::MappingStatus::Missing => "缺失",
    }
}

/// diagnose 的人读输出：阵列概况 + 逐条结论（证据与建议必须同时给出，
/// 否则运维只看到一个码而不知道下一步做什么）。
fn print_diagnosis(
    array: &raidman_core::RaidArray,
    diagnostics: &[raidman_core::Diagnostic],
) -> Result<()> {
    let designed = array
        .raid_disks
        .map(|count| count.to_string())
        .unwrap_or_else(|| "?".into());
    println!(
        "{}  {}  {}  成员 {}/{}  UUID {}",
        array.path,
        array.level,
        array.state,
        array.active_members(),
        designed,
        if array.uuid.is_empty() {
            "-"
        } else {
            &array.uuid
        }
    );
    // 只在真的在同步时给百分比/ETA，否则 idle/100% 只会让人误以为刚跑完一轮。
    let sync = match &array.sync_action {
        Some(action) if array.is_syncing() => format!(
            "{action} {}  速度 {} KiB/s  预计剩余 {}",
            array
                .sync_completed
                .map(|percent| format!("{percent:.1}%"))
                .unwrap_or_else(|| "-".into()),
            array
                .sync_speed_kib
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into()),
            array
                .sync_eta_secs()
                .map(format_duration)
                .unwrap_or_else(|| "-".into())
        ),
        Some(action) => action.clone(),
        None => "未知".into(),
    };
    println!(
        "  同步：{sync}  不一致扇区：{}",
        array
            .mismatch_count
            .map(|count| count.to_string())
            .unwrap_or_else(|| "-".into())
    );
    for member in &array.members {
        println!(
            "  成员 {}  槽位 {}  状态 {}",
            member.device,
            member
                .slot
                .map(|slot| slot.to_string())
                .unwrap_or_else(|| "-".into()),
            member.state
        );
    }
    if diagnostics.is_empty() {
        println!("  结论：未发现异常。");
        return Ok(());
    }
    for diagnostic in diagnostics {
        println!(
            "  [{}] {}  {}",
            severity_label(diagnostic.severity),
            diagnostic.code,
            diagnostic.message
        );
        for evidence in &diagnostic.evidence {
            println!("    证据：{evidence}");
        }
        for recommendation in &diagnostic.recommendations {
            println!("    建议：{recommendation}");
        }
    }
    Ok(())
}

fn render_recovery_plan(plan: &raidman_core::RecoveryPlan) -> String {
    let mut out = format!(
        "恢复计划  {}  可行性：{}\n  依据：{}\n",
        plan.array,
        if plan.feasible {
            "可执行"
        } else {
            "不可执行"
        },
        plan.reason
    );
    out.push_str(&render_commands(&plan.commands));
    for step in &plan.verification {
        out.push_str(&format!("  验证：{step}\n"));
    }
    out.push_str(&render_warnings(&plan.warnings));
    out
}

fn render_migration_plan(plan: &raidman_core::MigrationPlan) -> String {
    let mut out = format!(
        "迁移计划  {}  {} → {}  可行性：{}\n  依据：{}\n",
        plan.array,
        plan.from_level,
        plan.to_level,
        if plan.feasible {
            "可执行"
        } else {
            "不可执行"
        },
        plan.reason
    );
    if plan.backup_required {
        out.push_str("  需要：--backup-file（critical-section 回滚数据）\n");
    }
    out.push_str(&render_commands(&plan.commands));
    if !plan.rollback.is_empty() {
        out.push_str("  回滚：\n");
        out.push_str(&render_commands(&plan.rollback));
    }
    out.push_str(&render_warnings(&plan.warnings));
    out
}

fn render_partition_plan(plan: &raidman_core::PartitionPlan) -> String {
    let mut out = format!(
        "分区计划  {} 个分区  破坏性：{}\n",
        plan.partitions.len(),
        if plan.destructive { "是" } else { "否" }
    );
    for partition in &plan.partitions {
        out.push_str(&format!(
            "  {}  分区 {}  {}  起始 {} MiB  大小 {} MiB  类型 {}\n",
            partition.disk,
            partition.number,
            partition.device,
            partition.start_mib,
            partition.size_mib,
            partition.type_code
        ));
    }
    out.push_str(&render_commands(&plan.commands));
    out.push_str(&render_warnings(&plan.warnings));
    out
}

fn render_outputs(outputs: &Vec<CommandOutput>) -> String {
    let mut out = String::new();
    for output in outputs {
        out.push_str(&output.stdout);
        out.push_str(&output.stderr);
    }
    if out.is_empty() {
        return "执行完成，无输出。".into();
    }
    out
}

fn render_commands(commands: &[Vec<String>]) -> String {
    if commands.is_empty() {
        return "  命令：（无）\n".into();
    }
    let mut out = String::from("  命令：\n");
    for command in commands {
        out.push_str(&format!("    $ {}\n", shell_join(command)));
    }
    out
}

fn render_warnings(warnings: &[String]) -> String {
    warnings
        .iter()
        .map(|warning| format!("  警告：{warning}\n"))
        .collect()
}

/// 把 argv 拼成能直接粘贴执行的 shell 命令；含空白或 shell 特殊字符的参数用
/// 单引号包裹，计划输出才能安全地当命令清单用。
fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            let safe = !arg.is_empty()
                && arg.chars().all(|character| {
                    !character.is_ascii_whitespace()
                        && !matches!(character, '\'' | '"' | '$' | '\\' | '`' | ';' | '&' | '|')
                });
            if safe {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn print_health(items: &[raidman_core::DiskHealth]) -> Result<()> {
    if items.is_empty() {
        println!("没有物理盘（loop 设备不纳入健康采集）。");
        return Ok(());
    }
    for item in items {
        println!(
            "{}  {}  状态={:?}  SMART={}  温度={}  通电={}h  重映射={}  待映射={}  坏块={}",
            item.path,
            item.transport.clone().unwrap_or_else(|| "-".into()),
            item.status,
            item.smart_label(),
            item.temperature_celsius
                .map(|value| format!("{value}°C"))
                .unwrap_or_else(|| "-".into()),
            item.power_on_hours
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into()),
            item.reallocated_sectors
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into()),
            item.pending_sectors
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into()),
            item.bad_blocks
        );
        for issue in &item.issues {
            println!("  问题：{issue}");
        }
        if !item.evidence.is_empty() {
            println!("  证据：{}", item.evidence.join("、"));
        }
    }
    Ok(())
}

/// 巡检报告的人读输出：一行汇总 + 逐阵列结论 + 异常盘明细。
fn print_report(report: &raidman_core::InspectionReport) -> Result<()> {
    let summary = &report.summary;
    println!(
        "RAID 巡检报告  {}  后端={}",
        report.generated_at, report.backend
    );
    println!(
        "汇总：阵列 {}（健康 {} 降级 {} 同步 {} 停滞 {}）  严重 {}  警告 {}  盘 {}（异常 {}）",
        summary.arrays,
        summary.healthy,
        summary.degraded,
        summary.syncing,
        summary.stalled,
        summary.critical,
        summary.warnings,
        summary.disks,
        summary.unhealthy_disks
    );
    if report.arrays.is_empty() {
        println!("当前没有活动阵列。");
    }
    for array in &report.arrays {
        println!(
            "\n{}  {}  {}  {}  成员 {}/{}",
            array.path,
            array.level,
            array.state,
            severity_label(array.severity),
            array.active_members,
            array.raid_disks
        );
        // idle/100% 在巡检里只是噪声，还会被误读成“刚跑完一轮”；
        // 只有真正在跑的同步动作才展开百分比与 ETA。
        let syncing = matches!(
            array.sync_action.as_deref(),
            Some("recover") | Some("resync") | Some("reshape") | Some("check") | Some("repair")
        );
        let action = array.sync_action.as_deref().filter(|_| syncing);
        if let (Some(action), Some(percent)) = (action, array.sync_completed) {
            match array.sync_eta_secs {
                Some(eta) => println!(
                    "  同步：{action} {percent:.1}%  预计剩余 {}",
                    format_duration(eta)
                ),
                None => println!("  同步：{action} {percent:.1}%"),
            }
        }
        if !array.findings.is_empty() {
            println!("  结论：{}", array.findings.join(", "));
        }
        for text in &array.recommendations {
            println!("  建议：{text}");
        }
    }
    let unhealthy: Vec<_> = report
        .disks
        .iter()
        .filter(|disk| disk.status != raidman_core::Severity::Info)
        .cloned()
        .collect();
    if !unhealthy.is_empty() {
        println!("\n异常硬盘 {} 块：", unhealthy.len());
        print_health(&unhealthy)?;
    }
    Ok(())
}

fn severity_label(severity: raidman_core::Severity) -> &'static str {
    match severity {
        raidman_core::Severity::Critical => "严重",
        raidman_core::Severity::Warning => "警告",
        raidman_core::Severity::Info => "正常",
    }
}

fn format_duration(seconds: u64) -> String {
    match (seconds / 3600, (seconds % 3600) / 60) {
        (0, 0) => format!("{seconds}s"),
        (0, minutes) => format!("{minutes}m{}s", seconds % 60),
        (hours, minutes) => format!("{hours}h{minutes}m"),
    }
}

fn print_data(value: &impl Serialize, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}

fn print_output(output: &CommandOutput, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(output)?);
    } else {
        print!("{}", output.stdout);
        eprint!("{}", output.stderr);
        if output.exit_code != 0 {
            bail!("raidman-mdadm 退出码 {}", output.exit_code);
        }
    }
    Ok(())
}
