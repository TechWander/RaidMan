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

真实操作需要 Linux、可用的 `md_mod` 内核模块、块设备权限，通常还需要 root。当前持久元数据实现面向 v0.90 与 v1.x；external 元数据格式和未实现的 mdadm 选项会明确拒绝。

## 已知边界与 mdadm 兼容矩阵

### 已知边界

- 持久元数据支持 `0.90`、`1.0`、`1.1`、`1.2`：候选自己序列化 `super0` 与 `super1`（含三种 1.x 超级块位置、校验和与 `--update=metadata` 的 0.90→1.0 转换）；`imsm`/`ddf`/`gpt`/`mbr` 等 external 布局仍不做容器，但**拒绝面已按上游逐字复刻**：create 的 autolayout 门（`Create.c:662-667`）与排在它前面的备盘门（`Create.c:592-595`，只吃 `.external = 1` 的那两张 superswitch 表）、ddf 的形状表与逐盘两支（`super-ddf.c:3321-3333`/`3367-3375`/`3383-3387`，含外面那层 `if (verbose)`）、`-x`/`--spare-devices` 的三道解析期门（`mdadm.c:630-634`/`635-639`/`640-644`，反向门在 `506-510`）、examine 的退 0 退化（`Examine.c:113-117`）、assemble 的 `no RAID superblock` + assembly aborted（`Assemble.c:300-305`/`338`）、zero-superblock 的 `Kill.c:47-82` 四支分叉，真值见 `docs/feature-audit.md` 第 36 节（VM g190 四轮共 98 条探针，末轮 95 IDENTICAL / 3 支上游崩溃，36.7）。仍是功能缺口的是容器本身：上游 `-e ddf --level=container` 真能建容器，候选在那里报自己的中文缺口而不是伪逐字。
- 内部位图（`--bitmap=internal`）与外部位图文件（`--bitmap=<路径>`，照上游 `CreateBitmap` + `SET_BITMAP_FILE`）已在 create/build/grow/assemble 四个入口实现，`--bitmap-chunk`、`--delay`、`--write-behind` 随之生效；cluster-md 的盘上侧也已复刻（`write_bitmap1`/`write_bitmap0` 逐槽写、`is_bitmap_dirty` 读侧、`nodes>254` 与 `cluster md only works with superblock 1.2` 门、`--assemble --nodes=N --home-cluster=X` 与 `--update=nodes`/`home-cluster`/`no-bitmap` 三支，见第 28 节），但 `--create --bitmap=clustered` 仍退 1 报 `Something wrong with dlm library`——那正是上游没链接 libdlm 时自己给出的文案，跨节点 DLM/CSM 加锁本身不在范围。上游 mdadm 在创建 **>100 GiB** 的 RAID1/4/5/6/10 时会自动启用内部 write-intent bitmap（`Create.c` 并打印 `automatically enabling write-intent bitmap on large array`），候选同样照它；需要该容量档位不出现在超级块里就显式给 `--bitmap=none`（上游对应 `--bitmap=no`）。
- 在线形状迁移（修改 `raid-devices`、`chunk` 或 `layout`）覆盖 RAID4/5/6，外加 RAID1 的同级别`raid-devices` 抬盘数：那一条按 `Grow.c:3229-3268` 的 `backup_blocks == 0` 捷径只写 sysfs `raid_disks`，不建备份区也不重塑（parity `growr1-force`/`growr1-disks`），反向削盘两侧同为 `mdadm: failed to set raid disks` 退 1、因此不算支持。RAID0 和 RAID10 的同级别在线扩容会明确拒绝，需停机后离线重建。
- RAID0/linear 不支持在线调整组件容量，RAID0 的 `--size=max` 也会明确拒绝。RAID1/4/5/6/10 的 `--size=max` 已在真实 loop 环境验证。
- 默认创建 RAID1/4/5/6/10 时会执行初始同步，避免旧数据成员产生不一致的冗余数据；只有确认成员数据一致时才可使用 `--assume-clean` 跳过同步。默认 data offset 按元数据版本（0.90/1.0/1.1/1.2 的超级块位置不同）、设备容量、bitmap 预留、chunk 和 1 MiB 对齐计算；只读 create 不启动读写阵列。
- native grow 由内核维护 reshape 元数据（1.x 与 0.90 同样交由内核），用户态不预先改写成员超级块；阵列活动期间的磁盘读取可能晚于 sysfs，停止阵列后的稳定元数据才是持久化比较基准。
- `--assemble --scan` 会扫描可发现的 v1.x 与 0.90 超级块并规划多个阵列，已活动的 UUID 会跳过；扫描候选并入 mdadm.conf `ARRAY` 行 `devices=` 指定的路径（上游 config.c 同名行为，可覆盖常规扫描范围之外的成员路径），不存在的路径忽略；显式装配遇到活动阵列则报错。命名与上游一致：优先用超级块 `name` 字段经 `create_mddev()` 创建 `/dev/md/<name>`（含 udev 不在位时的 `mknod` 回退与 `/run/mdadm/map` 登记），名称无效或已被占用时自动分配 `mdN`。
- `--assemble --force` 允许使用事件数不一致的成员进行降级装配，但不等于完整数据修复，也不保证自动执行全阵列重建；装配后仍应运行一致性检查并准备独立备份。
- Create/Build/Assemble/Manage/Grow 的 `--test` 为干跑，不写入元数据或改变阵列；退出码与输出与上游逐字节一致（create/build/assemble/grow 同为 2，MANAGE 按 `Manage.c:1721-1729` 只用它改写返回码）；`--detail --test` 使用 0–4 表示健康状态。
- CLI 不是 mdadm 全选项兼容实现。已知但未实现的选项、bitmap 和不支持的级别组合会返回用户可见错误，不会静默忽略。
- 上游只在 `make everything` / `make test` 里构建的辅助程序（`raid6check`、`test_stripe`——旧文档误作 `test_restripe`——与 `swap_super`）**不在复刻目标内**：它们不参与 `mdadm` 的 argv 解析，`make install` 也不装（VM 上 Ubuntu `4.3-1ubuntu2.1` 实测 `dpkg -L mdadm` 只有 `/sbin/mdadm` 与 `/sbin/mdmon`，四个名字 `command -v` 全部报缺）；`probe_roms` 在 4.3 里更不是独立程序（`probe_roms.c` 无 `main()`，只在 `OBJS`/`MON_OBJS` 里为 `--detail-platform` 扫 `/dev/mem` 的 option ROM）。逐条判定理由见 `docs/feature-audit.md` 第 7.3 节。
- `--monitor` 事件监控已实现：oneshot/daemon、Fail/Rebuild/TestMessage/DeviceDisappeared/SpareActive/MoveSpare 事件、`--mail`/`--program`/`--syslog` 出口与 `autorebuild.pid` 共享。邮件与上游一致经 popen("/usr/sbin/sendmail -t") 真实投递（VM 实测邮件内容与上游逐字节一致；sendmail 缺失时同样只产生 shell 的 not found 输出）；`--mail` 缺省时回退配置文件 `MAILADDR`，From 头取 `MAILFROM`（缺省 `mdadm monitoring <root@主机名>`）；`MONITORDELAY` 与 `ARRAY` 段的 `spare-disks=`/`spare-group=` 已解析（前者作为未显式给 `--delay` 时的轮询间隔，后者参与期望备用盘数与事件输出），并按上游 `Monitor.c:1167-1232 try_spare_migration()` 执行跳阵列备用盘抓取——降级且自身无备用盘的阵列会从同 `spare-group` 的另一台摄盘，并发 `MoveSpare` 事件；`--oneshot`/`--no-sharing` 同上游会关掉该能力（`mdadm.c:869-882`），ARRAY 行也必须带身份关键字才会被保留（`config.c:634-638`）；阵列发现依赖 `/proc/mdstat`  自动补入（与上游行为一致）。
- 成员为 device-mapper/kpartx 分区时，`--stop` 后内核槽位可能以 `clear` 状态保留数秒（实测上游 mdadm 同样行为）；活动性判断以 `array_state` 为准。
- 在线迁移和 reshape 的最终可用性取决于目标 Linux 内核；未经目标内核验证的组合不应用于生产数据。
- 硬盘健康不自带 SMART 协议栈：SMART 指标依赖系统的 `smartctl`，未安装、无权限或盘/控制器不支持时只给出内核层结论，并把“没有采集器/没采到”与“采集通过”区分显示。RAIDman 会拒绝把指向自身的可执行文件当采集器（文件名必须是 `smartctl`），委托不会回调 `raidman`/`raidman-mdadm`。
- 健康采集由 API/CLI 请求触发并缓存 120s，服务本身没有独立定时器，也不保存历史：没有页面或脚本访问时不会周期采集，趋势曲线、SMART 自检调度和基于历史的预测不在实现范围内。loop 等虚拟盘直接跳过 SMART。阈值（温度 60/70°C、寿命 80/95%、待映射与不可修复扇区 >0、重映射 >0）当前固定，不对外暴露配置项。

### mdadm 兼容覆盖对照

