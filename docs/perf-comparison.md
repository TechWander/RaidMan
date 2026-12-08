# raidman-mdadm 与上游 mdadm 4.3 效率对比

测试时间：2026-12-01 至 2026-12-08。测试对象：

- 上游基准 `/sbin/mdadm.probe`：`mdadm - v4.3 - 2024-02-15 - Ubuntu 4.3-1ubuntu2.1`
  （md5 `3509e45abcfd7b27d330fb3d1f1acf2d`）
- 候选 `/tmp/raidman-mdadm`：本仓库 `crates/core` 的 native 后端兼容入口。**交付基线构件**
  md5 `7d8c3ac8b43e3c99e35fb0f1cf0ab30c`（与 parity-v56 全量对跑、`.state/test-all-v7.log`
  全量门禁同一对构件），对应的全量测量在 **3.11**。历史轮次构件：`a19bee86…`（上一版交付
  基线，parity-v51 / bench-v22，见 3.10）、`f53760cf…`（parity-v46 / bench-v21，见 3.9）、
  `b1b87a19…`（parity-v33 / bench-v17，3.8）、
  `ffd4b89e…`（stripe cache 入参修正后，见 5.6，parity-v14）、`0cfe4e3e…`（parity-v13，
  3.6）、`eec330fb…`（条纹缓存修正后，3.2–3.4）、`8ce24691…`（早停中间构建，仅 3.5）、
  `f9b29c5b…`（rgrow 毫秒精测的早期构建）。加入“错误修复建议”和“同步速率趋势”两项功能后
  `raidman-mdadm` 的 md5 仍是 `0cfe4e3e…`：兼容入口不调用这些代码，release 构建把它剪掉了。

## 1. 环境与测量方法

| 项 | 值 |
|---|---|
| 机器 | VM 192.168.122.191（Ubuntu 24.04，内核 `7.0.0-44-generic`），两套二进制同机交替测量 |
| 设备 | `/tmp` 下 truncate 的 256 MiB（reshape 场景 256 MiB×4）镜像 + loop 设备，每轮 `fresh_loops` 重建 |
| warm | 计时前对每个被测设备 `dd` 读首、尾各 8 MiB（覆盖 1.2 与 1.0 超级块位置），再 `cat /proc/mdstat` + `sync`，排除冷启动 I/O |
| 计时 | `/usr/bin/time -f '%e %U %S %M'`，只包住被测命令本身；前置的 create/mkfs/插盘不在计时区内。解析时取**最后一条纯数字行**——`/usr/bin/time` 在被测命令 rc≠0 时会先写一行 `Command exited with non-zero status N`，按首行解析会丢掉整个样本（见 3.6 的修正说明） |
| 轮次 | 每场景 5 轮，A/B 交错（同一轮先 up 后 ca）以抵消机器漂移，取中位数 |
| 毫秒级命令 | `--detail`/`--examine`/`--monitor --oneshot` 单次只有几毫秒，`/usr/bin/time` 的 10ms 分辨率会淹没差异 → 计时区内跑 100 次（monitor 50 次），CSV 同时记录总耗时与 `per_op` |
| 脚本 | `.state/vm-bench.sh`（场景）、`.state/vm-lib.sh`（VM 原语）、`.state/bench-table.py`（中位数汇总） |

原始 CSV：`.state/bench-full.csv`（初测）、`.state/bench-opt.csv`（第一轮优化后）、
`.state/bench-final.csv`（空闲路径修复后全量）、`.state/bench-quiescent.csv`（`--wait`/grow
静默窗修复后复测）、`.state/bench-kmembers.csv`（成员槽位早停后复测）、
`.state/bench-v10.csv`（成员槽位早停 + 条纹缓存修正后的全量复测）、
`.state/bench-v15.csv`（**最终构件全量复测**，含每轮原始 wall/CPU/RSS/rc）、
`.state/bench-growfrag.csv`（grow 分段归因）、`.state/rgrow-final.log`（rgrow 15 轮毫秒精度原始值）、
`.state/rgrow-v15.log`（最终构件的 rgrow 15 轮毫秒精度原始值 + strace 复核）、
`.state/wait-final.log`（`--wait` 各 30 次原始值）、`.state/wait-v15.log`（最终构件的 `--wait` 复测）、
`.state/bench-v14.csv`（`reshtotal` 9 轮，测量修正前）、`.state/vm-resht-v14.log`（同轮原始行）、
`.state/bench-v16b.csv`（**最终构件的 reshtotal 5 轮**）、`.state/bench-v16c.csv`（同构件的
rgrow 5 轮，10ms 量子口径）、`.state/rgrow-v16-pair.raw.txt`（最终构件的 rgrow 同轮两方
配对 30 行）、`.state/rgrow-v16-ab.txt`（**up / 修复后 / 修复前 同轮三方 A/B，含每轮
`stripe_cache_size` 读数**）、`.state/st-{up,ca}-{1,2}.txt`（`strace -ttt -T -f` 原始轨迹，
第 3.7 节的 sysfs 写入归因）、`.state/bench-v21.csv`（3.9）、`.state/bench-v22.csv`（3.10
的历史交付基线）、`.state/bench-v23.csv`（**3.11 的交付基线全量**）、`.state/g141-{ref,cand}.txt`（examine 的 syscall 直方图与精测原始输出）、
`.state/g142-{ref,cand,fat}.txt`（进程启动地板与 `lto="fat"` 对照）。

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

常驻 monitor 与 grow 的**启动间距**也会影响结果：默认写法是在计时前瞬间 fork+exec，它与 grow
并发启动，相当于替 grow 预热了 sysfs/dentry 缓存，而候选的内置 monitor 只能在 grow 末尾
spawn，拿不到这个便宜。因此 `.state/vm-rgrow-pair.sh` / `-ab.sh` 统一先等 `MON_SETTLE`（默认
0.5s）再计时，取生产环境的真实形态。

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

注：这一轮是**串行分组**（先 15 轮上游再 15 轮候选），上游中位 103ms 明显高于后续同轮
交替测到的 77–84ms，所以 1.13 只能当作“已进入噪声区”的粗判；正式口径见 3.7 的同轮
两方配对与三方 A/B。

同轮 `--wait` 空闲路径复测（`.state/wait-final.log`，各 30 次）：上游中位 3ms（2–6），
候选中位 **3ms**（3–5）——与 3.3 修复后的 4ms 一致，两侧持平。

最终构件（`ffd4b89e…`）又单独跑了一轮同脚本复测（`.state/vm-wait-v15.sh` →
`.state/wait-v15.log`，各 30 次）：上游中位 **4ms**（3–5）、候选中位 **4ms**（3–6），
比率 **1.00**；两侧都按上游 `Monitor.c:1279 Wait()` 的空闲语义退 rc=1（无事可等），30/30 一致。
4ms 与上一轮的 3ms 属于计时地板差异（`fork+exec` 就要 2ms，见第 4 节），不构成判定。

### 3.5 中途一轮（`.state/bench-kmembers.csv`，仅早停、条纹缓存仍为错误值）

| 场景 | 上游中位 | 候选中位 | 比率 | 备注 |
|---|---|---|---|---|
| rgrow | 0.07 | 0.13 | 1.86 | 10ms 量子；该构建的 grow 行为已在 parity-v8 暴露回归（见 5.5） |
| reshtotal | 3.32 | 3.05 | 0.92 | |
| detail | 0.42 | 0.25 | 0.60 | |
| examine | 0.90 | 0.89 | 0.99 | |
| create1 | 0.02 | 0.04 | 2.00 | 噪声 |
| zero | 0.01 | 0.01 | 1.00 | |

### 3.6 最终构件全量复测（`.state/bench-v15.csv`，含测量修正）

