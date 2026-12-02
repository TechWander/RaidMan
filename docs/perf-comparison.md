# raidman-mdadm 与上游 mdadm 4.3 效率对比

测试时间：2026-12-01 至 2026-12-02。测试对象：

- 上游基准 `/sbin/mdadm.probe`：`mdadm - v4.3 - 2024-02-15 - Ubuntu 4.3-1ubuntu2.1`
  （md5 `3509e45abcfd7b27d330fb3d1f1acf2d`）
- 候选 `/tmp/raidman-mdadm`：本仓库 `crates/core` 的 native 后端兼容入口，最终测量用
  md5 `eec330fb7069da9fe47bc34cf317cefc`（条纹缓存修正后；早停中间构建为 `8ce24691…`，
  仅用于 3.5 那一轮）

## 1. 环境与测量方法

| 项 | 值 |
|---|---|
| 机器 | VM 192.168.122.191（Ubuntu 24.04，内核 `7.0.0-44-generic`），两套二进制同机交替测量 |
| 设备 | `/tmp` 下 truncate 的 256 MiB（reshape 场景 256 MiB×4）镜像 + loop 设备，每轮 `fresh_loops` 重建 |
| warm | 计时前对每个被测设备 `dd` 读首、尾各 8 MiB（覆盖 1.2 与 1.0 超级块位置），再 `cat /proc/mdstat` + `sync`，排除冷启动 I/O |
| 计时 | `/usr/bin/time -f '%e %U %S %M'`，只包住被测命令本身；前置的 create/mkfs/插盘不在计时区内 |
| 轮次 | 每场景 5 轮，A/B 交错（同一轮先 up 后 ca）以抵消机器漂移，取中位数 |
| 毫秒级命令 | `--detail`/`--examine`/`--monitor --oneshot` 单次只有几毫秒，`/usr/bin/time` 的 10ms 分辨率会淹没差异 → 计时区内跑 100 次（monitor 50 次），CSV 同时记录总耗时与 `per_op` |
| 脚本 | `.state/vm-bench.sh`（场景）、`.state/vm-lib.sh`（VM 原语）、`.state/bench-table.py`（中位数汇总） |

原始 CSV：`.state/bench-full.csv`（初测）、`.state/bench-opt.csv`（第一轮优化后）、
`.state/bench-final.csv`（空闲路径修复后全量）、`.state/bench-quiescent.csv`（`--wait`/grow
静默窗修复后复测）、`.state/bench-kmembers.csv`（成员槽位早停后复测）、
`.state/bench-v10.csv`（**最终二进制全量复测**，含每轮原始 wall/CPU/RSS/rc）、
`.state/bench-growfrag.csv`（grow 分段归因）、`.state/rgrow-final.log`（rgrow 15 轮毫秒精度原始值）、
`.state/wait-final.log`（`--wait` 各 30 次原始值）。

## 2. 场景定义

| 场景 | 命令 | 计时次数 | 说明 |
|---|---|---|---|
| create1 | `--create --force --run --level=1 --raid-devices=2 /dev/md101 <2 loop>` | 1 | 写 2 份 1.2 超级块 + 启动阵列 |
| create5 | `--create --force --run --assume-clean --level=5 --raid-devices=4 /dev/md102 <4 loop>` | 1 | 带初始位图与 4 盘几何计算 |
| detail | `--detail /dev/md101` ×100 | 100 | 纯元数据 + sysfs 读取，应极快 |
| examine | `--examine <loop>` ×4×100 | 400 | RAID5 四盘逐个读超级块 |
| assemble | `--assemble --scan`（3 阵列 / 6 盘） | 1 | 多阵列扫描装配 |
| reshtotal | `--grow --level=6 --raid-devices=4 /dev/md105` + `--wait /dev/md105` | 1 | RAID5(3)+spare → RAID6(4) 全程 |
| rgrow | 同上 reshape 的 `--grow` 调用本身 | 1 | 只测发起者返回耗时，reshape 在后台继续 |
| monitor | `--monitor --oneshot /dev/md101` ×50 | 50 | 无事件的一次性巡检 |
| stop | `--stop /dev/md101` | 1 | 每轮重建阵列后计时单条 stop |
| zero | `--zero-superblock <4 loop>` | 1 | 多设备超级块擦除 |