对照基线为上游 [mdadm(8)](https://man7.org/linux/man-pages/man8/mdadm.8.html) 的主要操作模式和关键选项。状态含义：**已实现**表示有完整原生代码路径；**已实现但受限**表示仅支持特定格式、级别、组合或内核能力；**未实现**表示明确拒绝或仅解析而不产生效果；**不适用**表示该选项与指定模式组合无关。

下表共 59 行（18 个操作模式、22 个关键选项、19 个其他常见选项与明确缺口），在 `parity-v70` 基线下是 **0 行未实现 / 1 行部分实现 / 27 行已实现但受限 / 30 行已实现**；每行的上游源码位置、逐字文案与对拼证据记在 `docs/feature-audit.md`，本基线的构件身份与验收数字见 [docs/release-notes/parity-v70.md](docs/release-notes/parity-v70.md)。

#### 操作模式

| 模式 | 状态 | 当前范围与限制 |
|---|---|---|
| `--create` | 已实现但受限 | 持久阵列支持 `--metadata=0.90/1.0/1.1/1.2`（默认 1.2，接受 `1.20`/`0.9`/`0.90` 写法）；支持成员/spare、chunk/layout、size、成员标志、分区成员、干跑、初始同步，以及 `Create.c:849-881` 的四条盘检告警（ext2/reiser/旧超级块/分区表）；external（imsm/ddf）明确拒绝 |
| `--assemble` | 已实现 | 装配 0.90 与 1.x 超级块；支持显式分区路径、`--scan`、`--force`、`--test`、`--uuid`/`--name`/`--super-minor` 筛选、`-b <路径>` 外部位图、`--update=<子动作>` 超级块修缀、`--no-degraded`、`--auto`；不装配 `--build` 的无元数据阵列；在途 reshape 的判定链本轮已按上游落码：`Grow_restart()` 的盘尾备份扫描（`Grow.c:4683-4825`）、`start_array()` 的 `Need a backup file to complete reshape of this array.`（`Assemble.c:1186-1196`）、`--invalid-backup` 的两处消费（`Assemble.c:700-705`/`1876-1880`）与失败路径的 `STOP_ARRAY` 回滚（`Assemble.c:1600-1601`）；`--freeze-reshape` 按 `mdadm.c:671-674` 只挂 ASSEMBLE/INCREMENTAL，且上游两个读者都在 `Grow_continue()` 入参上（`Assemble.c:1200-1202`/`2183-2184`），可到达形状加不加它逐字相同——真缺口是 `Grow_continue()` 的 fd 继承续做，取证见 `docs/feature-audit.md` 第 24 节；`--assemble --scan` 下 super-user 门（`mdadm.c:1366`）先于 scan 门（`1458`）的门序也已对齐，非 root 领 `must be super-user to perform this action`，见第 30.2 节 |
| `--build` | 已实现但受限 | 使用内核无持久元数据数组信息；`--bitmap=<路径>` 按上游 Build.c 有效（内部/clustered 位图与 `--build` 互斥），停止后不能通过 `--assemble` 恢复 |
| `--examine` | 已实现 | 解析 0.90 与 1.x（含强制布局 `-e`/`-X`）；支持单设备多参数、`--scan`、`--export`、`--brief`；`--examine-bitmap` 与 `--examine-badblocks` 按上游 `O_DIRECT` 读法实现 |
| `--detail` | 已实现 | 输出阵列几何、UUID、成员、同步/reshape 状态；支持 `--scan`（按 `/run/mdadm/map` 取名）、`--export`、`--brief` 与 0–4 健康退出码；`--detail-platform` 的无固件退化面已逐字复刻（第 34 节，VM g186 P1 的 97 探针两侧 md5 相同 + `scripts/cli-compat.sh` 11 例），仍报缺口的只有 IMSM 能力存在时的展示与端口枚举 |
| `--manage` | 已实现 | 支持 add/add-spare、remove、fail、re-add、replace、readonly/run/stop 和 write-mostly/failfast；`--test` 不是干跑（上游只在无成员动作落地时退 2），元数据更新按成员超级块版本（1.x/0.90）分派，活动成员必须先 fail 再 remove；给 **0.90** 阵列加盘的写侧也已按上游落码（`docs/feature-audit.md` 第 33 节）：模板从槽位号最小的那块 in-sync 成员超级块重新读回（`Manage.c:742-766`，连 `write_bitmap0(NoUpdate)` 原样抄回的位区一起），`add_to_super0()`（`super0.c:839-866`）只改 `disks[number]` 五个字 + `this_disk` + `sb_csum`，盘计数与 events 刻意不动、留给内核抬，再由 `store_super0()`（`super0.c:869-919`）整块 4096 字节照读照写；每个管理动作还先 `sysfs_freeze_array()`（`Manage.c:1623-1628`/`1691-1695`），且只在“确实是本次冻上的”那种返回下才在出口写回 `idle`（`sysfs.c:896-917`） |
| `--grow` | 已实现但受限 | 仅持久阵列；支持 RAID4/5/6 同级别形状迁移、RAID4↔RAID5、RAID5→RAID6、RAID1/4/5/6/10 组件扩容、`--array-size`、`--bitmap=internal\|<路径>\|none`；RAID1 的 `--raid-devices` 增减走 `Grow.c:3229-3280` 的 `backup_blocks == 0` 捷径（含 spare 预算文案，两头方向均实测对齐），linear 的 `--grow --add` 按 `Grow.c:98-272` `Grow_Add_device` 落码（其 `--size` 同上游报 `Cannot set device size … Invalid argument`）；形状迁移强制检查点与 `--backup-file`；**减少 raid-devices 的收缩 reshape 已在 1.x 上按上游落码（CLI/sysfs 面）**（第 35 节：上游从来没有“不支持收缩”那道门，候选逐字复刻它的四支——`analyse_change()` 的中间形态（`Grow.c:1470-1476` 把 raid0 减盘先抬成 raid4，于是 reduce 门 `Grow.c:3315-3323` 拦下后阵列确实留在 raid4/5 盘）、两道 spare 门（`Grow.c:3138-3161`）与 monitor 子进程的 `impose_level()`（`Grow.c:3640`）；VM g194 的 33 例两侧对拼 31 IDENTICAL），parity 的 `grow-shrink`/`grow-shrink-r5`/`grow-shrink-r0` 三支已从 KNOWN 翻成普通断言、`PARITY-GROW-SHRINK` 已摘；**无备份快路 `set_new_data_offset()`（`Grow.c:2478-2694`，从 `Grow.c:3346` 进入）已落码**：parity-v68 确认 `grow-shrink-nobk`（raid6/4 → raid5/3，`delta_disks == 0` 支）从 v67 唯一 FAIL 转 PASS，盘上四项几何（`data_offset=198656`/`data_size=325632`/`new_offset=194560`/`reshape_position=262144`）两侧逐字段全等（逐项反推见第 35.8 节，落码站点与公式见第 35.9 节）；同轮新增 `grow-shrink-nobk-r5`（`delta_disks < 0` 支）为唯一 FAIL，差异是 stderr 里的设备名（`/dev/loop22` vs `loop19`）——VM g195 strace 定位到两处候选自造：`sra->devs` 的 readdir 序（`sysfs.c:284-350`，候选原按 `(raid_disk, number)` 排序）与 `map_dev(major, minor, 0)` 全名（`mdadm.h:867-870`，候选原打 basename），g196 两侧 `grow.err` 逐字全等（见第 35.10 节），parity-v69 已确认 752/752 全绿；**0.90 元数据的 reshape 族已在 CLI/sysfs 面闭合**（第 38.2/38.6/38.7/38.9/38.10 节：候选原先按 `major_version == 0` 整族一句中文内部错误拒掉，而上游对非 external 元数据从不写盘上超级块 —— `reshape_super()` 首句 `return 0`（`Grow.c:871-872`），落盘的 reshape 字段全靠内核 `super_90_store()`（`md.c:1663-1671`）回写；`--level`/`--raid-devices`/`--layout`/`--data-offset`/`--add`/`--size`/`--chunk` 已逐门转写 —— g232 的 D1–D8 是 516/516 行两侧逐字、g235–g237 钉住 `--add` 族、g238/g239 取回几何族上游真值、g240 复验只剩三行重塑在途的 `Events` 采样，parity-v70 已把十七支（`grow-090-*` 八支 + `grow-090-add-*` 三支 + `grow-090-size*`/`-chunk-same`/`-layout-same` 六支，共 68 行）第一次带进全量套件，五类产物两侧逐字全等（见第 38.12 节））；两支仍在保证范围之外：无 `--backup-file` 时候选把关键区写进自造的 `/run/mdadm/mdadm-grow-<name>.<pid>.backup` 而不是上游的 spare 盘（有案可查的有意偏差，重塑结果两侧逐拍 md5 相同，见 38.2），以及半截中断之后的续做（`--grow --continue`、`minor_version > 90` 的 0.90 上的 `--update=revert-reshape`）—— 已判定纯 CLI/sysfs 面无法取证，三条理由与两条解除条件写在 38.11；RAID0 的容量变更仍按上游拒绝；两道 no-change 门（`mdadm.c:1647` 的 `no changes to --grow` 与 `Grow.c:2171` 的 `no change requested`）、级别/布局/位图互斥门按上游文案分开（取证见 `docs/feature-audit.md` 第 20、24 节） |
| `--stop` | 已实现 | 通过 `STOP_ARRAY` ioctl 停止指定活动阵列，多设备逐个分派与命名阵列（`/dev/md/<name>`）同样适用 |
| `--wait` / `--wait-clean` | 已实现 | 等待 `sync_action` 回到 idle/none，最长 600 秒；`--wait-clean` 对内部元数据按上游（`util.c` 的 `wait_clean` 只处理 external）立即退 0，且支持 `--scan` |
| `--action` | 已实现 | 上游白名单 `idle`/`frozen`/`check`/`repair`（`mdadm.c:987-995`），其余报 `action must be one of idle, frozen, check, repair` 退 2；多设备逐个通过 sysfs `sync_action` 执行 |
| `--zero-superblock` | 已实现 | 清除 0.90 与 1.x 各自的超级块位置；非 md 成员报 `Unrecognised md component device`；`--force` 对无超级块设备按上游同位置（默认 offset 8）清零；打开方式与上游一致为普通读写，成员仍被 dm/loop 持有（如 kpartx 映射）时不阻断 |
| `--dump` / `--restore` | 已实现 | 按 `Dump.c` 把超级块（含位图超级块）转储为文本、从文本还原；还原前的字段与路径门同上游 |
| `--monitor` | 已实现但受限 | oneshot/daemon 轮询 `/proc/mdstat`：TestMessage、Fail、RebuildStarted、Rebuild 百分比、DeviceDisappeared、SpareActive、MoveSpare；显式设备预 open 与上游一致（打不开打印 error opening 并跳过）；支持 `--scan` 自动纳管、`--delay`/`--increment`、`--pid-file`、`--daemonise`、`--no-sharing` 与 `autorebuild.pid` 共享；邮件与上游一致经 `/usr/sbin/sendmail -t` 真实投递，`--mail` 回退配置 `MAILADDR`，From 取 `MAILFROM`；`--program`/`--syslog` 正常执行；`MONITORDELAY` 与 `ARRAY` 段的 `spare-disks=`/`spare-group=` 已解析，并按 `Monitor.c:1167-1232` 执行跳阵列备用盘迁移（`--oneshot`/`--no-sharing` 同上游会关闭）；`devid_policy()` 的 `domain=` 域也已接（`domain_from_array()` 逐成员取域 → `domain_test()` 打在 `Monitor.c:1089-1094`，`auto=` 同批接入），见第 25 节 |
| `--incremental` | 已实现 | 按 `Incremental.c:49-644` 复刻整条链：前置门（块设备判定、`dev_open`、容器/foreign 判据）、conf 的 `DEVICE`/`AUTO`/`ARRAY` 匹配、trustworthy 四态与 `--homehost`/`--prefer` 取名、`/run/mdadm/map` 锁与 5a 建阵 / 5b 校验加盘、`count_active` + `enough` 的启动判定、`--export` 三行与退出码；`--incremental --scan` 按 map 遍历、`--incremental --fail` 走 `IncrementalRemove()` 的两道门；external 容器子阵列分支仍明确不在范围；`POLICY` 的 `auto=` 已按 `policy.c:365-380` 接入 `conf_test_metadata`（第 13 节），`action=`/`domain=` 两支也已落码（`policy_action_allows()`/`disk_action_allows()`/`domain_test()` 的五个消费端、`--path` 饼干与浮动 spare 收养门，parity `flo-*` 9 例，见 `docs/feature-audit.md` 第 25 节） |
| `--query` | 已实现 | 区分活动阵列/未启动超级块成员/非 md 设备，0.90 补 `device N in M device` 行；对未激活 md 节点报 `does not appear to be active.` 退 1，而上游在无 level 的空壳上会先命中 `maps.c:213` 的 `map_num_s` 断言崩溃（`PARITY-UPSTREAM-BUG`，不复制崩溃行为） |
| `--auto-detect` | 已实现 | 上游 `mdadm.c:225-226` 把模式强制切成 AUTODETECT 且 `mode_help[AUTODETECT] == NULL`，因此除模式无关选项外都落回“not valid in auto-detect mode”与通用帮助；候选逐条复刻该门 |
| `--misc` | 已实现 | 解析并派发上游 MISC 家族（`--run`/`--readonly`/`--readwrite`/`--auto-detect` 等动作必须写在设备名前），多设备逐台处理；`--detail-platform` 在无固件主机上按上游退化（第 34 节） |
| `--udev-rules` | 已实现 | 按 `policy.c:836-928` 生成规则：`POLICY`/`PART-POLICY` 行以文件倒序遍历（`policyline()` 头插）、action 门是 `map_act(...) >= act_spare_same_slot`（未知值返 `act_err=6` 反而过门，上游缺陷照搬）、同 path 去重与 `PART-POLICY` 强制 `ENV{DEVTYPE}=="part"` 同上游；单条规则 `snprintf` 截到 1022 字节并吃掉行尾换行；写文件走 `.temp` + `creat(0644)` + `fsync` + `rename`，`creat` 失败静默退 1；给了 `--homehost` 时配置不解析、只剩模板头（`mdadm.c:1329-1330` 的懒加载门）；取证见 `docs/feature-audit.md` 第 12 节 |

#### 关键选项

| 选项 | 状态 | 当前范围与限制 |
|---|---|---|
| `--level` | 已实现但受限 | RAID0/1/4/5/6/10 已真实验证；linear/multipath/faulty 有代码路径但未纳入自动真实验证；container（external-imsm/ddf）未实现 |
| `--raid-devices` | 已实现 | create 校验活动设备数；grow 校验目标设备数与新增成员 |
| `--spare-devices` | 已实现但受限 | 仅 create 使用；必须与成员总数匹配 |
| `--chunk` | 已实现但受限 | 按上游 `parse_size`（util.c:351）解析：无后缀与 `K` 均为 KiB，只有 `s` 是 512 字节扇区；要求 2 的幂；create 使用，grow 仅 RAID4/5/6 形状迁移 |
| `--layout` | 已实现但受限 | 支持 RAID0/4/5/6/10 的命名或数值布局；grow 受级别转换映射限制 |
| `--metadata` | 已实现 | create/build/assemble/examine/zero 均接受 `0.90`/`0.9`/`1.0`/`1.1`/`1.2`（含 `1.20` 写法），非法标识按上游文案退 2；`imsm`/`gpt`/`mbr` 的拒绝文案已逐字对齐上游（第 36 节），`ddf` 仍是功能缺口；`--build` 下不适用 |
| `--force` | 已实现但受限 | 用于 create 覆盖旧超级块、assemble 选择不一致事件成员、manage 添加和 zero-superblock 兜底；不等于数据修复 |
| `--run` | 已实现 | create/build/assemble 启动阵列；create 成员齐全时默认启动 |
| `--test` | 已实现 | create/build/assemble/manage/grow 干跑；detail 使用健康退出码；manage 无变更返回 0 |
| `--scan` | 已实现 | assemble/examine/detail/stop/monitor/wait-clean/action 扫描本地可发现设备（`conf_get_devs` + `DEVICE` 行 + `/proc/mdstat`），识别 0.90 与 1.x 超级块 |
| `--auto` | 已实现 | 接受 `no/yes/md/mdp/part`（可带尾数，如 `part=1`），按 `mdadm.c:2187-2207` 解析并决定 `use_mdp`/分区设号；`CREATE auto-md-dev`/`auto-partial-dev`/`auto-` 与 `ARRAY auto=` 行同时参与取名 |
| `--assume-clean` | 已实现但受限 | create 跳过初始同步；grow 用于组件扩容；不会替代独立数据备份 |
| `--size` | 已实现但受限 | create/grow 同按 `parse_size` 解析（无后缀 = KiB，`s` = 扇区）；未给 `--size` 的 RAID1 缺省尺寸再取整到 64 KiB（上游 Create.c:687-695）；grow 支持 `max`，RAID0/linear 在线调整明确拒绝 |
| `--add` | 已实现 | manage 增加 spare 或可恢复原槽位成员；grow 增加形状迁移成员 |
| `--remove` | 已实现但受限 | 仅移除 spare/faulty 成员；正常活动成员必须先 `--fail` |
| `--fail` | 已实现但受限 | 仅冗余阵列；拒绝会使阵列不可用的故障操作 |
| `--re-add` | 已实现但受限 | 仅重新添加属于同一阵列 UUID、原槽位可用的 0.90/1.x 成员 |
| `--writemostly` | 已实现但受限 | create/build/manage/grow 新增成员写入超级块和内核 disk state |
| `--failfast` | 已实现但受限 | create/build/manage/grow 新增成员写入超级块和内核 disk state |
| `--readwrite` | 已实现 | manage 只清除成员 write-mostly（`mdadm.c:417-420` 不设 `c.readonly`，不碰阵列）；阵列级 `RESTART_ARRAY_RW` 属于 misc 家族的 `-w` |
| `--bitmap` | 已实现 | `internal`（1.x 与 0.90 各自的位图布局）、`<路径>`（上游 `CreateBitmap` + `SET_BITMAP_FILE`）与 `none`/`no` 在 create/build/grow/assemble 四个入口生效；`clustered` 的盘上侧已按第 28 节复刻（`write_bitmap1` 逐槽写、`is_bitmap_dirty`、`--update=nodes`/`home-cluster`/`no-bitmap` 三支、`--assemble --nodes=N --home-cluster=X`、`nodes>254` 与 1.1 上的 `cluster md only works with superblock 1.2` 门），但 `--create --bitmap=clustered` 仍退 1 报 `Something wrong with dlm library`——上游无 libdlm 时也是这一句 |
| `--backup-file` | 已实现但受限 | grow 形状/级别迁移强制要求；主文件为上游 `md_backup_data` 双槽 critical-section 数据备份，JSON 元数据检查点写入 `<备份路径>.raidman-checkpoint.json` 边车文件；成功后主文件被删除，跨重启恢复依赖边车而非备份文件本身 |

#### 其他常见选项与明确缺口

| 选项 | 状态 | 说明 |
|---|---|---|
| `--export` | 已实现但受限 | examine/detail 输出 `MD_*` 键值子集 |
| `--continue` | 已实现但受限 | grow 从内核已有 reshape 状态恢复，不接受新检查点 |
| `--with` | 已实现 | 与 manage `--replace` 配合指定替代设备 |
| `--readonly` | 已实现 | create/build 启动后、assemble 和 manage 应用只读状态；manage 的 `--readonly` 排在成员动作之前（`mdadm.c:1399`），它失败会挡掉后续 add/remove |
| `--add-spare` / `--replace` | 已实现但受限 | 仅持久冗余阵列，replace 使用 `--with` |
| `--data-offset` | 已实现但受限 | 仅 create，按 `parse_size` 解析（无后缀 = KiB，`s` = 扇区）后以扇区记录，最小 24 扇区 |
| `--name` / `--uuid` | 已实现但受限 | name 写入超级块并影响 assemble 命名；uuid 用于 create 指定或 assemble 筛选 |
| `--bitmap-chunk` | 已实现但受限 | create/build/grow 的位图 chunk（缺省 KiB，必须非 0 且是 2 的幂，否则按上游退 2）；外部位图未给时从 `DEFAULT_BITMAP_CHUNK=4KiB` 按 2 的幂翻倍 |
| `--config` | 已实现 | 读取 `--config` 指定文件或默认的 `/etc/mdadm.conf`、`/etc/mdadm/mdadm.conf`：`MAILADDR`/`MAILFROM`/`PROGRAM`/`MONITORDELAY` 回退，`DEVICE` 行（含 `partitions`/`containers`/`mappaths`）决定扫描集，`ARRAY … devices=` 并入候选清单，`CREATE` 行的 owner/group/mode/names/bbl/auto-* 参与节点创建，`AUTO` 行参与设备名合法性门，`POLICY`/`PART-POLICY` 行由 `--udev-rules` 消费（未知键逐词告警），`SYSFS` 行按 `sysfs.c:1041-1101` 解析（六条告警逐字复刻、规则表与属性表都是头插）并按 `sysfs.c:989-1015` 在唯一可达点 `Assemble.c:1212`（`RUN_ARRAY` 与 `reopen_mddev()` 之后、“has been started” 之前）消费；上游比 `uuid=` 用的是裸 `memcmp(int[4])` 而不是 `same_uuid(..., swapuuid)`，所以小端上 1.x 只吃 map 行那种 `%08x` 拼写、0.90 只吃 `--examine` 拼写，候选连这个怪癖一并照搬（见 `docs/feature-audit.md` 第 32 节）；`HOMECLUSTER` 仍不解析 | 
| `--super-minor`、`--homehost`、`--prefer` | 已实现 | super-minor 在解析期校验语法并参与 0.90 装配筛选与 `--update=super-minor`；`--homehost` 按 `mdadm.c:1329-1341` 归一（含 `<ignore>`/`<system>`）并影响 super1 名称前缀与 `name_matches`；`--prefer` 提供别名路径优先序 |
| `--nodes`、`--homecluster` | 已实现但受限 | cluster-md 的选项门与盘上格式按上游复刻：`mdadm.c:1345-1392` 的三门（`The md can't get cluster name`、`Please specify nodes number with --nodes`、`--nodes argument only compatible with --bitmap=clustered`）、`write_bitmap1`/`write_bitmap0` 逐槽写、`is_bitmap_dirty` 与 `--examine-bitmap` 的 Cluster 三行、`nodes>254` 空间门与 1.1 上的 `cluster md only works with superblock 1.2`、`--assemble --nodes=N --home-cluster=X` 与 `--update=nodes`/`home-cluster`/`no-bitmap` 三支；`--create --bitmap=clustered` 仍退 1（上游无 libdlm 时同句），跨节点 DLM/CSM 加锁不在范围（见 `docs/feature-audit.md` 第 28 节） |
| `--update` | 已实现但受限 | 仅 assemble/incremental 与 manage 的 `--re-add` 支（其他模式按上游报 “not valid in … mode”）；MANAGE 侧 `--re-add --update=devicesize/bbl/no-bbl/force-no-bbl` 四值已按 `super1.c:1366-1427`/`1484-1495` 落盘（parity `readd-*` 42 例，见第 29 节）；1.x 与 0.90 各自的 `uuid`/`name`/`homehost`/`super-minor`/`resync`/`nopdl`/`summaries`/`metadata`/`byteorder` 已按 `update_super1()`/`update_super0()` 落码；`revert-reshape` 两支也已复刻（`super1.c:1496-1578`，含 `--invalid-backup` 捷径与 `delta_disks` 的 `__u32` 无符号比较），cluster 专用的 `nodes`/`home-cluster` 两支也已按 `write_bitmap1` 逐槽写关闭（第 28 节）；`--update=byteorder` 与 `--metadata` 的互斥按 argv 顺序判定（上游 `mdadm.c:757` 在 `case 'U'` 读 `c.metadata`，metadata 在前退 2、byteorder 在前放行到运行期，见第 30.1 节） |
| `--member`、`--slot` | 不适用 | 上游 4.3 本身也没有这两个选项（实测同为 `unrecognized option`），候选同样在解析期拒绝 |
| `--consistency-policy`、`--parity` | 部分实现 | `--parity` 是 `--layout` 的上游别名；`--consistency-policy` 只在 external 路径生效，与 `--create` 组合明确拒绝 |
| `--array-size` | 已实现但受限 | `--grow --array-size=<值>` 写 sysfs `array_size`，只调整上层呈现容量；按上游 Parse.c 解析 KiB 与 `k/m/g`、`s`（512B 扇区）、十六进制，`max` 写内核 `default`，`0`/`min`/非法后缀按上游文案退出码 2；超上限报 `--array-size setting is too large.`；与级别、形状、`--size`、新增设备组合仍拒绝 |
| `--brief` | 已实现 | `--detail --brief` / `--examine --brief` 输出 mdadm.conf 的 `ARRAY`/`INACTIVE-ARRAY` 行；`--scan` 且 verbose<2 时上游 mdadm.c:1376 隐含该选项，`-vv` 回到完整 dump |
| `--no-degraded` | 已实现 | 仅作用于 `--assemble --scan`：成员不齐的阵列完成装配但不启动（上游 Assemble.c:1304 的 “but not started.”）；无 `--scan` 时按上游拒绝 |
| `--auto-detect` | 已实现 | 作为上游第九个模式复刻（无主派发入“not valid in auto-detect mode”）；`--detail-platform` 在无固件主机上按上游退化（第 34 节：退码与 stderr 逐字），本项目不声称支持 external 容器 |
| `--verbose` / `--quiet` | 已实现但受限 | 与上游共用单一 verbosity 计数（`-v` 逐字符累加、`-q` 递减，可为负）：`>=0` 门槛 create/build/assemble/manage/stop 的常规提示，`>0` 门槛 brief 的 `level=`/`devices=` 附加字段、grow 检查点说明与 `--action` 回显；不改变错误输出、退出码与 `Need to backup …` 等无门槛行 |

不适用组合：`--build` 与 `--metadata` 不适用并会被拒绝，但 `--build --bitmap=<路径>` 按上游 Build.c 有效（内部/clustered 位图与 `--build` 互斥）；`--spare-devices` 仅适用于 create；`--bitmap-chunk` 在不使用位图时上游只是不消费该值，不会额外报错。

### 版本历史与发布说明

兼容性以 `scripts/mdadm-parity.sh` 的基线轮次记账，只增不减：v14 的 151 例到今天 820 例没有删除或降级过任何历史案例。

| 基线 | 案例 | FAIL / KNOWN | 备注 |
|---|---|---|---|
| v14 | 151 | 0 / 23 | 报告仍可逐行复算的最早基线 |
| v26 | 298 | 0 / 8 | — |
| v41 | 383 | 0 / 2 | — |
| v46 | 414 | 0 / 1 | — |
| v56 | 575 | 0 / 1 | — |
| v62 | 691 | 0 / 3 | — |
| v64 | 705 | 0 / 3 | `mdadm.conf` 的 `SYSFS` 行家族（`sysfs-*`，11，第 32 节） |
| v66 | 705 | 0 / 1 | 0.90 加盘写侧从 `PARITY-MANAGE-090` 翻成普通断言（第 33 节） |
| v67 | 747 | 1 / 0 | 无备份收缩族 + external 拒绝族（`ext-*`，30），`PARITY-GROW-SHRINK` 摘除（第 35、36 节） |
| v69 | 752 | 0 / 0 | 首次全绿（readdir 序与 `map_dev` 全名两处修正，第 35.10 节） |
| **v70** | **820** | **0 / 0** | **0.90 grow 族十七支（68 行）首次入表，原生 CLI/sysfs 面全量覆盖（第 38.12 节）** |

表中数字按各轮报告的逐行计数（`PASS   `/`FAIL   `/`KNOWN`）核对；v14→v46 期间新增的用例族清单
（位图全链、元数据 0.90/1.0/1.1、命名阵列、`--dump`/`--restore`、配置告警族、`--incremental` 整链、
POLICY → `--udev-rules`）在那一段里是合计记账的，未再按单轮拆分。完整表格（含各轮构件 md5）
与验收明细见 [docs/release-notes/parity-v70.md](docs/release-notes/parity-v70.md)；
`parity-v70` 是仓库第一个 git 标签（注解标签，打在收录本发布说明的文档提交上，沿提交链向上第一个代码提交 `e5d9bd1` 是代码基线）。

上表记的是兼容性基线；第一个**打包发布**的版本是 `v0.1`，发布说明见
[docs/release-notes/v0.1.md](docs/release-notes/v0.1.md)：四枚 Linux 压缩包（提交在仓库的 `release/`，
GitHub 侧同时作为 release 附件）、各自的 md5/sha256、逐目标的验证范围，以及交叉构建暴露出的两处
可移植性改动。

### 真实 mdadm 运行时对比边界

对比基线为 Ubuntu 24.04 上游 `mdadm - v4.3 - 2024-02-15 - Ubuntu 4.3-1ubuntu2.1`。`scripts/mdadm-parity.sh` 在真实 loop 设备上分别运行两套实现，比较退出码、sysfs 状态、稳定超级块和跨实现 Examine；以下 marker 是脚本认可的已知边界：

| Marker | 边界与处理 |
|---|---|
| `PARITY-KERNEL-RESHAPE-LEAK` | 该内核 md/raid5 reshape 路径存在 `recovery_active` 泄漏死锁（见下），真实 mdadm 与候选均会命中，非实现差异；不参与逐案例判定 |
| `PARITY-UPSTREAM-BUG` | 为 `query-inactive` 登记，但 parity-v66 已无案例命中：当前 harness 复位后 `--stop` 会把节点一并删除，两侧都是 `cannot open /dev/md124: No such file or directory`、逐字节一致。它记录的上游崩溃仍然真实、仍然有意不复制：面对节点存在但 level 无值的 md 空壳，上游 `--query` 会把 `sysfs_read` 读不到的级别折成 `UnSet`，再在 `maps.c:213` 的 `map_num_s` 断言上崩溃退出 134（parity-v41 实测），候选输出 `does not appear to be active.` 退 1 |
| `PARITY-UPSTREAM-CRASH` | 为 `inc-run-scan-known` 登记：上游 mdadm 4.3 处理 `--incremental --run --scan` 时段错误退出 139（`Incremental-Asssemble.c` 重建假定 clean 路径解引用未初始化 `mdstat`，g178 VM 证据见 `.state/g178-verify-1.txt`）。候选什么都不打印退 0，有意不复制崩溃；parity 只需断言这条差异仍停在 KNOWN 边界，不去追平 |
| `PARITY-FORMAT`、`PARITY-MISC`、`PARITY-TEST-EXTENSION` | 脚本仍保留分类，但 parity-v66 已无案例命中：帮助与提示文案已逐字对齐（`crates/core/src/help.rs`）、`--misc` 家族与 `--test` 返回码都与上游一致；并从 parity-v40 起，未登记的格式差异不再静默放行，而是直接计为 FAIL |

#### 最终运行时验证结果

最终验证使用 `raidman-native`（Linux `7.0.0-44-generic`）真实 loop 设备和上述 Ubuntu 上游版本。`scripts/mdadm-parity.sh` 对同一组设备分别执行两套实现，并保存 stdout/stderr、退出码、sysfs 快照、稳定超级块字段和跨实现 Examine 结果。

- 完整套件（最新全量：parity-v70 820 例 = **820 逐字节/语义一致 + 0 FAIL + 0 KNOWN**；`PARITY-GROW-SHRINK` 已在 v67 摘除，KNOWN 归零；parity-v68 唯一 FAIL `grow-shrink-nobk-r5`（readdir 序与 `map_dev` 全名两处已按 g195/g196 取证修复，见第 35.10 节）在 parity-v69 转 PASS，752 例全绿；v70（+68，752 → **820** 例）第一次把 0.90 grow 族十七支带进全量，见第 38.12 节；`inc-run-scan-known` 仍按上游段错误登记在 `PARITY-UPSTREAM-CRASH`，但 v64 起两侧同为 rc=0 静默、无命中，翻绿过程逐轮记录在 `docs/feature-audit.md` 第 4、24、27、28、29、30、31、32、33、35、36、37、38 节）。套件从 parity-v14 的 151 案例扩充到 parity-v46 的 414（新增位图全链、元数据 0.90/1.0/1.1、命名阵列、`--dump`/`--restore`、配置解析告警族、解析期语法门、create 的盘检用例族、`--incremental` 整链（含 `--incremental --scan`/`--fail`）与 POLICY 行→`--udev-rules` 生成器（`policy.c:479-928`，9 例））；v46 → v51 → v56 → v59 → v60 → v61 → v62 → v64 → v67 → v68 → v69 → v70，414 → 551 → 575 → 623 → 671 → 673 → 691 → 705 → 747 → 752 → 820 例，不删旧例：POLICY 消费端的 `auto=` 门（`incpol-*`/`scanpol-*`，24）、读侧不校超级块校验和（`csum*`，33）、`--force` 装配语义（`force-*`，30）、`--grow` 门序与 RAID1 捷径/linear `--add`（`grow*`，61。本轮按家族统计的条数含每场景的 `.state`/`.super` 快照行，因此不叠加）、`--stop` 的独占访问门（`stopbusy-*`，8）、事件容忍度文案（`marg-*`，4）、`--add` 的位区抄写（`addbm-*`，3），在途 reshape 形状（`res-*`/`incres-*`，24），集群位图（`clu-*`/`clu090-*`，20，见 `docs/feature-audit.md` 第 28 节）以及浮动 spare 域门（`flo-*`，9）、`--prefer` 显示名链（`prefer-*`，6，`map_dev_preferred`/`lib.c:276`，见第 29 节）、MANAGE `--re-add --update=devicesize/bbl/no-bbl/force-no-bbl`（`readd-*`，42，`super1.c:1366-1427`/`1484-1495`，见第 29 节），v61 再补 `--update=byteorder` × `--metadata` 的 argv 顺序依赖（`assemble-byteorder-*`，2，`mdadm.c:757` 在 `case 'U'` 读 `c.metadata`，见第 30.1 节）与 `--assemble --scan` 下 super-user 门（`mdadm.c:1366`）先于 scan 门（`1458`）的门序对齐（见第 30.2 节），v62 再补 `--examine --brief` 的非块设备 O_DIRECT 门（`brief-examine-*`，4，`Examine.c:64`/`util.c:1086`，见第 31.1 节）、monitor 启动 banner（`monitor-banner-*`，3，`Monitor.c` Ubuntu 4.3-1ubuntu2.1 补丁，见第 31.2 节）、monitor `--increment=<非 1..99 整数>` 门（`monitor-increment-*`，4，`mdadm.c:1573-1582` 的 sscanf+range，见第 31.3 节）、monitor 重复 `--program/--mail/--delay/--pid-file` 首值保留 + `only specify … <new> ignored.` 告警（`monitor-repeat-*`，4，`mdadm.c` 主 switch 的 case 'p'/'m'/'d'/'i'，见第 31.4 节）、build `--verbose` 不再多打 `size set to`（`build-verbose`，1，`Build.c` 不共享 Create.c 的 size 打印，见第 31.5 节），以及 `--incremental --run --scan` 上游段错误的 KNOWN 登记（`inc-run-scan-known`，1，`Incremental-Asssemble.c` 未初始化 `mdstat`，见第 31.6 节）；v63 → v64 再补 `mdadm.conf` 的 `SYSFS` 行家族（`sysfs-*`，11，`sysfs.c:1041-1101` 解析 + `Assemble.c:1212` 消费，见第 32 节）使 691 → **705** 例；v66 不新增案例，而是把 `inodom-90`/`manage-add090` 从 `PARITY-MANAGE-090` 边界翻成普通断言——两条用例新增 `wait_idle` + `-idle` 快照 + `save_super0()`，后者按 `MD_NEW_SIZE_SECTORS` 定位盘尾保留区、以 `O_DIRECT` 逐字段比对 0.90 超级块（见第 33 节）；v67（+42，705 → **747** 例）入无备份收缩族（`grow-shrink-nobk*`，第 35 节）和 external metadata 拒绝族（`ext-*`，30 例，第 36 节），`PARITY-GROW-SHRINK` 随之摘除、KNOWN 归零，唯一 FAIL = `grow-shrink-nobk`（盘上几何四项不一致，见第 35.8 节）；v68（+5，747 → **752** 例）入 `grow-shrink-nobk-r5` 一族（`delta_disks < 0` 支），`set_new_data_offset()` 快路落码后 `grow-shrink-nobk` 转 PASS，唯一 FAIL 换到 `grow-shrink-nobk-r5`（readdir 序 + `map_dev` 全名，见第 35.10 节，g195/g196 已闭，parity-v69 已确认 752/752 全绿）。
- RAID5 三成员扩至四成员 200 轮无跟踪压力测试（当前二进制 `2dadd47e…`）：候选在第 38 轮、纯上游 mdadm（含 Ubuntu systemd grow-continue monitor）在同一套 200 轮测试的第 194 轮，均命中完全相同签名：`sync_completed=66560/131072`、`reshape_position=199680`，`md124_reshape` 内核线程永久阻塞于 `md_do_sync+0xdc6`（等待 `recovery_wait`），`stop_sync_thread`/`mdadm --stop` 随之挂死，仅能重启解除；bpftrace 已捕获 `md_done_sync` 对 `recovery_active` 的 `UNDERFLOW blocks=8` 泄漏瞬间。结论：这是该内核（Linux `7.0.0-44-generic`）md/raid5 reshape 的既有缺陷，与兼容实现无关（上游同签名复现，现场日志 `.state/stress200-2dadd47e-candidate38.log`、`.state/stress200-ref-upstream194.log`）；生产上对长 reshape 应保留检查点并监控 `sync_completed` 停滞，命中后只能重启恢复，待内核修复后复验。早前 11-29 旧二进制 `17b79346…` 的 50/50 交叉压力测试（每组 50 轮）全部以 `events=17`、`resync_offset=MaxSector` 完成，未遗留阵列或 loop 设备。
- 验证二进制：最新交付构件（在第 35.10 节 readdir 序与 `map_dev` 全名两处修复之上，再加第 38.3/38.5 的摘盘与交盘序、第 38.7 的重塑收尾级别门、第 38.9–38.10 的容量段与同值几何，g240 已验证，parity-v70 = 820 例全绿）为 `raidman-mdadm` md5 `dacb59367db1d88ed0f0d159e23c7acf`；parity-v69 为 md5 `7b5ca17d5226a8d59b4a58d531bb05bd`；parity-v67 为 md5 `e9648e9f200b2c03f91fc021e032d0c6`；parity-v66 全量重跑与全量门禁的共同构件为 `raidman-mdadm` md5 `e5f9337a93884a1bb1a63b6bced7ccdd` / sha256 `f9a70ea5334a2baa6caa74ff20a684e20e41d189fe357e2b3a1c15cb1e1fa1a6`（高级 CLI `raidman` 为 md5 `516c9d6db2d2d2ebbf67cd55af6672f0` / sha256 `499ac88dd93fef12b783e556dce2bda3f95819124ceeb8e79936232539bcf731`），效率基准 bench-v23 的样本仍取更早基线 `04ebdad3…`（parity-v59）——v60 只增改默认关闭的 `--prefer` 与不在热点循环里的 re-add 两支，v61 只改解析期两处门序（`case 'U'` 的 metadata-argv 顺序判定、`--assemble --scan` 的 super-user/scan 门序），v62 只影响 examine-brief 的 O_DIRECT 打开、monitor banner/range/重复赋值、build `--verbose` 的 `size set to` 抑制，v63–v64 只新增 `mdadm.conf` 的 `SYSFS` 解析与 `start_array` 那一处消费点，v66 只在 `super0` 阵列的 manage 写侧分支上落码（并新增 `--manage` 的冻结核验），v67–v68 只在 `--grow` 的 reshape 收缩链上落码（`set_new_data_offset()` 快路，`Grow.c:2478-2694`）与 readdir 序/`map_dev` 全名两处小改动，v69–v70 只动 `--grow` 的 0.90 分支、同值几何捷径、摘盘与交盘序以及 create/manage 的几个门，均不重叠这 10 个热场景，因此计数原样沿用；上游侧仍是 mdadm 4.3 的只读副本 `/sbin/mdadm.probe`（md5 `3509e45a…`）；全量门禁退出码 0：344 个 core 单测 + 6 个 server 单测（均零告警）、239 项 CLI 契约（`expect_gate_case` 按 euid 分派，root 与非 root 两条分支的标签集相同）、4 项错误提示契约、45 项 API E2E（本轮因主机 md 层卡死改在 VM 内用同一份 `scripts/e2e_api.py` 与同一交付构件跑，见第 38.13 节与 `.state/host-md-wedge.md`）、前端 6 文件 19 例 vitest，`cargo build --workspace --release` 零告警且产物 md5 与 parity-v70 所用构件逐字节相同。历史构件：parity-v64 为 md5 `c2c6527e7cf0bc6d0de930ccb8a436a7`；parity-v62 为 md5 `4d7e980c55960f3620af2d997cbabaa4`（sha256 `c4923bb3…`）；parity-v61 为 md5 `79054e12d0cf590d2f46fb04a0ce9810`（sha256 `c5cf8e20…`）；parity-v60 为 md5 `e93abc398b2d30a087674a53d462d9f1`（sha256 `f26592dc…`）；parity-v59 为 md5 `04ebdad3ebc249ed3e60dd4a8119eec7`（sha256 `ff09d0cc…`）；parity-v56 / bench-v23 为 md5 `7d8c3ac8b43e3c99e35fb0f1cf0ab30c`（sha256 `dc46aa34…`）；parity-v51 / bench-v22 为 md5 `a19bee8676af0c7c4b93e454c17247a3`（sha256 `d7ddc7e5…`）；parity-v46 / bench-v21 为 md5 `f53760cfe2dcba37e8c7bea19d5767ea`（sha256 `895bf48a…`）；parity-v41 为 md5 `786acf5c7cedbd305d73a6ccc1fd379c`（sha256 `bdbbb4bd…`）；parity-v33 为 md5 `b1b87a192041631281105eb6889b484f`；再往前 parity-v14 的 `ffd4b89e1ef85794d15907db75f1f127`（sha256 `c42aa439…`）、`f9b29c5b…`、`3b5dc954…`（输出对齐与 `--quiet`）、`9a6eca0d…`（检查点单次原子写）、`2dadd47e…`（200 轮压力）、`17b79346…`（50/50 交叉压力）。
- 虚拟机全量回归（2026-12-01，当时二进制 raidman-mdadm `6507c4c6…`，sha256 `53458bee2a3250cdba697ff80d9d280f737db53aa370e06351c3a2b406246d13`）：`scripts/vm-test.sh` 经 9 轮迭代修复后全绿（退出码 0，50 项通过断言）：86 个单元测试、18 项 CLI 契约（含新增 “stop 不存在的阵列” 期望案例）、45 项 API E2E、真实 loop 设备集成测试全部通过；`--monitor` rebuild 场景另行复验，事件序列 Fail → RebuildStarted → Rebuild10…Rebuild90 → RebuildFinished → SpareActive 与上游格式逐条一致，不再出现旧二进制在 Rebuild90 后误报 DeviceDisappeared 的缺陷。迭代过程中暴露并修复的缺陷见“本次回归修复清单”。
- 邮件投递与配置解析对齐复验（2026-12-01，二进制 `a375152e…`）：假 sendmail 捕获对比，候选与上游 mdadm 的 TestMessage 邮件（From/To/Subject/正文//proc/mdstat 快照）逐字节一致，`sendmail -t` argv 一致；`--assemble --scan --config` 对 `ARRAY devices=` 中扫描范围外的别名路径装配成功。包含这些改动的 `vm-test.sh` 全量回归第四次运行全绿（退出码 0）：89 个单元测试、19 项 CLI 契约、45 项 API E2E、54 个真实 loop 集成断言全部通过。回归期间三次失败均非代码缺陷而是共享虚拟机环境干扰（mon43 复验镜像、演示服务 `/usr/local/bin/raidman serve` 自动重装 demo 阵列被全盘扫描吸入装配），已停用演示服务并强化集成测试环境检查：动态接管所有 `clear`/`inactive` 槽位（不再限于固定槽位名），测试开始前自动解绑全部遗留 loop 设备。

本次回归修复清单（2026-11-30 至 12-02 验证阶段发现并修复，全部有 VM 现场证据）：

1. **reshape monitor fd 跨进程传递失效（数据安全级）**：`ReshapeMonitor` 的 `source_fds` 标记 `serde(skip)`，环境变量 payload 反序列化后 fd 列表恒为空，monitor 子进程首轮 critical-section 备份报“备份设备 role 不可用”退出——reshape 期间实际无数据备份且备份文件无人删除。改为 monitor 子进程自行只读打开成员（fd 数字依赖进程 fd 表，无法跨越 fork+exec 由 JSON payload 传递），父进程 spawn 仅保留 fail-fast 预检；VM 实测 RAID5→RAID6 迁移备份正常、成功后主备份文件删除仅余检查点边车。
2. **zero-superblock 排他打开误报 EBUSY**：候选对擦除路径使用 `O_EXCL`，kpartx/dm holder 持有底层 loop 时误报 EBUSY；上游对照实验确认上游 zero-superblock 用普通 `O_RDWR` 且同样场景成功擦除，已对齐（create/add 等写路径的排他护栏保留）。
3. **stop 不存在阵列的语义对齐上游**：候选此前报内部锁目录错误；现按上游输出 `error opening /dev/mdXXX: No such file or directory` 并退出码 1，且不再触发内核为不存在设备自动创建槽位（集成测试新增期望案例覆盖）。
4. **集成测试脚本自身缺陷**：/proc/mdstat 设备名行 `md127 :` 冒号与名字间有空格，awk `substr($1, length($1))` 误砍末位数字致 scan 段静默死亡（3 处改 `{print $1}`）；dm 分区成员 stop 后内核以 `clear` 槽位保留数秒（上游同样），环境检查改为对 `clear`/`inactive` 残留槽位自动接管清理，仅真正活动阵列才拒绝测试。
5. **stripe cache 需求的单位换算被“性能优化”改错（12-02，由 parity-v8 抓到）**：为省一次内核 stripe cache 重分配，`reshape_stripe_cache_pages()` 把上游 `update_cache_size()`（`Grow.c:2829`）的 `字节×4/512` 误写成 `×4/(512×512)`，需求从 512 页被压到 8 区块，内核以 `reshape: not enough stripes.  Needed 512` + `couldn't update array info. -28` 拒收，用户态表现为 grow 写 `md/layout` 或 `SET_ARRAY_INFO` 返回 ENOSPC。已恢复上游换算并由单测 `computes_reshape_stripe_cache_size` 钉住；新增 `grow-chunk*` 护栏用 64K chunk 覆盖公式的 chunk 依赖项。教训：性能类改动必须跑全量 parity，不能只看计时。
6. **`parse_size()` 缺省单位错误（12-02）**：上游 `util.c:351` 对无后缀数字按 KiB 解释（注释 “Without a suffix, K is assumed. Number returned is in sectors (half-K)”），只有显式 `s` 才是 512 字节扇区；候选把无后缀当成扇区，导致 `--chunk 64` 落成 32K（上游 64K）并连带 `Need to backup …` 减半，`--size`/`--data-offset` 同受影响。已修正并新增 `units-chunk*`/`units-doffset*` parity 案例。
7. **RAID1 缺省尺寸未做 64 KiB 取整（12-02）**：上游 `Create.c:687-695` 在未给 `--size` 时对 RAID1 执行 `s->size &= ~(64ULL-1)`（为以后 reshape 成 RAID5 预留 chunk 对齐）；默认 data offset 下看不出来，但显式 `--data-offset 32s` 时候选会多算 48 KiB。已抽成 `default_component_sectors()` 并单测钉住。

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
- 诊断：健康、降级、故障成员定位、同步/重塑进度和非活动阵列；停滞检测不依赖常驻 `--monitor`，采样写
  `/var/lib/raidman/sync-watchdog.json`，cron 里每次新进程的 `raidman diagnose`/`health` 同样能发现进度冻结。
- 同步速率趋势：每次查询把 `md/sync_speed` 追加到 `sync-speed.json`（每阵列最多 12 点），前半段与后半段
  均值对比后输出 `SYNC_SPEED_TREND`；减速按 `warning` 报出，比 15 分钟才触发的停滞告警早得多。ETA 仍按
  内核瞬时速度换算（与 `/proc/mdstat` 同口径），不因趋势而改变。
- 硬盘健康：始终采集 `/sys/block/<disk>/device/state`、`/sys/block/md*/md/dev-*/bad-blocks` 与阵列成员归属；系统装有 `smartmontools` 时委托 `smartctl -x -j` 读取 SMART 状态、温度、通电时长、重映射/待映射/不可修复扇区和闪存寿命，并按阈值折算成 `warning`/`critical` 结论并入诊断流。可用 `raidman health` 或 `GET /api/disks/health` 查看。
- 批量健康巡检：`raidman report`（`--output FILE` 导出 JSON、`--fail-on-critical` 供 cron 告警）与
  `GET /api/report` 一次汇总所有阵列与硬盘的结论、计数与建议，便于变更前后留痕。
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
├── scripts/                   # 安装、开发、测试、CLI 契约、E2E、虚拟机、打包脚本
├── release/                   # v0.1 四枚预编译 Linux 包与 SHA256SUMS/MD5SUMS
├── deploy/                    # systemd、环境变量和 nginx 模板
└── docs/                      # 功能审查、效率对比、发布说明、界面截图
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

交叉打包四枚 Linux 发布压缩包（输出到 `release/`）：

```bash
./scripts/build-release.sh v0.1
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

### 预编译 Linux 包

`v0.1` 提供四枚 Linux 压缩包，由 `scripts/build-release.sh` 在 Ubuntu 26.04（glibc 2.43）上构建。
`*-gnu` 产物的运行时下限是 glibc 2.39——那是二进制里最高的符号版本需求（`GLIBC_2.39`，
由 `pidfd_spawnp`/`pidfd_getpid` 带入），不是构建机的版本：

| 包 | Rust 目标三元组 | 说明 |
|---|---|---|
| `raidman-v0.1-linux-x86_64-gnu.tar.gz` | `x86_64-unknown-linux-gnu` | 包内二进制与 parity-v70 验收用过的那枚逐字节相同 |
| `raidman-v0.1-linux-x86_64-musl.tar.gz` | `x86_64-unknown-linux-musl` | 静态链接，宿主机 glibc 低于 2.39 时用它 |
| `raidman-v0.1-linux-aarch64-gnu.tar.gz` | `aarch64-unknown-linux-gnu` | 交叉编译，仅有编译证据、未经运行验证 |
| `raidman-v0.1-linux-armv7-gnueabihf.tar.gz` | `armv7-unknown-linux-gnueabihf` | 交叉编译，仅有编译证据、未经运行验证 |

包内是 `bin/raidman`、`bin/raidman-mdadm` 与 `lib/raidman/web/`，和 `deploy/raidman.service` 期望的
`/usr/local` 路径一一对应，解压即可：

```bash
sudo tar -xzf raidman-v0.1-linux-x86_64-gnu.tar.gz -C /usr/local --strip-components=1
```

GitHub 侧作为 [release `v0.1`](https://github.com/TechWander/RaidMan/releases/tag/v0.1) 的附件发布，附带
`SHA256SUMS`/`MD5SUMS`；gitee 侧直接随仓库推送在 [`release/`](release/) 目录里。构件身份、各目标的验证
范围与已知边界见 [docs/release-notes/v0.1.md](docs/release-notes/v0.1.md)。

发布不是开发者机器上的人工步骤：[`.github/workflows/release.yml`](.github/workflows/release.yml) 在推
`v*` 标签（或手动运行）时触发，先在干净的 runner 上交叉构建四个目标——两枚 x86_64 跑单测与
两套 CLI 契约，每枚包都断言 `readelf` 的机器类型——再用内置的
`GITHUB_TOKEN` 把仓库 `release/` 里已验收的压缩包挂成 GitHub Release 附件。

## 环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RAIDMAN_BACKEND` | `system` | `system` 或 `simulation`/`sim`/`mock` |
| `RAIDMAN_STATE_FILE` | 无 | 模拟后端 JSON 状态文件；不设置时仅保存在内存 |
| `RAIDMAN_SLOT_REGISTRY` | `/var/lib/raidman/slots.json` | 盘位身份注册表 |
| `RAIDMAN_SYNC_WATCHDOG_STATE` | `/var/lib/raidman/sync-watchdog.json` | 同步停滞采样序列；该目录不可写时退回 `/tmp/raidman-sync-watchdog-<uid>.json` |
| `RAIDMAN_SYNC_SPEED_STATE` | `/var/lib/raidman/sync-speed.json` | `SYNC_SPEED_TREND` 的速率历史；同样按 uid 退回 `/tmp` |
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

原生 CLI 的语法错误和模式选项冲突返回退出码 `2`；设备不存在、非块设备、权限不足、活动阵列、无效超级块和不支持的能力等运行时错误返回 `1`；底层命令错误保留原退出码。`--detail --test` 返回 0–4 的健康状态；`--manage --test` 与上游同义，成员动作照常执行，只在“有成员设备但一个也没落地”时返回 `2`（`Manage.c:1721-1722`），没有成员动作时该判定根本不参与（`mdadm.c:1402-1404`）。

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

# 批量巡检报告：所有阵列 + 所有硬盘一次汇总，可导出 JSON 归档
sudo ./target/release/raidman report --output /var/backups/raidman-report.json
sudo ./target/release/raidman report --fail-on-critical

# 先生成恢复计划，再加 --execute 执行
sudo ./target/release/raidman --json recover --array /dev/md0 --replacement /dev/sdc
sudo ./target/release/raidman recover --array /dev/md0 --replacement /dev/sdc --execute

# 先生成迁移计划，再加 --execute 执行
sudo ./target/release/raidman --json migrate --array /dev/md0 \
  --target-level raid6 --add-disk /dev/sdd --backup-file /root/md0-checkpoint.json
sudo ./target/release/raidman migrate --array /dev/md0 \
  --target-level raid6 --add-disk /dev/sdd --backup-file /root/md0-checkpoint.json --execute
```

巡检报告与带修复建议的错误输出（本机 native 后端真实回显）：

```console
$ sudo raidman report
RAID 巡检报告  2026-12-02T06:19:26Z  后端=system
汇总：阵列 1（健康 0 降级 1 同步 0 停滞 0）  严重 1  警告 0  盘 2（异常 0）

/dev/md127  raid1  clean, degraded  严重  成员 1/2
  结论：DEGRADED
  建议：备份可读取的数据，检查故障盘日志和 SMART。
  建议：使用同容量或更大健康盘执行 --add 重建。
  建议：重建完成后执行 raidman-mdadm --action=check。

$ raidman diagnose md-not-here
raidman: 未找到资源: 未找到阵列: md-not-here
raidman: 提示：先用 `raidman list` 或 /proc/mdstat 确认选择器；超级块在位但未装配时用 `raidman recover` 生成装配计划
```

提示行只在高级 `raidman` CLI 出现，并且被 `--quiet`/`--json` 抑制；`raidman-mdadm` 永远不输出它（兼容入口
必须与上游逐字一致），四项行为由 `scripts/cli-hints.sh` 钉住。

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
| GET | `/api/report` | 是 | 批量健康巡检报告：所有阵列 + 所有硬盘 + 结论汇总，机器可读 |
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
./scripts/cli-hints.sh
```

脚本比较无参数、帮助、版本、未知选项、Create/Assemble 帮助、不存在的阵列/成员等场景的 stdout、stderr 和退出码，并把旧 mdadm 环境变量设置为无效路径，验证原生后端没有外部依赖。`cli-hints.sh` 再钉住 4 项错误修复建议契约：默认输出带提示、`--quiet` 与 `--json` 抑制提示、`raidman-mdadm` 完全不输出提示。

### 真实 mdadm parity

该测试**只在隔离虚拟机中运行**，会创建并销毁 loop 设备和临时 md 阵列。运行前需要临时安装上游 mdadm；生产代码和正式回归测试均不依赖它。

```bash
sudo env RAIDMAN_PARITY_REPORT=./vm-artifacts/mdadm-parity \
  ./scripts/mdadm-parity.sh
```

脚本输出 `vm-artifacts/mdadm-parity/report.md` 和逐案例差异。退出码 `0` 表示全部运行时语义通过，或差异已由上述 `PARITY-*` marker 记录；退出码 `1` 表示存在未分类差异或 README 缺少 marker。grow 以及 `inspect-fail`/`manage-fail`/`quiet-manage-fail` 的立即 sysfs 状态仅作诊断，严格比较使用 `sync_action` 回到 idle 后的快照——`SET_DISK_FAULTY` 本身不等内核踢盘（`md.c:7739-7758` 的 `set_disk_faulty()` 只做 `md_error`），VM g147 六轮双侧实测：同一形状下上游自己在 6 轮里有 5 轮立即样本就是 `faulty,blocked`，0.1–0.3s 后两侧收敛成同一个 `faulty`，且 settle/kick 样本逐字相同。超级块在停止阵列后采集，避免把内核异步刷新时机误判为字段错误。

### 效率对比

与上游 `mdadm 4.3` 在同一虚拟机、同一组 loop 设备上交替测量（预先 warm 设备、每场景 15 轮取中位数），
原始数据、`strace -ttt -T` 归因与测量口径注记见 [docs/perf-comparison.md](docs/perf-comparison.md)。
下表是效率基线 `.state/bench-v23.csv`：样本取自更早基线构件（`raidman-mdadm` md5 `04ebdad3…`，即 parity-v59 = **623 案例 / 620 逐字节一致 / 3 已知边界 /
0 失败**）；v60（671 例，构件 `e93abc39…`）只增改默认关闭的 `--prefer` 与不在热点循环里的 re-add 两支，v61（673 例，构件 `79054e12…`）只改解析期两处门序（`case 'U'` 的 metadata-argv 顺序、`--assemble --scan` 的 super-user/scan 门序），v62（691 例，构件 `4d7e980c…`）只影响 examine-brief 的 O_DIRECT 打开、monitor banner/range/重复赋值、build `--verbose` 的 `size set to` 抑制，v63–v64（705 例，构件 `c2c6527e…`）只新增 `mdadm.conf` 的 `SYSFS` 解析与 `start_array` 那一处消费点，v66（705 例，构件 `e5f9337a…`）只在 `super0` 阵列的 manage 写侧分支上落码，这 10 个场景行为等价、计数原样沿用。10 场景 × 15 轮 × 2 侧共
300 个样本全部入表、无丢弃（`rc≠0` 样本为 0）。

| 场景 | 候选 / 上游 中位墙钟 | 比率 | 说明 |
|---|---|---|---|
| `--detail` | 0.27s / 0.49s | **0.55** | 单次 4.9ms → 2.7ms；15 轮里候选 0 次更慢，两侧样本区间不相交（0.22–0.29 vs 0.42–0.53） |
| `--monitor --oneshot` | 0.13s / 0.20s | **0.65** | 单次 4.0ms → 2.6ms；同样 0/15 更慢、区间不相交 |
| `--zero-superblock` | 0.03s / 0.03s | 1.00 | v22 的 0.75 是一个计时量子（上游中位 0.04 → 0.03） |
| `--create` RAID1（2 盘） | 0.03s / 0.03s | 1.00 | 单次接近计时分辨率，只判同水位 |
| `--create` RAID5（4 盘） | 0.06s / 0.06s | 1.00 | |
| `--stop` | 0.02s / 0.02s | 1.00 | v22 的 1.50 是量子噪声：候选只在 2/15 轮更慢 |
| reshape 全程（`--grow` + `--wait`） | 3.40s / 3.21s | 1.06 | 两侧都被内核 reshape 长尾砸中（上游最大 31.31s、候选最大 37.81s）：配对差中位 +0.14s（9/15） |
| `--examine`（4 盘 ×100） | 0.94s / 0.89s | 1.06 | 本轮唯一方向一致的变慢（14/15 轮、单次 8.9ms → 9.4ms）：取证见 [docs/perf-comparison.md](docs/perf-comparison.md) 第 3.11 节——候选每次 examine 的 syscall 只有上游的 66%（145 vs 219，0 个 `ioctl`），慢在装载阶段（启动地板高 0.4–0.7ms）而不是读路径，且跨两个从未碰读路径的构件复现 |
| `--assemble --scan`（3 阵列/6 盘） | 0.15s / 0.14s | 1.07 | 旧轮的 **0.01 已撤销**：那 13.9s 是 harness 残留 `/dev/mdNNN` 节点让上游走 `util.c:1168 wait_for()` 固定退避的伪差异，取证见 [docs/perf-comparison.md](docs/perf-comparison.md) 第 8 节第 9 条 |
| `--grow` 发起者返回 | 0.11s / 0.08s | 1.38 | 配对差中位 +0.03s（12/15）、两侧区间重叠（0.06–0.11 vs 0.08–0.15）；v22 的 1.44 由候选单轮 0.77s 撑起 |

只有 `--detail` 与 `--monitor` 当真实优势报告；其余场景的同轮配对差大多在 ±0.03s 内、两侧
`[min,max]` 全部重叠，1.00–1.38 这些中位比是 10ms 计时量子被中位数放大的结果，应读作“同一
水位”——上一版的 stop（1.50）与 zero（0.75）本轮都回到 1.00，正好示范了为什么不能拿单轮中位比
当回归证据（[docs/perf-comparison.md](docs/perf-comparison.md) 第 8 节第 11 条）；`examine` 是唯一例外：它
方向一致，因此被查到 syscall 粒度而不是拿计时量子搪塞过去（逐场景 min/中位/max 与归因见第 3.11 节）。
峰值 RSS：上游 3276–3632 kB，候选 4152–4836 kB（约 +0.8 MiB，与启动地板同源）。
reshape 路径的五项已落地优化
（`wait_for_idle` 步进自适应、`--wait`/`--wait-clean` 空闲 fast path、`ensure_quiescent()` 替掉固定
50 ms 稳定窗、成员槽位扫描早停、stripe cache 需求回到上游 LCM 入参）把候选从初测的 13.75× 上游
压到与上游同水位（v23：全程 1.06、发起者返回 1.38，都在样本区间重叠内）。三项尝试被测量推翻：下调 stripe cache
需求（引入 ENOSPC 回归，已回退，见“本次回归修复清单”第 5 项）、“上游常驻 monitor 替 grow
预热 sysfs”的假设，以及 `lto = "fat"`（二进制小 4.0%，但启动地板 2072/2038µs 与 thin 的
1979/2084µs 落在同一噪声带，因此不改 `Cargo.toml`）。`--grow` 剩下的差值是三次 `suspend_*` 写入（上游对“数据不搬”的级别变化走
`No restriping needed` 早退而不写），它小于实测的轮间噪声（单轮差值 −38 到 +95 ms），因此本轮
主动保留 reshape 状态机不变，仅在文档里记为下一轮再评估项。本轮代码增量（第 24 节的在途 reshape
判定链）只落在错误与边角路径上，正常成功路径的系统调用数不变，表内没有任何场景出现超出量子的位移。
基准表跟随 harness 版本：harness
复位口径变化后（`vm_stop_all_md` + 悬空节点清理 + 命名解耦），旧数字不可跨轮比较。

功能增强审查（缺口清单、收益/成本排序、已落地项的验证证据）见 [docs/feature-audit.md](docs/feature-audit.md)。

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