这一轮之前先修了一个**测量侧缺陷**（不是产品缺陷）。`/usr/bin/time` 在被测命令返回非 0 时，会先
写一行 `Command exited with non-zero status 1` 再写数据行，而 `measure()` 原本按**首行**解析，于是
整个样本被丢弃。`reshtotal` 场景的计时区里包含 `--wait`，而 `--wait` 对空闲阵列按上游语义就是退 1
（见 5.1 第 2 项），所以候选恰好每轮都可能丢一个样本；样本数变偶数后中位数取中间两值平均，把
较大的一次算了进去。修正方式：改为挑**最后一条纯数字行**（`.state/vm-bench.sh` 的 `measure()`）。

影响量化（同一场景连续 9 轮，`.state/bench-v14.csv` + `.state/vm-resht-v14.log`）：修 harness 之前
`reshtotal` 报 **1.33**（parity-v13 那一轮）→ 修后 9 轮复测 **1.04** → 全量 v15 的 5 轮 **0.87**。
也就是说 1.33 从来不是真实回归，而是样本丢失造成的假象；这也说明 3.4 里 `reshtotal` 候选第 1 轮
的 11.89s 长尾是真实内核停顿（那次 rc=0，样本没丢），取中位数是对的。

| 场景 | 上游 5 次 wall（rc 全为 0） | 候选 5 次 wall | 上游中位 | 候选中位 | 比率 |
|---|---|---|---|---|---|
| create1 | 0.06 0.03 0.05 0.03 0.02 | 0.03 0.04 0.03 0.02 0.03 | 0.03 | 0.03 | 1.00 |
| create5 | 0.07 0.08 0.08 0.06 0.07 | 0.05 0.05 0.05 0.05 0.07 | 0.07 | 0.05 | **0.71** |
| detail | 0.42 0.43 0.37 0.36 0.43 | 0.21 0.21 0.21 0.21 0.22 | 0.42 | 0.21 | **0.50** |
| examine | 0.68 0.80 0.78 0.82 0.74 | 0.74 0.76 0.80 0.68 0.66 | 0.78 | 0.74 | 0.95 |
| assemble | 13.92 13.95 13.93 13.94 13.93 | 0.07 0.10 0.10 0.10 0.09 | 13.93 | 0.10 | **0.01** |
| reshtotal | 2.85 3.15 2.77 3.37 3.33 | 2.73 2.48 2.72 3.24 3.29 | 3.15 | 2.73 | **0.87** |
| rgrow | 0.06 0.16 0.07 0.17 0.07 | 0.10 0.14 0.14 0.09 0.16 | 0.07 | 0.14 | 2.00（量子，见 3.7） |
| monitor | 0.18 0.20 0.19 0.19 0.18 | 0.12 0.12 0.11 0.12 0.10 | 0.19 | 0.12 | **0.63** |
| stop | 0.02 0.03 0.02 0.03 0.04 | 0.02 0.02 0.03 0.02 0.02 | 0.03 | 0.02 | 0.67 |
| zero | 0.01 0.03 0.01 0.02 0.02 | 0.01 0.02 0.05 0.01 0.02 | 0.02 | 0.02 | 1.00 |

候选的 rc 除 `reshtotal` 第 3 轮为 1（`--wait` 空闲 fast path 与上游一致地退 1）外全为 0；修正后
这一轮样本照样入表，不再被丢弃。

毫秒级场景的单次成本（`per_op` 中位数）：`--detail` 4.2ms → **2.1ms**，`--examine` 7.8ms → 7.4ms，
`--monitor --oneshot` 3.8ms → **2.4ms**。

CPU 时间（user+sys 中位）：detail 上游 0.41s / 候选 0.21s；examine 两侧 0.77s；monitor 0.19s / 0.11s；
其余场景两侧都低于计时分辨率。峰值 RSS 中位：上游 3.37–3.53 MB，候选 3.56–4.24 MB（Rust 静态
二进制 + CLI 预解析，绝对增量 <0.9 MB，最大差出现在 reshape 场景 3.53 → 4.24 MB）。

与 3.4（构件 `eec330fb…`）对比，比率没有一项变差：detail 0.54 → 0.50、monitor 0.61 → 0.63、
create5 0.83 → 0.71、examine 0.99 → 0.95、reshtotal 0.93 → 0.87（其中含测量修正的贡献），
create1/stop/zero 仍在 10ms 量子内持平。

本表的 `rgrow` 与 `reshtotal` 两行是 **stripe cache 入参修正前**（构件 `0cfe4e3e…`）的值，
已被 3.7 的 `ffd4b89e…` 复测取代：rgrow 同轮配对 1.22 / 三方 A/B 1.37，reshtotal 1.12。
特别是这里的 reshtotal **0.87 不是真实优势**——当时候选给内核申请了 1027 页条带缓存
（上游 513 页），所以 reshape 跑得更快而多占一倍内存；按上游口径分配后回到 1.12。

### 3.7 rgrow 的毫秒级配对精测与 stripe cache 入参修正

3.6 表里 rgrow 的 `2.00` 不可用：`/usr/bin/time` 只有 10ms 分辨率，0.07 与 0.14 各是±
1 个量子。这个场景（发起 RAID5→RAID6 reshape）单次只有 100ms 上下，必须用
`date +%s%N` 直接卡命令，并且**同轮交替**——先跑完 15 轮上游再跑 15 轮候选的串行分组会被
机器漂移吃掉（同一负载在 `.state/vm-rgrow3.sh` 与 `.state/vm-rgrow-diag.sh` 里分别得到
上游中位 77ms 与 97–106ms）。

测量脚本 `.state/vm-rgrow-pair.sh`：每轮重建同构前提（4 个 256M loop + RAID5(3) + mkfs +
32MB 写入 + 加第 4 块盘），奇偶轮交换两侧顺序，记录计时前的 `sync_action`/`reshape_position`
与本轮 rc。上游侧还要先起常驻 `--monitor`（生产里 mdmonitor 本来就在跑），默认给它
`MON_SETTLE=0.5s` 稳定窗，否则它与 grow 并发启动、相当于替 grow 预热了 sysfs。

修复前的三轮（构件 `0cfe4e3e…`）：

| 方式 | 上游中位 | 候选中位 | 比率 | 备注 |
|---|---|---|---|---|
| 串行分组 N=15（`.state/rgrow-v15.log`）| 77 ms | 107 ms | 1.39 | 两组之间有漂移 |
| 同轮配对 N=20，`MON_SETTLE=0` | 80 ms | 104 ms | 1.31 | 同轮差值中位 +28ms，候选更快 4/20 |
| 同轮配对 N=15，`MON_SETTLE=0.5` | 80 ms | 116 ms | 1.45 | 同轮差值中位 +33ms，候选更快 3/15 |

差距超过 20% 阈值，按用户要求进入瓶颈定位。三步把范围收窄到两次 sysfs 写：

1. 排除 `ensure_quiescent()`：30/30 样本的计时前提都是 `idle+none`（快路径直接返回），
   而且 `strace` 只追 sleep 类系统调用（`.state/vm-rgrow-sleep.sh`，不能带 `-f`，否则会
   跟住候选 fork 的常驻 reshape monitor 导致不退出）候选一侧 **0 次**用户态等待。
2. `perf stat` + GNU time（`.state/vm-rgrow-perf.sh`）：候选 task-clock 13.6–15.7ms vs 上游
   10.0–10.3ms，缺页 186–203 vs 109–110——差值在十毫秒量级，不是 CPU 密集也不是调度。
3. `strace -ttt -T -f` 逐次时间差归因（`.state/st-{up,ca}-{1,2}.txt`）。按 openat/close 维护
   fd→路径映射后，每张轨迹里最贵的 `write` 如下（单位 ms）：

