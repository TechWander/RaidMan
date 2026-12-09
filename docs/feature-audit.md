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
| g6 | 功能覆盖 | `--detail-platform`、`--auto-detect`、cluster/PPL | 明确拒绝 | 低：依赖 Intel RST/BIOS RAID 与集群锁管基础设施，本项目不声称支持 external/cluster | L | 部分落地：`--auto-detect` 模式与 `--monitor` 的 AutoDetect 派发已按 `mdadm.c`/`Monitor.c` 实现；`--detail-platform`（IMSM 能力）、cluster/PPL 保持明确拒绝 |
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

唯一保留的已知边界是 `PARITY-GROW-SHRINK`：减少 `raid-devices`（RAID6→RAID5）不在范围内。

## 5. 已知缺口与再评估条件

| 缺口 | 现状 | 触发再评估的条件 |
|---|---|---|
| ~~>100 GiB 设备上上游自动启用 internal write-intent bitmap~~ | **已关闭**（v19–v20）：`--bitmap=internal`/`<路径>`/`none` 在 create/build/grow/assemble 四个入口落码，位图空间按上游 `choose_bm_space()`，>100 GiB 的自动启用同样复刻 | — |
| ~~`/dev/md/<name>` 自动装配命名~~ | **已关闭**（v30–v32）：取名、节点创建、`/run/mdadm/map` 读写与 `--stop`/`--detail --scan` 的按 map 取名都已实现 | — |
| ~~`--incremental <dev>` 主链~~ | **已关闭**（本轮）：`Incremental.c:49-644` 的门序、5a/5b、`count_active`/`enough` 启动判定、`--export` 三行与退出码都已落码，`IncrementalScan()` 改按 `/run/mdadm/map` 遍历；真值见第 9 节 | container 分支（external metadata）仍在 7.1；POLICY 行的**生产端**与消费端的 `auto=` 已关闭（见第 12、13 节），`action=`/`domain=` 两支也已关闭（本轮，见第 25 节） |
| ~~`--update` 各子动作~~ | **全部已关闭**（v29–v31 + 本轮）：1.x 的 `uuid/name/homehost/super-minor/resync-byte/ nopdl summaries` 与 0.90 的对应子动作、`metadata`（0.90→1.0 现造超级块）、`byteorder`、**`revert-reshape`**（两支全复刻，含 `--invalid-backup` 捷径与 `delta_disks` 的无符号比较，见 24.4）都已按上游文案与退出码落码；cluster 专用的 `nodes`/`home-cluster` 也已关闭（见第 28 节）；**MANAGE 侧的 `--re-add --update=devicesize/bbl/no-bbl/force-no-bbl` 四值也已关闭**（`apply_readd_devicesize`/`apply_readd_bbl` 复刻 `super1.c:1366-1427`/`1484-1495` 的三支，走 `update_super1`+`store_super` 落盘，见第 29 节）；本轮再把 `--update=byteorder` 与 `--metadata` 的互斥改为按 argv 顺序判定（上游 `mdadm.c:757` 在 `case 'U'` 处读 `c.metadata`，见 30.1） | 靠备份文件搬数据的 reshape 续做场景需要断电用例 |
| ~~`--prefer=<子串>` 的显示名选择~~ | **已关闭**（本轮，见第 29 节）：`map_dev_preferred()`（`lib.c:276`）按 preferred 桶（`/dev/md/` 前缀或 `strstr(name,"/值/")`）取最短、命中不了回落 regular 最短的语义，已接进 `--detail`（含 `--brief`/`-v`/`--scan`）、`--query`、`--monitor`；VM g174 T1–T7 两侧逐字全等 | — |
| 减少 `raid-devices` 的收缩 reshape | 明确拒绝，parity 唯一保留的 `PARITY-GROW-SHRINK` | 需要新的关键区备份/回滚语义与断电用例 |
| 0.90 阵列的加盘（`--manage --add` 与 `--incremental` 备盘） | 读侧逐字全等（候选 `--examine` 能吃上游写的 0.90 盘），写侧只认 1.x 超级块样本，因此报“没有可用的 1.2 持久超级块”退 1；parity 登记 `PARITY-MANAGE-090`（`inodom-90`/`manage-add090`），域门由 `inodom-90-domain` 逐字钉住，见第 27 节 | 出现真需要 `add_to_super0` 写侧的场景（多盘扩容、故障盘替位），且已有断电与事件序用例 |
| `--create -v --force <busy>` 的元数据回退链（g178 M-L） | 上游 `Create.c`/`Examine.c` 先试 `Examine_super(devlist[i], ...)` 失败后 fallback to creation via node 行。候选仅 `--force` 进入创建，相关 `Fail to create mdX ... fallback to creation via node.` 两行未落（上一轮盘点报的 🔍-A/🔍-B1 另一半）。本批已先修 `--build -v` 多打 `size set to` 那一侧（见第 31.5 节） | 需先完成 M-L 现场探针（在 busy 的 loop上先 `mdadm --create --force` 两侧抓 stderr）与 `create_mddev`/sysfs `new_array` 接口小面，才能验证 fallback 文案 |
| reshape 进度面板 / monitor 事件流（g1、g2） | 未实现；但 f4 的停滞记录与 f11 的速率序列已经把跨进程采样供出来了 | 下一轮优先：只差读侧聚合（时间序列 API）与前端订阅 |
| grow 对“数据不搬”的级别变化仍跑完整 suspend/checkpoint 协议 | 每次 grow 多三次 `suspend_*` 写（实测 ~20ms，小于轮间噪声）；上游在 `backup_blocks == 0` 时早退 | 先有断电/断点恢复的专项用例（而不是只靠 parity）才值得改，见第 6 节第 6 条与 `docs/perf-comparison.md` 3.7 |
| ~~集群位图（`--homecluster`/`--nodes`/`--update=nodes`/`--update=home-cluster`）~~ | **已关闭**（本轮，见第 28 节）：`write_bitmap1`/`write_bitmap0` 逐槽写、`is_bitmap_dirty`、`UOPT_NO_BITMAP` resync 推回、空间门（nodes>254 拒绝）、读侧 Cluster Name 输出都已落码；PPL/IMSM external 仍拒绝 | PPL 需内核 sysfs ppl 属性；IMSM external 依赖 metadata 容器语义 |