reshape 两个场景的口径：上游侧在计时区外起一个常驻 `mdadm --monitor --delay 2 /dev/md105`
模拟生产环境（`mdmonitor.service` 的角色），候选侧不起外部 monitor，由 `--grow` 自己拉起内置
reshape monitor。两侧的 `--grow` 前提完全同构（同尺寸镜像、同 ext4 负载、同 spare 插入时序）。

## 3. 结果汇总（候选 wall 中位数 / 上游 wall 中位数）

### 3.1 初测（`.state/bench-full.csv`，早停与空闲路径优化之前）

| 场景 | 上游 (s) | 候选 (s) | 比率 | 判定 |
|---|---|---|---|---|
| create1 | 0.03 | 0.04 | 1.33 | 10ms 量子噪声（原始值 0.02–0.06），非真实差距 |
| create5 | 0.07 | 0.06 | 0.86 | 持平偏快 |
| detail | 0.49 | 0.36 | 0.73 | 更快 |
| examine | 0.86 | 1.14 | 1.33 | **超 20%，已定位**（见 5.2） |
| assemble | 13.93 | 0.10 | 0.01 | 远快（上游逐个 `select`/等待，见 5.4） |
| reshtotal | 3.26 | 5.67 | 1.74 | **超 20%，已定位**（见 5.1） |
| rgrow | 0.08 | 1.10 | 13.75 | **超 20%，已定位**（见 5.1） |
| monitor | 0.18 | 0.14 | 0.78 | 更快 |
| stop | 0.02 | 0.02 | 1.00 | 持平 |
| zero | 0.03 | 0.02 | 0.67 | 持平（单次耗时 10ms 以下，噪声敏感） |

### 3.2 空闲路径与轮询修复后（`.state/bench-final.csv`，全量 5 轮原始值）

| 场景 | 上游 5 次 wall（rc 均为 0） | 候选 5 次 wall | 上游中位 | 候选中位 | 比率 |
|---|---|---|---|---|---|
| create1 | 0.09 0.03 0.03 0.04 0.02 | 0.02 0.03 0.02 0.03 0.03 | 0.03 | 0.03 | 1.00 |
| create5 | 0.09 0.04 0.07 0.06 0.07 | 0.06 0.06 0.07 0.04 0.05 | 0.07 | 0.06 | 0.86 |
| detail | 0.48 0.48 0.48 0.48 0.41 | 0.29 0.27 0.29 0.30 0.30 | 0.48 | 0.29 | 0.60 |
| examine | 0.95 0.88 0.87 0.87 0.86 | 0.86 0.86 0.86 0.89 0.86 | 0.87 | 0.86 | 0.99 |
| assemble | 13.94 13.94 13.94 13.92 13.95 | 0.11 0.10 0.11 0.09 0.08 | 13.94 | 0.10 | 0.01 |
| reshtotal | 3.25 3.37 3.11 3.22 3.02 | 3.80 2.86 3.48 3.14 3.55 | 3.22 | 3.48 | 1.08 |
| rgrow | 0.07 0.08 0.09 0.13 0.10 | 0.17 0.15 0.15 0.17 0.20 | 0.09 | 0.17 | **1.89** |
| monitor | 0.18 0.19 0.19 0.17 0.20 | 0.10 0.12 0.11 0.10 0.12 | 0.19 | 0.11 | 0.58 |
| stop | 0.02 0.02 0.02 0.02 0.03 | 0.02 0.03 0.02 0.02 0.02 | 0.02 | 0.02 | 1.00 |
| zero | 0.01 0.01 0.01 0.01 0.01 | 0.01 0.01 0.04 0.01 0.01 | 0.01 | 0.01 | 1.00 |