| sysfs 写入 | 上游 #1 | 上游 #2 | 候选 #1 | 候选 #2 |
|---|---|---|---|---|
| `level=raid6` | 36.00 | 30.38 | 43.89 | 28.57 |
| `chunk_size=524288` | 7.09 | 15.25 | 8.98 | 8.24 |
| `raid_disks=4` | 5.71 | 9.93 | 5.16 | 5.67 |
| `stripe_cache_size` | **4.19**（写 513）| **4.89**（写 513）| **15.65**（写 1027）| **16.89**（写 1027）|
| `suspend_lo=9223372036854775807` | 不写 | 不写 | 9.40 | 7.77 |
| `suspend_hi=0` | 不写 | 不写 | 5.74 | 5.81 |
| `suspend_lo=0` | 不写 | 不写 | 5.78 | 5.72 |
| `write` 合计（16/15 次）| 53.34 | 60.70 | 94.96 | 78.96 |

两个候选样本里，`stripe_cache_size` 写的全是 **1027**，两个上游样本写的全是 **513**；
候选另外多了 `suspend_lo/hi` 三连写，而上游轨迹里 `suspend_lo`/`suspend_hi`/`sync_min`/
`sync_max` 一次 `openat` 都没有。

两个真实差异，一个是缺陷、一个是设计选择：

- **缺陷：stripe cache 需求多一倍**。上游 `update_cache_size()`（`Grow.c:2829`）的入参
  `blocks` 来自 `analyse_change()`（`Grow.c:1696`）的 `reshape.backup_blocks`：同 data_disks、
  同 layout、同 chunk 时为 0，否则为 `compute_backup_blocks()`（`Grow.c:1207`）的 LCM。
  RAID5(3)→RAID6(4) 的 `min(data_disks)=2`，LCM = 1024×1024×2×2 / gcd(2048,2048) = **2048 区块**，
  地板项 16+2048/2=1040 小于 `max(chunk)×4=4096`，除 8 得 **512 页** → 写 513。而候选把
  内置 monitor 用的 critical section（同 data_disks 时会翻倍到盖住阵列 1/32，本例 16384 区块）
  传给了同一个换算，得到 16+8192=8208 → **1026 页** → 写 1027。该次写入因此多花 ~11ms，
  并且阵列永久多占一倍条带缓存。
- **设计选择：suspend 三连写**。上游对“数据不搬”的纯级别变化走 `No restriping needed` 分支，
  不写 `suspend_lo/hi`；候选的内置 monitor 无论如何都先开静默窗口，本例多付 ~20ms。这不是
  入参错误，要消除得改动 reshape 状态机（见 5.6）。

修复：拆出 `reshape_lcm_backup_blocks()` 专供 stripe cache 换算，`reshape_backup_blocks()`
保持 monitor 的 critical section 语义不变（`crates/core/src/native.rs`），单测
`stripe_cache_uses_upstream_lcm_not_monitor_backup_blocks` 钉住两组值。

同轮三方 A/B（`.state/vm-rgrow-ab.sh`，N=10，轮内顺序按 `i%3` 轮换；修复前构件
`.state/raidman-mdadm.prefix` 用同一份源码只回退 grow 调用点那一处编出，md5
`8997f4c0…`，与发布构件 `0cfe4e3e…` 哈希不同但该路径行为一致）。原始数据
`.state/rgrow-v16-ab.txt`，30 个样本全 rc=0、计时前提全为 `idle+none`：

| 构件 | 原始值（ms）| 中位 | mean | min | max | grow 后 `stripe_cache_size` |
|---|---|---|---|---|---|---|
| 上游 | 79 120 78 127 78 97 79 140 73 89 | 84 | 96.0 | 73 | 140 | 513（10/10）|
| 修复后 | 108 124 158 89 96 97 174 114 129 116 | 115 | 120.5 | 89 | 174 | **513**（10/10）|
| 修复前 | 100 122 108 104 147 167 105 110 139 110 | 110 | 121.2 | 100 | 167 | **1027**（10/10）|

同轮差值：修复后−上游 median **+22ms**（修复后更快 2/10），修复前−上游 median
**+24ms**（2/10），修复后−修复前 median **+3ms**（mean −0.7ms，4/10）。

两个必须分开说的结论：

- **修复成立，但不是为了赶速度**。`stripe_cache_size` 读数从 1027 页变成 513 页，
  10/10 轮与上游一致，需求不再翻倍（内核每阵列少占一倍条带缓存），那一次写入的
  实测耗时也从 15.65/16.89ms 回到上游的 4.19/4.89ms 口径。但同轮 A/B 里
  修复后与修复前的墙钟差（+3ms median，4/10 轮更快）**处于噪声内**，不能说“快了多少”。
- **跨会话数字不可信**。修复前另外两轮给出的 1.45，与本节 A/B 的 1.31，差 14%；
  本节修复后那一轮同期测到的是 1.37。因此上一小节表里的“1.45 → 1.22”属于会话
  漂移，不归因于修复；判定只取同轮 A/B。rgrow 的单轮差值范围在 −38 到 +95ms，
  任何小于 ~25ms 的“优化收益”在这个负载上都测不出来。

那 22ms 的真实来源仍是上表的 `suspend_lo/hi` 三连写（轨迹里 20.9/19.3ms，与 median
差值一致）。上游在这里不写不是偶然：`Grow.c:3234` 对
`reshape.backup_blocks == 0`（同 data_disks、同 layout、同 chunk，也就是“数据不搬”）走
`No restriping needed` 分支，写完几何后 `unfreeze(st); return 0;`，根本不调用
`start_reshape()`（调用点在 3482）。候选的内置 monitor 则无条件先开静默窗口。
**本轮不改动这一路径**：要消除它得把 monitor 的 critical section 循环改成按上游
条件短路，属于 reshape 状态机的语义变更（L），而它能换回的 20ms 小于本节测到的噪声
地板。列入 `docs/feature-audit.md` 第 6 节的再评估项。

修复后仅上/候选两方的同轮配对（N=15，`.state/rgrow-v16-pair.raw.txt`）作为交叉参照：
上游中位 81（65–129）、候选中位 99（90–133），比率 1.22，候选更快 5/15。与 A/B 的
1.37 同量级，差异在轮间漂移范围内。

端到端代价（reshtotal，`.state/bench-v16b.csv` 干净 10 行，全 rc=0）：上游 3.47 3.00
3.01 3.12 7.32 → 中位 **3.12s**（第 5 轮的 7.32s 是内核 reshape 长尾，与 3.4 里上游
自己的 5.29s 离群值同类）；候选 2.74 2.92 3.49 3.52 3.49 → 中位 **3.49s**，比率 **1.12**。
对比 3.6 里修复前的 0.87：那个“比上游快”是用 1027 页条带缓存换来的（候选 reshape 期间
内核手里多一倍 stripe），按上游口径分配后两者回到同一水位。CPU 中位 0.01s / 0.02s，
峰值 RSS 3544 / 4184 kB。10ms 量子下的 `rgrow` 场景（`.state/bench-v16c.csv`）仍报 1.00
（0.09 / 0.09），不能作为判定依据——这正是要用毫秒精测的原因。

### 3.8 交付基线全量复测（`.state/bench-v17.csv`，最终构件 `b1b87a19…`）

与 parity-v33 / `test-all` 同一对构件，10 场景 × 5 轮 × 2 侧 = 100 个样本全部入表（无丢弃）。
跑法：`.state/vm-bench-v17.sh`（scp 上传 → `sudo -n` 跑 → 拉回 CSV）。