## 6. 下一轮建议（保持收益/成本比排序）

本轮已把上一版的建议 3（错误提示分层）落地为 f10，并顺手补上了 audit 维度里缺的同步趋势（f11）：

1. **g2 monitor 事件流推送**（M）：事件源已在 `Monitor` 内成型，缺 SSE 广播与前端订阅；完成后
   Web 端可与 `--monitor --program` 的告警链路一致。
2. **g1 reshape 进度面板**（M，成本已下降）：`/var/lib/raidman/sync-speed.json` 里的
   `(at_unix, speed_kib)` 序列 + `sync_completed` 就是面板需要的时间序列，只剩读侧聚合与画图。
3. **把速率序列暴露到 API**（S）：`GET /api/arrays/:name/sync` 加 `speed_history`/`trend` 字段，
   `InspectionArray` 加同样的结论，让外部监控不必解析 CLI 文本。
4. **`raidman-mdadm --version` 与上游版本号语义**（S）：当前输出项目版本。**不建议**伪报
   `mdadm - v4.3`：依赖 `mdadm --version` 的脚本往往是在判定能力（如 cluster/PPL 支持），
   伪报会把“不支持”遮成“支持”；需要兼容时应新增显式开关而不是改默认输出。
5. **hint 子串表的覆盖扩展**（S）：表里只有 18 条，后续按真实工单补充；新增时必须同步
   `scripts/cli-hints.sh` 至少一条案例，避免提示文案被改成与错误正文无关的话。
6. **reshape 的 `No restriping needed` 早退路径**（L，本轮主动不做）：候选对“数据不搬”的纯
   级别变化仍跑完整的 suspend/checkpoint 协议，而上游 `Grow.c:3234` 在 `backup_blocks == 0`
   时写完几何就 `return 0`。实测代价是每次 grow 多三次 `suspend_*` 写（~20ms）。收益小于
   `docs/perf-comparison.md` 3.7 测到的轮间噪声（单轮差值 −38 到 +95ms），而且要改 reshape
   状态机的崩溃一致性语义，所以上线前需要专门的断电/断点恢复用例而不是只有 parity。