CPU 时间（user+sys 中位）：detail 上游 0.48s / 候选 0.29s；examine 上游 0.86s / 候选 0.90s；
monitor 两侧 0.18s 上下；其余场景两侧都低于计时分辨率。峰值 RSS 中位数：上游 3.3–3.6 MB，
候选 3.6–4.2 MB（Rust 静态二进制 + CLI 预解析，绝对增量 <0.8 MB）。

### 3.3 `--wait` 空闲 fast path + grow 静默确认之后（`.state/bench-quiescent.csv`）

| 场景 | 上游 5 次 | 候选 5 次 | 上游中位 | 候选中位 | 比率 | 对比 3.2 |
|---|---|---|---|---|---|---|
| rgrow | 0.11 0.06 0.09 0.07 0.07 | 0.13 0.11 0.14 0.10 0.10 | 0.07 | 0.11 | **1.57** | 1.89 → 1.57 |
| reshtotal | 4.26 2.92 3.27 3.46 3.50 | 2.86 2.89 3.67 3.36 3.42 | 3.46 | 3.36 | **0.97** | 1.08 → 0.97 |

同轮 `--wait` 空闲路径单独计时（`.state/vm-wait.sh`，各 30 次，`date +%s%N` 毫秒精度）：

| 变体 | n | 中位 | min | max |
|---|---|---|---|---|
| 上游 `--wait /dev/md101`（空闲阵列） | 30 | 3 ms | 2 | 5 |
| 候选 修复前 | 30 | 207 ms | 203 | 214 |
| 候选 修复后 | 30 | 4 ms | 3 | 5 |

### 3.4 最终二进制全量复测（`.state/bench-v10.csv`，成员槽位早停 + 条纹缓存修正之后）

| 场景 | 上游 5 次 wall（rc 均为 0） | 候选 5 次 wall | 上游中位 | 候选中位 | 比率 |
|---|---|---|---|---|---|
| create1 | 0.05 0.03 0.05 0.02 0.03 | 0.02 0.04 0.03 0.04 0.03 | 0.03 | 0.03 | 1.00 |
| create5 | 0.06 0.05 0.07 0.06 0.06 | 0.05 0.04 0.05 0.10 0.05 | 0.06 | 0.05 | 0.83 |
| detail | 0.47 0.42 0.43 0.49 0.46 | 0.26 0.23 0.25 0.25 0.24 | 0.46 | 0.25 | **0.54** |
| examine | 0.89 0.90 0.93 0.94 0.89 | 0.86 0.87 0.89 0.89 0.91 | 0.90 | 0.89 | 0.99 |
| assemble | 13.92 13.93 13.93 13.95 13.94 | 0.12 0.08 0.09 0.08 0.10 | 13.93 | 0.09 | **0.01** |
| reshtotal | 3.91 2.75 5.29 3.61 3.03 | 11.89 3.00 2.90 3.34 3.80 | 3.61 | 3.34 | 0.93 |
| rgrow | 0.06 0.06 0.08 0.08 0.07 | 0.10 0.16 0.15 0.09 0.10 | 0.07 | 0.10 | 1.43（量子噪声，见下） |
| monitor | 0.19 0.18 0.18 0.17 0.18 | 0.11 0.10 0.10 0.11 0.11 | 0.18 | 0.11 | **0.61** |
| stop | 0.02 0.02 0.02 0.03 0.02 | 0.02 0.02 0.02 0.02 0.02 | 0.02 | 0.02 | 1.00 |
| zero | 0.06 0.01 0.03 0.01 0.01 | 0.01 0.01 0.02 0.01 0.02 | 0.01 | 0.01 | 1.00 |

`reshtotal` 候选第 1 轮的 11.89s 是内核 reshape 停顿的长尾（同一负载第 2–5 轮 2.90–3.80s），
上游同场景也有 5.29s 的离群值，因此取中位数；两侧全部 rc=0。

rgrow 用毫秒精度重测（`.state/rgrow-final.log`，`date +%s%N` 直接卡 `--grow`，每轮重建同构前提，
15 轮）：

