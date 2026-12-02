# RAIDman

**原生 Linux 软件 RAID 管理工具：Rust 直连 md 内核驱动（ioctl/sysfs）+ mdadm 兼容 CLI + JWT REST API + Vue 3 Web 控制台。**

**Native Linux software RAID management: a Rust core that drives the `md` kernel driver directly, an mdadm-compatible CLI, a JWT-protected REST API and a Vue 3 web console.**

🌐 [English](README.md) | **简体中文**（本文件是内容更完整的中文主文档，含完整 mdadm 兼容矩阵）

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![CI](https://github.com/TechWander/RaidMan/actions/workflows/ci.yml/badge.svg)](https://github.com/TechWander/RaidMan/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](Cargo.toml)
[![Vue](https://img.shields.io/badge/vue-3.5-brightgreen.svg)](web/package.json)
[![Axum](https://img.shields.io/badge/axum-0.8-informational.svg)](crates/server/Cargo.toml)
[![仅 Linux](https://img.shields.io/badge/platform-Linux-lightgrey.svg)](#环境要求)

---

## 界面预览

Web 控制台是与 API 同一个二进制托管的单页应用。界面文案目前为中文；下列截图来自 `simulation` 后端
（3 个阵列、12 块盘、含 SMART 告警），未接触任何真实磁盘。

| 运行总览 | 阵列管理 |
|---|---|
| ![运行总览](docs/images/dashboard.png) | ![阵列管理](docs/images/arrays.png) |

| 阵列详情（降级 RAID1，正在 recover） | 磁盘与硬盘健康巡检 |
|---|---|
| ![阵列详情](docs/images/array-detail.png) | ![硬盘健康](docs/images/disks-health.png) |

| 故障诊断 | 创建阵列 |
|---|---|
| ![故障诊断](docs/images/diagnostics.png) | ![创建阵列](docs/images/create-array.png) |

## 项目定位

RAIDman 用 Rust 和 TypeScript 实现 Linux 软件 RAID（md）的日常管理：创建、装配、成员管理、扩容、事件监控、
超级块检查等 `mdadm` 的主干能力都在，同时补上纯 CLI 给不了的东西——稳定盘位身份、分区级 RAID、健康诊断、
“先计划再执行”的恢复与迁移，以及带审计的 Web 控制台。

## 实现边界

本项目**不执行、不依赖也不需要安装 mdadm 程序**。

- 系统后端直接调用 Linux `md` 驱动的 ioctl，并读写 `/sys/block/md*/md/`。
- 持久化阵列使用项目自行实现的 v1.2 超级块解析、校验和与序列化代码。
- Linux 内核继续负责 RAID 计算、同步、重建和 reshape；项目没有重写内核驱动。
- `target/release/raidman-mdadm` 是 Rust 原生兼容入口，二进制名与系统 `mdadm` 明确区分，不是外部程序包装器。
- `RAIDMAN_MDADM`、`RAIDMAN_MDADM_BIN` 等旧环境变量不会被读取；兼容测试会故意把它们设置为无效路径，以验证没有外部依赖。
- `simulation` 后端用于无 root 的 API 和界面测试，不模拟真实磁盘 I/O、重建耗时或硬件故障。

真实操作需要 Linux、可用的 `md_mod` 内核模块、块设备权限，通常还需要 root。当前持久元数据实现面向 v1.2；其他元数据格式和未实现的 mdadm 选项会明确拒绝。

## 已知边界与 mdadm 兼容矩阵

### 已知边界

- 持久元数据仅支持 v1.2；`--metadata` 的其他格式会明确拒绝。
- 不支持内部或文件 bitmap，也不支持 `--bitmap-chunk`；`--bitmap=none` 仅表示显式不使用 bitmap。注意上游 mdadm 在创建 **>100 GiB** 的 RAID1/4/5/6/10 时会自动启用内部 write-intent bitmap（`Create.c` 的 `choose_bitmap` 分支并打印 `automatically enabling write-intent bitmap on large array`），因此该容量档位的 `--examine` Unused Space/Bad Block Log 行与上游必然不同；需要完全一致请显式 `--bitmap=none`（上游对应 `--bitmap=no`）后用 `--grow --bitmap=internal` 单独开启。
- 在线形状迁移（修改 `raid-devices`、`chunk` 或 `layout`）仅覆盖 RAID4/5/6。RAID0、RAID1 和 RAID10 的同级别在线扩容会明确拒绝，需停机后离线重建。
- RAID0/linear 不支持在线调整组件容量，RAID0 的 `--size=max` 也会明确拒绝。RAID1/4/5/6/10 的 `--size=max` 已在真实 loop 环境验证。
- 默认创建 RAID1/4/5/6/10 时会执行初始同步，避免旧数据成员产生不一致的冗余数据；只有确认成员数据一致时才可使用 `--assume-clean` 跳过同步。默认 v1.2 data offset 按设备容量、bitmap 预留、chunk 和 1 MiB 对齐计算；只读 create 不启动读写阵列。
- native grow 由内核维护 v1.2 reshape 元数据，用户态不预先改写成员超级块；阵列活动期间的磁盘读取可能晚于 sysfs，停止阵列后的稳定元数据才是持久化比较基准。
- `--assemble --scan` 会扫描可发现的 v1.2 超级块并规划多个阵列，已活动的 UUID 会跳过；扫描候选并入 mdadm.conf `ARRAY` 行 `devices=` 指定的路径（上游 config.c 同名行为，可覆盖常规扫描范围之外的成员路径），不存在的路径忽略；显式装配遇到活动阵列则报错。扫描优先沿用超级块中的合法 `mdN` 名称，名称无效或已被占用时自动分配。
- `--assemble --force` 允许使用事件数不一致的成员进行降级装配，但不等于完整数据修复，也不保证自动执行全阵列重建；装配后仍应运行一致性检查并准备独立备份。
- Create/Build/Assemble/Manage/Grow 的 `--test` 为干跑，不写入元数据或改变阵列；`--detail --test` 使用 0–4 表示健康状态。
- CLI 不是 mdadm 全选项兼容实现。已知但未实现的选项、bitmap 和不支持的级别组合会返回用户可见错误，不会静默忽略。
- `--monitor` 事件监控已实现：oneshot/daemon、Fail/Rebuild/TestMessage/DeviceDisappeared/SpareActive 事件、`--mail`/`--program`/`--syslog` 出口与 `autorebuild.pid` 共享。邮件与上游一致经 popen("/usr/sbin/sendmail -t") 真实投递（VM 实测邮件内容与上游逐字节一致；sendmail 缺失时同样只产生 shell 的 not found 输出）；`--mail` 缺省时回退配置文件 `MAILADDR`，From 头取 `MAILFROM`（缺省 `mdadm monitoring <root@主机名>`）；不解析 `MONITORDELAY` 与 `ARRAY` 段的 spare-disks/spare-group，阵列发现依赖 `/proc/mdstat` 自动补入（与上游行为一致）。
- 成员为 device-mapper/kpartx 分区时，`--stop` 后内核槽位可能以 `clear` 状态保留数秒（实测上游 mdadm 同样行为）；活动性判断以 `array_state` 为准。
- 在线迁移和 reshape 的最终可用性取决于目标 Linux 内核；未经目标内核验证的组合不应用于生产数据。
- 硬盘健康不自带 SMART 协议栈：SMART 指标依赖系统的 `smartctl`，未安装、无权限或盘/控制器不支持时只给出内核层结论，并把“没有采集器/没采到”与“采集通过”区分显示。RAIDman 会拒绝把指向自身的可执行文件当采集器（文件名必须是 `smartctl`），委托不会回调 `raidman`/`raidman-mdadm`。
- 健康采集由 API/CLI 请求触发并缓存 120s，服务本身没有独立定时器，也不保存历史：没有页面或脚本访问时不会周期采集，趋势曲线、SMART 自检调度和基于历史的预测不在实现范围内。loop 等虚拟盘直接跳过 SMART。阈值（温度 60/70°C、寿命 80/95%、待映射与不可修复扇区 >0、重映射 >0）当前固定，不对外暴露配置项。

### mdadm 兼容覆盖对照

对照基线为上游 [mdadm(8)](https://man7.org/linux/man-pages/man8/mdadm.8.html) 的主要操作模式和关键选项。状态含义：**已实现**表示有完整原生代码路径；**已实现但受限**表示仅支持特定格式、级别、组合或内核能力；**未实现**表示明确拒绝或仅解析而不产生效果；**不适用**表示该选项与指定模式组合无关。

#### 操作模式

| 模式 | 状态 | 当前范围与限制 |
|---|---|---|
| `--create` | 已实现但受限 | 持久阵列仅 v1.2（接受 `1.20` 写法）；支持成员/spare、chunk/layout、size、成员标志、分区成员、干跑和初始同步 |
| `--assemble` | 已实现但受限 | 仅装配项目写入的 v1.2 超级块；支持显式分区路径、`--scan`、`--force`、`--test`、`--uuid`；不装配 `--build` 的无元数据阵列 |
| `--build` | 已实现但受限 | 使用内核无持久元数据数组信息；不支持 metadata/bitmap，停止后不能通过 `--assemble` 恢复 |
| `--examine` | 已实现但受限 | 仅解析 v1.2；支持单设备、`--scan` 和 `--export` |
| `--detail` | 已实现 | 输出阵列几何、UUID、成员、同步/reshape 状态；支持 `--scan`、`--export` 和 0–4 健康退出码；`--detail-platform` 未实现 |
| `--manage` | 已实现但受限 | 支持 add/add-spare、remove、fail、re-add、replace、readonly/readwrite、write-mostly/failfast 和干跑；元数据更新依赖 v1.2，活动成员必须先 fail 再 remove |
| `--grow` | 已实现但受限 | 仅持久阵列；支持 RAID4/5/6 同级别形状迁移、RAID4↔RAID5、RAID5→RAID6，以及 RAID1/4/5/6/10 组件扩容；形状迁移强制检查点，不支持减少 raid-devices |
| `--stop` | 已实现 | 通过 `STOP_ARRAY` ioctl 停止指定活动阵列 |
| `--wait` / `--wait-clean` | 已实现但受限 | 等待 `sync_action` 回到 idle/none，最长 600 秒；`--wait-clean` 当前与 `--wait` 使用同一判定 |
| `--action` | 已实现但受限 | 支持 `check`、`repair`、`idle`/`abort`，通过 sysfs `sync_action` 执行 |
| `--zero-superblock` | 已实现但受限 | 清除项目支持的 v1.2 超级块位置；`--force` 对无超级块设备按上游同位置（默认 offset 8）清零；打开方式与上游一致为普通读写，成员仍被 dm/loop 持有（如 kpartx 映射）时不阻断 |
| `--monitor` | 已实现但受限 | oneshot/daemon 轮询 `/proc/mdstat`：TestMessage、Fail、RebuildStarted、Rebuild 百分比、DeviceDisappeared、SpareActive；显式设备预 open 与上游一致（打不开打印 error opening 并跳过）；支持 `--scan` 自动纳管、`--delay`/`--increment`、`--pid-file`、`--daemonise`、`--no-sharing` 与 `autorebuild.pid` 共享；邮件与上游一致经 `/usr/sbin/sendmail -t` 真实投递，`--mail` 回退配置 `MAILADDR`，From 取 `MAILFROM`；`--program`/`--syslog` 正常执行；不解析 `MONITORDELAY` 与 `ARRAY` 段的 spare-disks/spare-group |
| `--incremental` | 已实现但受限 | 本地执行装配扫描并启动阵列；不实现 udev 事件集成、策略文件或容器增量装配 |
| `--query` | 已实现 | 查询指定路径是否为活动 md 阵列 |
| `--misc` | 未实现 | 解析器识别该模式，但原生后端明确拒绝 |

#### 关键选项

| 选项 | 状态 | 当前范围与限制 |
|---|---|---|
| `--level` | 已实现但受限 | RAID0/1/4/5/6/10 已真实验证；linear/multipath/faulty 有代码路径但未纳入自动真实验证；container 未实现 |
| `--raid-devices` | 已实现 | create 校验活动设备数；grow 校验目标设备数与新增成员 |
| `--spare-devices` | 已实现但受限 | 仅 create 使用；必须与成员总数匹配 |
| `--chunk` | 已实现但受限 | 以 512 字节扇区解析，要求 2 的幂；create 使用，grow 仅 RAID4/5/6 形状迁移 |
| `--layout` | 已实现但受限 | 支持 RAID0/4/5/6/10 的命名或数值布局；grow 受级别转换映射限制 |
| `--metadata` | 已实现但受限 | create 仅接受 1.2/1.20；其他格式明确拒绝；`--build` 下不适用 |
| `--force` | 已实现但受限 | 用于 create 覆盖旧超级块、assemble 选择不一致事件成员、manage 添加和 zero-superblock 兜底；不等于数据修复 |
| `--run` | 已实现 | create/build/assemble 启动阵列；create 成员齐全时默认启动 |
| `--test` | 已实现 | create/build/assemble/manage/grow 干跑；detail 使用健康退出码；manage 无变更返回 0 |
| `--scan` | 已实现但受限 | assemble/examine/detail 扫描本地可发现块设备；仅识别本项目 v1.2 超级块 |
| `--auto` | 已实现但受限 | 接受 yes/md/mdp/part，当前都映射为 assemble + scan + run，不区分不同自动检测策略 |
| `--assume-clean` | 已实现但受限 | create 跳过初始同步；grow 用于组件扩容；不会替代独立数据备份 |
| `--size` | 已实现但受限 | create 接受扇区/KiB/MiB/GiB/TiB；grow 支持 `max`，RAID0/linear 在线调整明确拒绝 |
| `--add` | 已实现 | manage 增加 spare 或可恢复原槽位成员；grow 增加形状迁移成员 |
| `--remove` | 已实现但受限 | 仅移除 spare/faulty 成员；正常活动成员必须先 `--fail` |
| `--fail` | 已实现但受限 | 仅冗余阵列；拒绝会使阵列不可用的故障操作 |
| `--re-add` | 已实现但受限 | 仅重新添加属于同一阵列 UUID、原槽位可用的 v1.2 成员 |
| `--writemostly` | 已实现但受限 | create/build/manage/grow 新增成员写入超级块和内核 disk state |
| `--failfast` | 已实现但受限 | create/build/manage/grow 新增成员写入超级块和内核 disk state |
| `--readwrite` | 已实现但受限 | manage 清除成员 write-mostly；create/build 新成员默认为 read-write |
| `--bitmap` | 已实现但受限 | 仅接受 `none`；internal、文件 bitmap 均明确拒绝 |
| `--backup-file` | 已实现但受限 | grow 形状/级别迁移强制要求；主文件为上游 `md_backup_data` 双槽 critical-section 数据备份，JSON 元数据检查点写入 `<备份路径>.raidman-checkpoint.json` 边车文件；成功后主文件被删除，跨重启恢复依赖边车而非备份文件本身 |

#### 其他常见选项与明确缺口

| 选项 | 状态 | 说明 |
|---|---|---|
| `--export` | 已实现但受限 | examine/detail 输出 `MD_*` 键值子集 |
| `--continue` | 已实现但受限 | grow 从内核已有 reshape 状态恢复，不接受新检查点 |
| `--with` | 已实现 | 与 manage `--replace` 配合指定替代设备 |
| `--readonly` | 已实现但受限 | create/build 启动后、assemble 和 manage 应用只读状态 |
| `--add-spare` / `--replace` | 已实现但受限 | 仅持久冗余阵列，replace 使用 `--with` |
| `--data-offset` | 已实现但受限 | 仅 create，按扇区解析，最小 24 扇区 |
| `--name` / `--uuid` | 已实现但受限 | name 写入超级块并影响 assemble 命名；uuid 用于 create 指定或 assemble 筛选 |
| `--bitmap-chunk` | 未实现 | 明确拒绝 |
| `--config` | 已实现但受限 | 读取 `--config` 指定文件或默认的 `/etc/mdadm.conf`、`/etc/mdadm/mdadm.conf`：monitor 侧 `MAILADDR`/`MAILFROM`/`PROGRAM` 回退，`--assemble --scan` 侧将 `ARRAY … devices=` 并入候选清单（含扫描范围外的别名路径）；不解析 `POLICY`、`CREATE auto-*`、`ARRAY spares-min=/spare-group=` 与 `HOMECLUSTER` |
| `--super-minor`、`--home-host`、`--prefer`、`--nodes`、`--homecluster` | 未实现 | 明确拒绝 |
| `--write-behind`、`--update`、`--member`、`--slot`、`--consistency-policy`、`--parity` | 未实现 | 明确拒绝；数组名使用位置参数，组件容量使用 `--size` |
| `--array-size` | 已实现但受限 | `--grow --array-size=<值>` 写 sysfs `array_size`，只调整上层呈现容量；按上游 Parse.c 解析 KiB 与 `k/m/g`、`s`（512B 扇区）、十六进制，`max` 写内核 `default`，`0`/`min`/非法后缀按上游文案退出码 2；超上限报 `--array-size setting is too large.`；与级别、形状、`--size`、新增设备组合仍拒绝 |
| `--brief` | 已实现 | `--detail --brief` / `--examine --brief` 输出 mdadm.conf 的 `ARRAY`/`INACTIVE-ARRAY` 行；`--scan` 且 verbose<2 时上游 mdadm.c:1376 隐含该选项，`-vv` 回到完整 dump |
| `--no-degraded` | 已实现 | 仅作用于 `--assemble --scan`：成员不齐的阵列完成装配但不启动（上游 Assemble.c:1304 的 “but not started.”）；无 `--scan` 时按上游拒绝 |
| `--auto-detect`、`--detail-platform` | 未实现 | 明确拒绝：前者依赖上游已废弃的 legacy 自动探测，后者需平台 IMSM/BIOS RAID 固件接口，本项目不声称支持 external 容器 |
| `--verbose` / `--quiet` | 已实现但受限 | 与上游共用单一 verbosity 计数（`-v` 逐字符累加、`-q` 递减，可为负）：`>=0` 门槛 create/build/assemble/manage/stop 的常规提示，`>0` 门槛 brief 的 `level=`/`devices=` 附加字段、grow 检查点说明与 `--action` 回显；不改变错误输出、退出码与 `Need to backup …` 等无门槛行 |

不适用组合：`--build` 与 `--metadata`/`--bitmap` 不适用并会被拒绝；`--spare-devices` 仅适用于 create；`--bitmap-chunk` 在不使用 bitmap 时无实际意义，当前仍明确拒绝。

### 真实 mdadm 运行时对比边界

对比基线为 Ubuntu 24.04 上游 `mdadm - v4.3 - 2024-02-15 - Ubuntu 4.3-1ubuntu2.1`。`scripts/mdadm-parity.sh` 在真实 loop 设备上分别运行两套实现，比较退出码、sysfs 状态、稳定超级块和跨实现 Examine；以下 marker 是脚本认可的已知边界：

| Marker | 边界与处理 |
|---|---|
| `PARITY-FORMAT` | 帮助、版本、前缀和提示措辞不同；运行时语义一致，不追求逐字文本相同 |
| `PARITY-MD-NAME` | 自动装配（`--assemble --scan`）的阵列设备名：上游按超级块 `name` 字段优先使用 `/dev/md/<name>` 并在节点未就绪时打印 `timeout waiting for …`，候选直接使用内核实际的 `/dev/mdN` 节点；两侧 sysfs 状态快照逐字段一致，差异仅在展示路径与创建节点的 udev 语义 |
| `PARITY-MISC` | `--misc` 未实现并明确拒绝 |
| `PARITY-INCREMENTAL` | incremental 仅实现本地装配，不实现 udev、策略文件和容器集成 |
| `PARITY-TEST-EXTENSION` | create/build/assemble/grow 的 `--test` 是项目干跑扩展，上游会拒绝或语义不同 |
| `PARITY-MANAGE-TEST` | manage `--test` 严格零副作用；上游某些版本会实际修改成员 |
| `PARITY-MEMBER-FLAGS` | manage/grow 的 write-mostly、failfast、readwrite 是项目扩展，上游 v4.3 CLI 不接受这些组合 |
| `PARITY-CREATE-EXISTING` | 对已活动或已有不兼容成员的 create，候选优先拒绝以避免破坏；上游处理策略不同 |
| `PARITY-UPSTREAM-BUG` | 上游对 inactive md 节点执行 `--query` 可能断言退出 134；候选返回普通运行错误 1 |
| `PARITY-GROW-SHRINK` | 减少 raid-devices 的 RAID6→RAID5 未纳入支持范围；上游该组合可能不产生有效目标形状 |
| `PARITY-KERNEL-RESHAPE-LEAK` | 该内核 md/raid5 reshape 路径存在 `recovery_active` 泄漏死锁（见下），真实 mdadm 与候选均会命中，非实现差异 |

#### 最终运行时验证结果

最终验证使用 `raidman-native`（Linux `7.0.0-44-generic`）真实 loop 设备和上述 Ubuntu 上游版本。`scripts/mdadm-parity.sh` 对同一组设备分别执行两套实现，并保存 stdout/stderr、退出码、sysfs 快照、稳定超级块字段和跨实现 Examine 结果。

- 完整套件（2026-12-02 对当前二进制 `3b5dc954…` 重跑，md5 校验同机部署）：**135 个案例，0 个失败，0 个未分类格式差异**；其中 112 个逐字节语义完全一致，23 个命中上表已知边界（`docs/feature-audit.md` 记录翻转过程）。
- RAID5 三成员扩至四成员 200 轮无跟踪压力测试（当前二进制 `2dadd47e…`）：候选在第 38 轮、纯上游 mdadm（含 Ubuntu systemd grow-continue monitor）在同一套 200 轮测试的第 194 轮，均命中完全相同签名：`sync_completed=66560/131072`、`reshape_position=199680`，`md124_reshape` 内核线程永久阻塞于 `md_do_sync+0xdc6`（等待 `recovery_wait`），`stop_sync_thread`/`mdadm --stop` 随之挂死，仅能重启解除；bpftrace 已捕获 `md_done_sync` 对 `recovery_active` 的 `UNDERFLOW blocks=8` 泄漏瞬间。结论：这是该内核（Linux `7.0.0-44-generic`）md/raid5 reshape 的既有缺陷，与兼容实现无关（上游同签名复现，现场日志 `.state/stress200-2dadd47e-candidate38.log`、`.state/stress200-ref-upstream194.log`）；生产上对长 reshape 应保留检查点并监控 `sync_completed` 停滞，命中后只能重启恢复，待内核修复后复验。早前 11-29 旧二进制 `17b79346…` 的 50/50 交叉压力测试（每组 50 轮）全部以 `events=17`、`resync_offset=MaxSector` 完成，未遗留阵列或 loop 设备。
- 验证二进制：parity 全量重跑为 `3926b272d317401768d263505db703539d24fd894364ac71170c7fbf5018dba8`（输出对齐与 `--quiet` 落地后，md5 `3b5dc9548338c04f8b880d28072772d4`）；上一轮全量重跑为 `9a6eca0dcd0f5751d7213ce8b18e605a414e7592c0575f31c02bb21ba12fe821`（检查点单次原子写修复后）；200 轮压力（候选 38 轮/上游 194 轮同签名卡死）为 `2dadd47efad5be574522e57baaa5a58bafb833c96e94577c3584283e85c6c583`；早前 50/50 交叉压力测试为 `17b79346fafb67f1d24c12c3a5a45664537e0db1d139da27a7d29b045aa88bb5`。
- 虚拟机全量回归（2026-12-01，最终二进制 raidman-mdadm `6507c4c6…`，sha256 `53458bee2a3250cdba697ff80d9d280f737db53aa370e06351c3a2b406246d13`）：`scripts/vm-test.sh` 经 9 轮迭代修复后全绿（退出码 0，50 项通过断言）：86 个单元测试、18 项 CLI 契约（含新增 “stop 不存在的阵列” 期望案例）、45 项 API E2E、真实 loop 设备集成测试全部通过；`--monitor` rebuild 场景另行复验，事件序列 Fail → RebuildStarted → Rebuild10…Rebuild90 → RebuildFinished → SpareActive 与上游格式逐条一致，不再出现旧二进制在 Rebuild90 后误报 DeviceDisappeared 的缺陷。迭代过程中暴露并修复的缺陷见“本次回归修复清单”。
- 邮件投递与配置解析对齐复验（2026-12-01，二进制 `a375152e…`）：假 sendmail 捕获对比，候选与上游 mdadm 的 TestMessage 邮件（From/To/Subject/正文//proc/mdstat 快照）逐字节一致，`sendmail -t` argv 一致；`--assemble --scan --config` 对 `ARRAY devices=` 中扫描范围外的别名路径装配成功。包含这些改动的 `vm-test.sh` 全量回归第四次运行全绿（退出码 0）：89 个单元测试、19 项 CLI 契约、45 项 API E2E、54 个真实 loop 集成断言全部通过。回归期间三次失败均非代码缺陷而是共享虚拟机环境干扰（mon43 复验镜像、演示服务 `/usr/local/bin/raidman serve` 自动重装 demo 阵列被全盘扫描吸入装配），已停用演示服务并强化集成测试环境检查：动态接管所有 `clear`/`inactive` 槽位（不再限于固定槽位名），测试开始前自动解绑全部遗留 loop 设备。

本次回归修复清单（2026-11-30 至 12-01 验证阶段发现并修复，全部有 VM 现场证据）：

1. **reshape monitor fd 跨进程传递失效（数据安全级）**：`ReshapeMonitor` 的 `source_fds` 标记 `serde(skip)`，环境变量 payload 反序列化后 fd 列表恒为空，monitor 子进程首轮 critical-section 备份报“备份设备 role 不可用”退出——reshape 期间实际无数据备份且备份文件无人删除。改为 monitor 子进程自行只读打开成员（fd 数字依赖进程 fd 表，无法跨越 fork+exec 由 JSON payload 传递），父进程 spawn 仅保留 fail-fast 预检；VM 实测 RAID5→RAID6 迁移备份正常、成功后主备份文件删除仅余检查点边车。
2. **zero-superblock 排他打开误报 EBUSY**：候选对擦除路径使用 `O_EXCL`，kpartx/dm holder 持有底层 loop 时误报 EBUSY；上游对照实验确认上游 zero-superblock 用普通 `O_RDWR` 且同样场景成功擦除，已对齐（create/add 等写路径的排他护栏保留）。
3. **stop 不存在阵列的语义对齐上游**：候选此前报内部锁目录错误；现按上游输出 `error opening /dev/mdXXX: No such file or directory` 并退出码 1，且不再触发内核为不存在设备自动创建槽位（集成测试新增期望案例覆盖）。
4. **集成测试脚本自身缺陷**：/proc/mdstat 设备名行 `md127 :` 冒号与名字间有空格，awk `substr($1, length($1))` 误砍末位数字致 scan 段静默死亡（3 处改 `{print $1}`）；dm 分区成员 stop 后内核以 `clear` 槽位保留数秒（上游同样），环境检查改为对 `clear`/`inactive` 残留槽位自动接管清理，仅真正活动阵列才拒绝测试。

- 自动复现命令：`sudo scripts/mdadm-parity.sh`；可用 `RAIDMAN_NATIVE_BIN`、`RAIDMAN_PARITY_REPORT` 和 `RAIDMAN_PARITY_README` 覆盖默认路径。退出码 0 表示没有失败，且所有 KNOWN 差异均能在本节目录中找到对应 marker。

该验证证明兼容入口不调用外部 mdadm。`--backup-file` 的主文件已与上游一致采用 `md_backup_data` 双槽 critical-section 数据备份并在成功后删除；差异在于项目额外依赖 `.raidman-checkpoint.json` 边车文件记录元数据，上游无此文件且跨重启恢复直接读取备份文件。

## 功能

- `raidman-mdadm` 风格 CLI：`--create`、`--assemble`、`--build`、`--examine`、`--detail`、`--manage`、`--grow`、`--stop`、`--wait`、`--action`、`--zero-superblock`、`--incremental`、`--query`、`--monitor`。
- REST API：阵列、成员、磁盘、分区、诊断、恢复、迁移、盘位、兼容参数执行、能力查询和审计。
- JWT 登录认证：除 `/health` 和登录接口外，`/api/*` 均需要 Bearer Token。
- Vue 管理界面：登录、总览、阵列创建/装配/构建/停止、成员管理、Grow、Examine、磁盘与分区、诊断、恢复、迁移、盘位、设置与审计。
- 物理磁盘自动检测：每次请求重新扫描 `/sys/class/block`，跳过容量为 0 和 `hidden=1` 的设备，识别传输类型（nvme/ata/usb/scsi/virtio/mmc/xen/loop）、介质（`queue/rotational`）、可移动标记、是否已被挂载以及是否已是阵列成员，设备名按数字自然排序（`loop2` 排在 `loop10` 之前）；热插拔的盘无需重启服务即可出现。
- 稳定盘位身份：优先 WWN，其次序列号、UUID、`/dev/disk/by-path` 控制器路径、设备 ID；支持绑定、解析、对账和路径变化检测。
- GPT 分区 RAID：从多块磁盘中选择多个分区作为成员，规划 1 MiB 对齐和 Linux RAID 类型 `0xFD00`。
- 诊断：健康、降级、故障成员定位、同步/重塑进度和非活动阵列。
- 硬盘健康：始终采集 `/sys/block/<disk>/device/state`、`/sys/block/md*/md/dev-*/bad-blocks` 与阵列成员归属；系统装有 `smartmontools` 时委托 `smartctl -x -j` 读取 SMART 状态、温度、通电时长、重映射/待映射/不可修复扇区和闪存寿命，并按阈值折算成 `warning`/`critical` 结论并入诊断流。可用 `raidman health` 或 `GET /api/disks/health` 查看。
- 恢复：阵列装配、健康替代盘重建、一致性校验；拒绝为降级 RAID0/linear 编造恢复计划。
- 在线迁移：内核支持的级别 takeover，以及 RAID4/5/6 同级别形状迁移；不支持的组合返回不可行计划。
- reshape 元数据检查点：记录迁移前的阵列几何信息和每个成员的原始 v1.2 超级块。

## 项目结构

```text
.
├── Cargo.toml                 # Rust workspace
├── crates/
│   ├── core/                  # 原生后端、CLI 解析、超级块、发现、身份、诊断、恢复、迁移、分区
│   ├── server/                # Axum REST API、JWT、认证、审计、静态 Web 托管
│   └── cli/
│       └── src/bin/
│           ├── mdadm.rs       # Rust 原生 raidman-mdadm 兼容入口（源码文件名保留）
│           └── raidman.rs     # 高级管理 CLI 与服务入口
├── web/                       # Vue 3 + TypeScript + Vite
├── scripts/                   # 安装、开发、测试、CLI 契约、E2E、虚拟机脚本
├── deploy/                    # systemd、环境变量和 nginx 模板
└── docs/                      # 功能审查、效率对比、界面截图
```

## 环境要求

- Linux，启用 `md_mod`。
- Rust stable；`Cargo.toml` 声明最低版本 1.85，依赖版本由 `Cargo.lock` 锁定。
- Node.js 22.12+ 和 npm；前端依赖版本由 `web/package-lock.json` 锁定。
- 分区操作需要 `sfdisk` 和 `partprobe`；当 loop 的 `max_part=0` 时，分区服务自动使用 `sgdisk + kpartx`。可选 `wipefs`、`mkfs.ext4`、`mkfs.xfs`、`mkfs.btrfs`。
- 真实集成测试需要 root、loop 设备支持以及上述系统工具。若 loop 的 `max_part=0`，分区测试自动使用 `sgdisk + kpartx`。
- **无需安装 mdadm。**

## 快速开始：模拟后端

无需 root，也不会操作真实磁盘：

```bash
git clone https://github.com/TechWander/RaidMan.git
cd RaidMan
./scripts/dev.sh
```

默认访问：

- Web：<http://127.0.0.1:8787>
- 健康检查：<http://127.0.0.1:8787/health>
- 默认用户名：`admin`
- 默认开发密码：`raidman-development-password`

开发脚本会将模拟状态写入 `.state/simulation.json`。删除该文件后重新启动即可重置模拟环境。

也可以手动启动：

```bash
RAIDMAN_BACKEND=simulation \
RAIDMAN_STATE_FILE=/tmp/raidman-state.json \
RAIDMAN_ADMIN_PASSWORD=raidman-development-password \
RAIDMAN_JWT_SECRET=raidman-development-jwt-secret-change-me \
RAIDMAN_BIND=127.0.0.1:8787 \
cargo run -p raidman-cli --bin raidman -- serve
```

## 构建与测试

```bash
cargo fmt --all -- --check
cargo test --workspace --all-targets
cargo build --workspace --release

npm --prefix web ci
npm --prefix web run typecheck
npm --prefix web test
npm --prefix web run build
```

产物：

- `target/release/raidman`
- `target/release/raidman-mdadm`：Rust 原生兼容 CLI
- `web/dist/`

一键运行格式、单元测试、前端测试、release 构建、CLI 契约和 API E2E：

```bash
./scripts/test-all.sh
```

项目使用 `tsc --noEmit` 检查 TypeScript，由 Vite 编译 Vue SFC；当前没有 `vue-tsc` 的 Vue 模板级类型检查。

## 安装

```bash
cd RaidMan
sudo ./scripts/install.sh
```

默认安装位置：

- `/usr/local/bin/raidman`
- `/usr/local/bin/raidman-mdadm`：Rust 原生兼容 CLI
- `/usr/local/lib/raidman/raidman-mdadm`：同一原生二进制的数据目录副本
- `/usr/local/lib/raidman/web/`
- `/etc/raidman/raidman.env`
- `/var/lib/raidman/`

安装脚本不会创建、覆盖或链接 `/usr/local/bin/mdadm`。兼容入口统一使用 `raidman-mdadm`，避免与系统原生 mdadm 混淆。

安装并启用 systemd：

```bash
sudo INSTALL_SYSTEMD=1 ./scripts/install.sh
# 编辑 /etc/raidman/raidman.env
sudo systemctl enable --now raidman
```

可用 `PREFIX`、`CONFIG_DIR`、`STATE_DIR`、`SKIP_BUILD=1` 自定义安装行为。修改 systemd 路径时需同步调整 unit 中的 `ExecStart`、`WorkingDirectory` 和 `RAIDMAN_WEB_ROOT`。

## 环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RAIDMAN_BACKEND` | `system` | `system` 或 `simulation`/`sim`/`mock` |
| `RAIDMAN_STATE_FILE` | 无 | 模拟后端 JSON 状态文件；不设置时仅保存在内存 |
| `RAIDMAN_SLOT_REGISTRY` | `/var/lib/raidman/slots.json` | 盘位身份注册表 |
| `RAIDMAN_BIND` | `127.0.0.1:8787` | REST/Web 监听地址 |
| `RAIDMAN_WEB_ROOT` | `web/dist` | 前端构建产物目录 |
| `RAIDMAN_ADMIN_USER` | `admin` | 管理员用户名 |
| `RAIDMAN_ADMIN_PASSWORD` | 必填 | 至少 12 个字符 |
| `RAIDMAN_JWT_SECRET` | 启动时随机生成 | 建议显式设置，至少 32 个字符 |
| `RAIDMAN_CORS_ORIGIN` | `http://localhost:5173,http://127.0.0.1:5173` | 逗号分隔的允许来源 |
| `RAIDMAN_BCRYPT_COST` | `12` | bcrypt cost，限制在 4–16 |
| `RAIDMAN_SMARTCTL` | 自动探测 | 指定 `smartctl` 路径（容器/Nix 等非标准安装位置）；文件名必须是 `smartctl` |
| `RAIDMAN_INCLUDE_LOOP_DEVICES` | 未设置 | 仅测试用：放行 loop 盘进入磁盘发现（生产默认过滤 loop） |

不存在用于指定外部 mdadm 程序的环境变量。未显式设置 JWT 密钥时，每次启动都会生成随机密钥，旧 Token 会失效。生产环境必须显式设置高强度随机密钥，并通过 HTTPS 访问。

## CLI 使用

### 原生兼容入口

构建后直接执行：

```bash
sudo ./target/release/raidman-mdadm --create /dev/md0 \
  --level raid1 --raid-devices 2 --metadata 1.2 --run /dev/sda /dev/sdb

sudo ./target/release/raidman-mdadm --detail /dev/md0
sudo ./target/release/raidman-mdadm --examine /dev/sda
sudo ./target/release/raidman-mdadm --assemble /dev/md0 --run /dev/sda /dev/sdb
sudo ./target/release/raidman-mdadm --manage /dev/md0 --fail /dev/sdb
sudo ./target/release/raidman-mdadm --manage /dev/md0 --add /dev/sdc
sudo ./target/release/raidman-mdadm --grow /dev/md0 --level raid6 --raid-devices 4 \
  --add /dev/sdd --backup-file /root/md0-checkpoint.json
sudo ./target/release/raidman-mdadm --wait /dev/md0

# 事件监控（oneshot 或守护进程）
sudo ./target/release/raidman-mdadm --monitor --daemonise --pid-file /run/raidman-monitor.pid \
  --mail ops@example.com /dev/md0
sudo ./target/release/raidman-mdadm --monitor --oneshot --mail ops@example.com /dev/md0
```

真实 `--detail` 输出（降级 RAID1，loop 成员测试阵列）：

```console
$ sudo raidman-mdadm --detail /dev/md127
/dev/md127:
           Version : 1.2
     Creation Time : Tue Dec  1 03:33:59 2026
        Raid Level : raid1
        Array Size : 64512 (63.00 MiB 66.06 MB)
     Used Dev Size : 64512 (63.00 MiB 66.06 MB)
      Raid Devices : 2
     Total Devices : 1
       Persistence : Superblock is persistent

       Update Time : Tue Dec  1 05:54:04 2026
             State : clean, degraded
    Active Devices : 1
   Working Devices : 1
    Failed Devices : 0
     Spare Devices : 0

Consistency Policy : resync

              Name : lc:127  (local to host lc)
              UUID : 50885b49:57937458:5309d919:3851edf0
            Events : 415

    Number   Major   Minor   RaidDevice State
       0       7        2        0      active sync   /dev/loop2
       -       0        0        1      removed
```

参数由 Rust 解析器直接处理，不经过 shell，也不会启动外部 mdadm。CLI 保留 mdadm 风格的选项语法，并使用 `raidman-mdadm:` 输出前缀，但不保证覆盖 mdadm 的全部选项和提示文本；与上游同文案的设备错误行（例如 `mdadm: cannot open …`）按上游保持一致，属于运行时对齐的一部分。

原生 CLI 的语法错误和模式选项冲突返回退出码 `2`；设备不存在、非块设备、权限不足、活动阵列、无效超级块和不支持的能力等运行时错误返回 `1`；底层命令错误保留原退出码。`--detail --test` 返回 0–4 的健康状态，`--manage --test` 无变更时返回 `0`。

高级 CLI 也提供兼容参数透传：

```bash
sudo ./target/release/raidman compat --detail /dev/md0
```

### 高级管理 CLI

```bash
# 发现阵列、物理磁盘和分区
sudo ./target/release/raidman --json discover

# 绑定槽位并在热插拔/重排后解析当前路径
sudo ./target/release/raidman --json slots bind --selector /dev/sda --slot A1
sudo ./target/release/raidman --json slots reconcile
sudo ./target/release/raidman --json slots resolve --selector A1

# 诊断阵列
sudo ./target/release/raidman --json diagnose /dev/md0

# 硬盘健康巡检（内核状态 + md 坏块 + 可选 SMART），可只看单盘
sudo ./target/release/raidman health
sudo ./target/release/raidman --json health /dev/sdb

# 先生成恢复计划，再加 --execute 执行
sudo ./target/release/raidman --json recover --array /dev/md0 --replacement /dev/sdc
sudo ./target/release/raidman recover --array /dev/md0 --replacement /dev/sdc --execute

# 先生成迁移计划，再加 --execute 执行
sudo ./target/release/raidman --json migrate --array /dev/md0 \
  --target-level raid6 --add-disk /dev/sdd --backup-file /root/md0-checkpoint.json
sudo ./target/release/raidman migrate --array /dev/md0 \
  --target-level raid6 --add-disk /dev/sdd --backup-file /root/md0-checkpoint.json --execute
```

迁移计划只接受活动、健康且已完成同步的阵列。Linux md 并非支持任意级别在线转换，例如 RAID1 → RAID5 会被拒绝，应采用离线复制迁移。RAID0 personality 不支持 `diskops` 或 takeover，因此 RAID0 → RAID4/5 会在修改阵列之前被拒绝。RAID6 → RAID5 已在真实 loop 上验证会被当前内核以 `EINVAL` 拒绝，因此规划器和原生 grow 都会在写入前拒绝该组合。当前代码包含 RAID4↔RAID5、RAID5→RAID6 和 RAID4/5/6 同级别扩容路径；实际可用性取决于目标内核，未经目标环境验证的转换不应直接用于生产数据。

### reshape 元数据检查点

级别迁移和形状迁移必须提供 `--backup-file`：

- 路径必须尚不存在，父目录必须已存在。
- 主备份文件以 `0600` 权限独占创建并 `fsync`；reshape 过程中 monitor 进程按上游 `md_backup_data-1/-2` 双槽格式在其偏移 0 写入 512 字节头、偏移 4096 起写入 critical-section 数据，布局与 mdadm Grow.c 一致。
- JSON 元数据检查点写入独立的 `<备份路径>.raidman-checkpoint.json` 边车文件，同样以 `0600` 独占创建并 `fsync`；包含迁移前级别、layout、chunk、成员容量，以及每个成员原始的 4096 字节 v1.2 超级块。
- 路径必须位于阵列及成员块设备之外。
- 边车文件的 `data_backup` 字段固定为 `false`，表示检查点自身不保存数据。

**reshape 成功后主备份文件会被删除（对齐上游 `unlink(backup_file)`），边车检查点保留作迁移前元数据记录；两者都不是完整数据备份，不能用于自动回滚，且跨重启恢复依赖边车而非上游读取备份文件的机制。** 执行 reshape 前仍必须准备阵列之外的独立数据备份。失败时主文件与检查点均保留用于诊断；重试前需将其移走或选择新路径。`--continue` 从内核已有 reshape 元数据恢复，不接受新的检查点参数。

### 分区 RAID

创建分区规格 JSON：

```json
[
  {"disk": "/dev/sda", "label": "data-a", "size_mib": 4096, "type_code": "0xFD00"},
  {"disk": "/dev/sda", "label": "data-b", "size_mib": 4096, "type_code": "0xFD00"},
  {"disk": "/dev/sdb", "label": "data-c", "size_mib": 4096, "type_code": "0xFD00"}
]
```

预览并应用：

```bash
sudo ./target/release/raidman --json partitions plan partitions.json
sudo ./target/release/raidman partitions apply partitions.json \
  --confirm-destructive --wipe-signatures
```

规划会检查容量、重复标签、分区类型和挂载状态。应用会重建指定磁盘的 GPT 分区表，属于破坏性操作。所有分区从 2048 扇区（1 MiB）开始，默认类型为 Linux RAID `0xFD00`（GPT GUID `A19D880F-05FC-4D3B-A006-743F0F84911E`）。普通块设备使用 `sfdisk + partprobe`；loop 在 `max_part=0` 时使用 `sgdisk + kpartx`，计划成员路径为 `/dev/mapper/loopXpN`。应用后会等待块设备节点出现，超时时间为 30 秒。`--wipe-signatures` 会额外清除文件系统/RAID 签名。可选 `fs_type` 支持 `ext4`、`xfs`、`btrfs`，应用后仍需要由管理员挂载和配置开机挂载。

创建分区阵列：

```bash
sudo ./target/release/raidman-mdadm --create /dev/md1 \
  --level raid5 --raid-devices 3 --metadata 1.2 --run \
  /dev/sda1 /dev/sda2 /dev/sdb1

# 停止后可直接按分区路径重新装配
sudo ./target/release/raidman-mdadm --stop /dev/md1
sudo ./target/release/raidman-mdadm --assemble /dev/md1 --run \
  /dev/sda1 /dev/sda2 /dev/sdb1
```

超级块写入所选分区设备，不会写入整盘。真实 loop 测试已验证跨磁盘 GPT 分区、1 MiB 对齐、`0xFD00`、分区成员 UUID、显式分区路径装配和 `--assemble --scan` 装配。

## REST API

所有受保护接口使用：

```text
Authorization: Bearer <access_token>
```

登录示例：

```bash
curl -sS http://127.0.0.1:8787/api/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"your-password"}'
```

响应：

```json
{
  "access_token": "...",
  "token_type": "bearer",
  "expires_in": 28800,
  "user": {"username": "admin", "role": "administrator"}
}
```

使用 Token：

```bash
TOKEN='replace-with-access-token'
curl -sS http://127.0.0.1:8787/api/arrays \
  -H "Authorization: Bearer $TOKEN"
```

### 接口清单

| 方法 | 路径 | 认证 | 功能 |
|---|---|---:|---|
| GET | `/health` | 否 | 健康检查 |
| POST | `/api/auth/login` | 否 | 登录 |
| GET | `/api/auth/me` | 是 | 当前用户 |
| POST | `/api/auth/logout` | 是 | 记录退出并清除客户端 Token |
| GET | `/api/capabilities` | 是 | 后端与能力信息 |
| GET | `/api/arrays` | 是 | 阵列列表 |
| GET | `/api/arrays/{name}` | 是 | 阵列详情 |
| GET | `/api/arrays/{name}/diagnostics` | 是 | 阵列诊断 |
| GET | `/api/diagnostics` | 是 | 全部阵列诊断 |
| GET | `/api/disks` | 是 | 磁盘与分区：含 transport、介质、可移动、挂载与阵列成员标记 |
| GET | `/api/disks/health` | 是 | 硬盘健康（内核状态、md 坏块、可选 SMART）；`?refresh=1` 跳过 120s 缓存重采 |
| POST | `/api/arrays/create` | 是 | 创建阵列 |
| POST | `/api/arrays/assemble` | 是 | 装配阵列 |
| POST | `/api/arrays/build` | 是 | 无元数据构建阵列 |
| GET | `/api/arrays/{name}/examine?device=/dev/sda` | 是 | 检查成员元数据 |
| POST | `/api/arrays/{name}/stop` | 是 | 停止阵列 |
| POST | `/api/arrays/{name}/manage` | 是 | add/remove/fail/replace/readd/readonly/readwrite |
| POST | `/api/arrays/{name}/grow` | 是 | 容量、级别、设备数、chunk/layout、检查点；bitmap 仅接受 `none` |
| POST | `/api/mdadm/execute` | 是 | 原生兼容参数执行，不调用外部程序 |
| GET | `/api/slots` | 是 | 盘位对账结果 |
| POST | `/api/slots/reconcile` | 是 | 保存最新盘位路径 |
| POST | `/api/slots/bind` | 是 | 绑定盘位 |
| GET | `/api/slots/resolve?selector=A1` | 是 | 解析当前设备 |
| POST | `/api/partitions/plan` | 是 | 分区规划 |
| POST | `/api/partitions/apply` | 是 | 破坏性分区应用 |
| POST | `/api/recovery/plan` | 是 | 恢复计划 |
| POST | `/api/recovery/execute` | 是 | 服务端重算并执行恢复计划 |
| POST | `/api/migrations/plan` | 是 | 迁移计划 |
| POST | `/api/migrations/execute` | 是 | 服务端重算并执行迁移计划 |
| GET | `/api/audit` | 是 | 内存审计日志 |

`/api/mdadm/execute` 的路径名只为兼容既有 API；它把参数交给 Rust 原生解析器。恢复和迁移执行接口只接受高层参数，并由服务端重新生成计划，避免直接执行客户端提交的命令数组。破坏性分区操作必须显式传入 `"confirm_destructive": true`。

错误响应格式：

```json
{
  "error": {
    "code": "VALIDATION",
    "message": "具体错误原因"
  }
}
```

完整请求/响应类型可在 `crates/server/src/api.rs` 和 `web/src/api/types.ts` 中查阅。API 错误会映射为相应状态码：参数错误 `400`、权限不足 `403`、设备不存在 `404`、阵列已活动 `409`、非块设备/无效超级块/不支持的能力 `422`。

## Web 管理界面

- 总览：阵列数量、容量、降级状态、健康摘要。
- 阵列：Create、Assemble、Build、Examine、Stop。
- 阵列详情：成员状态、Manage、Grow、Diagnostics、Examine。
- 磁盘与分区：自动轮询检测热插拔磁盘、稳定身份、槽位绑定/解析、路径变化、分区规划与应用；硬盘健康巡检表显示内核状态、SMART 结论与指标，采集失败原因（如虚拟盘不支持 SMART）随证据展示。
- 顶栏常驻当前用户与退出登录入口，侧栏收起的窄屏也能退出。
- 阵列弹窗的「本机可用磁盘」快选：物理盘排在 loop 之前，已挂载的盘（含系统盘）置为不可选，阵列现有成员不再出现。
- 诊断：按严重级别筛选，查看故障盘证据与建议。
- 恢复与迁移：两阶段“计划预览 → 风险确认 → 执行”。
- 设置：后端能力、原生兼容参数和审计日志。

前端将 JWT 保存在 `localStorage` 的 `raidman.access_token`，路由守卫和 API 401 事件共同处理登录失效。生产环境必须在反向代理层启用 TLS。

## systemd 与 nginx 部署

1. 构建、安装并编辑 `/etc/raidman/raidman.env`。
2. 确认管理员密码至少 12 字符、JWT 密钥至少 32 字符。
3. 保持服务默认只监听 `127.0.0.1:8787`。
4. 使用 `deploy/nginx.conf.example` 作为反向代理起点。
5. 配置 TLS 证书和 HTTP → HTTPS 重定向；不要直接将未加密的公网端口暴露给浏览器。
6. 如需远程 API，调整 `RAIDMAN_CORS_ORIGIN`，仅添加可信来源。

服务以 root 运行，因为真实阵列和分区操作需要特权。unit 启用了 `ProtectSystem`、`ProtectHome`、`NoNewPrivileges` 等限制，但仍可写 `/var/lib/raidman` 和系统块设备。部署前应在测试虚拟机验证 systemd 限制不影响目标环境。

## 自动化测试

### CLI 兼容契约

```bash
cargo build --workspace --release
./scripts/cli-compat.sh
```

脚本比较无参数、帮助、版本、未知选项、Create/Assemble 帮助、不存在的阵列/成员等场景的 stdout、stderr 和退出码，并把旧 mdadm 环境变量设置为无效路径，验证原生后端没有外部依赖。

### 真实 mdadm parity

该测试**只在隔离虚拟机中运行**，会创建并销毁 loop 设备和临时 md 阵列。运行前需要临时安装上游 mdadm；生产代码和正式回归测试均不依赖它。

```bash
sudo env RAIDMAN_PARITY_REPORT=./vm-artifacts/mdadm-parity \
  ./scripts/mdadm-parity.sh
```

脚本输出 `vm-artifacts/mdadm-parity/report.md` 和逐案例差异。退出码 `0` 表示全部运行时语义通过，或差异已由上述 `PARITY-*` marker 记录；退出码 `1` 表示存在未分类差异或 README 缺少 marker。grow 的立即 sysfs 状态仅作诊断，严格比较使用 idle 状态；超级块在停止阵列后采集，避免把内核异步刷新时机误判为字段错误。

### API E2E

```bash
./scripts/e2e-api.sh
```

脚本启动隔离的模拟后端服务，验证：

- 未认证 API 返回 401，错误密码返回 401，正确登录返回 JWT。
- SPA 直接路由可访问，静态页面可托管。
- 创建、诊断、Examine、故障标记、恢复重建、迁移、停止、装配、Build。
- 分区成员、盘位绑定/解析、破坏性确认和模拟命令隔离。
- 兼容参数执行与审计日志。

只依赖 Python 3 标准库，不需要 `jq`。

### 真实 loop 设备集成测试

```bash
sudo env RAIDMAN_ALLOW_DESTRUCTIVE=1 ./scripts/integration-test.sh
```

脚本只使用自己创建的 256 MiB loop 镜像，主要占用 `/dev/md127`，并临时使用 `/dev/md125` 和 `/dev/md126`；若这些阵列已存在会拒绝运行。覆盖：

- 真实 RAID1 创建、默认初始同步、成员 write-mostly/failfast 标志、detail、降级诊断和冗余读取。
- manage 批量 add/remove、成员标志修改、`--re-add`、安全检查和 `--test` 干跑。
- 替代盘重建、数据校验、停止后装配。
- 拒绝 RAID1 → RAID5 在线重塑。
- 跨磁盘 GPT 分区 RAID：通过分区服务应用计划，验证 1 MiB 对齐、`0xFD00`、分区而非整盘超级块、显式分区路径装配、scan 装配和数据校验。
- 强制要求 reshape 元数据检查点。
- RAID5 → RAID6 在线迁移、迁移后非降级状态、检查点内容、UUID 一致性和数据校验。
- RAID6 → RAID5 在当前内核上的无副作用拒绝，确保不会在失败前修改级别、成员数或数据。
- RAID0 → RAID4/5 的内核限制验证与无副作用拒绝。
- RAID4/5/6 同级别扩容、容量增长、扩容尾区域写入、检查点内容、UUID 一致性和数据校验。
- RAID0/RAID1 同级别在线扩容拒绝，以及 RAID1/4/5/6/10 的 `--size=max` 容量增长和数据校验。
- assemble `--test` 零副作用、`--scan` 多阵列装配、活动阵列拒绝、`--force` 事件数不一致处理、阵列一致性和数据校验。
- 设备不存在、非块设备、无效超级块、bitmap 拒绝和 CLI 退出码契约。

如果 `/sys/module/loop/parameters/max_part` 为 `0`，分区服务及脚本使用 `sgdisk` 写 GPT 并通过 `kpartx` 创建 `/dev/mapper/loopXp1` 成员；否则使用 `sfdisk + partprobe`。集成测试通过 `RAIDMAN_INCLUDE_LOOP_DEVICES=1` 显式允许发现 loop 盘；正常服务和 UI 默认仍过滤 loop 设备。脚本带有退出清理逻辑（含 dm 分区成员 stop 后 `clear` 槽位的自动释放，以及下一次启动时对残留 `clear`/`inactive` 槽位的接管清理），但仍应只在虚拟机中运行。中断时确认没有遗留 `/dev/md127`、`/dev/md126`、`/dev/md125` 或测试 loop 设备。

### 虚拟机测试

```bash
VM_HOST=<测试虚拟机地址> VM_USER=<用户名> VM_PORT=22 \
VM_KEY=<私钥路径> REMOTE_ROOT=/tmp/raidman-vm-test \
./scripts/vm-test.sh
```

脚本通过密钥免密 SSH 同步源码（不含 `target`、`node_modules`、`dist`、`.git`、`.state` 和 `vm-artifacts`），在虚拟机运行 `test-all.sh`，随后检查免密 sudo 并运行真实 loop 集成测试。仓库内的默认值指向作者的本地 libvirt 测试机，请按自己的环境覆盖；虚拟机需要预装 Node 22+ 与 Rust stable，且**不需要安装 mdadm**。

可跳过真实设备测试：

```bash
SKIP_ROOT_TESTS=1 ./scripts/vm-test.sh
```

虚拟机结束后源码保留在 `REMOTE_ROOT`，便于检查日志。

## 安全与运维边界

- RAID 不是备份。恢复、reshape 和分区操作前必须准备阵列之外的独立数据备份。
- `--backup-file` 主文件只在 reshape critical-section 窗口内缓存数据并在成功后删除，边车检查点只保存元数据；两者都不等于完整备份，也不能自动回滚。
- reshape 失败处理具备事务性补偿：元数据写入或成员添加失败会回滚本次已写的成员超级块与新增成员；reshape 已由内核推进后中断则通过 `--continue` 重建 monitor 恢复推进。中断后阵列可能处于降级/重塑中状态，仍需人工确认数据完整性。
- RAID0/linear 没有冗余，成员丢失后无法从其他成员恢复完整数据。
- 只对健康、未降级且已同步的阵列规划在线迁移。
- 盘位身份优先使用 WWN/序列号/UUID；缺少 udev 链接（`/dev/disk/by-id` 不存在）时退到 `/dev/disk/by-path` 控制器路径。设备 ID 和名称只是回退信息，不能替代硬件稳定身份。
- 已挂载的盘不会被 Web 选盘列表提供，但 `raidman-mdadm --create` 本身不阻止对挂载设备写入元数据；破坏性操作前仍需用 `lsblk`/`/proc/mounts` 自行确认。
- 盘位注册表更新和解析由 RAIDman 完成；Linux md 阵列自身的设备发现仍由内核负责。
- 当前为单管理员账号；审计日志保存在内存，重启后丢失；尚未实现登录限流、多租户和持久化审计。
- Web 服务拥有 root 权限时风险很高。应限制网络暴露、启用 TLS、保护环境文件和定期轮换密钥。
- CLI 并非 mdadm 全选项兼容；未实现选项应视为不支持，不要依赖其产生与 mdadm 完全一致的文本。
- 模拟后端用于功能测试，不应用于评估真实磁盘 I/O、重建耗时或硬件故障行为。

## 贡献方式

1. 除错字外的改动请先开 issue，便于确认范围。
2. 在分支上开发并补测试，提交前本地 `./scripts/test-all.sh` 必须通过。
3. `integration-test.sh`、`mdadm-parity.sh` 只在可丢弃的虚拟机里运行，并把结果摘要写进 PR。
4. 保持 `cargo fmt --all` 与 `npm --prefix web run typecheck` 干净；commit message 说明“为什么”而不只是“改了什么”。
5. 改动 mdadm 可见行为时，请在同一个 PR 里更新本文件的兼容矩阵与 `PARITY-*` marker。

贡献即表示同意你的贡献以 Apache License 2.0 授权。

## 许可

Apache License 2.0，见 [LICENSE](LICENSE)。SPDX 标识：`Apache-2.0`。

RAIDman 是独立项目，与 `mdadm` 项目无隶属或背书关系；`mdadm` 仅作为行为参考，构建和运行都不需要它。