## 7. 上游功能全量盘点（盘点于 parity-v46 基线；第 13–24 节的增量已就地更新）

盘点方法：以上游 4.3 源码为枚举面（`mdadm.c` 的选项表 + 各 `*.c` 的入口函数），对每个未覆盖项
给出上游文件:行与候选站点。下面的行号均为本轮实测核对过的位置；候选一侧的 `native.rs` 行号会
随后续改动漂移，定位请以函数名为准。

### 7.1 明确拒绝（有代码站点，不是默默吞掉）

| 选项 / 能力 | 上游依据 | 候选站点 | 拒绝理由 |
|---|---|---|---|
| `--nodes=<n>` 的**集群运行时**（DLM/CSM 锁） | `Cluster.c` 锁管 + `mdadm.c` 的 OPT_nodes | `native.rs` 的 `write_bitmap1`/`is_bitmap_dirty`（已落盘格式，见第 28 节）；真正的锁在位图数据区，单机 loop 无法模拟 | cluster 位图的**磁盘格式**（逐槽写、`--update=nodes`/`home-cluster`、空间门、读侧 Cluster Name）本轮已关闭（第 28 节）；仍不做的只是跨节点 DLM/CSM 加锁本身 |
| `--update` 用于 grow/create 等不写超级块的模式 | `mdadm.c` 的模式门（`O(ASSEMBLE)`/`O(MANAGE)` 之外） | `cli.rs` 的 `validate_update()`（对齐 `mdadm.c:768-786`） | 上游在 assemble/incremental 与 manage 的 `--re-add` 三支改写超级块；候选同此——MANAGE 的 `--re-add --update` 只认 `devicesize`/`bbl`/`no-bbl`/`force-no-bbl` 四值（本轮关闭，见第 29 节），`--update` 配 `--add` 或非 re-add 退 1；grow/create 等模式仍按模式门拒绝，不伪装成 grow 能做的事。`--update=byteorder` 与 `--metadata` 的互斥按 argv 顺序判定（见 30.1） |
| `--path` + `--incremental --fail` | `Incremental.c` 的 subarray/path 用法 | `cli.rs:931-976` | 候选不做 container 子阵列增量装配 |
| `--consistency-policy` + `--create` | `Create.c`（仅 external/imsm 生效） | `cli.rs:931-976` | 不声称支持 external 元数据 |
| `--write-journal`、`--add-journal` | `Create.c`/`Manage.c` 的 journal disk 与 `mdopen.c` 的 devname 门 | `cli.rs:931-976` | 日志盘需内核 `journal/dev` 属性链，无真机验证 |
| `--sparc2.2` | `mdadm.c:1041`（only allowed with --examine） | `cli.rs:931-976` | SPARC 超级块布局不在范围 |
| `--write-zeroes` | `Grow.c` 的 reshape 前置清零 | `cli.rs:931-976` | 与关键区备份/断电恢复语义耦合，未有专项用例 |
| `--metadata=imsm\|ddf\|gpt\|mbr` 的持久阵列 | `super-imsm.c`/`super-ddf.c`/`super-mbr.c`/`super-gpt.c` | `native.rs:4183`（`cli.rs:2437` 把它们解为 `i32::MIN`，保证报同一句文案） | external/container 不在项目范围；MBR/GPT 只做读侧识别（create 的盘检） |
| `--detail-platform` | `Detail.c` 的 `platform_scan()`（需 IMSM metadata） | `native.rs:11741` | 依赖 Intel RST/BIOS RAID |
| ~~`--udev-rules` 带 POLICY 行~~ | `policy.c:479` 的 `policyline` + `836` 的 `generate_entries` | `native.rs` 的 `udev_rules()`/`udev_rule_entries()` | **已实现**（本轮）：解析、门序、1022 截断、`.temp` 落盘全部逐字节对齐，真值见第 12 节 |
| `--incremental --fail` 对 external 成员 | `Incremental.c` 的 container 分支 | `native.rs:12602` | 同上 |
| linear 的在线加盘 | `Grow.c`（同样不把它当常规路径） | `native.rs:14649` | 保留拒绝而不是猜内核行为 |
| 减少 `raid-devices` 的收缩 reshape | `Grow.c` 的 `delta_disks < 0` 路径 | parity `PARITY-GROW-SHRINK` | 需新的关键区备份/回滚语义与断电用例 |

