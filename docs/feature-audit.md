# raidman 功能增强审查报告

审查时间：2026-12-01 至 2026-12-02。基线：上游 `mdadm - v4.3`（Ubuntu 4.3-1ubuntu2.1，
VM 192.168.122.191，Linux `7.0.0-44-generic`）与本地源码取证（`/tmp/v43`、`.state/v43`）。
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
| g1 | 诊断 | 在线 reshape 进度面板 | Web 只有静态 detail | 中：reshape 是长任务，需要进度/ETA/检查点可见性 | M | 未落地，列为下一轮候选：`GET /api/arrays/:name/sync` 已有 sync 字段，缺历史序列（需要 f4 的持久化采样） |
| g2 | Web/API | monitor 事件流推送（SSE/WebSocket） | 前端轮询 | 中：事件延迟与轮询开销 | M | 未落地，列为下一轮候选；事件已在服务端 `Monitor` 内生成，缺广播层 |
| g3 | CLI | `raidman-mdadm` 批量操作快捷方式（一次 `--manage` 多阵列） | 需外层 shell 循环 | 低：现有 `--scan` + 高级 CLI `raidman` 已覆盖多数批处理 | M | 不做：与上游语义分叉风险高于收益 |
| g4 | 功能覆盖 | `--update`（super-minor/nopdl/rename/…） | 明确拒绝 | 中，但每个子动作语义各异且需离线设备 | L | 不做（成本 > M）；建议按子动作拆分单独立项 |
| g5 | 功能覆盖 | 内部 write-intent bitmap（`--bitmap=internal`） | 仅接受 `none` | 中高（>100 GiB 设备上上游会自动启用，形成必然分叉） | L | 不做（本轮）：需要位图文件格式、脏区回收与 `--assume-clean` 交互设计；已在 README“已知边界”记录分叉原因 |
| g6 | 功能覆盖 | `--detail-platform`、`--auto-detect`、cluster/PPL | 明确拒绝 | 低：依赖 Intel RST/BIOS RAID 与集群锁管基础设施，本项目不声称支持 external/cluster | L | 不适用，保持明确拒绝 |
| g7 | CLI | `--help` 全文对齐上游 | 帮助文本为项目自写 | 低：只影响人工阅读，不影响脚本 | L | 不做，已由 `PARITY-FORMAT` 记录 |

## 3. 本轮落地项的验证结果

统一验证链：`cargo fmt --all` → `cargo test --workspace` → `cargo build --release` →
部署 VM → `scripts/mdadm-parity.sh` 全量 → 功能专项脚本（`vm-feat.sh`/`vm-bbl.sh`/`vm-bench.sh`）。

- 单元测试：**130 passed / 0 failed**（本轮新增 5 个：`quiet_subtracts_from_verbose_like_upstream`、
  `metadata_version_follows_upstream_sysfs_parsing`、`critical_section_backup_size_matches_upstream_notice`、
  `backup_link_path_matches_upstream_map_dir_entry`、`slot_scan_only_stops_on_full_sysfs_agreement`）。
- 发布构建：干净（无 warning）。最终校验值
  `raidman-mdadm` sha256 `14b76e0695efb9cf534b5e6e5aef4aa7845bfb18707874ab919f0a5733c31eb4`、
  md5 `eec330fb7069da9fe47bc34cf317cefc`；`raidman` sha256 `a988f17c05607cc3bb73c39c890b7641df27ccdda2e6f4ea897789037c3c33c7`。
- parity 全量（VM，同机上游 4.3）：**142 案例 / 119 逐字节一致 / 23 已知边界 / 0 失败 / 0 未分类格式差异**，
  报告 `.state/parity-v9.txt`、`.state/parity-v9/mdadm-parity/`。

本轮的 v8 回归（值得记进方法论）：为压住 grow 的 50ms 内核 stripe cache 重分配，
`reshape_stripe_cache_pages()` 把上游的 `×4/512`（字节→区块）误改成 `×4/(512×512)`，需求被压到
8 区块；parity-v8 的 `grow-level`/`grow-same` 随即变成 FAIL，候选分别报
`写入 /sys/block/md124/md/layout 失败: No space left on device` 与 `SET_ARRAY_INFO: No space left on device`，
内核日志给出直接原因 `md/raid:md105: reshape: not enough stripes.  Needed 512` +
`md: couldn't update array info. -28`（512 = 524288×4/512/8，正是上游公式）。恢复上游换算后
两侧行为重新逐字一致（parity-v9 0 失败），单测 `computes_reshape_stripe_cache_size` 同时把 512 这个
值钉死，防止“性能优化”再改坏兼容语义。定位脚本与现场：`.state/vm-growreg.sh`、`.state/growreg`（VM）。
教训：**性能类改动必须跑全量 parity 而不是只看计时**，本轮就是靠 parity-v8 的 2 个 FAIL 抓出来的。

