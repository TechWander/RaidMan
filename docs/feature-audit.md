# raidman 功能增强审查报告

审查时间：2026-12-01 至 2026-12-07。基线：上游 `mdadm - v4.3`（Ubuntu 4.3-1ubuntu2.1，
VM 192.168.122.191，Linux `7.0.0-44-generic`，参考二进制 `/sbin/mdadm.probe` md5
`3509e45abcfd7b27d330fb3d1f1acf2d`）与本地源码取证（`/tmp/mdadm-4.3`、`/tmp/v43`、`.state/v43`）。
被审对象：`raidman-mdadm` 兼容入口（`crates/core/src/native.rs`）、`raidman` 高级 CLI
（`crates/cli/src/bin/raidman.rs`）、REST API 与 Web 管理端（`crates/server`）。

## 1. 审查方法

1. 逐个选项把 README 兼容矩阵声明的“未实现/仅解析”与代码实际行为对照，找出文档与实现的偏差。
2. 对每个候选功能，先在上游二进制上实测行为（输出、退出码、sysfs/超级块副作用），再读上游源码
   确认判定条件，避免“按猜测实现”。
3. 落地后必须同时满足：单元测试通过、`scripts/mdadm-parity.sh` 全量在 VM 复跑 0 失败、
   新行为有逐案例或逐命令对比证据。
4. 行号口径：`native.rs:NNNN` / `cli.rs:NNNN` / `md_ioctl.rs:NNNN` 指的是**记录那一轮 tree 的
   位置**，语义锚点始终是同一句里的函数名或文案。本轮交付构件（`raidman-mdadm` md5
   `dacb59367db1d88ed0f0d159e23c7acf`，`crates/core/src/native.rs` 34783 行、`git HEAD` 为 33102 行）
   让 HEAD 之后的站点整体后移 140–230 行，而更早章节首次记录时该文件还要再短约 1.5–2 千行
   （例：`probe_assemble_member()` 记录时 7746、HEAD 9437、现 9593）。本轮已把上述所有行号按当前
   tree 逐个复核归位（逐站点清单见 38.14），往后的改动只需校正被改到的那几处。

审查中发现的文档偏差（已修正，不属功能缺口）：`--config` 在矩阵里被标为“未实现/明确拒绝”，
实际已支持 `MAILADDR`/`MAILFROM`/`PROGRAM` 回退与 `ARRAY … devices=` 成员并集；矩阵已改为
“已实现但受限”并写清不解析的段落。

## 2. 候选清单（按收益/成本比排序）

复杂度口径：S = 单文件内 ≤150 行；M = 跨 2–3 个 crate 或需要新的持久化/协议；L = 需要新的
内核/udev/平台交互或大范围重构。

| # | 维度 | 缺口 | 审查时的当前状态 | 预期用户收益 | 复杂度 | 决策与证据 |
|---|---|---|---|---|---|---|
| f1 | 功能覆盖 / CLI | `--detail --brief`、`--examine --brief` 配置行 | 选项被明确拒绝，`--scan` 隐含 brief 的规则缺失 | 高：`mdadm --detail --scan` 是重建 `mdadm.conf`、迁移与备份脚本的唯一标准接口，缺它就得依赖第三方工具 | S | 已落地。单测 `brief_detail_lines_match_upstream_conf_format`、`brief_examine_lines_keep_upstream_spacing`、`scan_implies_brief_only_below_very_verbose`；parity 新增 `brief-detail`/`brief-detail-verbose`/`brief-examine` 三案例逐字节一致；VM `vm-feat.sh` 的 f1 段 6 组输出全一致 |
| f2 | 功能覆盖 | `--grow --array-size` | 明确拒绝，上层容量收缩无入口 | 高：不动成员的前提下收紧阵列呈现容量（给分区/FS 留边界）是运维常规，且是上游常用选项中唯一缺失的容量旋钮 | S | 已落地。单测 `array_size_values_follow_upstream_parser`；parity 新增 `array-size-shrink`/`array-size-max`/`array-size-bogus`/`array-size-zero`；VM 实测两侧 `rc=0/0/2/2`、`array_size=65536/default`、错误文案 `mdadm: invalid array size: bogus` 完全一致 |
| f3 | 功能覆盖 | `--assemble --scan --no-degraded` | 明确拒绝 | 中高：开机/救援环境自动装配时避免把降级阵列拉起来（防止重建与新写入叠加），是 `mdadm.conf` 推荐的默认策略 | S | 已落地。单测 `brief_no_degraded_and_array_size_follow_their_modes`；VM 实测两侧同为 `assembled from 1 drive (out of 2), but not started.` 且 `/proc/mdstat` 同为 `inactive`，仅设备名路径差异（见 `PARITY-MD-NAME`） |
| f4 | 诊断与可观测性 | 同步停滞检测只活在常驻 `--monitor` 进程内 | 有内存态 watchdog，CLI 单次查询（`raidman health`/`diagnose`）跨进程无历史 | 高：cron/systemd timer 场景下每次都是新进程，停滞必须能被“顺带发现”，否则最需要告警的无人值守时段恰好失明 | M | 已落地。停滞记录持久化到 `/var/lib/raidman/sync-watchdog.json`（不可写时回退 `/tmp` 用户级路径，可用 `RAIDMAN_SYNC_WATCHDOG_STATE` 覆盖）；单测 `persisted_sync_stall_spans_process_boundaries`、`sync_stall_requires_progress_frozen_beyond_threshold`、`sync_stall_resets_on_progress_or_idle` |
| f5 | Web/API | 批量健康巡检报告导出 | 只有逐阵列 `health`/`diagnose`，无一次性汇总 | 高：多阵列主机验收、变更前后的留痕、值班交接都需要一份可归档的机器可读快照 | M | 已落地。`GET /api/report` + `raidman report [--output FILE] [--fail-on-critical]` + Web 巡检页；单测 `api::tests::inspection_report_aggregates_arrays_and_disks`、`operations::tests::inspection_report_aggregates_findings_and_counts`；VM 实测 native 后端输出汇总/逐阵列结论/建议 |
| f6 | 验证 | 新功能缺回归护栏 | parity 套件未覆盖 f1/f2/f5 | 中：防止后续对齐工作时悄悄回退 | S | 已落地：parity +11 案例（见下表），`scripts/vm-test.sh` 全链路仍绿 |
| f7 | CLI 易用性 | `--quiet`/`-q` 仅解析、不影响输出 | README 自己写明“仅解析，不改变输出详细程度” | 高：cron/系统单元里 `--create/--build/--assemble/--manage/--stop` 的常规提示是纯噪音；脚本靠退出码判断，提示反而污染日志 | S | 已落地（本轮）。新增 `quiet_level()`/`verbosity()`/`advisory_visible()`，按上游 `c->verbose` 单一计数复刻门槛；单测 `quiet_subtracts_from_verbose_like_upstream`；parity 新增 `quiet-create`/`quiet-brief`/`quiet-manage-fail`/`quiet-stop` 四案例与上游同为 0 行输出 |
| f8 | 兼容性 / CLI | `--detail`/`--examine`/create/assemble/manage 输出与上游逐字不同 | 语义正确但 70 个案例仅格式分叉，脚本按上游文本 `grep` 会断 | 中：兼容层的价值就在于能替换上游，文本分叉会挡住迁移 | M | 已落地（本轮）。FORMAT 由 70 → 0；见第 4 节 |
| f9 | 兼容性 | create 写入的位图偏移 `bblog` 与上游 `choose_bm_space()` 不一致 | 固定偏移，超级块可被上游读但位图空间规划不同 | 中：影响与真实 mdadm 互换启用内部位图 | S | 已落地。单测 `create_bblog_offset_follows_upstream_bitmap_space`；VM `vm-bbl.sh`/`vm-bbl-raw.sh` 逐字段核对 |
| f10 | CLI 易用性 | 错误只有“什么错了”，没有“下一步做什么” | `RaidError` 各变体文案是原因描述；运维要自己猜该跑哪条命令 | 高：`--quiet`/cron 之外的交互场景里，一条“先看 `raidman list`”能把一次失败变成一次自助修复 | S | 已落地（本轮）。`RaidError::hint()` + `hint_for_text()` 子串表；只给高级 `raidman` CLI 打印，`--quiet`/`--json` 抑制，`raidman-mdadm` 完全不输出；单测 `hints_point_to_actionable_next_steps`，契约脚本 `scripts/cli-hints.sh`（4 项） |
| f11 | 诊断与可观测性 | 同步只有瞬时速度，没有趋势 | `SYNC_IN_PROGRESS` 报当前 `sync_speed`，ETA 按瞬时值换算；变慢只能等到 `SYNC_STALLED`（15 分钟阈值）才被发现 | 中高：“正在变慢”比“已经停滞”早得多，是慢盘/并发负载的早期信号 | S | 已落地（本轮）。墙钟采样序列持久化到 `sync-speed.json`（≤12 点/阵列），前半与后半均值 ±40% 判定加速/平稳/减速，新增 `SYNC_SPEED_TREND` 诊断（减速为 Warning）；单测 4 个，验证脚本 `.state/verify-speed-trend.sh` |
| g1 | 诊断 | 在线 reshape 进度面板 | Web 只有静态 detail | 中：reshape 是长任务，需要进度/ETA/检查点可见性 | M | 未落地，列为下一轮候选：`GET /api/arrays/:name/sync` 已有 sync 字段，f11 又供出了跨进程的速率采样序列，g1 只剩读侧聚合与画图 |
| g2 | Web/API | monitor 事件流推送（SSE/WebSocket） | 前端轮询 | 中：事件延迟与轮询开销 | M | 未落地，列为下一轮候选；事件已在服务端 `Monitor` 内生成，缺广播层 |
| g3 | CLI | `raidman-mdadm` 批量操作快捷方式（一次 `--manage` 多阵列） | 需外层 shell 循环 | 低：现有 `--scan` + 高级 CLI `raidman` 已覆盖多数批处理 | M | 不做：与上游语义分叉风险高于收益 |
| g4 | 功能覆盖 | `--update`（super-minor/nopdl/rename/…） | 明确拒绝 | 中，但每个子动作语义各异且需离线设备 | L | **已落地**（v29–v31，审查时判为“不做”偏保守）：按 `super1.c:1502-1594` / `super0.c` 的 `update_superX()` 分派逐个复刻，含 `--update=metadata` 把 0.90 现造成 1.0；`revert-reshape` 两支（捷径 + 普通反转）本轮已关（见 24.4），只剩 cluster 专用的 `nodes` 报缺口（见 7.2） |
| g5 | 功能覆盖 | 内部 write-intent bitmap（`--bitmap=internal`） | 仅接受 `none` | 中高（>100 GiB 设备上上游会自动启用，形成必然分叉） | L | **已落地**（v19–v20）：内部位图（1.x 与 0.90 的 `write_bitmap0`）+ 外部位图文件（`CreateBitmap` + `SET_BITMAP_FILE`）覆盖 create/build/grow/assemble，含 `--bitmap-chunk/--delay/--write-behind` 与 >100 GiB 自动启用 |
| g6 | 功能覆盖 | `--detail-platform`、`--auto-detect`、cluster/PPL | 明确拒绝 | 低：依赖 Intel RST/BIOS RAID 与集群锁管基础设施，本项目不声称支持 external/cluster | L | 部分落地：`--auto-detect` 模式与 `--monitor` 的 AutoDetect 派发已按 `mdadm.c`/`Monitor.c` 实现；`--detail-platform` 的**无固件退化面**已逐字复刻（第 34 节），仅 IMSM 能力展示（`print_imsm_capability()` + ahci 端口枚举）与 cluster/PPL 保持明确拒绝 |
| g7 | CLI | `--help` 全文对齐上游 | 帮助文本为项目自写 | 低：只影响人工阅读，不影响脚本 | L | **已落地**：`crates/core/src/help.rs`（423 行）逐字转写 `ReadMe.c` 的 `Help`/`Help_*`/`OptionHelp`，按 `mdadm.c:1196-1206` 的 `mode_help[mode]` 派发，`-c --help` 特例走 `ReadMe.c:617-646`；parity 的 `help` 用例已逐字节一致 |

## 3. 本轮落地项的验证结果

> 本节是 f1–f11 那一轮（parity-v14 阶段）的验证快照，用例数与构件哈希保留当时的读数；
> 交付基线（parity-v41 / 效率基准 / 全量门禁）见第 8 节。

统一验证链：`cargo fmt --all` → `cargo test --workspace` → `cargo build --release` →
部署 VM → `scripts/mdadm-parity.sh` 全量 → 功能专项脚本（`vm-feat.sh`/`vm-bbl.sh`/`vm-bench.sh`）。

- 单元测试：**138 passed / 0 failed**（132 core + 6 server；本轮新增 13 个：`quiet_subtracts_from_verbose_like_upstream`、
  `metadata_version_follows_upstream_sysfs_parsing`、`critical_section_backup_size_matches_upstream_notice`、
  `backup_link_path_matches_upstream_map_dir_entry`、`slot_scan_only_stops_on_full_sysfs_agreement`、
  `parses_mdadm_size_units_as_sectors`（缺省单位改 KiB）、`rounds_default_raid1_component_size_to_64kib`、
  `hints_point_to_actionable_next_steps`、`sync_speed_trend_needs_samples_and_window`、
  `sync_speed_trend_separates_deceleration_from_normal_jitter`、`speed_samples_replace_same_second_and_stay_capped`、
  `speed_history_round_trips_and_prunes`、`stripe_cache_uses_upstream_lcm_not_monitor_backup_blocks`）。
- 发布构建：干净（无 warning）。最终校验值
  `raidman-mdadm` md5 `ffd4b89e1ef85794d15907db75f1f127`；`raidman` md5
  `8a39125daec54058f162e8f2d3e83d51`。f10/f11 只进了 `RaidError::hint()`、`operations.rs` 与高级
  CLI；f11 刚编译完时 `raidman-mdadm` 与 parity-v13 的构件逐字节相同（md5 `0cfe4e3e…`，
  dead-code 剪掉了不会被兼容入口调用的趋势代码），所以 parity 结论曾直接继承；后来的
  stripe cache 入参修正（见 5.6 与下一项）改变了兼容入口的行为，因此重跑为 parity-v14。
- 本轮额外修掉一个性能/资源缺陷（不在功能清单内，来自效率对比的瓶颈定位）：grow 给
  `ensure_reshape_stripe_cache()` 传的是内置 monitor 的放大 critical section，而不是上游
  `update_cache_size()` 要的 LCM 值，导致 RAID5(3)→RAID6(4) 申请 1027 页而非 513 页。同轮
  三方 A/B 实测 `stripe_cache_size` 读数：修复前 1027（10/10）、修复后 513（10/10，与上游一致）。
  详见 `docs/perf-comparison.md` 3.7 与 5.6。
- parity 全量（VM，同机上游 4.3）：**151 案例 / 128 逐字节一致 / 23 已知边界 / 0 失败 / 0 未分类
  格式差异**，报告 `.state/parity-v14.txt`、`.state/parity-v14/mdadm-parity/`。比 v13 的 152 少
  1 条不是回退：`incremental-stop` 依赖“等 `/sys/block/md124` 出现”的 4s 轮询，本轮参考侧
  超时导致整条对比被跳过（候选侧产物存在且 rc=0）。已把 `scripts/mdadm-parity.sh` 的轮询
  放宽到 10s，`docs/perf-comparison.md` 第 8 节记为陷阱 8。
- CLI 契约：`scripts/cli-compat.sh`（18 项，兼容入口）+ 新增 `scripts/cli-hints.sh`（4 项，f10 的提示
  行为）均绿，已接入 `scripts/test-all.sh`。
- 全量门禁（最终构件一次跑完）：`bash scripts/test-all.sh` 退出码 **0** —— `cargo fmt --all -- --check`
  → `cargo test --workspace --all-targets`（132 + 6）→ 前端 typecheck + vitest（6 个测试文件）+ 构建
  → `cargo build --workspace --release` → cli-compat 18 项 → cli-hints 4 项 → API E2E 45 项。构建出的
  发布构件 md5 与 VM 部署、parity-v14、基准测试所用二进制逐字节一致（`ffd4b89e…`）。
  `scripts/cli-hints.sh` 目前是未跟踪文件，必须随本轮改动一并 `git add`，否则 CI 里的
  `test-all.sh` 会因找不到它而失败。

### 3.1 本轮由新增护栏暴露的两个兼容缺陷

两者都不是“功能缺口”，而是既有实现的语义错误，只有把护栏案例加进套件才暴露出来：

1. **`parse_size()` 缺省单位**（上游 `util.c:351` 注释原文 “Without a suffix, K is assumed.
   Number returned is in sectors (half-K)”）。候选此前把无后缀数字当成 512 字节扇区，于是
   `--chunk 64` 落成 32K（上游 64K），并连带 `Need to backup 192K`（上游 `384K`）。
   `--chunk`/`--size`/`--data-offset` 共用该解析器，全部受影响；只有显式 `s` 后缀才是扇区。
   修复后 `.state/vm-units.sh` 的 7 组对比（`--chunk 64`/`64K`/`128s`、`--size 64M`/`32768`、
   `--data-offset 32`/`32s`）在 `--detail` + 跨实现 `--examine` + sysfs 三处逐字一致
   （`.state/units-v3.txt`）。
2. **RAID1 缺省尺寸的 64 KiB 取整**（上游 `Create.c:687-695`：未给 `--size` 时
   `s->size &= ~(64ULL-1)`，注释说明“以后 reshape 成 RAID5 会需要 chunk”）。在默认 data offset
   下容量本就是 64 KiB 整数倍，所以既有 parity 案例看不出来；一旦显式给 `--data-offset 32s`，
   候选就会多算出 48 KiB（262128 vs 上游 262080 KiB）并因此不再打印 `Used Dev Size` 行。
   抽成 `default_component_sectors()` 并单测钉住。

parity 套件为此新增 10 个案例：`grow-chunk-base-create`/`grow-chunk-base-detail`/`grow-chunk`/
`grow-chunk-stop`（64K chunk 的 RAID5→RAID4 形状迁移，钉住 stripe cache 公式的 chunk 依赖项）、
`units-chunk-create`/`units-chunk-detail`/`units-chunk-stop`（无后缀 `--chunk`）、
`units-doffset`/`units-doffset-detail`/`units-doffset-stop`（无后缀 `--data-offset` + RAID1 取整）。

本轮的 v8 回归（值得记进方法论）：为压住 grow 的 50ms 内核 stripe cache 重分配，
`reshape_stripe_cache_pages()` 把上游的 `×4/512`（字节→区块）误改成 `×4/(512×512)`，需求被压到
8 区块；parity-v8 的 `grow-level`/`grow-same` 随即变成 FAIL，候选分别报
`写入 /sys/block/md124/md/layout 失败: No space left on device` 与 `SET_ARRAY_INFO: No space left on device`，
内核日志给出直接原因 `md/raid:md105: reshape: not enough stripes.  Needed 512` +
`md: couldn't update array info. -28`（512 = 524288×4/512/8，正是上游公式）。恢复上游换算后
两侧行为重新逐字一致（parity-v9 0 失败），单测 `computes_reshape_stripe_cache_size` 同时把 512 这个
值钉死，防止“性能优化”再改坏兼容语义。定位脚本与现场：`.state/vm-growreg.sh`、`.state/growreg`（VM）。
教训：**性能类改动必须跑全量 parity 而不是只看计时**，本轮就是靠 parity-v8 的 2 个 FAIL 抓出来的。

parity 案例在本轮从 131 增至 152（v14 因 `incremental-stop` 的参考侧轮询竞态实际计数 151，
原因见第 3 节最后一条），新增的 21 个全部 PASS：

| 案例 | 覆盖项 |
|---|---|
| `brief-detail`、`brief-detail-verbose`、`brief-examine` | f1 `--brief`（含 `--verbose` 的 `level=`/`devices=` 附加字段） |
| `array-size-shrink`、`array-size-max`、`array-size-bogus`、`array-size-zero` | f2 `--grow --array-size`（含退出码 2 的错误文案与 sysfs `size` 字段） |
| `quiet-create`、`quiet-brief`、`quiet-manage-fail`、`quiet-stop` | f7 `--quiet` 门槛 |
| `grow-same`（既有，本轮翻绿） | f8 的 `Need to backup …K of critical section..` 与 `/run/mdadm` 备份登记 |
| `grow-chunk*` | 64K chunk 形状迁移，钉住 `update_cache_size()` 的 chunk 依赖项 |
| `units-chunk*`、`units-doffset*` | 上游 `parse_size()` 无后缀 = KiB 的缺省单位 |

### 3.2 f10：错误修复建议的边界在哪

最强的约束不是代码量而是兼容性：**`raidman-mdadm` 一行提示都不能多**，否则 383 案例的逐字
对比立刻碎掉。因此提示只挂在高级入口：

- `crates/core/src/error.rs`：`RaidError::hint()` 按变体给（`Io(PermissionDenied)`、`Spawn{program}`、
  `Usage`、`PermissionDenied`），其余走 `hint_for_text()` 的 18 条子串表（表顶优先，未命中不编造）。
  权限类建议抽为 `ROOT_HINT`，ENOENT 类抽为 `ENOENT_HINT`。
- `crates/cli/src/bin/raidman.rs`：`error_hint()` 遍历 anyhow chain——带类型的 `RaidError` 用自带
  建议，`bail!` 的纯文案走子串兜底；`show_hint = !quiet && !json`。
- 两个容易踩的细节：`std::io::Error::from(ErrorKind::NotFound)` 的 `Display` 是 **"entity not found"**
  而不是 "No such file or directory (os error 2)"，只按后者匹配会静默失效（已单测覆盖）；
  ENOENT 的建议不能写死“设备节点未创建”，它同样来自配置文件与 backup-file 路径。

实测（native 后端，非 root）：

```
$ raidman diagnose md-not-here
raidman: 未找到资源: 未找到阵列: md-not-here
raidman: 提示：先用 `raidman list` 或 /proc/mdstat 确认选择器；超级块在位但未装配时用 `raidman recover` 生成装配计划

$ raidman compat --create /dev/md9 --level=1 --raid-devices=2 --run /dev/loop12 /dev/loop13
raidman: 权限不足: 无法以读写方式打开 /dev/loop12: Permission denied (os error 13)
raidman: 提示：native 后端要写 sysfs 并发 ioctl，请用 sudo 或以 root 运行
```

`--quiet` 与 `--json` 下只剩错误正文，`raidman-mdadm --detail /dev/raidman-hints-absent` 无提示行；
这四项由 `scripts/cli-hints.sh` 钉住（已进入 `scripts/test-all.sh`）。

### 3.3 f11：同步速率趋势的口径

目的不是多一个数字，而是把“正在变慢”从“已经停滞”（15 分钟）里拆出来：

- **采样**：只在 `is_syncing()` 时写点，同一秒的重复观测覆盖旧值（常驻 monitor 与 cron CLI 会并发写），
  每阵列上限 12 点；`sync_speed` 读不到时只回读历史不写伪样本。
- **判定**：≥ 3 点且时间跨度 ≥ 60s 才下结论；前半均值与后半均值相比，`<60%` 减速、`>160%` 加速，
  其余平稳。选 ±40% 而不是 ±20%：loop/机械盘在同步过程中的瞬时抖动常常超过 20%，
  阈值低了会把噪声报成问题。
- **不动 ETA**：`RaidArray::sync_eta_secs()` 继续用内核瞬时速度（与 /proc/mdstat 同口径），
  趋势只作为独立诊断 `SYNC_SPEED_TREND` 追加，避免同一个“剩余时间”出现两套值。
- **存储**：`/var/lib/raidman/sync-speed.json`，目录不可用时退回 `/tmp/raidman-sync-speed-<uid>.json`，
  `RAIDMAN_SYNC_SPEED_STATE` 可覆盖；与停滞记录分文件——停滞记录百分比一变就重建，
  速率序列要跨越进度推进一直留着，写在一起会牵连 f4 的判定。
- **回收**：`diagnose` 遇到空闲/已下线阵列即删除自身条目，`inspect`（`raidman report`/`GET /api/report`）
  一次性 `prune` 不在同步集内的全部阵列；文件损坏退回空表，不让可观测性增强变成新的错误源。

验证（仿真后端，`.state/verify-speed-trend.sh`）：预置 52000/21000/9000 KiB/s 三个点后跑一次
`raidman diagnose md0` 得到

```
[警告] SYNC_SPEED_TREND  同步速率趋势为减速：前半段均值 36500 KiB/s，后半段 9000 KiB/s（4 个样本/180s）。
  证据：samples=4 / window_secs=180 / early_avg_kib=36500 / late_avg_kib=9000
  建议：用 `raidman health` 比对成员盘，先排除慢盘或 SMART 退化。
```

同时验证：切成 `sync_action=idle` 后不再输出趋势且状态表被清成 `{}`；`raidman report` 的结论列
包含 `SYNC_SPEED_TREND`；`--json` 里该诊断的 `severity=warning`（前端无硬编码 code 表，新诊断自动可见）。

## 4. f8 输出对齐的翻转过程

| 轮次 | PASS | FORMAT | KNOWN | FAIL | 本轮修掉的差异 |
|---|---|---|---|---|---|
| v3 | 43 | 67 | 21 | 0 | 起点 |
| v4 | 103 | 7 | 21 | 0 | create/assemble/manage 输出流与文案、`--scan` 隐含 `--brief`、bblog 偏移 |
| v5 | 106 | 4 | 21 | 0 | `build-detail` 的 sra 语义（Version/Preferred Minor/Persistence）、`manage-readd`、`manage-remove-spare` 上游文案 |
| v6 | 112 | 0 | 23 | 0 | grow 的 `Need to backup`/`Recording backup file in /run/mdadm failed` 与软链清理；harness 增加 `reset_backup_link()` 归零共享前提；scan 命名差异归类 `PARITY-MD-NAME` |
| v7 | 119 | 0 | 23 | 0 | 新增 f1/f2/f7 共 11 个案例，全部一次通过 |
| v8 | 117 | 0 | 23 | **2** | stripe cache 伪优化被 `grow-level`/`grow-same` 的 ENOSPC 抓住（见 3.1 前的段落） |
| v9 | 119 | 0 | 23 | 0 | 恢复上游 `update_cache_size()` 换算，两个 grow 用例重回逐字一致 |
| v10 | 120 | 0 | 23 | **3** | 新增 64K chunk 护栏，暴露 `--chunk` 无后缀被当扇区 |
| v11 | 123 | 0 | 23 | 0 | `parse_size` 缺省单位改回 KiB |
| v12 | 129 | 0 | 23 | 0 | RAID1 缺省尺寸 64 KiB 取整 + `units-*` 六案例，全量 152 案例 0 失败 |
| v13 | 129 | 0 | 23 | 0 | f10 提示表入位后的全量重跑：兼容入口构件逐字节未变，152 案例依旧 0 失败 |
| v14 | 128 | 0 | 23 | 0 | stripe cache 入参修正（`ffd4b89e…`）后的全量重跑；`grow-level`/`grow-same` 仍与上游一致，无 ENOSPC 回退。案例数 151 而非 152，原因是 `incremental-stop` 在参考侧碰上 4s 轮询竞态被跳过（见第 3 节最后一条） |
| v15–v19 | — | — | — | — | 内部/外部位图与尺寸语法族的分轮取证轮，`.state/parity-v15..v19.txt` 未保留，计数从 v20 起记录 |
| v20 | 219 | 3 | 22 | 0 | 外部位图文件（上游 `CreateBitmap` + `SET_BITMAP_FILE`）接通；残余 FORMAT 是 create 告警顺序、build 位图尺寸、parity 空壳确定性 |
| v21 | 243 | 0 | 22 | 4 | `parse_size`（util.c:351）语法门下移到解析期；`--size=max`/变长偏移的超级块分叉首次暴露为 FAIL |
| v22 | 252 | 1 | 22 | 3 | `--build` 级别白名单、`--level` 别名/dup/invalid 文案；raid0 强制布局 detail 的 `-unknown-` |
| v23 | 267 | 0 | 22 | 3 | create 的 `Defaulting`/v1.x 前置超级块 Note；新阵列 clean 判定改按 `resync_offset` |
| v26 | 290 | 0 | 8 | 0 | `--wait-clean`、残留超级块 warn/ask、缺盘无 `--run` 的降级启动、模式冲突与缺参数文案族 → KNOWN 22 → 8 |
| v27 | 291 | 0 | 7 | 0 | misc 动作必须写在设备名前、`ident_set_devname` 门（config.c:209-256）、`--query`/`--incremental` 缺失设备文案 → 摘掉 `PARITY-MISC` |
| v29 | 295 | 0 | 3 | 0 | AutoDetect 模式、`-b` 六模式门、`--uuid/--name/--super-minor` 解析期语法、`--homehost` 归一 → 只剩 grow-shrink / manage-test / query-inactive |
| v30 | 295 | 0 | 2 | 0 | `--dump`/`--restore`、conf 成员枚举（DEVICE 行 + `conf_get_devs`）、`/dev/md/<name>` 命名链 |
| v31 | 294 | 1 | 1 | 2 | `/run/mdadm/map` 读写接入后，外部位图 assemble 的取名与 stdio 次序分叉显形（`bitmap-external-*`） |
| v32 | 296 | 0 | **1** | 0 | 命名阵列全链、`--assemble --scan` 对 0.90、`udev_is_available` 反向修正 → 已知边界收敛到只剩 `PARITY-GROW-SHRINK` |
| v33 | 317 | 0 | 1 | 0 | create 的四条盘检（Create.c:849-881）新增 21 案例，首轮即全部逐字节一致 |
| v34 | 317 | 0 | 1 | 0 | FS/分区表告警组固化后的全量重跑 |
| v36 | 340 | 0 | 1 | **2** | `--incremental` 全链（`inc-*`）与 0.90 `same_uuid` 文本匹配修正；`m90-uuid-super/sysfs` 两处 FAIL 经 g80 取证是 VM 上的陈旧构件 |
| v40–v41 | 381 | 0 | 2 | 0 | `inc-*` 用例族固化；比较器收紧（页首程序名不再折叠、未登记 FORMAT 不再静默）后 `PARITY-UPSTREAM-BUG` 又命中一例 |
| v42 | 403 | 0 | 1 | **1** | MoveSpare 组（`movspare-*`）首轮全一致；`quiet-stop` 撞上 `snapshot_state` 的 TOCTOU |
| v45 | 404 | 0 | 1 | 0 | 幻象设备重试 + 回退 `inactive` 后归零 |
| v46 | 413 | 0 | 1 | 0 | `--udev-rules` 落码（`policy.c:479-928`），`urules-*` 组首轮即一致 |
| v47 | 437 | 0 | 1 | 0 | POLICY 消费端 auto 门（`incpol-*` 组） |
| v48 | 545 | 0 | 1 | **2** | `--grow` 门序/raid1 捷径/linear `--add` 与 csum 读侧用例族同轮入套件；`csumrun12-manage-add`、`growr1-cut` 两处 FAIL → 21.1/21.2 |
| v49 | 549 | 0 | 1 | **1** | 验证位区抄写与降级门两处修复（第 21 节）；残余 `force-r6d-run` 定为内核竞态（第 22 节） |
| v50 | **550** | 0 | 1 | 0 | assemble 改真 `reopen_mddev` 后复跑归零，`force-r6d-run.recovery` 首次参与判定且两侧一致 |
| v51 | **550** | 0 | 1 | 0 | 交付构件（`a19bee86…`）的重跑：仅注释改动使哈希变化，551 例集逐字不变 |
| v52 | 498 | 0 | 1 | **69** | crafted reshape 用例族（24 例）首次入套件 → 568 例；`Superblock::create()` 把 `new_*` 预置成阵列自身值的写入侧回归被 `create-*` 全线 `super differs` 抓住（见 24.4 末） |
| v53 | 573 | 0 | 1 | **1** | 去掉 `new_*` 预置 + `serialize()` 不再掩 `REPLACEMENT`/`NEW_OFFSET` 后 575 例；唯一 FAIL `incres-detail` = `--detail` 缺未启动阵列的 sysfs 回退（见 24.7 第 2 条） |
| v54 | 573 | 0 | 1 | **1** | 上一条的 sysfs 回退修好后 reshape 族 24 例全绿；FAIL 换到 `quiet-manage-fail`，g147 六轮实测定为内核 `blocked` 窗口（见 24.7 第 3 条） |
| v56 | **574** | 0 | 1 | 0 | 交付构件（`7d8c3ac8…`）：`quiet-manage-fail` 改按 `-idle` 快照判定后归零（v55 是在 harness 定稿前启的，已作废重跑） |
| v57–v59 | 620 | 0 | 3 | 0 | POLICY 域匹配（25–26 节）与集群位图磁盘格式（27–28 节）批次；`inodom-90`/`manage-add090` 定为 `PARITY-MANAGE-090`，用例集 574 → **623** |
| v60 | **668** | 0 | 3 | 0 | `--prefer`（29 节 `map_dev_preferred`）与 MANAGE `--re-add --update=devicesize/bbl/no-bbl/force-no-bbl`（29 节）落码；623 → **671** 例（+48）；harness 四处确定性/覆盖修正（见 8.2）后 0 FAIL |
| v61 | **670** | 0 | 3 | 0 | 第 30 节两支：`--update=byteorder` 与 `--metadata` 的 argv 顺序依赖（mdadm.c:757 `case 'U'` 读 `c.metadata`）、`--assemble --scan` 下 super-user 门（1366）先于 scan 门（1458）；671 → **673** 例（+2 `assemble-byteorder-*`），构件 `79054e12…` |
| v62 | **688** | 0 | 3 | 0 | 第 31 节六支：`--examine --brief` 的非块设备 O_DIRECT 门（`brief-examine-*`，4）、`--monitor` 启动 banner（`monitor-banner-*`，3）、`--monitor --increment=<非 1..99 整数>` 门（`monitor-increment-*`，4）、`--monitor` 重复 `--program/--mail/--delay/--pid-file` 的首值保留 + ignored 告警（`monitor-repeat-*`，4）、build `--verbose` 不再多打 `size set to`（`build-verbose`，1）、`--incremental --run --scan` 上游段错误的 KNOWN 登记（`inc-run-scan-known`，1）；673 → **691** 例（+18），KNOWN 3 → 3（新增 `PARITY-UPSTREAM-CRASH`、`query-inactive` 的 `PARITY-UPSTREAM-BUG` 仍无例命中），构件 `4d7e980c…` |
| v64 | **702** | 0 | 3 | 0 | 第 32 节：`mdadm.conf` 的 `SYSFS` 行解析侧（`sysfs.c:1041-1101` 六条告警、规则表/属性表双头插）与唯一可达消费点（`Assemble.c:1212`）落码，`sysfs-*` 11 例入套件；691 → **705** 例，构件 `c2c6527e…` |
| v65 | 701 | 0 | **1** | **3** | 第 33 节 0.90 加盘写侧落码后的首轮：两条 0.90 用例的 `.super` 换成新 `save_super0()` 逐字段比对，只剩 ctime/utime（两侧各自建阵的挂钟时刻）与 `array_uuid` 分叉；`stopbusy-manage` 撞上 `array_state` active/clean 的写回窗口（其余三张 `stopbusy-*` 全 SAME、rc 与文案逐字全等） |
| v66 | **704** | 0 | **1** | 0 | 比较端两处确定性归一（`normalize_super` 折 ctime/utime；`stopbusy-stop`/`-stop-quiet`/`-manage` 把 active/clean 折成 `<running>`）后复跑归零；`inodom-90`/`manage-add090` 从 `PARITY-MANAGE-090` 翻成普通断言、该 marker 随之摘除，KNOWN 只剩 `grow-shrink`；仍 705 例，构件 `e5f9337a…` |
| v67 | **746** | 0 | 0 | **1** | 收缩 reshape 第二批（`grow-shrink-nobk`/`-r5`/`-r0` 三支各带 `base-create`/`base-detail`/`stop`，共 12 例）与 external 拒绝面（`ext-*` 30 例，见 36.6）入套件，705 → **747** 例（+42；逐名比对 v66/v67 的用例集合：新增 42、移除 0）；`PARITY-GROW-SHRINK` 摘除后 KNOWN 归零；唯一 FAIL = `grow-shrink-nobk`，退码/stdout/stderr/sysfs 终态全等而盘上 `data_offset`/`data_size`/`new_offset`/`reshape_position` 四项不一致（见 35.8），构件 `e9648e9f…` |
| v68 | **751** | 0 | 0 | **1** | `set_new_data_offset()` 快路落码后全量复跑，747 → **752** 例（逐名比对 v67/v68 的用例集合：新增 5、移除 0，新增的就是 `grow-shrink-nobk-r5` 一族的 `-base-create`/`-base-detail`/`-trunc`/本体/`-stop` 五例）；35.8 的那一项盘上几何缺口闭合——`grow-shrink-nobk` 转 PASS（`.state/parity-v68.txt:402`）；唯一 FAIL 是新增的 `grow-shrink-nobk-r5`（`.state/parity-v68.txt:400`），两侧 rc=1、终态全等，只 stderr 的设备名不同（`/dev/loop22` vs `loop19`）—— VM g195 用 strace 定位到 `sra->devs` 的 readdir 序与 `map_dev()` 全名两处候选自造，见 35.10 |
| v69 | **752** | 0 | 0 | 0 | readdir 序与 `map_dev()` 全名两处修复后的全量回归（构件 `7b5ca17d…`），**752 例全绿**（0 FAIL / 0 KNOWN）：`grow-shrink-nobk-r5`（`.state/parity-v69.txt:400`）转 PASS，两侧 stderr 均为 `Cannot set new_offset for /dev/loop22`，所有其余 `grow-*` 例未被打回去，收缩族 21 例逐名全绿。套件 747 → **752** 例（逐名比对 v68/v69 的用例集合：新增 0、移除 0）——用例集本轮不变，FAIL 归零完全来自候选代码修正，见 35.10 |
| v70 | **820** | 0 | 0 | 0 | 0.90 grow 族第一次进全量套件（构件 `dacb5936…`，即 38.10 里因 `cargo fmt` 行号内嵌串漂移而换 md5 的新构件）：752 → **820** 例，逐名比对 v69/v70 的用例集合新增 68、移除 0，68 = 十七支 × 四行（`grow-090-*` 八支见 38.2、`grow-090-add-*` 三支见 38.7、`grow-090-size*`/`-chunk-same`/`-layout-same` 六支见 38.9/38.10），**820 例全绿**（0 FAIL / 0 KNOWN），逐支产物与两侧文案见 38.12 |

v14 之后命名差异已经不再是已知边界：`/dev/md/<name>` 的节点创建、`udev_is_available()` 判定
（udev.c:42，含 `MDADM_NO_UDEV`）与超级块 `name` 字段优先取名都已落码，`assemble-scan`、
`partition-scan` 在 v32 起逐字节一致。同理，v14 表里还挂着的几个 marker 现在都已无案例命中
（脚本只在真有差异时才套用 marker）：

| marker | v33 状态 |
|---|---|
| `PARITY-MD-NAME` | 已实现命名阵列全链，`assemble-scan` 逐字节一致 |
| `PARITY-MISC` | `--misc` 家族（含 `-R/-o/-w`、多设备逐台分派）已按上游落码 |
| `PARITY-TEST-EXTENSION` | create/build/assemble/grow 的 `--test` 退出码与输出同上游（均为 2） |
| `PARITY-FORMAT` | `version`/`help`/`detail-missing`/`examine-nonblock`/`missing-value`/`unknown-option` 全部逐字节一致 |
| `PARITY-UPSTREAM-BUG` | 本轮 `--query` 未激活节点两侧同为 rc=1；上游 134 只在它自己那侧的旧状态复现，不再作为边界 |
| `PARITY-CREATE-EXISTING`/`PARITY-MEMBER-FLAGS`/`PARITY-MANAGE-TEST` | 各按 `Create.c:969` 的 ask 语义、成员标志同步、`Manage.c:1721-1729` 落码后转 PASS |

v67 之后 parity 套件已无 KNOWN 标记（`PARITY-GROW-SHRINK` 连同其余 marker 的用例命中全部归零）。
v67 的唯一 FAIL `grow-shrink-nobk` —— 不给 `--backup-file` 的 1.x 收缩在盘上成员几何上与上游
不一致 —— 已随 `Grow.c:2478-2694` 快路的落码在 v68 转 PASS（见 35.8/35.9），收缩不再属于
“范围外”那一档。v68 留下的唯一 FAIL 是同一支路里两个候选自造的细节（成员遍历序与报错设备
名），已按 g195/g196 取证修复，parity-v69 全量回归确认 752 例全绿（见 35.10）。

## 5. 已知缺口与再评估条件

本轮之后这一张表**没有活口**：14 行里 13 行已按上游取证关闭（`grow` 的 0.90 reshape 族是最后一条，见 38.2/38.6/38.7/38.9/38.10/38.11，并在 parity-v70 以 68 行入全量套件、820 例全绿，见 38.12），1 行（reshape 进度面板与 monitor 事件流）判定为产品功能而不是 mdadm 兼容面，已移到 6.1。剩下的口径不再以“缺口”记：external 容器语义是**明确判定不纳入**（理由与替代方案见 7.5），README 记在案上的有意偏差（自造 `/run/mdadm/mdadm-grow-<name>.<pid>.backup` 关键区载体、`--freeze-reshape` 死参数、不复制上游崩溃）各自都有逐字取证与专门的复验用例。

| 缺口 | 现状 | 触发再评估的条件 |
|---|---|---|
| ~~>100 GiB 设备上上游自动启用 internal write-intent bitmap~~ | **已关闭**（v19–v20）：`--bitmap=internal`/`<路径>`/`none` 在 create/build/grow/assemble 四个入口落码，位图空间按上游 `choose_bm_space()`，>100 GiB 的自动启用同样复刻 | — |
| ~~`/dev/md/<name>` 自动装配命名~~ | **已关闭**（v30–v32）：取名、节点创建、`/run/mdadm/map` 读写与 `--stop`/`--detail --scan` 的按 map 取名都已实现 | — |
| ~~`--incremental <dev>` 主链~~ | **已关闭**（本轮）：`Incremental.c:49-644` 的门序、5a/5b、`count_active`/`enough` 启动判定、`--export` 三行与退出码都已落码，`IncrementalScan()` 改按 `/run/mdadm/map` 遍历；真值见第 9 节 | container 分支（external metadata）仍在 7.1；POLICY 行的**生产端**与消费端的 `auto=` 已关闭（见第 12、13 节），`action=`/`domain=` 两支也已关闭（本轮，见第 25 节） |
| ~~`--update` 各子动作~~ | **全部已关闭**（v29–v31 + 本轮）：1.x 的 `uuid/name/homehost/super-minor/resync-byte/ nopdl summaries` 与 0.90 的对应子动作、`metadata`（0.90→1.0 现造超级块）、`byteorder`、**`revert-reshape`**（两支全复刻，含 `--invalid-backup` 捷径与 `delta_disks` 的无符号比较，见 24.4）都已按上游文案与退出码落码；cluster 专用的 `nodes`/`home-cluster` 也已关闭（见第 28 节）；**MANAGE 侧的 `--re-add --update=devicesize/bbl/no-bbl/force-no-bbl` 四值也已关闭**（`apply_readd_devicesize`/`apply_readd_bbl` 复刻 `super1.c:1366-1427`/`1484-1495` 的三支，走 `update_super1`+`store_super` 落盘，见第 29 节）；本轮再把 `--update=byteorder` 与 `--metadata` 的互斥改为按 argv 顺序判定（上游 `mdadm.c:757` 在 `case 'U'` 处读 `c.metadata`，见 30.1） | 靠备份文件搬数据的 reshape 续做场景需要断电用例 |
| ~~`--prefer=<子串>` 的显示名选择~~ | **已关闭**（本轮，见第 29 节）：`map_dev_preferred()`（`lib.c:276`）按 preferred 桶（`/dev/md/` 前缀或 `strstr(name,"/值/")`）取最短、命中不了回落 regular 最短的语义，已接进 `--detail`（含 `--brief`/`-v`/`--scan`）、`--query`、`--monitor`；VM g174 T1–T7 两侧逐字全等 | — |
| ~~减少 `raid-devices` 的收缩 reshape（CLI/sysfs 面）~~ | **已关闭**（本轮，见第 35 节）：上游从来没有一道“不支持收缩”的门，四支行为（`analyse_change()` 的中间形态、两道 spare 门、`Grow.c:3315-3323` 的 reduce 门、`Grow.c:1470-1476` 的 raid0 中间形态）已逐个转写进 `native.rs` 的 reshape 链；VM g194 的 33 例两侧对拼 31 IDENTICAL，parity 的 `grow-shrink`/`-r5`/`-r0` 三支从 KNOWN 翻成普通断言，`PARITY-GROW-SHRINK` 已摘 | 盘上几何那一半也在 parity-v68 闭上了：`grow-shrink-nobk` 转 PASS，四项几何两侧逐字相同（见下一行与 35.8/35.9）；同轮新增的 `grow-shrink-nobk-r5` 只剩 stderr 的设备名不同，已按 35.10 的 g195/g196 取证修复，parity-v69 已确认 752 例全绿 |
| ~~不带 `--backup-file` 的 1.x 收缩 reshape：成员超级块几何（`data_offset`/`data_size`/`new_offset`/`reshape_position`）与上游不一致~~ | **已关闭**（parity-v68，见 35.8/35.9）：候选补上 `Grow.c:2478-2694` 的 `set_new_data_offset()` 快路后，`.state/parity-v68/mdadm-parity/{ref,candidate}/grow-shrink-nobk.super` 里四台成员的四项都是 `data_offset=198656`/`data_size=325632`/`new_offset=194560`/`reshape_position=262144`（v67 时候选还是 `4096/520192/0/0`），与 35.8 从 `super1.c:1019-1081` + `Grow.c:2437-2476` 反推的值逐字相同。上游公式链与候选此前的分岗原因保留在 35.8 | 收缩本身已不在缺口列，但两支仍不在保证范围：① `delta_disks < 0` 支（`grow-shrink-nobk-r5`）的报错设备名依赖 `sra->devs` 的 readdir 序与 `map_dev()` 全名，35.10 已修并拿 g196 两侧逐字全等钉住，parity-v69 已确认 752 例全绿；② VM 上内核从不拒那串 `new_offset` 写入（两侧都是 `EINVAL`），走不到 `Grow.c:3369-3381`，那两句回退文案仍只有行号依据 |
| ~~0.90 阵列的 `--grow` reshape 族（`--raid-devices`/`--layout`/`--level`/`--data-offset`/`--add`/`--size`/`--chunk`）~~ | **已关闭（CLI/sysfs 面，本轮，见 38.2/38.6/38.7）**：候选原先在 `grow()` 里按 `major_version == 0` 整族拒掉（一句中文内部错误），而上游 0.90 带 `--backup-file` 能真做完收缩（g194 `r6-4-090b` 退 0、盘上 `Raid Devices : 3`），不带则退 1 报两行 `Cannot grow - need backup-file`（`r6-4-090n`）。那道门摘除 + `max_devs` 按 `super_by_fd()` 分流后，VM g232 的 D1–D8 八支 **516/516 行两侧逐字**（只剩 D8 立即态两对 `(S)`，已按 38.5 归内核），入 parity 为八支 `grow-090-*`；`--grow --add` 那一族按 `Grow.c:3224-3231`（上游本来就复用 `Manage_subdevs()`，候选复用已闭的 `manage_add0()`）落码后拿 g235 上游真值 + g236/g237 两侧对拼验收，入 parity 为 `grow-090-add-*` 三支。**“需要先补 super0 盘尾关键区备份/回滚才能做”这个前提被源码推翻**：`reshape_super()` 对非 external 元数据直接 `return 0`，`child_monitor` 只读盘取 UUID，落盘的 reshape 字段全靠内核 `super_90_store()`（md.c:1663-1671）回写 | 两支不在保证范围（③ 本轮已闭）：① 无 `--backup-file` 时上游把关键区写进 spare 盘（`Grow.c:3439-3456`），候选沿用与 1.x 同一处自造 `/run/mdadm/mdadm-grow-<name>.<pid>.backup`（`default_reshape_backup_path()`，README 已记在案的有意偏差，重塑结果两侧逐拍 md5 相同）；② 半截中断的 `--continue`/`--update=revert-reshape` 与断电用例（`minor_version > 90` 的 0.90 仍在 `MemberUpdate::Gap`，`native.rs:10842-10843`）——这一支需要可控制断电的取证面，不是纯 CLI/sysfs 能闭合的；**判定与解除条件已写在 38.11**；③（已闭，本轮）0.90/1.x 的 `--grow --size`（增大 / `max` / 同值 / 越界）与同值 `--chunk`/`--layout` 六支已按 `Grow.c:1985-2165` 的容量段 + `Grow.c:2171-2181` 的 “See if there is anything else to do” 门落码：只给 `--size` 时上游做完容量段就 `goto release`，永不进 `reshape_array`，所以 0.90 也不需要 `--backup-file` —— g238/g239 上游真值 + g240 两侧复验（38.8/38.9/38.10），入 parity 六支 `grow-090-size*`/`-chunk-same`/`-layout-same`（六支的两侧五类产物逐字全等已在 parity-v70 复核，见 38.12） |
| ~~0.90 阵列的加盘（`--manage --add` 与 `--incremental` 备盘）~~ | **已关闭**（本轮，见第 33 节）：读侧本就逐字全等，写侧已按 `add_to_super0()`（`super0.c:839-866`）+ `write_init_super0()`（`super0.c:921-949`）落码，盘表形状由 parity 新加的 `save_super0()` 以 `O_DIRECT` 逐字段比对；`PARITY-MANAGE-090` marker 连同 `inodom-90`/`manage-add090` 两条哨兵用例在 parity-v66 翻绿/摘除，域门仍由 `inodom-90-domain` 逐字钉住 | — |
| ~~`--create -v --force <busy>` 的元数据回退链（g178 M-L）~~ | **已关闭**（本轮，见第 37 节）：那两行的作者不是 `Create.c`/`Examine.c`，而是 `mdopen.c:106-130` 的 `create_named_array()` —— `mdopen.c:124` 在 `/sys/module/md_mod/parameters/new_array` 打不开或 `write` 不完全时打一句 `Fail to create %s when using %s, fallback to creation via node`（行尾无句号）并 `return 0`，让 `mddev_open()` 的 `341`/`350`/`374` 三个调用点回落到“按节点名建”。候选按同一判据落码（`native.rs` 里该文案的站点），VM g215 六例两侧逐字全等（`.state/g216/g215-{up,ca}.txt`，diff=0）；`--build -v` 多打 `size set to` 那一侧仍按第 31.5 节 | — |
| ~~没有残留 mddev 空壳的机器上 `--assemble` 会整体失败~~ | **已关闭**（本轮，见第 37 节）：这一支的分歧不是候选少做了一步，而是文案归错了上游代际。上游 4.3 在“本次 `new_array`/mknod 建出来的 mddev 又被内核销毁”的机器上根本走不到 `SET_ARRAY_INFO`：`Assemble.c:1764-1767` 的 `sysfs_init(content, mdfd, NULL)` 一失败就打 `Unable to initialize sysfs` 并 `goto out`（同一句在 `Assemble.c:1976-1979` 的 `assemble_run()` 再来一次），既然 `goto out`，`Assemble.c:1917` 那发补的 STOP_ARRAY 就不执行，mddev 生命周期与这一支无关。候选原先打的 `failed to set array info for /dev/md7: No such device` 是主机 `/sbin/mdadm` **v4.5** 的措辞，不是 4.3 的。落码：`assembly_sysfs_ready()`（`native.rs:5233`，判据是 `/sys/block/<devnm>/md` 是否目录，对齐 `sysfs.c` 的 `sysfs_init()` 目录那一半）挂在 chosen_drive 超级块重读 + `getinfo_super` 之后、逐槽核对之前（`native.rs:12505-12514`），单测 `md_ioctl.rs` 的 `sysfs_init_requires_the_md_directory`。真值：主机 g218 六例（E1/E2 具名装配、E3/E4 `--assemble --scan`、E5/E6 先手工留壳）——改码前 `.state/g218-host-43.out` 的**三对各有且只有一行不同**（文件第 11/41/73 行，就是 E2/E4/E6 那三次 `--assemble` 的落点：E2/E6 候选打 `failed to set array info for /dev/md7: No such device`，E4 打同一句的 `/dev/md/7` 写法），改码后 `.state/g218-host-43b.out` 三对逐字全等（6/7/8 行，零差异）；E5/E6 那一例两侧都另有 `Fail to create md7 … fallback to creation via node` + `Unable to initialize sysfs` 两行、退 1、`shell: no`（第 37.4 节）；4.5 侧原话留在 `.state/g218-host.out` 作代际差记录 | —（parity 一侧仍被每轮 `ensure_md_shell` 结构上隔开，见 32.5，所以固化面是主机 g218 而非 parity） |
| ~~reshape 进度面板 / monitor 事件流（g1、g2）~~ | **不是 mdadm 兼容缺口**（本轮判定，已移到 6.1 产品路线图）：上游 `--monitor` 的对外事件面只有三支 —— `Monitor.c:718-729` 的 `alert()` 次序（先 `pr_err` 消息 → `execute_alert_cmd()` → 邮件 → syslog），其中 `Monitor.c:617-632` 是 fork 后一次 `execl(info.alert_cmd, info.alert_cmd, data->event_name, data->dev, data->disc, NULL)`（失败打 `Cannot fork to execute alert command`），`Monitor.c:678-684` 是 `log_event_to_syslog()`，`Monitor.c:204-214` 是 `--scan` 无收件人时的退 1 与 `Monitor using program %s`。这三支候选已逐字复刻（`native.rs` 的 alert 链与 1015 的那句，见第 11 节），**没有面板、SSE、时间序列 API 可对拼** —— 上游根本没有这些输出 | —（产品侧推进见 6.1） |
| ~~grow 对“数据不搬”的级别变化仍跑完整 suspend/checkpoint 协议~~ | **已关闭**（本轮，见第 37 节）：上游 `Grow.c:3235-3280` 的 `backup_blocks == 0` 捷径（注释就是 `No restriping needed`，`unfreeze(st)` + `return 0` 在 3278-3279）已按 `immediate_takeover` 落码。三门来自 `analyse_change()` 的 `Grow.c:1696-1702`（数据盘数、layout、chunk 三者都不变 → `re->level = new_level`、`backup_blocks = 0`），候选侧是 `no_restripe_gates_hit`（`reshape_layouts_equal` + `level_data_disks()` 两侧相等），chunk 那一条由 `Grow.c:1872-1875` 的 level/chunk 互斥门天然成立；命中后 `reshape_array` 只剩 `Grow.c:3163` 的 `impose_level()` 与捷径里的 `raid_disks`，既不创建备份文件、不做关键区备份、不 fork monitor，也就没有那三次 `suspend_*` 写。`--data-offset` 会把 `backup_blocks` 填回 `before.data_disks × chunk/512`（`Grow.c:3233-3234`），于是三门命中但捷径不走 —— 两支的分工是“三门决定中间形态是不是目标级别，`--data-offset` 决定要不要搬数据”。真值：VM g212 H1（raid5/4/parity-last → raid4 只输出一行 level changed、`reshape_position` 仍 none、超级块 Events 只 +1、`State` 停在 clean、给的 `--backup-file` 路径不创建）与 VM g213 H6（同形状加 `--data-offset=2048` → level changed + already has that data_offset + aborting level change 三行、退 1） | 半截中断的续做/断电用例仍不在保证范围（与第 20 行 0.90 那一支同一道门槛） |
| ~~集群位图（`--homecluster`/`--nodes`/`--update=nodes`/`--update=home-cluster`）~~ | **已关闭**（本轮，见第 28 节）：`write_bitmap1`/`write_bitmap0` 逐槽写、`is_bitmap_dirty`、`UOPT_NO_BITMAP` resync 推回、空间门（nodes>254 拒绝）、读侧 Cluster Name 输出都已落码；PPL/IMSM external 仍拒绝 | PPL 需内核 sysfs ppl 属性；IMSM external 依赖 metadata 容器语义（已判定不纳入，见 7.5） |

## 6. 下一轮建议（保持收益/成本比排序）

本轮已把上一版的建议 3（错误提示分层）落地为 f10，并顺手补上了 audit 维度里缺的同步趋势（f11）：

1. **把速率序列暴露到 API**（S）：`GET /api/arrays/:name/sync` 加 `speed_history`/`trend` 字段，
   `InspectionArray` 加同样的结论，让外部监控不必解析 CLI 文本。它同时是 6.1 两项的地基，
   但它本身是可被脚本消费的真实缺口，所以仍留在兼容轮里。
2. **`raidman-mdadm --version` 与上游版本号语义**（S）：当前输出项目版本。**不建议**伪报
   `mdadm - v4.3`：依赖 `mdadm --version` 的脚本往往是在判定能力（如 cluster/PPL 支持），
   伪报会把“不支持”遮成“支持”；需要兼容时应新增显式开关而不是改默认输出。
3. **hint 子串表的覆盖扩展**（S）：表里只有 18 条，后续按真实工单补充；新增时必须同步
   `scripts/cli-hints.sh` 至少一条案例，避免提示文案被改成与错误正文无关的话。

parity-v70 之后，第 5 节这张表已无活口，兼容面剩下的不是“未做的门”而是“需要新取证条件的两件事”：
38.11 的两道前置（把无 `--backup-file` 的关键区载体改成上游的 spare 盘 + 能定格重塑中间态的取证面），
以及 7.5 已判定不纳入的 external 容器语义。在这两条落地前，继续扫纯 CLI/sysfs 面对拼
（本轮 g224–g240 的模式）能拿到的增量已经拿完。

上一版的建议 1/2（monitor 事件流推送与 reshape 进度面板）本轮判定为**不属于 mdadm 兼容
面**，已移到下面的 6.1；上一版的建议 6（`No restriping needed` 早退路径）本轮已落码关闭，
见第 5 节的对应行与第 37 节。

### 6.1 产品路线图（本项目功能，不计入兼容缺口）

判定：这两项在上游没有可对照的输出面，因此不占第 5 节的“缺口”名额，也不参与 parity 对拼。

| 项 | 成本 | 已有地基 | 上游一侧的事实（为何不是兼容缺口） |
|---|---|---|---|
| **g2 monitor 事件流推送** | M | 事件源已在 `Monitor` 内成型（三次采样 → 事件），缺 SSE 广播与前端订阅 | 上游事件面就是 `Monitor.c:718-729` 的 alert 三支（`execute_alert_cmd()` 的一次 exec、`send_event_email()`、`log_event_to_syslog()`），候选已逐字复刻（第 11 节）；SSE 推流是它们之外的产品能力 |
| **g1 reshape 进度面板** | M | `/var/lib/raidman/sync-speed.json` 里的 `(at_unix, speed_kib)` 序列 + `sync_completed` 就是面板需要的时间序列，只剩读侧聚合与画图 | 上游只有 `/proc/mdstat` 的 reshape 行与 `Grow.c` 的 `--wait` 轮询，**从来没有进度面板**；候选在文本读侧已逐字对齐，面板只能按自己的 UX 设计 |

## 7. 上游功能全量盘点（盘点于 parity-v46 基线；第 13–24 节的增量已就地更新）

盘点方法：以上游 4.3 源码为枚举面（`mdadm.c` 的选项表 + 各 `*.c` 的入口函数），对每个未覆盖项
给出上游文件:行与候选站点。下面的行号均为本轮实测核对过的位置；候选一侧的 `native.rs` 行号会
随后续改动漂移，定位请以函数名为准。

### 7.1 明确拒绝（有代码站点，不是默默吞掉）

| 选项 / 能力 | 上游依据 | 候选站点 | 拒绝理由 |
|---|---|---|---|
| `--nodes=<n>` 的**集群运行时**（DLM/CSM 锁） | `Cluster.c` 锁管 + `mdadm.c` 的 OPT_nodes | `native.rs` 的 `write_bitmap1`/`is_bitmap_dirty`（已落盘格式，见第 28 节）；真正的锁在位图数据区，单机 loop 无法模拟 | cluster 位图的**磁盘格式**（逐槽写、`--update=nodes`/`home-cluster`、空间门、读侧 Cluster Name）本轮已关闭（第 28 节）；仍不做的只是跨节点 DLM/CSM 加锁本身 |
| `--update` 用于 grow/create 等不写超级块的模式 | `mdadm.c` 的模式门（`O(ASSEMBLE)`/`O(MANAGE)` 之外） | `cli.rs` 的 `validate_update()`（对齐 `mdadm.c:768-786`） | 上游在 assemble/incremental 与 manage 的 `--re-add` 三支改写超级块；候选同此——MANAGE 的 `--re-add --update` 只认 `devicesize`/`bbl`/`no-bbl`/`force-no-bbl` 四值（本轮关闭，见第 29 节），`--update` 配 `--add` 或非 re-add 退 1；grow/create 等模式仍按模式门拒绝，不伪装成 grow 能做的事。`--update=byteorder` 与 `--metadata` 的互斥按 argv 顺序判定（见 30.1） |
| `--path` + `--incremental --fail` | `Incremental.c` 的 subarray/path 用法 | `cli.rs` 的 `reject_unsupported_options()`（现 `cli.rs:1032+`） | 候选不做 container 子阵列增量装配（容器语义整体判定不纳入，理由与替代面见 7.5） |
| `--consistency-policy` + `--create` | `Create.c`（仅 external/imsm 生效） | `cli.rs` 的 `reject_unsupported_options()`（现 `cli.rs:1032+`） | 不声称支持 external 元数据；`--consistency-policy` 只在 external/imsm 路径才有真消费端（容器语义的判定见 7.5） |
| `--write-journal`、`--add-journal` | `Create.c`/`Manage.c` 的 journal disk 与 `mdopen.c` 的 devname 门 | `cli.rs` 的 `reject_unsupported_options()`（现 `cli.rs:1032+`） | 日志盘需内核 `journal/dev` 属性链，无真机验证 |
| `--sparc2.2` | `mdadm.c:1041`（only allowed with --examine） | `cli.rs` 的 `reject_unsupported_options()`（现 `cli.rs:1032+`） | SPARC 超级块布局不在范围 |
| `--write-zeroes` | `Grow.c` 的 reshape 前置清零 | `cli.rs` 的 `reject_unsupported_options()`（现 `cli.rs:1032+`） | 与关键区备份/断电恢复语义耦合，未有专项用例 |
| `--metadata=imsm\|ddf\|gpt\|mbr` 的持久阵列（容器本身） | `super-intel-43.c`/`super-ddf.c`/`super-mbr.c`/`super-gpt.c` | `native.rs` 的 `external_super_layout()`/`ExternalCreate`/`external_super_load()`/`probe_assemble_member()`/`zero_superblock()`（`cli.rs` 把它们解为 `i32::MIN`） | **拒绝面已逐字复刻**（create/examine/assemble/zero 四链 + ddf 的形状/逐盘两支 + `-x` 的三道解析期门，VM g190 四轮共 98 条探针、末轮 95 IDENTICAL，见第 36 节）；仍缺的是容器与子阵列语义本身——上游 `-e ddf --level=container` 真能建容器（`.state/g185/t2-up.txt:128-130`），候选拿中文缺口报而不是伪逐字。MBR/GPT 只做读侧识别（create 的盘检）。**容器语义已判定不纳入**（`mdmon` 第二进程、约两万行盘上格式代码、无固件不可取证），理由与替代面见 7.5 |
| ~~`--detail-platform`~~ | `Detail.c:823-867` 的 `Detail_Platform()`（4.3 已无 `platform_scan()` 这个名字）+ `super-intel.c:2753-2910` | `native.rs` 的 `detail_platform()`（现 `native.rs:18586`）/`imsm_detail_platform()`（`18492`）/`imsm_export_detail_platform()`（`18541`，行号随改动漂移，按函数名定位） | **已逐字复刻无固件退化面**（VM g186 P1 的 97 探针两侧 md5 相同，见第 34 节）；仍报缺口的只有 IMSM 能力真存在时的能力展示与端口枚举 |
| ~~`--udev-rules` 带 POLICY 行~~ | `policy.c:479` 的 `policyline` + `836` 的 `generate_entries` | `native.rs` 的 `udev_rules()`/`udev_rule_entries()` | **已实现**（本轮）：解析、门序、1022 截断、`.temp` 落盘全部逐字节对齐，真值见第 12 节 |
| `--incremental --fail` 对 external 成员 | `Incremental.c` 的 container 分支 | `native.rs` 的 `incremental_assemble()`（站点说明在其开头的未实现清单，现 `native.rs:20961`） | 同上：container 分支属于已判定不纳入的容器语义（见 7.5），候选按非 container 成员走 `Incremental.c` 的常规三支 |
| ~~linear 的在线加盘~~ | `mdadm.c:1617-1628` 的 `Grow_Add_device()` | `native.rs` 的 `grow_add_linear_device()`（行号随改动漂移，按函数名定位） | **已实现**（第 20 节，VM g136/g137 的 s1–s3）：`--grow --add <dev>` 一块、两块、两次都是无输出退 0；`--add` 配其它几何变更仍按上游退 1（`--add cannot be used with other geometry changes in --grow mode.`），`--raid-devices`/`--size`/`--level`/`--chunk` 各按 s4–s9 的文案拒绝，parity `growlin-*` 钉住 |
| ~~减少 `raid-devices` 的收缩 reshape（CLI/sysfs 面）~~ | `Grow.c:3315-3323`（reduce 门）、`1470-1476`（raid0 的 raid4 中间形态）、两道 spare 门 | `native.rs` 的 `grow_analyse_problem()`/`raid0_takeover_shape`/容量门段 | **已关闭**（本轮，见第 35 节）：四支行为逐个按上游文案与门序落码，VM g194 的 33 例两侧对拼 31 IDENTICAL，parity 的 `grow-shrink` 族不再挂 `PARITY-GROW-SHRINK`；盘上几何那一半在 parity-v68 闭合（下一行） |
| ~~不带 `--backup-file` 的 1.x 收缩：`set_new_data_offset()` 快路~~ | `Grow.c:2478-2694`（四支 + E2BIG 重试 + 首盘 ENOENT/E2BIG 回落）、`2437-2476`（`choose_offset`）、`super1.c:1019-1081`（`space_before`/`space_after`）、`3337-3339`（`sysfs_read(GET_DEVS|GET_OFFSET|…)`，`sra->devs` 的 readdir 序在 `sysfs.c:284-350`）、`3346-3400`（`case 0` 免备份直接起 reshape） | 候选已落码：`reshape_set_new_data_offset()`/`reshape_choose_offset()`/`super1_member_space()`/`sysfs_dev_readdir_order()`/`member_map_dev()`/`ReshapeFinisher` 六组站点（逐字行号对照见 35.9/35.10） | **已关闭**（parity-v68，见 35.8/35.9）：`grow-shrink-nobk` 转 PASS，盘上四项几何与上游逐字相同。v68 剩下的 `grow-shrink-nobk-r5` 分歧（readdir 序 + `map_dev()` 全名）已按 35.10 修并拿 g196 两侧逐字全等钉住，parity-v69 已确认 752 例全绿；`Grow.c:2535-2553` 的 `--data-offset` 显式支与 `3369-3381` 的 `EINVAL` 回退文案仍不在保证范围 |
| ~~0.90 阵列的 `--grow` reshape 族~~ | `Grow.c:2522-2530`（`struct mdinfo info2` 未清零 + super0 从不填 `space_before`/`space_after` → `goto fallback` → `return 1`）、`Grow.c:3401-3405`（`case 1:` 的 `Cannot update data_offset on this array`）、`Grow.c:3444-3452`（无备份且数据盘不增的 `Cannot grow - need backup-file` 两行）、`Grow.c:3413-3423`（`Need to backup …K`）、`Grow.c:3224-3231`（reshape 里的加盘 = `Manage_subdevs()`）、`Grow.c:3652-3664`（`release:` 的 `aborting level change`） | `native.rs` 的 `grow()`：`uses_super0` 的加盘段（`Grow.c:3224-3231` 同位，复用 `manage_add0()`）、0.90 缺备份门（含 `critical` 前缀行）、`backup_prep` 里的 `Need to backup` 判据 | **已关闭（CLI/sysfs 面，本轮）**：候选原先按 `major_version == 0` 整族一句中文内部错误拒掉（g219 D1–D5 全撞它），摘门 + `max_devs` 按 `Grow.c:1896-1904` 的 `super_by_fd()` 分流后，VM g232 的 D1–D8 八支 **516/516 行两侧逐字**（唯一两对差异在 D8 立即态的 `(S)`，按 38.5 归内核异步填槽），§35.7 那句“`Grow.c:2522-2528` 仍需在候选里显式复刻”由 D5 的三行逐字闭合（见 38.2）；`--grow --add` 一支由 g235 钉上游真值、g236/g237 两侧对拼后落码（见 38.6/38.7）。**super0 的关键区备份语义本身已不需要候选复刻**——`reshape_super()` 对非 external 元数据直接 `return 0`、`child_monitor` 只 `load_super`/`uuid_from_super` 取 UUID 定位备份，全程不写盘上超级块，落盘的 reshape 字段全靠内核 `md_update_sb` 回写 | 剩两支不在保证范围（③ 本轮已闭）：① 无 `--backup-file` 时上游把关键区写进 spare 盘（`Grow.c:3439-3456` 的 `d != odisks` 支），候选沿用 1.x 那一支同样的自造 `/run/mdadm/mdadm-grow-<name>.<pid>.backup`（有案可查的有意偏差），备份载体不同但重塑结果两侧逐拍 md5 相同（38.2 D7/D8）；② 半截中断的续做与断电用例（`Grow_continue`/`--update=revert-reshape` 在 `minor_version > 90` 的 0.90 上仍留 `MemberUpdate::Gap`，`native.rs:10842-10843`；判定与解除条件见 38.11）；③（已闭，本轮）0.90/1.x 的 `--grow --size`/同值 `--chunk`/同值 `--layout` 六支已有两侧真值并落码（`grow_apply_size_section()` + `shape_keeps_values` 的 layout 项，见 38.8/38.9/38.10），入 parity 六支 |

### 7.2 解析期接受、执行期不分派（下一轮最应该收的口子）

| 能力 | 上游生效点 | 候选现状 |
|---|---|---|
| `--assemble --freeze-reshape` | `mdadm.c:674`；`Assemble.c:1186-1202`：`reshape_active` 且 `delta_disks <= 0` 时无 `--backup-file` 报 `Need a backup file to complete reshape of this array.`，有则 `array_state=readonly` + `Grow_continue(..., freeze_reshape)`；`Grow.c:3491` 打印 `Reshape has to be continued from location %llu …`，`Grow.c:3811` 直接 `exit(0)` | **已按上游定性**（本轮）：解析期五模式门按 `mdadm.c:671-674` 落码（`cli-compat.sh:387-391`）；备份门与 revert 补句在 `native.rs:12665-12690`。但 `c->freeze_reshape` 的两个读者都在 `Grow_continue()` 入参上（`Assemble.c:1200-1202`/`2183-2184`），可到达形状里加不加该旗标逐字相同（g143/g145 共 18 例 diff=0）——它在 1.x 上是死参数，缺口在 reshape 续做而不是 freeze 语义，见 24.5 |
| `--invalid-backup` | `mdadm.c:1088`；`Assemble.c:1877`（吞掉 `Grow_restart` 失败 → `continuing without restoring backup`）、`Assemble.c:700`（`revert-reshape` + `invalid-backup` → `UOPT_SPEC_REVERT_RESHAPE_NOBACKUP`） | **已关闭**（本轮）：备份扫描失败汇总两行、`--backup-file` 对第二行的抑制、以及只在 `if (!err)` 里才失效的那一支都在 `reshape_restore_check`（`native.rs:11514` 起）；换参那一支在 `Assemble.c:700-705` 等价处（`native.rs:9824` 的 `invalid_backup` 字段），真值见 24.2/24.4 |
| `--update=revert-reshape` / `--update=nodes` | `super1.c:1496-1578` 的 `update_super1()` | 两支都已关闭（本轮与上一轮）：`revert-reshape` 捷径支（`super1.c:1515-1524`，含 `delta_disks` 的 `__u32` 无符号比较）与普通反转支（对齐门两行、BACKWARDS 取反、`layout`/`chunk` 互换、`NEW_OFFSET` 三笔翻）全复刻（第 24 节）；`nodes`/`home-cluster` 走 `write_bitmap1` 逐槽写（第 28 节）。`MemberUpdate::Gap` 现在只保留给真正未接的“元数据 × update 取值”组合（如 0.90 上 `minor_version>90` 的 revert-reshape，`native.rs:10842-10843`，判定见 38.11），不再覆盖 nodes |
| monitor 的 spare-group 迁移 | `Monitor.c:322` 的 `if (share && anydegraded)` → `try_spare_migration()`（1167）→ `check_donor()`（1037） | **已关闭**（本轮）：`native.rs` 的 `try_spare_migration()`/`choose_spare`/`move_spare()` 全链落码，`--oneshot`/`--no-sharing` 的 `spare_sharing=0` 门也在；真值见第 11 节 |
| `AUTO` 行策略子系统 | `config.c:783`/`1032`、`conf_test_metadata()`（`config.c:1165`）；`policy.c:425` `disk_policy()`、`593`/`602` 的 action allows | **AUTO 已关闭**：`superblock.rs` 的 `conf_test_metadata()` 已接进 `--assemble --scan`（`scan_assemble()`）与 `--incremental`（`incremental_assemble()`）两道门，`parse_auto` 的语法错误也在解析期退 2。**POLICY 行拆成两半**：生产端（`policyline()` 解析 + `--udev-rules` 规则生成）已关闭，见第 12 节；消费端的 **`auto=` 一支本轮已关闭**（`disk_paths()`/`disk_type()`/`pol_match()`/`pol_new()` 归一 → 与 AUTO 行同一份清单喂 `conf_test_metadata`），见第 13 节。**`action=`/`domain=` 两支本轮已关闭**：`policy_action_allows()`（`mdadm.h:1437` 起）被 `Incremental.c:593`/`602`、`Assemble.c:587`、`util.c:2139` 用作 re-add/force-spare 门，`devid_policy()` 的域被 `Monitor.c:1089` 用作迁移判据（见 9.2、11.1）；整条链**不依赖 libudev**。落码面（单轮扫掠 `policy_for_rules()`、五个消费端、`--path` 饼干、array_try_spare 门序与浮动 spare）与真值表见第 25 节；仅集群面的域消费（需真 dlm/corosync）仍不在范围 |
| `udev_block()` / `udev_unblock()` 的 `/run/mdadm/creating-<devnm>` | `udev.c:165`/`188`（**无 libudev 依赖**，只是一个 `O_CREAT\|O_RDWR, 0600` 的锁文件）；调用点 `mdopen.c:339`/`348`/`372`，配对 `Create.c:1032`/`1325`/`1331` | **已关闭**：`native.rs:8462-8504`（`udev_block_in()`/`udev_block()`/`udev_unblock()`）单槽语义与三处删除点都已复刻，parity 的 `snapshot_creating()` 把它拍成可比文件；`mdopen.c:173` 的“udev 不在位时 block_udev 归零”也在内 |
| `udev_wait_for_events()` | `udev.c:123`，调用点 `Monitor.c:364` | 不做：需 libudev；上游 `NO_LIBUDEV` 下自己也只是 `sleep` |
| `--assemble --scan` 与 super-user 门的先后 | `mdadm.c:1366-1371` 的 euid 门在 1458-1466 的 `--update`/`--backup_file` scan 门之前 | **已关闭**（本轮，见 30.2）：`native_dispatch` 的 scan 预检门曾抢在 `validate()` 之前，非 root 下会先报 “not meaningful with a --scan assembly.” 而不是 “must be super-user”；现用 `cli.rs` 新增的 `super_user_denied()` 把预检门限定为只在 super-user 门能过（root）时才进，root 路径逐字节不变 |
| `mdadm.conf` 的 `SYSFS` 行 | `config.c:910-911` → `sysfsline()`（`sysfs.c:1041-1101`）；消费端只有 `sysfs_rules_apply()`（`sysfs.c:989-1015`），可达调用点只有 `Assemble.c:1212` | **已关闭**（本轮）：解析侧六条 pr_err 逐字复刻（与本机 mdadm 4.5 在 20 份配置上逐字节对拼全等），规则表与属性表都按上游头插存序；消费侧挂在 `reopen_md_array()` 之后、“has been started” 之前，`name=` 比 `mddev` 原拼写、`uuid=` 比裸 `memcmp(int[4])`（含它的端序怪癖）、真写失败静默（4.3 的 `sysfs_set_str` 只 `dprintf`）。取证见第 32 节；写侧已在 VM 两侧对拼十例全等（具名阵列的 `name=` 命中链），并已固化成 `scripts/mdadm-parity.sh` 的 `sysfs-*` 用例族 |

### 7.3 不链进 mdadm 主体的上游程序（判定：不在复刻目标内）

本轮逐个读上游 `Makefile`（mdadm-4.3 tag，`git.kernel.org` plain 拉取后逐行比对）与
源码，结论是这四个名字**都不是 `mdadm` 的子命令或选项**，它们不参与
`mdadm.c` 的 argv 解析，因此不在候选的兼容入口面里：

| 程序 | 上游构建站点 | 实际形态 | 不复刻的理由 |
|---|---|---|---|
| `raid6check` | `Makefile:203`（只在 `everything` 里）+ `242-243`（`raid6check : raid6check.o $(CHECK_OBJS)`） | 自带 `main()`（`raid6check.c:522`），argv 是 `raid6check <md> <start_stripe> <length> [autorepair]` 或 `… repair <stripe> <slot1> <slot2>`；靠 `sysfs_set_num(suspend_lo/suspend_hi)`（`raid6check.c:147-157`）冻住一条带，再直接读成员盘重算 P/Q | 它是“运行中的 raid6 阵列上逐带校验/修复”的独立工具，语法与 `mdadm` 无关；候选的等价能力是 `--check`/`--repair` 的一致性巡检 + 第 15 节的 raid6 repair，不承担按条纹号定点修复的 argv 契约 |
| `test_stripe`（旧文档误作 `test_restripe`） | `Makefile:203` + `236-237`：`test_stripe : restripe.c xmalloc.o mdadm.h` → `$(CC) … -DMAIN restripe.c` | `restripe.c` 的 `main` 开关版，拿它当“脱库搬数据”的手工重塑验证件 | 上游自己就只在 `everything`/`test`（`Makefile:332`）里造它，`install` 不装。链进 `mdadm` 主体的只有 `geo_map()`/`save_stripes()`/`restore_stripes()`（见 7.4），那三个函数的职责候选已覆盖 |
| `swap_super` | `Makefile:203`/`205`/`338`（`clean` 列表），无显式规则，靠隐式链接 `swap_super.o` | 几十行的字节序翻转玩具：`BLKGETSIZE` → `MD_NEW_SIZE_SECTORS` 处读 4K → 逐 4 字节 swap 再写回；源码开头的注释就是 “Don't use this on a real array, use mdadm.” | 上游明示不是生产工具，且只认 0.90 的盘尾保留区；它的正确性没有可对照的上游行为契约 |
| `probe_roms` | `Makefile:172-173`（在 `OBJS` 里）与 `186`（在 `MON_OBJS` 里） | **4.3 里不是独立程序**：`probe_roms.c` 没有 `main()`，只导出 `probe_roms_init()/probe_roms()/scan_adapter_roms()`，`mmap(/dev/mem, 0xc0000..0xf0000)` 扫 ISA 阴影区的 option ROM | 它是 `--detail-platform` 背后的 IMSM 固件枚举器，被 `platform-intel.c` 调用。候选在该入口上复刻的是**退化行为**（无固件时的文案与退出码，见第 34 节），扫描实现改用 `/sys/bus/pci/devices/*/optionrom`，因此没有“复刻 `probe_roms` 程序”这回事 |

VM 侧的发行版事实（`192.168.122.191`，`mdadm - v4.3 - 2024-02-15 - Ubuntu 4.3-1ubuntu2.1`）：
`dpkg -L mdadm` 的可执行文件只有 `/sbin/mdadm` 与 `/sbin/mdmon`，`command -v` 对四个名字
全部报缺——上游 `Makefile` 的 `install:`（`278-293`）确实只装 `mdadm`/`mdmon` 加 man/udev/
systemd 件。所以候选不声称兼容这些命令，也不把它们的输出塞进 `raidman-mdadm`；
若将来要交付 raid6 定点校验，应当是新命令面（自己的 argv 与用例），而不是把
`raid6check` 的语法塞进 `mdadm` 兼容层。

### 7.4 `restripe.c` 的真实链接面（更正 “restripe 未实现” 的旧说法）

链进 mdadm 主体的只三个函数：`geo_map()`（`restripe.c:36`）、`save_stripes()`（542）、
`restore_stripes()`（712），调用点全部在 `Grow.c:4276`/`4854`/`4869`，用途是 reshape 关键区备份，
不是数据搬迁。数据搬迁由内核 `md/raid5` 自己跑；`Grow.c:2001` 显示上游自己也不支持 RAID0 的
组件容量变更（`Component size change is not supported for RAID0`），候选在同一位置拒绝。因此
候选已覆盖 `restripe.c` 在 mdadm 路径上的职责，无需引入独立 restripe 实现。

### 7.5 external metadata（imsm/ddf/gpt/mbr）的容器语义：判定为不纳入

判定：**容器与子阵列的读写语义不纳入复刻目标**。7.1 里那一行的“拒绝面逐字复刻”（第 36 节
g190）就是这一族的最终形态，不再往后推。下面四条理由全部取自本仓库的上游 4.3 源码副本
`.state/mdadm-4.3-src/`（同一份内容在早先的副本 `.state/v43/` 里叫 `super-intel-43.c`，两份
`md5sum` 都是 `40c18d3b8588cb76f6f9d015909d6e05`，所以文档里两种文件名指的是同一个文件）。

1. **体量与性质都不在 CLI 面上**。`wc -l`：`super-intel.c` 13036、`super-ddf.c` 5175、
   `platform-intel.c` 1099、`mdmon.c` 623 —— 四个文件约两万行，几乎全是**盘上容器格式**
   （IMSM 的 `imsm_super`/`imsm_dev`、DDF 的三段头）与子阵列几何推导，不是 argv → 退出码/文案
   的映射。把它们归到“兼容层缺口”会把“能读懂别人的容器”与“能等价回答命令行”混成一件事。
2. **它需要一个第二常驻进程**。external 阵列的元数据写回由 `mdmon` 承担：`util.c:1957` 的
   `start_mdmon()` 先试 `continue_via_systemd(devnm, MDMON_SERVICE, prefix)`（即
   `mdmon@<devnm>.service`），失败才 `fork` + `execl("<proc/self/exe 同目录>/mdmon", devnm, NULL)`；
   起不来的后果直接写在那一支里：`cannot run mdmon. Array remains readonly` /
   `failed to launch mdmon. Array remains readonly`（`util.c:2004-2008`）。mdmon 与 mdadm 之间
   还靠 `/run/mdadm/<devnm>.sock`（`mdmon.c:222`/`236`）与 `/run/mdadm/<devnm>.pid`
   （`util.c:1934`，`mdmon_running()` 在 `1947`）两套进程间状态同步。`mdmon` 既不是
   `mdadm` 的子命令也不是它的选项（见 7.3），要接容器语义就等于先接一个守护进程协议。
3. **门正坐在 grow/manage 的关键路径上**。`Grow.c:3174-3180`（reshape 换级别后
   `if (mdmon_running(container)) flush_mdmon(container);` 与 `st->update_tail == NULL` 的分支）、
   `Manage.c:210-217`、`Manage.c:1004`、`Manage.c:1774` 都以 `mdmon_running()` 为前置；候选在没有
   mdmon 的前提下，任何 external 形状都走不到“与上游逐字相同”的落点——这不是补文案能收的。
4. **无固件/无硬件时不可验证**。IMSM 的元数据语义挂在 `platform-intel.c` 的固件枚举上
   （`--detail-platform` 的**退化面**已逐字复刻，见第 34 节），VM 与主机都没有 IMSM 卷或 DDF
   enclosure；自证只能“自己造容器再自己读”，取证价值低于成本，而写坏真盘上的 imsm/ddf 元数据
   不可回滚。

兼容层已经给用户的出口（替代方案，不是遗留缺口）：

| 需求 | 候选给出的行为 | 取证 |
|---|---|---|
| 识别盘上是不是 external 容器/成员 | `--examine`/`--query` 走 `external_super_layout()`/`external_super_load()` 的只读退化链；gpt/mbr 只做读侧识别 | 7.1 表 + 36.3 的三份只读链 |
| 明确拒绝而不是伪逐字 | create/examine/assemble/zero 四链的拒绝文案、ddf 的形状/逐盘两支、`-x` 的三道解析期门 | 第 36 节（g190 四轮 98 条探针、末轮 95 IDENTICAL） |
| 真要管理 IMSM/DDF | 交给发行版的 `mdadm` + `mdmon`（`dpkg -L mdadm` 的可执行文件只有 `/sbin/mdadm` 与 `/sbin/mdmon`，见 7.3） | 7.3 |
| external → native 的迁移 | 不在兼容层做：`--metadata=1.2` 重建 + 数据搬迁属于运维动作，候选不给在线转换的假入口 | — |

若将来产品决定纳入“外部元数据托管”，最小可交付里程碑按可独立取证切三段：

- **M1（S）**：ddf/imsm 容器的**只读**面 —— `--examine --brief`、`--detail --scan`、
  `--assemble --scan` 遇到容器时的行序与容器/成员设备名两侧逐字对齐；不写盘、不需要 mdmon。
- **M2（M）**：`--create -e ddf --level=container` 的落盘形状（DDF 三段头 + 参考编号）与
  `--zero` 的容器侧清理，两侧盘面对拼；仍显式拒绝任何改几何。
- **M3（L，明确不做）**：mdmon 协议 + `update_tail` 冲刷 + 子阵列在线改几何；imsm 一侧还要
  `platform-intel.c` 的固件枚举。M3 需要产品先决定是否交付这个能力，而不是兼容层自行扩张。

## 8. 最终验证基线（2026-12-10）

构件：`target/release/raidman-mdadm` md5 `e5f9337a93884a1bb1a63b6bced7ccdd` /
sha256 `f9a70ea5334a2baa6caa74ff20a684e20e41d189fe357e2b3a1c15cb1e1fa1a6`；
`target/release/raidman` md5 `516c9d6db2d2d2ebbf67cd55af6672f0` /
sha256 `499ac88dd93fef12b783e556dce2bda3f95819124ceeb8e79936232539bcf731`。
本批全量 parity-v66 与 g179–g181 取证跑的就是这两个文件（VM
`/tmp/raidman-mdadm`，部署后 md5 回校一致为 `e5f9337a…`）；上一基线
构件是 `4d7e980c…`（第 31 节六支），`c2c6527e…` 是第 32 节 `SYSFS` 批次的构件，
本批在其上落第 33 节的 0.90 加盘写侧与 manage 冻结核验后重编译得到 `e5f9337a…`（`cargo build
--workspace --release` 可复现）。bench-v23 的样本仍是更早构件所测：本批六支都只
影响 examine-brief 的 O_DIRECT 打开、monitor banner/range/重复赋值、build `--verbose`
的 `size set to` 抑制与 `--incremental --run --scan` 的 KNOWN 登记，不在 bench 任何
热点循环里，故 bench 场景行为等价、下表计数原样沿用；第 32–33 两批同理：`SYSFS` 只在
`start_array` 里多一处属性写，0.90 写侧只在 `super0` 阵列上分派，也不在这些热点场景上。
上一版基线记的是 parity-v51（构件 `a19bee86…`）与 bench-v22。`a19bee86…` 之后落的是 reshape
批次（第 24 节）与 POLICY/集群位图批次（第 25–28 节）：`Grow_restart` 的盘尾备份还原扫描与失败汇总两行、`start_array` 的
`Need a backup file` 门（含 revert 补句）、`--update=revert-reshape` 两支（含 `delta_disks` 的
无符号比较）、assemble 失败路径的 `STOP_ARRAY`、`--detail` 对未启动阵列的 sysfs 回退，以及
`serialize()` 不再掩 `REPLACEMENT`/`NEW_OFFSET` 的写入侧回归修正；外加 parity harness 的多处
修正与新用例族（`res-*` 19、`incres-*` 5、`clu-*` 20、`flo-*` 9 等）。用例集从 **551** 涨到
**623**（+72）；第 29 节再加 `--prefer`（`prefer-*` 6 例）与 MANAGE `--re-add --update` 四值
（`readd-devicesize-*`／`readd-bbl-*`／`readd-nobbl-*`／`readd-forcenobbl-*`／`readd-force-active-*`
族共 42 例），用例集到 **671**（+48，仍未删旧例）；第 30 节再加 `assemble-byteorder-first`／`assemble-byteorder-meta-first` 2 例，用例集到 **673**；第 31 节再加 `brief-examine-*` 4／`monitor-banner-*` 3／`monitor-increment-*` 4／`monitor-repeat-*` 4／`build-verbose` 1／`inc-run-scan-known` 1，用例集到 **691**；第 32 节再加 `sysfs-*` 11 例，用例集到 **705**；第 33 节不新增案例，只把 `inodom-90`/`manage-add090` 从 KNOWN 翻成逐字断言并给它们补上 `save_super0()`。

- 全量门禁：`./scripts/test-all.sh` 退出码 **0**——
  `cargo fmt --all -- --check` 干净 → `cargo test --workspace --all-targets` **315 passed（core）+
  6 passed（server）**、**零告警** → 前端 typecheck/vitest（6 文件 19 例）/build →
  `cargo build --workspace --release`（**零告警**）→ `scripts/cli-compat.sh` **217 项**
  （本批非 root 与 VM root 各跑一遍，同为 217）+ `scripts/cli-hints.sh` **4 项** → API E2E
  **45 项检查**。
- parity 全量（VM，同机上游 4.3）：**705 案例 = 704 逐字节/语义一致 + 1 KNOWN + 0 FAIL + 0 未分类
  格式差异**（KNOWN 只剩 `grow-shrink`；`inodom-90`／`manage-add090` 已随第 33 节的写侧落码翻绿，
  `inc-run-scan-known`（`PARITY-UPSTREAM-CRASH`）登记的仍是上游那条段错误，本轮两侧同为 rc=0 静默、
  无例命中），产物 `.state/parity-v66.txt`、
  `.state/parity-v66/mdadm-parity/report.md`。`force-r6d-run.recovery` 两侧仍都是
  `yes`（第 22 节）。本轮新增的用例全部纳入严格比较（第 32 节 `sysfs-*` 11 例、第 33 节两条 0.90 用例的逐字段盘表）。
- 效率对比（同机、同 loop、热缓存、同轮交替 A/B、**每场景 15 轮**取中位数，CSV
  `.state/bench-v23.csv`，300 个样本、`rc!=0` 为 0）：

| 场景 | 上游中位(s) | 候选中位(s) | 比率 | 备注 |
|---|---|---|---|---|
| `--detail`（×100） | 0.49 | 0.27 | **0.55** | 15 轮 0 次更慢、区间不相交（与 bench-v22 同值） |
| `--monitor --oneshot`（×50） | 0.20 | 0.13 | **0.65** | 15 轮 0 次更慢、区间不相交 |
| `--create` RAID1（2 盘） | 0.03 | 0.03 | 1.00 | 10ms 量子内 |
| `--create` RAID5（4 盘） | 0.06 | 0.06 | 1.00 | |
| `--stop` | 0.02 | 0.02 | 1.00 | v22 的 1.50 确认为量子摆动（2/15 更慢） |
| `--zero-superblock` | 0.03 | 0.03 | 1.00 | v22 的 0.75 同样只有 1 个量子 |
| reshape 全程（`--grow` + `--wait`） | 3.21 | 3.40 | 1.06 | 两侧都有长尾（up 31.31 / ca 37.81），配对差中位 +0.14s、9/15 |
| `--examine`（×100，4 盘） | 0.89 | 0.94 | 1.06 | 唯一方向一致的变慢（14/15 轮），归因见第 23 节 |
| `--assemble --scan`（3 阵列 / 6 盘） | 0.14 | 0.15 | 1.07 | 配对差 +0.02s |
| `--grow` 调用本身 | 0.08 | 0.11 | 1.38 | 配对中位差 +0.03s，两侧区间重叠（0.06–0.11 vs 0.08–0.15） |

  只有 detail 与 monitor 是真实优势（两侧样本区间不相交、配对 0/15 更慢）；其余八项里
  `examine` 需要单独解释（第 23 节：候选每次 examine 的 syscall 比上游少三分之一，但启动
  地板高 ~0.6ms，本轮 14/15 重现），剩下的 reshtotal（+0.14s，两侧都被内核长尾砸中、区间
  完全重叠）与 assemble/rgrow/create/stop/zero（配对差 ≤ 0.03s = 1–3 个计时量子）按
  “同一水位”读。逐场景 min/中位/max 与归因见 `docs/perf-comparison.md` 第 3.11 节。

  内存占用（`/usr/bin/time` 的 max RSS）候选 4152–4836 kB，上游 3276–3632 kB，是 Rust
  运行时的固有代价（逐场景中位差 +0.7–1.2 MiB，与第 23 节的启动地板同源）。

### 8.1 更正：`--assemble --scan` 的“快 100×”是 harness 伪差异

旧版文档与 README 记的 `0.01`（上游 13.92–13.95s）不再是候选优势。取证脚本
`.state/vm-asm-probe.sh`（同一套 3 阵列/6 盘前置状态，只改 `/dev/mdNNN` 节点）：

```
clean    wall=0.12s rc=0 arrays=3 timeout_lines=0
stale    wall=13.92s rc=0 arrays=3 timeout_lines=3
```

上游在 `/dev/mdNNN` 节点不存在时自己 `mknod`，0.12s 完成；节点存在但 devt 不匹配时，
`util.c:1168` 的 `wait_for()` 逐阵列退避 1,2,4,…,128,200ms×余数 = 3.655s，再加
`Assemble.c:1929` 的 `auto_assem` 至多 1.023s → 3 阵列 ≈ 14.0s，与实测 13.92s 吻合。
旧轮次的基准跑在“上一轮残留悬空 `/dev/mdNNN` 节点”的状态上，因此上游付了这个固定
等待；`.state/vm-lib.sh` 的 `vm_stop_all_md()` 加上悬空节点清理后分叉消失。
结论：**两个数字都对，但量的是不同的前提**；新基线以 v23 为准（比率 1.07，配对差 +0.02s），
旧声明（“上游固定等待”、“候选快 100×”）作废，详见 `docs/perf-comparison.md` 的陷阱一节。

### 8.2 parity-v60 的四处 harness 确定性/覆盖修正（本批）

第 29 节的 `--prefer` 与 `--re-add --update` 用例族首次全量进套件时，撞到四处都是 harness 层
（非产品代码）的确定性与覆盖缺陷，逐个修后才归零到 671/0 FAIL：

1. **O_DIRECT 缓冲区对齐**：`set_super_data_size` / `set_super_bblog` 早期用 `os.pread` 返回的
   malloc 非对齐 bytes 配 `O_DIRECT` 写盘，稳定 `EINVAL`，ref 套件跑到 `readd-devicesize` 即中断。
   改用与 `save_super` 同一份页对齐匿名 `mmap(-1,4096)` + `preadv`/`pwritev`（O_DIRECT 对偏移、
   长度、缓冲区三者都要求块对齐）。审计全脚本 6 个 O_DIRECT 站点后确认只有这两处漏了对齐。
2. **re-add 即时态竞态豁免**：re-add 后 raid1 rebuild 由内核异步推进，`capture` 抓到的即时 `.state`
   一侧已 `in_sync/clean`、另一侧还 `spare/write-pending`（首轮 readd-* 4 例误判）。给 5 个执行用例各
   加一帧 `wait_idle` 之后的 `-idle.state`，并把比较端的即时态豁免前缀从 `grow-` 扩到 `(grow-, readd-)`，
   严格语义一律改用 idle 快照。
3. **`save_super` 用例名 keyed**：`readd-*-post` 的超级块因没有同名 `.exit`（比较循环只遍历
   `ref_dir.glob('*.exit')`）而**从未参与比较**——这意味着 N2/N3 的盘上字段一度是“写了没验”。
   把 `save_super readd-X-post` 改名 keyed 到有 `.exit` 的 `readd-X` 用例，使 bbl/devicesize 的
   盘上超级块字段真正进入严格比较（更强的测试）。
4. **盘上 `events` 按 volatile 归一**：md 超级块 `events@200` 经内核 `md_update_sb()` 的 safemode
   定时器（默认 20s）与后台 recovery 异步回写，两次独立全量跑（ref / candidate 各自 `reset_members`
   重建、抓取时刻不同）落在不同提交次数上（parity-v60 的 `readd-bbl`：ref=3、candidate=4，
   而 `bblog_*`/`feature_map`/`data_size` 全等）。按第 14.4 节“不能拿 Events 绝对值当断言”与位图
   events 同性质处理，`normalize_super` 里把顶层 `events` 归一为 `<VOLATILE>`；Events 的**读侧**回归
   仍由 `--detail`/`--examine` 的输出文本用例守住，本项不损第 14 节覆盖。

这四处都不是产品代码 bug：前三处是测试工具的确定性/覆盖修正，第四处是把已有第 14 节结论贯彻到
盘上超级块比较。修复后 `readd-bbl`/`readd-nobbl` 的 `bblog_shift`/`bblog_size`/`bblog_offset`/
`feature_map`/`data_size` 与上游逐字节一致，`--prefer` 六例显示名一致。

## 9. `--incremental <dev>` 主链落地与取证

上游 `Incremental()` 是 `Incremental.c:49-644` 的一整条链，候选复刻在
`native.rs` 的 `incremental_assemble()`；`IncrementalScan()`（`Incremental.c:1308`）在
`incremental_scan()`，按 `/run/mdadm/map` 逐条拉起未运行的阵列。取证脚本 `.state/vm-g79.sh` 分七组
（A 前置门 / B raid1 的 5a+5b / C raid5 逐盘 / D `mdadm.conf` 门 / E 0.90 /
F 异 homehost / G 边角）约 40 例，同机两轮对跑 cross-diff=0；真值已固化成 parity 的
`inc-*` 用例族。消息覆盖度按条计数核对（`cannot reopen`、`not permitted`、
`explicitly ignored`、`we match both`、`not adding`、`already active`、
`not enough to start (`、`not enough to start safely`、`which has been started`、
`no recognisable superblock`、`is not part of an md array`、`auto-assembly is disabled`、
`stat failed`、`is not a block device`、`MD_STARTED`）两侧计数全等。

### 9.1 落码过程中钉住的上游事实

| 结论 | 上游依据 |
|---|---|
| 前置门文案分三层且**标点不同**：`stat failed for %s: %s.`、`fstat failed for %s: %s`（无句点）、`%s is not a block device.`、`cannot open %s: %s.` | `util.c:692-724`（`fstat_is_blkdev`/`stat_is_blkdev`）、`Incremental.c:115` |
| size=0 的 md 空壳会被当作容器入口，但认不出容器就退 `%s is not part of an md array.`，且**无 verbose 门**（`rv` 初值就是 1，所以退 1） | `Incremental.c:120`/`137`（`int rv = 1` 在 95 行）；判据 `util.c:1416-1431`＝`sysfs_read(GET_VERSION)` 成功 **且**（`get_dev_size` 失败或 size==0） |
| `conf_test_dev()` 在 `DEVICE` 表为空时**全放行**；表里写了 `partitions` 也无条件放行，不检查目标是否真是分区；两道都不过才 `goto out` 退 1 | `config.c:1150-1163`、`Incremental.c:143-159` |
| `AUTO` 门的 `has metadata type %s for which auto-assembly is disabled` 要 `verbose>=1` 才说；静默时同样退 1 | `Incremental.c:225-231` |
| `conf_match()` 冲突句 `we match both %s and %s - cannot decide which to use.` 按 `mddevlist` 的**文件序**给名字（先命中者在前），因为 `config.c:535-536` 用 `mddevlp` 尾插；命中两条时 `Incremental` 交回 **rv=2** 而不是另挑一台 | `config.c:535-536`/`1267-1325`、`Incremental.c:201` |
| map 锁是进程内 `static FILE *lf`；`map_unlock()` **先 unlink 再 fclose**；clustered 分支 `goto out` 不经过 `out_unlock`，因此上游那条路会把 `/run/mdadm/map.lock` 留在盘上 | `mapfile.c:108-133`/`136-148`、`Incremental.c:294-300` |
| `add_disk()` 对内部元数据只 `ioctl(mdfd, ADD_NEW_DISK, &info->disk)`，**第 4 个实参才是被提交的 disk**：5a 传 `&dinfo`、5b 传 `&info`，抄错就会拿错角色 | `util.c:1820-1846`、`Incremental.c:321`/`430` |
| 5a 收尾 `working_disks = 1`；5b 的 `working_disks` = 加盘**前**那次 `sysfs_read` 到的 `sra->devs` 个数（457-459 才重新数）；配合 `super1.c:1154` 把 `working_disks` 数成 `dev_roles[i] < raid_disks`，决定收尾走 “which has been started” 还是 “not enough to start safely” | `Incremental.c:341`/`457`、`count_active()` 681-809 |
| `enough()` 在 **`util.c:510`**（不在 Monitor.c）：raid1 `avail>=1`；raid4/5 干净时 `>=raid_disks-1`；raid6 干净 `>=raid_disks-2`；raid0/linear 必须全在；level10 逐 copies 组 | 因此 raid5 三盘逐盘增量的输出是 `not enough to start (1)` → `not enough to start safely` → `which has been started` |
| `trustworthy` 四态（LOCAL / LOCAL_ANY / FOREIGN / METADATA）之后还有两次 `name_to_use` 改写：名字没被 ARRAY 行占用**且** `!require_homehost` 才降回 LOCAL，降回 LOCAL 才剔 `host:` 前缀 | `Incremental.c:216-256`；`conf_name_is_free()` 只看 `mdadm.conf` 的 ARRAY 列表（`config.c:1244-1265`），不看 `/dev` 节点；`require_homehost` 默认 1（`mdadm.c:73`），只有 `--prefer`（`mdadm.c:158`）或 conf 的 `HOMEHOST <ignore>` 会清掉——所以异 homehost 的阵列默认保留 `host:name` 拼写与 `MD_FOREIGN=yes` |
| 0.90 走同一条链：`getinfo_super0` 给出的 `info.name` 也是数字串，因此照样能找回 `/dev/md/105` 这种命名 | `Incremental.c:243`、super0.c 的 `getinfo_super0()` |
| `--incremental --run` 合法：`'R'` 只在 `!mode` 时把模式设成 MISC；`'Y'`（`--export`）排在模式表之前，任何模式都收 | `mdadm.c:241`、`mdadm.c:153` |
| `--scan` 的三条前置门与先后顺序 | `mdadm.c:1653-1666` |
| `map_unlock()` 在第 **544** 行，即启动分支**之前**：`but failed to start: %s.` 时锁已释放 | `Incremental.c:544`/`611` |
| `cont_err` 前缀是 7 个空格，`old buggy kernel` 那句 `\n` 后是 6 个空格 | `mdadm.h:1898`、`Incremental.c:337` |

### 9.2 不可达与不复制的上游行为

- **`--incremental` 加显式 `-e/--metadata` 必 SIGSEGV（rc=139）**：`mdadm.c:1693-1696` 收尾做
  `ss->ss->free_super(ss); free(ss);`，而 `Incremental.c:191` 已经 `free(st)`、
  `count_active()` 每块盘又对同一个 `st` 调一次 `free_super`。g79 的 G3/G4 显示**文案与候选
  逐字一致**，只有上游崩掉。这是上游缺陷，但复制一个崩溃没有语义价值，因此 parity 不收这类
  组合，只在此记录。
- **`You have an old buggy kernel …  Aborting.`（`Incremental.c:337`）**：触发条件是
  `ADD_NEW_DISK` 之后 `sra->devs` 里找不到该盘或它的 `raid_disk >= 0`。6.8 内核在
  `mddev->pers` 已存在时无条件 `rdev->raid_disk = -1`（`md.c:7141`），槽位由 md 线程随后
  `hot_add_disk()` 补回，所以这条支在现代内核上打不到；候选仍按原样落码（含那 6 个空格）备用。
- **`/proc/mdstat` 的 `(S)` 是瞬态，不是语义分叉**：同一个 `ADD_NEW_DISK`，抓拍时刻不同会看到
  `loop20[1](S)` 或 `loop20[1]`。`.state/vm-g79b.sh` 两侧逐秒对比 sysfs
  `dev-*/slot|raid_disk|state` 与 `array_state`，终值完全一致。因此 parity 的 `capture_inc()`
  先用 `wait_roles_stable()` 连读两次 `raid_disk` 相同才拍状态，取证脚本 `run()` 里 `sleep 1`。
  顺带更正一处旧认知：6.8 的 `mddev_unlock()`（`md.c:889-945`）已经不做 spare 提升，提升在
  `add_bound_rdev()`（`md.c:2943-2972`，只有 `!pers->hot_remove_disk || add_journal` 才调
  `pers->hot_add_disk`）。
- **异 homehost 阵列的 `MD_DEVICE`**：devnm 由内核挑第一个空闲编号，属环境状态而非命令语义。
  parity 新增 `clear_extra_shells()`，在每次造盘后把 md124/md126 之外的空壳停掉并删节点，
  让编号稳定回到 md127（`find_free_devnm` 的 127→0→511→129 次序已在 `native.rs` 按
  `mdopen.c` 复刻）。
- **POLICY 行的 `action=`/`domain=` 两支仍未接**（`auto=` 一支已在第 13 节关闭）：没有命中的 `action=` 时
  `policy_action_allows()` 恒假（`mdadm.h:1437` 的 `act_default = 0 < act_re_add = 1`），所以
  5b 的 re-add 门、force-spare 门与启动后的 re-add 循环（`Incremental.c:596-603`）恒走
  “不允许”那一支；`try_spare()`/`array_try_spare()` 同理恒 `return 1`，与候选要保持的
  `rv == 1` 同值，因此不复刻。详见 `incremental_assemble()` 的函数头注释。写了
  `POLICY … action=re-add` 的机器上上游会放行这一支，候选不会。

## 10. 输出页首的程序名（parity 归一时遮住的一批真实分叉）

把 `inc-*` 用例族固化进 parity 时，为了让 `/run/mdadm/map` 参与比对而复查比较器的
`normalize()`，发现旧的两行归一把候选自己的程序名一并折掉了：

```python
text = re.sub(r'(?m)^[^\s:]*mdadm[a-zA-Z0-9._-]*: ', '<BIN>: ', text)
text = text.replace('raidman-mdadm', '<BIN>').replace('mdadm', '<BIN>')
```

第一行的 `[^\s:]*` 能吃掉 `raidman-`，第二行更是不论位置把所有 `mdadm`/`raidman-mdadm`
都换成 `<BIN>`，于是“页首程序名”这一层完全不可比。上游的页首是 `mdadm.c:41` 的
`const char Name[] = "mdadm"`：`pr_err`（`mdadm.h:1896`）拼 `stderr`、`pr_info`
（`mdadm.h:1900`）拼 `stdout`，都与 argv[0] 无关；只有 glibc getopt 的诊断行才拿
`argv[0]` 当页首。把归一收紧到“只折行首带路径的 argv[0]”之后，parity-v38 的产物立刻
暂露 82 个用例的分叉，全部来自 4 处自造前缀：

| 句子 | 上游依据 | 已改 |
|---|---|---|
| `stopped %s` | `Manage.c:472`（在 `verbose >= 0` 门槛内） | `stop()` 的收尾行 |
| `added %s` / `re-added %s` / `hot removed %s from %s` / `set %s faulty in %s` / `Marked %s in %s as replacement for device %d` | `Manage.c:1052`/`683`/`1176`/`1683`/`1276`，候选由 MANAGE 的消息渲染器统一加前缀 | `manage()` 的 `messages` 循环 |
| `--incremental --fail` 的两行 faulty + hot-remove | 同上（`IncrementalRemove()` 走 `Manage_flag`/`Manage_remove`） | `incremental_remove()` |
| `%s does not appear to be active.`（**带句点**） | `Manage.c:88` | `query()` 的 md 空壳分支 |

规则写进了代码注释：**上游有的句子一律 `mdadm: `；候选自造的句子（reshape monitor、
中文错误提示、`create test passed`、`array %s grown`、`array %s reshape started` 等上游
根本不存在的文案）才保留 `raidman-mdadm: `**，否则用户把它们当成上游输出去匹配会错。

顺带修掉比较器另一处静默：旧逻辑把行首以外的全部 `mdadm` 也换成 `<BIN>`，且
`category = 'FORMAT'` 的分支不进 `failures`，等于“只要退出码相同，输出怎么分叉都算过”。
现在只有 `known` 表里登记过的用例允许落到 FORMAT（随后转 KNOWN），其余直接 FAIL；
parity-v38 暂露的那 82 例在旧规则下全被归为 FORMAT。

### 10.1 `--query` 对 level 无值的 md 空壳会 assert 掉

上游 `Query.c:62` 的 `sysfs_read(GET_DISKS|GET_LEVEL|...)` 对一台刚建好、还没写超级块的
空壳也能成功，但 `sysfs.c:166-171` 把 `level` 属性文本交给 `map_name(pers, buf)`，空壳
上读到的值不在 `pers[]`（`maps.c:88-109`，没有 `UnSet` 那一行）→ `array.level = UnSet`
（`mdadm.h:605` 的 `0xfffe`）→ `Query.c:96` 的 `map_num_s(pers, level)` 命中
`maps.c:209-215` 的 `assert(ret)`。VM 实测：`/dev/md124` 节点在而阵列已 stop 时，上游
`mdadm --query /dev/md124` 给 `maps.c:213: map_num_s: Assertion 'ret' failed.` + rc=134。
候选给 `mdadm: /dev/md124 does not appear to be active.` + rc=1。复制一个断言崩溃没有
语义价值，因此 parity 的 `query-inactive` 固定在 `PARITY-UPSTREAM-BUG`：它只钉住“候选
不崩且退出码非 0”，不声称两侧同形。

**但这个 marker 从 parity-v45 起不再被命中**：本轮 harness 复位口径下 `--stop` 后
`/dev/md124` 节点会被一并拿掉（udev 删节点），用例走到的是“节点不存在”而不是“节点在
但 level 无值”那条支路，两侧都是 `mdadm: cannot open /dev/md124: No such file or directory`
+ 退 1，逐字节一致计为 PASS（对照：parity-v41 的 ref 侧给的是 `maps.c:213: map_num_s:
Assertion 'ret' failed.` + 退 134）。这不是代码变化，也不意味着上游不再会崩——要重现
那条断言需要一个“节点在、无 level”的空壳（`scripts/mdadm-parity.sh:33` 的 `ensure_md_shell()`
就是造这个状态的，`query-inactive` 本身没用它，因为它的前置是 `stop_array`）。
marker 仍留在表里，是为了不让这个边角在后续轮里变成未分类 FAIL。

## 11. `--monitor` 的 spare-group 迁移（MoveSpare）

第 7.2 节的最后一条执行期缺口。上游语义：`--monitor` 在默认（sharing）模式下，会把**同一
`spare-group`** 里另一台阵列的备用盘热搬到降级阵列上，成功后发一条 `MoveSpare` 事件。
候选此前只把 `spare-group=` 存进 `MonitorTrack` 不用它。

### 11.1 上游链路与 internal 元数据下的等价化简

| 上游站点 | 判据 | 候选一侧 |
|---|---|---|
| `mdadm.c:1577-1580` 把 `spare_sharing` 作为 `share` 传给 `Monitor()`；`--oneshot`（`mdadm.c:869-871`）与 `--no-sharing`（`880-882`）都把它清零 | `Monitor.c:322` 的 `if (share && anydegraded)` 是总开关：`--oneshot` 即使组名匹配也不迁移 | `monitor_round()` 里的 `share` 由这两个选项推出，迁移点同位置 |
| `try_spare_migration()` `Monitor.c:1167-1232` | 迁入方门是 `active < raid_disks && spare == 0 && spare_group != NULL` | `MonitorTrack::{active, spare, raid, spare_group}`（sysfs `dev-*/slot`、`raid_disk`） |
| `check_donor()` `Monitor.c:1037-1059` | 供体要 `!from->err`、无降级子阵列、非 external 时 `active >= raid`、`spare > 0` | 同一顺序；容器/子阵列门在 internal 下恒不成立 |
| `get_required_spare_criteria()` `Monitor.c:1010-1035` | 全树只有 `super-intel.c:13002` 注册了 `get_spare_criteria`（`super1.c`/`super0.c` 都没有）→ 必走 1014-1018 的早退，`sc = {0,0}` | 不移植 `sc`，因此 `choose_spare` 的两道尺寸门（`Monitor.c:1078-1087`）在上游也是死代码 |
| `choose_spare()` `Monitor.c:1062-1100` | 候选盘是编号 `d` 从 `from->raid` 起、满足 `from->devid[d] > 0 && from->devstate[d] == 0` 的第一块；备用盘的 `slot=none` 让 `sysfs.c:250-340` 给出 `raid_disk = -1`，`GET_DISK_INFO` 的索引 `d` 因此落在 raid 盘段之外 | `choose_migratable_spare()` 遍历 `MonitorTrack::disks`（同一 `slot` 编号序），`state == 0` 且 major/minor 非零 |
| `domain_add(&domlist, to->spare_group)`（1206）→ `pol_add(&pol, pol_domain, from->spare_group, NULL)`（1090-1092）→ `domain_test(domlist, pol, ss->name) == 1`（1093-1094） | internal 下 `domlist` 只有 `to->spare_group` 一条；`policy.c` 的 `domain_test()` 在“pol 恰有一条域”时返回 1 的充要条件是该域出现在 domlist → **整条 domain 判定等价于两边 `spare-group` 字符串相等** | `from.spare_group.as_deref() == Some(group)` |
| `move_spare()` `Manage.c:1811-1854` | 先 `open(to)` 再 `open(from)`，任一失败静默返回 0；`devlist.devname` 是自造的 `sprintf(devname, "%d:%d", major, minor)`（1833）；`disposition` 走 `'r'` → `'a'`，加失败时把同一块盘再加回 from（1847-1849） | `move_spare()` + `add_moved_spare()`，含同一条回滚 |
| `alert(EVENT_MOVE_SPARE, NULL, 0, to->devname, from->devname)` `Monitor.c:1226` | `BASE_MESSAGE` + `COMPONENT_DEVICE_MESSAGE`（`Monitor.c:544-545`）→ `MoveSpare event detected on md device <目标>, component device <供体>`，`alert()` 在跑 alert-cmd 之前无条件 `pr_err`（`Monitor.c:712`） | `MonitorReporter` 发事件，文本走 stderr |

> 唯一保留的偏差：`devid_policy()` 的 **域**（`POLICY domain=`）候选不接，见 7.2 与 9.2。
> 没有命中的 `domain=` 时它不产生域，上表的等价化简成立；写了 POLICY 域的机器上上游可能判 0。
> 同一台设备的 `POLICY auto=` 则已按第 13 节接进装配门，与 monitor 的迁移判定无关。

### 11.2 必须照搬的上游缺陷：`Manage_remove` 的 verbose/force 传反

`Manage.c:1060-1061` 的形参表是 `(…, unsigned long rdev, int force, int verbose, char *devname)`，
而唯一的调用点 `Manage.c:1646-1648` 写的是 `(…, rdev, verbose, force, devname)`。
定义在同一 TU 里先于调用，类型是可见的，但**这两个形参同为 `int`**，交换顺序在类型层面完全
合法，`-Wall` 也查不出来，于是静默通过。落到函数里：

- `move_spare()` 传 `verbose = -1`、`force = 0` → 函数内 `force = -1`（真值，
  `util.c:1862-1878` 的 `cnt = force ? 500 : 5` 变成 500 次 ×10ms 的 EBUSY 预算）、
  `verbose = 0` → `Manage.c:1175-1177` 的 `if (verbose >= 0)` 成立，**热删成功也要打**
  `hot removed <major>:<minor> from <供体>`（`dv->devname` 就是 1833 那串 `%d:%d`）。
- 普通 `--remove`（`mdadm.c:1402` 顺序正确）→ 函数内 `force = c.verbose`、
  `verbose = c.force`，于是 `hot removed` 恒打、重试预算反过来取决于 `-v`。

VM g81 双侧实测上游确实打这一行，所以候选也打（`native.rs` 的 `move_spare()` 里带完整注释）。
同一处复查过 `Manage_add`（`Manage.c:1629`，形参顺序正确 → `verbose=-1` 时不打 `added %s`，
与实测一致）、`Manage_replace`、`Manage_with` 与 `mdadm.c:1402`，只有 `'r'` 这一支传反。

### 11.3 取证过程里被排除的三种假阴性

1. **conf 的 ARRAY 行没有身份关键字**。`config.c:634-638` 在
   `uuid`/`devices`/`super-minor`/`container+member` 全缺时只打
   `ARRAY line <devname> has no identity information.`（注意是**设备名**不是行号）并且
   **不入链**，于是 `conf_get_ident()` 返回 NULL、`spare-group=` 拿不到。而
   `name=` 在 ARRAY 行是被显式忽略的（`config.c:575`），不能当身份 —— 取证脚本第一版
   写 `name=`，两侧都表现为“都不迁移”，看起来像候选对齐了。改用 `super-minor=<编号>`
   后两侧都真的搬盘（mdstat 里供体的 spare 进了目标并起 recovery）。
2. **`wait_for_events()` 被 mdstat 变化提前唤醒**。迁移本身改 mdstat，于是第二轮可能在
   `--delay` 之前醒来并追加 `RebuildStarted`/`RebuildNN`，出现与否取决于时序而不是语义。
   取证与 parity 都把输出截到 `MoveSpare` 为止（`sed -n '1,/MoveSpare/p'`）。
3. **宿主常驻监控进程写 `/run/mdadm/autorebuild.pid`**。`Monitor.c:228-241` 在 `share=1`
   下先 `check_one_sharer()` 再 `write_autorebuild_pid()`；pid 若指向一个还活着的
   `mdadm`（发行版 mdmonitor 就是），会掺一行
   `Warning: One autorebuild process already running.`。这与候选实现无关，测试前后必须
   清 pid 文件（`.state/vm-lib.sh` 的 `vm_quiet_distro_md`、parity 的 `reset_monitor_state()`）。

顺带把 `write_autorebuild_pid()` 的细节补齐（上游 `Monitor.c:509-542`）：目录
`mkdir(MDMON_DIR, 0700)`、pid 文件 `open(..., O_WRONLY|O_CREAT|O_TRUNC, 0700)`，
三条出口文案 `Error opening %s file.` / `Error opening fd for %s file.` **都不带
strerror**；`check_one_sharer()` 比较的是 `/proc/<pid>/comm` 与编译期常量 `Name`
（`mdadm.c:41`）的前缀，候选额外认自己的镜像名 `raidman-mdadm`，否则测试环境下
“同一程序重复启动”识别不出来。

### 11.4 固化位置

- 单测：`native.rs` 的 `spare_migration_requires_matching_spare_group` 等（`spare_migration_targets`
  的迁入方门、`check_spare_donor` 的供体门、`--oneshot`/`--no-sharing` 关闭、加盘失败回滚）。
- CLI 契约：`scripts/cli-compat.sh` 的 monitor 段（`--monitor <缺失设备>` 只有
  `error opening %s: %s`（`mdopen.c:465`，`is_mddev` = `open_mddev(dev,1)` →
  `Monitor.c:273` 直接 `continue`，不进 statelist）、`--scan` 的两道前置门
  （`Monitor.c:191-192`/`204-207`）。
- parity：`scripts/mdadm-parity.sh` 的 `movspare-*` 用例族（同组 / 无组 / 异组 /
  缺身份 / `--test` / `--oneshot` / `--no-sharing`）+ `monitor-scan-devs`、
  `monitor-scan-nomail`。每台阵列迁移前后各拍一次 `--detail` 与 sysfs 快照，
  因此“搬没搬盘”是命令输出层面的断言，不只是 stderr。

## 12. POLICY 行与 `--udev-rules` 的取证（VM g85）

落码前，候选对 `--udev-rules` 只输出一个照抄的模板头，配置里写了
`POLICY`/`PART-POLICY` 就直接返回未实现。要收这个口子，先得回答一个纯源码答不了
的问题：`--udev-rules` 到底能不能读到 POLICY 行——因为配置是懒加载的。

### 12.1 决定性发现：规则来自 `mdadm.c:1329` 那次隐式 load

- `Write_rules()`（`policy.c:894-928`）自己不碰配置：只做
  `strncpy(buf, name, PATH_MAX-6)` + `.temp` + `creat(0644)` → 写 `udev_template_start`
  → `generate_entries()` → `fsync` → `rename`。
- `generate_entries()`（`policy.c:836-887`）只遍历 `config_rules`。
- `config_rules` 的唯一填充点是 `conf_file()`（`config.c:904-909`）把
  `POLICY`/`PART-POLICY` 交给 `policyline()`（`policy.c:479-530`），而 `conf_file()`
  在 `load_conffile()` 的 `if (loaded) return 1` 闸门后面（`config.c:984-990`）。
- MISC 的 `devmode == UdevRules` 分支（`mdadm.c:1552-1553`）之前没有任何显式
  `conf_get_*`；唯一可能的 load 触发点是 `mdadm.c:1329-1330`
  `if (c.homehost == NULL && c.require_homehost) c.homehost = conf_get_homehost(&c.require_homehost);`
  —— `require_homehost` 初值 1（`mdadm.c:73`），`conf_get_homehost()`（`config.c:1058-1063`）
  里才调 `load_conffile()`。
- VM g85 实测双向印证：
  - **A**（`--udev-rules -c full.conf`，命令行没写 `--homehost`）：13 条规则 +
    `mdadm: policy rule junk=1 unrecognised and ignored`，rc=0。
  - **D**（`--homehost=g85host`）/ **E**（`--homehost='<ignore>'`）：**只剩模板头，
    连 junk 告警都没有** —— 配置根本没被解析。
  - 只有 `--homehost=<ignore>`（`is_devname_ignore()` 的 strcasecmp，`config.c:125-132`）
    会把 `require_homehost` 置 0（`mdadm.c:156-159`），效果与显式给了值一样。
- 结论决定了候选实现口径：`udev_rules()` **不能自己 trigger load**，只能读
  `native_dispatch` 在 `mdadm.c:1329` 等价位置建好的缓存（新增的 `conf_cached()`
  只在已加载时返回克隆，绝不触发解析）。

### 12.2 遍历序与三道门（逐条实测）

| 观察 | 上游依据 | g85 实测 |
|---|---|---|
| 输出序是**文件倒序** | `policyline()` 头插：`pr->next = config_rules; config_rules = pr;`（`policy.c:499-501`） | A 的第一条是 full.conf 最后一行（1200 个 `a` 的长 path） |
| 同名键取行内**最后一个** | `find_rule()` 返回链表首个命中（`policy.c:807-816`） | `path=…/pci-A path=…/pci-B` 一行只出 pci-B |
| action 门是 `map_act(...) >= act_spare_same_slot` | `generate_entries()`（`policy.c:849`）+ `map_act()` 只认五个字面量、其余返回 `act_err=6`（`policy.c:564-577`；枚举 `mdadm.h:1437-1447`） | `action=bogus`、`action=FORCE-SPARE`（大写）**都出规则**；`include`/`spare`/`re-add` 都不出 —— 上游缺陷照搬 |
| 必须有 `path=` | 同上（`p = find_rule(...rule_path)` 为空则 `continue`） | `POLICY action=force-spare`（无 path）与 `POLICY path=…`（无 action）都不出 |
| 同 path 只出一次，出的是文件里**后面那条** | dup 判定 `if (dup->type != rule_policy && loop->type != rule_part) continue;`（`policy.c:866-876`） | pci-2 只出一条且是 NOTYPE（带 `type=disk` 那条被吞）；而 PART-POLICY 的 pci-1 与 POLICY 的 pci-1 **两条都出**（判定不对称，同样照搬） |
| PART-POLICY 强制 `ENV{DEVTYPE}=="part"` | `rule_part` → `force_part`（`policy.c:840-846`） | O 用例里 `PART-POLICY … type=disk` 仍打 part |
| 键名匹配是 `strncmp` + `w[len]=='='`，大小写敏感 | `try_rule()`（`policy.c:463-477`） | 六个可识键之外的词逐词 pr_err |
| 未知键逐词告警、其它值不校验 | `policyline()` 的 else 分支（`policy.c:521-523`） | 全文只 junk 那一句；`metadata=9.9` 不报错（值只在消费端比对） |

### 12.3 两个必须照搬的写盘细节

- `write_rule()`（`policy.c:825-845`）用 `char line[1024]` +
  `snprintf(line, sizeof(line)-1, …)`：1200 字符的 path 被截到 **1022 字节并且吃掉行尾
  换行**，下一条规则直接接在同一行，被截那条连自己的
  `RUN+="/sbin/mdadm --incremental $env{DEVNAME}"` 都没写出去（`BINDIR=/sbin`，
  `Makefile:88`/`149`）。g85 的 H：`maxlen=1144 lines=15`、文件与 stdout 逐字节相同
  （`diff` 空，2757 = 2757）、mode=644、无 `.temp` 残留。候选 `udev_rule_text()`
  同样截 1022，额外加 UTF-8 char boundary 回退（Rust 切片不能落在多字节中间）。
- `creat()` 失败是**静默 return 1**（`policy.c:905-909`），`generate_entries()` 返回 0
  不算失败、只有 <0 才 abort（abort 路径 `unlink(.temp)`）。g85 的 J：目录不存在 →
  rc=1、stdout 空、stderr 只有 conf 的 junk 告警、无 `.temp` 残留 —— 即模板头写一半
  也不留文件、不报错。候选的 `udev_rules()` 里只有**模板头写失败**才删 temp 退 1，
  body 写失败照上游一样忽略。

### 12.4 选项层的四道门

- 两个文件名（`--udev-rules=a --udev-rules=b`）：`mdadm: only specify one udev rule
  filename. b ignored.`（`mdadm.c:1024-1034`）排在 conf 告警**之前**，只写 a（g85 I）。
- 与其它 devmode 冲突：`mdadm: --udev-rules must be the only option.`
- `-c` 写在最前：解析期 exit(2) `-c does not set the mode, and so cannot be the first
  option.`（`mdadm.c:312-317`）—— g85 第一版脚本就踩在这里，四条用例全 rc=2，
  改成 `--udev-rules … -c conf` 后才拿到真值（A2 保留该断言）。
- 设备名排在规则名之后（`--udev-rules /dev/md127`）：先写完规则，再走 misc_list 的
  `open_mddev` → `mdadm: error opening /dev/md127: No such file or directory` rc=1
  （`mdopen.c:459-478`，g85 M）；反过来设备名在前则是解析期的 “Action options must
  come before device names”（g85 K）。
- 非 root：`mdadm.c:1366-1371` 的 super-user 门排在 conf 解析之后、`Write_rules()`
  之前（`--udev-rules` 不是 MISC 的 `-E`，不豁免），所以 cli-compat 新增的
  `expect_stdout_exact()` 按 euid 分派：非 root 校门文案，root 校逐字节 stdout。

### 12.5 固化位置

- 单测：`native.rs` 的 `policy_lines_follow_upstream_policy_c`（头插倒序 + 六键 else-if
  + 逐词 pr_err）、`udev_rule_entries_mirror_generate_entries`（action 门 / path 门 /
  dup 门 / part 强制）、`udev_rule_text_is_capped_at_1022_bytes`（截断吃换行）。
- 解析层：`superblock.rs` 新增 `conf_word_lines()`（返回 `Vec<Vec<String>>`，保留引号内
  空格）与 `CONF_POLICY`/`CONF_PART_POLICY` 关键字下标；`conf_lines()` 改为它的 join 视图，
  原调用点不变。
- CLI 契约：`scripts/cli-compat.sh` 的 POLICY 段 5 条（整段 stdout 精确比对、junk 告警、
  两条 homehost 门、`-c` 首个选项）。
- parity：`scripts/mdadm-parity.sh` 的 `urules-*` 9 条用例 + 新增 `snapshot_rules()`
  （比 mode / `.temp` 是否存在 / 文件原文），比较器 suffix 元组加了 `'rules'`。
- 原始记录：`.state/g85-ref.txt`（上游）与 `.state/g85-cand.txt`（候选 f53760cf），
  两者 `diff` 为空。

## 13. POLICY 行的消费端：`disk_policy()` 的 `auto=` 门（VM g86/g87/g88/g89）

第 12 节只收了生产端（`--udev-rules` 写规则）。消费端是另一件事：`Incremental.c:171` 与
`Assemble.c:286/314/548` 都会对每一块盘算一次 `devid_policy()`，把命中的 POLICY 规则喂给
`conf_test_metadata()`。本轮把 `auto=` 这一支接上，`action=`/`domain=` 两支仍属 7.2。

### 13.1 g86 的「POLICY auto=no 全无效果」是个反向结论，不是恒假

g86 的 B 用例（`POLICY auto=no`，不写 AUTO 行）上游照样装配全部四块盘。根因不在 POLICY，
而在 `load_conffile()` 末尾那句无条件的 `autoline(head)`（`config.c:1029-1034`）：文件里
没出现过 AUTO 行时 `auto_seen` 仍为 0（`config.c:745-748`），于是补跑的空 AUTO 行给 superlist
四个版本各发一条 `auto=yes`（`config.c:856-859`），而 `conf_test_metadata()` 见到任意一条
yes 立即 `return 1`（`config.c:1173-1176`）。推论：

- POLICY 的 `auto=no` **压不动**隐式 AUTO 行，单独写等于没写（B 用例）；
- POLICY 的 `auto=yes` **能反过来放行**被显式 AUTO 行拒绝的版本（G 用例），所以 g87 之后
  全部改用 `AUTO -all` + `POLICY … auto=yes` 的方向取证；
- 规则顺序无关：`yes` 短路、`is_homehost && found_homehost` 优先于 `no`（`config.c:1179-1189`），
  所以候选拿「AUTO 清单 + POLICY 命中条目」拼接一份就与上游的单条链表逐字等价。

### 13.2 pol_match 的两个维度（g87 R/R2/R3/V/W）

| 写法 | 上游结果 | 依据 |
|---|---|---|
| `POLICY path=g87link auto=yes` | 命中（loop7 放行） | `disk_paths()`（`policy.c:192-225`）存的是 readdir 出来的**裸符号链接名** |
| `POLICY path=/dev/disk/by-path/g87link auto=yes` | 不命中 | 同上：值带前缀就永远比不上裸名 |
| `POLICY path=g87* auto=yes` | 命中 | `fnmatch(value, paths[i], 0)` 不带 `FNM_PATHNAME` |
| `POLICY type=disk auto=yes` | 命中 | `disk_type()`（`policy.c:228-238`）stat `/sys/dev/block/M:m/partition` |
| `POLICY type=part auto=yes`（整盘） | 不命中 | 同上，取到的是 `"disk"` |

一行里写多个 `path=`/`type=` 是**或**关系：`pol_match()`（`policy.c:269-297`）用
`if (pathok == 0) pathok = -1;` 守卫，已置 1 的不会被后面的规则洗回。`paths == NULL`
（没写过 `path=`）时 `path=` 规则必败，但 `type=` 仍生效——`type` 参数永不为 NULL。
PART-POLICY 的 `auto=` 是死字：`pol_merge_part()`（`policy.c:313-353`）只合 action/domain，
不合 auto，所以候选的 `policy_auto_for_rules()` 直接跳过 `part` 行。

### 13.3 pol_new 的 metadata 归一（g87 Z5/Z6）

`pol_new()`（`policy.c:43-76`）先拿 superlist 的名字逐个 **strcmp**（大小写敏感，与 AUTO 行的
`strcasecmp` 不同），再认 `1/1.0/1.1/1.2` → `1.x`；都不中则报
`mdadm: metadata=%s unrecognised - ignoring rule` 并把这条规则钉在 `"unknown"` 上——
`pol_for_each` 比的是名字指针，所以钉住之后 `auto=` 永不命中，等价于没写（Z6 实测：报完
仍拦住）。两个细节必须照搬：

- 去重用的 `static const char *prev` 是**按指针**比的：同一条规则被同一设备扫掠两次
  （AUTO 门一次 + `loop:` 一次）只报一句，两条同文本的规则各报一句，A→B→A 还会重复报。
  候选用「最后一次报过的规则下标」`POLICY_BAD_METADATA` 复现这一段。
- `pol_merge()`（`policy.c:300-314`）只给 `action/domain/auto` 三个键调 `pol_new`，所以
  `--udev-rules` 那条链（`policyline()`/`find_rule()`/`write_rule()`）全不经过归一，
  `POLICY metadata=9.9 … action=force-spare path=…` 该出规则还是出、不该报还是报。
  cli-compat 新增的 `expect_stderr_absent()` 钉的就是这条分界。

### 13.4 顺带接上的两个上游细节

- **`no RAID superblock on %s` 不是无条件打的**。`Assemble.c:295-305` 的次序是
  `guess_super()` 为空 → `no recogniseable superblock on %s`；否则
  `(tst->ignore_hw_compat = 0), load_super(…)` 返回非 0 才打
  `no RAID superblock on %s`。候选先前把两句当成一对总是连打，probe 链已改成只在
  `SuperLoad != Found` 时补第二句（g87 的 REF 里两句确实成对，因为那台盘的 0.90 超级块
  过小，load_super 返回 1）。
- **0.90 的本机判定靠 `match_home0()`，不靠 name 是不是数字**（g88/g89）。`super0.c:382-395`
  算 `sha1_buffer(homehost)` 的前 8 字节与 `set_uuid2/set_uuid3` 比；`match_home0(st, "any")`
  也走同一段 sha1（**不是恒 0**，早先的推断有误）。上游把这种阵列判成 LOCAL，于是
  `mdopen.c:313-331` 直接用 `/dev/md/112`；候选判成 FOREIGN 时同一条路径会无条件加 `_0`
  后缀 → `/dev/md/112_0`。`assembly_naming()` 现在按 `metadata_matches_homehost(…, home)` 与
  `…, Some("any")` 两支定 `local`。另外 `st->minor_version` 取的是 `sb->minor_version`
  （`super0.c:1074`，写时固定 90），与 `getinfo_super0` 的 `array.md_minor`（`super0.c:426`）
  是两个不同字段，`ForcedLayout::Super0` 用的是前者。

### 13.5 仍未落码的两处（已取证，本轮不动）

- `Device %s is not large enough for data described in superblock`（`super1.c:2291-2300`）：
  只在 `ignore_hw_compat == 0` 的那次 `load_super` 才可能打。上游对第二块及以后的盘是
  `dup_super(st)` 后按已钉住的 `minor_version` 重跑一次 load，候选的探测链拿同一个
  `Superblock::read()` 结果兼作两职，所以此句不会出现。
- ~~**上游 `load_super1()`/`load_super0()` 完全不校超级块校验和**~~ —— **本条已落码**：
  `super1.c:2208-2300`、`super0.c:995-1075` 全段无 `sb_csum`/`checksum` 比较（只有 magic、
  `major_version`、`super_offset` 自校验），候选原先在 `Superblock::read()` 的调用点一律加了
  `checksum_valid()`，现已把探测/装配/读侧的 **5 处**门拆掉（`array_base_superblock()`
  的 `native.rs:15934`、`load_super` 等价链的 `native.rs:17004` 等，逐处注释都标了上游行号），
  只保留两处必须比校验和的地方：`copy_regions()`（`superblock.rs:868-873`/`superblock.rs:2780-2781`，
  对应 `super1.c:756-760` 与 `super0.c:306-349` —— 上游正是在 `copy_metadata` 里才比 csum，
  以至 `--dump` 对坏了 csum 的盘会先建好转储文件再失败，g90 D1）以及候选自有的 reshape
  检查点（`reshape_member_view()`，`native.rs:385-392`，重写位区前要求成员超级块完好，上游无对应物）。
  该结论不需要单独的取证轮：parity 从 `parity-v48` 起有 `csum12-*`/`csum90-*` 两组共 33 例
  （把 magic 完好但 `sb_csum` 被改写的盘喂给 `--examine`/`--query`/`--incremental`/
  `--assemble`/`--detail`/`--dump`/`--zero-superblock`），v48→v51 四轮全绿即复验；原先计划的
  g90–g95/g102 复跑因此取消，那批脚本问的是同一批读侧门。

### 13.6 固化位置

- 单测：`native.rs` 的 `policy_auto_follows_pol_match`（裸名/全路径/通配/多值或关系/
  type 两分支/PART 跳过/未知 auto 取值/junk 键）、`policy_auto_normalises_metadata_names`
  （四个 superlist 名与 `1.2` 别名、按规则去重、A→B→A 重复报）、
  `assembly_naming_follows_mdopen_chosen_name`（含 0.90 的 sha1 段与 `_0` 后缀）。
- CLI 契约：`scripts/cli-compat.sh` 新增 `expect_stderr_absent()` helper 与
  `POLICY 的 metadata= 不进 pol_new 归一` 两条（stdout 逐字节 + 告警必须缺席）。
- parity：`scripts/mdadm-parity.sh` 新增 `scanpol-*` 9 条与 `incpol-*` 10 条，
  覆盖 13.1–13.3 的每一条双向结论（包括只有 `POLICY auto=no` 时必须仍能装配）。
- 原始记录：`.state/g86-ref.txt`、`.state/g87-ref.txt`（上游）、`.state/g87-ca.txt`（旧候选的
  分叉样本）、`.state/g88.txt`/`.state/g89.txt`（0.90 命名分叉的定位），新构件复跑后
  `.state/g87-ca.txt` 与 ref 逐字一致。

## 14. 超级块读侧的 O_DIRECT（VM g96–g102：`--re-add` 之后 Events 的分叉）

manage 族用例里出现过 REF 报 `Events : 23`、CAND 报 `Events : 17` 的分叉。17 正好是建阵
时的基线值，第一反应是“候选少写了一次超级块”，实际是**候选读到了页缓存里的旧副本**。

### 14.1 判明盘上真值与候选读数不是一回事（g102）

`.state/vm-g102.sh` 的规矩是写操作交给 `$BIN`、所有读数（`--examine`/`--detail`）一律用
发行版 `/sbin/mdadm`。跑完 `create → --fail → --re-add`，两侧盘上都是 23，候选自己的
`--detail` 也是 23（`.state/g102-cand.txt` 的 `detail-events(UP)=23 detail-events(CAND)=23`），
所以分叉只在候选旧构件的读法上，内核确实抬了 events。

### 14.2 上游为什么看得见新值

内核改 events、改位图是 `md_update_sb()` 经 `md_super_write()` 直接下发 bio，**不写块设备
页缓存**；页里留着上一次缓冲读到的那一份，后续缓冲读就会拿到旧副本。上游读超级块一律
从 `dev_open()` 进（`util.c:1086` 无条件 `flags |= O_DIRECT`），因此天然绕开这个坑。候选
改成 `open_block_readonly_direct()` + `aligned_read()`（`md_ioctl.rs:318-325` + `superblock.rs:374`）后与上游同口径。

### 14.3 落码范围与两处保留的缓冲读

- 走 O_DIRECT 的读侧：`Superblock::read()`/`Super0::read()`、装配期显式成员探测
  `probe_assemble_member()`（`native.rs:9593`，对应 `Assemble.c:245-352`；字符设备因此在
  打开这一步就是 EINVAL，轮不到 `is not a block device.`）、`--examine --badblocks`
  （`native.rs:13329`，`Examine.c:196`）、外部位图文件的
  `open_bitmap_file()`（`native.rs:13454`，`bitmap.c:189`）。同一原因会让刚写上的
  内部位图在 `--detail`/`-X` 里“消失”（`native.rs:13451-13453` 的注释）。
- 保留缓冲读：`--query` 的成员归属行。上游 `Query.c:47/99` 用的是裸 `open(dev, O_RDONLY)`，
  没有 O_DIRECT，候选跟着用 `read_buffered()`（`native.rs:15451/15458`），把“可能读到旧副本”
  这一上游行为一并复制；`Monitor.c:970/1020` 同理。
- `--dump/--restore`（`Dump.c:48/185` → `open_dump_device()`，`native.rs:18898`）先按
  O_DIRECT 试、不支持再退回缓冲：转储目标可能是普通文件（`util.c:1370 get_dev_size()`
  对 `S_ISREG` 直接取 `st_size`，不发块设备 ioctl）。

### 14.4 顺带钉住的两条时序：不能拿 Events 绝对值当断言

- 踢盘是 md 线程异步做的：`--fail` 之后要等 `dev-*/state` 里的 `blocked` 清零、槽位释放，
  否则同一句 `--re-add failed` 会一侧 `succeed`、一侧 `Cannot open`。`vm-lib.sh` 的
  `vm_wait_kick()` 就是为这个加的（g98 的 2×2 矩阵实测：等完踢盘后四种“建阵×失败”组合
  全部 `re-add … succeed`）。
- 盘上 events 会随内核 safemode 定时器（默认 20s）在两次快照之间移动。`.state/g101-ref.txt`
  里同一轮 `after-write` 读到 18/`array_state=active`、25 秒后的 `after-safemode` 又回到
  17/clean，而 `.state/g101-cand.txt` 两段都停在 17/clean。这类中间值不是可断言量，parity
  比较 Events 一律先 `wait_super_events()`（`mdadm-parity.sh:423`，按 O_DIRECT 轮询到稳定）
  再 `save_super`。

### 14.5 固化位置

- 这一条靠单测覆盖不了：`Superblock::read()` 的前置是 `block_metadata()`（真块设备），
  而页缓存旧副本只在“内核绕过页缓存写盘”时才会出现，单测没有真盘。钉住它的是
  `open_block_readonly_direct()`/`aligned_read()` 本身的注释（`superblock.rs:370-373` 与 `md_ioctl.rs:318` 的函数头）
  与 `read_buffered()` 调用点收敛到 query 两处。
- parity：`mgtw-*`/`movspare-*` 族里凡带 Events 的断言都先过 `wait_super_events`。
- 原始记录：`.state/g96-cand.txt`、`.state/g97-cand.txt`（单点复现）、`.state/g99-ref.txt`
  与 `.state/g99-cand.txt`（逐字一致的新构件）、`.state/g100-*.txt`（四份读数矩阵）、
  `.state/g101-*.txt`（safemode 摆动）、`.state/g102-*.txt`（盘上真值定性）。

## 15. `--force` 的装配语义（VM g113–g119）

候选原来只把 `--force` 当成“允许部分启动”的 `start_partial_ok` 开关，没有做
`Assemble.c:868-1010` 的 `force_array()`：把事件数落后的成员盘抬到 `most_recent` 并写回盘上。
g113 把这整条链补齐并两侧逐字对拍，同时纠正了两处“按代码推断”的错误模型。

### 15.1 force_array 的四道门（逐条实测）

- 循环条件是 `while (!enough(level, raid_disks, layout, 1, avail))`（`Assemble.c:875-882`）：
  够数就一个字符都不打。g113 P6/P7 的 raid1（两盘只给一盘 + `--force`）两侧都没有
  `forcing` 行，只有 `has been started with 1 drive (out of 2).`。
- 选盘只在主盘槽（`i < raid_disks*2 && i < bestcnt`，`i += 2`）里找 `!uptodate` 且事件数
  最大的那块（`Assemble.c:892-940`，比较是严格大于）。
- `recovery_start != MaxSector` 的盘跳过（`Assemble.c:901-922`）：这一条是 P1 只抬一块盘的
  原因。raid5 三盘建阵后 D3 带 `feature_map=0x2`（`MD_FEATURE_RECOVERY_OFFSET`），
  `load_super1` 因此把 `recovery_start` 交回 recovery_offset 而不是 MaxSector
  （`super1.c:1119-1123`），它不进 `avail[]`，`forcing` 行也只有一行。
- 播报与写盘：`if (c->verbose >= 0) pr_err("forcing event count in %s(%d) from %d up to %d\n")`
  → `dev_open(..., included ? O_RDWR : O_RDWR|O_EXCL)` → `load_super` →
  `update_super(UOPT_SPEC_FORCE_ONE)` → `store_super`。三道失败门分别是
  `Couldn't open %s for write - not updating`（955）、
  `RAID superblock disappeared from %s - not updating.`（968）、
  `Could not re-write superblock on %s`（975，注意这句没有句号，与 `Assemble.c:731` 那句
  带句号的区分开）。它们都是 `mdadm.h:1894` 的无条件 stderr，所以 `-q` 只压得住
  `forcing` 那一行。

### 15.2 “同批落伍一起抬”（Assemble.c:987-1007）

抬成一块后，上游回到 `add_another:` 标签，把 `best[]` 里所有“同样 `!uptodate`、同样事件数、
同样 `recovery_start == MaxSector`”的主盘槽接着抬。g113 P5 的 raid6 四盘 events 全在 100，
D1 是 105 → 连打三行 forcing、`started with 4 drives.`、`degraded=0`。

### 15.3 与 RUN_ARRAY 失败补句的关系

`force_array` 在四个计数之后、选 `chosen_drive` 之前（`Assemble.c:1718-1724`），抬成功的盘
既进 `okcnt/avail[]`，也会让 `chosen_drive` 换人，所以候选抬完要重算整张盘表与四个计数
（`native.rs:12472-12503`），其中包括 `enough_clean`/`enough_actual`（`native.rs:12499-12501`）。
RUN_ARRAY 失败时上游按 `enough(clean=1)`、`enough(clean)` 分别补
`Not enough devices to start the array.`（`Assemble.c:1293-1295`）或
`... while not clean - consider --force.`（1296-1299）。g113 P9 与 g114 Q5 的 raid0 缺盘是
前者（raid0 无冗余，`enough` 恒假）：`failed to RUN_ARRAY /dev/md127: Invalid argument` +
补句 + rc1。

### 15.4 模式门与 `-f` 的两副面孔

`switch ((mode<<16)|opt)`（`mdadm.c:367` 的 O 宏）里 `'f'`/`Force` 只出现在 657-667：
BUILD/CREATE/ASSEMBLE/MISC 两种写法都认，GROW 同处理（“ditto”），MANAGE 只认长写法
（667 的 `add device which is too large`）；短 `-f` 在 MANAGE 是 `devmode='f'` 的 `--fail`
（`mdadm.c:910`），并且是 `mdadm.c:197` 的猜模式字母 —— `mdadm -f /dev/md0` 因此直接进
MANAGE 而不是报错。INCREMENTAL 不在表里，撞 `mdadm.c:1183-1191` 的 default：
`:option --force not valid in incremental mode` 退 2。g116 十六例两侧逐字一致。

### 15.5 启动后的 raid6 repair

`Assemble.c:1274-1285`：RUN_ARRAY 成功、`level == 6`、`okcnt + 1 == raid_disks` 且本轮
`force_array` 真的抬成过盘（`was_forced`，`Assemble.c:1413/1723`）时，上游把
`sync_action` 写成 `repair` 而不是让它 idle：缺的那台留下的奇偶不能信，要整条带重算
parity。`was_forced` 也在 `Assemble.c:1816` 的另一条路上置 1（`UOPT_SPEC_FORCE_ARRAY` 的
脏阵列 mark-clean 链）。候选原来完全没有这条链（grep 不到 `was_forced` 的等价物），落码在
`native.rs:12469/12488/12799` 三处：`force_assembly_events` 返回非空 `forced` 才置
`was_forced`，`RUN_ARRAY` 成功且 `restart_array_rw` 之后写 `sync_action=repair`。

g119 四例两侧实测（`.state/g119-ref.txt`/`.state/g119-cand.txt`，构件 `f329e15a`）：

| 用例 | 现场 | 上游 `# out` | 上游 post | 候选 |
| --- | --- | --- | --- | --- |
| R1 | raid6 建 4 用 3，`--force` | 两行 `forcing event count …(1)/(2) 100→105` + `started with 3 drives (out of 4).`，rc0 | `sync_action=repair`、`array_state=clean`、detail `clean, degraded, resyncing` / Events 105 | 逐字同 |
| R2 | 同现场不带 `--force` | `failed to RUN_ARRAY /dev/md123: Input/output error` + `Not enough devices to start the array.`，rc1 | 无阵列（sysfs 目录都不存在） | 逐字同 |
| R3 | raid6 建 4 用 4 `--force` | 三行 forcing + `started with 4 drives.` | `sync_action=idle`（不缺台，不触发 repair） | 逐字同 |
| R4 | raid5 建 3 用 2 `--force` | 一行 forcing + `started with 2 drives (out of 3).` | `sync_action=idle`（`level==6` 才 repair） | 逐字同 |

diff 只剩 R1 的两行 loop 编号与 mdstat 设备序（`/dev/loop23` vs `/dev/loop20`），来自两侧各
自 `vm_make_loops` 的分配次序，不是行为分叉：`forcing` 的槽位号 `(1)/(2)`、`from/to` 数值、
`sync_action=repair` 与 Events 105 两侧一致。R3/R4 同时说明另外两个条件（不缺台、非 raid6）
在上游都不会进 repair，候选的 `level == 6 && was_forced && available + 1 == raid_disks` 三件
条件与实测一致。

### 15.6 仍未建模的四处（已取证或已读码，本轮不动）

- `Assemble.c:901-922` 的 reshape 分支：`recovery_start != MaxSector` 但
  `reshape_active && delta_disks > 0` 且 `reshape_progress` 与阵列一致时仍会被选。候选只在
  `recovery_start == MaxSector` 时选盘，与 `assembly_counts` 同一口径；reshape 现场本身不在
  parity 覆盖面里。
- 上游在三道失败门上把该盘 `i.events = 0` 后 `continue`，那块盘下一轮又会被选为
  `chosen_drive`（0 最小，只在“没有其他候选”时选中）→ 死循环。候选改成从名单里摘掉
  （`failed[]`），失败文案逐字保留。
- `dev_open(devname, included ? O_RDWR : O_RDWR|O_EXCL)`：`included` 只在
  `Assemble.c:1505-1521` 从 `/run/mdadm/map` 里已存在的阵列壳取成员时为 1（`disposition='I'`），
  此时上游不带 `O_EXCL`。候选一律带 `O_EXCL`（装配链上三处 `open_block(.., true)`：现 `native.rs:10118/10453/10511`），差异只在“盘被别的进程
  持有 + 半装配壳已存在”这种现场。
- `Assemble.c:1253-1271`：启动后对 `!uptodate` 的盘再试一次 `add_disk`（disk_action 允许
  re-add 时），成功且 `verbose >= 0` 打 `%s has been re-added.`。

### 15.7 固化位置

- 单测：`native.rs` 的 `force_assembly_events_follows_upstream_drive_gates`（够数不进循环、
  `recovery_start` 门停在 open 失败门、`-q` 只压 forcing 行）。
- CLI 契约：`scripts/cli-compat.sh` 新增 13 条 `--force`/`-f` 模式门（见 15.4）。
- parity：`scripts/mdadm-parity.sh` 新增 `force-r5-base/run/norun/quiet`、`force-r6-*`、
  `force-r1-*`、`force-r0-missing-run` 共 12 例；为了让“from N up to M”这类带数值的文案
  可比，`bump_events` 重构为 `patch_events <dev> <+delta|绝对值>` + `set_events` 包装，建阵
  后把全部盘钉到 100、首盘钉到 105（两侧 create/stop 收尾的基线会在 4/5 之间抖）。
- 集成测试：`scripts/integration-test.sh` 末尾 force 段按 g114 Q3 真值重写（一行 forcing、
  `started with 2 drives (out of 3)`、`degraded=1`、盘上 events 写回、带 RECOVERY_OFFSET 的
  那盘不被抬），并接 `--action=check` 与数据比对（g115 F1-F3）。另外两处修的是 harness 自己
  的过期断言/时序：收尾按 `[[ -e /sys/block/md127 ]]` 补发 `--stop` 前要先 `mknod` 回节点
  （g117/g118 实测：节点没了的时候上游也是 `error opening /dev/md127: No such file or
  directory` rc1，`set -e` 会把整轮抬走，属串扰不是候选缺陷）；`Chunk Size` 的两处断言由
  `512 KiB` 改回 `512K`（`Detail.c:573`、`super1.c:536` 都是 `%dK`）。
- 原始记录：`.state/vm-g113.sh`（P1-P9）、`.state/vm-g114.sh`（Q1-Q5，复刻集成测试现场）、
  `.state/vm-g115.sh`（降级阵列的 `--action=check`）、`.state/vm-g116.sh`（模式门）、
  `.state/vm-g117.sh`（节点已删/残壳下的 stop-detail-wait）、`.state/vm-g119.sh`（raid6
  repair 四例）、`.state/g116-up.txt`/`.state/g116-cand.txt`、`.state/g117-up.txt`/
  `.state/g117-cand.txt`、`.state/g119-ref.txt`/`.state/g119-cand.txt`。


## 16. `--stop` 的独占访问门（VM g122–g124）

集成测试 int12 在 scan 收尾的 `--stop /dev/md127` 上被 `set -e` 抬走：候选把
`open_block_readonly_exclusive()`（`md_ioctl.rs:327-334`）返回的 io::Error 原样交回
`RaidError::Validation`，落地成内部文案
`raidman-mdadm: 参数错误: 无法独占读取 /dev/md127: Device or resource busy (os error 16)`。
上游在同一处只打 `Manage.c:222-227` 那一句，程序名、措辞、退出码全不一样。

### 16.1 上游真值（g124：阵列上挂了 ext4）

`Manage_stop()` 先 `sysfs_read` 拿 level/version，再 `close(fd)`，然后
`open(devname, O_RDONLY|O_EXCL)`（`Manage.c:191-203`）。重试循环（`count=5`）只在
“external 容器 + mdmon 在跑”时进入，普通阵列抢不到就是 `Manage.c:222-227`：

```c
if (verbose >= 0)
        pr_err("Cannot get exclusive access to %s:Perhaps a running process, mounted filesystem or active volume group?\n", devname);
return 1;
```

两侧实测（`.state/g124-ref.txt`/`.state/g124-cand.txt`，用例 U1-U6）：

| 用例 | 命令 | 上游 rc | 上游输出与现场 |
| --- | --- | --- | --- |
| U1 | `--stop /dev/md127` | 1 | `mdadm: Cannot get exclusive access to /dev/md127:Perhaps a running process, mounted filesystem or active volume group?`；`array_state=active`、mdstat 仍在、`/run/mdadm/map` 条目保留 |
| U2 | `--stop --quiet` | 1 | 全静默（`verbose >= 0` 门），现场同 U1 |
| U3 | `--manage /dev/md127 --stop` | 1 | 同 U1 一句（mdadm.c:1410 走的也是 Manage_stop） |
| U4 | `--stop --scan` | 1 | 同 U1 一句，只打一次：`stop_scan()` 第一轮 `will_retry=!last=1` 且 `verbose==0` → `Manage.c:187` 把 verbose 降为 -1 静默；第二轮 `last=1` 才打 |
| U5 | `--grow --bitmap=internal` | 0 | 空输出，挂载不影响加内部位图 |
| U6 | `--action=check` | 0 | 空输出 |
| 收尾 | umount 后 `--stop` | 0 | `mdadm: stopped /dev/md127` |

### 16.2 两种持有者挡不住谁也不挡（g122/g123 的负结论）

第一轮取证用后台进程按 `O_RDONLY` 占住 `/dev/md127`（g122 S1-S7：`--stop`、`--stop --quiet`、
`--manage --stop`、`--stop --scan`、`--stop --force`、写持有、1 秒即放），第二轮改按
`O_RDONLY|O_EXCL` 占（g123 T1-T5）。两轮七例 + 五例两侧全同，而且都是
`mdadm: stopped /dev/md127` rc=0 —— 用户态 `O_EXCL` 之间在这台 6.8 内核上并不互斥，
能挡住 `Manage_stop` 重开的是内核自己的 claim（`bd_holders`）：挂载的文件系统、dm/LVM。

这条负结论直接决定了 parity 用例怎么造现场（必须真的 mount），也说明 16.4 那个 int12 现场
不能拿“有个进程开着节点”解释。

### 16.3 落码

`stop_array_at()`（`native.rs:15859`）是 `--stop`、`--stop --scan`、`--manage --stop` 三条路
共用的那一个函数，改一处即可：抢不到独占就返 `RaidError::Command { code: 1, … }`，文案按
16.1 逐字（冒号后无空格），`verbosity(command) < 0` 时 stderr 置空但退出码仍是 1。上游那
`count=5` 的容器重试与 `failed to completely stop %s: Device is busy`（`Manage.c:263-268`）
属于 external/imsm 现场，仍不在覆盖面内。

### 16.4 int12 那次 EBUSY 的现场

没有钉死。VM 上残留一个 `raidman.service`（`/usr/local/bin/raidman serve`，Dec 1 装、
enabled），它的采集链会走 `open_md_array()` → `dev_open_numbered()` 的
`O_DIRECT|O_EXCL`（`md_ioctl.rs:903-908`）；结合 16.2 的负结论，用户态独占开只在“对方正在
`bd_claim`”或并发 `bd_claiming` 窗口里才撞 EBUSY，所以本轮先 `systemctl stop raidman`
再跑，未再复现。harness 侧同时补了 `stop_until_gone()`（`scripts/integration-test.sh`，
50×0.2s 重试）：收尾的 stop 撞一次占用不该抬走整轮，真停不下来才算失败。

### 16.5 固化位置

- parity：`scripts/mdadm-parity.sh` 的 `stopbusy-*` 用例族（建阵 → 装配 → `mkfs.ext4` +
  `mount /mnt/raidman-parity` → `--stop`/`--stop --quiet`/`--manage --stop` → map 快照 →
  umount → 再停），每个 `capture` 自带 `snapshot_state`，退出码/输出/sysfs 三层都比。
- 单测：这一条覆盖不了——`block_metadata()` 先拒非块设备，单测环境既造不出在役 md 阵列
  也挂不了文件系统，独占门只能靠 VM 现场钉。
- 原始记录：`.state/vm-g122.sh`/`.state/g122-ref.txt`/`.state/g122-cand.txt`、
  `.state/vm-g123.sh`/`.state/g123-ref.txt`/`.state/g123-cand.txt`、
  `.state/vm-g124.sh`/`.state/g124-ref.txt`/`.state/g124-cand.txt`。

## 17. `--assemble --scan` 的同名 ident 槽位归属（VM g125）

集成测试 int13 在 scan 段死于 `cmp pattern scan-array-1-read`：`differ: char 1, line 1`。
脚本建了 `hostname:127` 与 `hostname:126` 两台阵列，停掉后 `--assemble --scan`，然后按老
名字 `dd if=/dev/md127` 读回来比对。VM 上留着上一段被中断的现场：`/dev/dm-0`、`/dev/dm-1`
（kpartx 从 loop22/loop23 的分区映射出来的，Dec 7 01:55）的超级块里也写着 `hostname:127`，
而根文件系统是 `/dev/vda2`，所以这三台阵列会被同一次 scan 一起装起来。

关键点是 **`/dev/md/<name>` 的名字与内核 minor 是两件事**。minor 只有在名字能解析成纯数字时
才拿它（`mdopen.c:270-290`：剔掉 `/dev/`、`md` 前缀后 `strtoul`，再 `mddev_busy()` 确认没被占），
而 `--homehost` 下的超级块名字是 `hostname:127`，`strtoul` 在 `h` 上就失败 → `num = -1` → minor
由内核另配。节点名则是 `create_mddev()` 按 `mdopen.c:315-333` 逐字拼出来的，冲突与否查的是
`/run/mdadm/map`：

```c
		if (trustworthy == LOCAL ||
		    (trustworthy == FOREIGN && strchr(cname, ':') != NULL)) {
			/* Only need suffix if there is a conflict */
			if (map_by_name(&map, cname) == NULL)
				conflict = 0;
		}
		cnlen = strlen(cname);
		while (conflict) {
			if (trustworthy == METADATA && !isdigit(cname[cnlen-1]))
				sprintf(cname+cnlen, "%d", unum);
			else
				/* add _%d to FOREIGN array that don't
				 * a 'host:' prefix
				 */
				sprintf(cname+cnlen, "_%d", unum);
			unum++;
			if (map_by_name(&map, cname) == NULL)
				conflict = 0;
		}
```

所以同一轮 scan 里后装的那台同名阵列会拿到 `_0` 后缀，而它有可能正好抽到 minor 127——
老式节点 `/dev/md127` 是按 minor 建的，于是指向了那台外来阵列。

`.state/vm-g125.sh` 用内容首字节（A/B/C）而不是 UUID 当标签，做了四种同名组合，两侧各跑一
轮。可打印字节做 `diff` 的结果是 **0 处差异**（只有那台外来阵列的首字节是随机数据，本来就
不同）。P1（一台 `host:127` + 一台 `host:126`，现场里另有那台 dm 阵列）的实测：

```
# scan rc=0 out: mdadm: /dev/md/127 has been started with 2 drives.|
#                 mdadm: /dev/md/126 has been started with 2 drives.|
#                 mdadm: /dev/md/127_0 has been started with 2 drives.|
# slot=md125 label=A members=loop20 loop7      ← 本段自己的 A 拿的是 /dev/md/127，minor 却是 md125
# slot=md126 label=B members=loop21 loop24
# slot=md127 label=<垃圾> members=dm dm        ← 残留的 dm 阵列占了真正的 md127 minor
# dev-md-dir: 126 127 127_0
```

P2（两台同名 `host:127`）→ `md/127`、`md/127_0`、`md/127_1`；P4（先建 `host:126` 再建
`host:127`）→ 行序照旧是 `md/127`、`md/127_0`、`md/126`：**scan 的播报次序由成员枚举次序
决定，与创建次序无关**。int13 的 `differ` 因此不是候选缺陷，而是断言拿“节点名 == 我这台阵列”
当前提：`/dev/md127` 这个老式节点是 minor 127，那一刻属于残留的 dm 阵列。

harness 侧做了三处收口（不是候选改动）：

1. `scripts/integration-test.sh` 启动段遍历 `/dev/dm-*`，跳过已挂载的、`--examine` 认得出超级块
   的才 `--zero-superblock --force`，把外来现场清掉；
2. scan 段改成按 `Array UUID` 定位（遍历 mdstat 里的 `md[0-9]+`，缺节点先 `mknod`，`--detail`
   读 UUID 比对），装出非本段阵列直接 `fail`，收尾停的是查出来的那两个名字；
3. `.state/vm-lib.sh` 的 `vm_detach_tmp_loops()` 先 `kpartx -d` + 按 `${base}p*` 逐个
   `dmsetup remove`，再 `losetup -d`——只解 loop 会把 `/dev/dm-*` 连同其上的 v1.x 超级块留在
   内核里，下一轮 scan 照样读得走。

## 18. “has been started with …” 的 stdio 与文案随现场变化（VM g126–g129）

int14 死在事件数段的 `grep started with 2 drives (out of 3) and 1 rebuilding`。两层原因。

**第一层是 stdio 归属。**这行不是 `pr_info`：`mdadm.h:1900` 的 `pr_info` 才是 `printf`，而
`Assemble.c:1213-1216` 用的是 `pr_err`，后面几个补语（`(out of N)`、`and N rebuilding`、
`and N spare(s)`）是裸 `fprintf(stderr, …)`，整行受 `c->verbose >= 0` 门：

```c
	if (c->verbose >= 0) {
		pr_err("%s has been started with %d drive%s",
		       mddev, okcnt, okcnt==1?"":"s");
		if (okcnt < (unsigned)content->array.raid_disks)
			fprintf(stderr, " (out of %d)", content->array.raid_disks);
		if (rebuilding_cnt)
			fprintf(stderr, "%s %d rebuilding", sparecnt?",":" and", rebuilding_cnt);
```

`.state/g126-ref.txt`/`.state/g126-cand.txt` 的 E1 两侧都是 `# stdout:` 空、消息整行落在
`# stderr:`，候选行为一致；harness 那句只重定向了 stdout，所以断言读到的是空文件。

**第二层是断言本身过期。**计数来自 Assembly 的选盘循环（`Assemble.c:1690-1714`）：
`event_margin = 1`（`Assemble.c:1655`）以内的盘算 `uptodate`，其中
`recovery_start == MaxSector` 才抬 `okcnt`，否则记 `rebuilding_cnt`；而 `recovery_start` 是超级块
里的 `recovery_offset`（`super1.c:1121-1123`，没有 `MD_FEATURE_RECOVERY_OFFSET` 特征位时取
`MaxSector`）。也就是说这行文案取决于 **停阵时那块盘的重构跑完没有**，与候选实现无关。四轮
两侧对拍（每轮 `diff` 为空）：

| 取证 | 现场节奏 | 两侧共同的 started 行 |
| --- | --- | --- |
| g126 E1（128M） | 建阵 → 轮询 mdstat → 写样本 → 停 → bump +1 | `2 drives (out of 3) and 1 rebuilding` |
| g127 C1/C2（256M，bump 前等 0/3 秒） | 同上，另打每盘 `Device Role` | `2 drives (out of 3) and 1 rebuilding` |
| g128 D1/D2（256M） | 建阵后立刻写样本，再等 `sync_action=idle` 停阵 | `3 drives` |
| g129 M1/M4（256M，照 `make_stale_array` 的 `--wait` 节奏） | 建阵 → `--wait` → 写样本 → 停 → bump | `3 drives`，degraded=0 |

g129 的 M4 还顺带钉住 `--force` 的抬盘台数同样随现场变：`--wait` 节奏下第三盘的
`recovery_offset` 已跑完，所以 `loop20(1)` 与 `loop21(2)` 两块都被抬（两行 forcing，两侧逐字
一致），而 g114 Q3 那个节奏只抬 `loops[1]` 一块。这与 15.2 的“同批落伍一起抬”不矛盾——
`Assemble.c:901` 抬不得的那道门看的正是 `recovery_start`。

据此把 `scripts/integration-test.sh` 的两段断言改成语义化：margin 段允许 `3 drives` 与
`2 drives (out of 3)( and 1 rebuilding)` 两种形态，另断 `ls /sys/block/md127/md | grep -c '^dev-'` 为 3
（落后一个事件的成员不该被丢弃）与首 1MiB 数据一致；force 段按 `md/degraded` 分流——0 台降级
对应两行 forcing + `loops[2]` 也被写回，1 台降级对应一行 forcing + `loops[2]` 保持落后，两种
形态都断“最新那块盘绝不会被抬”与 `sb_events` 写回。逐字文案交给 parity 的 `marg-*`（绝对事件
数 101/100/100 与 106/100/100）与既有 `force-r5-*` 在同场对拍里钉；绝对 Events 数值不作断言，
理由见 14.4。

### 18.1 固化位置

- parity：`scripts/mdadm-parity.sh` 的 `marg-r5-run`/`marg-r5-norun`/`marg-r5-behind-run`（started
  行、`assembled from 1 drive - not enough to start the array.`、`failed to RUN_ARRAY … Input/output
  error` + `Not enough devices to start the array.`）与 `force-r5-*` 的 forcing 行数。
- 集成测试：`scripts/integration-test.sh` 事件数段（margin 断言补 `2>&1` 与三台全绑、force 断言
  按 degraded 分流）。
- 原始记录：`.state/vm-g125.sh`/`.state/g125-ref-raw.txt`/`.state/g125-cand-raw.txt`、
  `.state/vm-g126.sh`+`.state/g126-{ref,cand}.txt`、`.state/vm-g127.sh`+`.state/g127-{ref,cand}.txt`、
  `.state/vm-g128.sh`+`.state/g128-{ref,cand}.txt`、`.state/vm-g129.sh`+`.state/g129-{ref,cand}.txt`。
  g128 的 `dump_devs()` 把 `/sys/block/md127/md/dev-*/block`（那是个目录）当文件读，所以它打印的
  `recovery_offset` 是空的；结论以 g126/g127/g129 为准，g128 只留下“两侧都打 `3 drives`”这一条。

## 19. `--add` 新盘的标志映射与 Events 归零（VM g130–g134）

候选原先对 `--manage --add --write-mostly --failfast` 的盘写的是 spare 角色并继承样本超级块的
events，sysfs 里就成了 `spare,failfast,write_mostly`。上游不是这样：角色由 `add_to_super1()`
（`super1.c:1718-1736`）从 `mdu_disk_info_t::state` 反推，事件数由 `write_init_super1()`
（`super1.c:2012-2013`）归零。

```c
	dk_state = dk->state & ~(1<<MD_DISK_FAILFAST);
	if ((dk_state & (1<<MD_DISK_ACTIVE)) &&
	    (dk_state & (1<<MD_DISK_SYNC)))/* active, sync */
		*rp = __cpu_to_le16(dk->raid_disk);
	else if (dk_state & (1<<MD_DISK_JOURNAL))
		*rp = MD_DISK_ROLE_JOURNAL;
	else if ((dk_state & ~(1<<MD_DISK_ACTIVE)) == 0)
		/* active or idle -> spare */
		*rp = MD_DISK_ROLE_SPARE;
	else
		*rp = MD_DISK_ROLE_FAULTY;
```

关键是 **FAILFAST 在映射前就被抹掉，WRITEMOSTLY 没有**：只给 `-F` 时 `dk_state == 0` → 第三支
spare；只给 `-W` 时落到最后一支 → 0xfffe FAULTY；两个都给仍是 FAULTY。`super_1_validate`
（`md.c:1932` 那一支）再按同一个 `dev_roles` 值决定要不要 `set_bit(Faulty)`，所以 sysfs 的
`state` 与 mdstat 的 `(W)(F)` 也跟着变。g130 的 A1–A5 两侧真值（新盘是 loop21，槽号 2）：

| 取证 | 命令行 | 新盘 `devflags` | `dev_roles[2]` | sysfs `state` | mdstat |
| --- | --- | --- | --- | --- | --- |
| A1 | `--add` | 0 | 65535 spare | `spare` | `loop21[2](S)` |
| A2 | `--add --write-mostly` | 1 | 65534 faulty | `faulty,write_mostly` | `loop21[2](W)` |
| A3 | `--add --failfast` | 2 | 65535 spare | `spare,failfast` | `loop21[2](S)` |
| A4 | `--add --write-mostly --failfast` | 3 | 65534 faulty | `faulty,write_mostly,failfast` | `loop21[2](W)(F)` |
| A5 | `--add --write-mostly=no` | — | — | — | rc2 `option '--write-mostly' doesn't allow an argument` |

`devflags` 的 1/2/3 是 `WriteMostly1`/`FailFast1` 两个位（`super1.c:1999-2008`），A5 那句则是
`mdadm.c` 的 `checkarg()` 门——`-W` 是 flag 型选项，带参数直接退 2 且不碰设备。

### 19.1 Events 为什么是 0

`write_init_super1()` 在每台盘落盘前无条件做 `if (!(di->disk.state & (1<<MD_DISK_JOURNAL)))
			sb->events = 0;`。候选此前从样本超级块继承 events（新盘就带着阵列当前的 1），
而 faulty 盘的超级块内核又不回写（`md.c:2891` 的 “skipping faulty”），差值就永久留在盘上——
A2/A4 的 `Events : 1` 与 `roles` 组合就是这么来的。改成非 journal 一律 0 之后 A1–A4 的新盘
Events 与上游逐字一致。

### 19.2 两次伪差异：g131 与 g134

- **g130 A3 的 `Events : 1`（上游）对 `0`（候选）**：同一动作在 g131 里按 +0/+1/+3/+6 秒四点采样
  （另加 `--wait` + 等同步完成后的 final），B1 裸 `--add` 与 B3 `--add --failfast` 的新盘在**上游
  侧自始至终是 0**，与候选一致，`diff .state/g131-ref.txt .state/g131-cand.txt` 为空。g130 那个 1
  是转储时刻撞上 md 线程回写，不是行为差异。
- **g134 的 O_DIRECT/缓冲双读**：加盘之后新盘的磁盘视图（`D:` 列）两侧都是 `events=1`，只有
  缓冲视图（`B:` 列）上游 0、候选 1。机制就是 14.2 那条的镜像：内核的 `md_super_write()` 绕过
  页缓存，而上游 mdadm 自己的写走 `dev_open(O_DIRECT)`，页里留的是 ADD_NEW_DISK 时内核读到的
  那一份；候选用缓冲写 + `fsync`（`superblock.rs:1421/1440/3789` 的 `sync_all()`），写与读同一条路径。两者落盘结果
  相同（`D:` 列一致即证），差异只在进程退出后页缓存的残留内容，而候选所有超级块读数已统一走
  O_DIRECT（14.3），parity 与集成测试都读不到这个残留。留着不改的原因：改成 O_DIRECT 写要连带
  对齐缓冲与 `init_afd` 的整条封装，收益是零可观察差异。

### 19.3 固化位置

- 单测：`native.rs` 的 `add_to_super1_maps_disk_state_to_dev_roles`（A1–A4 的 state→role 五组合 +
  journal/active+sync）、`member_flags_preserve_unspecified_bits_and_override_requested_bits`
  （devflags 位）；events 的非 journal 归零分支在 `prepare_spare()` 里，靠 parity 的 `save_super` 钉。
- 契约：`scripts/cli-compat.sh` 的 `manage --write-mostly 带参数`（A5 那句 getopt 退 2）。
- parity：`manage-add-flags`（`-W -F` 同给）、`manage-add-wm`、`manage-add-ff` 三例的
  `snapshot_state`（sysfs `state`）+ `save_super`（devflags/dev_roles/Events）逐字比对。
- 原始记录：`.state/vm-g130.sh`+`.state/g130-{ref,cand}.txt`、`.state/vm-g131.sh`+
  `.state/g131-{ref,cand}.txt`、`.state/vm-g134.sh`+`.state/g134-{ref,cand}.txt`。

## 20. `--grow` 的门序：两条 no-change、raid1 捷径与 linear 的 `--add`（VM g132–g137）

上游 `--grow` 的分派散在 `mdadm.c:1610-1647` 与 `Grow.c` 的四处，候选此前把两条“没得改”文案合成
一条、又把自己没实现的形状变更挡在中文门里。g136/g137 把整条门序拍平后逐字对齐，两侧真值
（`.state/g137d-ref.txt`，与 `.state/g137d-cand.txt` 的 `diff` 为 0 行）：

| 取证 | 现场 | 命令行 | 上游输出 | rc |
| --- | --- | --- | --- | --- |
| n1 | raid1 2 盘 | `--grow /dev/md127` | `mdadm: no changes to --grow` | 0 |
| n2/n3 | 同上 | `--level raid1` / `--raid-devices 2` | `mdadm: /dev/md127: no change requested` | 0 |
| n4 | 同上 | `--raid-devices 2 --add <dev>` | 同 n3，且那块盘**没进阵列** | 0 |
| n5 | 同上 | `--size 64M`（与现状同值） | `mdadm: /dev/md127: no change requested` | 0 |
| n6 | 同上 | `--size 0` | `mdadm: invalid size: 0` | 2 |
| n7 | 同上 | `--chunk 128` | `mdadm: chunk size not meaningful for this level` | 1 |
| n8 | 同上 | `--size 32M --raid-devices 3` | `mdadm: cannot change component size at the same time as other changes.` + 第二行三空格缩进 | 1 |
| n9/p1 | 同上 | `--raid-devices 3`（无 spare） | `mdadm: Need 1 spare to avoid degraded array, and only have 0.` + 第二行七空格 | 1 |
| n10 | 同上 | `--add <dev>`（无 `--raid-devices`） | `mdadm: can only add devices to linear arrays` | 1 |
| p2 | 同上 | `--raid-devices 3 --force` | `raid_disks for /dev/md127 set to 3`（stdout） | 0 |
| q1/q2 | 先 `--add`  spare | `--raid-devices 3` | `mdadm: added …` → `raid_disks for /dev/md127 set to 3` + 一次重建 | 0 |
| r1/r2 | raid1 3 盘 | `--raid-devices 2`（带不带 `--force`） | `mdadm: failed to set raid disks`（内核 EBUSY/EINVAL） | 1 |
| s1–s3 | linear | `--grow --add …`（一块、两块、两次） | 无输出 | 0 |
| s4/t1 | linear | `--add <dev> --size 32M` / `--add --bitmap=internal` | `mdadm: --add cannot be used with other geometry changes in --grow mode` | 1 |
| s5 | linear | `--raid-devices 4` | `mdadm: Only --add is supported for LINEAR, setting --raid-disks is not needed` | 1 |
| s6 | linear | `--size 32M` | `mdadm: Cannot set device size for /dev/md127: Invalid argument` | 1 |
| s7 | linear | `--level raid1` | `mdadm: Only --add is supported for LINEAR, other --grow options are not meaningful` | 1 |
| s8 | linear | `--chunk 128` | `mdadm: chunk size not meaningful for this level` | 1 |
| s9 | linear | `--raid-devices 2`（同值） | `mdadm: /dev/md127: no change requested` | 0 |

### 20.1 门序本身才是结论

- 两条“没得改”不是一句：`mdadm.c:1640-1647` 的 `no changes to --grow` 判的是**命令行一个几何选项
  都没给**（`s.size > 0 || s.raiddisks || s.layout_str || s.chunk || s.level != UnSet ||
  s.data_offset != INVALID_SECTORS` 全假，且 `array_size == 0`），根本不进 `Grow_reshape`；
  `Grow.c:2171-2181` 的 `no change requested` 判的是**给了但与现状同值**，且只在 `verbose >= 0`
  时打印。n1 与 n2/n3/n5 的差别就在这。
- n4 说明 no-change 门不看命令行上给了几块 `--add`：`Grow.c:2171` 的 `changed` 只由几何字段构成，
  命中后直接 `goto release`，`Manage_subdevs`（`Grow.c:3229`）轮不到执行，盘就没加进去。
- chunk 门（`Grow.c:1257-1281`）排在级别 switch（1285-1292）之前，所以 linear `--chunk` 报的是
  chunk 那句（s8）而不是 LINEAR 那句；级别门又排在 `reshape_array()` 里，也就是**容量段
  （`Grow.c:1985-2165`）之后**：linear `--size 32M` 先被内核否掉（s6），级别门推后到容量段之后
  才生效（`native.rs` 的 `level_problem.filter(|_| size_will_apply)` 分支）。
- `Grow.c:2221-2226` 里 `info.delta_disks == UnSet` 等价于 `s->raiddisks == 0`，所以 LINEAR 的
  `--raid-disks is not needed` 与 `other --grow options are not meaningful` 两句的分界就是
  命令行给没给 `--raid-devices`（s5 vs s7）。
- raid1 改盘数走 `backup_blocks == 0` 捷径（`Grow.c:3229-3268`）：不建备份文件、不调
  `reshape_array`、不动 stripe cache，只做 layout/`raid_disks` 两次 `md_set_array_info`，成功时
  `printf`（stdout）“… set to …”，失败时 `pr_err` + `goto release`。所以 p2 是 stdout 且 rc0，
  r1 只有 `mdadm: failed to set raid disks` 一句且 rc1。

### 20.2 顺带修掉的三处自造行为

1. `freeze_array()` 把 `sync_action=frozen` 的写失败当错误上抛。`sysfs.c:896-917
   sysfs_freeze_array()` 里写失败只算“冻不上”返回 0，`Grow.c:1973` 继续跑；linear 这类没有
   `pers->sync_request` 的阵列正是靠这一条才能走到容量段。改成忽略写失败后 s6 才对上。
2. 自造的“不能减少 raid-devices”与“不支持在线塑造 linear → raid1”两道中文门：前者上游没有
   （raid1 减盘由内核否决，见 r1），后者抢在级别门之前算 takeover 目标盘数。`takeover_target_disks()`
   现在只在 `level_problem.is_none()` 时才参与。
3. `super1.c` 里 `__le32_to_cpu(sb->level) > 0` 是**无符号**比较：LINEAR(-1) 存的是 0xFFFFxxxx，
   条件成立。候选的 `level: i32` 有符号，必须写成 `!= 0`。三处同源：examine 的 Array Size/Used Dev
   Size 段（`super1.c:370-391`，内层 switch 只认 1/4/5/6/10，所以 linear 只缺 `Array Size` 一行、
   `Used Dev Size` 照打，见 s1 的 `# ex` 行）、Array State 同槽双盘打 `R`（`super1.c:567`）、
   `--export` 的 `MD_ARRAY_SIZE`（`super1.c:667-690`）。抽成 `Superblock::examine_array_size_bytes()`
   一处供两处用。

### 20.3 固化位置

- 单测：`native.rs` 的 `grow_analyse_problem_matches_upstream_level_switch`、
  `grow_spare_shortfall_matches_upstream_plural_and_indent`、
  `linear_grow_add_picks_first_free_slot_like_super1`、
  `linear_grow_add_data_geometry_follows_super_offset_position`；`superblock.rs` 的
  `examine_array_size_follows_upstream_ddisks_switch`。
- 契约：`scripts/cli-compat.sh` 的 `grow 的 size 零`/`grow 的 size 低于 8 扇区`/
  `grow 的 size 重复赋值`/`grow 接受 size 4`/`grow 的 raid-devices 零`/`grow 的 raid-devices 非数字`。
- parity：`growgate-*`（n1–n10 全族）、`growr1f-*`（p2/r1/r2）、`growr1s-*`（q1/q2）、
  `growlin-*`（s1–s9/t1）四组共 30 个比对点（capture/snapshot_state/stop_array），另带四个
  `create_array *-base` 的造盘与 `cross_examine`。
- 原始记录：`.state/vm-g132.sh`～`.state/vm-g137.sh` 与配对的 `.state/g13{2..7}*-*.txt`；
  归一脚本 `.state/g136-norm.py`（本轮补了 `Checksum : <hex> - \S+` 与 `Recovery Offset : N sectors`
  两条，其余只归一时间戳/UUID/事件数）。g137 首轮（g137b）303 行差异里 283 行是这两条噪声。

## 21. `--add` 新盘的位区抄写与 `--grow` 的自造降级门（VM parity-v48）

parity-v48（构件 `376472c44fcbc7705f319b8600455001`）只剩两处 FAIL，一处是候选少做了一步，
一处是候选多做了一道门，都不是文案问题。

### 21.1 `write_init_super1()` 末尾那次 `write_bitmap()`

`csumrun12-manage-add`：三块盘的超级块字段（`bitmap_offset=8`、`data_offset=2048`、
`data_size=522240`、`dev_number=2`、`events=2`、`feature_map=1`、`roles`、`checksum_valid`）两侧
全同，只有新加的 `loops[2]` 差一段位区——参照侧在同一偏移解析出

```
bitmap { version 4, bits 1, chunksize 67108864, sync_size 131072, daemon_sleep 5, events 1 }
```

候选侧是 `bitmap: null`，也就是新盘的整片内部位区还是零。

根因在 `super1.c:2144-2148`：`write_init_super1()` 在 `store_super1()` 成功后紧跟一句

```c
if (rv == 0 && (__le32_to_cpu(sb->feature_map) & MD_FEATURE_BITMAP_OFFSET))
        rv = st->ss->write_bitmap(st, di->fd, NodeNumUpdate);
```

“给新盘写超级块”顺带把内部位图也铺到新盘上。`write_bitmap1()`（`super1.c:2682-2818`）在
`NodeNumUpdate` 下不改 `bms` 的任何字段，只做 `locate_bitmap1()` 定位加这一段：

```c
bitmap_super_t *bms = (bitmap_super_t *)(((char *)sb) + MAX_SB_SIZE);   /* 2685 */
unsigned int i = 0;                                                    /* 2690 */
do {                                                                   /* 2777 */
        memset(buf, i ? 0x00 : 0xff, 4096);                            /* 2781-2784 */
        memcpy(buf, (char *)bms, sizeof(bitmap_super_t));              /* 2785 */
        towrite = calc_bitmap_size(bms, sb->bitmap_offset & 7 ? 512 : 4096); /* 2791-2795 */
        ... awrite ...                                                 /* 2796-2806 */
} while (++i < __le32_to_cpu(bms->nodes));                             /* 2815 */
```

非 cluster 位图 `bms->nodes == 0`，`do/while` 只走一遍。净效果 = 整段 `calc_bitmap_size()` 长度
全 `0xFF`（每一位都是脏位），开头 256 字节是从样本盘抄来的 `bitmap_super_s`。而那份 `bms` 是
`load_super1()` 读样本盘时放在同一缓冲区 `st->sb + MAX_SB_SIZE`（4096）里的，也就是说它必须跟着
超级块一起走，候选的 `Superblock` 之前没有这个位置：

- `Superblock::bitmap_header`：新增字段。`scan()` 在 `feature_map & FEATURE_BITMAP_OFFSET` 时按
  `super1.c:2362-2382` 读位区开头 512 字节，`magic != BITMAP_MAGIC` 或 `uuid` 与阵列 UUID 不符就走
  `no_bitmap` 分支——就地清掉 `MD_FEATURE_BITMAP_OFFSET`（上游随后写出的超级块也就没有内部位图，
  `--grow --bitmap=internal` 会重算）。4 处构造点（parse / create / `from_super0_metadata` /
  `Super0::to_assembly_superblock`）补 `None`。
- `Superblock::copied_bitmap_payload()`：按头里的 `sync_size`(偏移 40)/`chunksize`(52) 与
  `bitmap_offset & 7` 选 512/4096 边界算长度，返回“全 `0xFF` + 开头覆盖 256 字节头”的那段。
- `native.rs` 的 `execute_spare()` 在 `write_to_file()` 之后紧接 `write_bitmap_area()`，与上游同一
  时机；`prepare_spare()` 与 `grow()` 的 `--add` 共用 `SparePlan`，`--grow --add` 因此一并生效。
  0.90 不走这条路（`write_init_super0()` 里没有这一步，位图由 `write_bitmap0()` 单独铺）。
- `add_internal_bitmap()` 末尾记下 `bitmap_header`：上游把新算的头留在 `st->sb + MAX_SB_SIZE`，
  之后任何一次 `write_bitmap()` 都抄它（`store_super1()` 的 `super1.c:1821-1829` 也是同一份）。

Examine 抓不到这件事：`Examine.c` 不打印任何 `Bitmap` 行，所以固化用例只能比 `save_super` 的
位区解析结果。

### 21.2 上游 `--grow` 没有“已降级就不许改”的门

`growr1-cut`：`growr1f-base` 建 raid1 2 盘后先 `--grow --raid-devices 3 --force`（就是 §20 的 p2，
把阵列撑成 3 盘 2 成员的降级态），再 `--grow --raid-devices 2`。参照侧

```
rc 0 / stdout: raid_disks for /dev/md124 set to 2
```

候选侧 rc1 + 自造的 `降级阵列必须先完成重建，不能执行 grow`。通读 `Grow.c` 找不到任何按
`degraded`/`array_state` 拦 reshape 的门，只有两处 spare 预算检查：

- `Grow.c:1944-1956` `Need %d spare%s to avoid degraded array, and only have %d.`（`--force` 可越），
- `Grow.c:3134-3157` `Need %d spare%s to create working array, and only have %d.`（不受 `--force` 影响）。

raid1 改盘数走 `backup_blocks == 0` 捷径（`Grow.c:3229-3268`），两次 `md_set_array_info` 就完事，
降级态能不能收口由内核表态；`reshape_direction=backwards` 也是内核在减盘数时自己置的，候选不必
编码。该门已删除，只在原处留下这两条依据注释。

### 21.3 固化位置

- 单测：`superblock.rs` 的 `sample_bitmap_header_feeds_added_member_payload`——写超级块与位区后
  `scan()` 必须带出头、`copied_bitmap_payload()` 长度与样本盘位区相同且开头 256 字节一致、其后全
  `0xFF`；再把位图头抹零重扫，必须清掉特征位且 payload 为 `None`。
- parity：`addbm-create/addbm-add/addbm-add-idle/addbm-add(stop)` 一组（干净阵列
  `--bitmap=internal` + `--manage --add`，靠 `save_super` 比三块盘的位区），接在 `manage-flags`
  组之后。
- 原始记录：`.state/parity-v48/**`（两处 FAIL 的 `*.diff` 与 `*.super`）、`.state/parity-v49.txt`。

## 22. `force-r6d-run` 的 repair/recover：内核竞态与被顶替的 `reopen_mddev`（VM g138–g140）

### 22.1 现象：唯一 FAIL 只差一行 `sync_action`

`parity-v49` 是 549 PASS / 1 FAIL / 1 KNOWN，FAIL 只有 `force-r6d-run`（raid6 四盘、只给三台、
`--assemble --force --run`）。退出码 0/0，stdout+stderr 逐字相同（两行 `forcing event count in
/dev/loopN(x) from 100 up to 105` 加一句 `/dev/md127 has been started with 3 drives (out of 4).`），
`.super`/`.map` 也无差，唯一分叉是立即状态快照的一行：

```
< sync_action=repair     # ref
---
> sync_action=recover    # candidate
```

同一条用例在 `parity-v48` 是 PASS（两侧都 repair）——同一份候选代码两次跑出不同结果，先按
“竞态”处理，不急着改实现。

### 22.2 先排除“候选漏写 repair”

上游 `Assemble.c:1274-1285` 的三条件是 `content->array.level == 6` + `okcnt + 1 == raid_disks` +
`was_forced`，候选在同一位置用的是 `level == 6 && was_forced && available + 1 == raid_disks`；
stdout 里那两行 `forcing event count` 就是 `force_array()` 真的抬过盘的证据，`okcnt=3`、
`raid_disks=4` 也从 `--detail` 侧对得上，所以分支一定进了。真正钉死“写没写”的是 strace
（`.state/vm-g138.sh`，两侧各 3 轮，其中 1 轮套 strace）：

```
# ref   : openat("/sys/block/md127/md//sync_action", O_WRONLY) = 5 ; write(5, "repair", 6) = 6
# cand  : openat("/sys/block/md127/md/sync_action", O_WRONLY|O_CREAT|O_TRUNC) = 3 ; write(3, "repair", 6) = 6
```

两侧六轮 `observe-repair` 全是 `yes (attempt 1)`。

### 22.3 真值：两侧都站在 `action_store` 的 -EBUSY 门上

内核 `action_store()`（`md.c:5152-5227`）对 `check|repair|sync|recover` 这一族先查
`test_bit(MD_RECOVERY_RUNNING, &mddev->recovery)`，已置就 `return -EBUSY`；而 `RUN_ARRAY` 的
`do_md_run()` 只是把 `sync_work` 排进 `md_wq`，起 `sync_thread` 是异步的。上游那句 repair 既不
重试也不看返回值，所以它能不能落地，取决于这次写有没有赶在 md 线程把 `MD_RECOVERY_RUNNING`
置上之前——参照与候选完全在同一条竞态上，机器越忙越容易输。分布统计（`.state/vm-g139.sh`，
idle / 背景挤 md 线程的 load 两档）：旧构件两侧各 8 轮 × 2 档 = 32/32 全 repair，改成真
reopen 之后重跑两侧各 5 轮 × 2 档 = 20/20 全 repair（`.state/g139-{ref,cand}-{idle,load}.txt`）。

结论：这一行不作为候选缺陷修，`force-r6d-run` 的判定权交给 `.recovery`（见 22.5）。

### 22.4 顺带拆掉候选越界的 `RESTART_ARRAY_RW`

排查过程中发现候选在 `RUN_ARRAY` 与那句 repair 之间多发了一发 `RESTART_ARRAY_RW`（初始提交
`3fdeaa0` 带来，无任何文档依据）。上游 `grep RESTART_ARRAY_RW *.c` 只有 `Create.c:1310`、
`Grow.c:3071`、`Manage.c:101`（`Manage_ro`）三处，`Assemble.c` 一次都没有；那个位置上游做的是
`reopen_mddev(mdfd)`（`Assemble.c:1210`）：

- `util.c:2278-2290`：`close(mdfd)` + `open_dev(devnm)`，必要时 `dup2` 回原 fd 号——只为丢掉
  `create_mddev` 那个 `open_dev_excl` 的 `O_EXCL`，fd 仍握着（`mddev->openers` 不变）；
- `util.c:1123-1126`：`open_dev()` 是 `open_dev_flags(devnm, O_RDONLY)`，不是 O_RDWR；
- `util.c:1076-1111`：`dev_open()` 无条件 `flags |= O_DIRECT`，走 mknod `.tmp.md.<pid>:9:127` 的临时节点。

那发 ioctl 本身是无害的死代码：`restart_array()`（`md.c:6441-6480`）在 `list_empty`/`!pers` 之后的
第一个门就是 `if (md_is_rdwr(mddev)) return -EBUSY;`，`md_run()` 之后阵列已是 `MD_RDWR`，所以它
在 `mddev->ro = MD_RDWR` 与 `set_bit(MD_RECOVERY_NEEDED) + md_wakeup_thread()`（6471-6476）之前就
返回了，根本不会去叫醒线程——VM g140 的 strace 实测到的正是 `ioctl(.., RESTART_ARRAY_RW) = -1 EBUSY
(Device or resource busy)`。也就是说它既不是 22.1 那次分叉的原因，也不该留着。

落码：`md_ioctl.rs` 的 `dev_open_numbered()` 把 `O_EXCL` 收成参数（上游两个调用点本来就不一样），
新增 `reopen_md_array()` 按 `open_dev()` 重开 `O_RDONLY|O_DIRECT`；`native.rs` 的 assemble 路径在
`RUN_ARRAY` 之后换成一次重开。改完 g138 两侧 strace 形状对齐：

```
# ref  : openat("/dev/.tmp.md.238736:9:127", O_RDWR|O_EXCL|O_DIRECT) = 4 … RUN_ARRAY …
#        openat("/dev/.tmp.md.238736:9:127", O_RDONLY|O_DIRECT) = 4
# cand : openat("/dev/.tmp.md.240989:9:127", O_RDWR|O_EXCL|O_DIRECT|O_CLOEXEC) = 3 … RUN_ARRAY …
#        openat("/dev/.tmp.md.240989:9:127", O_RDONLY|O_DIRECT|O_CLOEXEC) = 4
```

候选不做 `dup2`（新 fd 号是 4 而不是 3），fd 号不参与任何可观察输出；上游重开失败时留着已
close 的 fd 号（后续 ioctl 全 EBADF），候选留着旧 fd——该差异在 `/dev` 与 `/tmp` 都建不出节点
时才可观察，VM 上打不出来，不复刻。

### 22.5 harness 的两处修正

- `observe_action force-r6d …` 写出的文件是 `ref/force-r6d.recovery`，而比较器找的是
  `<case>.recovery`（`force-r6d-run.recovery`），所以 22.1 那对 `yes`/`no` 其实从未参与判定——
  用例名已改成 `force-r6d-run`，让 `.recovery` 真正成为这条链的断言点。
- 不做任何归一化折叠，也不登记 KNOWN marker：先按现状复跑 `parity-v50`。若两侧再次因竞态
  分叉，再按 `PARITY-*` 的规矩登记 `PARITY-SYNC-ACTION-RACE` 并写进 README 的已知边界表
  （比较器会校验 marker 必须出现在 README 里）。

### 22.6 结果与固化位置

`parity-v50`（构件 `14fd190a50d6e6ba98a4cb233c4abd32`）：551 例 / 0 FAIL / 1 KNOWN
（`grow-shrink`，唯一已知边界），`force-r6d-run` 转 PASS 且 `force-r6d-run.recovery`
两侧都是 `yes`——该链现在由 `.recovery` 而不仅靠立即状态断言。本轮无需新 marker。

交付那一轮（§8）因注释改动重新构建了构件（`a19bee86…`），同一用例集再跑
`parity-v51`：仍是 **551 例 / 0 FAIL / 1 KNOWN**，`force-r6d-run.recovery` 两侧依旧都是
`yes`（`.state/parity-v51.txt`）。

- 单测/契约：`reopen_md_array()` 需要真的 md 节点才能跑（开的是 `9:127` 这种 MAJ:MIN 临时
  节点），无单测点；由 `force-r6d-*` 组与所有 `assemble-*` 用例覆盖。
- 原始记录：`.state/g138-ref.txt`、`.state/g138-cand.txt`（strace 序列）、
  `.state/g139-{ref,cand}-{idle,load}.txt`（新构件 20/20 repair）、
  `.state/parity-v49/**`（分叉现场）、`.state/parity-v50.txt`、`.state/parity-v51.txt`（交付轮）。

## 23. bench-v22 的 examine 倒退：归因到装载阶段，以及一次被测量推翻的优化

交付构件（`a19bee86…`）重测的十个场景里，只有 **examine 从 v21 的 1.01 变成 1.06**是
“方向一致地变慢”：单次成本 8.7ms → 9.2ms（一批 = 4 台盘 ×100 轮），15 轮里候选
11 次更慢，中位差 0.05s 大于候选样本标准差 0.02s。其余场景同轮配对差仍在 ±0.02s
里（`stop` 的 1.50 = 0.02s 对 0.03s，两个计时量子）。不能拿“上一轮之后只动了读侧
O_DIRECT”当结论，所以这里现场量了两轮。

### 23.1 g141：先数 syscall，不猜原因

`.state/vm-g141.sh`（前置状态一律用上游建，两侧读到的超级块字节完全相同）：

| 侧 | 单盘 `--examine` 的 syscall 数 | `strace -c` 累计 | 400 条 `--examine` 墙钟 |
|---|---|---|---|
| 上游 | 219 | 2.566 ms | 897 ms（2.24 ms/次） |
| 候选 | 145 | 2.743 ms | 980 ms（2.45 ms/次） |

候选的 syscall 比上游**少三分之一**（上游 4 台盘要 117 个 `ioctl` + 93 个 `lseek`，
候选改用 `pread64` 绝对偏移 + sysfs `size`，一个 `ioctl` 都不发），却仍旧墙钟略高；
拆开 `strace -c` 的行看，候选的 `execve` 是 501µs（上游那一行是 0），`mmap` 528µs vs
357µs。0.2ms 的差距不在读盘，在装载。

### 23.2 g142：拿无盘 I/O 的命令量地板

`.state/vm-g142.sh`（同一 VM、同一轮，每段 300 次，取两段看摆动）：

| 命令 | 上游 | 候选 | `lto="fat"` 候选 |
|---|---|---|---|
| `/bin/true`（fork+exec 地板） | 1241 µs | 1234 µs | 1225 µs |
| `--version`（几乎无输出、不碰盘） | 1359 / 1596 µs | 1979 / 2084 µs | 2072 / 2038 µs |

去掉 `/bin/true` 地板后，候选光启动就比上游多付 **~0.6ms**（而 examine 整条链只多
0.2ms）——两边合起来说明：**候选在 `--examine` 的实质工作上比上游快，只是把启动阶段
多出的成本部分计到了这个场景里**，差额被更快的读路径吃掉大半。根因与峰值 RSS
+0.6–1.2 MiB 同源：候选二进制 2808512 字节 vs 上游 637144 字节，依赖链多
`libgcc_s`/`libm`/`libdl`/`libpthread` 四个（上游侧是 `libudev` + `libcap`）。

### 23.3 `lto="fat"`：被测量推翻，不入库

`cargo build --release --config 'profile.release.lto="fat"'` 单独出一份（`ef42fea2…`，
2697048 字节，比现在的 `thin` 小 4.0%）上 VM 跑同一份 g142：启动地板 2072 / 2038µs，
与 `thin` 的 1979 / 2084µs 在同一噪声带里，没有可观测改善。既然只是体积小 111 KiB
而换不到时间，`Cargo.toml` 保持 `lto = "thin"`（本轮已同时排除：`panic="abort"` 会改变
错误路径的退出语义，而收益未知，不去赌）。下一轮若要再动构建画像，先把
`--version` 地板当指标，不要拿 examine 的墙钟当尺子。

### 23.4 固化位置

- 原始记录：`.state/g141-{ref,cand}.txt`（strace -c 与 syscall 构成）、
  `.state/g142-{ref,cand,fat}.txt`（启动地板与 fat 对比）、`.state/bench-v22.csv`（300 样本）、
  `.state/vm-bench-v22.log`；脚本 `.state/vm-g141.sh`/`.state/vm-g142.sh` 与驱动
  `.state/g141-run.sh`/`.state/g142-run.sh`（后者可传额外二进制做 lto 对照）。
- 文档：`docs/perf-comparison.md` §3.10（逐场景 min/中位/max 与配对差）与陷阱一节的
  第 12 条“syscall 更少不等于更快”；§3.9 降为历史轮，§4 的 `--version` 地板行加了
  “被 `/1000000` 截断”的更正；README 双语效率表改按 bench-v22。

## 24. reshape 在途阵列的装配链：备份门、revert 捷径与 `--freeze-reshape` 死参数（VM g143–g147）

候选不做 `Grow_continue()` 那段真搬数据的 reshape 续做，但**判定链必须做全**：一份在途
reshape 的超级块交到 `--assemble` / `--incremental` 手里时，该报哪句、退几码、盘上留下什么，
全是可观测行为。本轮把三道门一次补齐，并固化成 24 个 parity 用例（19 个 `res-*` +
5 个 `incres-*`）。

### 24.1 为什么只能手工造超级块

真跑一次 raid4/5 的 `--grow --raid-devices` 会让内核起 reshape 线程；上一轮那次（g135 的
H7，broken raid4 reshape）把 VM 打成内核 hang，只能重启复位。取证要的是可重复且不碰数据，于是改成：
上游建 4 盘 raid5/1.2（`--assume-clean --run`）→ 停阵 → 逐台改写 1.2 超级块的 reshape 族 →
重算 `sb_csum`，两侧起点逐字节相同。用到的列偏移（`super1.c:34-121` 的 `struct mdp_superblock_1`，
1.2 在 8KiB 处）：

| 偏移 | 字段 | 说明 |
|---|---|---|
| 8 | `feature_map` | 4=RESHAPE_ACTIVE、8=BAD_BLOCKS、16=REPLACEMENT、32=RESHAPE_BACKWARDS、64=NEW_OFFSET（`super1.c:127-145`） |
| 92 | `raid_disks` | reshape 之后已是**新值** |
| 100/116/120/124 | `new_level`/`new_layout`/`new_chunk`/`new_offset` | 目标布局；`new_chunk` 单位是扇区 |
| 104 | `reshape_position` | 造 0，即“一个 stripe 都没搬” |
| 112 | `delta_disks` | **`__u32`**，-1 写成 `0xFFFFFFFF` |
| 216 | `sb_csum` | 改写后必须重算，否则 `load_super` 直接判坏块 |

只测三类不会让内核真起 reshape 线程的形状：① restore 块就地 `goto out`（`Assemble.c:1893`，
连 `SET_ARRAY_INFO` 都没发）；② `Need a backup file` 门 `return 1`（`Assemble.c:1196`，加完盘
只 `STOP_ARRAY`，不发 `RUN_ARRAY`）；③ revert 捷径先清掉 `RESHAPE_ACTIVE` 再按普通阵列启动
（`super1.c:1516-1523`，内核侧读到的已是清位的超级块）。带着 `RESHAPE_ACTIVE` 交给
`RUN_ARRAY` 的反例一律不测。

### 24.2 第一道门：`Grow_restart()` 的盘尾备份还原

`Assemble.c:1846-1894` 在 `reshape_active && !(reshape_active & RESHAPE_NO_BACKUP)` 时先试着
还原 critical section；`--invalid-backup` 只抹这一段的失败（`Assemble.c:1876-1880` 的清零在
`if (!err)` 里面，`fdlist` 打不开那一支救不了）。逐源扫描在 `Grow.c:4667-4981`：

| 上游位置 | 行为 | parity 用例（两侧真值） |
|---|---|---|
| `Grow.c:4683/4689` | `old_disks = raid_disks - delta_disks`；`delta<=0` 时直接 `old_disks = cnt` | `res-shrink-*`：扫描区间 `[cnt, cnt)` 空，一轮都不跑 |
| `Grow.c:4690` | `for (i = old_disks-(backup_file?1:0); i<cnt; i++)` | `res-expand-*`：只有 delta>0 才扫到 `device-3` |
| `Grow.c:4704-4710` | `i == old_disks-1` 换成备份文件（普通 `open(O_RDONLY)`），`fdlist[i]<0` 静默跳过 | `res-shrink-backupfile` |
| `Grow.c:4711-4725` | 备盘尾部 `(data_offset + component_size - 8) << 9`；seek 失败 `Cannot seek on device %d` | 候选 `reshape_restore_check`（native.rs:11605-11617） |
| `Grow.c:4739-4759` | 魔数不符 `No backup metadata on %s`（仅 verbose）、两个校验和、`Wrong uuid` | `res-expand-verbose` 是唯一打出 `No backup metadata on device-3` 的一例 |
| `Grow.c:4776-4777` | `too-old timestamp …` + `If you think it is should be safe, try 'export MDADM_GROW_ALLOW_OLD=1'` | 需要真有备份才可达，由 `backup_super_usable` 单测覆盖 |
| `Grow.c:4944-4979` | 一条可用备份都没找到才按 needs_backup 判失败 | `Failed to find backup of critical section`（verbose） |
| `Assemble.c:1881-1893` | 失败汇总两行 `Failed to restore critical section for reshape, sorry.` + `       Possibly you needed to specify the --backup-file`（`mdadm.h` 的 `cont_err` 是七个空格，不带 `mdadm: `）；给了 `--backup-file` 就没有第二行 | `res-shrink-plain` vs `res-shrink-backupfile` |

`-vv` 的形状差异（g143 s2/g2 实测）：`has an active reshape - checking if critical section needs
to be restored` 一句 + 四行 `is identified as a member of` + `Failed to find backup of critical
section`；`fdlist` 用 `O_RDWR|O_EXCL` 打开（命令行点名的 `disposition 'I'` 不带 O_EXCL，
`Assemble.c:1520`）。候选找到可用备份之后的那段 stripe 搬移（`Grow.c:4790-4950`）不做，报
`RaidError::Unsupported` 而不是伪装成功。

### 24.3 第二道门：`start_array()` 的 Need a backup file

`Assemble.c:1186-1196`：reshape 在途、不是 NEW_OFFSET 免备份那一类、且 `delta_disks <= 0`
（关键区在盘尾，非靠备份不可做完）时，没给 `--backup-file` 就是

```
mdadm: <dev>: Need a backup file to complete reshape of this array.
mdadm: Please provided one with "--backup-file=..."
```

两行后 `return 1`，`RUN_ARRAY` 一发不出；带 `--update=revert-reshape` 再补第三行
`mdadm: (Don't specify --update=revert-reshape again, that part succeeded.)`（`res-*-invalid`
三例的逐字真值，候选 native.rs:12678-12686）。给了 `--backup-file` 则 `array_state=readonly` +
`Grow_continue()`（`Assemble.c:1200-1202`）——候选在这一支直接报缺口（native.rs:12671-12677），
不去模仿一个它做不完的启动序列。

### 24.4 revert-reshape 的两支，以及那个必须复刻的无符号比较

`--update=revert-reshape` 只有配上 `--invalid-backup` 才会换成捷径入参：`Assemble.c:700-705` 在
`c->update == UOPT_REVERT_RESHAPE && c->invalid_backup` 时传
`UOPT_SPEC_REVERT_RESHAPE_NOBACKUP`。捷径条件在 `super1.c:1515-1524`：

```c
if (update == UOPT_SPEC_REVERT_RESHAPE_NOBACKUP && sb->reshape_position == 0 &&
    (__le32_to_cpu(sb->delta_disks) > 0 ||
     (__le32_to_cpu(sb->delta_disks) == 0 &&
      !(sb->feature_map & __cpu_to_le32(MD_FEATURE_RESHAPE_BACKWARDS)))))
```

`delta_disks` 是 `__u32`（`md_p.h:172`），于是 **-1 也过 `> 0` 门**：造 `raid_disks=3 /
delta=-1` 的缩容在途形状，`--update=revert-reshape --invalid-backup` 会真的清位并按 4 盘起阵
（`res-shrink-revert-invalid` rc0 + `has been started with 4 drives.`）。这是内核语义而不是笔误，
候选原来按有符号比较（本轮修正），并复刻 `raid_disks -= delta_disks` 的折算。普通反转支
（`super1.c:1526-1578`）另有三件事：level456 的 `reshape_position % (new_chunk*(raid_disks-delta-
(level==6?2:1)))` 对不齐时报两行 `Reshape position is not suitably aligned.` /
`Try normal assembly and stop again` 并 `return -2`；`delta==0` 时取反 `RESHAPE_BACKWARDS`、
否则 `delta = -delta`；`layout`/`chunk` 与 `new_*` 互换，`NEW_OFFSET` 开着时
`data_offset`/`data_size`/`new_offset` 三笔一起翻。`--invalid-backup` 之外还有 `b3-nobackup`
（`delta==0` 且无 BACKWARDS → 走捷径）与 `res-back-*`（带 BACKWARDS → 落普通支后撞备份门）。

配套的读侧折算在 `super1.c:1125-1152`：`RESHAPE_ACTIVE` 决定 `reshape_active`，
`NEW_OFFSET && new_offset != 0` 才叠 `RESHAPE_NO_BACKUP`，`delta<0` 时
`info->array.raid_disks -= delta`，而 `working_disks` 是按**折后**的 raid_disks 数 `dev_roles` ——
候选的 assemble content 以前用未折的值（本轮修正）。

顺带逼出一个写入侧回归：`serialize()` 曾掩掉 `REPLACEMENT`/`NEW_OFFSET`，而这两个位是
内核在 reshape/replace 途中写的（`md.c:2162/2177`），`store_super1` 原样回写、用户态从不清理
（`super1.c:1764-1830`）；同时 `Superblock::create()` 把 `new_level/new_layout/new_chunk` 预置成
阵列自己的值，而上游从不写这几列——`parity-v52` 那 69 个 FAIL 全是这一条的 `super differs`
（ref `new_level=0`、cand `new_level=1`），修完即 `parity-v53` 的 573 PASS / 1 FAIL。

### 24.5 `--freeze-reshape` 在 1.x 上是死参数

- 解析期：`mdadm.c:671-674` 只把 `O(ASSEMBLE, FreezeReshape)` 与
  `O(INCREMENTAL, FreezeReshape)` 挂进表，其余模式一律
  `mdadm: :option --freeze-reshape not valid in <mode> mode` + rc2（g145 a1–a6 实测 grow/create/
  misc/build/manage 五句，候选 cli-compat.sh:387-391 五条契约对齐）。
- 消费面：`c->freeze_reshape` 只有两个读者，都在 `Grow_continue()` 的入参上
  （`Assemble.c:1200-1202` 与 `Assemble.c:2183-2184`），而 `Grow_continue` 必须先让
  `Grow_restart` 成功（`Assemble.c:1893` 失败即 `goto out`）。能构造出且不触发内核 reshape
  线程的形状里，加上该旗标与不加**逐字相同**：g145 m1–m5 与 g143 s1–s6 对照 18 例 diff=0，
  parity 的 `res-frz-plain`/`res-frz-invalid` 与 `res-shrink-plain`/`res-shrink-invalid` 同形。
- 唯一可见输出 `Reshape has to be continued from location %llu when root filesystem has been
  mounted.`（`Grow.c:3491-3497`）属于真搬完一段的 `Grow_continue`，候选不做（见 24.2 末），
  因此这一句不在缺口清单的“freeze 语义”里，而在“reshape 续做”里。
- `--incremental` 同样收该旗标但同样到不了消费点（g145 i1–i5、g146 c2d 全 diff=0）。

### 24.6 `--incremental` 的 reshape 拒绝门与不回滚

逐台 attach 的文案族（`Incremental.c:518-556`，g146 真值）：

| 第 N 台 | 上游输出 | rc | 现场 |
|---|---|---|---|
| 1 | `mdadm: /dev/loop19 attached to /dev/md/127, not enough to start (1).` | 0 | inactive 1 盘 |
| 2 | 同上 `(2)` | 0 | inactive 2 盘 |
| 3 | `mdadm: /dev/loop21 attached to /dev/md/127, not enough to start safely.` | 0 | inactive 3 盘 |
| 4 | `mdadm: /dev/md/127: This array is being reshaped and cannot be started` + `       by --incremental.  Please use --assemble` | 1 | inactive 4 盘 |

第 4 台才过 `enough()`，随后撞 `Incremental.c:551-556` 的拒绝；`out:`（`Incremental.c:630-640`）
只 `close(dfd)/close(mdfd)`，**没有** `STOP_ARRAY` 回滚，所以阵列留在 inactive 四盘——这一形状
正是 parity 的 `incres-a`…`incres-d`。`-r`（runstop）绕不过去：`enough()` 在 518-525，runstop
分支在 545，拒绝门在 551（g146 c3a–c3c 实测三行文案不变）；一次点名多台只处理第一台
（g145 i4）。0.90 成员到不了这一门（`super0` 的 getinfo 从不置 `reshape_active`）。

### 24.7 craft 逼出的三处修正

1. **失败路径的残壳**：`Assemble.c:1600-1601` 在 `create_mddev` 交回 mdfd 后无条件补一次
   `STOP_ARRAY`，返回值都不看；它的真正作用是解掉内核给新 mddev 上的保活锁（固定 devnum 走
   `md.c:846-863` `mddev_alloc` 拿到 `hold_active=UNTIL_IOCTL`，`__mddev_put`（`md.c:701-715`）只要
   `hold_active` 非 0 就不销毁未配置的 mddev）。g144 strace 实测：上游在失败点之前对 md127 只有
   `ioctl(4, STOP_ARRAY, 0) = 0` 一个动作，壳随之消失；候选原来不发，装配失败退出后留下
   `state=clear` 的 `/sys/block/md127` 残壳（g143 S/G/B 族 8 例的唯一差异）。落点在 native.rs:12396-12407。
2. **`--detail` 对 inactive 阵列的 sysfs 回退**：`parity-v53` 唯一 FAIL `incres-detail`——
   ref 24 行、候选 9 行。上游 `Detail.c:91` 先 `sysfs_read(GET_VERSION|GET_DEVS|GET_ARRAY_STATE|
   GET_STATE)`，`md_get_array_info()` 报 ENODEV 时才 `array = sra->array`（`Detail.c:104-112`）；
   而 `sysfs.c:178-183` 让 `GET_STATE` 顺带把 `raid_disks` 读进 sra，`GET_LEVEL/GET_LAYOUT/
   GET_CHUNK/GET_COMPONENT` 都没请求，所以 sra 里那几个字段恒 0。候选原来只造一个空的
   `ArrayInfo`，成员又依赖 `GET_DISK_INFO`（没启动的阵列拿不到），于是
   Delta/New Level/New Layout/New Chunksize、Name/UUID/Events 与四行成员表全缺。修了四处：
   ENODEV 回退复刻 `array = sra->array`（`detail_sysfs_array_in()` 逐条照抄
   `sysfs.c:266-396` 的枚举与计数，含 `nr_disks` 在 `block/dev` 之前自增、offline 成员跳过）、
   inactive 时成员取自 `dev-*` 目录且 `number=-1`（`Detail.c:461-466`）、`Raid Level` 在
   inactive 且有超级块时用超级块的 level（`Detail.c:327-330`）、三组计数行拆成独立门框
   （`Detail.c:536-544`，`Working Devices` 只看 `working_disks>0`）与状态词门（`Detail.c:743`）。
3. **parity 的 blocked 窗口**：`parity-v54` 唯一 FAIL `quiet-manage-fail`（state 差在
   `faulty` vs `faulty,blocked`）。`Blocked` 是 raid1/raid5 的 `remove_disk` 发现盘上还有
   in-flight 引用时置的中间态，`SET_DISK_FAULTY` 不等它（`md.c:7739-7758` 只做 `md_error`）。
   g147 六轮实测：**上游自己 6 轮里有 5 轮立即样本就是 `faulty,blocked`**，两侧都在 0.1–0.3s 内
   收敛成 `faulty`（settle/kick 样本逐字相同）。处理方式沿用 `inspect-fail`/`manage-fail` 的既有
   惯例：`capture` 之后 `wait_idle` + `snapshot_state quiet-manage-fail-idle`，比较端把该用例列入
   “立即快照只作诊断”的豁免集（mdadm-parity.sh:2776-2782）。

### 24.8 固化位置与回归数据

- 单测：`superblock.rs` 的 revert 族七例（`assemble_update_revert_reshape_*`，含无符号 delta、
  BACKWARDS 仍走普通支、level456 对齐门、NEW_OFFSET 三笔翻）、`create_superblock_leaves_reshape_fields_zero`、
  `backup_super_usable` 的校验和/uuid/old 门链；`detail_sysfs_array_counts_follow_sysfs_read`
  用临时 sysfs 假树验 `nr_disks` 先加后跳与三种计数。本轮全量 264 passed。
- 契约：`cli-compat.sh` 的 `--freeze-reshape` 五模式门 + `revert-reshape` 解析期两例（378-379、387-391）。
- parity：`reshape_setup/reshape_patch/reshape_teardown` 与 S/G/B/读侧/F/I 六族共 24 例
  （`scripts/mdadm-parity.sh:1935-2073`）。
- 轮次：v52 = 568 例 / 498 PASS / 69 FAIL（`new_*` 预置回归）→ v53 = 575 例 / 573 PASS /
  1 FAIL（`incres-detail`，即上面第 2 条）→ v54 = 575 例 / 573 PASS / 1 FAIL（`quiet-manage-fail`，
  即上面第 3 条）→
  **v56 = 575 例 / 574 PASS / 0 FAIL / 1 KNOWN（`grow-shrink`）**，产物
  `.state/parity-v56.txt`、`.state/parity-v56/mdadm-parity/report.md`（v55 启在 harness 定稿
  之前，本轮作废）。全量门禁 `scripts/test-all.sh` 退出码 0（`.state/test-all-v7.log`，最终树复跑
  `.state/test-all-v8.log` 计数相同）：264 core + 6 server 单测、186 项 CLI 契约、4 项错误提示契约、
  45 项 API E2E、前端 6 文件 19 例。
- 效率：同一对构件重测 `.state/bench-v23.csv`（10 场景 × 15 轮 × 2 侧 = 300 样本，`rc!=0`
  为 0），逐场景读数与 v22 的差异均在计时量子里，真实优势仍是 detail 0.55 / monitor 0.65，
  归因见 `docs/perf-comparison.md` 第 3.11 节。
- 原始记录：`.state/g143-{ref,cand}.txt`（15 例 crafted 形状，diff=0）、
  `.state/g144-{ref,cand}[-trace].txt`（残壳 strace 取证）、`.state/g145-{ref,cand}.txt`
  （freeze 消费面 18 例，diff=0）、`.state/g146-{ref,cand}.txt`（incremental 12 步，diff=0）、
  `.state/g147-{ref,cand}.txt`（blocked 窗口六轮对照）、`.state/parity-v5{2,3,4}/**`。

## 25. POLICY 行的 `action=`/`domain=` 两支：一次扫掠、五个读者与浮动 spare（VM g148–g165）

第 13 节关掉的是 `auto=`（`conf_test_metadata()` 的那份 `(metadata, auto)` 清单），本节关掉剩下
两支。上游这一面不依赖 libudev，所以整链都能在 loop 设备上取到真值；g148–g154 取门与文案，
g160–g165 取 `Assemble.c` 的浮动 spare。

### 25.1 扫掠语义：一次 `disk_policy()` 只播一句 `metadata=… unrecognised`

`Incremental.c:171` 每块设备只调一次 `disk_policy()`（`policy.c:424-437`），后者进
`path_policy()`（`policy.c:365-397`）**一轮**遍历 config_rules；`pol_merge()`
（`policy.c:300-311`）的第二个循环只看 `act`/`domain`/`auto` 三个键，`pol_new()`
（`policy.c:43-76`）里的 `static const char *prev` 按**指针**去重，于是：

- 一条规则无论带几个键，它的 `metadata=` 最多归一一次 ⇒ 最多一句 `metadata=9.9 unrecognised - ignoring rule`；
- 规则若三个键全无，第二个循环一次都不进 `pol_new()` ⇒ **不播**（候选原来会播）；
- `prev` 存的只是**上一次调用的那个指针**，所以只能挡住“同一条规则连着问三次”，挡不住“同一台设备被扫两轮”：
  两条同文本规则本身就是两个不同指针（config 逐条 `strdup`），上游一轮扫掠正好 2 句；候选此前对同一台
  设备按 `auto=`/`action=`/`domain=` 各扫一轮，于是变成 4 句（parity-v57 的 `incpol-bad-meta-dup` FAIL）。

修法是新增 `policy_for_rules()`：一轮扫掠同时产出 `auto`/`actions`/`domains` 三份（`DevicePolicy`），
三个 `device_*` 生产函数退化成取其中一份的包装，incremental 站点改成一次
`device_policy_all()`。单测 `policy_sweep_reports_bad_metadata_once_per_rule` /
`policy_sweep_skips_rules_without_entries` 把“一句/规则”和“无键不播”钉在纯函数层。

### 25.2 `action=` 的五个读者

| 上游消费点 | 语义 | 候选站点 |
|---|---|---|
| `Incremental.c:593-604` 启动后的 re-add 循环 | `disk_action_allows(st->ss->name, act_re_add)` 假 ⇒ 不打 `re-added` 那一句 | `execute_readd()` |
| `Incremental.c:440-449` force-spare | `act_force_spare` 假 ⇒ `can only add %s to %s as a spare, and force-spare is not set.` | 同 incremental 站点 |
| `Incremental.c:896-898`（`array_try_spare`） | 先 `act_spare` 再 `act_spare_same_slot`，`st==NULL` 时用 sysfs `text_version` 反推的版本名重问一遍 | `array_try_spare()` |
| `Assemble.c:581-603` | 域门（见 25.6），action 不参与 | `floating_spare_kept()` |
| `Monitor.c:1089`（`check_donor`） | `devid_policy()` 的域集决定是否能动这台阵列 | `choose_spare`/`check_donor` |

`policy_action()` 取的是所有作用域匹配条目里的**最大值**（`policy.c:592-599` 的
`pol_find` + `pol_sort` 语义），`policy_action_allows()` 再比 `want`；作用域一条有两条没时，
无 metadata 的那条对所有版本生效（`policy_action_scoped()`）。上游后面的 `pol_sort()`+`pol_dedup()`
在 action 支上只影响重复条目、不改最大值，候选不建模。

### 25.3 `domain=`：排序主序是 value，不是 metadata

`domain_test()` 靠两边都是升序来单向推进游标，而 `pol_sort()`（`policy.c:101-160`）的主序是
`strcmp(value)`，只有 value 完全相同才比 metadata 指针。这一点在 g152 Q4 里实测过（把两条规则
的域写成 `B` 与 `A`、metadata 一个 `1.2` 一个空，命中顺序跟着 value 走）。候选
`sort_policy_domains()` 用 `policy_domain_metadata_rank()` 的 superlist 下标代替字符串地址做
次级键——只在 value 相同时参与，而重复值在 `domain_test()` 里无论先后都是同一判定。

另两支：`PART-POLICY` 行走 `pol_merge_part()`（`policy.c:313-353`），域名要拼成
`<domain>-<partname>`（`path_part_split()`）；`policy.c:386-393` 在**只看第一个 by-path 裸名**
的前提下注入 IMSM 控制器域（`disk_controller_domain()`/`imsm_hba_domain()`，读
`/sys/block/<dev>/device/vendor` 一类属性）。注入这条很关键：它决定了 `pol_find(pol_domain)`
是否非空，也就是 `try_spare` 到底静默返回还是走到“not in a compatible domain”（g154 A1/A2/A3）。
`domain=A,B` 不拆逗号——整串当一个域名（g152 Q1、parity `inodom-comma`）。

### 25.4 `array_try_spare` 的门序（g151/g153/g154 真值）

`Incremental.c:836-1044` 从上到下，两侧实测的落点：

| 门 | 上游输出 | 现场 |
|---|---|---|
| 无 by-path 链接 / 整份配置没有 `path=` 规则 | 静默 rc=1（`pol_find(pol_domain)==NULL` 直接 `return 1`） | g154 A2/A3 |
| `action=` 不含 spare/spare-same-slot | 静默 rc=1 | g153 Q2（`action=repair`） |
| 备盘首 4K 非空 ⇒ `is_bare()` 假 | `<dev> is not bare, so not considering as a spare` | g153 Q1（parity `inodom-notbare`） |
| 容量不够 | `not adding %s to %s as it is too small` | g151 Q1（parity `inodom-toosmall`） |
| 域不合 | `not adding %s to %s as it is not in a compatible domain` | g154 A1（parity `inodom-mismatch`/`inodom-nodomain`） |
| 全过 ⇒ `Manage_subdevs(..., -1, 0, UOPT_UNDEFINED, 0)` | verbose>0 时 `added %s as spare for %s` / `failed to %s as spare for %s`，名字用 `chosen->sys_name` | parity `inodom-match` |

`-e/--metadata` 与阵列实际版本不符那一支（`match_metadata_desc` 门，g151 Q2、g153 Q3、
g154 A5/A6）**不建 parity 用例**：文案先打完，随后 `Incremental.c:193` 的 `free(st)` 与
`mdadm.c:1691-1694` 的 `free_super()+free()` 是同一块内存，上游三次实测都 rc=139（段错误），
候选不复制崩溃，只把这条留在取证记录里。0.90 阵列走 `st==NULL` 的反推支时，域门本身两侧
逐字全等（parity `inodom-90-domain`）。

### 25.5 `--path` 写的饼干（g149 P0/P3）

`Incremental.c:1700-1706` 的 `policy_save_path()` 把目标阵列写成
`/dev/disk/by-path/<link>` 指向的“饼干”，`Incremental.c:1200-1227` 的
`policy_check_path()` 再回来读；`--incremental --fail --path` 的组合下候选必须落在同一个
目标判定上（`cookie_target()` 处理 `target=` 字段，`scan_hex_u32()` 处理 `dev=` 号码）。
非 bare 盘的 spare-same-slot 支要求饼干在场（g149 P3），否则走不到 `act_spare_same_slot`。

### 25.6 浮动 spare：`used=3` 与域门（g160–g165）

`Assemble.c:488-499`：超级块 `set_uuid` 全 0 的盘 `compare_super()` 谁都匹配不上 ⇒
`used=3`，不能定阵（直接 `goto loop`），只能当 spare 收下；`Assemble.c:560-565` 的“收养”块
只在 `auto_assem` 或显式 `--uuid=0000…` 且 `!st->sb` 时才把 `used=3` 提成 `used=1`。
收下之前过 `Assemble.c:581-603` 的域门，两支判定不同：

- `inargv=1`（命令行点名）：`domain_test()!=0` 就留——**没域（-1）与命中（1）都留**，只有
  “有域但不命中”（0）丢；
- `inargv=0`（`--scan`）：必须 `dt==1`，没域也算不命中 ⇒ 丢。

要观测到这一门，盘的 role 必须是 spare：g160 的现场被发行版 udev 的 `mdadm --incremental`
污染，g161/g163 的“备盘”`raid_disk` 其实还在槽位上（`--manage --fail/--remove` 不改盘上超级块的
`dev_number`），`ADD_NEW_DISK` 又按几何不符退 EINVAL。g164 的稳定造法：`md121 = L0+L1` 两盘
raid1，`--manage --add L2` 让 L2 以 `raid_disk=-1` 进阵（内核 `md_update_sb` 会把 -1 写回盘上），
停阵后**只抹 L2 的 set_uuid**；g165 补两个位顺序边角（只给 spare 无成员、spare 排在成员前面）。
候选 `floating_spare_adopted()`/`floating_spare_kept()` 按上述两支判定，parity 落 9 例
（`flo-inargv-{inject,match,nodomain,unknown}`、`flo-scan-{match,nodomain,only-spare}`、
`flo-only-spare`、`flo-spare-first`）。

## 26. manage 侧的号码选择子：`devnm2devid()` 削掉五个字符之后（VM g156–g159）

`array_try_spare` 收尾交给 `Manage_subdevs()` 的 devname 是 `"%d:%d"` 拼的（`Incremental.c:1012`），
而 `Manage.c:1299` 的 `is_remove_safe()` 写的是 `devnm2devid(devname + 5)`——**固定削掉前 5 个字符**
再去 `/sys/block/<尾巴>/dev` 查设备号。于是三种写法行为不同：

| 选择子 | `devname+5` 的尾巴 | `is_remove_safe()` 预检 |
|---|---|---|
| `/dev/loop19` | `loop19` | 查得到，正常判定 |
| `7:21`（号码写法） | 越界（长度不足 5） | `devid=0` ⇒ 预检形同虚设 |
| `/dev/loop19p1` | `loop19p1` | `/sys/block` 下没有该目录 ⇒ 同样 `devid=0` |

后两种情况下 `SET_DISK_FAULTY` 照发；内核 `md.c:7739-7758` 先 `md_error()` 把阵列打成 broken，
再因 `MD_BROKEN` 回 EBUSY，上游于是报 `set device faulty failed for …: …` 且 **rc=2**
（`Manage.c:1671/1729`）。候选的 `devnm2devid_tail()`/`remove_safe_target()`/`remove_safe()` 复刻
这个削法与判定，`dev_open_readable()` 复刻号码写法的开盘（g156 四种号码写法：能不能开、开哪个
节点、文案用哪种拼写）。同一族里 `--fail` 对非块设备/不存在路径的 `stat` 文案与 `md/` 层的单位
换算也在 g157–g159 里钉住，parity 落 `mansel-{fail-num,fail-path,fail-bare,fail-bare-miss,fail-file,fail-stat}`
六组（整盘 loop 的号固定是 `7:N`，分区节点的 `259:*` 会被重新分配、写进文案不稳定，所以这一族
全部用整盘；每组另配 `-idle` 的 settle 样本）。

## 27. 0.90 阵列的加盘：读侧全等、写侧未接（VM g166）

`inodom-90`（0.90 阵列 + 域匹配，门全过，最后该真把盘加进去）在 parity-v57 是 FAIL：上游
`added /dev/loopN as spare for md121` 退 0，候选 `failed to add …` 退 1。g166 两侧同现场取到的
根因**不在 POLICY 链**而在 manage 的超级块采样：`array_base_superblock()` 只走
`Superblock::read`（1.x），0.90 上拿不到样本 ⇒ `RaidError::Validation("阵列没有可用的 1.2 持久超级块")`
⇒ 渲染成 `raidman-mdadm: 参数错误: …` 退 1，盘上一个字节都没写。上游那一路是
`add_to_super0()`+`write_init_super0()`：新盘上写出的 0.90 超级块是 `Version : 0.90.00`、
`Raid Devices/Total Devices : 2`、`Preferred Minor : 121`、`Active 1 / Working 2 / Failed 1 /
Spare 1`、`this 2 7 21 2 spare /dev/loop21`、`disks[] = active sync / faulty removed / spare`。

- 候选的 0.90 **读**侧没问题：对上游写出的那块盘，候选 `--examine` 与上游逐字一致（g166 C 的
  `examine SAME`）。
- 补写侧要动 `add_to_super0` 的 `disks[]` 重建、`avail_size0` 的 4TiB 门、`store_super0` 的
  扇区/偏移选择与 events 语义（`this 2` 那个 `raid_disk=2` 还依赖内核 `GET_DISK_INFO` 的回报），
  属 L 且不在本轮 §5 清单里，因此按纪律登记已知边界 `PARITY-MANAGE-090`：parity 里
  `inodom-90`（incremental 支）与新增的 `manage-add090`（`--manage --add` 直给支）进 known 表当
  哨兵，写侧补齐后两条自己翻绿；域门另由 `inodom-90-domain` 逐字钉住，不随边界放行。

> **本节的“写侧未接”已被第 33 节取代**：0.90 加盘的写侧已按 `add_to_super0()`/`write_init_super0()`
> 落码，`PARITY-MANAGE-090` marker 连同 `inodom-90`/`manage-add090` 两条哨兵用例在 parity-v66
> 一并摘除/翻绿。本节保留 g166 的读侧取证与当初判定工作量所需的行号。

## 28. 集群位图：`write_bitmap1` 逐槽写、`is_bitmap_dirty` 与 `UOPT_NO_BITMAP` 的 resync 推回（VM g171–g173）

本节关掉第 5 节里 “集群（`--homecluster`/`--nodes`）明确拒绝” 的最后一块。上游的 cluster-md
位图布局在 `super1.c:2650-2819`（`locate_bitmap1` + `write_bitmap1`）与 `super0.c:1219-1266`
（`write_bitmap0`）：每个节点槽占 `calc_bitmap_size(bms, boundary)` 字节，槽距按 4096 边界
对齐；0.90 只有一份（无多槽）。候选在 `native.rs` 里实现了等价的 `write_bitmap1`、
`write_bitmap0`、`is_bitmap_dirty`，并接进 `--update=nodes`/`--update=home-cluster`/
`--update=no-bitmap` 与 `--assemble --nodes=N --home-cluster=X` 两条路径。

### 28.1 落码点与上游对应

| 候选函数 | 上游对应 | 职责 |
|---|---|---|
| `write_bitmap1(dev, bms, node_num, nodes, name, boundary)` | `super1.c:2682-2819` | 逐槽写 `calc_bitmap_size` 字节，槽距 stride=`calc_bitmap_size(bms,4096)>>9` 扇区 |
| `write_bitmap0(dev, bms, ...)` | `super0.c:1219-1266` | 单槽写，无 nodes 分支 |
| `is_bitmap_dirty(dev, meta, nodes)` | `bitmap.c:369-430` | 逐槽读位图数据区并数脏位；magic≠BITMAP_MAGIC → return -1 |
| `examine_bitmap` cluster 分支 | `bitmap.c:329-361` | 输出 Cluster nodes/Cluster name/Node Slot |
| `superblock::bms_nodes()`/`bms_cluster_name()` | `bitmap.h:147` @68/@72 | 读侧提取字段用于 `--examine`/`--detail` 的 Cluster Name 行 |
| `UOPT_NO_BITMAP` v5 分支 | `super1.c:1361-1365` | clustered + !dirty → resync_offset=MaxSector |
| 空间门 | `super1.c:2740-2755` | `per_node*nodes > 512*(data-super)-4096` → Warning + ENOMEM |

### 28.2 parity 用例族设计（`clu-*` 20 例）

parity harness 新增 `clu_craft`（按 stride 复制头 + 填数据区到全槽 + 清残留）、
`clu_resync`（钉 resync_offset + 重算校验和）、`clu_snap`（O_DIRECT 逐槽拍 bms 头字段 JSON）。
比较后缀列表加入 `bms`。

| 用例 | 覆盖点 | 确定性说明 |
|---|---|---|
| `clu-x-read`/`clu-x-brief` | `-X`/`-X --brief` 读 clustered bms (nodes=3, ver=5, area=clean) | 停阵后纯磁盘读 |
| `clu-examine`/`clu-detail` | Cluster Name 字段输出 | 同上 |
| `clu-hc-assemble` | `--update=home-cluster --home-cluster=X` 改 ver=4 bms 的 name | 停阵后比 super+bms |
| `clu-nodes4-assemble` | `--update=nodes --nodes=4` 扩容 → 空间门或 EINVAL | rc=1 (两侧一致) |
| `clu-nodes-max` | `--nodes=255` → "max num of nodes can't exceed 254" | rc=1 |
| `clu-nodes-11` | 1.1 上 `--update=nodes` → "cluster md only works with superblock 1.2" | rc=1 |
| `clu-nobitmap-clean` | clean clustered + resync=0 → no-bitmap → resync→MaxSector | save_super 可比较（内核不同步） |
| `clu-nobitmap-dirty` | dirty clustered + resync=0 → no-bitmap → resync 不推 | 不等 save_super（内核 resync 非确定性），只比 output+bms |
| `clu-asm-nodes` | `--assemble --nodes=3 --home-cluster=X` 直接建 clustered | resync=MaxSector 不变 |
| `clu090-*` | 0.90 读侧 + `--update=home-cluster` | 单槽路径 |

### 28.3 取证过程（VM g171/g172/g173）

- **g171**：30 例选项门族（`--homecluster`/`--home-cluster`/`--nodes` 解析、`--update` 取值
  门序）与 V1–V13 复验，两侧逐字全等。
- **g172**：首轮磁盘写侧探针（空间门、S3 resync 支、S4 多槽写、S5 1.1 拒绝）；发现
  `--assume-clean` 的 resync_offset 先天就是 MaxSector → S3 不可观测；`areafill` 越界污染
  slot1 头。
- **g173**：改进版探针：`clu_craft` 按 stride 对齐写每槽、`clu_resync` 钉 resync=0 使
  clean/dirty 可区分。结果：T1 read SAME、T2 clean→MaxSector SAME、T3 dirty snap DIFF
  （仅 resync 差异，确认是内核异步 resync 导致的时序非确定性），T4/T5 SAME。

### 28.4 不可达边角记录

- **`IsBitmapDirty` 返回 -1 的“magic 损坏”支**：`!(-1)` 为 false → 不推 resync。craft 一个
  magic 坏的槽需要越过 `write_bitmap1` 的 assert，不在 parity 可复现范围内。
- **0.90 的 `write_bitmap0` 不区分 nodes**：`super0.c:1219` 直接写一份完整位图，无多槽概念；
  parity 的 `clu090-*` 只验证单槽名改写与读侧输出。
- **真正的多节点挂载/锁**：不在单机 loop 设备可模拟的范围，上游代码路径依赖 DLM/CSM，
  候选只复刻磁盘格式与用户态逻辑。

## 29. `--re-add --update` 家族与 `--prefer` 显示名（VM g174–g176）

本节关掉第 5 节里 “`--update` 只覆盖装配路径” 与 “`--prefer` 未实现” 两处缺口：把 MANAGE 的
`--re-add --update` 三支、以及 `--detail`/`--query`/`--monitor` 的 preferred 设备名选择都按上游
文案、落盘字段与退出码对齐。三块同属 re-add/显示链，合并成一节。

### 29.1 落码点与上游对应

| 能力 | 上游依据 | 候选站点 | 关键语义 |
|---|---|---|---|
| `--prefer=<子串>` 选显示名 | `lib.c:276 map_dev_preferred()`；`mdadm.c:170` 把裸值折成 `/值/` | `native.rs` 的 `map_dev_preferred()` + 纯选择器 | 同 MAJ:MIN 多名字时，落在 `/dev/md/` 下或命中 `/值/` 的进 preferred 桶、其余进 regular 桶，各取最短；preferred 非空优先，否则回落 regular；不给 prefer 时仍偏 `/dev/md/` |
| `--re-add --update=devicesize` | `super1.c:1484-1495 UOPT_DEVICESIZE` | `native.rs` 的 `apply_readd_devicesize()` | 仅 `super_offset < data_offset` 时把 `data_size` 重算为 `device_size - data_offset`（`device_size` 由 `load_super1` 从 `get_dev_size>>9` 填） |
| `--re-add --update=bbl` | `super1.c:1366-1392 UOPT_BBL` | `apply_readd_bbl()` | `bb_offset` 从超级块起点重算（有位图/ppl 从 `bitmap_offset+bm_sectors` 起步）；`sb<data` 支 `while(bb_offset<sb_offset+8+64 && bb_offset+16<=data_offset) bb_offset+=8`，够 8 扇区才落 `bblog_size=8/bblog_offset`；`sb>data` 支落 `bblog_offset=-8`；不改 feature_map |
| `--re-add --update=no-bbl` | `super1.c:1413-1416 UOPT_NO_BBL` | `apply_readd_bbl()` | feature_map 含 BAD_BLOCKS 时只 pr_err “Cannot remove active bbl from …”、字段不动（仍继续 ADD_NEW_DISK）；否则归零 bblog_* |
| `--re-add --update=force-no-bbl` | `super1.c:1417-1427 UOPT_FORCE_NO_BBL` | `apply_readd_bbl()` | 恒清 BAD_BLOCKS 位 + 归零 bblog_shift/size/offset |
| re-add 主链 | `Manage.c` 的 `attempt_re_add()` | `native.rs` 的 `prepare_readd()`/`execute_readd()`/`ReaddPlan{rewrite,note}` | 三支 `update_super1` 一律 rv=0 → `store_super` 必写盘（rewrite=true）；成功走 `re-added {value}`（`Manage.c:683`，不走通用消息渲染）；NO_BBL 撞 active 的 pr_err 经 `ReaddPlan.note` 拼进 Skip/Failed 的 stderr |
| MANAGE `--update` 门 | `mdadm.c:768-786` | `cli.rs` 的 `validate_update()` | MANAGE 只认四值，越界退 2 报 “only 'devicesize', 'bbl', 'no-bbl', and 'force-no-bbl' can be updated with --re-add”；`--update` 配 `--add`/非 re-add 退 1 |

### 29.2 parity 用例族（`prefer-*` + `readd-*`）

| 用例 | 覆盖点 | 确定性说明 |
|---|---|---|
| `prefer-block`/`prefer-disk`/`prefer-nomatch`/`prefer-brief` | `--detail --prefer=X` 的 preferred 桶选名（命中 `/dev/block/`、`/dev/disk/by-diskseq/`，以及 `mapper` 无命中回落 regular） | 同一活动阵列两侧喂，`by-diskseq` 序号折 `<DISKSEQ>` |
| `readd-devicesize` | 盘上 `data_size` 重算（`save_super` 比 super） | `wait_idle` + `-idle.state` 豁免即时态 |
| `readd-bbl` | 无位图时 `bb_off` 16→80、`size=8`、feature_map 不动 | 同上 |
| `readd-nobbl`/`readd-forcenobbl` | 无 active → 归零 / 清位归零 | 同上 |
| `readd-force-active` | `set_super_bblog 0x8 3 8 72` 造 active bbl → force 清位归零 | 同上 |
| `readd-nobbl-active` | 撞 active → pr_err + ADD_NEW_DISK 被内核拒 → rc=1 | 无恢复、events 稳 |
| `readd-*-add`/`-bogus`/`-dup`/`-superminor` | 解析期三道门（`--add` 配 `-U` 退 1、白名单外退 2、重复 `-U` 退 2） | 进模式前，无阵列依赖 |

### 29.3 取证过程（VM g174/g175/g176）

- **g174（prefer）**：7 例 T1 默认 / T2 block / T3 disk / T4 mapper（无命中）/ T5 brief / T6
  `--scan --prefer` / T7 `--scan` 默认（验证无 prefer 也偏 `/dev/md/`），两侧逐字全等。
- **g175（devicesize）**：7 例全 SAME。造法：create 2 盘 raid1 → stop → `set_super_data_size
  loops[0]=1000` 模拟“盘被缩过水” → `--assemble --run --force loops[1]` → `--re-add loops[0]
  --update=devicesize`，盘上 `data_size` 重算回 `device_size - data_offset`。
- **g176（bbl）**：6 例全 SAME（含一例真 internal 位图）。BBL 无位图 `bb_off` 16→80；BBL 1.0
  （`sb>data`）支 `bb_off=-8`；NO_BBL 无 active 归零；NO_BBL 撞 active pr_err+rc1；
  FORCE_NO_BBL 清位归零；internal 位图那例 feat=0x1、`bm_off=8`→`bb_off=80`。

### 29.4 竞态与不可达边角（本轮踩到的两个坑）

- **re-add 后 raid1 rebuild 的异步回写竞态**：re-add 成功触发后台恢复，内核回写超级块会把
  events 从 0 抬到 3/4、feature_map 增 RECOVERY_OFFSET(0x2)，member slot 从 spare→in_sync、
  array_state 从 write-pending→clean 也都是异步。因此：取证脚本与 parity 的 `save_super` 都靠
  `wait_super_events`（events 连续三次稳定）quiesce 后才拍，取到的是收敛值；parity 里 `capture`
  抓到的**即时 `.state` 是竞态的**（parity-v60 首跑时 readd-* 4 例就是这样误判），已按 `grow-`
  同一约定给它们补 `-idle.state` 快照、把 `readd-` 前缀加进比较端的即时态豁免，严格比较改用
  quiesce 后的 `.super`；super 侧比的是 bblog_*/data_size/feature_map 等确定性字段。盘上顶层
  `events` 虽经 quiesce 取到各自收敛值，但 ref / candidate 两次独立重建会落到不同的 safemode
  提交次数（v60 的 `readd-bbl` ref=3、cand=4，`bblog_*`/`feature_map` 仍全等），与第 14.4 节
  “不能拿 Events 绝对值当断言”同源，故按 8.2 第 4 条归一为 `<VOLATILE>`、不参与判定。
- **`set_super_data_size`/`set_super_bblog` 的 O_DIRECT 对齐**：这两个直接改盘上超级块的助手
  必须用**页对齐**缓冲。早期用 `os.pread`/`os.pwrite`（malloc 出的非对齐 bytes）配 `O_DIRECT`
  在全量套件里稳定 `EINVAL`、把 ref 套件打断在 readd-devicesize；改成与 `save_super` 同款的
  `mmap(-1,4096)` + `preadv/pwritev` 后才确定性通过。
- **`--prefer` 命中不了不报错**：`--prefer=mapper` 这类没有任何名字含 `/mapper/`、也没有
  `/dev/md/` 时，回落 regular 最短（`/dev/loopN`）而不是失败——上游如此，候选照搬。
- **loop 上的 EBUSY 绕法**：真机上 re-add 会 `dev_open(O_RDWR)` 被内核持有的成员挡住；用
  `--assemble --run --force <单盘>` 只挂 loops[1]、让 kernel 不持 loops[0]，re-add 才落到
  `update_super`+`store_super` 支。

## 30. `--update=byteorder` 的 argv 顺序依赖与 `--assemble --scan` 的 super-user 门序（VM g177）

本轮以 parity-v60（671 例）为起点重扫上游 `mdadm.c` 的模式派发树与 `cli.rs validate_*` 拒收面，
并把 `--test`、`--export`、`--examine-bitmap`/`--examine-badblocks` 各模式边界、`--update` 全部子值与
`--scan` 组合在 VM 上两侧对拼了一轮矩阵（`.state/vm-g177.sh`）。绝大多数逐字全等；确认的真缺口只有
两支，都是上游 getopt 单遍循环的“处理时刻”语义，与候选“先收集再判定”的两遍式不一致。

### 30.1 `--update=byteorder` × `--metadata`：互斥是 argv 顺序相关的

上游 mdadm.c:757 的 `case 'U'` 里写的是 `if (…== UOPT_BYTEORDER && c.metadata)`，而 `c.metadata` 只在
getopt 单遍循环里 `--metadata`/`-e` 令牌已先于本条 `-U byteorder` 被解析时才置位。于是同一条命令
换个选项顺序，上游结果不同（两侧实测，构件 `79054e12…`）：

| argv | 上游/候选（root） | 上游/候选（非 root） |
|---|---|---|
| `--assemble --metadata=1.2 --update=byteorder /dev/md0` | rc=2 `must not set metadata type with --update=byteorder.` | 同左（parse 早于 super-user 门，uid 一致） |
| `--assemble --update=byteorder --metadata=1.2 /dev/md0` | rc=1 `/dev/md0 not identified in config file.` | rc=1 `must be super-user to perform this action` |

候选原本用 `self.option("--metadata").is_some()` 做互斥判定，是顺序无关的两遍式：第二种顺序会抢在
运行期之前退 2。修法：`cli.rs` 新增 `metadata_precedes_update()`，用 `first_option_index` 比较 argv 中
`--metadata`/`-e` 令牌与本条 `--update`/`-U` 令牌的下标，只在 metadata 严格在前时才报错；`validate_update`
的 byteorder 分支改调该函数。纯 parse 层改动，root/非 root 两条链逐字对齐上游（表里两行均 SAME）。
`--detail`/`--examine`/`--build` 因 misc 模式门与 build 模式门先于 byteorder 判定短路，与顺序无关，未变。

### 30.2 `--assemble --scan`：super-user 门（mdadm.c:1366）先于 scan 门（1458）

`native_dispatch` 把 `--scan` 的四道前置门（`--update`/`--backup_file` 的 “not meaningful with a
--scan assembly”，对应 mdadm.c:1458-1466 + `scan_assemble()` 1712-1720）排在 `command.validate()`
之前（现 `native.rs:764-771`），本是为了抢在候选自己的“暂不支持 `--update`”门前面。但 mdadm.c:1366-1371 的
super-user 门在 1458 之前，而它随 `validate()` 一起被后置了 → 非 root 下 `--assemble --scan --update=name`
会先报 scan 门那一句，上游却是 “must be super-user”（两侧都退 1，仅文案次序颠倒）。root 下
super-user 门是空操作，两侧都是 scan 门那一句 → 全量 parity（root）看不到这支差异，只在全量
跑前的 root/非 root 手工对拼里暴露。

修法：`cli.rs` 新增 `super_user_denied()`（`effective_euid()!=0 && !permits_non_root()`），`native_dispatch`
的 scan 预检门加 `&& !command.super_user_denied()`——非 root 的 `--assemble --scan` 不再进预检，改由
`validate()` 的 super-user 门先报；root 路径逐字节不变（parity 权威门禁无影响）。契约面用
`cli-compat.sh` 的 `expect_gate_case`（非 root 校 “must be super-user”、root 校 scan 门真值）与新增
`expect_status` 钉住；parity 侧 `assemble-byteorder-first`／`assemble-byteorder-meta-first` 两支（root）
把顺序相关的两条链纳入逐字比较，均 PASS。

### 30.3 扫描面未命中的项（登记为“已核、无缺口”）

- `--test`：`--detail`(4)/`--examine`(1)/`--manage`(1)/`--incremental`(2)/create/build/assemble/grow(2) 各模式
  退出码与文案两侧全等（多为既有 `PARITY-MANAGE-TEST`/`PARITY-TEST-EXTENSION` 已闭）。
- `--export`：`--examine`/`--detail`/`--query`/`--incremental` 在各模式下的形状两侧全等；`-X` 与
  `--examine --export` 不是同一条路（前者是 examine-bitmap 模式，退 2），两侧一致。
- `--examine-bitmap`/`--examine-badblocks`：super0 无 badblocks 回调、O_DIRECT 打开、`--scan`/`--brief`
  边界此前已按上游落码，本轮未发现新差异。
- 其余 `--update` 子值与 `--scan` 组合（`name`/`uuid`/`super-minor`/`resync`/`devicesize`/`revert-reshape`/
  `metadata` 配 `--scan`）两侧均为 rc=1 的 “--update not meaningful with a --scan assembly.”，无差异。

## 31. parity-v62 本轮批次：examine-brief O_DIRECT / monitor 三支 / build-verbose / inc-run-scan KNOWN（VM g178）

本批以 parity-v61（673 例）为起点，上一轮盘点报告推荐的 7 项优先级里实际落码 5 项、KNOWN 登记 1 项、下一批推后 1 项（🔍-A 依赖 busy-loop 现场探针与 `create_mddev` 小面，本批不伸）。VM g178 三套探针（`.state/g178-verify-1.txt` 9 项 examine/m1、`.state/g178-m.txt` 15 项 banner/repeat、`.state/g178-b1.txt` 3 项 build）两侧对拼确认了 5 类真实差异，逐项落码 + 单测/契约/parity + 全量重跑归零：673 → **691 例**（+18），KNOWN 3 → 3（新增 `PARITY-UPSTREAM-CRASH` marker 但无例命中，`query-inactive` 的 `PARITY-UPSTREAM-BUG` 也仍无例命中，实际命中的仍是 `grow-shrink`/`inodom-90`/`manage-add090`），构件 `4d7e980c…`。

### 31.1 `--examine --brief <非块设备>` 的 O_DIRECT 打开（`brief-examine-*`，4 例）

上游 `Examine.c:64` 在 devmode=='E' + `--brief` 里走 `dev_open()`，而 `util.c:1086` 无条件加 `O_DIRECT`；字符设备（`/dev/zero`/`/dev/null`）、procfs（`/proc/sys/kernel/hostname`）都会 EINVAL，非 --scan 时 `pr_err("cannot open %s: Invalid argument")` 直接 `return 1`；--scan 时只打印一句、不给失败。候选原本靠 `fs::metadata(path).is_err() && !scanning` 判定，会漏掉“文件存在但 O_DIRECT 打不开”的形态（rc=0 无输出）。

修法：`native.rs::examine_brief()` 将首轮 `fs::metadata` 替换为 `OpenOptions::new().read(true).custom_flags(libc::O_DIRECT).open(path)`，失败 `if !scanning` 就返 `RaidError::Command { code: 1, stderr: "mdadm: cannot open {}: {}", os_error_text(EINVAL) }`；后续 Superblock 读取复用同一 fd 走 `read_optional_from_direct_file(&file)`，不二次 syscall。单测 `examine_brief_rejects_char_device_like_upstream` 钉住 /dev/zero 非-scan rc=1 / scan rc=0 两支。parity `brief-examine-char`（/dev/zero）、`brief-examine-null`（/dev/null）、`brief-examine-proc`（/proc/sys/kernel/hostname）、`brief-examine-scan-char`（--scan 下 --brief）四例全量 PASS，VM 逐字节一致。

### 31.2 `--monitor` 启动 banner 三行（`monitor-banner-*`，3 例）

上游 Ubuntu 4.3-1ubuntu2.1 在 `Monitor.c` 额外打一段 banner：`verbose>0 || quiet>0` 时 stderr 播三行：
```
mdadm: Monitor is started with delay <N>s
mdadm: Monitor using email address <mail or "root">
mdadm: Monitor using program <prog>
```
缺省 email Ubuntu 补丁填 `"root"`（源码 tag 的空串不同）；program 行仅当传了 `--program`/`--alert` 才播。候选原本完全无 banner，--daemonise 之前没打、之后 fd 2 detach 也打不上。

修法：`native.rs::monitor()` 在 `let reporter = MonitorReporter::new(...)` 之前 clone `banner_mail`/`banner_program`，`flush_pending_notes()` 之后插一段 `if verbosity(command) > 0 || command.is_flag("--quiet") { eprint!(...) }`。VM g178-m 对拼 `--monitor --scan --oneshot`、`--monitor -q --scan --oneshot`、`--monitor --scan --oneshot --mail=a@b --program=/bin/true` 三种形态下 banner 行逐字节一致。parity `monitor-banner-verbose`、`monitor-banner-quiet`、`monitor-banner-program-mail` 三例 PASS。

### 31.3 `--monitor --increment=<非 1..99 整数>` 门（`monitor-increment-*`，4 例）

上游 `mdadm.c:1573-1582` 的 `sscanf(optarg, "%d", &increment)` 与后续 `(increment < 1 || increment > 99)` 拒收四种形态：非数字、负数、0、≥ 100，均退 2 报 `please specify positive integer between 1 and 99 as rebuild increments.`。候选老实现 `monitor_number() -> Option<u32>` 把非法字串归为 `None`，默默回退默认值，`--increment=abc`/`--increment=-1` 两侧都不报错。

修法：`native.rs::monitor_number()` 返回类型改为 `Option<i64>`，`i64::MIN` 作为“给了值但非合法”的哨兵；`monitor()` 里 delay/increment 分支加 `as u32` 与 `<= u32::MAX as i64` 转换，让 `(1..=99).contains(&value)` 自然拒绝 abc/-1/0/100 全四种形态。`check_autorebuild_sharer` 原本复用 `monitor_number` 解析 pid-file，改回 inline `.parse::<u32>().ok().filter(|pid| *pid > 0)` 保留原“Cannot read pid”错误语义（pid=0 依旧当非法）。单测 `monitor_number_maps_non_numeric_to_sentinel` 9 断言覆盖 i64::MIN 语义。cli-compat 新增 4 例覆盖 --increment=0/100/abc/-1 均 rc=2。parity `monitor-increment-zero/abc/neg/hundred` 四例 PASS。

### 31.4 `--monitor` 重复赋值 program/mail/delay/pid-file ignored 告警（`monitor-repeat-*`，4 例）

上游 `mdadm.c` 主 switch 的 `case 'p'/'m'/'d'/'i'` 只在首次给值时落，后续 `pr_err("mdadm: only specify one alter program/mailaddress/delay/pid file. <new> ignored.\n")` 保留原值。上一轮盘点报告里写的文案（`Warning ... is ignored, already set to Y`）不准，VM g178-m 探针确认实际文案为 `only specify ... <new> ignored.`。候选原本 `options` 是 `Vec<String>` 直接 append，`option()`/`opt_last()` 会拿最后一个，与上游取首值相反。

修法：`cli.rs::MdCommand::parse()` 在 `let mut command = Self { ... }` 之前对 `--program/--mail/--delay/--pid-file` 四个 key 做去重截断（`values.split_off(1)`）+ `note_parse(template.replace("{value}", &extra))`，利用已有 `PARSE_NOTES`/`note_parse`/`take_parse_notes` 三段机制把首值保留、后续值走 parse 期告警。单测 `monitor_repeated_program_mail_delay_pidfile_keeps_first_and_notes_rest` 验证首值生效 + 4 类 ignored 文案。cli-compat 新增 4 例分别覆盖 program/mail/delay/pid-file。parity `monitor-repeat-program/mail/delay/pid-file` 四例 PASS，stderr 逐字节一致。

### 31.5 `--build -v` 不再多打 `size set to`（`build-verbose`，1 例）

上游 `size set to {value}K` 只在 `Create.c` 的 verbose>0 分支打，`Build.c` 分支不共享。候选 create 里的 `if verbosity(command) > 0 && value > 0 { warnings.push("mdadm: size set to ...") }` 未区分模式，--build 也会打，与上游多一行。

修法：`native.rs::create()`（候选 create/build 共用入口）加 `persistent = command.mode == Some(Mode::Create)` 条件，只在 Create 模式下才 push `size set to`。🔍-B1 另一半（少打 `Fail to create mdX ... fallback to creation via node.`）依赖 sysfs `new_array` 与 `create_mddev` 内部路径，本批不伸、归入 §5 已知缺口。

### 31.6 `--incremental --run --scan` 上游段错误的 KNOWN 登记（`inc-run-scan-known`，1 例）

上游 mdadm 4.3 处理 `--incremental --run --scan` 时段错误退出 139（`Incremental-Asssemble.c` 重建假定 clean 路径解引用未初始化 `mdstat`，g178 VM 证据见 `.state/g178-verify-1.txt`）。候选什么都不打印、退 0，有意不复制崩溃。

修法：`scripts/mdadm-parity.sh` KNOWN 表新增 `'inc-run-scan-known': 'PARITY-UPSTREAM-CRASH'`，README marker 表双向校验通过；`inc-run-scan-known` 参与逐轮比较但不算 FAIL，只断言候选退 0 / 上游退 139 的差异仍停在 KNOWN 边界。

### 31.7 已核无缺口（登记为“已扫、无差异”）

- 5 模式扫一遍：`--assemble`/`--grow`/`--manage`/`--misc`/`--query`/`--incremental` 的 g178 探针未发现新差异；`AUTODETECT` 与候选语义等价；`MemberUpdate::Gap` 分支未新增覆盖需求。
- 🔍-A（`--create -v --force <busy>` 的 fallback to creation via node）：M-L 现场依赖 busy 盘的 `Examine_super` 失败链、`create_mddev` 与 sysfs `new_array` 接口小面；本批不伸，登记 §5 已知缺口，下一批专项处理。

## 32. `mdadm.conf` 的 `SYSFS` 行：解析侧逐字复刻、消费侧挂在 start_array（本轮）

`config.c:904-916` 的 keywords 表里，`SYSFS` 是唯一一个“行函数自己报错、但候选既不解析也不消费”的配置项：
`MAILADDR`/`MAILFROM`/`PROGRAM`/`HOMEHOST`/`HOMECLUSTER`/`MONITORDELAY` 那几支（`config.c:762-836`/`864-870`/`912-915`）
确实一句 `pr_err` 都没有，静默丢弃是上游本相；而 SYSFS 交给 `sysfsline()`，一个函数带六条 `pr_err`。所以本轮
收口之前，写了 `SYSFS` 的机器上候选既不出告警也不改内核属性，属于“看起来像兼容、实际两个方向都缺”。

### 32.1 解析侧：`sysfsline()` 的六条告警与两份头插（`sysfs.c:1041-1101`）

逐条实测（`mdadm --assemble -c <conf> /dev/md/nosuch /dev/null`，告警都排在 “must be super-user” 之前，非 root 也可见）：

| 形态 | 上游行为 | 候选复刻 |
|---|---|---|
| `name=<值>` | 必须 `strncmp(devname, DEV_MD_DIR, DEV_MD_DIR_LEN)`，即 `/dev/md/` 开头（`mdadm.h:115-116`）；否则 `mdadm: %s is an invalid name for an md device - ignored.`（`sysfs.c:1047-1057`） | `DEV_MD_DIR` 前缀判定，同一句文案；`NAME=` 大小写无关（`strncasecmp`） |
| 第二个 `name=` | 只报新值、不覆盖旧值：`mdadm: Only give one device per SYSFS line: %s`（`sysfs.c:1049-1052`） | 同 |
| `uuid=<值>` | `parse_uuid()` 且非全零才置 `uuid_set`（`sysfs.c:1060-1070`），否则 `mdadm: Invalid uuid: %s`；已 set 之后的第二个只报错不再解值（连 `zz` 都照打） | `sysfs_rule_uuid_words()` 复用 `parse_uuid` + 全零归 `None`；两支文案同 |
| `attr=value` | 无等号或值为空 → `mdadm: Cannot parse "%s" - ignoring.`（`sysfs.c:1074-1079`）；值取等号后全部、属性名取等号前 | `split_once('=')` + 非空判定，同 |
| 行内属性顺序 | `prop->next = sr->entry; sr->entry = prop;` 头插（`sysfs.c:1087-1088`）→ 遍历序是词序倒序 | `rule.entries.reverse()` |
| 整行顺序 | `sr->next = sysfs_rules; sysfs_rules = sr;` 头插（`sysfs.c:1099-1100`）→ 文件倒序 | `notes.sysfs.reverse()` |
| 无身份的行 | 既没 `name=` 又没有效 `uuid=` → 整行作废 `mdadm: Device name not found in sysfs config entry - ignoring.`（`sysfs.c:1093-1098`） | 同，且不进规则表 |

关键字只认 `SYS` 前缀（`config.c:910-911` 与其余关键字同样用 `strlen(keyword)` 比），所以 `SYSX foo` 落到
“unrecognised” 那一支而不是 SYSFS；`sysfs uuid=aa` 这种小写关键字 + 非法 uuid 的组合则出 `Invalid uuid` +
整行作废。20 份配置（`.state/sysfs-parity.sh`，覆盖上表每一支加上空值、多等号、带引号含空格的值、`SYSFS` 光杆
行）与本机 mdadm 4.5 逐字节对拼全部 SAME。

### 32.2 消费侧只有一处可达（`Assemble.c:1212`）

`sysfs_rules_apply()` 在上游有四个调用点：`Assemble.c:1130`/`1212`/`2219` 与 `Incremental.c:482`。前三者里
1130 与 2219 都在 container/external 分支（`Assemble.c:2219` 属 `assemble_container_content`），`Incremental.c:482`
同理在容器路径上——候选不支持 external 元数据，这三条永远不可达。唯一能走到的是 `start_array()` 里
`rv = ioctl(mdfd, RUN_ARRAY, NULL)` 成功、`reopen_mddev(mdfd)` 丢掉 O_EXCL 之后、`“%s has been started with …”` 之前
那一行，所以候选也只在 `assemble_scoped()` 的对应位置挂一次：`reopen_md_array()` 之后 `messages.push(...)`，
排在启动提示与后续的 `re-add`/`stripe_cache_size`/`repair` 之前。`Create.c`/`Build.c`/`Manage.c`/`Grow.c`/
`Monitor.c`/`mdopen.c` 都不调 `sysfs_rules_apply`，候选没有多加挂载点。

`sysfs_rules_apply_check()`（`sysfs.c:951-987`）的三个细节一并落码：两条路径各自 `snprintf` 进
`char[MAX_SYSFS_PATH_LEN]`（`sysfs.c:31` 的 120，判的是“一共会写多长”，超限即失败）；目录串 `/sys/block/<sys_name>/md/`
已带尾斜杠却又按 `"%s/%s"` 拼接，于是属性路径是**双斜杠**（realpath 不吃斜杠个数，主机实测的 4.5 报错文本里就能
看到这个 `md//array_state`）；放行条件是 `strncmp(resolved_dir, resolved_path, strnlen(resolved_dir, PATH_MAX)) == 0`，
即纯字节前缀、不做分量对齐。

### 32.3 端序陷阱：`uuid=` 比的是裸 `memcmp(int[4])`

`sysfs.c:996-1002` 只在没有 `uuid_set` 时才看 `name=`，有 uuid 就 `memcmp(dev->uuid, rules->uuid, sizeof(int[4]))`，
**不走** `same_uuid(..., st->ss->swapuuid)`。两个来源因此在字节序上不对齐：

- `rules->uuid` 来自 `parse_uuid()`（`uuid.c:83-112`）：每组八个十六进制位按数值累积，首字符落最高位，所以
  `int[4]` 的内存镜像是“每组反转一次的文本字节”。
- `content->uuid` 来自 `uuid_from_super1()`（`super1.c:961-968`，磁盘 16 字节原样 memcpy）或 `uuid_from_super0()`
  （`super0.c:397-411`，直接取四个 `set_uuid` 字）；而 super1 的 uuid 打印（`super1.c:345`/`642`/`692`/`859`/`874`）打的
  是磁盘字节序，super0 的打印（`%08x` 逐字）打的是字值。

于是一条可复用的不变式：**能匹配上的 `uuid=` 拼写永远等于内核 `/sys/block/<dev>/md/uuid` 按四个字节一组反序后的
`%08x:%08x:%08x:%08x`**（内核那块内存与 `mdinfo.uuid` 同形）。小端上它在 1.x 恰好等于 `/run/mdadm/map` 行的写法、
不等于 `--examine`；在 0.90 上恰好等于 `--examine`、不等于 `md/uuid`。主机实测（kernel 7.0 / mdadm 4.5，探针
`.state/sysfs-host/probe.sh`、`.state/sysfs-host/probe90.sh`）两支都过：

| 阵列 | `md/uuid`（%pU） | 触发 pr_err 的 `uuid=` | 不触发 |
|---|---|---|---|
| 1.2 raid5 | `d3e304a0-c88e-fda8-c57b-28529005ea93` | `a004e3d3:a8fd8ec8:52287bc5:93ea0590`（map 行，同时实测真把 `stripe_cache_size` 写成 1024） | `d3e304a0:…`（`--examine`/`md/uuid` 原样） |
| 0.90 raid1 | `94856aca-3ea2-b8aa-f04c-c316d72ba737` | `ca6a8594:aab8a23e:16c34cf0:37a72bd7`（= `--examine` 那行） | `94856aca-…`（`md/uuid` 原样） |

候选的 `array_uuid` 对两类元数据恰好都是“`int[4]` 的小端内存镜像”（1.x 取磁盘 16 字节，0.90 由
`Super0::uuid_bytes()` 逐字 `to_le_bytes`），所以消费侧只需一次 `map_superblock_uuid()` 换算，不必按元数据分流。
上游这个怪癖**照搬**，与 `PARITY-UPSTREAM-BUG` 的既有惯例一致：修它等于让候选在真实 mdadm 报错的机器上静默成功。

### 32.4 落码与验证

- `superblock.rs`：导出 `pub const CONF_SYSFS: usize = 11;`（`config.c:910-911` 在 keywords 表里的下标）。
- `native.rs`：`ConfNotes.sysfs: Vec<SysfsRule>` 存头插后的遍历序；`SysfsEntry`/`SysfsRule`/
  `sysfs_word_value()`/`sysfs_rule_uuid_words()`/`conf_sysfsline_notes()` 是解析侧，
  `sysfs_rule_writable()`/`sysfs_rules_apply()`/`apply_sysfs_rules()` 是消费侧；`assemble_scoped()` 在
  `reopen_md_array()` 之后挂钩一次。`conf_load()` 不额外读配置（`create_mddev` 早已 `conf_get_create_info()`）。
- 单测 2 支：`sysfs_config_line_warns_per_word_and_drops_identity_less_lines`（六条文案 + 关键字前缀 +
  大小写 + 留行/废行）、`sysfs_rules_apply_follows_head_inserted_order_and_uuid_precedence`（文件倒序 +
  行内倒序 + uuid 压过 name + `--examine` 拼写在 1.x 上不命中 + 不匹配静默 + 空属性行无输出）。
- 全量回归：`cargo fmt --all --check`、`cargo test --workspace --all-targets`（309 core + 6 server）、
  `scripts/cli-compat.sh`、`scripts/cli-hints.sh` 全绿。
- **写侧已两侧取证**（VM，上游基线 `mdadm - v4.3` / kernel 7.0.0-44；探针 `.state/vm-g179-sysfs.sh` +
  运行器 `.state/g179-run.sh`）：十个用例全 SAME，并已把这族固化进 `scripts/mdadm-parity.sh`
  （`revgroups()`/`sysfs_asm()` + `sysfs-uuid-kern`/`sysfs-uuid-rev`/`sysfs-write`/`sysfs-order`/`sysfs-ro`/
  `sysfs-name-miss`/`sysfs-identity`/`sysfs-parse-warn`）——parity-v64 跑完 **705 例全绿**（11 条 `sysfs*`
  均 PASS，3 KNOWN + 1 PARITY 的既有边界不变）。落盘的两侧样本：

  ```
  mdadm: SYSFS: failed to write '7' to 'nosuchattr'
  mdadm: /dev/md/g179home has been started with 3 drives.
  ```

  即 `pr_err` 确实排在启动提示之前；`name=` 命中命令行那串 mddev、`name=/dev/md/other` 不命中；
  1.2 上 `uuid=<反组>` 命中而 `uuid=<%pU 原样>` 不命中（parity 的 `sysfs-uuid-rev` 出了 `pr_err`、
  `sysfs-uuid-kern` 没有，就是这一对把方向钉住的），0.90 方向相反（VM 实测
  `md/uuid=a85c6c40-97fa-7731-b56f-a33891f70fd8` 不命中、`--examine`/反组 `406c5ca8:3177fa97:38a36fb5:d80ff791`
  命中，与 32.3 的不变式对得上）；`stripe_cache_size=8192` 两侧都真写进了内核（静置快照 8192）；
  两行 × 两词的 `pr_err` 序两侧都是 c、a、b；`array_state=readonly` 两侧都静默（同时确认基线是 4.3）；
  `sysfs-parse-warn` 一份配置里嵌七行各踩一类非法形，十句告警按**文件读取序**逐行打出（头插只作
  用在上文的遍历序上，不影响解析期的报错顺序，32.1 的表格正是这两序分开写的），候选逐字全等。
- 探针首版踩过一个**假绿**坑，记在这里当取证纪律：为了计时跑了 `udevadm control --stop-exec-queue`，
  `--create` 因此打 “timeout waiting for /dev/md/g179home”、节点没建，后续 `--stop` 全部失败，md127 从头
  挂到尾，八个 pair 两侧都是 “/dev/loopNN is busy - skipping” rc=2 —— 看着全 SAME，实际一次都没进
  `start_array`。所以凡拿 `--assemble` 的输出当证据，必须先断言阵列真的起来了（`has been started` 或
  mdstat 非空）才允许算 SAME，否则记 INVALID；`--stop` 之后还要断言 mdstat 干净，不然污染后面所有用例。

### 32.5 顺带暴露（归因修正）：没有残留空壳的机器上，候选的 `--assemble` 会整体失败

主机实测候选 `--assemble /dev/md/<name> <成员盘>` 一律 `mdadm: failed to set array info for …: No such device`，
而上游正常。strace 定位到唯一差异是候选多发了 `ioctl(mdfd, STOP_ARRAY, NULL) = 0`，随后 `SET_ARRAY_INFO`
就 ENODEV：4.3 的 `Assemble.c:1600-1601` 在 `create_mddev()` 拿到 mdfd 后无条件补一次 STOP_ARRAY
（“just incase it was started but has no content”），而 `mdadm-4.5` 的 `Assemble.c` 已删掉这一句（全文只剩
`1908` 那处错误回滚路径的 STOP_ARRAY）。

本轮补做了一次主机/VM 对照（`.state/sysfs-host/shell-probe.sh`），**“kernel 7.0 一律如此”这个初判被 VM 否掉**：

| 环境 | 上游 `--create` + `--stop` 之后 | 手工 `echo md127 > new_array` | 候选 `--assemble` |
|---|---|---|---|
| 主机 kernel 7.0.0-30 / mdadm 4.5 | `/sys/block` 里一个 md 壳都不剩 | 失败（mdadm 自己打 “Fail to create … fallback to creation via node”） | ENODEV |
| VM kernel 7.0.0-44 / 基线 mdadm 4.3 | 空壳长期滞留（`scripts/mdadm-parity.sh:28-31` 记录 udev 约 1 秒重建） | 未测 | 正常，g179 十个用例都真进了 `start_array` |

所以真正的变量不是内核大版本，而是**装配起点上有没有一个活着的 mddev 空壳**：壳在（VM 常态，也是 parity
每轮 `ensure_md_shell` 刻意钉住的形状），STOP_ARRAY 打在一个已经 `clear` 的 mddev 上无害；壳不在、mdfd 是
候选自己 `new_array`/mknod 造出来的，主机这台就把刚造出来的 mddev 连 fd 一起销毁。这也解释了为什么 694 例
套件结构上撞不到这一支——它是“裸机 + stop 即销毁 mddev”这类机器上的真问题。

本轮不动它：候选的目标是 4.3，VM 基线上这一句有据可查、逐轮跑绿（g144 的残壳归因正靠它）。要收这个口子
需要单独回答“在没有残留空壳的机器上怎么装配”——要么按 mddev 是否本次新建来跳过那发 STOP_ARRAY，要么与
g144 的残壳问题、`mddev` 生命周期一并重做。

## 33. 0.90 阵列的加盘写侧：`add_to_super0` 只改三处，其余交给内核（VM g180–g181）

第 27 节把 `PARITY-MANAGE-090` 挂成哨兵时留下的唯一缺口是写侧。本轮把 `Manage_add()` 的 0.90 支整条
落码（`.state/vm-g180-090add.sh` 十六个场景 + `.state/vm-g181-freeze.sh` 六轮冻结核验两侧取证），
`inodom-90` / `manage-add090` 在 parity-v66 从 KNOWN 变成逐字段断言并全绿，marker 摘除。

### 33.1 门序：走哪条写侧由阵列自己声明的版本决定

`super_by_fd()`（`util.c:1200-1262`）在 `vers != -1` 时拼的是 GET_ARRAY_INFO 的 `"%d.%d"`，再交给
supertype 各自的 `match_metadata_desc`（`super0.c:1104-1129` 认 `0`/`0.90`/`0.91`/`0.9`/`0.swap`）。
所以分流看的是**阵列声明的版本**，不是成员盘上试探到的超级块——候选 `array_uses_super0()`
（`native.rs:16230`）只比 `info.major_version == 0`，`manage_add()`（`17143`）第一件事就是这一分流。

| 顺序 | 上游 | 候选 | 取证 |
|---|---|---|---|
| 1 | `Manage.c:710-740`：`dev_open()`（`util.c:1076-1111`，带 `O_DIRECT`）+ `get_dev_size` | `super0_probe()`（`15207`） | g180 A |
| 2 | `Manage.c:717-728`：`super0 && ldsize > 4TiB` 的两行播报，无 `-f` 直接退 | `super0_large_dev_gate()`（`15228`）+ `super0_large_dev_note()`（`15191`） | g180 F / F-force（5 TiB 稀疏盘，第二行随 `force` 切换） |
| 3 | `Manage.c:742-766`：按槽位号升序取第一个“有设备号 + `MD_DISK_SYNC` + `load_super0` 成功”的成员当模板，上限 `max_devs = MD_SB_DISKS`（`super0.c:1073`） | `super0_sample()`（`15112`） | g180 A/B/C；取不到时 `'a'/'S'` 报 `Manage.c:768-777` 那一句（`manage_add0:15455`） |
| 4 | `Manage.c:780-789` + `avail_size0`（`super0.c:1138-1146`，`data_offset == INVALID_SECTORS` 下就是 `MD_NEW_SIZE_SECTORS(devsize)`） | `super0_size_gate()`（`15253`） | g180 E（24 MiB 小盘 → `not large enough to join array`）；非持久阵列没有模板，直接比整盘（`Manage.c:856-865`） |
| 5 | `Manage.c:800-802`：`dv->disposition != 'S'` 才试 `attempt_re_add` | `attempt_re_add0()`（`15545`） | g180 H |
| 6 | `Manage.c:828-855`：`active_disks < raid_disks` 时先拼 `avail[]`（只数 `MD_DISK_SYNC`）交给 `enough()` | `super0_array_failed()`（`15163`） | 文案两行 `… has failed so using --add cannot work and might destroy` |
| 7 | `Manage.c:874-882`：从 `raid_disks` 往上找第一个空槽（GET_DISK_INFO 失败、`major==minor==0`、`state & MD_DISK_REMOVED` 三种都算空） | `super0_slot()`（`15146`） | g180 A/B 的原始 ioctl：空槽上内核回报 `gdi n=3 rc=0 (3, 0, 0, -1, 8)` |
| 8 | `super0.c:839-866` + `super0.c:921-949` → `ADD_NEW_DISK`（`Manage.c:1035`） | `prepare_spare0()`（`15283`）+ `execute_spare0()`（`15392`） | g180 A–P 全 SAME |

`Manage_add()` 从头到尾没给 `disc.raid_disk` 赋过值（`Manage.c:883-889` 只写 major/minor/number/state），
落盘的 `disks[number].raid_disk` 因而是 GET_DISK_INFO 填回来的 `-1`（`0xffffffff`）——候选把 `super0_slot()`
带回的那对 `(number, raid_disk)` 原样用，不“顺手修正”。二十七槽全被占时上游会带着 `j == 27` 去写
`&sb->disks[27]`，那正好是 `this_disk`（3968）的位置、即踩自己一口；候选在这里退 `None` 由调用方报错，
是本轮唯一刻意不跟随的一处（越界踩内存不是语义）。

### 33.2 写侧只改三处：`disks[number]`、`this_disk`、`sb_csum`

`add_to_super0()` 的改动面小到只有三个字段，候选整个写侧就是这一句的直译（`superblock.rs:3412-3417` 的 `for_device()`）：

```rust
pub fn for_device(&self, disk: &Super0Disk) -> Self {
    let mut raw = self.buffer();                       // 样本盘上读回的原始 4096 字节
    let number = (disk.number as usize).min(SUPER0_DISKS - 1);
    let base = SUPER0_DISKS_OFFSET + number * SUPER0_DISK_BYTES;   // 512 + i * 128
    Self::put_disk(&mut raw, base, disk);
    raw.copy_within(base..base + SUPER0_DISK_BYTES, SUPER0_DESCRIPTOR_OFFSET);  // this_disk @ 3968
    Self::from_raw_recomputed(raw)                     // 就地重算 sb_csum @ 152
}
```

- 盘表条目里只留 `(1 << MD_DISK_ACTIVE) | (1 << MD_DISK_SYNC)`（`super0.c:843-852`）：writemostly /
  failfast **不进** 0.90 的盘表，它们只随 `disc.state` 交给内核（1.x 才是靠 devflags 存进超级块的），
  g180 P 的 `--add-spare -W` 实测两侧新盘 state 都是那两位。
- 计数与 events 一律不动：`nr_disks`/`active/working/failed/spare_disks`/`events_lo·hi`（36/136-148/156-160）
  保持样本盘上的旧值，抬它们的是内核 `md_update_sb()`。g181 的 `O_DIRECT` 轮询把这一串钉死了：上游那一轮
  的新盘刚落盘时还是模板的 `nr=1/work=1/spare=0/ev=4`；同一轮的 L0 在 `act` 仍为 `frozen` 时就已从
  `t=0.543` 被抬到 `nr=2/ev=5`、`t=0.591` 抬到 `nr=3/ev=6`（冻住只停恢复，不停写超级块），恢复期间 events
  一路涨到 23，`t=4.308` 变成 `fail=0/spare=1/ev=24`；候选那一轮收敛到同一形状。
- `write_fields()` 刻意不做“整块重建”：它只写建模过的那些字，**不写 `recovery_cp`（172）**，于是
  `cp_events`（164）、`gvalid_words`（168）、`recovery_cp` 与盘表里没建模的后半段原样存活；单测
  `super0_for_device_preserves_the_unmodelled_words` 就是拿一个把这几字填成非零的样本喂进去、再断言
  出来的块只有三处变了。
- `write_to_file()` 即 `store_super0()`（`super0.c:869-919`）：`seek(super_offset * 512)` → 整块 4096
  照读照写 → 位图区 → `sync_all`。落盘偏移与 `--zero-superblock` 擦的是同一处 4 KiB（`super0.c:899`）。

位图链是同一条上的另一半：`with_validated_bitmap()` 复刻 `load_super0()` 的 `super0.c:1075-1101`——
首页 magic 或 uuid 对不上就当这块盘没位图，清掉 `MD_SB_BITMAP_PRESENT` 并重算校验和（于是
`store_super0` 尾随那一页的条件分支也不会走）；`with_copied_bitmap()` 复刻 `add_internal_bitmap0()` 的
`super0.c:1199-1218`：首页放 `bitmap_super`、其后 60 KiB 全 `0xFF`，正是 `write_bitmap(st, fd, NoUpdate)`
（`super0.c:1219-1266`，`1250-1251` 那个“只抹 256 字节再重填 0xFF”的循环）。g180 G 实测新盘
`state=257` + 首页 bitmap_super + 其余 `0xFF`，两侧逐字一致；单测
`super0_bitmap_page_gate_decides_the_copied_payload` 守住这两道门分岔的方向。

### 33.3 re-add 支、不回滚与 `Kill` 覆盖

- **失败不回滚**：`execute_spare0()` 在 `ADD_NEW_DISK` 失败时把已经写下去的超级块留在盘上——上游
  `free_super` 排在 add 之前（`Manage.c:1034`），失败文案是 `Manage.c:1040-1041` 那句带槽位号的
  `add new device failed for %s as %d: %s`；写超级块本身失败则是 `super0.c:946` 的
  `failed to write superblock to %s`（用命令行里的原拼写），两处都只返 1、errno 丢掉。
- **`Kill` 循环**：`write_init_super0` 里 `super0.c:929-932` 的 `while (Kill(di->devname, NULL, 0, -1, 1) == 0)`
  先把盘上任何还认得出的旧超级块抹掉。候选 `kill_recognised_supers()`（`15369`）照搬这个 while；g180 I
  （目标盘带“别的阵列”的 0.90 超级块）与 N（带 1.2 超级块）实测两侧都抹干净后写成同形。
- **`--re-add` 家族**（`Manage.c:642-678`，只有带 `--update`/`-W`/`--failfast` 才落到 `store_super0`）踩到
  三个上游细节，候选都按原样复刻：
  1. `mdadm.c:354-355` 是在**读到设备名那一刻**才把局部的 `writemostly`/`failfast` 赋给 `dv`，所以这些
     标志必须写在设备名之前——第一轮写在后面，`dv` 一直是 `FlagDefault`，盘上一个字节都没变（假 DIFF）。
  2. `mdadm.c:780-785` 只允许 `--re-add` 配 `devicesize`/`bbl`/`no-bbl`/`force-no-bbl`，而这四个在
     `super0.c:518-735` 的 switch 里一个都没实现 ⇒ 必落 `default: rv = -1` ⇒
     `failed to update superblock during re-add`（g180 K/L 两侧同一句）。
  3. `-W` 那一支（`super0.c:729-730`）把 `1 << MD_DISK_WRITEMOSTLY` 写进的是**阵列**的 `state` 而不是
     盘表条目——上游笔误，候选照搬，单测 `super0_readd_writemostly_moves_the_array_state_word` 把它钉住。
  4. g180 M（`--add -W`）证明这两支会串：re-add 写盘在先、失败后落回 spare 支，同一块盘被写两遍。
- 本行还顺手解释了一件旧事：`super0.c:664` 的 `UOPT_RESYNC` 会把 `recovery_cp` 归零，这是
  `--assemble --update=resync` 的路径，与加盘无关；加盘链上 `recovery_cp` 是**存活**的（33.2）。

### 33.4 manage 的冻结核验：只在“确实是本次冻上的”才解冻

`Manage_subdevs()` 在 `Manage.c:1387` 起 `int frozen = 0`，每个成员动作前 `if (!frozen)` 调
`sysfs_freeze_array()`（`1623-1628` / `1691-1695`），出口只在 `frozen > 0` 时写回 `idle`
（`1718-1720` / `1726-1728`）。`sysfs_freeze_array()`（`sysfs.c:896-917`）的返回是三态：

| 情形 | 上游返回 | `frozen` | 出口写回 `idle` |
|---|---:|---:|---|
| 属性不存在（上游注释写 “no sync_action == frozen”，返的却是 1） | 1 | 1 | 是（往不存在的属性写，静默失败） |
| 读不到 `sync_action` | 0 | -1 | 否 |
| 已经是 `frozen` | 0 | -1 | **否**（别人冻的，mdadm 不替别人解冻） |
| `check`/`repair` 正在跑 | -1 | -1 | 否 |
| `idle`/`recover` 且写 `frozen` 成功 | 1 | 1 | 是 |

候选 `sysfs_freeze_array()`（`16736`）逐支对齐，`manage_freeze_once()`（`16757`）保证**一条命令只试冻一次**
（`--add X --add Y` 不会为第二块盘再冻一遍）。g181 是拿脚本先 `echo frozen > sync_action` 去打“已经是
frozen”那一支的：六轮（两侧各三次）命令结束时 `sync_action` 全部还是 `frozen`，两侧都没替别人解冻，
`--add` 的 `added /dev/loop21` / `added /dev/loop22` 与 rc=0 逐字相同。parity 侧由
`manage-add090-idle` 的 `.state` 快照顺手钉住收尾（`inodom-90-idle` 同理）。

### 33.5 三个测量坑（这轮真的错过一次）

1. **缓冲读拿到的是旧页**。mdadm 写 0.90 超级块走的是 `O_DIRECT`，内核 `md_update_sb()` 又是自己分配的
   page 直接 `submit_bio`，两边都不填页缓存；探针用缓冲读时，两侧看到的“新旧”全凭那一轮页缓存里残留的是
   什么。首轮 `.state/g180/` 因此报了一个假 DIFF（loop22 上游那份停在 `nr=1/ev=3/disks[2]` 空，候选那份已
   是 `nr=2/ev=4/disks[2]=(2,7,21,2,0)`）；把 `.state/g180-tools.py:91-96` 换成 `O_DIRECT`（与上游
   `dev_open` 同一读法）重跑，A–P 立刻全 SAME、BAD=0。
   `scripts/mdadm-parity.sh` 的 `save_super0()` 也照同一要求实现（页对齐缓冲用匿名 mmap，tmpfs 那类不支持
   `O_DIRECT` 的后备才退回缓冲读）。
2. **归一化不能抹 uuid**。探针的 `norm()` 只抹 `ctime`/`utime`/`sb_csum`/`events_lo`/`events_hi`；阵列 uuid
   已由 `--create --uuid=` 钉住，再抹一次就是自我粉饰。
3. **模板的“新旧”取决于抢拍子，不是两侧的行为差**。连加两块盘时，第二次采样读到的 `/dev/loop19` 有可能
   已被内核抬过：首轮 REPS=2 抓到上游那份是 `nr=1/ev=4` + `disks[2]` 空、候选那份是
   `nr=2/work=2/spare=1/ev=5` + `disks[2]=(2,7,21,2,0)`；复跑加 trace 后看清两侧挑的**是同一块盘**
   （`[g181] pick "/dev/loop19"` 两次都命中槽位 0），差别只在第二次采样赶在内核重写之前还是之后。
   所以 g180 D 只断言收敛态。两侧收敛后的盘表逐字相同：三行 `0 7 19 0 active sync` /
   `1 7 22 1 active sync` / `2 7 21 2 spare`、`this` 各指自身（`--add /dev/loop21 --add /dev/loop22` 之后，
   后加的那块反而被内核填进了空出来的 role 1）、Events 24、Active 2/Working 3/Failed 0/Spare 1，mdstat 同为
   `md121 : active raid1 loop22[1] loop21[2](S) loop19[0]`；差别只剩 `ctime`/`utime`/`sb_csum`/`events_lo`。
   parity 也只在 `wait_idle` 之后 `save_super0`，且加盘用例只加一块。

### 33.6 门禁与产物

- 本批新增 6 条单测：`native.rs` 的 `super0_free_role_skips_removed_and_out_of_range_roles` /
  `super0_large_dev_note_switches_the_second_line_on_force` / `super0_array_uuid_words_fold_below_minor_90`，
  `superblock.rs` 的 `super0_for_device_preserves_the_unmodelled_words` /
  `super0_bitmap_page_gate_decides_the_copied_payload` / `super0_readd_writemostly_moves_the_array_state_word`；
  core 309 → **315**。全量回归：`cargo fmt --all --check`、`cargo test --workspace --all-targets`
  （315 core + 6 server）、`scripts/cli-compat.sh`、`scripts/cli-hints.sh` 全绿。
- VM 取证：`.state/vm-g180-090add.sh` 的 A–P 共 16 个场景（含 `F-force`）两侧**全 SAME、BAD=0**；
  `.state/vm-g181-freeze.sh` 六轮冻结核验两侧逐字同形。
- 固化进 `scripts/mdadm-parity.sh`：新 `save_super0()`（`O_DIRECT` 解 4096 字节全布局，含盘表 27 槽、
  `this_disk` 的 `self` 断言与 `sb_csum` 复算，落 JSON 前先做 40×0.2 s 的稳定性轮询取连续三次同指纹）；
  `inodom-90` / `manage-add090` 摘掉 `PARITY-MANAGE-090` marker 并补 `-idle` 快照 + `save_super0`；
  `normalize_super()` 把 0.90 的 `ctime`/`utime` 折成 `<VOLATILE>`；`stopbusy-*` 三支把
  `array_state=active|clean` 折成 `<running>`（写回时刻不是语义）。parity-v65 首轮的 3 FAIL
  （`inodom-90` / `manage-add090` / `stopbusy-manage`）到 **v66 归零**：705 例 = 704 PASS + 1 KNOWN
  （只剩 `grow-shrink`）+ 0 FAIL，产物 `.state/parity-v66.txt` 与
  `.state/parity-v66/mdadm-parity/report.md`。

## 34. `--detail-platform` 在无 IMSM 固件主机上的退化面（VM g186 P1）

需逐字对齐的是上游 `Detail.c` 那个平台能力入口。先记一个命名事实：**4.3 里已经没有
`platform_scan()`**，它改名成 `Detail_Platform(struct superswitch *ss, int scan, int verbose,
int export, char *controller_path)`（`Detail.c:823-867`，按 VM 上那份 Ubuntu 4.3-1ubuntu2.1 的行号；
kernel.org tag 同一函数在 877-921），全仓唯一调用点是 `mdadm.c:1542-1545`。候选此前只在
这个入口上抛一句中文缺口，本轮把派发链整段转写进
`crates/core/src/native.rs::detail_platform()`（`native.rs:18586`），并把它跑成两侧逐字全等。

### 34.1 派发链上四个反直觉的点

1. **`--scan` 不是“要不要扫设备”，而是“要不要迭代元数据类型”**，且它只在没给 `-e` 时被强制
   为真：`mdadm.c:1543` 传的是 `ss ? c.scan : 1`。所以裸 `--detail-platform` 一定走
   `Detail.c:847-866` 的 superlist 循环，`Detail.c:839-842` 那句
   `specify a metadata type or --scan` 从本入口不可达。
2. **`--scan` 会把 `-e` 那一次的退码丢掉**：`Detail.c:847` 先 `err = 0` 再把每个类型的返回值
   `err |=` 回来。于是 `-e imsm --scan -v` 在 imsm 返 2 的情况下**退 0**（其余五型没有
   `detail_platform`，只打印不记分），而 `-e ddf --scan -v` 反而把 imsm 的 2 折回来退 2。
3. **`-e` 那个类型自己也会被枚举跳过一次**：`Detail.c:850-851` 的 `if (meta == ss) continue`
   让 `-e ddf --scan -v` 的第一行是 `ddf metadata is platform independent`、随后五行里没有
   ddf 却有 imsm。
4. **退码与 verbose 是两套门**：`-e ddf`（无 `-v`）退 1 且**零输出**——`err` 保持
   `Detail.c:829` 的初值 1，两句 `pr_err` 都在 `verbose > 0` 里；裸 `--detail-platform` 退 2 也
   零输出；`-q -v` 把 `c.verbose` 折回 0，同样一个字都不打。上游唯一不受 verbose 影响的是
   `super-intel.c:2799-2803` 的 `imsm capabilities not found for controller: …`。

被打印的是 `superswitch->name`（`Detail.c:837-838/854-855`），不是 `--metadata` 的原样拼写：
`0/0.90/0.91/1.2/default` 归 `0.90`/`1.x`，而 `-e container`/`-e any`/`-e n` 在解析期就被
`mdadm.c:401-403` 拒成 `unrecognised metadata identifier: container`（退 2）。候选用
`supertype_name()`（`native.rs:18469`）与 `SUPERLIST`（`native.rs:18487`，顺序按 4.3 的
`struct superswitch *superlist[]`：0.90/1.x/ddf/imsm/mbr/gpt）钉这两点。

### 34.2 无固件那一条分支的判定条件

`detail_platform_imsm()`（`super-intel.c:2753-2871`）在 `enumerate_only == 0` 时先
`find_intel_devices()`；为空就打 `no active Intel(R) RAID controller found.`（要 `verbose > 0`，
`super-intel.c:2788-2792`）并返 2。`--export` 改道 `export_detail_platform_imsm()`
（`super-intel.c:2873-2910`），同一条件下打的是
`IMSM_DETAIL_PLATFORM_ERROR=NO_INTEL_DEVICES`。控制器操作数是 `mdadm.c:337-341` 收的第一个
裸设备名（第二个报 `controller may only be specified once. %s ignored`），传成
`controller_path`：不匹配的那台整台被 `compare_paths()` 跳过（`super-intel.c:2796-2798`），
全跳完才落 `no active Intel(R) RAID controller found under %s`（`super-intel.c:2809-2813`，退 1）。

上游判断“这台机器算不算没有 IMSM 平台”用的是 `check_no_platform()`（`super-intel.c:643-675`）：
只有环境变量 `IMSM_NO_PLATFORM` 或 cmdline 里出现 `mdadm.imsm.test=1` 才返 1，**没有 Intel
控制器并不让它返 1**。候选侧的替身是 `intel_controllers()`（`native.rs:18381`）+
`imsm_orom_present()`（`native.rs:18455`，在 `/sys/bus/pci/devices/*/optionrom` 里按 4 字节取
“$VER”，替掉 `probe_roms.c` 的 `mmap(/dev/mem, 0xc0000..0xf0000)` ISA 阴影扫描，见 7.3）。
真有能力时上游要跑 `print_imsm_capability()` + ahci 端口枚举，候选仍报缺口
（`原生后端暂不支持 --detail-platform 的 IMSM 能力展示`），因此可判定的返值恒为退化那一支。

### 34.3 取证与固化

- 探针：`.state/vm-g186-platform.sh` 的 97 条 = 裸命令 × `-v/-vv/-q/-q -v/--scan/--export` 组合
  （12）+ 14 种 `-e` 拼写 × 5 形态（70）+ 控制器操作数 6 例 + `-X/-D/--detail
  --detail-platform/--brief/--force/--test/--scan --brief` 混混 7 例；驱动
  `.state/vm-g186-drive.sh` 的 p1 段。
- 产物：`.state/g186/p1-up.txt` 与 `.state/g186/p1-ca.txt` 各 629 行、97 个 `### ` 段，**两份
  md5 相同**（`bf645052045240394ef70a9053c2cf38`）、`diff` 为空；`.state/g186/p1-analysis.txt`
  记 `SUMMARY: same=97 diff=0 total=97`。
- 契约：`scripts/cli-compat.sh` 新增 `--detail-platform` 段 11 例，并补 helper
  `expect_gate_quiet_case()`——“整段静默 + 退出码”这类断言 grep 型 helper 表达不了。非 root
  先撞 `mdadm.c:1366-1371` 的 super-user 门（`--detail-platform` 是 MISC 但 devmode 不是 `'E'`，
  不豁免）；root 分支的 10 条命令已在 VM 内用候选二进制逐条复跑，退码
  2/2/2/2/2/0/1/1/1/2 与 `.state/g186/p1-up.txt` 对应段完全一致。
- 表格收口：7.1 的 `--detail-platform` 一行从“依赖 Intel RST/BIOS RAID，明确拒绝”改成“无固件
  退化面已逐字复刻，仅 IMSM 能力展示仍报缺口”；第 4 节 g6 行的“部分落地”同步。

## 35. 减少 `raid-devices` 的收缩 reshape：上游其实不拒绝，它先改级别（VM g186/g191/g194）

这一节把 `PARITY-GROW-SHRINK` 从“范围外”改成“按上游语义复刻”。结论先说：**上游对
`--grow --raid-devices=<更小>` 从来没有一道“不支持收缩”的门**，它有四支完全不同的行为——
`analyse_change()` 把新形状算出来、`reshape_array()` 先落中间级别、容量门把真会缩数据的
那次拦下、其余交给内核与 monitor 子进程。候选此前只走到“报一句中文缺口”，所以整个
`grow-shrink` 用例族只能挂 KNOWN。本轮把这四支逐个转写进
`crates/core/src/native.rs` 的 reshape 链，并按上游顺序重排了 impose 与容量门的先后。

上游副本：`.state/v43/`（mdadm 4.3 的 27 份源码，`Grow.c` 5238 行；等价单文件副本
`.state/mdadm-4.3-Grow.c` 与它逐字节相同）。下面的行号全部按这份副本实测核对过。

### 35.1 `analyse_change()` 的四张表

`analyse_change()`（`Grow.c:1227`）在 `reshape_array()` 进入任何实际变更之前被调
（`Grow.c:3065/3073`），它把 `reshape` 这个全局量填成“中间形态”而不是最终形态：

| 站点 | 上游行为 | 为什么关键 |
|---|---|---|
| `Grow.c:1258-1281` | chunk 门：只有 `0/4/5/6/10` 允许给 `--chunk`，否则 `chunk size not meaningful for this level` | 它排在级别 switch 之前（VM g136 U4 实测：raid1 `--raid-devices 3 --chunk 128` 只报这一句） |
| `Grow.c:1285-1287` | 级别 `default:` → `No reshape is possibly from level %d to level %d.` | LINEAR 单独一支（`1288-1292`），候选原先自造的“不支持在线塑造”中文门必须删掉 |
| `Grow.c:1470-1476` + `1494` | **raid0 减盘不是拒绝**：`switch (info->new_level)` 的 `case 0:` 把 `re->level` 定成 **4**、`before.layout = 0`、`delta_parity` 不动，`before.data_disks` 取当前 `raid_disks` | 这一支决定了 raid0 收缩的全部可见输出（见 35.4） |
| `Grow.c:1577-1670` | `switch (info->new_level)` 的换算表：`case 0` 1578-1594、`case 4` 1596-1609、`case 5` 1611-1658（`after.layout` 查不到时打 `Please specify new layout`，`1652`）、`case 6` 1660-1667 | raid6→raid5 的 `after.layout` 由这张表换算，是否走“即时迁移”捷径全看它 |
| `Grow.c:1672-1689` | `delta_disks` 与 `delta_parity` 的收支，`parity` 取 `1`（r4/r5）或 `2`（r6） | 后面两道 spare 门的 `need` 全靠它 |
| `Grow.c:1693/1716` | `reshape.new_size`（扇区）= 组件容量 × `after.data_disks`；即时迁移那一支在 1693 用 `before.data_disks` 提前算，两侧同值 | 容量门里那个“建议 array-size”数字的唯一来源 |
| `Grow.c:1696-1702/1704-1709` | `backup_blocks = 0` 的即时迁移捷径：数据盘数、layout、chunk 三者都不变时直接把 `re->level` 置成目标级别 | 对应 `reshape_array()` 里 `Grow.c:3233-3280` 的早退，不建备份文件也不 fork monitor |

### 35.2 `reshape_array()` 的门序（候选复刻的骨架）

```
sysfs_freeze_array            Grow.c:3133
  → spare 门 1                Grow.c:3138-3150   判据 !force && new_level>1 && array.level>1
  → spare 门 2                Grow.c:3152-3161   判据 (new_level > 1 || new_level == 0)
  → 级别先行 impose           Grow.c:3163-3170   `if (reshape.level != array.level)`，其中 3167 把 new_layout 置 UnSet
  → Manage_subdevs            Grow.c:3229
  → backup_blocks == 0 捷径   Grow.c:3233-3280   失败文案 “failed to set raid disks”（3261）
  → 容量门                    Grow.c:3315-3323
  → set_new_data_offset       Grow.c:3347        （2478-2691）
  → started: 3409 → “Need to backup …K” 3423 → wait_reshape 3396/3617
  → 子进程 impose_level       Grow.c:3399/3640
  → out: 3645 / unfreeze 3649 / release: 3652
```

两道 spare 门里 `new_level == 0` 那一支只在门 2 出现，所以 raid0 收缩**过不了门 2** 的形状是
“spare 不够”而不是“级别不支持”；而门 1 因为 `new_level > 1` 不成立直接放行。候选
（`native.rs` 的 spare 段）按同一个判据分两支落码，文案分别是
`Need %d spare%s to create working array, and only have %d.`（`Grow.c:3157-3160`）。

容量门（`Grow.c:3315-3323`）逐字三行：

```
mdadm: this change will reduce the size of the array.
       use --grow --array-size first to truncate array.
       e.g. mdadm --grow /dev/md126 --array-size 98304
```

它前面还有一层级别先行的 `impose_level()`（`Grow.c:2927`），那句
`mdadm: level of %s changed to %s`（`Grow.c:3001-3002`，门槛 `verbose >= 0`）会抢在容量三行
之前出现——这就是为什么候选必须把 impose 段搬到容量门**前面**，否则 stderr 顺序对不上。
`impose_level()` 的 EBUSY 文案在 `Grow.c:2996-2998`。

### 35.3 单位链：那个“建议 array-size”到底怎么算出来

这是上一轮唯一没能从数字反推回去的一环，本轮按源码定死：

| 量 | 上游站点 | 单位 |
|---|---|---|
| 成员容量 | `get_component_size()`（`sysfs.c:433-458`）读 `/sys/block/mdX/md/component_size` 后 `* 2` | 扇区 |
| `s->size` | `Grow.c:2165` `s->size = get_component_size(fd) / 2` | KiB |
| `info.component_size` | `Grow.c:2217` `= s->size * 2` | 扇区 |
| `reshape.new_size` | `Grow.c:1716` `= component_size × after.data_disks` | 扇区 |
| 比较对象 `array_size` | `Grow.c:3316` `get_dev_size()`（`util.c:1370`，**字节**）`/ 512` | 扇区 |
| 打印出来的数字 | `Grow.c:3321` 的 `new_size / 2` | KiB |

候选一侧用 `read_sysfs("component_size") * 2`（`native.rs` 的 `current_component_size`）与
`block_size_sectors()` 取同样的扇区口径，`/ 2` 只用于 printf。harness 建阵统一
`--size=32M`，于是 raid0 4→3 那一例：component_size = 32768 KiB → 65536 扇区 × 3 = 196608
扇区 → 打印 98304，与 `.state/g191/up/p2-up-r0-4-3.txt` 逐字相同。

### 35.4 两个中间形态：raid6→raid5 与 raid0 的“先抬成 raid4”

- **raid6 → raid5**：`Grow.c:1611-1658` 的换算表把 `after.layout` 定成 18（left-asymmetric
  系），而默认建出来的 raid6 在 sysfs 里是 legacy 值 2 → 三门不等 → 走重塑而不是即时
  迁移。于是 `reshape.level` 仍是 6、`reshape.level != array.level` 不成立，`impose_level(5)`
  只能由 monitor 子进程在 `Grow.c:3640` 施加；又因 `manage_fork_fds()`（`util.c:2205-2216`）
  把子进程的 fd 0/1/2 换成 `/dev/null`，那句 level changed 在两侧都**不可见**——
  `r6-4-53nb` 两侧 stderr 均为 0 行正是这个原因，不是漏打。但这一行全等只到输出为止：
  当时候选并没有走 `case 0`，它是不带 `--backup-file` 时自建备份并把 `post_stderr` 关掉，于是
  同一句也不可见；盘上几何的分岔直到 parity-v67 才暴露（见 35.8）。
- **raid0 减盘**：`Grow.c:1470-1476` 把中间形态定成 raid4 → `reshape.level(4) != array.level(0)`
  成立 → `Grow.c:3163-3164` 先 `impose_level(4)`，内核 `raid5` 的 `level_store` 自己把
  `raid_disks` 抬到 `N+1`、`layout` 置 `ALGORITHM_PARITY_N`、按整盘重算容量，然后容量门
  `Grow.c:3315-3323` 才把它拦下。所以上游的可见结果是**四行 stderr + 退 1 + 阵列留在
  raid4**：VM g191 up 侧 `r0-4-3` 真值 `level of /dev/md126 changed to raid4` 打头，随后
  `this change will reduce the size…` 三行（建议值 98304），`backup-exists: no`，post 状态
  raid4 / `raid_disks 5` / `layout 5` / `Used Dev Size 63488` / `Array Size 253952` /
  `State clean, degraded` / Events 1，头尾 4 MiB 校验和未变。这不是“候选自己发明的一次
  写坏”，而是上游语义——收缩失败后阵列确实被抬成了 raid4。

### 35.5 候选落码面

| 站点（按函数名定位） | 复刻内容 |
|---|---|
| `grow_analyse_problem()` | 级别支的可达集合 `0/1/4/5/6/10`，其余按 `Grow.c:1286` 报 “No reshape is possibly …” |
| 非标准布局门 | `Grow.c:2227-2237`：没给 `--layout` 又要重塑、raid6 的 `-6` 布局（≥ 16）时报三行 “has a non-standard layout …” |
| `layout` 查表 | `Grow.c:2277-2290` + `.state/v43/maps.c` 的 `r5layout`/`r6layout`：补齐 `la/ra/ls/rs/default`、16..20、`ddf-*` 别名 |
| `raid0_takeover_shape` / `reshape_level` / `reshape_disks` | 35.4 的中间形态：raid0 收缩定成 level 4、`raid_disks = 数据盘 + 1`；raid6 takeover 定成 level 6、`+2` |
| impose 段（`Grow.c:3163-3164`） | 写在两道 spare 门之后、容量门之前；失败按 `Grow.c:3164-3166 → release: 3652` 补 `unfreeze`；`verbose >= 0` 才打 level changed |
| 容量门（`Grow.c:3315-3323`） | 35.3 的扇区口径；命中即 `unfreeze` + 退 1，备份文件不落盘 |
| `reshape_super()` | `Grow.c:865-872`：非 external 元数据直接 `return 0`，所以盘上 Events 差异属内核记账，比较器把该字段降级为 advisory |

### 35.6 两侧对拼：g194 的 33 例语料（g191 那批的两处假全等已作废）

上一版这里写的是 g191 的 `27 IDENTICAL / 2 DIFF`。那两个数字现在都不能用，坑都在 harness：

1. **`r6-4-090b` / `r6-4-100n` 的 IDENTICAL 是假全等**：驱动表用占位符 `-` 表示“这个选项不给”，
   旧脚本原样传成了 `--layout=-` → 建阵自己就退 2（`mdadm: layout - not understood for raid6.`，
   解析站点 `mdadm.c:544/552/560`），两侧各留 916 字节的废产物（`.state/g191/{up,ca}/p2-*-r6-4-090b.txt`，
   全文只 diff 两处盘上数据 md5）。阵列压根没建起来，grow 那一步没被执行，比较器把 `<MD5>`
   折掉之后自然全等。g194 加了 `opt()` 过滤（`.state/vm-g194-shrink.sh:30`）并把
   `component_size`/`array_size` 记进 tag，0.90 那两支才第一次跑到 grow。
2. **`r6-4-090n` 除了同一个建阵废产物，还叠加了取回损伤**：`.state/g191/ca/` 那一份只剩 14 行，
   `post-*`/`super` 的 tag 全丢，而运行当时 VM 自带的比对是 `.state/g191/g191.log:70` 的
   `=== P2 r6-4-090n diff lines: 8`（`:56` 记 `[ca] r6-4-090n -> 30`，与 up 侧行数相当）。

因此收缩 reshape 的结论一律以 g194 为准。语料：`.state/g194/{up,ca}/` 各 33 份，`all/` 是 66 份
实体文件（不再是符号链接），本地↔VM 双向 md5 全对齐（`.state/g194/up.md5.diff` 与
`ca.md5.diff` 均 0 行）。比较器仍是 `.state/g186-diff.py`（tag 字段级对齐、`@bin` 跳过、
Events 降为 advisory，见 35.5 末行），报告固化在 **`.state/g194/diff.txt`**：

```
-- r6-4-090b: DIFF (9 hard, 8 advisory)
-- r6-4-090n: DIFF (4 hard, 0 advisory)
--- cases=33 divergent=2 advisory=161
```

逐例定性：

- **31 例 IDENTICAL**（`grep -c '^== ' .state/g194/diff.txt` = 31，全表见该文件的 `== ` 行）：
  raid6→raid5 的带备份/无备份两支（`r6-4-53`/`r6-4-53nb`/`r6-5-54`/`r6-5-54nb`/`r6-5-53`）、
  显式 `--layout` 的八支（`r6-4-6`/`-la`/`-pl`/`-pl18`/`-pf`/`-pf6`/`-pf20`/`-ddf`）、
  raid5 收缩的 reduce 门（`r5-5-4`/`r5-5-4nb`/`r5-4-3`）、raid1（`r1-4-3`）、raid4（`r4-5-4`）、
  增盘与不改盘（`r6-4-4`/`r6-4-44`/`r6-5-55`/`r6-5-55f`/`r6-4-auto`/`r6-5-auto`/`r6-5-4n`/`r6-5-4s`）、
  1.0 元数据（`r6-4-100n`）。
- **raid0 组四支已闭合**（`r0-4-3`/`r0-4-3nb`/`r0-4-5`/`r0-5-3`）：这是 g191 里唯一的真缺口——
  候选原先回一句中文“不支持在线塑造 raid0 → raid0”，上游却是 `level of … changed to raid4`
  + reduce 三行 + 阵列留在 raid4/5 盘。按 35.5 的 `raid0_takeover_shape` 落码后逐字全等。
- **剩下两支都是 0.90 元数据**，与收缩本身无关，见 35.7。

上一轮挂在 35.5 里的三个候选修正点（无备份支是否补 level changed、Events 记账、显式
layout 的换算）全部在这批语料里逐字闭合，不再是待验证项。

取证语料本身的完整性也成了必需项：`.state/g191/ca/` 一度混进 29 份 `p2-up-*.txt`，改成
`ssh 'cd /tmp/g186 && tar cf - p2-ca-*.txt' | tar xf -` 全量重取 + 双向 md5 校验，才排掉
`r6-4-pl18`（本地 1504 字节 vs VM 3830 字节，截断）这一类假 DIFF。

### 35.7 残余缺口：0.90 元数据的 reshape 族仍被候选自己的那道门拦着

g194 剩下的两支 DIFF 同源，都不是“收缩不支持”，而是候选对 `major_version == 0` 的阵列一律
不接 grow：

| 用例 | 上游真值（`.state/g194/up/`） | 候选（`.state/g194/ca/`） |
|---|---|---|
| `r6-4-090b`（0.90，raid6 4 盘 → raid5 3 盘，带 `--backup-file`） | rc=0，`mdadm: level of /dev/md126 changed to raid5`，post `raid_disks 3`、mdstat `active raid5 …loop22[3](S)…`、盘上 `Raid Devices : 3`，备份文件收尾被 unlink（`backup-after: no`） | rc=1，`raidman-mdadm: 参数错误: 无持久超级块的阵列暂不支持 grow`，阵列仍是 raid6/4 盘 |
| `r6-4-090n`（同形状，不给 `--backup-file`） | rc=1，两行 `mdadm: /dev/md126: Cannot grow - need backup-file` + `mdadm:  Please provide one with "--backup=..."`（注意第二行项内多一个空格，那是 `Grow.c:3451` 的格式串自带的），阵列形状不变 | 同一句中文门 |

两边的分岔只有一个上游变量：**0.90 移不动 `data_offset`**。真值把 `set_new_data_offset()`
的返回码分岔直接拍了出来（同一形状、同一 harness，只换元数据版本）：

| 站点 | 判据 | 后果 |
|---|---|---|
| `Grow.c:2524-2530` | `info2.space_before == 0 && info2.space_after == 0` → “Metadata doesn't support data_offset changes”（`can_fallback` 时连这句都不打）→ `goto fallback` | 1.x 能前移成员 `data_offset`，0.90 不能 |
| `Grow.c:2691-2692` | `fallback:` 注释就是一句 `/* Just use a backup file */ return 1;` | 0.90 回到“先备份再重塑”的老路 |
| `Grow.c:3345-3349` | `if (!backup_file) switch (set_new_data_offset(...))`：`case 0` 走无备份快路，`case 1` `break` 到 `started:`（3409） | 这就是 1.2 的 `r6-4-53nb` 不给 `--backup-file` 也能退 0、而 `r6-4-090n` 不行的唯一原因 |
| `Grow.c:3444-3459` | `(manage_reshape == NULL \|\| recover_backup == NULL)` 时：无备份且 `after.data_disks <= before.data_disks` → 上表那两行；无备份但是增盘 → `Cannot grow - need a spare or backup-file to backup critical section`（`3453-3456`）；给了备份文件 → `reshape_open_backup_file()` + `d++`（`3458-3464`） | 全 native 元数据都要过这道门：只有 IMSM 注册了这两个钩子（`super-intel-43.c:12992-12993`，DDF/GPT/MBR/super1 都没有） |
| `Grow.c:3579-3582` + `3587-3601` | 非 external 走 `child_monitor()`，成功后按 `make_backup()` 的 `/run/mdadm` 软链找回并 `unlink` 备份文件 | `r6-4-090b` 的 `backup-after: no` 就是这一支 |

候选站点是 `grow()` 里那道 `info.major_version == 0` 的门（`crates/core/src/native.rs`，行号随
改动漂移，按函数名定位）。它拦掉的是 `--size`/`--raid-devices`/`--layout`/`--chunk`/`--level`
整个 reshape 族；`--grow --array-size`（`grow_array_size()`，上游 `mdadm.c:1584` 先无条件施加）
与 `--grow --bitmap`（`grow_bitmap_internal0()`，见 21.1 末与 §33）都排在它前面，已在 0.90 上
落码并进了 parity。

不随本轮一起做的理由，与 §5 那一行原本写的是同一件事：0.90 的超级块不在 1.x 那个头 4KiB，
而在盘尾 64KiB 保留区（parity 的 `save_super0()` 按 `MD_NEW_SIZE_SECTORS` 定位，见 §33），
要把 `reshape_prepare_fdlist` + `reshape_open_backup_file` + 完成时的软链清理在 super0 上做对，
必须同时有“`--backup-file` 打到半截 → `--continue` / `--update=revert-reshape` 恢复”的断电
用例；否则复刻出来的只是可见输出而不是语义。parity 目前没有任何 0.90 grow 用例，这条缺口
也不会被伪造成 PASS。

解除条件：先跑一轮 0.90 专用探针（至少 `--size` 增大、`--raid-devices` 增盘带 spare、6→5 减盘
带/不带 `--backup-file`、`--layout`、`--chunk` 五族两侧真值），按 `Grow.c:2524-2530` 与
`3444-3459` 两条分岔落码：第一支只需把候选那句中文门换成 `Cannot grow - need backup-file`
两行（已有 g194 真值），第二支要真数据搬移，属于关键区备份/回滚语义与断电用例都齐了才
能接的一项。

### 35.8 parity-v67 把 g194 的“假全等”抓了出来：`grow-shrink-nobk` 的盘上几何仍不一致

35.6 那句“g194 的 `r6-4-53nb` 两侧 IDENTICAL”是真的，但它只覆盖了探针比过的 tag。g194 的
`super` tag 只 dump `Magic`/`Raid Devices`/`Array Size`/`Update Time`/`Events`/`Device Role`，
`post-offsets:`（想拿 `--examine` 的 DEV SIZE/Data Offset 那一类行）两侧皆空 —— 也就是说
**收缩后的成员几何从来没进过 g194 的比较集**。parity 的 `save_super` 是逐字段读盘（O_DIRECT
取 super_offset 处 4KiB），于是把这一支抓了出来。parity-v67 全量 747 例 = 746 PASS + 1 FAIL
+ 0 KNOWN，唯一的 FAIL 就是它（`.state/parity-v67.txt:397`：
`FAIL grow-shrink-nobk (mdadm=0, raidman=0) asynchronous immediate state; idle state used; super differs`）：

| 字段（`grow-shrink-nobk` 停阵后，四台成员同值） | 上游 `.state/parity-v67/mdadm-parity/ref/` | 候选 `…/candidate/` |
|---|---|---|
| `data_offset` | 198656 | 4096（= 建阵时值，见 `grow-shrink-nobk-base-create.super`） |
| `data_size` | 325632 | 520192 |
| `new_offset` | 194560 | 0 |
| `reshape_position` | 262144 | 0 |

退码、stdout/stderr（两侧都是空）、`-idle` 快照（level=raid5 / raid_disks=3 / layout=2 /
component_size=65536 / `reshape_direction=forwards` / 三个 in_sync + 一个 spare）逐字相同，
所以比较器只在盘上那四项报差异。即时快照的差异是被容忍的（上游那一刻还在 `sync_action=reshape`，
`reshape_direction=backwards`，候选已经跑完）。

上游那四个数能由 `Grow.c`+`super1.c` 的公式逐位反推闭合。起点是 harness 的
`create_array … raid6 4`（`--metadata 1.2 --size 64M`，loop 256MiB = 524288 扇区），
所以 `super_offset=8`（`super1.c:2044-2048` 的注释与 `2095` 的
`sb_offset = minor_version == 2 ? 8 : 0`：1.2 就是“离盘首 4KiB”）、`data_offset=4096`、
`sb->size=131072`、`bblog_offset=16`/`bblog_size=8`：

| 站点 | 代入本例 | 结果 |
|---|---|---|
| `super1.c:1019-1022` | `level > 0` 时局部 `data_size` 取 `sb->size` 而不是 `sb->data_size` | 131072 |
| `super1.c:1043-1072` | `data_offset(4096) >= super_offset(8)` 走 else 支：`earliest = 8 + (32+4)*2 = 80`（bblog 的 `8+16+8=32` 不超过它） | `space_before = 4096-80 = 4016` |
| `super1.c:1070-1071` | `space_after = misc->device_size - data_size - data_offset`（`misc->device_size` 由 `load_super1` 在 `super1.c:2341-2343` 写入，就是盘扇区数） | `524288-131072-4096 = 389120` |
| `Grow.c:3346-3350` | `delta_disks = reshape.after.data_disks - reshape.before.data_disks = 2-2 = 0`（raid6/4 与 raid5/3 的数据盘数相同） | 进 `set_new_data_offset()` 的 `else` 支 |
| `Grow.c:2600-2611` | `dir` 由 `before > after` 定：`4016 > 389120` 为假 → `dir = 1` → 写 `reshape_direction=backwards` | 与上游即时快照逐字一致（候选那一刻根本没写这一行） |
| `Grow.c:1711-1714` + `1207-1225` | `compute_backup_blocks(524288, 524288, 2, 2)`：新旧条带都是 1024 区块 × 2 数据盘 → LCM = 2048 扇区；`min_offset_change = 2048 / before.data_disks(2)` | `min = 1024` |
| `Grow.c:2612-2633` | `after(389120) >= min(1024)` → 不 `fallback`；`new_data_offset = choose_offset(4096, 4096+389120, 4096+1024, 4096+389120)` | 见下 |
| `Grow.c:2456-2475` | `choice = (lo+hi)/2 = (4096+393216)/2 = 198656`；`198656 = 0x30800` 的置位是 bit 11/16/17，而循环只扫 `bit < 2*1024`（bit 0..10），一个都不命中 | `new_data_offset = 198656` —— 正是上游盘上的 `data_offset` |
| `Grow.c:2658` | 逐盘 `sysfs_set_num(sd, "new_offset", 198656)` | 内核收尾时把差值 `198656-4096 = 194560` 记进 `new_offset`、`data_size` 缩到 `520192-194560 = 325632` |

最后一行要说清楚归属：**这三项盘上写入不是 mdadm 干的**。`super1.c` 里 `sb->data_offset` 只有
两处赋值——`init_super1`（`1683`/`2083`/`2100`）和 revert-reshape 的 delta 回滚（`1572`），
本例 `feature_map=0`（`MD_FEATURE_RESHAPE_ACTIVE`/`NEW_OFFSET` 都没置）说明重塑已正常收尾、
没走 revert；`sync_metadata()` 对非 external 元数据又是空转（`Grow.c:884-893`）。因此落盘的是
内核 reshape 收尾时的 `md_update_sb()`（候选早已在 `--grow --size` 那一支引过它的入口
`md.c:7730`，见 §20 的 g136 T6 取证）。含义很关键：要复刻的不是某句 pr_err，而是**发出同一串
sysfs 写入** —— `reshape_direction` 与逐盘 `new_offset` 只要与上游同值、同时机，同一个内核就会
落下同一份几何。这也是 §5 把这一支的技术原因写成“尚未复刻”而不是“架构上做不了”的依据。

候选站点：`grow()` 的 `backup_path` 在无 `--backup-file` 时直接取
`default_reshape_backup_path(&name)` 并交给 `build_reshape_monitor()`+`start_reshape()`（那里的
注释已自陈“候选没有 new_offset 快路”），而 `start_reshape()` 只在 `after_data < before_data`
时写 `reshape_direction=backwards`，从不写 `new_offset`。raid6/4 → raid5/3 的数据盘数不变
（2→2），所以候选连 `reshape_direction` 都没写，全程走的是 `--backup-file` 那条老路 —— 这也
解释了为什么带 `--backup-file` 的 `grow-shrink` 两侧盘上完全一致（都是 `4096/520192/0/0`）。

### 35.9 `set_new_data_offset()` 快路已落码（parity-v68 已核对：`grow-shrink-nobk` 转 PASS）

35.8 的解除条件已经达成一半：快路的代码按上游写进候选后，parity-v68 里
`grow-shrink-nobk`（raid6/4 → raid5/3，`delta_disks == 0` 支）从 v67 的唯一 FAIL 转为 PASS
（`.state/parity-v68.txt:402`），35.8 表格里那四项盘上几何（`data_offset`/`data_size`/
`new_offset`/`reshape_position`）两侧逐字段一致。同轮新增的 `grow-shrink-nobk-r5` 仍 FAIL，
差异只剩 stderr 里的一个设备名 —— 定位与修复见 35.10。本节只记录能从仓库自身复核的部分
（站点、公式、单测），不预判 VM 结果。

| 候选站点（`crates/core/src/native.rs`，按函数名定位） | 上游对应 | 复刻内容 |
|---|---|---|
| `reshape_choose_offset()` | `Grow.c:2437-2476` | 中点起、`while (bit < 2*1024)` 的 2 幂对齐爬坡；`bigger > max && smaller < min` 先 break，凑不齐时交出的值可以低于 `min`（上游同样如此，进函数前的 `before/after < min` 才是真门） |
| `super1_member_space()` | `super1.c:1019-1081` | `data_size = level <= 0 ? sb->data_size : sb->size`；`data_offset < super_offset` 走 1.0 支（`end` 取 super/bblog/bitmap+ppl 起点的最小值），否则走 1.1/1.2 支（`earliest = super_offset + 72`，位图用**相对** `bitmap_offset` + `calc_bitmap_size(bsb,4096)/512`，ppl 与位图共用那个 `__le32` 且互斥，bblog 用 `super_offset + bblog_offset + bblog_size`）；两项皆 0 时把 `space_after` 置 1 |
| `reshape_set_new_data_offset()` + `NewOffsetOutcome` | `Grow.c:2478-2694` | 两轮循环：第一轮逐盘 `load_super`+`getinfo_super` 取全场最小 `before/after`（`(0,0)` → `Fallback`，开不了盘/读不到超级块 → `Failed`），第二轮按 `delta_disks` 的三支算新偏移、写 `reshape_direction`（只有 `delta==0` 支写）、逐盘写 sysfs `new_offset`，`E2BIG` 先写 `size=0` 重试（备盘 EINVAL 时改 `(component_size+after)/2`），头一台 `ENOENT/E2BIG` 回落备份、其余报 `Cannot set new_offset for <dev>` |
| `grow()` 的快路尝试（容量门之后、备份准备之前） | `Grow.c:3346-3357` | `min = LCM(旧条带, 新条带) / before.data_disks`（`Grow.c:1711-1714` + `1207-1225`，用 `reshape_lcm_backup_blocks()` 而不是 monitor 那个放大值）；命中就把 `backup_path`/`checkpoint_path` 全部清空并记下待回滚的 `(dev-* 目录, 原 offset)` |
| `grow()` 的 mutation 段（impose 之后） | `Grow.c:3362-3381` | 只有 `sync_action=reshape` 一次写入：没有 `suspend_lo/hi`、没有 `sync_min`、没有 monitor、没有备份文件（`sync_metadata()` 对非 external 元数据是空转，`Grow.c:884-893`）。`EINVAL` 时逐盘把 `new_offset` 写回原值 + `reshape_direction=forwards`，然后按 `started:` 的口径打 `Need to backup …K`（`Grow.c:3416-3423`）与 `Cannot grow - need backup-file` 两行（`3446-3451`）；其余 errno 只打 `Failed to initiate reshape!` |
| `ReshapeFinisher` + `spawn_reshape_finisher()` + `run_reshape_finisher()` + `wait_reshape()` | `Grow.c:3382-3400` + `851-863` | 只有中间形态级别与目标级别不同才起子进程；子进程 fd 0/1/2 全部 `/dev/null`（`manage_fork_fds(0)` → `util.c:2210-2216`），等 `sync_action` 不再是 `reshape` 后 `impose_level()`，父子都直接 return 0、不经过 `release:` 的 `unfreeze`（`Grow.c:807-849`：那一刻 `sync_action` 早已不是 `frozen`，那一写本就是空操作） |

候选比上游多出的资格门（上游的进入条件只有 `if (!backup_file)` 一句）：

1. `matches!(info.level, 4|5|6) && matches!(target_level, 4|5|6)` —— raid0/raid1 的改盘数在
   `Grow.c:1470-1476` 会先把中间形态定成 raid4/1，候选只在 g194 里对拼过被容量门拦下的那一支，
   快路命中后的 raid0 takeover 形状没有真值；
2. `addition_plans.is_empty()` —— `--add` 时上游 `set_new_data_offset()` 与 `Manage_add`
   （`Grow.c:3218`）的先后候选没对拼过，而 `sra->devs` 的组成会随加盘变化；
3. `!data_offset_set` 且 `(level_change || shape_change) && !no_restripe_shape` —— `--data-offset`
   在候选只做了语法（`Grow.c:2535-2553` 的 dir 判定与那三句专属报错没复刻）；即时 takeover 与
   raid1 形状变更在 `Grow.c:3229-3280` 的 `backup_blocks == 0` 捷径就返回，根本到不了 3346。

上游返回 1（挪不动）与不满足上面三条时，候选退回既有的“自建备份文件 + monitor”，那一条是
README 已记在案的有意偏差，本轮没改。

与上游的唯一语句顺序差异：`update_cache_size()` 在上游有两个调用点（快路的 `Grow.c:3355`、
`started:` 的 `Grow.c:3468`），候选只在两者共同的上一段里调一次 `ensure_reshape_stripe_cache()`
（`native.rs`，按函数名定位），所以在快路命中时它发生在逐盘 `new_offset` 写入**之前**，而上游
在之后。两者给的参数相同（`Grow.c:3355` 传的 `reshape.backup_blocks` 就是 `compute_backup_blocks()`
的 LCM 值，见 35.8 倒数第四行），盘上与 sysfs 终态不受次序影响；快路命中后的 `data_offset` 几何
由 parity-v68 逐字段比对（见下面新增的两例）。

已能本地复核的部分：6 例新单测把上面三处公式钉在 v67 的盘上真值上
（`reshape_choose_offset(4096, 393216, 5120, 393216) == 198656`、
`super1_member_space(v67 夹具, 524288) == (4016, 389120)`，其余四例覆盖位图/bblog 抬高
`earliest`、`(0,0)→space_after=1` 怪癖、1.0 支的 `end`），
`cargo test --workspace --all-targets` 为 332 + 6 全过。

新增 parity 用例 `grow-shrink-nobk-r5`（`scripts/mdadm-parity.sh`）覆盖 `delta_disks < 0` 那一支：
raid5/5 先 `--grow --array-size 196608` 过 `Grow.c:3315-3323` 的容量门（g194 的 `r5-5-4nb` 证明
不先截容量两侧都只会撞上那道门），再 `--grow --raid-devices 4` 不给 `--backup-file`；此时
`before.data_disks=4`/`after=3` → `delta_disks=-1` → `min = LCM(4096,3072)/4 = 3072` 扇区 →
新 `data_offset = 4096 + 3072 = 7168`，且这一支**不写** `reshape_direction`。这个推导值已被
上游自己的 strace 钉住（35.10 的 g195：两侧都往 `new_offset` 写 `7168`、都拿到 `EINVAL`）。

还没被任何一侧真值钉住的只有 `EINVAL` 回退支：VM 上内核始终接受那一串 `new_offset` 写入，
走不到 `Grow.c:3369-3381`，因此那两句文案只有行号依据（代码注释里已写明并指向本节）。

### 35.10 parity-v68 唯一 FAIL 的定位与修复：`sra->devs` 的 readdir 序与 `map_dev` 的全名（VM g195/g196）

parity-v68 全量 752 例 = 751 PASS + 1 FAIL + 0 KNOWN（`.state/parity-v68.txt:400`：
`FAIL grow-shrink-nobk-r5 (mdadm=1, raidman=1) output format differs`）。那一条的退码两侧同为 1、
sysfs 终态与停阵后的盘上字段逐字相同，只 stderr 差一个设备名（上游 `/dev/loop22`、候选
`loop19`）。光看产物分不出来，所以 g195 用 `strace -e trace=openat,write` 把两侧的 sysfs 写入
序列录下来（探针 `.state/vm-g195-newoffset.sh` → 语料 `.state/g195/{up,ca}/strace.raw`）：

| 观察点 | 上游 | 候选（修复前） |
|---|---|---|
| 写进 `new_offset` 的值 | `write(4, "7168", 4) = -1 EINVAL` | 同值同 errno（`write(5, "7168", 4) = -1 EINVAL`）|
| 第一台被写的成员 | `dev-loop22/new_offset` | `dev-loop19/new_offset` |
| pr_err 的名字形态 | `/dev/loop22` | `loop19` |

值相同 → 35.9 那条 `min = LCM(4096,3072)/4 = 3072`、`4096+3072 = 7168` 的推导被上游逐字证实；
内核为什么拒这个值不在复刻范围（两侧都是 `EINVAL`，mdadm 只把 errno 转成文案）。剩下的两点
都是候选自造：

1. **遍历序**。上游两轮 `for (sd = sra->devs; ...)` 走的是 `sysfs_read(Grow.c:3337-3339)` 在
   `sysfs.c:284-350` 里按 `readdir()` 尾插出来的链表（`*devp = dev; devp = &dev->next;`，无排序），
   g195 上游侧访问五台成员的次序就是 loop22/20/19/23/21。候选 `kernel_members()` 末尾按
   `(raid_disk, number)` 排过序，头一台是 slot 0 的 loop19 → 不仅报错的盘名不同，连
   `sd == sra->devs`（`Grow.c:2677`）那个“头一台才允许回落备份文件”的判定也跟着错。
2. **名字形态**。`Grow.c:2503`/`2560` 的 `dn = map_dev(sd->disk.major, sd->disk.minor, 0)` 就是
   `map_dev_preferred(major, minor, 0, NULL)`（`mdadm.h:867-870`），从 `dev_scan()` 的 /dev 遍历
   结果里挑最短名，带 `/dev/` 前缀；候选原来打的是 `member.path` 的 basename。

修复站点（都在 `crates/core/src/native.rs`，按函数名定位）：
`sysfs_dev_readdir_order()` + `order_members_by_devs()` 在 `reshape_set_new_data_offset()` 开头把
成员重排成 readdir 序（readdir 表里没有的成员保持原有相对序落尾，候选仍要看得见它们才能报
`cannot open component`）；`member_map_dev()` 取代原 `member_device_name()`，`/dev` 遍历结果一个
进程只取一次（对应 `dev_scan()` 的静态 `devlist` 缓存），`dev_open` 与三条 pr_err 共用同一个 dn，
dn 取不到时按上游分别兜 `-unknown-`（`Grow.c:2507`）与 `(null)`。新增三例单测：
`sysfs_dev_readdir_order_keeps_directory_order`、`order_members_by_devs_reorders_to_sysfs_list_head`、
`member_map_dev_prefers_shortest_dev_name`。

g196 复验（探针 `.state/vm-g196-newoffset.sh` → 语料 `.state/g196/`，两侧在同一台 VM 上同形状重跑）：

| 项 | up | ca |
|---|---|---|
| `ls -U /sys/block/md126/md` 的 dev-* 序 | loop22/20/19/23/21 | 同 |
| 首个 `new_offset` 写入目标 | `dev-loop22/new_offset` | `dev-loop22/new_offset` |
| `grow.err` | `mdadm: Cannot set new_offset for /dev/loop22` | 逐字相同 |
| `grow.out`/`post-devs.txt`/`post-array.txt`/`mdstat.txt` | 一致 | 一致 |

readdir 序在两侧一致、也与 g195 一致 —— 它只取决于 dev-* 的名字（kernfs 把子节点按名字哈希
串在 `parent->dir.children` 上），与加盘次序无关，所以这条修复不是“冻住了一次的随机”。
另有一处产物看不到的次序差：上游在写 `sync_action=idle` 之前 pr_err，候选在其后（g195 两份
strace 的行序），stderr 内容与终态都不受影响。本节的两点修复已在 parity-v69 全量回归里得到确认：752 例 = 752 PASS / 0 FAIL / 0 KNOWN（`.state/parity-v69.txt`）——`grow-shrink-nobk-r5`（`.state/parity-v69.txt:400`）转 PASS，其余所有 `grow-*` 例未被打回去。

## 36. external metadata（`imsm`/`gpt`/`mbr`/`ddf`）：把“拒绝”做成逐字可核对的面（VM g185/g190）

项 2 的目标不是支持容器，而是把四个命令链上的拒绝行为从“候选自造说法”改成上游逐字。上一版
§7.1 只有一句“external/container 不在项目范围”，本轮用 98 条探针（四轮收敛）把 create/examine/
assemble/zero-superblock 四条链的退码与文案钉住，顺带把 `-x`/`--spare-devices` 的解析期三门
与 ddf 的裸盘/形状面一起收掉；ddf 的容器形态仍定性为功能缺口而不是拒绝文案。

### 36.1 取证面

- 探针：`.state/vm-g190-external.sh`（round4 版 md5 `7862b97333bf28f8b04c74178d1f4493`），驱动
  `.state/vm-g190-drive.sh`（md5 `807a72a7929c9070b0b37d9c8c06f0c6`）。VM 内 root，
  4 × 64M loop，每行一条输出 `@@@ tag | rc=… | out=… | err=…`（行内换行记作 `~`）。
- 四个取证轮的语料与报告都在盘上，逐轮的 `x-up.txt`/`x-ca.txt`/`diff.txt` 一行不缺（round3
  的 `diff.txt` 是本轮拿同一份语料重跑 `.state/g190-diff.py` 补的，不是重新取证）：

  | 轮次 | 探针数 | IDENTICAL | divergent | 本轮收的部分 |
  |---|---|---|---|---|
  | round1 | 66 | 52 | 14 | 基线：create/examine/blank/zero 四链的首轮对拼 |
  | round2 | 76 | 70 | 6 | `brief`/正向 GPT-MBR 组 + `-e ddf` 的 assemble 负路 |
  | round3 | 88 | 82 | 6 | ddf create 的形状门与逐盘 `container is required` |
  | round4 | 98 | 95 | **3** | `-x` 三门（`sp-*` 9 支 + `create-*-spare` 4 支）、ddf 繁忙盘/`-q`/all-missing |

  逐轮报告：`.state/g190-fetch/round{1,2,3,4}/diff.txt`；round4 即收口结果，也同步拷了一份到
  `.state/g190-fetch/diff.txt`。
- 收口语料：`.state/g190-fetch/x-up.txt`（98 行 98 个 tag，md5 `8151648dc0f383003941b556a2b71b3b`）
  与 `.state/g190-fetch/x-ca.txt`（同行数，md5 `d2c8664510eb0e3b70120a61694b4a83`）。前缀分布：
  create 24、`sp-*` 9、examine 8、blank 8、zero 6、`gpt-real-*` 6、`small-ddf-*` 5、`nop-*` 5、
  brief 5、assemble 3、detail 3、`mbr-brief-*` 3、grow 2、build 2，其余九支单发（add-imsm/
  migrate-imsm/incremental/query-imsm/run-imsm/seed12/seed12b/`ddf-assemble`/sfdisk-label）。
- 两侧构件：up = `/sbin/mdadm`（上游 4.3 只读副本，md5 `3509e45abcfd7b27d330fb3d1f1acf2d`，与
  `/sbin/mdadm.probe` 同一值），ca = 现构件 `target/release/raidman-mdadm`（md5
  `e9648e9f200b2c03f91fc021e032d0c6`，已含 `-x` 三门与本轮之前的 raid0 收缩）。round1 当时跑的
  是 `94a060e6…`（额外含 `Kill.c:68-82` 的 imsm `--force` 支）；round2/3 的构件 id 未单独留档，
  只留了产物本身（`round*/x-ca.txt`）。

### 36.2 create 链：唯一出局点是 `Create.c:662-667`

上游那一发是 `if (st && !st->ss->validate_geometry(st, …, /*subdev=*/NULL, &newsize, …,
c->verbose >= 0)) return 1;`（NULL 在 `Create.c:664`，verbose 实参在 `Create.c:666`），位置
排在所有级别/盘数门之后、逐盘循环 `Create.c:700` 之前——所以候选不需要真块设备就能复刻，
单测直接拿 `--create … -e imsm --level=0 -n 2` 断言。

| 探针（g190 tag） | 上游站点 | 可见输出 | 退码 |
|---|---|---|---|
| `create-imsm` / `create-imsm-1` / `create-eq-imsm` / `nop-create-l0` | `super-intel-43.c:396` 的 `pr_vrb` 宏 + autolayout 支 `7779-7788`（文案在 7786） | `mdadm: superblock must be set for autolayout, aborting` | 1 |
| `create-gpt` / `create-gpt-1` | `super-gpt.c:207` 裸 `pr_err` | `mdadm: gpt metadata cannot be used this way` | 1 |
| `create-mbr` / `create-mbr-1` | `super-mbr.c:193` 裸 `pr_err` | `mdadm: mbr metadata cannot be used this way` | 1 |
| （g190 无此探针）`-q` 那一支 | `pr_vrb` 展开后的 `verbose &&`，形参值 = false | 无 | 1（按 `mdadm.c` 的 CREATE 退码链） |
| `create-bogus` / `create-external` | `mdadm.c:398-404` 整张 superlist 落空 | `mdadm: unrecognised metadata identifier: …` | 2 |
| `create-imsm-ct` / `create-ddf-ct` | `mdadm.c:1476-1480`（先于 autolayout） | `mdadm: no raid-devices specified.` | 1 |
| `build-imsm` / `build-ddf` | `mdadm.c:1185-1192` 的模式门 | `mdadm: :option --metadata not valid in build mode` | 2 |
| `grow-imsm` / `grow-gpt` / `migrate-imsm` / `add-imsm` | 同一张模式门（`mdadm.c:1185-1192`，进 mode 名走 `map_num_s()`） | `mdadm: :option --metadata not valid in grow mode` / `… manage mode` | 2 |
| `create-ddf` | `super-ddf.c:3367-3375`（裸盘）+ `Create.c:804` + `Create.c:897` | 五行（`container is required` 与 `is not suitable` 各两行 + `create aborted`，后者不带句号，`Create.c:897` 而不是 `970`） | 1 |
| `create-ddf-l1-4` / `create-ddf-l5rs` | `super-ddf.c:3321-3333`（`!dev` 只查 `layout_md2ddf()`）→ `super-ddf.c:585` + `:3330` | 两行：`RAID1 layout 0 with 4 disks is unsupported for DDF` + `DDF does not support level 1 /layout 0 arrays with 4 disks`——形状不过时连逐盘循环都进不去 | 1 |
| `create-ddf-q`（同形状 + `-q`） | `super-ddf.c:3328`/`:3371` 外面那层 `if (verbose)`（实参 = `Create.c:666` 传的 `c->verbose >= 0`） | 只剩两句 `is not suitable` + `create aborted`，`unsupported`/`container is required` 都被 verbose 拦住 | 1 |
| `create-ddf-busy` | `super-ddf.c:3383-3387`（O_EXCL 失且 `errno == EBUSY` → `open_container()` 失败） | 每盘两行 `ddf: Cannot use %s: Device or resource busy` + `is not suitable` | 1 |
| `create-ddf-miss` | `Create.c:886` | `mdadm: Subdevs can't be all missing` | 1 |
| `create-imsm-spare` / `create-ddf-spare`（`--level=1 … -x 1`） | `Create.c:592-595`（`st && st->ss->external && s->sparedisks`；只有 imsm（`super-intel-43.c:13022`）与 ddf（`super-ddf.c:5164`）有 `.external = 1`） | `mdadm: This metadata type does not support spare disks at create time`（不带句号） | 1 |
| `create-gpt-spare` / `create-mbr-spare` | 同一支门因 `.external` 不为 1 而直接放行 → 仍出局在 `Create.c:662-667` | `mdadm: gpt\|mbr metadata cannot be used this way`（与不带 `-x` 的 `create-gpt`/`create-mbr` 同形） | 1 |

### 36.3 只读三链：examine / assemble / zero-superblock

imsm 的 `load_super_imsm()`（`super-intel-43.c:5389`）在“盘上没有 IMSM”时最多能打四句，
具体哪几句由两个开关决定：`ignore_hw_compat`（`Examine.c:91` 置 1、`Kill.c:66-67` 置 1、
`Assemble.c:300` 显式写 0）与 `IMSM_NO_PLATFORM`（`check_no_platform()`，`super-intel-43.c:643`，
`lib.c:503-511` 的 `check_env()` 只认 atoi 值等于 1）：

| 开关组合 | 上游站点 | g190 实测行集 |
|---|---|---|
| 默认 + `ignore_hw_compat=1`（examine / zero） | `:4777-4779` → `:5415` 那道门被跳过 → `:4536` + `:5445` | `… is not attached to Intel(R) RAID controller.` / `no IMSM anchor on %s` / `Failed to load all information sections on %s` |
| 默认 + `ignore_hw_compat=0`（assemble） | `:4777-4779` → `:5415-5420` 直接 `return 2`，MPB 不读 | `… is not attached …` / `No OROM/EFI properties for %s`（后两句不出现） |
| `IMSM_NO_PLATFORM=1`（`nop-*` 那组） | `:4770-4774` 短路 `return 0`，前两句都不打 | `no IMSM anchor on %s` / `Failed to load all information sections on %s` |

上表第二行与第三行**不是同形**：`nop-*` 的 `nop` 指的是 `IMSM_NO_PLATFORM=1`（`.state/vm-g190-external.sh:139-145` 的 `rune`），不是“不给 `-e`”。

- **examine**（`Examine.c:71-117` 的 per-dev 块）：`-e` 定布局走 `dup_super(forcest)`（:81-82），
  `ignore_hw_compat = 1`（:91），brief/scan 把 devname 传 NULL（:93-95）——上面那三句 pr_err 全
  被 `if (devname)` 拦住（`brief-imsm`/`blank-brief`/`examine-scan` 三例 out 与 err 皆空）；
  `load_super` 与紧随的 `load_container` 都失败只是 `continue`（:113-117），**rv 不动**。所以
  `examine-imsm`/`examine-gpt`/`examine-mbr`/`examine-ddf`/`brief-*` 全部 rc=0（g190 实测），
  其中 `examine-imsm`/`blank-imsm`/`zero-imsm` 共享上表第一行那三句。gpt/mbr 只有一句
  `No partition table found on %s`（`super-gpt.c:207`/`super-mbr.c:193`）。
  候选站点：`examine()` 的两道 external 门（brief 过滤与逐台探测）。
- **assemble**（`Assemble.c:254` 的 `dup_super` → `:300-302` 的 `load_super`）：返非 0 才轮到
  `:303-305` 的 `no RAID superblock on %s`，汇总退码在 `:338` 的 `%s has no superblock - assembly
  aborted` → rc=1。`assemble-imsm`/`blank-assemble` 是“is not attached + No OROM/EFI”两句再补
  那两句；`nop-assemble`（同一命令 + `IMSM_NO_PLATFORM=1`）前两句换成“no IMSM anchor + Failed
  to load all information sections”。`--scan` 那一支先返完 `select_devices()` 就报
  `No arrays found in config file or automatically`（`assemble-scan-*`）。
  候选站点：`probe_assemble_member()` + `load_super_imsm()` 的 `imsm_no_platform()` 分岔。
- **zero-superblock**（`Kill()` = `Kill.c:32-89`，四支分叉）：`47-48` 的 force 只放宽 O_EXCL、
  `50-55` 打不开返 2、`56-59` 只有没给 `-e` 才 guess_super、`60-65` 的 `init_super == NULL` 报
  `Unrecognised md component device - %s` 返 4、`66-82` 的 load_super 返非 0 时只有
  `force && rv >= 2` 才抹并补 `superblock zeroed anyway`。gpt/mbr 的 superswitch 表里根本没有
  `.init_super`（`super-gpt.c:211`、`super-mbr.c:197` 两张表）→ `zero-gpt`/`zero-mbr` rc=4；imsm 有
  （`super-intel-43.c:13007`）→ `zero-imsm` rc=2（上表第一行那三句）、`zero-force` rc=0
  （同三句 + `superblock zeroed anyway`）。`mdadm.c:1886-1887` 的 `if (ss) rv |= Kill(...)` 不走
  `misc_list` 的 `rv &= ~4`，所以 4 能透出来。

### 36.4 ddf：容器仍是功能缺口，但裸盘与形状面已逐字对齐

上游 `-e ddf` 在两条链上真能用：`--create --metadata=ddf --raid-devices=2 --size=16M /dev/md127 …`
退 0 并打 `container /dev/md127 prepared.`（`.state/g185/t2-up.txt:128-130`），`--examine --metadata=ddf`
能打完整容器分区表（`:139-154`）。**容器与子阵列语义本身已判定不纳入复刻目标**——理由（约两万
行容器格式代码、`mdmon` 第二进程与 `/run/mdadm/<devnm>.sock` 协议、`mdmon_running()` 卡在
grow/manage 关键路径、无固件不可取证）与替代面、里程碑切分见 7.5。

但上一版这里写的“只复刻‘裸盘要容器’那一支会把上游接受的级别/layout 也报成拒绝，所以 ddf
不进用例”已不成立：收口语料里带 `ddf` 的 tag 共 26 支（round1/2/3 分别 10/17/26 支，round4 不再加
ddf），本轮新加的 9 支全在 create 链（`create-ddf-l1-3`/`-l1-4`/`-l5rs`/`-l6`/`-lin`/`-q`/`-miss`/`-busy`/`-spare`），
加上 round1 就有的 `create-ddf` 与 round2 的 `ddf-assemble`、`small-ddf-*` 五支、`zero-force-ddf`，
把 `validate_geometry_ddf()` 的两条分岔全部钉住，两侧逐字全等：

| 分岔 | 上游站点 | 可见输出 |
|---|---|---|
| `!dev` 的 autolayout 只查形状表 | `super-ddf.c:3321-3333` 调 `layout_md2ddf()`（表从 `super-ddf.c:590` 起），文案在 `:585` 与 `:3330` | 两行 `RAID%d layout %x with %d disks is unsupported for DDF` + `DDF does not support level %d /layout %d arrays with %d disks`，退 1，进不到逐盘循环 |
| 逐盘的裸盘/占用两支 | `super-ddf.c:3367-3375`（O_EXCL 开成功 = 裸盘）与 `:3383-3387`（EBUSY → `open_container()` 失） | 每盘两行（`container is required` / `Cannot use %s: …` + `Create.c:804`），汇总 `Create.c:897` |
| 两支都在 `if (verbose)` 里 | `super-ddf.c:3328`/`:3371`，实参 = `Create.c:666` 传的 `c->verbose >= 0` | `-q` 只剩 `is not suitable` 与 `create aborted` |
| 读侧的小盘门 | `load_super_ddf()`（`super-ddf.c:1178-1182`）拿 32MiB 当下限，文案在 `:1180`，外面是 `if (devname)` | `--examine` 打一句仍退 0（`small-ddf-examine`），`--examine --brief`（devname = NULL）一句不打（`small-ddf-brief`），`--assemble` 那支再补 `no RAID superblock` + `has no superblock - assembly aborted`（`small-ddf-assemble`） |
| 无锚点的 `load_super` | `load_ddf_headers()` 的 `super-ddf.c:899` | `no DDF anchor found on %s`（imsm 是同位置的 `no IMSM anchor`，措辞不同形） |

将来要接的缺口仍然只剩容器与子阵列：`super-ddf.c` 的 `open_container`/`load_container` 链与
`Create.c` 的 container 入口（g185 真值已有，候选一侧尚未接）。

### 36.5 上游自己的崩溃面不进基线

三条探针拿不到可用基线：`examine-badblocks`（`--examine-badblocks -e imsm`）与 `incremental`（`--incremental -e imsm`）都是 SIGSEGV（rc=139），`IMSM_NO_PLATFORM=1 --create -e imsm` 不给
`--level` 是 SIGABRT（rc=134，`failed to retrieve scsi serial, aborting`）。候选保持自身稳定行为，
与 `PARITY-UPSTREAM-CRASH` 同一处理（见 §9 的 `inc-run-scan-known`）。崩溃前的那两行本身仍是
取证产物：`examine-badblocks` 打的是“is not attached + No OROM/EFI properties”——即
`ExamineBadblocks()`（`Examine.c:194`，load_super 在 `:215`）调前**没有**置
`ignore_hw_compat`，与 `Examine.c:91` 那条常规 examine 链分岔；`incremental` 同样两句后再补
一句 `no RAID superblock on /dev/loop22.`（带句号，那是 `Incremental.c:188` 自己的文案，不是
`Assemble.c:303-305` 那一句）。

### 36.6 候选落码面与用例

| 站点 | 复刻内容 | 上游链 |
|---|---|---|
| `create()` 的 `external_create` 门 | imsm/gpt/mbr 三支逐字文案 + rc=1，排在级别/盘数门之后、逐盘循环之前 | `Create.c:662-667` |
| `ExternalCreate` / `from_metadata()` | create 链的四支名单（`imsm`/`gpt`/`mbr`/`ddf`，ddf 自 round3 起不再排除） | 同上 + 36.4 |
| `ddf_create_rejection()` / `ddf_default_layout()` / `layout_md2ddf()` | ddf 的形状表与逐盘两支，含 `if (verbose)` 的实参链 | `super-ddf.c:3321-3333`/`3367-3375`/`3383-3387`、`Create.c:612-615`/`804`/`886`/`897` |
| `external_super_load()` / `load_super_imsm()` / `load_super_gpt()` / `load_super_mbr()` | 三份只读退化链；`devname = NULL` 时一句不打 | `super-intel-43.c:5389`、`super-gpt.c:69`、`super-mbr.c:71` |
| `examine()` 的两道门 | brief 过滤与逐台探测，退码 0 | `Examine.c:81-117`、`:93-95` |
| `probe_assemble_member()` | 失败补 `no RAID superblock on %s`，汇总 rc=1 | `Assemble.c:254`/`:300-305`/`:338` |
| `zero_superblock()` | gpt/mbr 退 4、imsm 退 2、`--force` 退 0 + `superblock zeroed anyway` | `Kill.c:47-48`/`56-59`/`60-65`/`66-82` |

固化面：parity 新增 `ext-*` 30 例（`scripts/mdadm-parity.sh` 的 run_suite 末段：create 14、
examine 5、zero 5、assemble 3、brief 2、build 1。含 `ext-create-imsm-quiet`，靠 ref 侧跑上游
二进制来确认 `-q` 静默；`ext-zero-imsm-force` 钉住 `Kill.c:68-82` 的 `force && rv >= 2` 那一支；
`ext-assemble-imsm-nop`/`ext-examine-imsm-nop` 钉住 36.3 上表第三行，靠新加的 `CAPTURE_ENV`
通道给单条用例套 `IMSM_NO_PLATFORM=1`，capture 本身改走 `env`）；core 单测
`external_super_membership_covers_four_load_super_chains`、`ddf_shape_table_matches_layout_md2ddf`、
`load_super_ddf_reports_the_negative_gates_verbatim`、`load_super_imsm_is_silent_without_sector_size`、
`load_super_gpt_reports_sector_size_failure_only_with_devname`、`load_super_mbr_gates_on_boot_signature`、
`examine_forced_external_metadata_keeps_rc_zero`、
`zero_superblock_forced_external_metadata_follows_kill_c`、
`create_rejects_external_metadata_at_the_autolayout_gate`。两侧对拼结果见 36.7。

### 36.7 round3/round4 的增量：ddf 形状面与 `-x` 三门

上一版写完 36.6 时语料只到 round2（76 探针 / 70 IDENTICAL / 6 divergent）。round3/4 把它推到
98 支，两侧对拼 **95 IDENTICAL / 3 divergent**（`.state/g190-fetch/round4/diff.txt` 末行
`--- cases=98 identical=95 divergent=3`；那 3 支全是 36.5 的上游崩溃面）。逐轮增量与新增探针：

| 轮 | 探针数 | 结果 | 相对上一轮新增的 tag |
|---|---|---|---|
| round1 | 66 | 52 / 14 | （首批） |
| round2 | 76 | 70 / 6 | `ddf-assemble`、`small-ddf-*` 五支、`mbr-brief-*` 三支、`zero-force-ddf` |
| round3 | 88 | 82 / 6 | `create-ddf-l1-3`/`-l1-4`/`-l5rs`/`-l6`/`-lin`/`-q`/`-miss`/`-busy`、`create-{imsm,ddf,gpt}-spare`、`seed12b` |
| round4 | 98 | **95 / 3** | `create-mbr-spare`、`sp-{lvl-first,x-first,linear,twice,junk,zero,badlevel,alias,alias-rev}` |

round3 的 `create-imsm-spare`/`create-ddf-spare`/`create-gpt-spare` 当时是 divergent（候选先报
中文盘数错），round4 落码后转 IDENTICAL；ddf 的容器/形状面见 36.2 与 36.4 的表，这里只补 `-x` 那一族。

**`-x`/`--spare-devices` 的三门（上游是单遍 getopt 循环，次序即语义）**：

| 站点 | 判据 | 文案 | g190 探针 |
|---|---|---|---|
| `mdadm.c:630-634` | `if (s.sparedisks)` —— **非零**才算已设 | `spare-devices set twice: %d and %s`（`%d` 是上次解析出的值，`%s` 是本次 optarg） | `sp-twice` → `set twice: 1 and 2` |
| `mdadm.c:635-639` | `s.level != UnSet && s.level <= 0 && s.level >= -1` —— 只看 raid0(-4→0)/linear(-1)，**与本次 `-x` 的数值无关** | `spare-devices setting is incompatible with raid level %d`（`s.level`，不是 optarg） | `sp-lvl-first` → `… level 0`；`sp-linear` → `… level -1`；`sp-zero` → 同 `sp-lvl-first`（`-x 0` 也出局） |
| `mdadm.c:640-644` | `parse_num(&s.sparedisks, optarg) != 0 \|\| s.sparedisks < 0` | `invalid number of spare-devices: %s` | `sp-junk` → `1x`；负数同句 |
| `mdadm.c:506-510`（`case O(CREATE,'l')`/`--level` 内） | `s.sparedisks > 0 && s.level < 1 && s.level >= -1` —— 只在 `-x` 先出现时命中 | `raid level %s is incompatible with spare-devices setting.`（**%s = 原始 optarg**，别名照印） | `sp-x-first` → `raid level 0 …`；`sp-alias-rev` → `raid level stripe …` |

四支点：全部在解析期 `exit(2)`；`sp-badlevel`（`--level=bogus -x junk`）证明
`mdadm.c:488-497` 的 invalid raid level 门早于后来的 `-x` 令牌，`sp-alias`（`--level=0` 的别名
`stripe` 走 `-x` 后置那一支）证明两句文案的分岔只由 argv 次序决定。候选站点：`cli.rs` 的
`"x"` 分支（三门按上游次序，另把 `mdadm.c:488-497` 的级别门在分支内重放一次）与
`validate_level()`。

固化面：`cli.rs` 新增单测 `spare_devices_and_level_gates_follow_argv_order`（11 负例 + 3 正例）；
`scripts/cli-compat.sh` 从 210 个用例标签到 233（本轮 +11 支 spare 族，另 +11 支是 34 节的
detail-platform 与 1 行新助手内部调用）；`create_rejects_external_metadata_at_the_autolayout_gate`
里新加的 spare 断言必须给 `--level=1`：raid0 会在 `mdadm.c:635-639` 的解析期门就出局，走不到
`Create.c:592`；parity 的 `ext-*` 段由这两轮带来六支（`ext-create-ddf-quiet`/`-shape`/`-missing`
与 `ext-create-{imsm,ddf,gpt}-spare`，`scripts/mdadm-parity.sh:3849-3863`），全段计 30 支（逐名核对：create 14、examine 5、zero 5、assemble 3、brief 2、build 1，parity-v67 报告里 `ext-*` 恰好 30 行）。

## 37. 本轮三项 ≤S 缺口的逐字收口：grow 早退捷径、`--create -v --force` 回退链、无残壳 `--assemble`（g208–g218）

三项在上轮末尾还挂在“候选自造文案 / 多做一步”名下。本轮逐个回到上游源码，共同结论是**都不需要新的内核交互面**，缺的只是判据归属与文案代际。取证面：VM 的 `/sbin/mdadm.probe`（4.3，md5 `3509e45abcfd7b27d330fb3d1f1acf2d`）对 `/tmp/raidman-mdadm`；主机 `/sbin/mdadm`（v4.5）只在 37.4 用作代际差对照。

### 37.1 `Grow.c:3235-3280` 的 `backup_blocks == 0` 捷径（g208/g210 取证 → g212/g213 定形状）

三门在 `analyse_change()` 的 `Grow.c:1696-1702`：数据盘数、layout、chunk 三者都不变 → `re->level = new_level`、`backup_blocks = 0`。命中之后 `reshape_array()` 走注释原文为 `No restriping needed` 的早退支（`Grow.c:3235-3280`，`unfreeze(st)` + `return 0` 在 3278-3279），关键区备份、checkpoint 目录、monitor fork 全都不发生。候选此前把这条级别迁移推成整场重塑。

| 观测（g212 H1：raid5/4/parity-last → raid4，4 盘） | 上游 `.state/g212/up.txt` | 候选（改码前）`.state/g212/ca.txt` |
|---|---|---|
| 退码 / stderr | 0 / 一行 `mdadm: level of /dev/md46 changed to raid4` | 同一行、同退码 |
| `reshape_position` / `sync_completed` | `none` / `none` | `196608` / `0 / 65536` |
| 超级块 `Events` | 1（只 +1） | 2 |
| `--detail` 的 `State` | `clean` | `clean, reshaping` |
| `children` / 给的 `--backup-file` 路径 | 0 / 不创建 | 0 / 不创建 |

`Events` 多出的那一格与 `reshape_position` 的存在指向同一件事：候选多做了一次关键区备份与收尾写盘。落码：`takeover_layout_pair()` 补齐三门里候选能算的两条（`reshape_layouts_equal` + `level_data_disks()` 两侧相等；chunk 那条由 `Grow.c:1872-1875` 的 level/chunk 互斥门天然成立），判据合成 `no_restripe_gates_hit`（现 `native.rs:25916`）→ `immediate_takeover`（`:25932`）。

g213 的九种形状（`.state/vm-g213-gates.sh` 的 H1–H9，两侧对拼在 `.state/g213/`）另记下两件事：

1. **三门命中不等于捷径必走**：`Grow.c:3233-3234` 会在命令行有 `--data-offset` 时把 `backup_blocks` 填回 `before.data_disks × chunk/512`。H6（raid5/parity-last → raid4 `--data-offset=2048`）上游真值是三行 `level of … changed to raid4` / `LD: already has that data_offset` / `aborting level change` 且退 1（`Grow.c:2535-2553` 的比对），不是整场重塑 —— 两支的分工是“三门决定中间形态是不是目标级别，`--data-offset` 决定要不要搬数据”。
2. **`Grow.c:1255-1256`** 把没给的 `new_level` 定成当前级别，所以只给 `--data-offset` 时三门照样命中、`re->level` 不变，上游连 `level changed` 都不打（g214 的 B4/B5）。

### 37.2 `--data-offset` 族复验与 `sync_completed` 残差的定性（g214 → g217 → g220）

g214（`.state/g216/g214-{up,ca}.txt`，425/416 行、57 行不同）先把 A 族（布局重塑，等重塑子进程退出再取快照 —— g213 的 `settle()` 只看 `reshape_position`，快照会落在 `Grow.c:3637-3641` 那次 `impose_level()` 之前，`children` 还是 1，结论不算数）与 B 族（`--data-offset`）分开。候选按 `Grow.c:2566-2657`/`2672-2676`/`3401-3405` 补完“给了 `--data-offset` 就用用户值当 `new_data_offset`”整段之后，g217 的八支（B1–B6 同形复验 + 新加 B7/B8 对照，`.state/g217/g217-{up,ca}.txt`，352/352 行）**只剩第 117 行一对差异**：`B3f` 的 `sync_completed` 上游 `none`、候选 `0 / 65536`。

g220（`.state/g220/g220-{up,ca}.txt`，61/61 行、仅第 10 行一对）把这件事按时刻拍下来，C1/C2/C3 三支各连续采样 12 次（每次 0.5s）：

| 支 | 形状 | 上游 t1 / t2 / t3+ | 候选 t1 / t2 / t3+ |
|---|---|---|---|
| C1 | raid5 → raid4 `--data-offset=4096`（真搬数据） | `0 / 65536` / `none` / `none` | `0 / 65536` / `0 / 65536` / `none` |
| C2 | raid5 → raid4 `--data-offset=1024` | `0 / 65536` / `none` / `none` | `0 / 65536` / `none` / `none` |
| C3 | raid5 → raid4 纯级别（37.1 的捷径） | `none` ×12 | `none` ×12 |

**上游自己在 t1 也读到 `0 / 65536`**，两侧最迟 t3 都收敛到 `none`；捷径支（C3）两侧 t1 就同为 `none`，反过来印证 37.1 的落码。归因在内核：`md-sysfs.c` 的 `sync_completed_show()` 打的是 `mddev->curr_resync / resync_max_sectors`，收尾清零由 `recovery_thread` 做，与 `reshape_position=none` 之间没有顺序保证 → 判为采样窗口，不是语义分叉。g217 那唯一一对残差据此定性，`--data-offset` 族关闭。

### 37.3 `--create -v --force` 的回退链：作者不是 `Create.c`（g215，两侧逐字全等）

原缺口写成“候选在 `--create -v --force <busy>` 上少打两行元数据回退提示”，怀疑站点在 `Create.c`/`Examine.c`。读源码后归属改到 `mdopen.c:106-130` 的 `create_named_array()`：`mdopen.c:124` 在 `/sys/module/md_mod/parameters/new_array` 打不开或写入不完全时打

```
Fail to create %s when using %s, fallback to creation via node
```

（行尾无句号）并 `return 0`，于是 `mddev_open()` 的三个调用点（`mdopen.c:341`/`350`/`374`）回落到“按节点名建”；数字命名会先试 `md/<name>` 再试 `mdNNN`，所以残壳现场能看到**两行**。候选按同一判据落码（文案在 `native.rs:8091`，调用次序的门记在 `:6298`/`:7182` 的注释里：这句必抢在 `Cannot open …` 之前）。

g215 六例（`.state/g216/g215-{up,ca}.txt`，47/47 行，**diff=0**）：C1 干净基线（两侧都不该有 fallback 行）、C2 `--stop` 留下 `/sys/block/md46` 空壳后 `--create -v --force`、C3 同一空壳 `--build -v --force`、C4 同一空壳 `--assemble -v --force`、C5 一块成员盘带 ext4 签名后无壳 `--create -v --force`、C6 同一现场不给 `--force`（stdin `/dev/null`，看提示链怎么断）。`--build -v` 多打 `size set to` 那一侧仍按第 31.5 节，不在本支。

### 37.4 无残壳机器上的 `--assemble`：一句 v4.5 的措辞串了代（主机 g218）

这一支的排查价值在于**它不是候选少做一步**。上游 4.3 在“本次 `new_array`/mknod 建出来的 mddev 又被内核销毁”的机器上走不到 `SET_ARRAY_INFO`：`Assemble.c:1764-1767` 的 `sysfs_init(content, mdfd, NULL)` 一失败即打 `Unable to initialize sysfs` 并 `goto out`（同一句在 `Assemble.c:1976-1979` 的 `assemble_run()` 再来一次）；既然 `goto out`，`Assemble.c:1917` 那发补的 STOP_ARRAY 不执行，mddev 生命周期与这一支无关。候选原先打的 `failed to set array info for /dev/md7: No such device` 是主机 `/sbin/mdadm` **v4.5** 的措辞，不是 4.3 的。

六例 = 三对（每对先 `--create` 再 `--stop` 清场，拍装配前后的 `mdstat`/`shell`/`node`/三个 sysfs 字段）：

| 对 | 形状 | 改码前（`.state/g218-host-43.out`） | 改码后（`.state/g218-host-43b.out`） |
|---|---|---|---|
| E1-ref / E2-cand | `--assemble /dev/md7`，无残壳 | 各差一行：ref `Unable to initialize sysfs`（12 行）vs cand `failed to set array info for /dev/md7: No such device`（27 行） | 逐字全等，退 1、单行 `Unable to initialize sysfs` |
| E3-ref / E4-cand | `--assemble --scan`，无残壳 | 同上（40 vs 58 行，设备名 `/dev/md/7`） | 逐字全等，两行 `Unable to initialize sysfs` + `No arrays found in config file or automatically` |
| E5-ref / E6-cand | 手工留壳（`shell: yes`、`array_state=clear`）再装配 | 同上（74 vs 96 行） | 逐字全等：**两行** `Fail to create md7 … fallback to creation via node` + `Unable to initialize sysfs`，退 1，装完 `shell: no`（壳被销毁） |

E5/E6 是这轮最有信息量的一对：**留壳并不救回这一支**，上游先撞两次 `new_array` 回退、再撞 `sysfs_init`；候选把 37.3 的回退链与 37.4 的 sysfs 门接对之后，连那两行的重复都与上游逐字一致。代际差原话留在 `.state/g218-host.out`（v4.5 侧三处 `failed to set array info`，第 27/57/95 行）。

落码：`assembly_sysfs_ready()`（`native.rs:5233`，判据是 `/sys/block/<devnm>/md` 是否目录，对齐 `sysfs.c` 里 `sysfs_init()` 的目录那一半）挂在 chosen_drive 超级块重读 + `getinfo_super` 之后、逐槽核对之前（`native.rs:12505-12514`）；单测 `md_ioctl.rs` 的 `sysfs_init_requires_the_md_directory`。

parity 一侧**结构上测不到这一支**：每轮的 `ensure_md_shell` 都会先留壳（见 32.5），所以固化面是主机 g218 而不是 parity 用例。

### 37.5 固化面与门禁

- 落码文件：`crates/core/src/native.rs`（37.1/37.2 的门与 37.3/37.4 的文案）、`crates/core/src/md_ioctl.rs`（`sysfs_init` 判据 + 单测）。
- 探针脚本留在 `.state/`：`vm-g210-all.sh`、`vm-g212-all.sh`、`vm-g213-all.sh`/`vm-g213-gates.sh`、`vm-g214-gates.sh`/`vm-g215-create.sh`/`vm-g216-{all,drive}.sh`、`vm-g217-{all,doffset,drive}.sh`、`vm-g220-sync.sh`；g218 是主机侧一次性探针，产物只有三个 `.out`。
- §5 里对应三行（`--create -v --force`、无残壳 `--assemble`、grow 数据不搬）已按本节改写为已关闭；reshape 面板/monitor 事件流那一行改判为产品路线图，见 6.1。

## 38. 三族首次系统对拼与 `(S)` 的内核归因：level 矩阵、CREATE 盘数门、0.90 reshape（VM g224–g235）

§5 最后两条真缺口（0.90 的 `--grow` reshape 族、`--grow` 的加盘支）与三族从未整族对拼过的面（级别迁移矩阵、CREATE 的盘数/布局门、CREATE 的角色落盘），本轮在 VM 上跑了 12 轮探针（g224–g235）。两个构件：改码前 `7b5ca17d…`（parity-v69 基线）、改码后 `193fe158a23e1dae5f189fcffb70d416`（零告警，含 38.5 的交盘序修复）。上游一侧始终是 `/sbin/mdadm.probe`（md5 `3509e45abcfd7b27d330fb3d1f1acf2d`）。

### 38.1 先记两个取证坑，否则那几轮的数字不可信

1. **盘名归一化的 `printf '%c'` 坑**：g224/g226 的驱动自己拼归一化表，用了 `printf '%c' $((65+idx))`。bash 的 `printf` 把数字参数按字符串处理，`%c` 只取首字符 → 四个成员盘全折成 `L6`。后果：`.state/g224/g224-090d-*.txt`（517/517 行、52 行不同）与 `.state/g226/*` 里凡是带成员盘名的行都不可用，那 52 行残差有一多半是假的。修：改用 `vm-lib.sh` 的 `vm_norm_args`（显式字母表 + `\b` 边界，`vm-lib.sh:146` 记着这个坑），并在 g232 把**上游一侧也重跑**，保证两侧同一套归一化。
2. **`pkill -f` 打死驱动自己**：g232 首跑的清场模式写成 `'vm-g23[12]-dr[i]ve'` 一类，本意是避开自匹配；但 `[i]` 只能护住“命令行里含模式字面量的父 shell”，护不住**能被模式匹配上的驱动自身**（`bash /tmp/vm-g232-drive.sh` 正好匹配）→ `bash -x` 实测到第二条模式就断，日志 0 字节。修：逐条写明子脚本名。g224 首跑还因上一轮被 `pkill` 掉的 `bash /tmp/vm-g224-*.sh` 子进程未被驱动自身带走，两个并发 090d 实例写坏了同一个 raw。

### 38.2 0.90 的 reshape 族：候选原先整族拒掉，现在八支逐字入套件

改码前候选在 `grow()` 里按 `major_version == 0` 一句中文内部错误退掉整个 reshape 族（g219 的 D1–D5 全部撞它）。摘掉那道门（g221）+ 把 `max_devs` 按 `Grow.c:1896-1904` 的 `super_by_fd()` 分流（0.90 用 `super0.c:1075`/`1111` 的 `MD_SB_DISKS`，不再无条件走只认 1.x 的 `array_base_superblock`，g222）之后，g232 用修正过的归一化重跑 D1–D8：**516/516 行，只有第 480/487 两对不同，且都在 D8 的立即态**（详见 38.5）。上游逐支真值（`.state/g232/g232-090d-up.txt`）：

| 支 | 形状（均先建 0.90 阵列，4 盘 / 32M / `--assume-clean --run`） | 上游 | 逐字 stderr |
|---|---|---|---|
| D1 | raid5/parity-last → `--level=4` | rc=0 | `mdadm: level of /dev/md46 changed to raid4`（37.1 那三门在 0.90 上同样成立） |
| D2 | raid5/4 → `--level=6` | rc=1 | `mdadm: Need 1 spare to avoid degraded array, and only have 0.` + `\tUse --force to over-ride this check.` |
| D3 | raid6/4 → `--level=5`（无备份） | rc=1 | `mdadm: /dev/md46: Cannot grow - need backup-file` + `mdadm:  Please provide one with "--backup=..."` |
| D4 | raid5/4 → `--raid-devices=3` | rc=1 | reduce 门三行：`this change will reduce the size of the array.` / `use --grow --array-size first to truncate array.` / `e.g. mdadm --grow /dev/md46 --array-size 65536` |
| D5 | raid5/4 → `--level=4 --data-offset=4096` | rc=1 | `level of /dev/md46 changed to raid4` + `Cannot update data_offset on this array` + `aborting level change` |
| D6 | raid5/4 → `--raid-devices=3 --backup-file` | rc=1 | 同 D4 三行（reduce 门先拦，备份文件不创建） |
| D7 | raid6/4 → `--level=5 --backup-file` | rc=0 | 无（真重塑，fork monitor，`children` 两侧同） |
| D8 | raid5/4 → `--layout=parity-first --backup-file` | rc=0 | 无（同上） |

三条值得单独记的：

- **D5 的三行把 §7.1 原先那条“需要在候选里显式复刻”的门完整钉住了**：上游 0.90 上 `getinfo_super0`（`super0.c:444`）只填 `data_offset = 0`，从不填 `space_before`/`space_after`，而 `Grow.c:2494-2529` 用的局部 `struct mdinfo info2` 没有清零 → `space_before == 0 && space_after == 0` 命中就 `goto fallback`（`Grow.c:2522-2528`）；因为 `can_fallback = 1`（`Grow.c:3350`），那一句 `Metadata version doesn't support data_offset changes` 根本不打印。`set_new_data_offset()` 返 1 之后，`Grow.c:3401-3405` 的 `case 1:` 只在用户给了 `--data-offset` 时报 `Cannot update data_offset on this array` 并 `goto release`；`reshape_array()` 的 `release:`（`Grow.c:3652-3664`）发现 `orig_level != UnSet`（impose 过）就把旧级别写回去并打 `aborting level change`。三行、退 1、无整场重塑 —— 候选现在逐字同形。
- **D7/D8 的真重塑两侧 `payload` md5 逐拍全同**（立即态、收尾态、停机后三次采样都是 `0c63242b1d1d71e4d9c4d81dbbae4f38`）：关键区备份确实把数据搬对了，不只是退码与文案对。
- **`super0.c:756-758`** 的 `data-offset not support for 0.90` 属于 CREATE 侧（`--create --data-offset`），与 reshape 侧的 D5 是两句不同的话，候选两边站点各自独立（g219 的 D0 支钉住）。

固化面：`scripts/mdadm-parity.sh` 新增 `create_array090()`（+13 行，形状同 `create_array`、只换 `--metadata 0.90`，盘面比对走已有的 `save_super0()`）与八支 `grow-090-*`（+112 行，逐一对齐 D1–D8）：`grow-090-level`/`-spare`/`-nobk`/`-shrink`/`-data-offset`/`-shrink-bk`/`-r6-5-bk`/`-layout-bk`。命名以 `grow-` 开头 → 自动吃到比较端对 `grow-*`/`readd-*` 立即态“只诊断、判定用 `-idle`”的豁免（见 24.6），不必为 0.90 再开一条例外。

### 38.3 级别迁移族：`184 → 2` 行的六项真缺口

g224-level（构件 `7b5ca17d…`）：`.state/g224/g224-{level-up,level-ca}.txt` 510/492 行、**184 行不同**，定位到六项候选自造（前四条落在 g226，后两条落在 g227 那一轮）：

| # | 上游依据 | 候选此前的行为 | 落码站点 |
|---|---|---|---|
| 1 | `analyse_change()` 的 raid6 域四支布局换算（`Grow.c:1499` 把 raid4 的 `array.layout` 归一到 5） | 折成两句自造中文（“不支持在线塑造 X → Y”“级别迁移需要 N 块新增设备”） | `takeover_layout_pair()` 补 (4,6)/(5,6)/(6,6)/(4,0)/(5,0) 五支 |
| 2 | `Grow.c:1520-1560` 的目标盘数推算（raid10 按 `near=2` 假定） | 同一句中文兜底把三类形状混成一句 | `takeover_target_disks()` 补 (4,6)/(4,0)/(5,0)/(0,10) |
| 3 | `Grow.c:1578-1583` 的 `Cannot covert to RAID0 from this level`（**上游拼写就是 `covert`**） | 自造“不支持”文案 | `takeover_problem`（现 `native.rs:25602` 的 `let takeover_problem = match (info.level, target_level)`） |
| 4 | `Grow.c:3444-3452` 的备份门（`after.data_disks <= before.data_disks` → `Cannot grow - need backup-file` 两行；增长且 `d == odisks` → `Cannot grow - need a spare or backup-file to backup critical section`） | 只在 0.90 缺口退出前补了前一支 | 同站点，两支都在 |
| 5 | `Grow.c:2188-2207` 调 `remove_disks_for_takeover()`（`Grow.c:985-1080`）：raid456 → raid0 先从每个镜像组里只留一份、其余写 faulty → `slot=none` → remove | 完全没有这一步 | `remove_disks_for_takeover()`（现 `native.rs:24588`/`_in` `24593`）+ `takeover_disk_removal_level()`（`:24559`）；摘盘失败时上游是 **rc=1 且 stderr 全空**（`Grow.c:2196-2201` → `release` 只 `unfreeze`），候选同此；单测 `remove_disks_for_takeover_keeps_one_sync_disk_per_group` |
| 6 | `analyse_change()` 的两条 `backup_blocks = 0` 早退支：`Grow.c:1298-1307`（raid1 → raid0）与 `Grow.c:1340-1373`（raid10 → raid0，条件 `layout == (1<<8)+2` 且盘数偶） | 走完整重塑 | 并入 `no_restripe_gates_hit` 的 `no_data_takeover` 一支（现 `native.rs:25702`/`25916`），并补 `raid_disks` 的写时机（`Grow.c:3256-3258` 的 `delta_disks` 门） |

同轮另四项门序修正（摘盘必须早于 `analyse_change`、备盘门的先后、候选自造的 chunk 门、level 写失败的文案）记在 g227 的驱动脚本头。

新构件（`193fe158…`）重跑：`.state/g227/g227-level-{up,ca}.txt` **542/542 行，diff=2**，而那两行就是 argv[0] 的程序名（`mdadm` vs `raidman-mdadm`，parity 的 `normalize()` 本就折掉）→ **level 族闭合**。

### 38.4 CREATE 的盘数/布局门族：27 支只差一枚 `(S)`

g228 的 27 支（`.state/g227/g227-create-{up,ca}.txt`，**149/149 行、diff=2**）把进模式分支前后的纯语法门按上游单遍 getopt 序逐字对拼：

| 门 | 上游 | 候选站点 | 上游真值（本轮实测） |
|---|---|---|---|
| raid6 至少 4 盘 | `Create.c:540-542` | `cli.rs:912` | K1 `-l6 -n3` → rc=1 `at least 4 raid-devices needed for level 6` |
| raid6 上限 256 | `Create.c:544-546` | `cli.rs:920` | K4 `-l6 -n300` → rc=1 `no more than 256 raid-devices supported for level 6` |
| `level >= 4` 至少 2 盘 | `Create.c:548-551` | `cli.rs:929` | K6 `-l5 -n1 --force` → `at least 2 raid-devices needed for level 5`；K7 同形 level 10 |
| `level <= 0` 不支持 spare | `Create.c:553-556` | `cli.rs:939` | K12/K13/K14（multipath/faulty/container）→ rc=1 `This level does not support spare devices` |
| raid10 的 layout × 盘数 | `Create.c:615-623` | `cli.rs:986` / `native.rs:5457` | K16 `n4`/3 盘 → `that layout requires at least 4 devices`；K19 `f3`/2 盘 → `… at least 3 devices`；K21 `n5`/4 盘 → `… at least 5 devices`；K17/K20/K22/K23 放行 |
| 不寻常的单盘 | `mdadm.c:1320-1326` | `cli.rs:1215` | K3 `-l6 -n1` → **rc=2** 三行（该门早于 `Create.c:540` 的盘数门，`--force` 才往下走） |
| spare 与 level 0/-1 互斥 | `mdadm.c:635-639` | `cli.rs`（见 36.5 的 `-x` 三门表） | K10 → `spare-devices setting is incompatible with raid level 0`；K11 → `… level -1`（均 rc=2） |
| 列出的设备多于阵列 | `Create.c:596-604` | `cli.rs:960` | K27 `-l1 -n2` 递 3 盘 → rc=1 `You have listed more devices (3) than are in the array(2)!` |

唯一残差在第 43 行：K8（`-l5 -n2`，两块盘建 raid5）那一例的 mdstat 候选多一枚 `(S)`（`mdadm: active raid5 LB[2](S) LA[0]` vs 上游 `LB[2]`），而两侧 `level=raid5 layout=2 raid_disks=2` 与退码、文案全同 → 归 38.5。

### 38.5 `(S)` 的内核归因：四个探针、一次被推翻的假设

这枚 `(S)` 在 g224–g233 里反复出现（g227-create 1 对、g232-add 1 对、g232-090d 2 对、g229-roles 21 对、g230-role 16 对、g233 22 对），一度被当成“候选把 `insert_point` 那台标成了内核没标的状态”的写侧分岔。本轮逐层扫清：

1. **g229/g230（角色族）**：`--examine` 的 `Device Role`/`Array State` 两行（来自 `getinfo_super` 读 `dev_roles[dev_number]`，`super1.c:1012-1101`）两侧全同，而 sysfs 的 `dev-*/slot` 会在 t0/t3 之间自己挪位 —— 说明分岔不在超级块写侧。g229 252/252 行差 42、g230 192/192 行差 32，全部落在 `slot`/`state`/`mdstat` 三处。
2. **g231（LD_PRELOAD 钩住 ioctl）**：抓 `ADD_NEW_DISK` 递进内核的 `disk{number, raid_disk, state}` 原值与次序。首跑（旧构件）两侧就只差一行的**位置**（同一个 `HOOK ADD number=2 dev=7:21 raid_disk=-1 state=0x0` 在上下游列表里排在另一台之后）→ 定性为候选交盘序自造。落码：`device_members` 按 `dev_number` 排序（助手 `add_disk_slots()`，`native.rs:6080`；单测 `add_disk_slots_orders_by_dev_number_not_by_slot`）。
3. **g232 复跑钩子族**：9 个 create 形状的 `HOOK …` 行**逐字全等**（包括 `number=3 raid_disk=-1 state=0x0` 这种“新盘不预留槽位”的递法），65/65 行只剩第 30 行一枚 `mdstat` 的 `(S)` → 写侧已无分岔，剩下的只能是读侧时刻。
4. **内核源码定条件**：`drivers/md/md.c` 的 `md_seq_show()` 在 `md.c:9108-9109` 打 `if (rdev->raid_disk < 0) seq_printf(seq, "(S)")` —— **(S) 就是 `raid_disk < 0`**，不是 `!In_sync`（g233 脚本头原先按 g230 的实测写的“它是 `In_sync` 的取反”是错的，同一行 sysfs 已能读到 `slot=1` 而 mdstat 仍带 (S)）。`md.c:3292-3300` 的 `slot_show` 打的也是 `rdev->raid_disk`（`< 0` 打 `none`）→ mdstat 与 sysfs 是同一个字段的两种打印。补齐由 `md.c:10195-10220` 的 `remove_and_add_spares()` 里的 `pers->hot_add_disk()` 完成，跑在 md 线程上；而 `md.c:7569-7601` 的 `md_add_new_disk()` 对 persistent 阵列是用 `validate_super` 从盘上取角色并 `clear_bit(In_sync, …)`。**结论：用户态把 `raid_disk=-1` 交给内核之后，什么时候抬进槽位完全由内核决定。**
5. **g234（时间线探针）**把概率钉下来：两侧各 5 轮，每轮 `--create` 返回后以 50ms 间隔连采 40 次，每行同时带 mdstat 与逐台 `slot/state`（`.state/g234/g234-{up,ca}.txt`，205/205 行）：

| 侧 | 样本数 | 带 `(S)` 的样本 | 唯一命中那一拍 | `spare → in_sync` 翻转区间 |
|---|---|---|---|---|
| 上游 | 200 | **1** | round4 `i=01 +6ms`：`md46 : active raid5 loop20[2](S) loop19[0]`，而同一行 sysfs 已读到 `dev-loop20:slot=1/state=spare` | 0.8–2.0s |
| 候选 | 200 | **0** | — | 1.1–1.3s |

上游不是“恒无”，而是“几乎抓不到”；而那唯一一次里，mdstat 与 sysfs 两次读之间内核就完成了槽位分配（两个打印不相干、差微秒）。候选侧偶发可见，只是因为它的 `--create` 返回时比上游晚几微秒进入采样窗口。**判为内核异步分配槽位的采样窗口（<10ms），不是候选语义分叉。**

固化影响：parity 的 `snapshot_state` 读的是 sysfs 字段与逐槽 `slot/state/flags`（不读 mdstat）且有 `wait_roles_stable`，219 行那条既有注释与本轮归因同源，所以这一枚 `(S)` 不会打回套件；g233 的另一类残差（recovery/resync 进度值）也一样：上游 t8 六支全部 `degraded=0 sync_completed=none` 收敛，候选除 T4（t8 仍 86.1% 在跑）外全同 —— 同样是采样时刻。

### 38.6 0.90 的 `--grow --add`：两条被推翻的前提与 g235/g236 两侧对拼

§5 原先把 0.90 的 reshape 族整行记成“候选拒”，其中 `--grow --add` 那一支给的拒词依据是“新成员要逐盘写 super0，候选的 `prepare_spare()` 只接了 1.x”。本轮把这支撑推到源码级：

**一、上游 `--grow` 的加盘只有一个入口，且不给 reshape 另写一套**

`mdadm.c:1615-1645` 的 if-chain 决定 `--grow` 走哪条实现：

| 命令行 | 命中的条件 | 走到 | 上游真值（g235 up 侧） |
|---|---|---|---|
| `--grow md --add X` | `devs_found > 1 && s.raiddisks == 0 && s.level == UnSet`（`mdadm.c:1615`） | `Grow_Add_device()`（`Grow.c:98-123`），第一道门 `info.array.level != -1` | E1：rc=1、`mdadm: can only add devices to linear arrays` |
| `--grow md --raid-devices=5 --add X` | `mdadm.c:1640`（`s.raiddisks`） | `Grow_reshape()` → `reshape_array()` | E2/E3：rc=0 + `added` + `Need to backup 6144K …` |
| `--grow md --level=4 --add X` | `mdadm.c:1640`（`s.level != UnSet`） | 同上 | E4：rc=0 + `level of … changed to raid4` + `added` |

E1 那句与元数据版本无关（是 level 门），候选此前就同形。E2/E3/E4 进了 `reshape_array()` 之后，加盘仍是 `Grow.c:3224-3231` 那一句：`if (devlist) { if (Manage_subdevs(devname, fd, devlist, verbose, 0, UOPT_UNDEFINED, 0)) goto release; }` —— 七个实参里 test=0、update=UOPT_UNDEFINED、**force=0**（`Manage.c:1375-1377` 的形参名就叫 `force`），命令行的 `--force` 传不进 `Manage_add`。位置在 `impose_level()`（3163）之后、`backup_blocks == 0` 捷径（3235）与容量门（3315）之前 → `added …` 一定先于 `this change will reduce the size` 与 `Need to backup …K`。

**二、super0 的写侧债本来就挂在 `--manage` 那条链上**

`Manage_add()` 对 persistent 阵列做的是 `Manage.c:915-928` 的 `add_to_super` + `write_init_super`，0.90 即 `super0.c:839-866 add_to_super0()`：`dk->raid_disk = dinfo->raid_disk`、`dk->state = dinfo->state & (MD_DISK_ACTIVE|MD_DISK_SYNC)`、重算 `sb_csum`。候选的 `manage_add0()` 早已按这条链复刻（`--manage --add` 的 0.90 形状在 parity 里是绿的），grow 复用即可，不需要新的写侧模型。而 reshape 自己那一侧对非 external 元数据根本不碰盘上超级块：`Grow.c:3573-3582` 的分叉只在 external 时让 `reshape_super` 接管（`reshape_super()` 首句 `if (!st->ss->external) return 0;`），`child_monitor` 全程只读盘。

**三、0.91 是内核写的，mdadm 4.3 全树没有一处写它**

`drivers/md/md.c` 的 `super_90_store()`（1663-1671）在 `reshape_position != MaxSector` 时把 `minor_version` 抬到 91 并连带写 `reshape_position`/`new_level`/`delta_disks`/`new_layout`/`new_chunk`；mdadm 只在读侧认识它（`super0.c:615` 的版本判定、`super0.c:1125` 的 `0.91` 拼写）。所以候选“不写 super0 就没法进 0.91”这个担心不成立 —— g236 候选侧 `--examine` 照样读出 `Version : 0.91.00 / Raid Devices : 5`，与上游逐字同值。

**四、`(S)` 在这一族里是同一个内核窗口**

`super_90_validate()`（缓存的 md.c 1492-1551）首句就 `rdev->raid_disk = -1` + `clear_bit(In_sync)`，热加盘（`ev1 < mddev->events`）直接 `return 0` 留在 -1；抬进槽位靠 `remove_and_add_spares()` → `pers->hot_add_disk()`（md.c:10195-10220）。E4 的 `mdstat: … LE[4](S)` + `dev-LE slot=none state=spare` 两侧逐字同形（g236 的 E4 段零差异），与 38.5 的归因同源。

**五、`Need to backup …K` 的真实判据**

`Grow.c:3413-3423` 只看 `reshape.before.data_disks == reshape.after.data_disks`，与有没有 `--backup-file` 无关：相等时按 `blocks*32 < component_size && blocks < 16*1024*2` 翻倍（所以 D7/D8 与 E4 这类同盘数形状一个字都不打），不等时打 `Need to backup %luK of critical section..`（值是 `compute_backup_blocks()` 的 LCM 扇区数 / 2，`Grow.c:1207-1225`）。候选此前多挂了一枚 `--backup-file` 前提，那是为了对上 g120 C/D：1.x 不给备份时 `Grow.c:3346-3357` 的 `set_new_data_offset()` 成功就在 3400 `return 0`，确实到不了 `started:`。0.90 到得了 —— `getinfo_super0` 把 `data_offset` 写死 0、从不填 `space_before`/`space_after`（`super0.c:444`），`set_new_data_offset()` 只能在第一台就返 1（38.2 的 D5 即此），所以判据按元数据分成两支。

**g235（上游真值，`.state/g235/g235-up.txt`，235 行）逐支**：

| 支 | 命令（基线：0.90 raid5/4/parity-last，chunk 512K，component 32768K） | 上游 stderr | 立即态关键位 | 终态 |
|---|---|---|---|---|
| E1 | `--grow --add LE` | rc=1 `can only add devices to linear arrays` | 阵列不变 | 不变 |
| E2 | `--grow --raid-devices=5 --add LE` | rc=0 `added /dev/LE` + `Need to backup 6144K of critical section..` | `raid_disks=5 (4)`、`reshape_position=0`、`dev-LE slot=4 state=in_sync`、新盘 `0.91.00 / Raid Devices 5 / Events 6`、detail `0.91 + clean, reshaping` | `0.90.00 / Events 19 / raid_disks=5 / Array Size 131072` |
| E3 | 同 E2 + `--backup-file=/tmp/bk5.bkp` | 同 E2 两行 | `reshape_position=28672`、`sync_completed=7168 / 65536`、新盘 `0.91.00 / Events 7`、`backup-exists: yes` | 同 E2（`Events 19`、`131072`） |
| E4 | `--grow --level=4 --add LE` | rc=0 `level of /dev/md46 changed to raid4` + `added /dev/LE` | `mdstat: active raid4 LE[4](S) …`、`dev-LE slot=none state=spare`、新盘 `0.90.00 / Raid Devices 4 / Events 3` | 仍 `raid4 [4/4]`、LE 保持 spare |

6144K 这一值可复算：`ochunk/512 = 1024` 扇区、odata=3、ndata=4 → `LCM(3072, 4096) = 12288` 扇区 → `/2 = 6144` KiB，与候选 `reshape_backup_blocks()` 的入参同构。

**g236（候选侧，构件 `3b306401…`，`.state/g236/g236-ca.txt` 234 行）**与 g235 up 侧对拼，`diff` 只剩三处，E1 与 E4 两段（含 `(S)`）逐字全等：

| 处 | 上游 | 候选 | 定性 |
|---|---|---|---|
| 第 73 行（E2 stderr） | `Need to backup 6144K of critical section..` | 无 | 真缺口，即上面第五条的 `--backup-file` 误挂 → 已落码 |
| 第 85 行（E2 新盘 Events） | 6 | 7 | 立即态事件计数，待 g237 两侧各重跑一轮定性质 |
| 第 138 行（E3 立即态） | `reshape_position=28672 sync_completed=7168 / 65536` | `reshape_position=0 sync_completed=0 / 65536` | 重塑进度采样时刻，同 38.5 末段 |

E2 的终态（`[5/5]`、`raid_disks=5`、`Array Size 131072`、新盘 `0.90.00 / Events 19`）两侧逐拍全同 —— 候选把 0.90 的扩容真重塑跑完了，靠的是 README 已记在案的“无 `--backup-file` 时自建 `/run/mdadm/mdadm-grow-<name>.<pid>.backup`”有意偏差（`default_reshape_backup_path()`，现 `native.rs:24712-24719`），上游那一支则是把关键区写进 spare 盘（`Grow.c:3439-3456` 的 `d != odisks`）。

**落码面**（`native.rs`，构件 `e42cbbe7…`）：

| 站点 | 变更 | 依据 |
|---|---|---|
| `native.rs:26432-26481` | 0.90 的 grow 加盘从 mutation 里提到容量门之前，直接复用 `manage_add0()`；`Manage_subdevs` 失败按 `release:` 只回写级别 + 解冻，错误文案前置 `notes` | `Grow.c:3224-3231`、`3652-3663` |
| `native.rs:16645` | 新助手 `manage_change_texts()`：把 `ManageChange` 五型按 `verbose >= 0` 折成文案（`Message` 不受门槛、`Counted*` 受） | `Manage.c:682/719-727/1051/1175/1594-1596/1682` |
| `native.rs:26604-26643` | 0.90 缺备份门在数据盘数真的变化时先打 `Need to backup …K` 再报两行缺备份 | `Grow.c:3413-3423` 先于 `3444-3452` |
| `native.rs:26673` | `Need to backup` 的判据放宽成 `--backup-file || uses_super0` | 同上 + g235 E2、g120 C/D |
| 删除 | `super0_grow_write_gap()`（旧的整支拒词） | 上面第二、三条 |
| 单测 | `manage_change_texts_keeps_upstream_verbose_rules`（`native.rs:34736`，8 组断言） | — |

### 38.7 g237 的 E1–E6：一次把 0.90 加盘族钉死，顺带抓出重塑收尾的级别门

构件 `e42cbbe7…`（含 38.6 的四处落码）两侧各跑一轮，样本 `.state/g237/g237-090add-{up,ca}.txt`（360 / 362 行，E1–E6 六支 + 每支 base/立即态/终态三拍）。**前 252 行（E1–E5 全段）逐字全等**：本轮补上的 `Need to backup 6144K` 与“加盘排在容量门之前”都已生效，E5 那种 `--raid-devices=3 --add` 的错序也不再出现。

新增的两支是上一轮没覆盖的形状：

| 支 | 命令 | 上游真值（g237 up） |
|---|---|---|
| E5 | `--grow --raid-devices=3 --add LE`（缩容） | rc=1，四行按 `added /dev/LE` → `this change will reduce the size of the array.` → `       use --grow --array-size first to truncate array.` → `       e.g. mdadm --grow … --array-size …`；盘留在阵内 `LE[4](S)` + `slot=none state=spare`，新盘 `0.90.00 / Raid Devices : 4 / Events : 2` |
| E6 | `--grow --level=4 --raid-devices=5 --add LE`（raid5/4 → raid4/5 真重塑） | rc=0，stderr 只有 `added` + `Need to backup 6144K`，**没有 `level of … changed to raid4`**；终态 `active raid4 … layout=0`、新盘 `--examine` 无 `Layout` 行、`Events : 20` |

E6 那一行“没有 level changed”是关键：`Grow.c:1498-1512` 的 `switch (info->new_level)` 里 `case 0:` 落空到 `case 4:`，写的是 `re->level = info->array.level` —— raid5 → raid4 在三门没过时中间形态仍是 raid5，于是 `Grow.c:3163` 的 `reshape.level != array.level` 不成立，impose_level 整支被跳过。级别是重塑收尾后由 `Grow.c:3639-3644` 再施加的：

```c
	if (info->new_level != reshape.level) {
		…
		impose_level(fd, info->new_level, devname, verbose);
	}
```

而整段 3560-3645 属于 fork 出去的子进程（父进程早在 `Grow.c:3548` 返回），所以这条规则对 `new_offset` 快路与 monitor 路是同一条。候选原先只在 `takeover_reshape`（raid6 → raid5）上给 monitor 设 `post_level`，判据挂错，于是候选侧 E6 终态停在 `raid5 / layout=5` 并多一行 `Layout : parity-last`、`Events : 16`。落码改成按上游那句取判据（现 `native.rs:27051`，`if target_level != reshape_level` 之后才 `monitor.post_level = Some(target_level)`；另一处同判据在 `:26995` 决定要不要 fork 收尾子进程），构件 `9abb087e…`。

**上游自拼定性了 g236 剩下的两处残差。** 同一台 VM、同一个 `/sbin/mdadm.probe`、同一形状跑两遍（`.state/g235/g235-up.txt` vs `.state/g237/g237-090add-up.txt`），235 行里只差两行：新盘 `Events : 6` vs `7`（第 85 行）、`reshape_position=28672 sync_completed=7168` vs `=0 / 0`（第 138 行）。这两处连上游自己都复现不出来，与 38.5 的 `(S)` 窗口同源，属采样时刻而非写侧差异 —— g236 里候选-vs-上游的这两行因此不再是缺口。

### 38.8 g238：0.90 的 `--grow --size` / `--chunk` 首次两侧对拼，抓到两支真缺口

§5 原先把 `--size`/`--chunk` 一并算进 0.90 reshape 族的未取证范围（g232 只覆盖 `--level`/`--raid-devices`/`--layout`/`--data-offset`，g235/g237 只覆盖 `--add`）。本轮补十支（`.state/g238/g238-090geo-{up,ca}.txt`，基线 0.90 raid5/4/parity-last、chunk 512K、4×64MiB、`--size 32M`）：

| 支 | 命令 | 上游真值 | 候选（构件 `9abb087e…`） | 定性 |
|---|---|---|---|---|
| S1 | `--grow --size=16M` | rc=0 + `mdadm: component size of /dev/md46 has been set to 16384K`、`component_size=16384`、`Array Size 49152`、新态 `Events 2` | rc=1 + `raidman-mdadm: 超级块无效: /dev/LA 上没有有效的 md 超级块` | 真缺口 |
| S2 | `--grow --size=max` | rc=0 + `… has been set to 65024K`、`Array Size 195072`、立即态 `sync_completed=65536 / 130048` + `State : clean, resyncing`、终态 `Events 11` | 同 S1 那一句内部错误 | 同一缺口 |
| S3 | `--grow --chunk=64K`（无备份） | rc=1，两行 `Cannot grow - need backup-file`，**没有 `Need to backup …K`** | 逐字全等 | 印证 `Grow.c:3413-3423` 只看数据盘数 |
| S4 | `--grow --chunk=64K --backup-file=B` | rc=0、立即态 `chunk_size=65536 (524288)` | 逐字全等 | — |
| S5 | `--grow --chunk=512K`（与现值同） | rc=0、stderr 为空、`Events 1` | 多一行 `mdadm: /dev/md46: no change requested` | 真缺口 |
| T1 | E6 形状复验 | — | level/layout 差异全部消失 | `post_level` 修复生效；残差只有采样窗（终态 `Events 20` vs 17，候选两轮间 16/17 抖动） |
| T2–T5 | `--level=4 --raid-devices=5 --backup-file`、raid4→raid5、raid5→raid0、raid6/4→raid4 | — | 四支零 diff | `(6,4)` 那一支没有暴露第二个缺口 |

S1/S2 的根因在候选自加的门：`--grow --size` 段原先要扫成员超级块（`--size=max` 取各台 `data_size` 的最小值、给了具体值时拿它当上限），而 `array_base_superblock()` 走的是只认 1.x 的 `Superblock::read`。读上游那段（`Grow.c:1985-2165`）可以确认它**从不读盘上超级块**：`reshape_super()` 首句 `if (!st->ss->external) return 0;`（`Grow.c:871-872`），`sync_metadata()` 同样只对 external 生效（884-893）；容量由每台成员 sysfs `size`（`2042-2044`，返回值一个都不看）+ `SET_ARRAY_INFO`（`2093-2111`）交给内核，最后 `get_component_size(fd)/2` 读回来（`2151-2152`，`sysfs.c:433-457` 读 sysfs `component_size`）。上游唯一的 0.90 特例是 `2045-2071` 的 2TB 护栏，判据要 `get_linux_version() < 3001000`，取证内核上恒不成立。

S5 的根因更好笑一些：`mdadm.c:379-387` 把 `s.chunk` 定成 KiB（`parse_size()` 出扇区后 `/= 2`），`Grow.c:2173` 的“没得可改”门却拿它去比 `array.chunk_size`（字节），`Grow.c:2219` 又 `s->chunk * 1024` 换算回字节交给内核 —— 单位错配的结果是**只要给了 `--chunk`，这门几乎永不成立**，上游会继续往下走。真正决定要不要搬数据的是 `analyse_change()` 的三门（`Grow.c:1694-1702`），那里比的是换算回字节的 `new_chunk`；三门全过 → `backup_blocks = 0` → `Grow.c:3235-3279` 的捷径把 layout/raid_disks/chunk 三个写分支逐个再比一次，都不命中就只剩 `unfreeze(st); return 0;` —— 这才是 S5 那句空 stderr 的来历。候选此前按扇区同单位比较，两处都得改：`chunk_same` 按原样转写错配，`no_restripe_shape` 补上“形状数值上没变”这一支。

### 38.9 g239：容量段做完就该收工 —— 只给 `--size` 时上游根本不进 reshape_array

g238 的两处修复落码后（构件 `517d2ed4…`），本轮把十支一起复跑并补一支新形状（`.state/g239/g239-geofix-{up,ca}.txt`，基线同 g238：0.90 raid5/4/parity-last、chunk 512K、4×64MiB、`--size 32M`；U7–U10 换成同一组的 1.2 基线，只为确认修复没让 1.x 退化）：

| 支 | 命令 | 上游真值 | 候选 | 定性 |
|---|---|---|---|---|
| U1 | `--grow --size=16M` | rc=0 + `mdadm: component size of /dev/md46 has been set to 16384K`、`component_size=16384`、四台超级块 `Used Dev Size 16384 / Array Size 49152 / Events 2` | rc=1，两行 `Cannot grow - need backup-file`，`component_size` 仍 32768、`Events` 仍 1 | 真缺口 |
| U2 | `--grow --size=max` | rc=0 + `… has been set to 65024K`、立即态 `sync_completed=65536 / 130048` + `State : clean, resyncing`、终态 `Events 11`、`Array Size 195072` | 同 U1 | 同一缺口 |
| U3 | `--grow --size=32M`（与现值同） | rc=0 + `mdadm: /dev/md46: no change requested` | 逐字全等 | g238 修复生效，并反推出这一形状下上游 `GET_ARRAY_INFO` 的 `array.size` 就是 32768 |
| U4 | `--grow --chunk=512K`（与现值同） | rc=0、stderr 为空 | 逐字全等 | `chunk_same` 修复生效 |
| U5 | `--grow --layout=parity-last`（与现值同） | rc=0、stderr 为空、阵列一字不动 | rc=1，两行 `Cannot grow - need backup-file` | 真缺口 |
| U6 | `--grow --size=1G` | rc=1 + `mdadm: Cannot set device size for /dev/md46: No space left on device`、`component_size` 仍 32768、超级块 `Events 2` | rc=1 但两句是备份门文案、`Events` 仍 1 | 同一缺口 |
| U7–U10 | 1.2 基线四支（`--size=max` / `--size=16M` / `--chunk=512K` / `--size=1G`） | `set to 63488K` / `set to 16384K` / 静默 rc=0 / `No space left on device` | U8/U9/U10 逐字全等；U7 只差重塑在途的两处采样窗（`sync_completed=73480 / 126976` vs `65536 / 126976`、`LD` 那台 `Events 2` vs 3） | 无退化 |

U1/U2/U6 是同一个次序错误。候选把“0.90 又要动几何又没给 `--backup-file` 就先退”的门（照 `Grow.c:3444-3452` 转写的那道）排在容量段之前，可上游的容量段在 `Grow_reshape()` 自己身上（`Grow.c:1985-2165`），`reshape_array()` 要到 `Grow.c:2373` 才第一次被调用。更要紧的是 `Grow.c:2171-2181` 那道 “See if there is anything else to do” 门 —— 五个几何判据全命中就 `goto release`，所以**只给 `--size` 的命令行永远进不了 reshape_array**，`Need to backup …K`、关键区备份、fork monitor 一道都轮不到。U6 的 `Events 2` 正好是这一判据的反证：SET_ARRAY_INFO 失败（内核 `update_size()` 退 ENOSPC）之前，容量段已经逐台写过成员 sysfs `size`（`Grow.c:2042-2044`）并从 `release:` 解冻回 clean，超级块被内核多写了一次；候选原先撞门太早，`Events` 停在 1。U1 的 `--size=16M` 与 U3 的 `--size=32M` 也一起说明 `Grow.c:1985` 的进入条件读的是 `array.size`（`GET_ARRAY_INFO`，KiB）而不是候选原先自算的上限。

修法两条：把容量段整体抽成 `grow_apply_size_section()`，在 `geometry_matches_current && size_will_apply` 时先 `freeze_array()`、只跑容量段、再 `unfreeze_array()` 收工（对应 U1/U2/U6）；`shape_keeps_values` 的 layout 项由“给了 `--layout` 就算形状变更”改成 `(!layout_set || reshape_layouts_equal)`（对应 U5）。后者的依据是 `analyse_change()` 三门（`Grow.c:1696-1702`）比的是 before/after 布局是否相等，同值时 `backup_blocks = 0`，而 `Grow.c:3229-3280` 捷径里的 layout 写分支还要求 `info->new_layout != array.layout`（`Grow.c:3246-3248`）—— 一个字都不会打。

一处刻意保留的位置差异：上游 `Grow.c` 全程不读 `c->test`（`mdadm.c:874/953/1036/1404` 只设不读），也就是 `--grow … --test` 在上游是真会改阵列的；候选的 grow 早已有 `--test → grow test passed` 的约定并有 parity 覆盖，所以 size-only 那一支排在 `--test` 短接之后，`--grow --size=… --test` 仍只验证、不动容量。

### 38.10 g240：两处落码的逐字复验 —— 658 行只剩三行重塑在途的 `Events`

新构件（首建 `1ef2e92d…`）推进 VM 只跑 ca 侧（`.state/vm-g240-drive.sh` 复用 `.state/vm-g239-geofix.sh` 这支探针，环境重置序列与 g239 完全一致，所以 up 参照直接沿用 `/tmp/g239/g239-geofix-up.txt`），产物 `.state/g240/g240-geofix-ca.txt`（658 行）：

| 支 | 落码前的差异（38.9 表） | g240 结果 |
|---|---|---|
| U1 `--size=16M` | rc=1 两行 `Cannot grow - need backup-file`、`component_size` 没动 | 与 up 逐字全等：rc=0 + `mdadm: component size of /dev/md46 has been set to 16384K`、`component_size=16384`、四台超级块 `Used Dev Size 16384 / Array Size 49152 / Events 2` |
| U2 `--size=max` | 同 U1 | rc=0 + `… set to 65024K`、立即态 `sync_completed=65536 / 130048` + `State : clean, resyncing`、终态四台 `Events 11` 全等；**唯一残差**是立即态 `-examine` 的 `LA` 那台 `Events` 2（up）/ 3（ca） |
| U3 `--size=32M` | 已全等 | 仍全等（`no change requested` 那一支走的是 `geometry_matches_current && !size_will_apply`，本轮没碰） |
| U4 `--chunk=512K` | 已全等 | 仍全等 |
| U5 `--layout=parity-last` | rc=1 两行 `Cannot grow - need backup-file` | 与 up 逐字全等：rc=0、stderr 空、`component_size/layout/Events` 一字不动 |
| U6 `--size=1G` | rc=1 但两句是备份门文案、`Events` 停在 1 | 与 up 逐字全等：rc=1 + `mdadm: Cannot set device size for /dev/md46: No space left on device`、`component_size` 仍 32768、四台超级块 `Events 2` |
| U7–U10（1.2 基线） | U7 两处采样窗，其余全等 | U8/U9/U10 全等；U7 残差为立即态 `LC`/`LD` 两台 `Events` 2（up）/ 3（ca），g239 那一轮同支差的是 `LD` 一台、`sync_completed` 也差一截，本轮 `sync_completed` 反倒对齐了 |

三行残差是同一类，且不是侧差：`--size=max` 之后内核要跑一整场 resync，`super_90_store`（1.x 是 `write_super` 的工作队列）按各盘 resync 进度逐个回写超级块，`Events` 落到 2 还是 3 取决于探针那一拍是在哪台盘回写之后读的。g239 与 g240 两轮里同一支的残差盘位都不一样（U7 从 `LD` 一台变成 `LC`/`LD` 两台，U2 从“无差异”变成 `LA` 一台），而每轮的终态拍（`-f`）都全等 —— 与 38.5 给 `(S)` 的归因同一条判据。

一处必须记在案上的取证断点：`1ef2e92d…` 之后跑了 `cargo fmt --all`，rustfmt 只重排了我新加的那几行，但二次构建（`dacb5936…`）的字节变了（源码行号内嵌串跟着漂移），严格讲 g240 的绿灯属于 `1ef2e92d…`。六支同形状已由 parity-v70 用 `dacb5936…` 重新两侧对拼（`grow-090-size` / `-size-max` / `-size-same` / `-chunk-same` / `-layout-same` / `-size-enospc`），闭合口径以 parity-v70 为准。

### 38.11 0.90 reshape 族的收口判定：CLI/sysfs 面已走完，断电面判为不可行

§35.7 当年给这一族写的解除条件是“先跑一轮 0.90 专用探针（至少 `--size` 增大、`--raid-devices` 增盘带 spare、6→5 减盘带/不带 `--backup-file`、`--layout`、`--chunk` 五族两侧真值）”。五族到本轮全部有两侧真值：

| 35.7 列出的族 | 取证轮 | 结论 |
|---|---|---|
| `--raid-devices` / `--layout` / `--level` / `--data-offset` | g232 D1–D8（516/516 行，唯一两对 `(S)` 已按 38.5 归内核） | 已闭，入 parity 八支 `grow-090-*` |
| `--add`（含带 spare 的增盘） | g235 上游真值 + g236/g237 两侧对拼 | 已闭，入 parity 三支 `grow-090-add-*` |
| `--size` 增大 / `max` / 同值 / 越界 | g238 S1/S2 + g239 U1/U2/U3/U6 + g240 复验 | 已闭（38.9/38.10），入 parity 四支 `grow-090-size*` |
| `--chunk` 同值 | g238 S5 + g239 U4 | 已闭（单位错配按上游原样转写），入 parity 一支 `grow-090-chunk-same` |
| `--layout` 同值 | g239 U5 + g240 | 已闭（三门比 before/after 布局），入 parity 一支 `grow-090-layout-same` |

**没走完、且判定为不可行的一支：半截中断之后的续做与回滚**（`--grow --continue`、`--assemble --update=revert-reshape` 在 `minor_version > 90` 的 0.90 阵列上）。候选侧站点是 `native.rs` 的 `MemberUpdate::Gap`（`revert-reshape` 那一支，返回 `Unsupported` 而不是伪装上游文案）；上游要做的事情是实打实的：`Grow_continue_command()`（`Grow.c:4985-5185`）→ `Grow_continue()`（`Grow.c:5187+`）→ `restore_backup()`（`Grow.c:37-95`，校 `md_backup_data`/`md_backup_data-2` 的 magic 再把关键区搬回去）把关键区从备份载体搬回盘尾，而 0.90 的在途标记由内核回写（`super0.c:143`/`452`/`626`/`633` 读的 `minor_version > 90 && (reshape_position + 1) != 0`，`write_init_super0` 只会写 90，见 `super0.c:783`）。

判为不可行的三条理由：

1. **两侧没有可比的现场制造手段**。要复刻的是“重塑跑到第 N 个条带时进程消失”，而候选与上游的备份载体本就不同（38.2 ①：上游写 spare 盘，候选写自造 `/run/mdadm/mdadm-grow-<name>.<pid>.backup`）。在这种前提下把进程杀掉，两侧各自回滚各自的载体，逐字对拼只能证明“都能恢复”，证明不了候选的语义与上游一致 —— 取证价值近零。
2. **要接的不是门而是一整条搬数据链**。`revert-reshape` 在 0.90 上要同时改 `super0.c:401-470` 的读侧（`load_super0` 把在途 reshape 填进 `info->reshape_active`/`delta_disks`/`reshape_progress`）、盘尾 64KiB 之外的关键区搬运，以及 `Grow.c:5050-5160` 那一串“备份文件与阵列现状是否自洽”的判定；这不是 ≤S 成本，也与 parity 的 256MiB loop 面配合不良（重塑一场要等内核搬完）。
3. **parity 现有面已经不给它留后门**：0.90 grow 族第一次进全量套件就是 parity-v70（见 38.12），十七支全部是“做完或明确拒绝”的形状，没有半截态。若把续做硬接进候选，它只能靠自造备份文件说话，那正是 README 记在案上、要求显式声明的有意偏差被滥用的场景。

解除条件（写明，便于以后判定是否可以重启这一族）：

- 前置一：候选的无 `--backup-file` 关键区载体先改成上游那一条（`Grow.c:3439-3456` 的 spare 盘），使两侧“续做”读的是同一块盘上的同一份数据；
- 前置二：取证面能定格中间态 —— 例如把 `sync_speed_max` 压到极低让重塑几乎停滞（`--freeze-reshape` 那一条不行：它的两个读者都在 `Grow_continue()` 入参上、只在 ASSEMBLE 模式有效，且可到达形状下逐字与不加时相同，见 24.5），再 `kill` 掉 monitor 子进程，并能逐台读回 `minor_version` 与 `reshape_position`；
- 满足两条之后再开这一族，且第一次对拼的比较面应是“半截态的盘上超级块 + mdstat + `--continue` 之后的终态”，而不是 stderr 文案。

### 38.12 parity-v70：0.90 grow 族第一次进全量套件，820 例全绿

前面几节的探针轮次（g232/g235–g237/g239/g240）都是两侧对拼的取证面，固化面要等到套件。parity-v70（构件 `dacb59367db1d88ed0f0d159e23c7acf`，就是 38.10 里那个因 `cargo fmt` 行号内嵌串漂移而换过 md5 的新构件；上游侧仍是 `/sbin/mdadm.probe` md5 `3509e45abcfd7b27d330fb3d1f1acf2d`）第一次把这十七支带进全量：

- **计数**：`.state/parity-v70.txt` 的 `PASS` 行 **820**、`FAIL` 0、`KNOWN` 0，末行 `PARITY PASS: 820 cases`（`.state/parity-v70.txt:827`）。逐名比对 v69/v70 的用例集合：**新增 68、移除 0**，而 68 = 十七支 × 四行（`<name>-base-create` / `-base-detail` / `-stop` / 本体）；`grep -c grow-090 /tmp/names-parity-v69.txt` 为 0，说明 752 → 820 这一段的增量完全来自 0.90 grow 族，不是别处的用例漂移。十七支的归属：38.2 的八支、38.7 的三支 `grow-090-add-*`、38.9/38.10 落码的六支 `grow-090-size*`/`-chunk-same`/`-layout-same`（行号 368–435，见 `.state/parity-v70.txt`）。
- **六支新用例的两侧逐字**（`.state/parity-v70/mdadm-parity/{ref,candidate}/<name>.{exit,stdout,stderr,state,super}`，五类产物两侧全等；套件的 256MiB loop 面把 g239 在 64M 成员上的数字换算了过来）：

| 用例 | rc | stderr（两侧逐字相同） | 依据 |
|---|---|---|---|
| `grow-090-size`（`--size=16M`，现值 64M） | 0 | `mdadm: component size of /dev/md124 has been set to 16384K` | `Grow.c:2157-2161`；超级块 `Used Dev Size`/`Array Size` 随 `.super` 两侧全等 |
| `grow-090-size-max` | 0 | `… has been set to 261632K` | 261632K = 262144K − 512K，正好少一个条带，与 g239 U2 在 64M 成员上给 65024K 同一算式 |
| `grow-090-size-same`（`--size=64M` 与现值同） | 0 | `mdadm: /dev/md124: no change requested` | `Grow.c:1985` 的容量段进入条件不成立，落到 `mdadm.c:1647` 之后的 no-change 判定 |
| `grow-090-chunk-same` | 0 | 空 | `mdadm.c:379-387` 把 `s.chunk` 定成 KiB 而 `Grow.c:2173` 比字节，单位错配让 no-change 门不成立；改由 `analyse_change()` 三门 + 捷径里 `Grow.c:3246-3248` 的 chunk 写分支判定 → 静默 |
| `grow-090-layout-same` | 0 | 空 | 同上，layout 写分支要求 `new_layout != array.layout` |
| `grow-090-size-enospc`（`--size=512M` 装不进 256MiB 成员） | 1 | `mdadm: Cannot set device size for /dev/md124: No space left on device` | `size_change_error:`（`Grow.c:2123-2135`）；`component_size` 不变但超级块 `Events` 仍被内核 +1（g239 U6） |

- **同轮第一次在全量里跑起来的老用例**：`grow-090-nobk` 的两行 `Cannot grow - need backup-file` / `Please provide one with "--backup=..."`、`grow-090-spare` 的 `Need 1 spare to avoid degraded array, and only have 0.`、`grow-090-data-offset` 的三行（`level of … changed to raid4` → `Cannot update data_offset on this array` → `aborting level change`，正是 38.2 D5 那三行）、`grow-090-shrink`/`-shrink-bk` 的 `this change will reduce the size of the array` 三行、`grow-090-add-plain` 的 `can only add devices to linear arrays`、`grow-090-add-disks` 的 `Need to backup 6144K of critical section..` 也都两侧逐字相同。
- 于是 38.11 的口径从“只有探针”升级成“探针 + 套件”：0.90 reshape 族在 CLI/sysfs 面上既有 g232/g235–g237/g239/g240 的两轮对拼，也有 parity-v70 的固化面；仍留在保证范围之外的只有 38.11 那两条（无 `--backup-file` 的关键区载体、半截态续做）。

### 38.13 本轮门禁：`test-all` 六个步骤的绿灯在哪台机器上拿的

本轮改动面（`native.rs` 的 grow 容量段/同值几何、`cli.rs`/`md_ioctl.rs` 的配套、`mdadm-parity.sh` 的六支新用例、本文件与 README）在两个机器上分开跑齐 `scripts/test-all.sh` 的六步：

| 步骤 | 机器 | 结果 |
|---|---|---|
| `cargo fmt --all -- --check` | 主机 | 干净（零输出） |
| `cargo test --workspace --all-targets` | 主机 | **344 core + 6 server 全绿**，零告警。较上一轮的 335 多出 9 支，都在本轮 earlier 批次的落码里：`add_disk_slots_orders_by_dev_number_not_by_slot`（38.5 交盘序）、`takeover_disk_removal_trigger_matches_grow_c` / `remove_disks_for_takeover_keeps_one_sync_disk_per_group` / `takeover_layout_pair_matches_analyse_change_gates` / `raid0_to_raid10_matches_analyse_change_device_layout_cross_check` / `raid10_to_raid0_matches_analyse_change_gates`（38.3 摘盘与三门）、`manage_change_texts_keeps_upstream_verbose_rules`（38.7 的级别门）、`create_count_and_layout_gates_follow_create_c`（cli，盘数/布局门）、`sysfs_init_requires_the_md_directory`（md_ioctl，第 37.4 节那道 `sysfs_init` 判据）；算上新写的 `assembly_slot_conflicts_follow_upstream_best_and_super0_guard`（它替掉了原 `assembly_rejects_ambiguous_roles_and_geometry`，那一支不减）才是 +10 个新函名 / 净 +9；38.9/38.10 的容量段与同值几何**没有新增单测**，它由 g240 的两侧对拼 + parity 六支接管 |
| `npm --prefix web` 的 typecheck / test / build | 主机 | `tsc --noEmit` 零错、**6 文件 19 例 vitest** 全绿、`dist` 构建成功 |
| `cargo build --workspace --release` | 主机 | 零告警；产物 md5 与 parity-v70 用的构件逐字节一致（`raidman-mdadm` `dacb59367db1d88ed0f0d159e23c7acf`、`raidman` `3d56cda361b8fee60d4f199de136b420`）——即 38.10 那个“构件断点”已合拢，套件绿灯与交付构件是同一二进制 |
| `scripts/cli-compat.sh` / `scripts/cli-hints.sh` | 主机 | **239 项 CLI 契约** + **4 项错误提示契约**全通过（不执行 mdadm，不受主机 md 层影响） |
| `scripts/e2e-api.sh` | **VM** | `API E2E 通过: 45 项检查`（驱动脚本 `.state/host-e2e-vm.sh`，guest 副本 `.state/vm-e2e-api-guest.sh` 与 `scripts/e2e-api.sh` 逐字节只差 `need cargo` 那一行注释，`SKIP_BUILD=1`） |

e2e-api 改到 VM 跑是环境原因不是代码原因：主机 md 层自 12-10 的 md47 重塑事故后始终卡死（`kworker/100:2+md_misc` 仍在 D 态，`kernel_param_lock` 被 `md_alloc` 持有，任何读 `/sys/module/*/parameters/*` 的进程进 D），本轮开头重查仍是同一形状（`/proc/mdstat` 还挂着 `md47 : broken raid1 loop9[1](F) loop8[0](F)`，`timeout 3 head -c 4 /sys/module/loop/parameters/max_part` 直接进 `D+ wchan=param_attr_show` 且 SIGTERM 有去无回）。逐层取证在 `.state/host-md-wedge.md`，只动 `grow()` 的代码与 `RAIDMAN_BACKEND=simulation` 的 e2e 面本身无交集。`RUN_DESTRUCTIVE_TESTS` 那一支（`scripts/integration-test.sh`，要真建 md）同理不在主机跑，本轮未执行。

### 38.14 文档侧收尾：行号引用归位与备份文件名的实质更正

纪律项“文档数字必须与盘上证据一致”在最后一步轮到文档自己：本轮复核开始时文中共 72 处 `<file>.rs:NNNN` 引用（52 `native.rs` + 12 `cli.rs` + 6 `superblock.rs` + 2 `md_ioctl.rs`），逐个对当前 tree 核过：**43 处按实测行号归位、29 处本就未漂移**（本节之外改写后是 74 处，多的两处来自把 `superblock.rs` 里两个“一个前缀带三个行号”的引用拆成了 `md_ioctl.rs` + `superblock.rs` 两段）。未漂移的那 29 处 = `cli.rs` 的 `reject_unsupported_options()`×5 + create 盘数/单盘/多盘门×7 + `native.rs:5233`×2/`12505`×2/`10842`×3/`5457`/`6080`/`8091`/`16645`/`18586`/`20961`/`26432`/`26604`/`26673`/`34736`。

| 归位的站点 | 首次记录 | `git HEAD` | 现 tree |
|---|---|---|---|
| `probe_assemble_member()` | 7746 | 9437 | 9593 |
| `reshape_restore_check()` | 9387 | 11371 | 11514 |
| `stop_array_at()` | 12518 | 15674 | 15859 |
| `open_bitmap_file()` | 10389 | 13269 | 13454 |
| `detail_platform()` | 17468 | 18361 | 18586 |
| `udev_block_in()`/`udev_block()`/`udev_unblock()` | 6464 | 8325 | 8462/8481/8504 |

漂移量分两段：HEAD → 现 tree 是本轮 `grow()` 容量段与同值几何带来的 +1681 行（`native.rs` 33102 → 34783，`git diff --stat` 记 2132 新增 / 451 删除），使 HEAD 之后的每个站点后移 143–225 行；更早章节首次记录时这个文件还要再短 1.5–2 千行。§1 因此新增第 4 条把口径写死：行号是记录那一轮的快照，语义锚点是同一句里的函数名。

**一处不是行号的实质更正**：README 与本文原先把候选自造的关键区备份写成 `/run/mdadm/<name>-<pid>.backup`，而 `default_reshape_backup_path()`（现 `native.rs:24712-24719`）落的是 `/run/mdadm/mdadm-grow-<name>.<pid>.backup`（只有 `/run/mdadm` 建不出来才退回 `/tmp`）。已按代码与 parity 现场改为真名（README.md 的 0.90 段、README.zh-CN.md 的 `--grow` 行、本文 §5 综述段 / §5 第 277 行 / §7.1 第 340 行 / 38.7 / 38.11）。

## 39. 交叉打包四个 Linux 目标：两处只在非 glibc 上才暴露的 libc 差异（v0.1 打包轮）

v0.1 要把同一套源码打成 aarch64-gnu / armv7-gnueabihf / x86_64-gnu / x86_64-musl 四枚压缩包
（`scripts/build-release.sh`，产物与校验值在 `release/`，发布说明见
[docs/release-notes/v0.1.md](release-notes/v0.1.md)）。打包本身不改兼容行为，但把两个一直埋在
宿主工具链里的假设打穿了，都值得留案：

### 39.1 环境与 aarch64 target 的残缺安装

构建机原本只有 `x86_64-unknown-linux-gnu` 一个 target，也没有任何交叉 gcc / musl-gcc / docker。
apt 侧装 `gcc-aarch64-linux-gnu`、`gcc-arm-linux-gnueabihf`（均 15.2.0）、`musl-tools`（1.2.5），
`rustup target add` 补三个 target。aarch64 那一步先报错：`detected conflict: '…lib/rustlib/aarch64-unknown-linux-gnu/lib/libaddr2line-….rlib'`
并整体回滚。查该目录只有 62 个文件且**没有 `libcore`/`libstd`/`liballoc`**——是一次残缺安装留下
的残留文件，不是真冲突；该 rustup 版本不支持 `component add --force`，`component remove` 又说未安装，
最后直接重跑 `rustup target add aarch64-unknown-linux-gnu` 即补齐 7 个 core/std/alloc 文件（未删任何
文件）。首轮 aarch64 构建报的 `E0463 can't find crate for core` 同源。

### 39.2 `ioctl` 的 request 参数类型跟着目标 libc 走

musl 构建一次报出 24 处 `E0308: expected i32, found u64`，全在 `md_ioctl.rs` 的常量与调用点。取证
`libc-0.2.191`：`src/unix/linux_like/linux/gnu/mod.rs:18` 是 `pub type Ioctl = c_ulong;`，
`src/unix/linux_like/linux/musl/mod.rs:56` 是 `pub type Ioctl = c_int;`——`libc::ioctl` 的第二个
参数就是这个别名。本项目的 ioctl 号原先硬写成 `libc::c_ulong`，在 musl 下与形参不同型。
落码方式：常量继续在 `u64` 里按内核 `md_u.h` 的 `_IO` 位段算，最后 `(raw as u32) as libc::Ioctl`
（先降 `u32` 是因为 musl 侧是 `c_int`，直接 `u64 as c_int` 在 64 位常量上会编译报错），
`ioctl_request()` 与各常量的类型改成 `libc::Ioctl`，gnu 侧行为不变。

### 39.3 `strerror()` 文案：两种 libc 实测 133 项里 73 项不同

musl 下 3 项单测红：`default_metadata_probe_notes_gate_and_branch`（EBUSY）、
`load_super_gpt_reports_sector_size_failure_only_with_devname` 与
`examine_forced_external_metadata_keeps_rc_zero`（ENOTTY）。都是文本断言，不是行为差异。
取证：13 行 C（`.state/estr.c`，`.state/` 不入库）遍历 errno 1..133 打 `strerror(e)`，分别用
`gcc` 与 `musl-gcc` 编译执行（输出 `.state/estr-gnu.txt`/`.state/estr-musl.txt`），逐行对拼得
**73/133 项不同**，其中 41 项 musl 直接回 “No error information”（41、44–59、64–66、68–70、73、76、
78–83、85–87、109、117–120、132、133）。块设备与文件路径上本项目实际会碰到的 12 项：

| errno | glibc | musl |
|---|---|---|
| 5 `EIO` | Input/output error | I/O error |
| 12 `ENOMEM` | Cannot allocate memory | Out of memory |
| 16 `EBUSY` | Device or resource busy | Resource busy |
| 18 `EXDEV` | Invalid cross-device link | Cross-device link |
| 24 `EMFILE` | Too many open files | No file descriptors available |
| 25 `ENOTTY` | Inappropriate ioctl for device | Not a tty |
| 29 `ESPIPE` | Illegal seek | Invalid seek |
| 36 `ENAMETOOLONG` | File name too long | Filename too long |
| 40 `ELOOP` | Too many levels of symbolic links | Symbolic link loop |
| 75 `EOVERFLOW` | Value too large for defined data type | Value too large for data type |
| 95 `EOPNOTSUPP` | Operation not supported | Not supported |
| 122 `EDQUOT` | Disk quota exceeded | Quota exceeded |

上游参照二进制跑在 glibc 上，兼容层的文本就得以 glibc 为准，所以 `md_ioctl.rs` 末尾加了一张
musl-only 的表（12 条 `b"…\0"` 静态串）。关键的一处是文本有**两道入口**：`md_ioctl::strerror()`
自己调 `libc::strerror`，而 `native.rs` 的 `os_error_text()` 用的是 `io::Error` 的 Display（Rust std
内部也是 `strerror_r`）。只覆前一道时 3 项仍然红，补上 `io_error_text()` 后 musl 侧 344 + 6 全绿。
表外 errno 回落目标 libc 自身，不伪装。

### 39.4 为什么这两处要做成“行号中性”：构建对源文件行号敏感

gnu 侧的发布包必须仍然是 parity-v70 验收过的那枚二进制，而本轮实测发现：`cargo build --workspace
--release --locked` 一侧可精确复现 `raidman-mdadm` md5 `dacb59367db1d88ed0f0d159e23c7acf` 与
`raidman` `3d56cda361b8fee60d4f199de136b420`（`git checkout --` 后重建逐项全等），但**只要源文件行号
漂移，产物就变**：在 `md_ioctl.rs` 里插两行空行，md5 立刻变 `6e0ba238…`。原因是 panic 定位元数据带
`file:line`，二进制里就存着行号。因此交叉改动被逐次逼成最小形态，中间三个版本都因“顺手重构”挨了坑：

| 尝试 | 行号漂移 | gnu 产物 md5 |
|---|---|---|
| `IoctlNr` cfg 别名 + 长注释 | +64 | `405f4175…` ✗ |
| 改用 `libc::Ioctl` 压到恰好 22 行（但 rustfmt 又把 `let raw` 拆行） | +3 | `579d38bf…` ✗ |
| 空行实验 | +2 | `6e0ba238…` ✗ |
| 文案表首版（`if let` 块 + 尾部 `map_or_else` 重构，rustfmt 移注释/拆链） | +3 | `483dd599…` ✗ |
| 定稿：22 行常量块 + 216 行改 1 行 + 新函数追加在 `#[cfg(test)]` 之前 | 0 | `dacb5936…` ✓ |

定稿形态下 `git diff --numstat` 是 `md_ioctl.rs` 99/35（新增全部落在测试模块之前）、`native.rs` 2/2；
`diff <(git show HEAD:… | sed -n '223,1382p') <(sed -n '223,1382p')` 为空，即被改动区之后的每一行
行号都未动。另一处同样是“产物身份”而非代码问题：cargo 对 `target/<triple>/` 与 `target/` 会链出
不同文件（3 002 744 vs 3 002 760 字节，md5 `ccd1806e…` vs `dacb5936…`），所以 `build-release.sh` 对
宿主三元组刻意不加 `--target`。

### 39.5 本轮四个目标的门禁

| 目标 | 单测 | CLI 契约 | 备注 |
|---|---|---|---|
| x86_64-gnu | 344 + 6 ✓ | 239 + 4 ✓ | 与 parity-v70 同枚二进制；`cargo fmt --all -- --check` 零输出；clippy 本轮零新增告警（`md_ioctl.rs` 只剩 675/702/703/1347 四处既有告警，都在本轮改区 10–52/216/1383–1446 之外） |
| x86_64-musl | 344 + 6 ✓ | 239 + 4 ✓ | `.state/musl-final.log`；静态 ELF 直接在构建机跑，`--version` 正常 |
| aarch64-gnu / armv7-gnueabihf | 未跑 | 未跑 | 无 ARM 执行环境；仅 `file` 确认 `ELF 64-bit LSB pie executable, ARM aarch64` / `ELF 32-bit LSB pie executable, ARM, EABI5` |

md 层 820 例对拼仍只在 x86_64 VM 上对 glibc 版上游做过，musl 产物未重跑（理由与边界写在
v0.1 发布说明 §5）。本节不改任何兼容行为，因此 parity 计数不动。

## 40. 发布交给流水线后的第一次真跑：apt Recommends 坑与一处 glibc 下限误记（本轮）

§39 那四枚压缩包是在开发机上打并手工推的。本轮把它挪进 `.github/workflows/release.yml`（打
`v*` 标签触发，`publish` 用内置 `GITHUB_TOKEN`，不需要任何人工登录或 PAT），然后第一次真跑就红
了一半。

### 40.1 观测：run 48965768629

| job | 结论 | 失败位置 |
|---|---|---|
| `build linux-x86_64-gnu` | success | 含 `Gate the runnable targets`：344 + 6 单测 + 239 + 4 CLI 契约在 runner 自己链出的产物上全绿 |
| `build linux-x86_64-musl` | success | 同上 |
| `build linux-aarch64-gnu` | failure | step 9 `Package linux-aarch64-gnu`（即 `build-release.sh` 里的 `cargo build`） |
| `build linux-armv7-gnueabihf` | failure | 同上，同一位置 |
| `publish release/ archives` | skipped | `needs: cross-build`，按设计不部分发布 |

公开可读的只有 `/actions/runs/{id}/jobs`（步骤名 + 结论）；`/actions/jobs/{id}/logs` 返 403、
`/actions/jobs/{id}/annotations` 返 404，未登录拿不到 stderr 文本——这决定了 40.3 最后一条改进。

### 40.2 根因：交叉链的 libc-dev 是 Recommends，不是 Depends

本机 `apt-cache depends gcc-aarch64-linux-gnu`：

```
  Depends: cpp-aarch64-linux-gnu
  Depends: gcc-15-aarch64-linux-gnu
 |Recommends: libc6-dev-arm64-cross
  Recommends: <libc-dev-arm64-cross>
```

`gcc-arm-linux-gnueabihf` 同构（`libc6-dev-armhf-cross`）。也就是说 Debian/Ubuntu 的交叉 gcc 只保证
有 cc1，**目标系统的 `crt1.o`/`libc.a`/头文件在 Recommends 里**。流水线那句
`apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu` 因此装出一套链不动 Rust 可执行
文件的交叉链，而两个宿主 x86_64 job 不受影响（镜像里 `libc6-dev` 本来就全）。开发机当初用默认
`apt-get install -y`，带进了 `libc6-dev-{arm64,armhf}-cross 2.43-2ubuntu2cross1`，所以 §39 那四轮本地
构建全绿——“开发机比 runner 多一个 recommends 包”这类差异只在流水线首次真跑才敲得出来。

### 40.3 修法与顺手加的两条断言

- 矩阵里把 `-dev` 包写显式：`apt: gcc-aarch64-linux-gnu libc6-dev-arm64-cross`、
  `apt: gcc-arm-linux-gnueabihf libc6-dev-armhf-cross`（`--no-install-recommends` 保留）。
- 新增 `Assert the packaged ELF machine matches the target`：从归档里抽 `bin/raidman` 与
  `bin/raidman-mdadm`，`readelf -h` 的 `Machine` 必须匹配矩阵声明（`AArch64` / `ARM` /
  `X86-64`）。这是把 §39.5 里“仅 `file` 确认架构”那条搬进流水线，两枚 ARM 至少不是零断言。
- 打包步骤 `2>&1 | tee "$RUNNER_TEMP/build-<slug>.log"`（配 `set -euo pipefail`，否则 `tee` 会吞掉
  退出码），另加一枚 `if: failure()` 步骤把尾部 60 行写进 `$GITHUB_STEP_SUMMARY`：job summary 在无
  登录的公开页面上也能读，下次红起来不必先解决“怎么拿日志”。

### 40.4 glibc 下限：2.43 是构建机的版本，不是产物的门槛

上一轮文档写的“`*-gnu` 包要求目标机 glibc ≥ 2.43”是从“构建机是 Ubuntu 26.04”直推出来的，实测
错（过严）：

```sh
objdump -T target/release/raidman-mdadm | grep -oE 'GLIBC_[0-9.]+' | sort -V -u | tail -1
# GLIBC_2.39
objdump -T target/release/raidman-mdadm | awk '/GLIBC_2\.39/{print $NF}' | sort -u
# pidfd_getpid  pidfd_spawnp
```

x86_64（宿主）、aarch64、armv7 三组共六枚二进制（`raidman` + `raidman-mdadm`）都是同一对符号
封顶，它们来自 Rust std 的 pidfd spawn 路径；`readelf -d` 里没有 `DT_RELR`、`readelf -V` 里也没有
`GLIBC_ABI_*` 标记，所以运行门槛就是该符号版本下限 2.39（Ubuntu 24.04 / Debian 13 / Fedora 40 起），
而不是构建机的 2.43。这条纠正有一枚现成的交叉证据：run 48965768629 的 ubuntu-24.04 runner（glibc
恰好 2.39）在**它自己链出的 x86_64-gnu 产物**上跑完了全部单测与 CLI 契约——若下限真是 2.43，
这些 job 根本跑不起来。已同步修 `scripts/build-release.sh` 的 `GLIBC_NOTE`（会写进包内
`BUILDINFO.txt` 与 `INSTALL.md`）、双语 README 的预编译包小节、v0.1 发布说明 §5/§6。

### 40.5 本轮的门禁

Rust 源码零改动（只动 `.github/workflows/release.yml`、`scripts/build-release.sh` 的一句提示字符串
与三份文档），所以 `target/release/` 两枚二进制 md5 仍是 `dacb5936…`/`3d56cda3…`；重打四枚压缩包
只是让包内 `BUILDINFO.txt`/`INSTALL.md` 跟随新的 glibc 说法与新的构建提交，`release/SHA256SUMS`、
`release/MD5SUMS` 同步重生。两个 workflow 文件 `yaml.safe_load` 通过，所有 `run:` 块以代入矩阵
变量后的形式 `bash -n` 通过。parity 计数仍不变：本轮不触及任何兼容行为。

### 40.6 修好之后的 run 48967357994

同一标签重推后五枚 job 全绿：四枚 `cross-build`（每枚 17 步，包括新加的 ELF 机器断言，两枚
ARM 这次过得了链接）与 `publish`（8 步）。GitHub Release 由流水线创建：
<https://github.com/TechWander/RaidMan/releases/tag/v0.1>，六个附件。

资产身份用 GitHub 自己算的校验值对拼（REST `releases` 响应里的 `assets[].digest`）：四枚
`tar.gz` 的 sha256 与 `release/SHA256SUMS` 逐行相等；两枚 sums 文件自身的 sha256
（`dde2e71d…` / `6b88d1a2…`）也与附件 digest 一致，即下载到的校验文件就是仓库里那一份；
另外实地拉了一枚 `raidman-v0.1-linux-x86_64-gnu.tar.gz`（4 713 621 字节），本地 sha256
`96ab93ec…` 与记录相同。标签 `v0.1` 现指向 `aeedf2f`（注解对象 `91009017`），gitee 与 github
两端的 `main` 与 `v0.1` 完全一致；gitee 侧没有 release 页，四枚压缩包 + 两个校验文件在仓库
`release/` 目录里（`git ls-tree -r -l HEAD release/` 可看到六个 blob 的字节数）。