### 7.2 解析期接受、执行期不分派（下一轮最应该收的口子）

| 能力 | 上游生效点 | 候选现状 |
|---|---|---|
| `--assemble --freeze-reshape` | `mdadm.c:674`；`Assemble.c:1186-1202`：`reshape_active` 且 `delta_disks <= 0` 时无 `--backup-file` 报 `Need a backup file to complete reshape of this array.`，有则 `array_state=readonly` + `Grow_continue(..., freeze_reshape)`；`Grow.c:3491` 打印 `Reshape has to be continued from location %llu …`，`Grow.c:3811` 直接 `exit(0)` | **已按上游定性**（本轮）：解析期五模式门按 `mdadm.c:671-674` 落码（`cli-compat.sh:387-391`）；备份门与 revert 补句在 `native.rs:10421-10449`。但 `c->freeze_reshape` 的两个读者都在 `Grow_continue()` 入参上（`Assemble.c:1200-1202`/`2183-2184`），可到达形状里加不加该旗标逐字相同（g143/g145 共 18 例 diff=0）——它在 1.x 上是死参数，缺口在 reshape 续做而不是 freeze 语义，见 24.5 |
| `--invalid-backup` | `mdadm.c:1088`；`Assemble.c:1877`（吞掉 `Grow_restart` 失败 → `continuing without restoring backup`）、`Assemble.c:700`（`revert-reshape` + `invalid-backup` → `UOPT_SPEC_REVERT_RESHAPE_NOBACKUP`） | **已关闭**（本轮）：备份扫描失败汇总两行、`--backup-file` 对第二行的抑制、以及只在 `if (!err)` 里才失效的那一支都在 `reshape_restore_check`（`native.rs:9387` 起）；换参那一支在 `Assemble.c:700-705` 等价处（`native.rs:7960` 的 `invalid_backup` 字段），真值见 24.2/24.4 |
| `--update=revert-reshape` / `--update=nodes` | `super1.c:1496-1578` 的 `update_super1()` | 两支都已关闭（本轮与上一轮）：`revert-reshape` 捷径支（`super1.c:1515-1524`，含 `delta_disks` 的 `__u32` 无符号比较）与普通反转支（对齐门两行、BACKWARDS 取反、`layout`/`chunk` 互换、`NEW_OFFSET` 三笔翻）全复刻（第 24 节）；`nodes`/`home-cluster` 走 `write_bitmap1` 逐槽写（第 28 节）。`MemberUpdate::Gap` 现在只保留给真正未接的“元数据 × update 取值”组合（如 0.90 上 `minor_version>90` 的 revert-reshape，`native.rs:9647`），不再覆盖 nodes |
| monitor 的 spare-group 迁移 | `Monitor.c:322` 的 `if (share && anydegraded)` → `try_spare_migration()`（1167）→ `check_donor()`（1037） | **已关闭**（本轮）：`native.rs` 的 `try_spare_migration()`/`choose_spare`/`move_spare()` 全链落码，`--oneshot`/`--no-sharing` 的 `spare_sharing=0` 门也在；真值见第 11 节 |
| `AUTO` 行策略子系统 | `config.c:783`/`1032`、`conf_test_metadata()`（`config.c:1165`）；`policy.c:425` `disk_policy()`、`593`/`602` 的 action allows | **AUTO 已关闭**：`superblock.rs` 的 `conf_test_metadata()` 已接进 `--assemble --scan`（`scan_assemble()`）与 `--incremental`（`incremental_assemble()`）两道门，`parse_auto` 的语法错误也在解析期退 2。**POLICY 行拆成两半**：生产端（`policyline()` 解析 + `--udev-rules` 规则生成）已关闭，见第 12 节；消费端的 **`auto=` 一支本轮已关闭**（`disk_paths()`/`disk_type()`/`pol_match()`/`pol_new()` 归一 → 与 AUTO 行同一份清单喂 `conf_test_metadata`），见第 13 节。**`action=`/`domain=` 两支本轮已关闭**：`policy_action_allows()`（`mdadm.h:1437` 起）被 `Incremental.c:593`/`602`、`Assemble.c:587`、`util.c:2139` 用作 re-add/force-spare 门，`devid_policy()` 的域被 `Monitor.c:1089` 用作迁移判据（见 9.2、11.1）；整条链**不依赖 libudev**。落码面（单轮扫掠 `policy_for_rules()`、五个消费端、`--path` 饼干、array_try_spare 门序与浮动 spare）与真值表见第 25 节；仅集群面的域消费（需真 dlm/corosync）仍不在范围 |
| `udev_block()` / `udev_unblock()` 的 `/run/mdadm/creating-<devnm>` | `udev.c:165`/`188`（**无 libudev 依赖**，只是一个 `O_CREAT\|O_RDWR, 0600` 的锁文件）；调用点 `mdopen.c:339`/`348`/`372`，配对 `Create.c:1032`/`1325`/`1331` | **已关闭**：`native.rs:6464-6520` 单槽语义与三处删除点都已复刻，parity 的 `snapshot_creating()` 把它拍成可比文件；`mdopen.c:173` 的“udev 不在位时 block_udev 归零”也在内 |
| `udev_wait_for_events()` | `udev.c:123`，调用点 `Monitor.c:364` | 不做：需 libudev；上游 `NO_LIBUDEV` 下自己也只是 `sleep` |
| `--assemble --scan` 与 super-user 门的先后 | `mdadm.c:1366-1371` 的 euid 门在 1458-1466 的 `--update`/`--backup_file` scan 门之前 | **已关闭**（本轮，见 30.2）：`native_dispatch` 的 scan 预检门曾抢在 `validate()` 之前，非 root 下会先报 “not meaningful with a --scan assembly.” 而不是 “must be super-user”；现用 `cli.rs` 新增的 `super_user_denied()` 把预检门限定为只在 super-user 门能过（root）时才进，root 路径逐字节不变 |