| 侧 | 原始值（ms） | 中位 | min | max |
|---|---|---|---|---|
| 上游 | 115 145 74 93 75 111 103 155 69 103 136 113 87 75 147 | 103 | 69 | 155 |
| 候选 | 118 98 95 96 99 106 122 140 104 117 99 116 129 122 118 | 116 | 95 | 140 |

**比率 1.13**，已进入 20% 阈值以内；候选分布更集中（±22ms），上游离散度更大（±43ms）。
3.4 表里 rgrow 的 1.43 来自 `/usr/bin/time` 的 10ms 量子（0.07 vs 0.10 即 ±1 个步长），
不作为判定依据。

同轮 `--wait` 空闲路径复测（`.state/wait-final.log`，各 30 次）：上游中位 3ms（2–6），
候选中位 **3ms**（3–5）——与 3.3 修复后的 4ms 一致，两侧持平。

### 3.5 中途一轮（`.state/bench-kmembers.csv`，仅早停、条纹缓存仍为错误值）

| 场景 | 上游中位 | 候选中位 | 比率 | 备注 |
|---|---|---|---|---|
| rgrow | 0.07 | 0.13 | 1.86 | 10ms 量子；该构建的 grow 行为已在 parity-v8 暴露回归（见 5.5） |
| reshtotal | 3.32 | 3.05 | 0.92 | |
| detail | 0.42 | 0.25 | 0.60 | |
| examine | 0.90 | 0.89 | 0.99 | |
| create1 | 0.02 | 0.04 | 2.00 | 噪声 |
| zero | 0.01 | 0.01 | 1.00 | |

## 4. 分段归因：grow 调用本身有多少可压缩空间

`.state/vm-growfrag.sh`（RAID1 空闲阵列，各 20 次，毫秒精度）：

| 片段 | 命令 | 上游中位 | 候选中位 |
|---|---|---|---|
| A 非 reshape 的 grow | `--grow --array-size=max /dev/md101` | 3 ms | 4 ms |
| B 进程启动地板 | `--version` | 3 ms | 3 ms |
| C fork+exec 地板 | `/bin/true` | 2 ms | 2 ms |

结论：候选的进程启动与普通 grow 路径与上游持平（±1 ms），rgrow 的差距 100% 来自 reshape
专有的准备动作，与 CLI 解析、二进制体积、进程启动无关。

## 5. 超阈值场景的瓶颈定位与处理

### 5.1 rgrow / reshtotal（候选发起 reshape 的耗时）

按“先测量再归因”的顺序定位到四处，全部落地：

1. **`wait_for_idle` 固定 250ms 步进**。稳定窗只是“刚结束的同步会不会反弹”的确认时间，
   固定步进让空闲阵列的 grow 白等近 1s（实测 grow 1.10s vs 上游 0.08s）。改为步进随稳定窗
   缩放并夹在 20–250ms（`crates/core/src/native.rs` 的 `wait_for_idle`）。rgrow 13.75 → 3.75。
2. **`--wait` / `--wait-clean` 空闲时先睡 4×50ms**。上游 `Monitor.c:1279 Wait()` 对空闲阵列只
   补读一次 `sync_action`（frozen 最多重试 3 次）就按“无事可等”退 1；`Monitor.c:1351 WaitClean()`
   对内部元数据直接返回 0。候选照此实现空闲 fast path：`--wait` 空闲 207ms → 4ms，
   `--wait-clean` 空闲立即 0。
3. **grow 冻结前的固定 50ms 稳定窗**。上游 `Grow.c` 在此不等待，靠 `freeze_array` + 重试护栏
   处理并发。新增 `ensure_quiescent()`：`sync_action` 为 idle 且 `reshape_position` 为 `none`
   就直接进入 freeze，确有并发时才回落到 50ms 稳定窗。rgrow 1.89 → 1.57，reshtotal 1.08 → 0.97。
   （该判据在 VM 内核上验证过：`sync_suspended` 不存在，`reshape_position` 空闲时为 `none`。）