| 场景 | 上游 5 次 wall | 候选 5 次 wall | 上游中位 | 候选中位 | 比率 |
|---|---|---|---|---|---|
| create1 | 0.05 0.05 0.04 0.03 0.05 | 0.04 0.04 0.04 0.05 0.03 | 0.05 | 0.04 | 0.80 |
| create5 | 0.07 0.08 0.07 0.06 0.09 | 0.05 0.05 0.05 0.06 0.05 | 0.07 | 0.05 | **0.71** |
| detail | 0.48 0.50 0.47 0.48 0.49 | 0.28 0.29 0.28 0.27 0.28 | 0.48 | 0.28 | **0.58** |
| examine | 0.95 0.96 0.94 0.93 0.97 | 0.82 0.83 0.81 0.80 0.84 | 0.95 | 0.82 | **0.86** |
| assemble | 0.14 0.12 0.13 0.14 0.12 | 0.13 0.17 0.14 0.13 0.14 | 0.13 | 0.14 | 1.08（噪声，见第 8 节第 9 条） |
| reshtotal | 5.77 3.70 3.72 3.01 3.33 | 4.15 3.09 3.05 3.68 3.12 | 3.70 | 3.12 | **0.84** |
| rgrow | 0.09 0.09 0.13 0.10 0.13 | 0.09 0.11 0.11 0.13 0.09 | 0.10 | 0.11 | 1.10（噪声） |
| monitor | 0.20 0.21 0.20 0.19 0.22 | 0.13 0.14 0.13 0.12 0.14 | 0.20 | 0.13 | **0.65** |
| stop | 0.02 0.02 0.03 0.02 0.02 | 0.02 0.02 0.02 0.02 0.03 | 0.02 | 0.02 | 1.00 |
| zero | 0.05 0.06 0.05 0.04 0.05 | 0.04 0.05 0.04 0.04 0.05 | 0.05 | 0.04 | 0.80 |

单次成本（`per_op` 中位）：`--detail` 4.8ms → 2.8ms，`--examine` 9.5ms → 8.2ms，
`--monitor --oneshot` 4.0ms → 2.6ms。峰值 RSS：上游 3392–3628 kB，候选 4184–4584 kB。

两个与旧轮次不同的读数，均已在第 8 节归因：

- **assemble 从 0.01 回到 1.08**。旧轮的 13.9s 是上游在残留 `/dev/mdNNN` 节点上付的
  `wait_for()` 固定退避，不是真实成本（见第 8 节第 9 条）。
- **reshtotal 从 3.7 的 1.12 回到 0.84**。同机不同会话的内核 reshape 长尾摆动（第 8 节
  第 6 条），3 的上游样本里就出现了 5.77s 与 3.01s；按同轮交替口径只能判“同一水位”。

### 3.9 上一版交付基线全量复测（`.state/bench-v21.csv`，构件 `f53760cf…`，15 轮）

> 本节的读数已被 §3.10（bench-v22，交付构件 `a19bee86…`）取代，保留用于对照会话摆动。

与 parity-v46 / `test-all` 同一对构件（`raidman-mdadm` md5 `f53760cfe2dcba37e8c7bea19d5767ea`，
上游侧仍是 `/sbin/mdadm.probe` 4.3）。这轮把样本数从 5 提到 **RUNS=15**，10 场景 × 15 轮 ×
2 侧 = 300 个样本全部入表，`rc!=0` 为 0，无丢弃。跑法：`.state/vm-bench-v21.sh`（scp 上传 →
`sudo -n` 同轮交替执行 → 拉回 CSV → `.state/bench-v21-stat.py` 汇总）。

表内 wall 为 `min / 中位 / max`（秒）；「配对差」是同一轮次 `候选 − 上游` 的中位数与候选更慢
的轮数——同轮交替口径下这个配对差才是判定依据，单纯的中位比会被长尾带偏。

| 场景 | 上游 wall | 候选 wall | 比率 | 配对差 | RSS（up/cand kB 中位） | CPU s（up/cand） |
|---|---|---|---|---|---|---|
| create1 | 0.02 / 0.05 / 0.07 | 0.02 / 0.05 / 0.08 | 1.00 | +0.01（8/15） | 3496 / 4552 | 0.00 / 0.00 |
| create5 | 0.04 / 0.07 / 0.14 | 0.04 / 0.06 / 0.17 | **0.86** | +0.00（7/15） | 3416 / 4560 | 0.00 / 0.00 |
| detail | 0.47 / 0.49 / 0.54 | 0.23 / 0.27 / 0.28 | **0.55** | −0.23（0/15） | 3536 / 4624 | 0.49 / 0.28 |
| examine | 0.76 / 0.94 / 0.96 | 0.72 / 0.95 / 1.00 | 1.01 | +0.02（9/15） | 3528 / 4292 | 0.92 / 0.99 |
| assemble | 0.12 / 0.14 / 0.16 | 0.13 / 0.16 / 0.22 | 1.14 | +0.02（8/15） | 3416 / 4536 | 0.01 / 0.01 |
| reshtotal | 2.93 / 3.34 / 46.19 | 2.75 / 3.79 / 34.59 | 1.13 | +0.24（8/15） | 3532 / 4656 | 0.02 / 0.02 |
| rgrow | 0.06 / 0.08 / 0.21 | 0.07 / 0.11 / 0.23 | 1.38 | +0.02（9/15） | 3508 / 4652 | 0.01 / 0.01 |
| monitor | 0.16 / 0.20 / 0.21 | 0.11 / 0.13 / 0.15 | **0.65** | −0.07（0/15） | 3520 / 4508 | 0.20 / 0.13 |
| stop | 0.02 / 0.02 / 0.03 | 0.02 / 0.02 / 0.03 | 1.00 | +0.00（2/15） | 3400 / 4240 | 0.00 / 0.00 |
| zero | 0.03 / 0.04 / 0.23 | 0.02 / 0.03 / 0.06 | **0.75** | +0.00（2/15） | 3516 / 4192 | 0.00 / 0.00 |

单次成本（`per_op` 中位）：`--detail` 4.9ms → 2.7ms，`--examine` 9.4ms → 9.5ms，
`--monitor --oneshot` 4.0ms → 2.6ms。峰值 RSS：上游 3276–3632 kB，候选 4016–4884 kB。

只有 **detail 与 monitor** 两项可以当作真实优势下结论：两侧样本区间完全不相交、15 轮配对
里候选 0 次更慢。其余 8 项的样本区间全部重叠，配对差落在 ±0.02s 内——即 10ms 计时量子
的 1–2 步，中位比 1.14 / 1.38 只是这个量子被中位数放大的结果（`rgrow` 的 0.08 → 0.11
就是「慢 2 步」，而两侧各自的最大值 0.21 / 0.23 早已重叠）。

`reshtotal` 是本轮唯一两侧都出现极端值的场景：上游第 15 轮 46.19s、候选第 8 轮 34.59s，
配对差中位 +0.24s 但均值 **−2.22s**。这正是第 8 节第 6 条的内核 reshape 长尾——它由
`md` 线程与页面回收决定、与被测程序无关，两侧都会被砸中，不能读成「候选更快」。

与 §3.8（bench-v17，构件 `b1b87a19…`）的四处读数变化全部来自会话摆动，不是代码变化：
本轮相对 v17 的唯一功能增量是 POLICY 行解析与 `--udev-rules` 生成（`policy.c` 等价实现），
它挂在 MISC 的 `devmode == UdevRules` 分支上，十个场景一条都不经过。因此
examine 0.86 → 1.01、reshtotal 0.84 → 1.13、rgrow 1.10 → 1.38、assemble 1.08 → 1.14
应一律按「同一水位」处理；本轮把 RUNS 提到 15 正是为了让这种摆动可量化——把 v17 的 5 轮
与 v21 的 15 轮混在一起看中位比，只会把量子噪声读成回归。

### 3.10 交付基线全量复测（`.state/bench-v22.csv`，最终构件 `a19bee86…`，15 轮）

> 本节的读数已被 §3.11（bench-v23，交付构件 `7d8c3ac8…`）取代，保留用于对照会话摆动与
> examine 归因的原始取证（g141/g142 只在这一轮跑过）。

与 parity-v51（**551 案例 = 550 逐字节一致 + 1 KNOWN + 0 FAIL**）和 `.state/test-all-v6.log`
全量门禁共用同一对构件：`raidman-mdadm` md5 `a19bee8676af0c7c4b93e454c17247a3`，上游侧仍是
`/sbin/mdadm.probe`（md5 `3509e45a…`）。测量口径与 §3.9 完全相同：同机、同 loop、热缓存、
每场景 RUNS=15 的同轮交替 A/B，10 场景 × 15 轮 × 2 侧 = **300 个样本全部入表**，`rc!=0`
样本为 0、无丢弃。跑法：`.state/vm-bench-v22.sh`（scp 上传 → `sudo -n` 交替执行 → 拉回 CSV）
→ `python3 .state/bench-v21-stat.py .state/bench-v22.csv`。