### 7.3 不链进 mdadm 的上游程序（不属于兼容入口范围）

`raid6check`、`test_restripe`（`restripe.c` 自带的 `main`）、`swap_super`、`probe_roms` 在
`Makefile:203`/`242` 里是独立二进制，部分发行版默认不装。候选不声称兼容这些命令，也不把
它们的输出塞进 `raidman-mdadm`。

### 7.4 `restripe.c` 的真实链接面（更正 “restripe 未实现” 的旧说法）

链进 mdadm 主体的只三个函数：`geo_map()`（`restripe.c:36`）、`save_stripes()`（542）、
`restore_stripes()`（712），调用点全部在 `Grow.c:4276`/`4854`/`4869`，用途是 reshape 关键区备份，
不是数据搬迁。数据搬迁由内核 `md/raid5` 自己跑；`Grow.c:2001` 显示上游自己也不支持 RAID0 的
组件容量变更（`Component size change is not supported for RAID0`），候选在同一位置拒绝。因此
候选已覆盖 `restripe.c` 在 mdadm 路径上的职责，无需引入独立 restripe 实现。

## 8. 最终验证基线（2026-12-09）

构件：`target/release/raidman-mdadm` md5 `4d7e980c55960f3620af2d997cbabaa4` /
sha256 `c4923bb35ccf80e37c40a6133de7b15bf192b1a7780fade57725c4168d49a072`；
`target/release/raidman` md5 `b3e44f671cc765fab5a7af60533bc03a` /
sha256 `a4aa1cc204d1b080053f2da8a8c57cfd04fdc755d3b9e96f31f89647b142dd8d`。
本批全量 parity-v62 与 g178 取证跑的就是这两个文件（VM
`/tmp/raidman-mdadm`，部署后 md5 回校一致为 `4d7e980c…`）；上一基线
构件是 `79054e12…`（第 30 节 `--update=byteorder` argv 顺序与 `--assemble --scan`
super-user 门序），本批在其上落第 31 节六支后重编译得到 `4d7e980c…`（`cargo build
--workspace --release` 可复现）。bench-v23 的样本仍是更早构件所测：本批六支都只
影响 examine-brief 的 O_DIRECT 打开、monitor banner/range/重复赋值、build `--verbose`
的 `size set to` 抑制与 `--incremental --run --scan` 的 KNOWN 登记，不在 bench 任何
热点循环里，故 bench 场景行为等价、下表计数原样沿用。
上一版基线记的是 parity-v51（构件 `a19bee86…`）与 bench-v22。`a19bee86…` 之后落的是 reshape
批次（第 24 节）与 POLICY/集群位图批次（第 25–28 节）：`Grow_restart` 的盘尾备份还原扫描与失败汇总两行、`start_array` 的
`Need a backup file` 门（含 revert 补句）、`--update=revert-reshape` 两支（含 `delta_disks` 的
无符号比较）、assemble 失败路径的 `STOP_ARRAY`、`--detail` 对未启动阵列的 sysfs 回退，以及
`serialize()` 不再掩 `REPLACEMENT`/`NEW_OFFSET` 的写入侧回归修正；外加 parity harness 的多处
修正与新用例族（`res-*` 19、`incres-*` 5、`clu-*` 20、`flo-*` 9 等）。用例集从 **551** 涨到
**623**（+72）；第 29 节再加 `--prefer`（`prefer-*` 6 例）与 MANAGE `--re-add --update` 四值
（`readd-devicesize-*`／`readd-bbl-*`／`readd-nobbl-*`／`readd-forcenobbl-*`／`readd-force-active-*`
族共 42 例），用例集到 **671**（+48，仍未删旧例）；第 30 节再加 `assemble-byteorder-first`／`assemble-byteorder-meta-first` 2 例，用例集到 **673**；第 31 节再加 `brief-examine-*` 4／`monitor-banner-*` 3／`monitor-increment-*` 4／`monitor-repeat-*` 4／`build-verbose` 1／`inc-run-scan-known` 1，用例集到 **691**。

