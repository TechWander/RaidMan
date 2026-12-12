# RAIDman 发布说明 · parity-v70

> 第 8 节是英文摘要。本文件记录 `parity-v70` 基线的构件身份、覆盖状态、验证证据与
> 已知边界。文中每个数字都可在仓库内复算；标注 `.state/…` 的是本地取证产物（该目录不入库），
> 外部读者请按 `docs/feature-audit.md` 对应章节的记录为准。

## 1. 构件身份

| 项 | 值 |
|---|---|
| git tag | `parity-v70`（注解标签，指向收录本发布说明的文档提交） |
| 代码提交 | `e5d9bd17575ea1a7e64f92740bfb32a8ed8dc88a`（2026-12-12T02:09:10Z） |
| 兼容入口 | `target/release/raidman-mdadm`，3 002 760 字节，md5 `dacb59367db1d88ed0f0d159e23c7acf` |
| 管理 CLI / 服务 | `target/release/raidman`，6 886 520 字节，md5 `3d56cda361b8fee60d4f199de136b420` |
| 版本字符串 | `raidman-mdadm - RAIDman native 0.1.0 (Linux md ioctl backend)`、`raidman 0.1.0` |
| 上游参照 | `mdadm - v4.3 - 2024-02-15 - Ubuntu 4.3-1ubuntu2.1`；VM 内只读真值副本 `/sbin/mdadm.probe`（md5 `3509e45abcfd7b27d330fb3d1f1acf2d`） |
| 验证环境 | VM `raidman-native`，Linux `7.0.0-44-generic`，真实 loop 设备 |

标签故意打在收录本发布说明的文档提交上，这样 `git show parity-v70:docs/release-notes/parity-v70.md`
直接可取；沿 ancestry 向上第一个代码提交是 `e5d9bd1`（代码基线，2026-12-12T02:09:10Z）。打标签的
那一串提交只动 `README.md`、`README.zh-CN.md` 与 `docs/`，所以 `parity-v70` 树内的 Rust 源码与
`scripts/` 与 `e5d9bd1` 逐字节相同，本说明第 1 节的构件 md5 仍然适用。

## 2. 覆盖状态