表内 wall 为 `min / 中位 / max`（秒）；「配对差」是同一轮次 `候选 − 上游` 的中位数与候选更慢
的轮数。

| 场景 | 上游 wall | 候选 wall | 比率 | 配对差 | RSS（up/cand kB 中位） | CPU s（up/cand） |
|---|---|---|---|---|---|---|
| create1 | 0.02 / 0.04 / 0.07 | 0.02 / 0.04 / 0.09 | 1.00 | +0.00（7/15） | 3496 / 4600 | 0.00 / 0.00 |
| create5 | 0.04 / 0.05 / 0.07 | 0.04 / 0.05 / 0.07 | 1.00 | +0.00（6/15） | 3472 / 4576 | 0.00 / 0.00 |
| detail | 0.33 / 0.49 / 0.55 | 0.20 / 0.27 / 0.28 | **0.55** | −0.22（0/15） | 3528 / 4656 | 0.50 / 0.27 |
| examine | 0.74 / 0.87 / 0.93 | 0.89 / 0.92 / 0.98 | 1.06 | +0.04（11/15） | 3528 / 4292 | 0.85 / 0.94 |
| assemble | 0.11 / 0.13 / 0.15 | 0.12 / 0.14 / 0.17 | 1.08 | +0.02（12/15） | 3368 / 4480 | 0.01 / 0.01 |
| reshtotal | 2.63 / 3.08 / 17.52 | 2.78 / 3.22 / 30.13 | 1.05 | +0.12（11/15） | 3524 / 4696 | 0.02 / 0.02 |
| rgrow | 0.06 / 0.09 / 0.18 | 0.09 / 0.13 / 0.77 | 1.44 | +0.01（10/15） | 3520 / 4636 | 0.01 / 0.01 |
| monitor | 0.18 / 0.20 / 0.22 | 0.10 / 0.13 / 0.14 | **0.65** | −0.07（0/15） | 3536 / 4584 | 0.20 / 0.13 |
| stop | 0.02 / 0.02 / 0.03 | 0.02 / 0.03 / 0.04 | 1.50 | +0.00（6/15） | 3400 / 4328 | 0.00 / 0.00 |
| zero | 0.02 / 0.04 / 0.08 | 0.02 / 0.03 / 0.05 | **0.75** | −0.01（4/15） | 3496 / 4216 | 0.00 / 0.00 |

单次成本（`per_op` 中位）：`--detail` 4.9ms → 2.7ms，`--examine` 8.7ms → 9.2ms，
`--monitor --oneshot` 4.0ms → 2.6ms。逐场景取中位后再跨场景求范围，峰值 RSS 上游
3216–3632 kB、候选 4124–4848 kB。

判定（按第 8 节第 11 条的三口径：配对差中位 + 候选更慢轮数 + 区间是否相交）：

- **真实优势只有 detail 与 monitor**：两侧 `[min,max]` 不相交、15 轮配对 0 次更慢、配对差
  −0.22s / −0.07s 远大于计时量子。`zero` 的 0.75 方向一致（配对差 −0.01s）但幅度只有 1 个量子。
- `stop`（1.50）与 `rgrow`（1.44）是量子放大：`stop` 的配对差中位是 +0.00s、候选更慢只有
  6/15 轮，0.02 → 0.03 就是两个量子；`rgrow` 配对差中位只有 +0.01s（10/15），中位比完整
  由候选第 6 轮的 0.77s 单点撑起（上游同轮 0.09s），两侧区间完全重叠（0.06–0.18 vs
  0.09–0.77），与 reshtotal 长尾同源。
- `reshtotal` 1.05、配对差 +0.12s、11/15 轮更慢，但两侧各有极端值（up 17.52 / ca 30.13），
  仍按“同一水位 + 内核长尾”读（第 8 节第 6 条）。
- **`examine` 是本轮唯一方向一致的变慢**：11/15 轮候选更慢、区间几乎不相交
  （0.74–0.93 vs 0.89–0.98）、配对差中位 +0.04s、单次 8.7ms → 9.2ms。这个幅度已经够得上
  “必须解释而不是念量子”，因此单独取证两轮（g141 / g142），结论如下。

#### examine 的归因：慢在装载阶段，不在读路径

**g141 先数 syscall**（`.state/vm-g141.sh`，前置阵列一律由上游 `mdadm.probe --create` 建立，
避免候选写出的超级块影响读侧；原始记录 `.state/g141-ref.txt` / `.state/g141-cand.txt`）。
单盘 `--examine` 的 `strace -c`：

| | 上游 | 候选 |
|---|---|---|
| syscall 总数 | 219 | **145** |
| `strace` 累计 syscall 时间 | 2.566 ms | 2.743 ms |
| 其中 `execve` | 1 次 / ≈0 ms（attach 前已完成） | 1 次 / **0.502 ms** |
| 其中 `mmap` | 18 次 / 0.357 ms | 26 次 / 0.528 ms |
| 400 条 `--examine` 墙钟（`date +%s%N`） | **897 ms**（2244 µs/条） | **980 ms**（2450 µs/条） |

同一脚本里对 4 台盘整轮的原始轨迹计数：上游 117 `ioctl` + 93 `lseek` + 69 `fstat` + 65 `read`
+ 40 `openat` + 27 `newfstatat`（轨迹 479 行）；候选 38 `statx` + 34 `read` + 31 `openat`
+ 31 `close` + 26 `mmap` + 7 `fstat` + 6 `pread64`（轨迹 210 行），**0 个 `ioctl`、0 个 `lseek`**
——超级块偏移按元数据版本算出后用绝对 `pread`，容量取 sysfs `size` 而不问内核。
所以候选的系统调用数只有上游的 66%，**慢的地方不在读路径**；精测的 980/897 = 1.09 与 bench
的 1.06 互相印证（同一负载、同机、不同轮次）。

**g142 量启动地板**（`.state/vm-g142.sh`，每条 300 次，`date +%s%N`；记录
`.state/g142-{ref,cand,fat}.txt`）：

| 命令 | 上游 | 候选（交付构件） | 候选（`lto="fat"` 试验件） |
|---|---|---|---|
| `/bin/true`（fork+exec 地板） | 1241 µs | 1234 µs | 1225 µs |
| `--version` 第 1 轮 | 1359 µs | 1979 µs | 2072 µs |
| `--version` 第 2 轮 | 1596 µs | 2084 µs | 2038 µs |
| 超出地板部分 | 118 / 355 µs | **745 / 850 µs** | 847 / 813 µs |

即候选比上游在 `main()` 之前多付 0.4–0.7 ms，而 examine 每次只比上游慢 0.21 ms ——
**读路径本身比上游快约 0.2–0.5 ms，被装载开销吃掉后才是净差 +0.2 ms**。这与峰值 RSS 同源
（逐场景中位的 RSS 差在 +0.7–1.1 MiB，跨场景范围为上游 3216–3632 kB / 候选 4124–4848 kB）：
候选二进制 2808512 B vs 上游 637144 B，且 `ldd` 多出 `libgcc_s`、`libm`、
`libdl`、`libpthread` 四枚共享库（上游是 `libudev` + `libcap`）。

**尝试并被测量推翻的优化**：`lto = "fat"`（`CARGO_TARGET_DIR=target-fat cargo build --release
-p raidman-cli --bin raidman-mdadm --config 'profile.release.lto="fat"'`）把二进制压到
2697048 B（−4.0%，md5 `ef42fea2…`），但 VM 上 g142 复跑得到 2072/2038 µs —— 与 thin 的
1979/2084 µs 落在同一噪声带，**启动地板没动，不入库**（`Cargo.toml` 保持
`lto = "thin"` + `codegen-units = 1`）。`panic = "abort"` 一并排除：它会改变退出码语义
（`--dump`/`--restore`、parity 的 134 断言路径），而收益未知。