- 全量门禁：`./scripts/test-all.sh` 退出码 **0**——
  `cargo fmt --all -- --check` 干净 → `cargo test --workspace --all-targets` **306 passed（core）+
  6 passed（server）**、**零告警** → 前端 typecheck/vitest（6 文件 19 例）/build →
  `cargo build --workspace --release`（**零告警**）→ `scripts/cli-compat.sh` **217 项**
  （本批非 root 与 VM root 各跑一遍，同为 217）+ `scripts/cli-hints.sh` **4 项** → API E2E
  **45 项检查**。
- parity 全量（VM，同机上游 4.3）：**691 案例 = 688 逐字节/语义一致 + 3 KNOWN + 0 FAIL + 0 未分类
  格式差异**（KNOWN 仍是 `grow-shrink`／`inodom-90`／`manage-add090`，新登记的上游段错误 `inc-run-scan-known`（`PARITY-UPSTREAM-CRASH`）无例命中，因候选有意不复制崩溃），产物 `.state/parity-v62.txt`、
  `.state/parity-v62/report.md`。`force-r6d-run.recovery` 两侧仍都是
  `yes`（第 22 节）。本批新增六支用例纳入严格比较（见第 31 节）。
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

- **`no RAID superblock on %s` 不是无条件打的**。`Assemble.c:296-305` 的次序是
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
  的 `native.rs:12616`、`load_super` 等价链的 `native.rs:12859` 等，逐处注释都标了上游行号），
  只保留两处必须比校验和的地方：`copy_regions()`（`superblock.rs:797`/`superblock.rs:2600`，
  对应 `super1.c:756-760` 与 `super0.c:306-349` —— 上游正是在 `copy_metadata` 里才比 csum，
  以至 `--dump` 对坏了 csum 的盘会先建好转储文件再失败，g90 D1）以及候选自有的 reshape
  检查点（`native.rs:390`，重写位区前要求成员超级块完好，上游无对应物）。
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
改成 `open_block_readonly_direct()` + `aligned_read()`（`superblock.rs:361/2477`）后与上游同口径。