4. **`kernel_members()` 固定扫 0..1024 槽位**。空槽位的 `GET_DISK_INFO` 返回 EINVAL 但仍要付出
   一次 ioctl：`strace -T` 实测候选一次 grow 里 1025 次 ioctl 累计 14.0ms，上游同场景只有 14 次
   ioctl / 0.4ms；而 grow 会调用 `kernel_members` 两次（初始几何 + 加 spare 后）。改为 sysfs
   `dev-*` 枚举与 ioctl 结果互相印证后早停（成员数相等且每个都匹配上 sysfs 条目即停），
   枚举为空或出现匹配不上的成员时退回全量扫描，行为不变（判定条件提为
   `slot_scan_can_stop_early()` 并由单测 `slot_scan_only_stops_on_full_sysfs_agreement` 钉住）。
   最终构建的 `strace -c` 复核（`.state/rgrow-final.log` 末段）：一次 grow 只剩 **5 次 ioctl**
   （累计 0.04ms），总系统调用 514 次 / 15.8ms。

其余被测量排除的怀疑对象（`.state/vm-growfrag2.sh`，`strace -T` 逐次耗时）：

| 候选 grow 父进程内的动作 | 次数 | 累计 |
|---|---|---|
| `fsync`（检查点文件 + 备份文件 + 各自父目录） | 6 | 0.1 ms |
| `ftruncate`（备份文件预分配 8 163 808 字节） | 1 | 0.02 ms |
| `clone3`（内置 reshape monitor 的 vfork+exec） | 1 | 0.32 ms |
| `openat` | 80 | 2.3 ms |
| `clock_nanosleep` | 0 | — |

即崩溃一致性落盘与子进程启动合计 <1ms，不是瓶颈，为此削弱落盘保证不值得；上游侧对应开销为
143 次 `openat` / 4.2ms（sysfs 枚举）+ 14 次 ioctl。

作为构造对比，同一负载下（200 次 × 4 设备的 `--examine` 批处理，`strace -c -f`，计数含
shell 自身的 `wait4`/`clone`）：上游 101 349 次系统调用，候选 41 749 次（候选为上游的 41%）。
上游侧以 `ioctl` 23 603 / `lseek` 18 600 / `fstat` 13 838 / `newfstatat` 5 418 为主，候选侧以
`read` 6 409 / `statx` 5 200 / `openat` 5 062 为主而 `ioctl` 只有 203 次。原始表：
`.state/opt-st-up.txt`、`.state/opt-st-ca.txt`。

### 5.2 examine（初测 1.33）

初测候选 400 次超级块读取 1.14s（2.85ms/次），后续轮次为 0.74–0.89s（0.86–0.89ms/次），
与上游 0.87–0.90s 持平。当前构建的 strace 归因（见 5.1 末）显示候选在元数据读取路径上的
系统调用总量只有上游的 41%，因此记录为基线不再优化。

### 5.3 create1 / zero / stop（比率 1.0–1.33 但绝对值 <50ms）

这三个场景单次就是 10–30ms，`/usr/bin/time` 的 10ms 分辨率与 page cache 状态足以造成 ±1 个
量化步长；三轮复测里 create1 在 1.00–1.33、zero 在 0.67–1.50 之间抖动，而候选的 `user+sys` CPU
时间与上游一致（均 <10ms）。判定为噪声，不做针对性优化；`growfrag` 分段测试（第 4 节）用毫秒
精度确认了这类命令的候选开销与上游同量级。

### 5.4 候选已经更快的场景（只记录基线）

| 场景 | 比率 | 观察到的事实（未做进一步定位） |
|---|---|---|
| assemble（3 阵列 / 6 盘） | 0.01 | 上游 5 轮稳定在 13.92–13.95s（方差 <30ms，且 `user+sys` 只有 0.01s）——是固定等待而非 I/O 成本；候选 0.08–0.11s 完成同样的三阵列装配 |
| detail | 0.54 | 上游元数据读取以 `newfstatat`/`lseek`/`fstat` 为主（见 5.1 末的 strace 对照），候选用 `read_dir` + 定点 sysfs 读 |
| monitor | 0.61 | 两侧 CPU 时间接近（0.17s vs 0.11s），候选墙钟更短，未进一步定位 |
| create5 | 0.86 → 0.83 | 候选与上游都只写 4 份超级块 + 位图；10ms 量子下差异不足以定位，记录为持平偏快 |