parity 案例在本轮从 131 增至 142，新增的 11 个全部 PASS：

| 案例 | 覆盖项 |
|---|---|
| `brief-detail`、`brief-detail-verbose`、`brief-examine` | f1 `--brief`（含 `--verbose` 的 `level=`/`devices=` 附加字段） |
| `array-size-shrink`、`array-size-max`、`array-size-bogus`、`array-size-zero` | f2 `--grow --array-size`（含退出码 2 的错误文案与 sysfs `size` 字段） |
| `quiet-create`、`quiet-brief`、`quiet-manage-fail`、`quiet-stop` | f7 `--quiet` 门槛 |
| `grow-same`（既有，本轮翻绿） | f8 的 `Need to backup …K of critical section..` 与 `/run/mdadm` 备份登记 |

## 4. f8 输出对齐的翻转过程

| 轮次 | PASS | FORMAT | KNOWN | FAIL | 本轮修掉的差异 |
|---|---|---|---|---|---|
| v3 | 43 | 67 | 21 | 0 | 起点 |
| v4 | 103 | 7 | 21 | 0 | create/assemble/manage 输出流与文案、`--scan` 隐含 `--brief`、bblog 偏移 |
| v5 | 106 | 4 | 21 | 0 | `build-detail` 的 sra 语义（Version/Preferred Minor/Persistence）、`manage-readd`、`manage-remove-spare` 上游文案 |
| v6 | 112 | 0 | 23 | 0 | grow 的 `Need to backup`/`Recording backup file in /run/mdadm failed` 与软链清理；harness 增加 `reset_backup_link()` 归零共享前提；scan 命名差异归类 `PARITY-MD-NAME` |
| v7 | 119 | 0 | 23 | 0 | 新增 f1/f2/f7 共 11 个案例，全部一次通过 |

剩余的 2 个命名差异（`assemble-scan`、`partition-scan`）不是文本问题：上游 `Assemble.c:1526`
经 `create_mddev()` 按超级块 `name` 字段优先创建 `/dev/md/<name>` 节点并在 udev 未就绪时打印
`timeout waiting for …`，候选直接使用内核 `/dev/mdN`。两侧 sysfs 状态快照逐字段一致。复刻需要
实现节点创建与 udev 时序语义（M/L），收益仅是展示路径相同，故记为 `PARITY-MD-NAME` 已知边界。

## 5. 已知缺口与再评估条件

| 缺口 | 现状 | 触发再评估的条件 |
|---|---|---|
| >100 GiB 设备上上游自动启用 internal write-intent bitmap | 候选拒绝 `--bitmap=internal`，因此 create 输出与超级块位图字段必然分叉 | 出现真实需要脏区快速重建的用户场景；需要先定义位图文件格式与 `--assume-clean` 的交互 |
| `/dev/md/<name>` 自动装配命名 | 走 `/dev/mdN` | 需要与 systemd/udev 规则集一同交付时 |
| `--update` 各子动作 | 明确拒绝 | 离线维护窗口场景出现具体子动作（如 `--update=nopdl`） |
| reshape 进度面板 / monitor 事件流（g1、g2） | 未实现 | 下一轮优先：可复用 f4 的持久化采样与 `/api/report` 聚合 |
| 集群（`--homecluster`/`--nodes`）、PPL、IMSM external | 明确拒绝 | 不在项目范围 |

## 6. 下一轮建议（保持收益/成本比排序）

1. **g2 monitor 事件流推送**（M）：事件源已在 `Monitor` 内成型，缺 SSE 广播与前端订阅；完成后
   Web 端可与 `--monitor --program` 的告警链路一致。
2. **g1 reshape 进度面板**（M）：与 f4 的采样文件复用，补 `sync_completed` 时间序列与 ETA。
3. **错误提示的修复建议分层**（S）：`RaidError::Validation` 已有中文说明，但缺“下一步命令”提示；
   可在错误结构上加 `hint` 字段并在 CLI 尾部输出（`--quiet` 时抑制）。
4. **`raidman-mdadm --version` 与上游版本号语义**（S）：当前输出项目版本，若需要欺骗依赖
   `mdadm --version` 输出的脚本，应提供 `RAIDMAN_MDADM_VERSION_SHIM` 开关。