与 §3.9 的读数差（examine 1.01 → 1.06、assemble 1.14 → 1.08、create5 0.86 → 1.00、
reshtotal 1.13 → 1.05、stop 1.00 → 1.50）全部在 10ms 量子的 1–3 步之内。`f53760cf…` →
`a19bee86…` 的功能增量（POLICY `auto=` 门、读侧 O_DIRECT、`--add` 标志映射、`--grow`
门序、真 `reopen_mddev`）只经过 examine 与 assemble 两个场景，其余按第 8 节第 6 条读作
“同一水位”；只有 examine 因方向一致被单独取证。

### 3.11 交付基线全量复测（`.state/bench-v23.csv`，最终构件 `7d8c3ac8…`，15 轮）

与 parity-v56（**575 案例 = 574 逐字节一致 + 1 KNOWN + 0 FAIL**）和 `.state/test-all-v7.log`
全量门禁共用同一对构件：`raidman-mdadm` md5 `7d8c3ac8b43e3c99e35fb0f1cf0ab30c`（sha256
`dc46aa3482f641f210f815f08a2e458933de2a9b1d01d353f9cce71b608b466c`），上游侧仍是
`/sbin/mdadm.probe`（md5 `3509e45a…`）。测量口径与 §3.10 完全相同：同机、同 loop、热缓存、
每场景 RUNS=15 的同轮交替 A/B，10 场景 × 15 轮 × 2 侧 = **300 个样本全部入表**，`rc!=0`
样本为 0、无丢弃。跑法：`.state/vm-bench-v23.sh`（scp 上传 → md5 回校 → `sudo -n` 交替执行
→ 拉回 CSV）→ `python3 .state/bench-v21-stat.py .state/bench-v23.csv`。

| 场景 | 上游 wall | 候选 wall | 比率 | 配对差 | RSS（up/cand kB 中位） | CPU s（up/cand） |
|---|---|---|---|---|---|---|
| create1 | 0.02 / 0.03 / 0.05 | 0.02 / 0.03 / 0.07 | 1.00 | +0.00（6/15） | 3496 / 4608 | 0.00 / 0.00 |
| create5 | 0.04 / 0.06 / 0.10 | 0.04 / 0.06 / 0.09 | 1.00 | +0.00（7/15） | 3496 / 4628 | 0.00 / 0.00 |
| detail | 0.42 / 0.49 / 0.53 | 0.22 / 0.27 / 0.29 | **0.55** | −0.24（0/15） | 3524 / 4540 | 0.49 / 0.27 |
| examine | 0.79 / 0.89 / 0.93 | 0.85 / 0.94 / 1.03 | 1.06 | +0.05（14/15） | 3524 / 4344 | 0.88 / 0.96 |
| assemble | 0.12 / 0.14 / 0.15 | 0.13 / 0.15 / 0.19 | 1.07 | +0.02（10/15） | 3392 / 4620 | 0.01 / 0.01 |
| reshtotal | 2.80 / 3.21 / 31.31 | 2.59 / 3.40 / 37.81 | 1.06 | +0.14（9/15） | 3540 / 4640 | 0.02 / 0.02 |
| rgrow | 0.06 / 0.08 / 0.11 | 0.08 / 0.11 / 0.15 | 1.38 | +0.03（12/15） | 3504 / 4624 | 0.01 / 0.01 |
| monitor | 0.17 / 0.20 / 0.22 | 0.11 / 0.13 / 0.14 | **0.65** | −0.07（0/15） | 3528 / 4532 | 0.20 / 0.13 |
| stop | 0.02 / 0.02 / 0.03 | 0.02 / 0.02 / 0.04 | 1.00 | +0.00（2/15） | 3388 / 4252 | 0.00 / 0.00 |
| zero | 0.02 / 0.03 / 0.38 | 0.02 / 0.03 / 0.07 | 1.00 | +0.00（3/15） | 3500 / 4204 | 0.00 / 0.00 |

单次成本（`per_op` 中位）：`--detail` 4.9ms → 2.7ms，`--examine` 8.9ms → 9.4ms，
`--monitor --oneshot` 4.0ms → 2.6ms。逐场景取中位后再跨场景求范围，峰值 RSS 上游
3276–3632 kB、候选 4152–4836 kB。

判定（第 8 节第 11 条的三口径）与跟 §3.10 的逐场景对照：

- **detail 0.55 / monitor 0.65 完全复现**：两轮都是 0/15 轮更慢、区间不相交、配对差
  −0.24s / −0.07s → 仍是唯一两项真实优势。
- **examine 仍是唯一方向一致的变慢，而且更干净**：14/15 轮更慢（上轮 11/15）、配对差
  +0.05s、单次 8.9 → 9.4ms。本轮没碰启动路径也没碰读路径（增量全在装配/详查的边角），
  所以沿用 §3.10 的 g141/g142 结论：读路径 syscall 少三分之一，慢在 `main()` 之前的
  0.4–0.7ms 装载地板，不新起结论。
- **上一版的 stop（1.50）与 zero（0.75）本轮都回到 1.00**：stop 候选更慢只有 2/15 轮、
  zero 的上游中位从 0.04 落到 0.03——两项都是 1 个计时量子的摆动，正好示范了为什么
  不能拿单轮中位比当回归证据（第 8 节第 11 条）。
- `create*` 1.00、`assemble` 1.07、`rgrow` 1.38、`reshtotal` 1.06 与 v22 同水位；reshtotal 两侧
  依旧各有极端值（up 31.31 / ca 37.81、配对差中位 +0.14s、9/15），按“同一水位 + 内核长尾”读。

本轮代码增量（reshape 批次，`docs/feature-audit.md` 第 24 节）只落在错误与边角路径上：读侧
多解析 6 列 reshape 字段、`--assemble` 失败路径补一次 `STOP_ARRAY` ioctl（`Assemble.c:1600-1601`）、
`--detail` 对未启动阵列改走 sysfs 回退、`--incremental` 的 reshape 拒绝门。正常成功路径的
系统调用数不变 → 表内没有任何场景出现超出量子的位移，这就是该判断的复现证据。

## 4. 分段归因：grow 调用本身有多少可压缩空间

`.state/vm-growfrag.sh`（RAID1 空闲阵列，各 20 次，毫秒精度）：

| 片段 | 命令 | 上游中位 | 候选中位 |
|---|---|---|---|
| A 非 reshape 的 grow | `--grow --array-size=max /dev/md101` | 3 ms | 4 ms |
| B 进程启动地板 | `--version` | 3 ms | 3 ms |
| C fork+exec 地板 | `/bin/true` | 2 ms | 2 ms |

结论：候选的普通 grow 路径与上游持平（±1 ms），rgrow 的差距 100% 来自 reshape 专有的
准备动作，与 CLI 解析无关。

**对本节 B 行的更正（bench-v22 轮补测）**：`ms()` 把单次耗时整除到**毫秒**，而真实的
启动地板差只有 0.4–0.7 ms，因此 “3 ms vs 3 ms” 是分桶截断的结果，不能读成“进程启动持平”。
µs 精度的 g142（见 §3.10）显示候选 `--version` 比上游多付 0.4–0.7 ms。这不推翻上面的结论：
rgrow 的差距量级是 20–30 ms，启动开销只占其中 ~2%；但“二进制体积无关”一句应当改为
“二进制体积只影响所有场景共同的固定偏置（约 +0.6 ms），不解释 reshape 场景的超额差值”。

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
| assemble（3 阵列 / 6 盘） | ~~0.01~~ → **1.08** | 旧轮的 13.92–13.95s 是 harness 残留节点让上游走 `wait_for()` 退避的伪差异，**已撤销“候选快 100×”的说法**（见第 8 节第 9 条与 3.8）；当前同前提下两侧同为 0.12–0.17s |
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