### 5.5 被推翻的优化：下调 stripe cache 需求（引入回归，已回退）

第 4 项优化同期还改过 `reshape_stripe_cache_pages()`：为了省掉一次内核 stripe cache 重分配
（实测写 `stripe_cache_size` 要 ~50ms），把上游 `Grow.c:2839-2845` 的“字节 ×4 → /512 折区块
→ /8 折页”误写成“字节 ×4 → /(512×512) → /8”，需求从 512 页压到 8 区块。计时上确实变快了，
但 **parity-v8 当场两个 FAIL**：

```
FAIL   grow-level (mdadm=0, raidman=1)  mdadm: 写入 /sys/block/md124/md/layout 失败: No space left on device (os error 28)
FAIL   grow-same  (mdadm=0, raidman=1)  raidman-mdadm: SET_ARRAY_INFO: No space left on device (os error 28)
```

VM 内核日志直接给出原因（`.state/vm-growreg.sh` 复现）：

```
md/raid:md105: reshape: not enough stripes.  Needed 512
md: couldn't update array info. -28
```

512 = 524288×4/512/8，正是上游公式的结果；内核在 `raid5_check_reshape()` 里校验 stripe cache
够不够装下 critical section，不够就把后续的 `layout` 写入 / `SET_ARRAY_INFO` 直接拒绝为
ENOSPC。该次重分配是上游同样要付的必要成本（不是可优化项），因此恢复上游换算，并用单测
`computes_reshape_stripe_cache_size` 钉住 512 这个值。修正后 parity-v9 回到 119 PASS / 23 KNOWN /
0 FAIL，而 rgrow 反而从 1.49 降到 **1.13**（之前那个“快”是靠让内核拒收换来的假快）。

结论：**性能类改动必须跑全量 parity，不能只看计时**。

## 6. 结论

- 8 类场景中，候选在 7 类上持平或更快（assemble 0.01、detail 0.54、monitor 0.61、create5 0.83、
  reshtotal 0.93、examine 0.99、stop/zero/create1 持平）。
- 初测超阈值的 3 项经四处优化后：examine 1.33 → **0.99**，reshtotal 1.74 → **0.93**（端到端
  reshape 已快于上游），rgrow 13.75 → 1.89 → 1.57 → **1.13**（15 轮毫秒精度，103ms vs 116ms），
  `--wait` 空闲 207ms → **3ms**（与上游持平）——均进入 20% 阈值内。
- 中间尝试的第五项“下调 stripe cache 需求”被 parity-v8 的 2 个 FAIL 推翻并已回退（见 5.5），
  它换来的“快”是内核拒收 reshape 的假快。
- 峰值内存候选比上游多 0.4–0.8 MB（静态 Rust 二进制），CPU 时间在纯元数据场景低于上游
  （detail 0.25s vs 0.44s）。

## 7. 复现

```bash
# 全量 8 场景（VM 内需 root，脚本自动 scp 部署最新二进制）
bash .state/vm-final.sh                       # 最终一轮：rgrow 15 轮 + --wait + 全量 10 场景
bash .state/vm-rebench.sh                     # --wait + rgrow/reshtotal 复测
SCENES="create1 create5 detail examine assemble reshtotal rgrow monitor stop zero" \
    bash .state/vm-bench.sh                   # 完整版
bash .state/vm-wait.sh                        # --wait 空闲路径毫秒级对比
bash .state/vm-growfrag.sh                    # grow 分段归因
bash .state/vm-growfrag2.sh                   # grow 内 fsync/clone/ioctl 逐次耗时
bash .state/vm-growreg.sh                     # grow --add 的 ENOSPC 回归现场（第 5.5 节）
python3 .state/bench-table.py .state/bench-v10.csv   # 中位数汇总
```