### 14.3 落码范围与两处保留的缓冲读

- 走 O_DIRECT 的读侧：`Superblock::read()`/`Super0::read()`、装配期显式成员探测
  `probe_assemble_member()`（`native.rs:7746`，对应 `Assemble.c:245-352`；字符设备因此在
  打开这一步就是 EINVAL，轮不到 `is not a block device.`）、`--examine --badblocks`
  （`native.rs:10266`，`Examine.c:196`）、外部位图文件的
  `open_bitmap_file()`（`native.rs:10389`，`bitmap.c:189`）。同一原因会让刚写上的
  内部位图在 `--detail`/`-X` 里“消失”（`native.rs:10387` 的注释）。
- 保留缓冲读：`--query` 的成员归属行。上游 `Query.c:47/99` 用的是裸 `open(dev, O_RDONLY)`，
  没有 O_DIRECT，候选跟着用 `read_buffered()`（`native.rs:12096/12103`），把“可能读到旧副本”
  这一上游行为一并复制；`Monitor.c:970/1020` 同理。
- `--dump/--restore`（`Dump.c:48/185` → `open_dump_device()`，`native.rs:14270`）先按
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
  `open_block_readonly_direct()`/`aligned_read()` 本身的注释（`superblock.rs:335/356/2476`）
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
（`native.rs:9701-9718`），其中包括 `enough_clean`/`enough_actual`（`native.rs:9714-9716`）。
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
`native.rs:9684/9703/9886-9892` 三处：`force_assembly_events` 返回非空 `forced` 才置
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
  此时上游不带 `O_EXCL`。候选一律带 `O_EXCL`（`native.rs:8388`），差异只在“盘被别的进程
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
`open_block_readonly_exclusive()`（`md_ioctl.rs:281-287`）返回的 io::Error 原样交回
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

`stop_array_at()`（`native.rs:12518`）是 `--stop`、`--stop --scan`、`--manage --stop` 三条路
共用的那一个函数，改一处即可：抢不到独占就返 `RaidError::Command { code: 1, … }`，文案按
16.1 逐字（冒号后无空格），`verbosity(command) < 0` 时 stderr 置空但退出码仍是 1。上游那
`count=5` 的容器重试与 `failed to completely stop %s: Device is busy`（`Manage.c:263-268`）
属于 external/imsm 现场，仍不在覆盖面内。

### 16.4 int12 那次 EBUSY 的现场

没有钉死。VM 上残留一个 `raidman.service`（`/usr/local/bin/raidman serve`，Dec 1 装、
enabled），它的采集链会走 `open_md_array()` → `dev_open_numbered()` 的
`O_DIRECT|O_EXCL`（`md_ioctl.rs:846`）；结合 16.2 的负结论，用户态独占开只在“对方正在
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
  那一份；候选用缓冲写 + `fsync`（`superblock.rs:1198/1217`），写与读同一条路径。两者落盘结果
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
| `Grow.c:4711-4725` | 备盘尾部 `(data_offset + component_size - 8) << 9`；seek 失败 `Cannot seek on device %d` | 候选 `reshape_restore_check`（native.rs:9478-9490） |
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
三例的逐字真值，候选 native.rs:10436-10444）。给了 `--backup-file` 则 `array_state=readonly` +
`Grow_continue()`（`Assemble.c:1200-1202`）——候选在这一支直接报缺口（native.rs:10429-10435），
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
   `state=clear` 的 `/sys/block/md127` 残壳（g143 S/G/B 族 8 例的唯一差异）。落点在 native.rs:10159-10170。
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
之前（native.rs:690），本是为了抢在候选自己的“暂不支持 `--update`”门前面。但 mdadm.c:1366-1371 的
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