### 5.6 已落地：stripe cache 需求回到上游 LCM 入参

5.5 恢复了公式，但入参仍是错的。本轮根据 3.7 的 strace 定位：
`ensure_reshape_stripe_cache()` 拿到了内置 monitor 的 critical section（把同 data_disks 的
级别变化翻倍到盖住阵列 1/32），而不是上游 `update_cache_size()` 要的 `analyse_change()`
输出。对 RAID5(3)→RAID6(4) 512K chunk，两者分别是 16384 区块与 2048 区块，对应写入
1027 页与 513 页。

改动（`crates/core/src/native.rs`）：

- 新增 `reshape_lcm_backup_blocks(current_chunk, target_chunk, before_data, after_data)`，
  对齐 `Grow.c:1207 compute_backup_blocks()` 的 LCM；
- `reshape_backup_blocks()` 改为在它基础上做 monitor 自己的放大，行为不变；
- grow 调用点用 LCM 值算 stripe cache 需求；
- 单测 `stripe_cache_uses_upstream_lcm_not_monitor_backup_blocks` 同时钉住两组值
  （(1024,1024,2,2) → LCM 2048 / monitor 16384）。

验证：`cargo fmt --all -- --check` 干净，`cargo test --workspace` **138 passed / 0 failed**
（132 core + 6 server），全量 parity **parity-v14：151 案例 = 128 PASS + 23 KNOWN + 0 FAIL**，
其中 `grow-level` / `grow-same` 没有再现 5.5 的 ENOSPC；同轮 A/B 确认 `stripe_cache_size`
从 1027 页（10/10）变为 513 页（10/10，与上游一致）。构件 md5
`0cfe4e3e…` → `ffd4b89e1ef85794d15907db75f1f127`。

收益是**资源与上游语义对齐**而不是墙钟：内核侧每阵列少占一倍条带缓存，3.7 的
同轮 A/B 显示墙钟差在噪声内。与 5.5 合起来看，stripe cache 这条路径上“需求偏低”会
被内核以 ENOSPC 拒收，“需求偏高”则是永久浪费内存且拉长那一次 sysfs 写——两端都只能
按上游口径取中。

## 6. 结论

> 本节是 bench-v15 / bench-v16 轮次的结论，保留用于记录当时各项优化的成因判定；
> 交付基线的最新读数在 §3.11（bench-v23，15 轮），与 §3.10 的差异已在 §3.11 末尾逐场景归因。

最终构件：`raidman-mdadm` md5 `ffd4b89e1ef85794d15907db75f1f127`，本地 138 个单测全绿，
VM 全量 parity-v14 为 151 案例 = 128 PASS + 23 KNOWN + **0 FAIL**。

- 8 类场景里，候选在 7 类持平或更快（bench-v15 + bench-v16b：assemble **0.01**、
  detail **0.50**、monitor **0.63**、stop 0.67、create5 **0.71**、zero 1.00、create1 1.00）。
- 初测超阈值的三项已全部定位到成因（第 5 节）：examine 1.33 → **0.95**（样本噪声，系统
  调用总量只有上游 41%），reshtotal 1.74 → **1.12**，rgrow 13.75 →（只取同轮交替口径）
  **1.22–1.37**，`--wait` 空闲 207ms → **4ms**（与上游同中位，比率 1.00）。串行分组那一轮曾测到 1.13 与 1.39/1.45，
  按第 8 节第 6 条不作为判定依据。
- rgrow 的残留差值已逐项归因到 sysfs 写入：一次 `stripe_cache_size`（已修正为上游
  513 页，10/10 轮与上游一致）与 `suspend_lo/hi` 三连写（上游对 `backup_blocks == 0`
  走 `No restriping needed` 早退，不写）。后者是内置 monitor 的故意设计差异，本轮
  不改动（见 3.7 与 5.6）。
- 五项已落地优化：`wait_for_idle` 步进缩放、`--wait`/`--wait-clean` 空闲 fast path、
  `ensure_quiescent` 静默判据、`kernel_members` 槽位早停（1025 次 ioctl → 5 次）、
  stripe cache 需求回到上游 LCM 入参。
- 两项尝试被测量推翻并回退：下调 stripe cache 公式（parity-v8 两个 ENOSPC FAIL，5.5）
  与“上游 monitor 预热 sysfs”假设（MON_SETTLE=0 与 0.5 两轮均候选更慢，3.7）。
- 峰值内存候选比上游多 0.4–0.9 MB（detail 3.53→3.56、reshape 3.53→4.25 MB，静态 Rust
  二进制）；CPU 时间在纯元数据场景低于上游（detail 0.41s vs 0.21s，monitor 0.19s vs 0.11s）。

## 7. 复现

```bash
# 交付基线（当前构件，先看这三条）
bash .state/vm-bench-v23.sh                          # §3.11：10 场景 × 15 轮 × 2 侧，拉回 bench-v23.csv
python3 .state/bench-v21-stat.py .state/bench-v23.csv  # 中位/区间/同轮配对差汇总（脚本接受 CSV 路径）
bash .state/vm-parity.sh parity-v56                  # 全量 parity（本地驱动：清理 → 上传 → 跑 → 拉回）
bash .state/g141-run.sh                            # §3.10：examine 的 syscall 归因（两侧各跑一遍）
bash .state/g142-run.sh                            # §3.10：启动地板（可传额外二进制做 lto 对照）

# 历史轮次（结论已被 §3.11 取代，留存供归因对照）
bash .state/vm-bench-v22.sh                    # §3.10：构件 a19bee86，10 场景 × 15 轮
bash .state/vm-bench-v21.sh                    # §3.9：构件 f53760cf，10 场景 × 15 轮
bash .state/vm-parity-async.sh parity-v46      # 全量 parity（VM 上 detached 跑 + 本地轮询取件）
bash .state/vm-bench-v17.sh                    # §3.8：构件 b1b87a19，10 场景 × 5 轮
bash .state/vm-bench-v15.sh                    # 早期构件全量复测：10 场景 × 5 轮
bash .state/vm-final6.sh                       # parity-v14 + reshtotal/rgrow 单独复测（带样本数断言）
bash .state/vm-final5.sh                      # 三步串行：部署 + parity + rgrow 配对 + reshtotal
bash .state/vm-rgrow-pair.sh                  # rgrow 同轮两方配对精测（N=20）
bash .state/vm-rgrow-ab.sh                    # rgrow 同轮三方 A/B：up / fix / pre（第 3.7 节）
bash .state/vm-rgrow-perf.sh                   # perf stat + GNU time 定位
bash .state/vm-rgrow-sleep.sh                  # 只追 sleep 类系统调用（不能带 -f）
bash .state/vm-rgrow-final.sh                 # 历史一轮：rgrow 毫秒精测 + --wait 复测
bash .state/vm-final.sh                       # 历史一轮：rgrow 15 轮 + --wait + 全量 10 场景
bash .state/vm-rebench.sh                     # --wait + rgrow/reshtotal 复测
SCENES="create1 create5 detail examine assemble reshtotal rgrow monitor stop zero" \
    bash .state/vm-bench.sh                   # 完整版
bash .state/vm-wait.sh                        # --wait 空闲路径毫秒级对比（更早构件）
bash .state/vm-wait-v15.sh                    # 最终构件的 --wait 复测（含 loop 残留清理与样本数校验）
bash .state/vm-growfrag.sh                    # grow 分段归因
bash .state/vm-growfrag2.sh                   # grow 内 fsync/clone/ioctl 逐次耗时
bash .state/vm-growreg.sh                     # grow --add 的 ENOSPC 回归现场（第 5.5 节）
bash .state/vm-parity.sh parity-v14           # 全量 parity（报告拉到 .state/parity-v14*）
bash .state/vm-cleanup.sh                     # 残留镜像 / loop / md 阵列清理
python3 .state/bench-table.py .state/bench-v16b.csv  # 中位数汇总
```