- 兼容矩阵共 59 行（18 个操作模式 + 22 个关键选项 + 19 个其他常见选项与明确缺口）：
  **30 已实现 / 27 已实现但受限 / 1 部分实现 / 1 不适用**，逐行范围见
  [README.zh-CN.md 的兼容矩阵](../README.zh-CN.md#mdadm-兼容覆盖对照)。
- `docs/feature-audit.md` 第 5 节（原生 CLI 面缺口清单）**已无留活口的行**：13 项按上游源码位置 +
  逐字文案 + 两侧对拼证据关闭，1 项（reshape 进度面板 / monitor 事件流）移到第 6.1 节产品路线图。
- external metadata 的容器语义按第 7.5 节判定**不纳入复刻目标**，其拒绝面文案已逐字复刻（第 36 节）。

## 3. 相对 parity-v69 的新增能力

本基线的功能增量集中在 `--grow` 的 0.90 元数据分支，另含 create/manage 的几处门序与文案对齐：

| 能力 | 上游位置 | 候选落点 | 取证 |
|---|---|---|---|
| 0.90 元数据不再整族拒绝（`--level`/`--raid-devices`/`--layout`/`--data-offset`） | `Grow.c:1896-1904`（max_devs 按 `super_by_fd()` 分流）、`Grow.c:3413-3423`（`Need to backup …K`）、`Grow.c:3444-3452`（两道缺备份门）、`Grow.c:871-872`（`reshape_super()` 对非 external 直接 `return 0`） | `crates/core/src/native.rs` 的 `grow()`，盘上 reshape 字段交由内核 `super_90_store()`（`md.c:1663-1671`）回写 | §38.2：VM g232 的 D1–D8 共 **516/516 行两侧逐字**（只剩 D8 立即态两对 `(S)`，按 §38.5 归内核）；入 parity `grow-090-*` 八支 |
| `--grow --add` 的 reshape 加盘 | `Grow.c:3224-3231`（上游本来就复用 `Manage_subdevs()`） | 同位的 `uses_super0` 加盘段，复用已闭的 `manage_add0()` | §38.6/38.7：g235 钉上游真值 + g236/g237 两侧对拼；入 parity `grow-090-add-*` 三支 |
| 只给 `--size` 时的容量段与早退 | `Grow.c:1985-2165`（组件容量段）、`Grow.c:2171-2181`（"See if there is anything else to do" 五条件门，命中即 `goto release`） | `grow_apply_size_section()` | §38.9：g238/g239 取回上游真值，g240 逐字复验（658 行只剩三行重塑在途的 `Events`）；入 parity `grow-090-size`/`-size-max`/`-size-same`/`-size-enospc` |
| 同值 `--chunk`/`--layout` 静默退 0 | `analyse_change()` 三门 `Grow.c:1694-1702` + `backup_blocks == 0` 捷径 `Grow.c:3229-3280`（写分支要求值真变，`3246-3248`） | 同值几何捷径（`shape_keeps_values` 的 layout 项） | §38.8/38.10：g238 拓出缺口、g240 复验；入 parity `grow-090-chunk-same`/`-layout-same` |
| takeover 前的摘盘动作与形状门 | `remove_disks_for_takeover()` `Grow.c:985-1080`（从 `Grow.c:2193` 调用）、raid1/raid10→raid0 的两个早退 `Grow.c:1298-1307`/`1340-1373` | `remove_disks_for_takeover()`/`_in()`、`takeover_disk_removal_level()`、`raid10_to_raid0_shape()`、`raid0_to_raid10_problem()`、`takeover_layout_pair()`、`impose_raid0_detach_parity()` | §38.3：g224-level 的 184 行差异定位六项候选自造，g226/g227 分批落码验收；单测 `remove_disks_for_takeover_keeps_one_sync_disk_per_group` 等 |
| 重塑收尾的级别回写门 | `impose_level()` 定义在 `Grow.c:2927-3005`，三个调用点 `3164`/`3399`/`3640`（最后一个是 monitor 子进程） | monitor 子进程的 `post_level` 分支 | §38.7：g237 的 E1–E6 顺带抓出；单测 `manage_change_texts_keeps_upstream_verbose_rules` |
| create 的盘数与布局门 | `Create.c:541-550`/`617-623`（raid5/raid2、奇数盘 raid10）、`mdadm.c:1320-1326`（单盘 oddity 顺序） | `crates/core/src/cli.rs` 的 `raid10_layout_copies()` 与 create 门 | §38.4：g228 的 27 支 149/149 行只差一枚 `(S)`；单测 `create_count_and_layout_gates_follow_create_c` |
| `ADD_NEW_DISK` 的交盘顺序 | 上游按 fdlist 递盘（`Grow.c:3439` `reshape_prepare_fdlist()`） | `add_disk_slots()` 按 `dev_number` 排序（`native.rs:6080`） | §38.5：g231 用 LD_PRELOAD 钩住 ioctl 抽到两侧同一条记录的位置差；单测 `add_disk_slots_orders_by_dev_number_not_by_slot` |
| `--create -v --force <busy>` 的元数据回退链文案 | `mdopen.c:106-130` 的 `create_named_array()`（`mdopen.c:124` 打那句 fallback 后 `return 0`，回落点 `341`/`350`/`374`） | `native.rs` 的同判据站点 | §37.3：VM g215 六例两侧逐字全等（diff=0） |
| 无残壳时的 `--assemble` 失败 | `Assemble.c:1764-1767` 的 `sysfs_init()` 门（失败即 `Unable to initialize sysfs` + `goto out`，因此 `Assemble.c:1917` 的 STOP_ARRAY 不执行） | `assembly_sysfs_ready()`（`native.rs:5233`，判据是 `/sys/block/<devnm>/md` 是否目录） | §37.4：主机 g218 六例，改码前三对各差一行、改码后逐字全等；单测 `sysfs_init_requires_the_md_directory`。这一支不进 parity：每轮 `ensure_md_shell` 会在结构上先把壳建出来（§32.5） |

代码统计：新增函数 20 个（`native.rs` 19 + `cli.rs` 1），新增单测函数名 10 个、净 +9 支
（`assembly_slot_conflicts_follow_upstream_best_and_super0_guard` 替掉了原
`assembly_rejects_ambiguous_roles_and_geometry`）——上一基线 335 支 → 本基线 **344** 支；parity 用例
`+68` 行（17 个家族 × 每家族 4 行快照），`scripts/mdadm-parity.sh` 本轮 +265 行。

## 4. 仍在保证范围之外

| # | 项 | 判定 | 依据 |
|---|---|---|---|
| 1 | 无 `--backup-file` 时关键区落点 | **有意偏差**：候选写自造的 `/run/mdadm/mdadm-grow-<name>.<pid>.backup`（`default_reshape_backup_path()`），上游写 spare 盘（`Grow.c:3439-3456`）；重塑结果两侧逐拍 md5 相同 | §38.2 |
| 2 | 半截中断之后的续做（`--grow --continue` 的 fd 继承、0.90 上 `minor_version > 90` 的 `--update=revert-reshape`） | **纯 CLI/sysfs 面不可取证**（三条理由 + 两道解除条件）：`reshape_prepare_and_init()` 在内核侧 `md.c:928`，需要可控断电/续做面才能立真值 | §38.11 |
| 3 | external metadata 的 container/member 语义（imsm/ddf/gpt/mbr） | **不纳入复刻目标**；只保证拒绝面逐字 | §7.5 / §36 |
| 4 | reshape 进度面板、monitor 事件流扩展 | **产品路线图**，不是兼容缺口 | §6.1 |

## 5. 门禁与验证

| 门禁 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 干净 |
| `cargo test --workspace --all-targets` | 344 core + 6 server，0 失败，零告警 |
| `cargo build --workspace --release` | 零告警，产物 md5 与 parity-v70 所用构件逐字节相同 |
| `scripts/cli-compat.sh` | 239 项通过 |
| `scripts/cli-hints.sh` | 4 项通过 |
| 前端 | `tsc --noEmit` + 6 文件 19 例 vitest + `vite build` 全绿 |
| `scripts/mdadm-parity.sh`（VM） | **820 案例 / 820 一致 / 0 FAIL / 0 KNOWN**（`.state/parity-v70.txt`，逐项产物 `.state/parity-v70/mdadm-parity/`） |
| `scripts/e2e-api.sh` | 45 项通过；本轮因主机 md 层卡死，改在 VM 内用同一脚本与同一交付构件执行 |
| `scripts/integration-test.sh` | 本轮未在主机运行：主机 `md_misc` worker 处于 D 态、`kernel_param_lock` 被 `md_alloc` 持有（`.state/host-md-wedge.md`），属环境状态而非代码回归 |
| 效率基线 | 沿用 `.state/bench-v23.csv`；本基线改动不与其 10 个热场景重叠（§38.13） |

## 6. 历史基线

案例数、FAIL 与 KNOWN 均按本地报告 `.state/parity-vNN.txt` 的逐行计数（`PASS   `/`FAIL   `/`KNOWN`），
与报告末行 `PARITY PASS: N cases` 一同核对。

| 基线 | 案例 | FAIL | KNOWN | 构件 `raidman-mdadm` md5 |
|---|---|---|---|---|
| v14 | 151 | 0 | 23 | `ffd4b89e1ef85794d15907db75f1f127` |
| v20 | 244 | 0 | 22 | 本轮未留存 |
| v26 | 298 | 0 | 8 | 本轮未留存 |
| v33 | 318 | 0 | 1 | `b1b87a192041631281105eb6889b484f` |
| v41 | 383 | 0 | 2 | `786acf5c7cedbd305d73a6ccc1fd379c` |
| v46 | 414 | 0 | 1 | `f53760cfe2dcba37e8c7bea19d5767ea` |
| v51 | 551 | 0 | 1 | `a19bee8676af0c7c4b93e454c17247a3` |
| v56 | 575 | 0 | 1 | `7d8c3ac8b43e3c99e35fb0f1cf0ab30c` |
| v59 | 623 | 0 | 3 | `04ebdad3ebc249ed3e60dd4a8119eec7` |
| v60 | 671 | 0 | 3 | `e93abc398b2d30a087674a53d462d9f1` |
| v61 | 673 | 0 | 3 | `79054e12d0cf590d2f46fb04a0ce9810` |
| v62 | 691 | 0 | 3 | `4d7e980c55960f3620af2d997cbabaa4` |
| v64 | 705 | 0 | 3 | `c2c6527e7cf0bc6d0de930ccb8a436a7` |
| v66 | 705 | 0 | 1 | `e5f9337a93884a1bb1a63b6bced7ccdd` |
| v67 | 747 | 1 | 0 | `e9648e9f200b2c03f91fc021e032d0c6` |
| v68 | 752 | 1 | 0 | 本轮未留存 |
| v69 | 752 | 0 | 0 | `7b5ca17d5226a8d59b4a58d531bb05bd` |
| **v70** | **820** | **0** | **0** | `dacb59367db1d88ed0f0d159e23c7acf` |

几点读表说明：

- v20 的 244 例里还有 3 条未登记的格式差异（行首 `FORMAT`）；parity-v40 起比较器不再
  静默放过未登记差异，同类差异从那时开始直接计 FAIL。
- KNOWN 从 v59 的 3 降到 v66 的 1、再随 v67 摘 `PARITY-GROW-SHRINK` 归零；剩下的
  `inc-run-scan-known` 从 v64 起两侧同为 rc=0 静默，因此也只是登记而不再命中。
- v67 的唯一 FAIL 是 `grow-shrink-nobk`（盘上几何四项），v68 的唯一 FAIL 换成
  `grow-shrink-nobk-r5`（stderr 里的设备名），两者分别在 §35.9 与 §35.10 关闭。
- 本轮可完整复算的只有 v65–v70（逐行计数）与表中已留存的 md5；更早轮次的 md5 沿用
  `README.zh-CN.md` 与 `docs/feature-audit.md` 当时的记录。
- 套件只增不减：v14 的 151 例到今天 820 例，没有删除或降级过任何历史案例；各阶段新增的
  用例族明细见 `README.md` 的 Compatibility 段与 `docs/feature-audit.md` 对应章节（v64 的
  `sysfs-*` 见 §32，v66 的 0.90 manage 写侧见 §33，v67–v69 的收缩族见 §35，v67 的 `ext-*` 见 §36，
  v70 的 `grow-090-*` 见 §38.12）。

## 7. 升级与已知问题

- **替换方式**：把 `target/release/raidman-mdadm` 装到 `mdadm` 之前用 `command -v mdadm` 确认；
  候选二进制名刻意与系统 `mdadm` 区分，`RAIDMAN_MDADM`、`RAIDMAN_MDADM_BIN` 等旧环境变量不会被读取。
- **检查点边车**：`--backup-file` 的主文件与上游同为 `md_backup_data` 双槽 critical-section 备份，
  成功后删除；元数据检查点写在 `<备份路径>.raidman-checkpoint.json`，上游没有该文件，跨重启恢复
  不互认。
- **内核缺陷**：Linux `7.0.0-44-generic` 的 md/raid5 reshape 存在 `recovery_active` 下溢导致的
  `md_do_sync` 挂死，上游 mdadm 在同机同形状下命中完全相同签名（候选第 38 轮、上游第 194 轮）。
  长 reshape 请保留检查点并监控 `sync_completed` 停滞，命中后只能重启恢复。
- **0.90 阵列的 `--grow --size`** 不需要 `--backup-file`（上游同样永不进 `reshape_array`），
  这是本基线的行为，不是遗漏。

## 8. English summary

`parity-v70` closes the last open item on the native CLI/sysfs compatibility surface: the whole
0.90-metadata `--grow` family (level, raid-devices, layout, data-offset, add, size, chunk, including
the same-value shapes) is now transcribed gate by gate from `Grow.c` and verified byte-for-byte
against upstream mdadm 4.3 on a VM — 820 parity cases, 0 failures, 0 known-boundary hits, with the
68 grow-090 rows entering the suite for the first time. Gates: 344 + 6 unit tests, 239 CLI contract
cases, 4 hint cases, frontend typecheck/tests/build, 45 API E2E checks, and a warning-free release
build whose `raidman-mdadm` md5 `dacb59367db1d88ed0f0d159e23c7acf` is the very binary parity ran.
Four items remain outside the guarantee by decision, not by omission: the candidate-invented
critical-region backup location (a documented deviation), resuming a half-finished reshape
(judged not evidencable on a CLI/sysfs surface, with reopening preconditions recorded in
`docs/feature-audit.md` §38.11), external-metadata container semantics (§7.5), and the reshape
progress panel / monitor event stream, which moved to the product roadmap (§6.1).