## 8. 测量运维注意（真实踩过的坑）

1. **每轮必须自己收尾**。`vm-rgrow3.sh` 的 `setup()` 只删即将创建的那个目录，不回收上一轮的
   4×256M 镜像；`RUNS=25`（两侧共 50 轮）实测累积 35G 把 VM 的 `/` 撑到 100%，下一轮直接
   `mkdir: No space left on device`，且计时数据从此不可信。现在每轮计时后立刻
   `vm_stop_all_md; vm_detach_tmp_loops; rm -rf "$W/dev-$tag-$i"`，重测时 `/` 稳定在 18–20%。
2. **磁盘写满后不能只删目录就接着跑**。残留的 md 阵列与 loop 设备会占着镜像，`rm` 只能释放
   目录项；必须先 stop 再 detach，而 stop 需要 `/dev/mdN` 节点存在（VM 重启后节点会消失），
   所以 `vm-cleanup.sh` 先从 `/sys/block/*/dev` 补 `mknod` 再 `--stop`。
3. **`--stop` 可能永久卡在 D 态**。这是 5.5/parity 里已记录的 `PARITY-KERNEL-RESHAPE-LEAK`：
   VM 内核 `7.0.0-44-generic` 在 raid5/6 reshape 后停阵列会死锁（阵列呈
   `broken raid6 [4/1]`，`mdadm.probe --stop` 进 D）。软件层无法恢复（`timeout -s KILL` 也杀不了
   D 态），`reboot` 会卡在关机阶段：sshd 已停（22 端口拒接）但网络仍回 ping、vCPU 完全空闲，
   看起来像“启动了但连不上”。唯一解是 `virsh destroy` + `virsh start` 硬断电；代价是 `/tmp`
   里的候选二进制没了，需重新 scp（`vm-*.sh` 同理）。
4. **判定 reshape 类场景不能用 `/usr/bin/time`**。见 3.6 与 3.7：10ms 量子会把 70–130ms 的 grow
   报成 2.00，而 rc≠0 的首行污染会直接丢样本。两者都已固化到脚本里。
5. **悬空的 `/dev/mdNNN` 节点会让整个基准作废**。强杀任务或硬断电后，mdstat 已空但节点还在，
   下一次 `--create` 直接报 `device /dev/md105 exists but is not an md array` 退 1；表面上的症状
   是“30 个样本全变成 rc=1 / 3–6ms”。`vm_stop_all_md()` 现在会清掉 mdstat 里已不存在的节点，
   `.state/vm-final5.sh` 的 step 0 再兼做一次，并对前两个样本断言 `rc=0`。
6. **不同会话的 rgrow 比率不可直接比较**。`MON_SETTLE` 三轮分别给出 1.31 / 1.39 / 1.45，
   而同负载另一会话里上游中位在 77–84ms 之间摆动。只有**同轮内**交替（两方配对或
   三方 A/B）的同轮差值才能归因到代码改动；“修复前 vs 修复后”如果跨会话，必须当作无效。
7. **三类任务绝对不能并发**。`vm-bench.sh` 每轮都 `mdadm --stop --scan` + `losetup -D`，会把正在
   跑的 rgpair 阵列拆掉（实测：并行后两侧样本全变 rc=1）。parity / rgrow 精测 / reshtotal 必须
   串行，并且拉回数据后先数样本行数再用（`.state/vm-final6.sh` 里有 `期望 10` 的断言）。
8. **parity 的案例数会因竞态变小**。`incremental-stop` 依赖“等 `/sys/block/md124` 出现”的
   4s 轮询，参考侧超时就会整条对比消失（152 → 151 案例）而候选侧又能看到，形成只在
   一侧缺失的假差异。`scripts/mdadm-parity.sh` 已放宽到 10s。
9. **上一轮残留的块设备节点能把固定等待洗成“100× 优势”**（本节最贵的一个教训）。
   v13–v15 的 `assemble` 场景里上游稳定在 13.92–13.95s，当时记为“候选快 100×”并写进了
   README。v17 重测只有 0.13s vs 0.14s，于是用 `.state/vm-asm-probe.sh` 在同一套前置状态
   上只对 `/dev/mdNNN` 节点做变量：

   ```
   clean    wall=0.12s rc=0 arrays=3 timeout_lines=0
   stale    wall=13.92s rc=0 arrays=3 timeout_lines=3
   ```

   节点不存在时上游自己 `mknod`，0.12s 完事；节点存在但 devt 不匹配时，`util.c:1168` 的
   `wait_for()` 逐阵列退避 1+2+4+…+128+200×17 = 3.655s，再加 `Assemble.c:1929` 的
   `auto_assem`（至多 1.023s）→ 3 阵列 ≈ 14.0s，与实测吻合（stderr 里会伴 3 行
   `timeout waiting for /dev/md/1NN`）。旧轮次跑在“上一轮残留悬空节点”上（与第 5 条同一个
   残留，只是这次弄坏的是计时而不是建阵列），`vm_stop_all_md()` 加了悬空节点清理后分叉自然
   消失。**两个数字都是真测量，但量的是不同前提**；结论：基准表必须跟着 harness 版本走，
   一旦前置清理逻辑改动，所有历史比率都要重测，不能只追加新行。
10. **快照辅助函数的非零退出会静默抬走整轮套件**。parity-v46 首两次跑都只剩两行日志，
   ref 侧停在 `urules-twice`；第一反应是“长 ssh 连接被回收”，写了 detached 部署脚本绕，
   现象依旧。真因用 `bash -x` 才定位到：`snapshot_rules()` 最后一句是 `cat "$path"`，而被
   解析期忽略的第二个规则文件根本不会被 `creat`，`cat` 失败→函数非零返回→脚本顶部
   `set -e` 直接退出，`trap cleanup EXIT` 又静默删掉临时目录，所以连一行错误都没有。
   修法是快照类函数必须 `|| true`（`scripts/mdadm-parity.sh` 已带注释）。同时：跑 VM 全量
   parity 统一用 `.state/vm-parity-async.sh`，它在 VM 上 `nohup setsid … </dev/null &`，
   本地只轮询 `/tmp/parity-run.out` 尾部，并在启动前 `rm -rf ref candidate` 防陈旧文件污染。
11. **10ms 量子下不能拿中位比当回归证据**。bench-v21 把 RUNS 从 5 提到 15 后，rgrow 中位比
   1.38（0.08 → 0.11）、assemble 1.14，看上去像两处回归；但同轮配对差中位都是 +0.02s（1–2
   个计时量子）、两侧样本区间完全重叠（0.06–0.21 vs 0.07–0.23）。判定必须同时看三个量：
   配对差中位、`候选更慢的轮数 / 总轮数`、两侧 `[min,max]` 是否相交，缺一条就得不出结论。
12. **“syscall 更少”不等于“更快”，也不能拿它当反向结论**。bench-v22 的 examine 候选慢 6%，
   而 g141 数出来候选每次只用 145 个 syscall（上游 219）——两个事实共存，因为差额在
   `execve`/`mmap`（装载 2.8MB 二进制）而不是盘 I/O。该结论在 bench-v23 上重复：方
   向一致的变慢从 11/15 涨到 14/15、单次 8.9 → 9.4ms，而两轮之间没碰过读路径与启动
   路径——说明它是固定偏置而不是随机摆动。教训有两步：先按 syscall **种类**而不是
   总数分类（候选 0 `ioctl` / 0 `lseek`，读路径确实更轻），再用一条无盘命令（`--version`）
   量启动地板做减法；只跑其中一步都会得出方向相反的结论。另外这类亚毫秒差值必须用
   `date +%s%N` 且**不要整除到毫秒**——§4 的 B 行就是被 `/1000000` 截断成“持平”的。
