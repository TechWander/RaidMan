# RAIDman

**Native Linux software RAID management: a Rust core that drives the `md` kernel driver directly, an mdadm-compatible CLI, a JWT-protected REST API and a Vue 3 web console.**

**原生 Linux 软件 RAID 管理工具：Rust 直连 md 内核驱动（ioctl/sysfs）+ mdadm 兼容 CLI + JWT REST API + Vue 3 Web 控制台。**

🌐 **English** | [简体中文](README.zh-CN.md) — the Chinese document carries the full mdadm compatibility matrix.

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![CI](https://github.com/TechWander/RaidMan/actions/workflows/ci.yml/badge.svg)](https://github.com/TechWander/RaidMan/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](Cargo.toml)
[![Vue](https://img.shields.io/badge/vue-3.5-brightgreen.svg)](web/package.json)
[![Axum](https://img.shields.io/badge/axum-0.8-informational.svg)](crates/server/Cargo.toml)
[![Linux only](https://img.shields.io/badge/platform-Linux-lightgrey.svg)](#requirements)

---

## What this is

RAIDman is a Linux software RAID (md) management tool written in Rust and TypeScript. It covers the
day-to-day work of `mdadm` — create, assemble, manage members, grow, monitor, examine superblocks —
plus the things a CLI alone cannot give you: stable disk-slot identity, partition-based RAID,
health diagnostics, recovery/migration planning with a preview step, and a web console with an audit trail.

**RAIDman does not call `mdadm`.** The backend is a native implementation that:

- issues Linux md ioctls (`SET_ARRAY_INFO`, `ADD_NEW_DISK`, `RUN_ARRAY`, `GET_ARRAY_INFO`, `STOP_ARRAY`, …),
- reads and writes sysfs (`/sys/block/md*/md/*`, `/proc/mdstat`, `/sys/class/block`),
- parses, checksums and writes **0.90 and 1.x (1.0/1.1/1.2) md superblocks itself** (`crates/core/src/md_ioctl.rs`, `superblock.rs`, `native.rs`, `discovery.rs`).

The kernel still performs all RAID math, resync, recovery and reshape; nothing in userspace replaces the driver.
`raidman-mdadm` is the Rust-native compatibility front-end — a distinct binary name so it can never be confused
with (or shadow) the system `mdadm`. A `simulation` backend is also available for UI/API testing without root
and without touching real disks.

## Screenshots

The web console ships as a single-page app served by the same binary as the API. The UI text is currently
Chinese-only; the screenshots below were taken against the `simulation` backend, so no real disk was modified.

| Overview | Arrays |
|---|---|
| ![Dashboard](docs/images/dashboard.png) | ![Arrays](docs/images/arrays.png) |

| Array detail (degraded RAID1, recovery in progress) | Disk health (kernel state + SMART) |
|---|---|
| ![Array detail](docs/images/array-detail.png) | ![Disk health](docs/images/disks-health.png) |

| Diagnostics | Create array |
|---|---|
| ![Diagnostics](docs/images/diagnostics.png) | ![Create array](docs/images/create-array.png) |

## Features

**Backend**

- Native md driver control via ioctl + sysfs; **no `mdadm` binary, no shell-out, no wrapper**.
- Self-implemented superblock read/write for `0.90`, `1.0`, `1.1` and `1.2` (the three 1.x placement rules,
  super0 geometry, `--examine` field layout and checksums included).
- Live discovery of arrays and physical disks from `/proc/mdstat`, `/sys/block`, `/sys/class/block`:
  transport (nvme/ata/usb/scsi/virtio/mmc/xen/loop), rotational vs SSD, removable, mounted, already-a-member.
  Hot-plugged disks show up on the next request without restarting the service.
- `simulation` backend for rootless development and CI.

**mdadm-compatible CLI (`raidman-mdadm`)**

- `--create`, `--assemble`, `--build`, `--examine`, `--detail`, `--manage`, `--grow`, `--stop`, `--wait`,
  `--wait-clean`, `--action`, `--zero-superblock`, `--dump`, `--restore`, `--incremental`, `--query`,
  `--monitor`, `--auto-detect` and the rest of the `--misc` family (`--run`, `--readonly`, `--readwrite`).
- Event monitoring (`--monitor`) with the same event vocabulary as upstream (`Fail`, `RebuildStarted`,
  `Rebuild <n>%`, `DeviceDisappeared`, `SpareActive`, `MoveSpare`, `TestMessage`), delivered by mail through
  `/usr/sbin/sendmail -t`, by `--program`, or via syslog; shares `autorebuild.pid` with the distro service and
  migrates a spare out of a same-`spare-group` array into a degraded one (`Monitor.c:1167-1232`).
- `--udev-rules` regenerates the udev rule file from the `POLICY`/`PART-POLICY` lines of `mdadm.conf`,
  byte for byte as `policy.c:836-928`: reverse-file-order traversal (`policyline()` prepends), the
  `map_act() >= act_spare_same_slot` gate (unknown actions return `act_err` and pass), per-`path`
  de-duplication, forced `ENV{DEVTYPE}=="part"` for `PART-POLICY`, the 1022-byte `snprintf` truncation
  that also eats the newline, and the `.temp` + `creat(0644)` + `fsync` + `rename` write.
- `SYSFS` lines of `mdadm.conf` are parsed like `sysfs.c:1041-1101` (all six `sysfsline()` warnings
  verbatim, head-inserted rule and attribute lists) and consumed like `sysfs.c:989-1015` at the one
  reachable call site, `Assemble.c:1212` — after `RUN_ARRAY` and `reopen_mddev()`, before the
  "has been started" line. Upstream matches a rule `uuid=` with a bare `memcmp(int[4])` instead of
  `same_uuid(..., st->ss->swapuuid)`, so on little-endian the spelling that matches is the
  `/run/mdadm/map` `%08x` form for 1.x and the `--examine` form for 0.90; RAIDman reproduces that
  quirk rather than "fixing" it (see `docs/feature-audit.md` §32).
- Adding a disk to a **0.90** array (`--manage --add/--add-spare/--re-add`, `--incremental`) writes the
  member superblock through the same path as upstream: the template is re-read from the in-sync member
  with the lowest slot number (`Manage.c:742-766`, including its 60 KiB bitmap area, which
  `write_bitmap0(NoUpdate)` copies verbatim), `add_to_super0()` (`super0.c:839-866`) then rewrites only
  `disks[number]`, `this_disk` and `sb_csum` — disk counters and the event count are deliberately left
  alone for the kernel to raise — and `store_super0()` writes the whole 4096-byte block back as read, so
  the words RAIDman does not model (`gvalid_words`, `cp_events`, `recovery_cp`, the second half of each
  disk entry) survive the rewrite. Every management operation also freezes the array first like
  `Manage.c:1623-1628`/`1691-1695` and returns `sync_action` to `idle` on the way out only when it was
  the one that froze it (`sysfs.c:896-917`; see `docs/feature-audit.md` §33).
- mdadm-style exit codes: `2` for argument errors, `1` for runtime errors, `0–4` for `--detail --test` health.
- `--test` dry-run on create/build/assemble/manage/grow, matching upstream exit codes and output byte for
  byte (the first four exit `2`; `--manage --test` follows `Manage.c:1721-1729` and is not a dry run).

**Web console & REST API**

- Vue 3 + Pinia + vue-router SPA, served by the Axum server with an `index.html` fallback.
- JWT authentication (bcrypt-hashed admin password); every `/api/*` route except `/health` and login requires a Bearer token.
- Pages: overview, arrays, array detail (members, manage, grow, examine), disks & partitions, disk health,
  diagnostics, recovery, migration, slots, compatibility console and audit log.

**Operations beyond a CLI**

- **Stable slot identity**: WWN → serial → UUID → `/dev/disk/by-path` → device id, with bind / resolve /
  reconcile and path-change detection, so a disk that reappears as a different `/dev/sdX` is still the same slot.
- **Partition-based RAID**: plan GPT partitions across several disks (1 MiB alignment, Linux RAID type `0xFD00`),
  preview the plan, then apply it; uses `sfdisk + partprobe`, and falls back to `sgdisk + kpartx` when a loop
  device has `max_part=0`.
- **Diagnostics**: degraded arrays, faulty members, sync/reshape progress, inactive arrays, sync progress that
  stalls across separate CLI invocations (persisted sample, not just in-process state), plus per-disk health
  (always kernel state and md `bad-blocks`; SMART attributes when the system has `smartctl`).
- **Sync-rate trend**: resync/recovery/reshape speed is sampled on every query into a bounded history, so a
  rebuild that is *slowing down* is reported (`SYNC_SPEED_TREND`) long before it counts as stalled.
- **Inspection report**: `raidman report` / `GET /api/report` aggregates every array and disk into one
  archive-friendly snapshot, with `--output FILE` and `--fail-on-critical` for cron and change windows.
- **Actionable errors**: on the `raidman` CLI a failing command prints a follow-up `raidman: 提示：…` line
  naming the next command to run; suppressed under `--quiet`/`--json` and never printed by `raidman-mdadm`,
  whose output must stay byte-identical to upstream.
- **Recovery planning**: assemble, rebuild onto a healthy replacement disk, consistency check — preview first,
  execute second. Refuses to invent a recovery plan for a degraded RAID0/linear.
- **Online migration / reshape**: RAID4↔RAID5, RAID5→RAID6 and RAID4/5/6 shape changes, with a mandatory
  metadata checkpoint plus an upstream-compatible `md_backup_data` critical-section backup file.
- **`--array-size`, `--detail --brief` / `--examine --brief` config lines, `--assemble --scan --no-degraded`,
  write-mostly/failfast members, internal and file-based write-intent bitmaps (`--bitmap=internal`,
  `--bitmap=<path>`, `--bitmap-chunk`, `--delay`, `--write-behind`)**, and other targeted options.

## Quick start

### Requirements

- Linux with the `md_mod` kernel module (all RAID personalities you intend to use).
- Rust stable (workspace declares `rust-version = "1.85"`); dependency versions are pinned in `Cargo.lock`.
- Node.js ≥ 22.12 and npm for the web console (`web/package-lock.json` pins dependencies).
- `sfdisk` + `partprobe` for partition work (`sgdisk` + `kpartx` are used automatically when needed);
  optional `wipefs`, `mkfs.ext4|xfs|btrfs`, and `smartmontools` for SMART health.
- **`mdadm` is not required.**

### Try it in 30 seconds (no root, no disks touched)

```bash
git clone https://github.com/TechWander/RaidMan.git
cd RaidMan
./scripts/dev.sh
```

Then open <http://127.0.0.1:8787> and log in with `admin` / `raidman-development-password`.

Or manually:

```bash
cargo build --workspace --release
npm --prefix web ci && npm --prefix web run build

RAIDMAN_BACKEND=simulation \
RAIDMAN_STATE_FILE=/tmp/raidman-state.json \
RAIDMAN_ADMIN_PASSWORD=raidman-development-password \
RAIDMAN_JWT_SECRET=raidman-development-jwt-secret-change-me \
RAIDMAN_BIND=127.0.0.1:8787 \
RAIDMAN_WEB_ROOT=web/dist \
./target/release/raidman serve
```

The simulation backend keeps its state in `RAIDMAN_STATE_FILE`; delete the file to reset the demo.

### Install on a real host

```bash
sudo ./scripts/install.sh                 # builds release binaries + web, then installs
sudo INSTALL_SYSTEMD=1 ./scripts/install.sh
sudoedit /etc/raidman/raidman.env         # set admin password (>=12) and JWT secret (>=32 chars)
sudo systemctl enable --now raidman
```

Default layout: `/usr/local/bin/raidman`, `/usr/local/bin/raidman-mdadm`, `/usr/local/lib/raidman/web/`,
`/etc/raidman/raidman.env` (0700 dir), `/var/lib/raidman/`. Override with `PREFIX`, `CONFIG_DIR`, `STATE_DIR`,
`SKIP_BUILD=1`. The installer never creates, overwrites or symlinks `/usr/local/bin/mdadm`.

### Prebuilt Linux packages

`v0.1` ships four Linux tarballs, built by `scripts/build-release.sh` on Ubuntu 26.04 (glibc 2.43). The
`*-gnu` binaries require glibc ≥ 2.39 at runtime — that is the highest symbol version they reference
(`GLIBC_2.39`, from `pidfd_spawnp`/`pidfd_getpid`), not the build host's version:

| Package | Rust target | Note |
|---|---|---|
| `raidman-v0.1-linux-x86_64-gnu.tar.gz` | `x86_64-unknown-linux-gnu` | carries the exact binary the parity-v70 run certified, byte-identical |
| `raidman-v0.1-linux-x86_64-musl.tar.gz` | `x86_64-unknown-linux-musl` | statically linked; use it when the host glibc is older than 2.39 |
| `raidman-v0.1-linux-aarch64-gnu.tar.gz` | `aarch64-unknown-linux-gnu` | cross-compiled, compile-verified only |
| `raidman-v0.1-linux-armv7-gnueabihf.tar.gz` | `armv7-unknown-linux-gnueabihf` | cross-compiled, compile-verified only |

Each package holds `bin/raidman`, `bin/raidman-mdadm` and `lib/raidman/web/`, i.e. the same paths
`deploy/raidman.service` expects under `/usr/local`:

```bash
sudo tar -xzf raidman-v0.1-linux-x86_64-gnu.tar.gz -C /usr/local --strip-components=1
```

GitHub publishes them as assets of [release `v0.1`](https://github.com/TechWander/RaidMan/releases/tag/v0.1)
alongside `SHA256SUMS`/`MD5SUMS`; the Gitee mirror keeps them in the repository under
[`release/`](release/). Artifact identity, the verification coverage per target and the known limits are in
[docs/release-notes/v0.1.md](docs/release-notes/v0.1.md).

Publishing is a CI job, not a laptop step: [`.github/workflows/release.yml`](.github/workflows/release.yml)
runs on a `v*` tag (or a manual run), cross-builds all four targets on a clean runner — unit tests and both
CLI contract suites on the two x86_64 ones, a `readelf` machine assertion on every package — and then
attaches the archives committed under `release/` to the GitHub release using the built-in `GITHUB_TOKEN`.

## Architecture

```text
.
├── Cargo.toml                 # workspace: core / cli / server
├── crates/
│   ├── core/                  # md ioctl + sysfs backend, 0.90/1.x superblocks, CLI parser,
│   │                          # discovery, slot identity, diagnostics, health,
│   │                          # recovery/migration planning, partition planning
│   ├── server/                # Axum REST API, JWT auth, audit log, static SPA hosting
│   └── cli/
│       └── src/bin/
│           ├── mdadm.rs       # -> raidman-mdadm (native compatibility front-end)
│           └── raidman.rs     # -> raidman (advanced CLI + `serve`)
├── web/                       # Vue 3 + TypeScript + Vite SPA
├── scripts/                   # dev, install, test-all, cli-compat, cli-hints, e2e-api,
│                              # integration-test, mdadm-parity, vm-test, build-release
├── release/                   # v0.1 prebuilt Linux tarballs + SHA256SUMS/MD5SUMS
├── deploy/                    # raidman.service, raidman.env.example, nginx.conf.example
└── docs/                      # feature audit, performance comparison, release notes, screenshots
```

Request path: `web/ (Vue SPA) → raidman-server (axum, JWT) → raidman-core → /sys + ioctl(/dev/md*)`, and
`raidman-mdadm → raidman-core` for the CLI. Both entry points share exactly the same core, which is why the
web console and the CLI always agree.

## CLI usage

```bash
# create a RAID1 and start it
sudo ./target/release/raidman-mdadm --create /dev/md0 \
  --level raid1 --raid-devices 2 --metadata 1.2 --run /dev/sdb /dev/sdc

sudo ./target/release/raidman-mdadm --detail /dev/md0
sudo ./target/release/raidman-mdadm --examine /dev/sdb
sudo ./target/release/raidman-mdadm --assemble /dev/md0 --run /dev/sdb /dev/sdc
sudo ./target/release/raidman-mdadm --manage /dev/md0 --fail /dev/sdc
sudo ./target/release/raidman-mdadm --manage /dev/md0 --add /dev/sdd
sudo ./target/release/raidman-mdadm --grow /dev/md0 --level raid6 --raid-devices 4 \
  --add /dev/sde --backup-file /root/md0-checkpoint
sudo ./target/release/raidman-mdadm --wait /dev/md0
sudo ./target/release/raidman-mdadm --monitor --oneshot --mail ops@example.com /dev/md0
sudo ./target/release/raidman-mdadm --monitor --daemonise --pid-file /run/raidman-monitor.pid /dev/md0
```

Real output of `--detail` on a degraded RAID1 (loop-backed test array):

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

```console
$ sudo raidman-mdadm --detail --scan
ARRAY /dev/md127 metadata=1.2 UUID=50885b49:57937458:5309d919:3851edf0
```

### Advanced CLI (`raidman`)

```bash
# discover arrays, physical disks and partitions (JSON)
sudo ./target/release/raidman --json discover

# slot identity: bind, reconcile after hot-swap, resolve a slot to a current path
sudo ./target/release/raidman --json slots bind --selector /dev/sdb --slot A1
sudo ./target/release/raidman --json slots reconcile
sudo ./target/release/raidman --json slots resolve --selector A1

# diagnostics and disk health patrol
sudo ./target/release/raidman --json diagnose /dev/md0
sudo ./target/release/raidman health

# one-shot inspection report for every array and disk (JSON snapshot, cron-friendly exit code)
sudo ./target/release/raidman report --output /var/backups/raidman-report.json
sudo ./target/release/raidman report --fail-on-critical

# recovery: plan first, then re-run with --execute
sudo ./target/release/raidman --json recover --array /dev/md0 --replacement /dev/sdd
sudo ./target/release/raidman recover --array /dev/md0 --replacement /dev/sdd --execute

# online migration: plan first, then re-run with --execute
sudo ./target/release/raidman --json migrate --array /dev/md0 \
  --target-level raid6 --add-disk /dev/sde --backup-file /root/md0-checkpoint
sudo ./target/release/raidman migrate --array /dev/md0 \
  --target-level raid6 --add-disk /dev/sde --backup-file /root/md0-checkpoint --execute

# partition-based RAID: plan, then apply (destructive, needs explicit confirmation)
sudo ./target/release/raidman --json partitions plan partitions.json
sudo ./target/release/raidman partitions apply partitions.json \
  --confirm-destructive --wipe-signatures

# pass raw mdadm-style arguments through the same native parser
sudo ./target/release/raidman compat --detail /dev/md0
```

Health patrol output (SMART collector absent → the tool says so instead of reporting "healthy"):

```console
$ sudo raidman health
/dev/sda  scsi  状态=Info  SMART=no-collector  温度=-  通电=-h  重映射=-  待映射=-  坏块=0
  证据：kernel_state=running、collector=none（未安装 smartmontools，仅内核信号）
```

A failed command also prints the next command to run. The hint text is the project's own and never appears on
`raidman-mdadm`, under `--quiet`, or under `--json`:

```console
$ raidman diagnose md-not-here
raidman: 未找到资源: 未找到阵列: md-not-here
raidman: 提示：先用 `raidman list` 或 /proc/mdstat 确认选择器；超级块在位但未装配时用 `raidman recover` 生成装配计划
```

## REST API

All protected endpoints require `Authorization: Bearer <access_token>`.

```bash
TOKEN=$(curl -sS http://127.0.0.1:8787/api/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"your-password"}' \
  | python3 -c 'import sys,json;print(json.load(sys.stdin)["access_token"])')

curl -sS http://127.0.0.1:8787/api/arrays -H "Authorization: Bearer $TOKEN"
```

| Method | Path | Auth | Purpose |
|---|---|:---:|---|
| GET | `/health` | no | liveness probe |
| POST | `/api/auth/login` | no | obtain JWT |
| GET | `/api/auth/me` | yes | current user |
| POST | `/api/auth/logout` | yes | audit the logout, drop the client token |
| GET | `/api/capabilities` | yes | backend kind and supported features |
| GET | `/api/arrays` | yes | list active arrays |
| GET | `/api/arrays/{name}` | yes | array detail |
| GET | `/api/arrays/{name}/diagnostics` | yes | per-array diagnostics |
| GET | `/api/diagnostics` | yes | fleet-wide diagnostics |
| GET | `/api/report` | yes | one-shot inspection report: arrays + disks + findings, machine-readable |
| GET | `/api/disks` | yes | disks and partitions with transport/media/mount/member flags |
| GET | `/api/disks/health` | yes | disk health (kernel + md bad-blocks + optional SMART); `?refresh=1` bypasses the 120 s cache |
| POST | `/api/arrays/create` | yes | create array |
| POST | `/api/arrays/assemble` | yes | assemble array |
| POST | `/api/arrays/build` | yes | build array without metadata |
| GET | `/api/arrays/{name}/examine?device=/dev/sda` | yes | inspect a member superblock |
| POST | `/api/arrays/{name}/stop` | yes | stop array |
| POST | `/api/arrays/{name}/manage` | yes | add / remove / fail / replace / re-add / readonly / readwrite |
| POST | `/api/arrays/{name}/grow` | yes | size, level, devices, chunk/layout, checkpoint |
| POST | `/api/mdadm/execute` | yes | raw mdadm-style argv through the native parser |
| GET | `/api/slots` | yes | slot reconciliation report |
| POST | `/api/slots/reconcile` | yes | persist refreshed slot paths |
| POST | `/api/slots/bind` | yes | bind a slot to a disk |
| GET | `/api/slots/resolve?selector=A1` | yes | resolve a slot to its current device |
| POST | `/api/partitions/plan` | yes | partition plan (non-destructive) |
| POST | `/api/partitions/apply` | yes | apply plan (requires `confirm_destructive: true`) |
| POST | `/api/recovery/plan` | yes | recovery plan |
| POST | `/api/recovery/execute` | yes | server recomputes and executes the plan |
| POST | `/api/migrations/plan` | yes | migration plan |
| POST | `/api/migrations/execute` | yes | server recomputes and executes the plan |
| GET | `/api/audit` | yes | in-memory audit log |

Error responses are uniform:

```json
{"error": {"code": "VALIDATION", "message": "…"}}
```

Status mapping: `400` bad argument, `403` insufficient permission, `404` device not found,
`409` array already active, `422` not a block device / invalid superblock / unsupported capability.
Request and response types live in `crates/server/src/api.rs` and `web/src/api/types.ts`.

### Environment variables

| Variable | Default | Meaning |
|---|---|---|
| `RAIDMAN_BACKEND` | `system` | `system` (native md) or `simulation` / `sim` / `mock` |
| `RAIDMAN_STATE_FILE` | – | simulation state file; in-memory when unset |
| `RAIDMAN_SLOT_REGISTRY` | `/var/lib/raidman/slots.json` | slot identity registry |
| `RAIDMAN_SYNC_WATCHDOG_STATE` | `/var/lib/raidman/sync-watchdog.json` | persisted sync-stall samples; falls back to `/tmp/raidman-sync-watchdog-<uid>.json` when that directory is not writable |
| `RAIDMAN_SYNC_SPEED_STATE` | `/var/lib/raidman/sync-speed.json` | persisted sync-rate history behind `SYNC_SPEED_TREND`; same `/tmp` fallback rule |
| `RAIDMAN_BIND` | `127.0.0.1:8787` | REST/Web listen address |
| `RAIDMAN_WEB_ROOT` | `web/dist` | built SPA directory |
| `RAIDMAN_ADMIN_USER` | `admin` | administrator name |
| `RAIDMAN_ADMIN_PASSWORD` | required | at least 12 characters |
| `RAIDMAN_JWT_SECRET` | random per start | set explicitly in production, at least 32 characters |
| `RAIDMAN_CORS_ORIGIN` | `http://localhost:5173,http://127.0.0.1:5173` | comma-separated allow list |
| `RAIDMAN_BCRYPT_COST` | `12` | bcrypt cost, clamped to 4–16 |
| `RAIDMAN_SMARTCTL` | autodetected | path of the SMART collector (the file must be named `smartctl`) |
| `RAIDMAN_INCLUDE_LOOP_DEVICES` | unset | test-only: let loop devices into disk discovery (production filters them out) |

There is no variable that points at an external `mdadm`; legacy `RAIDMAN_MDADM*` names are not read, and the
compatibility tests deliberately set them to invalid paths to prove the point.

## Development

```bash
cargo fmt --all -- --check
cargo test --workspace --all-targets      # 350 unit tests (344 core + 6 server)
cargo build --workspace --release

npm --prefix web ci
npm --prefix web run typecheck            # tsc --noEmit (vue-tsc is not used)
npm --prefix web test                     # 19 vitest tests
npm --prefix web run build

./scripts/test-all.sh                     # everything above, plus CLI contract + API E2E
```

Individual suites:

```bash
./scripts/cli-compat.sh                   # 239 mdadm-style contract cases
./scripts/cli-hints.sh                    # 4 error-hint contract cases (advanced CLI only)
SKIP_BUILD=1 ./scripts/e2e-api.sh         # 45 API checks against an isolated simulation backend
sudo env RAIDMAN_ALLOW_DESTRUCTIVE=1 ./scripts/integration-test.sh   # real loop devices
sudo ./scripts/mdadm-parity.sh            # side-by-side comparison with upstream mdadm
./scripts/vm-test.sh                      # sync source to a test VM and run the full suite
./scripts/build-release.sh v0.1           # cross-build the four Linux release tarballs into release/
```

`integration-test.sh` and `mdadm-parity.sh` create and destroy loop devices and md arrays: run them **only
inside an isolated VM**. `mdadm-parity.sh` is the only script that needs upstream `mdadm` installed, purely as
a comparison reference.

## Compatibility with mdadm

The reference baseline is upstream `mdadm - v4.3` (Ubuntu `4.3-1ubuntu2.1`). `scripts/mdadm-parity.sh` runs
both implementations against the same loop devices and compares exit codes, stdout/stderr, sysfs state,
settled superblock fields (0.90 and 1.x) and cross-implementation `--examine` results.

Latest recorded full run (parity-v70, 820 cases): **820 byte-for-byte / semantically identical, 0
failures, 0 unclassified format diffs, 0 known-boundary hits**. v70 is the run where the whole 0.90
`--grow` family entered the suite for the first time: 752 → 820 because 17 families × 4 rows each
(`grep`-verified name diff v69/v70: 68 added, 0 removed) — see [docs/feature-audit.md §38.12](docs/feature-audit.md).
The run before it, parity-v69 (752 cases), was the first with **all** cases green; its single
predecessor FAIL was parity-v68's `grow-shrink-nobk-r5` (752 cases, 1 FAIL), differing only in the device name inside
`Cannot set new_offset for …`. That difference was traced on VM evidence g195/g196 (§35.10) to the
`sra->devs` readdir order (`sysfs.c:284-350`) and `map_dev(major,minor,0)` full name (`mdadm.h:867-870`)
— both candidate-invented details — and fixed in the binary used for v69. parity-v67 (747 cases, +42) had already retired the last live marker: the
no-backup shrink family (`grow-shrink-nobk*`, §35) and the external-metadata rejection family (`ext-*`, 30
— §36) entered there and `PARITY-GROW-SHRINK` was deleted with it; v68 (+5, the `grow-shrink-nobk-r5`
family) is the run where `grow-shrink-nobk` went FAIL → PASS once the `set_new_data_offset()` fast path
landed (§35.9). Earlier, parity-v63 → v64 added the `mdadm.conf` `SYSFS` family (`sysfs-*`, 11 — §32) and parity-v66
turned the two 0.90 add-disk cases (`inodom-90`, `manage-add090`) from `PARITY-MANAGE-090` into ordinary
assertions: both now also compare the on-disk 0.90 superblock field by field through a new `save_super0()`
helper that reads the tail reservation with `O_DIRECT` (§33). The suite grew
from 151 cases at parity-v14 by adding the bitmap chain (internal and file-based), `0.90`/`1.0`/`1.1`
metadata, named arrays (`/dev/md/<name>` + `/run/mdadm/map`), `--dump`/`--restore`, the config-file warning
family, the parse-time syntax gates, the create-time filesystem/partition-table checks, the whole
`--incremental` chain (`Incremental.c:49-644`, 25+ cases) and the POLICY-line → `--udev-rules` generator
(`policy.c:479-928`). Since then (parity-v46 → v51 → v56 → v59 → v60 → v61 → v62 → v64 → v67 → v68 → v69 → v70, 414 → 551 → 575 → 623 → 671 → 673 →
691 → 705 → 747 → 752 → 820 cases without dropping one) the
suite picked up the POLICY `auto=` consumer gate (`incpol-*`/`scanpol-*`, 24), the checksum-agnostic
superblock read side (`csum*`, 33), the `--force` assembly semantics (`force-*`, 30), the `--grow` gate order
with the RAID1 shortcut and linear `--add` (`grow*`, 61 — family sizes here count the `.state`/`.super`
snapshot rows of each scenario, so they are not additive), the `--stop` busy cases (`stopbusy-*`, 8), the
event-margin messages (`marg-*`, 4), the `--add` bitmap-area copy (`addbm-*`, 3), the crafted
in-flight-reshape family (`res-*`/`incres-*`, 24), the cluster-md bitmap family (`clu-*`/`clu090-*`, 20 —
`write_bitmap1`/`write_bitmap0`/`is_bitmap_dirty`/`UOPT_NO_BITMAP` branches, see
[docs/feature-audit.md §28](docs/feature-audit.md#28-cluster-md-bitmap)) and the floating-spare domain
gate (`flo-*`, 9), the `--prefer` display-name chain (`prefer-*`, 6 — `map_dev_preferred`,
`lib.c:276`, docs/feature-audit.md §29) and the MANAGE `--re-add --update=devicesize/bbl/no-bbl/force-no-bbl`
family (`readd-*`, 42 — `super1.c:1366-1427`/`1484-1495`, §29), and the `--update=byteorder` argv-order
dependency (`assemble-byteorder-*`, 2 — `mdadm.c:757` reads `c.metadata` inside `case 'U'`, §30.1) plus the
`--assemble --scan` gate order (§30.2); parity-v62 widens the MISC/MONITOR/BUILD/CREATE coverage swept in
§31 — the `--examine --brief <non-block>` EINVAL gate (`brief-examine-zero/null/proc/scan-zero`, 4 —
`Examine.c:64` opens through `dev_open(O_DIRECT)` regardless of `--brief`, `cli-compat` locks three of
the four), the `--monitor --increment` range gate (`monitor-increment-*`, 4 — `mdadm.c:1573-1582`
sscanf+range, candidate now flags `abc`/`-1` as invalid too), the monitor startup banner under
`-v`/`-q` (`monitor-banner-verbose/quiet/program`, 3 — Ubuntu `Monitor.c` prints `Monitor is started
with delay Ns` + `email address …` (+ `program …` when set) before `--daemonise` detaches fd 2), the
duplicate-option ignored warnings (`monitor-repeat-program/mail/delay/pidfile`, 4 — `mdadm.c` case
p/m/d/i only keeps the first value and pr_err’s `only specify … <new> ignored.` on the rest), the
`--build --verbose` size-line suppression (`build-verbose`, 1 — `Build.c` does not reuse Create.c:912
`pr_err`), and a KNOWN boundary that deliberately does not replicate the upstream segfault on
`--incremental --run --scan` (`inc-run-scan-known`, 1 — upstream v4.3 SIGSEGVs at rc 139 on this path,
candidate keeps rc 0 and stays silent, see §5 `PARITY-UPSTREAM-CRASH`). parity-v64 added the
`mdadm.conf` `SYSFS`-line family (`sysfs-*`, 11 — `sysfs.c:1041-1101` parsing plus the single reachable
consumer at `Assemble.c:1212`, §32), and parity-v66 gave the two 0.90 add-disk cases a `wait_idle` +
`-idle` sysfs snapshot on top of the `save_super0()` dump (§33). Since parity-v40 the comparator no
longer folds the bare program name at the start of a line, so the compile-time `Name[] = "mdadm"` prefix
(`mdadm.c:41`) is compared literally; the `PARITY-FORMAT` bucket also stopped passing unregistered cases.
Cases whose immediate sysfs member snapshot can catch the kernel's asynchronous `blocked` window
(`inspect-fail`, `manage-fail`, `quiet-manage-fail`) are judged on a snapshot taken after `sync_action`
returns to `idle`; the immediate one is kept as diagnostics only.
The exhaustive per-mode and per-option matrix, the marker definitions and the verification logs are
maintained in [README.zh-CN.md](README.zh-CN.md#已知边界与-mdadm-兼容矩阵) and
[docs/feature-audit.md](docs/feature-audit.md). The matrix has 59 rows (18 operation modes, 22 key
options and 19 further options/declared gaps — some rows group several spellings); at the
`parity-v70` baseline they break down as **30 implemented / 27 implemented with limits /
1 partial / 1 not applicable**, i.e. **no row is left unimplemented**, and §5 of
[docs/feature-audit.md](docs/feature-audit.md) has no open item either.

### Release notes and version history

[docs/release-notes/parity-v70.md](docs/release-notes/parity-v70.md) is the release record for the
current baseline (tag `parity-v70`, annotated, placed on the docs commit that carries these notes —
itself a child of the code baseline `e5d9bd1`; the repository's first tag): artifact md5/size, the gate
table, the per-item evidence for what closed since parity-v69, the four shapes that stay outside the
guarantee by decision, and the full baseline history. Case counts come from the per-line tally of each
run report (`PASS   `/`FAIL   `/`KNOWN`):

| Baseline | Cases | FAIL | KNOWN | What is documented about the run |
|---|---|---|---|---|
| v14 | 151 | 0 | 23 | earliest baseline whose report is still recomputable |
| v26 | 298 | 0 | 8 | — |
| v41 | 383 | 0 | 2 | — |
| v46 | 414 | 0 | 1 | — |
| v56 | 575 | 0 | 1 | — |
| v62 | 691 | 0 | 3 | — |
| v64 | 705 | 0 | 3 | `mdadm.conf` `SYSFS` family (`sysfs-*`, 11 — §32) |
| v66 | 705 | 0 | 1 | 0.90 add-disk write side became an ordinary assertion (§33) |
| v67 | 747 | 1 | 0 | no-backup shrink family + `ext-*` (30 — §35/§36), `PARITY-GROW-SHRINK` retired |
| v69 | 752 | 0 | 0 | first fully green run (readdir order + `map_dev` full name, §35.10) |
| **v70** | **820** | **0** | **0** | **the seventeen 0.90 grow families (68 rows) entered the suite (§38.12)** |

No case was ever dropped or downgraded: the suite only grew, from 151 to 820. The families added
between v14 and v46 — the bitmap chain, `0.90`/`1.0`/`1.1` metadata, named arrays,
`--dump`/`--restore`, the config-file warning family, the parse-time syntax gates, the create-time
disk checks, the whole `--incremental` chain and the POLICY-line → `--udev-rules` generator — are
logged as the delta of that stretch rather than per round; single-round attribution is only reliable
from §32 onwards.

Separately from that compatibility-baseline history,
[docs/release-notes/v0.1.md](docs/release-notes/v0.1.md) records the first *packaged* release: tag
`v0.1`, the four archives under `release/` with their md5/sha256, the verification coverage per target
(x86_64-gnu and x86_64-musl ran the unit tests and both CLI contract suites; the two ARM builds are
compile-verified only) and the two cross-compilation portability fixes that surfaced while building them.

Known boundary markers accepted by the parity script:

| Marker | Meaning |
|---|---|
| `PARITY-KERNEL-RESHAPE-LEAK` | name used in the stress/perf records for a kernel md/raid5 reshape deadlock that upstream mdadm reproduces identically; not an implementation difference and not scored per case |
| `PARITY-UPSTREAM-BUG` | registered for `query-inactive`, but no parity-v66 case hits it: with the current harness reset the node is gone after `--stop`, so both sides print `cannot open /dev/md124: No such file or directory` and the case is byte-identical. The upstream crash it documents is real and still not replicated — on a node that exists while the array has no level, upstream `--query` reaches `map_num_s()` with `UnSet` and dies on `assert(ret)` at `maps.c:213` (exit 134, seen in parity-v41), whereas the candidate prints `does not appear to be active.` and exits 1 |
| `PARITY-UPSTREAM-CRASH` | registered for `inc-run-scan-known`: upstream mdadm 4.3 segfaults on `--incremental --run --scan` (exit 139, seen at `Incremental-Asssemble.c` rebuild-assume-clean path where `mdstat` is dereferenced uninitialised, VM g178 evidence in `.state/g178-verify-1.txt`). The candidate prints nothing and exits 0, deliberately not replicating the crash; parity asserts the divergence stays a KNOWN boundary rather than chasing it |
| `PARITY-FORMAT`, `PARITY-MISC`, `PARITY-TEST-EXTENSION` | still classified by the script, but no parity-v66 case hits them: help and prompt text is transcribed verbatim (`crates/core/src/help.rs`), the `--misc` family and the `--test` exit codes match upstream. Unregistered format diffs now fail the run instead of being silently accepted |

### End-to-end performance against upstream

Same VM, same loop devices, warm cache, alternating A/B, **15 rounds** per scenario, median of wall clock.
The delivery binaries (latest: `raidman-mdadm` md5 `dacb5936…`, i.e. the §35.10 readdir-order and
`map_dev()` fixes plus the grow size-section / same-value geometry branches of §38.9–§38.10; g240 verified,
parity-v70 = **820 cases / 820 byte-identical / 0 known boundary /
0 fail**; the parity-v69 binary was md5 `7b5ca17d…`; prior parity-v67 baseline `e9648e9f…`) back
the full parity run and `scripts/test-all.sh`; the bench-v23
medians below were sampled on the earlier baseline binary `04ebdad3…` (parity-v59) and carry over, since
v60 only adds `--prefer` (default-off) plus the re-add paths, v61 only tweaks two parse-time gates
(`case 'U'` metadata-argv ordering and the `--assemble --scan` super-user/scan gate order), v62
only touches the examine-brief open-error branch, the monitor range gate / banner / duplicate-option
warnings, and the `--build --verbose` size-line suppression, and v63–v68 only reach `SYSFS` config
handling, the **0.90** branch of the manage write side, and the `--grow` reshape shrink fast path
(`set_new_data_offset()`, `Grow.c:2478-2694`) plus two readdir-order/map_dev display-name fixes — none
of which sit on these 10 hot
scenarios; all 300 samples (10 scenarios × 15 rounds × 2 sides) are in `.state/bench-v23.csv` with
nothing dropped (`rc != 0`: 0 samples):

| scenario | candidate / upstream median | ratio | note |
|---|---|---|---|
| `--detail` | 0.27 s / 0.49 s | **0.55** | per-op 4.9 ms → 2.7 ms; candidate slower in 0 of 15 rounds, sample ranges disjoint |
| `--monitor --oneshot` | 0.13 s / 0.20 s | **0.65** | per-op 4.0 ms → 2.6 ms; also 0/15 slower and disjoint |
| `--zero-superblock` | 0.03 s / 0.03 s | 1.00 | v22's 0.75 was one timer quantum (upstream median 0.04 → 0.03) |
| `--create` RAID1 | 0.03 s / 0.03 s | 1.00 | at the 10 ms timer resolution |
| `--create` RAID5 (4 disks) | 0.06 s / 0.06 s | 1.00 | |
| `--stop` | 0.02 s / 0.02 s | 1.00 | v22's 1.50 was quantum noise: candidate slower in only 2 of 15 rounds |
| reshape total (`--grow` + `--wait`) | 3.40 s / 3.21 s | 1.06 | both sides get hit by the kernel reshape long tail (upstream max 31.31 s, candidate max 37.81 s); paired median +0.14 s, 9/15 |
| `--examine` | 0.94 s / 0.89 s | 1.06 | the only scenario with a consistent direction (14/15 rounds slower, per-op 8.9 ms → 9.4 ms); §3.11 of [docs/perf-comparison.md](docs/perf-comparison.md) and §23 of [docs/feature-audit.md](docs/feature-audit.md) trace it to process start, not to the read path — the candidate issues a third fewer syscalls per `--examine` (145 vs 219) but pays ~0.6 ms more before `main()`, and the gap repeats across two artifacts that never touched the read path |
| `--assemble --scan` (3 arrays / 6 disks) | 0.15 s / 0.14 s | 1.07 | the previous **0.01 is retracted**: upstream's stable 13.9 s was `util.c:1168 wait_for()` backing off on stale `/dev/mdNNN` nodes that an older harness reset left behind, not a real cost (see item 9 of §8 in [docs/perf-comparison.md](docs/perf-comparison.md)) |
| `--grow` return of the caller | 0.11 s / 0.08 s | 1.38 | paired median +0.03 s with overlapping ranges (0.06–0.11 vs 0.08–0.15); v22's 1.44 hinged on one 0.77 s candidate round |

Only `--detail` and `--monitor` are reported as a real advantage; for the remaining scenarios the paired
round difference is within ±0.03 s and both sample ranges overlap, so their median ratios (1.00–1.38) are
read as the same tier — `--examine` is the exception that was measured down to the syscall level rather
than explained away. Peak RSS: 4152–4836 kB for the candidate, 3276–3632 kB for upstream.

Five landed optimizations — adaptive `wait_for_idle` stepping, an idle fast path for
`--wait`/`--wait-clean`, `ensure_quiescent()` in place of a fixed 50 ms settle window, an early exit
in the kernel member slot scan (1025 ioctls → 5 per reshape), and passing the upstream LCM value
instead of the amplified critical section to the stripe cache sizing — took the reshape path from
13.75× of upstream down to the same tier (v23: 1.06 end-to-end with both sides showing the kernel long
tail, 1.38 for the caller return whose paired median is only +0.03 s). Three further
changes were **rejected by measurement**: lowering the
required stripe cache (faster only because the kernel then refused the reshape with `ENOSPC`,
caught by parity), the assumption that upstream's resident monitor warms sysfs for `--grow`
(disproved by a same-round A/B), and `lto = "fat"` (binary 4% smaller, startup floor unchanged:
2072/2038 µs vs 1979/2084 µs for `--version`, i.e. inside the noise — see §23.3 of
[docs/feature-audit.md](docs/feature-audit.md)). The residual `--grow` gap is three `suspend_*` writes that
upstream skips through its `No restriping needed` branch; it is smaller than the measured
round-to-round noise (−38 to +95 ms), so the reshape state machine was deliberately left alone.
Every number above is tied to the harness version: once the reset semantics changed (`vm_stop_all_md`,
dangling-node cleanup, naming decoupled from a fixed slot), the figures of earlier rounds are not
comparable across rounds.
Raw measurements, the `strace -ttt -T` attribution and the measurement caveats (10 ms timer
quantum, dropped samples, stale `/dev/mdNNN` nodes, cross-session drift) are in
[docs/perf-comparison.md](docs/perf-comparison.md); the feature-gap review that produced the landed
items (`--brief`, `--array-size`, `--no-degraded`, `--quiet`, persistent stall detection, inspection
report, error hints, sync-speed trend) is in [docs/feature-audit.md](docs/feature-audit.md).

## Limitations (please read before production use)

- **Metadata**: `0.90`, `1.0`, `1.1` and `1.2` are serialised and parsed natively (default `1.2`, the
  `1.20`/`0.9` spellings accepted), including super0 geometry, the three 1.x placements, checksums and the
  `--update=metadata` 0.90→1.0 conversion. External layouts (`imsm`, `ddf`, `gpt`, `mbr`) are still not
  containers, but their **rejection is transcribed verbatim** from upstream: the create autolayout gate
  (`Create.c:662-667`) with the spare-disk gate in front of it (`Create.c:592-595`, which only fires for
  the two `superswitch` tables that set `.external`), DDF's shape table and per-disk branches
  (`super-ddf.c:3321-3333`/`3367-3375`/`3383-3387`, including their `if (verbose)` wrappers), the three
  `-x`/`--spare-devices` parse gates (`mdadm.c:630-634`/`635-639`/`640-644`, plus the reverse gate at
  `506-510`), examine's exit-0 degradation (`Examine.c:113-117`), assemble's
  `no RAID superblock` + `assembly aborted` (`Assemble.c:300-305`/`338`) and zero-superblock's four
  `Kill.c:47-82` branches (§36: 98 VM g190 probes over four rounds, final round 95 identical / 3
  upstream-crash paths, §36.7). What remains a functional gap is the container itself — upstream
  `-e ddf --level=container` really builds one, and the candidate reports its own gap there rather than
  dressing an unproven path up as verbatim text.
- **Bitmaps**: internal (`--bitmap=internal`) and file-based (`--bitmap=<path>`, upstream `CreateBitmap` +
  `SET_BITMAP_FILE`) write-intent bitmaps are implemented for create/build/grow/assemble together with
  `--bitmap-chunk`, `--delay` and `--write-behind`. The cluster-md side that lives on disk is reproduced as
  well — `write_bitmap1()`/`write_bitmap0()` per-node slots, `is_bitmap_dirty()`, the `nodes>254` and
  `cluster md only works with superblock 1.2` gates, `--assemble --nodes=N --home-cluster=X` and the
  `--update=nodes`/`home-cluster`/`no-bitmap` branches (§28) — while `--create --bitmap=clustered` still
  exits 1 with `Something wrong with dlm library`, which is upstream's own answer in a build without
  libdlm.
  Upstream auto-enables an internal write-intent bitmap above 100 GiB for RAID1/4/5/6/10, so `--examine`
  "Unused Space / Bad Block Log" lines at that size tier follow whichever bitmap mode you choose; pass
  `--bitmap=none` (upstream `--bitmap=no`) to keep the bitmap out of the superblock.
- **Online reshape**: RAID4/5/6 shape changes and RAID4↔RAID5, RAID5→RAID6, plus the RAID1 same-level
  `raid-devices` raise, which follows `Grow.c:3229-3268` and writes `raid_disks` with no backup and no
  restripe (parity `growr1-*`); cutting a RAID1 back down fails on both sides with
  `mdadm: failed to set raid disks`, which is why it is not counted as supported.
  **Reducing `raid-devices` is supported on 1.x metadata** (§35): upstream has no "shrinking is not
  supported" gate at all, so the candidate transcribes the branches it really has — the intermediate
  shape computed by `analyse_change()` (`Grow.c:1470-1476` turns a RAID0 cut into RAID4 first, which is
  why the array is left *at* raid4 with `raid_disks` +1 once the reduce gate `Grow.c:3315-3323` refuses
  the change), the two spare gates (`Grow.c:3138-3161`) and the monitor-side `impose_level()`
  (`Grow.c:3640`). The parity `grow-shrink`, `grow-shrink-r5` and `grow-shrink-r0` cases are ordinary
  assertions now and the `PARITY-GROW-SHRINK` marker is gone. The no-backup fast path
  `set_new_data_offset()` (`Grow.c:2478-2694`, entered from `Grow.c:3346`) is transcribed as well: when
  `--backup-file` is absent the candidate raises every member's `data_offset` through the sysfs
  `new_offset` attribute and lets the kernel move the data, so no key-region backup is written at all.
  parity-v68 confirms both sides then leave the same geometry on disk — `data_offset=198656`,
  `data_size=325632`, `new_offset=194560`, `reshape_position=262144` (§35.8 derives them from
  `super1.c:1019-1081` plus `Grow.c:2437-2476`, §35.9 lists the sites) — which is what turned
  `grow-shrink-nobk` from the only FAIL of parity-v67 into a PASS. The one FAIL parity-v68 kept,
  `grow-shrink-nobk-r5` (the `delta_disks < 0` branch), was only a different device name inside
  `Cannot set new_offset for …`: VM g195 traced it with `strace` to two candidate-invented details — the
  member walk order, which upstream takes from the `readdir()` order of `/sys/block/md*/md` as built by
  `sysfs.c:284-350` rather than from slot order, and the name itself, `map_dev(major, minor, 0)`
  (`Grow.c:2503`/`2560`, i.e. `/dev/loop22`, not a bare `loop19`) — both fixed and re-verified byte-identical
  by g196 (§35.10), confirmed by parity-v69 (752 cases, all green) and parity-v70 (820 cases, all green). **The reshape family on 0.90
  metadata is now closed on the CLI/sysfs side too** (§38.2/§38.6/§38.7/§38.9/§38.10): the candidate used
  to refuse the whole family with one internal error as soon as `major_version == 0`, yet upstream never
  writes a component superblock there either — `reshape_super()` returns 0 for non-external metadata
  (`Grow.c:871-872`) and every on-disk reshape field comes back through the kernel's `super_90_store()`
  (`md.c:1663-1671`) — so `--level`, `--raid-devices`, `--layout`, `--data-offset`, `--add`, `--size` and
  `--chunk` (including the same-value shapes, where `mdadm.c:379-387` really does hand `Grow.c:2173` a KiB
  value to compare against a byte one) are transcribed gate by gate. Evidence: g232 D1–D8 at 516/516
  identical lines, g235–g237 for `--add`, g238/g239 for the upstream truth of the geometry family and g240
  for the re-verification, which leaves only three reshaping-in-flight `Events` samples apart. parity-v70 exercises all
  seventeen 0.90 grow families — `grow-090-*` (8), `grow-090-add-*` (3) and the six new
  `grow-090-size*`/`-chunk-same`/`-layout-same` cases — 68 rows, all byte-identical (§38.12). Two shapes stay outside the guarantee: without `--backup-file` the candidate keeps the critical
  region in its own `/run/mdadm/mdadm-grow-<name>.<pid>.backup` instead of upstream's spare disk (§38.2 item 1, a
  documented deviation — the reshaped result is md5-identical at every sampling round (D7/D8)), and *resuming* an
  interrupted reshape (`--grow --continue`, or `--update=revert-reshape` once the 0.90 `minor_version` is
  above 90) is judged not evidencable on a pure CLI/sysfs surface: §38.11 records the verdict together with
  the two preconditions for reopening the family.
  Same-level online growth of RAID0 and RAID10 is refused; RAID0/linear `--size` changes and RAID0
  `--size=max` are refused.
  Whether a takeover actually works depends on your kernel; unverified combinations must not be tried on production data.
  The *decision chain* of an in-flight reshape is reproduced command for command: the `Grow_restart()`
  tail-of-disk backup scan (`Grow.c:4683-4825`), the `Need a backup file to complete reshape of this array.`
  refusal of `start_array()` (`Assemble.c:1186-1196`), both `--update=revert-reshape` branches
  (`super1.c:1496-1578`, including the unsigned `delta_disks` comparison) and the `--incremental` refusal
  (`Incremental.c:518-556`); only the data-moving `Grow_continue()` itself is not ported, so RAIDman resumes
  from its own checkpoint file instead of upstream's inherited fds (§24 of
  [docs/feature-audit.md](docs/feature-audit.md)).
- **`--assemble --force`** permits assembling from members with mismatched event counts; that is a degraded
  assembly, not a data repair, and does not guarantee an automatic full rebuild.
- **Disk health** has no built-in SMART stack: SMART metrics come from the system `smartctl`. Without it, only
  kernel-level conclusions are reported, and "no collector" is displayed separately from "checks passed".
  Collection happens on API/CLI requests and is cached for 120 s — the service runs no timer of its own and
  keeps no per-disk history, loop devices skip SMART, and the thresholds (60/70 °C, 80/95 %, pending or
  uncorrectable sectors > 0, remapped > 0) are fixed rather than configurable.
- **Monitoring and config**: `MONITORDELAY` and the `ARRAY` `spare-disks=`/`spare-group=` lines feed the polling
  interval, the expected-spare count and the event output, and the cross-array spare capture of
  `Monitor.c:1167-1232` is implemented (`try_spare_migration()` → `check_donor()` → `choose_spare()` →
  `move_spare()`): a degraded array with no spare of its own pulls the first spare out of a same-group array
  and reports `MoveSpare`. `--oneshot`/`--no-sharing` switch sharing off exactly as upstream does
  (`mdadm.c:869-882`), and an `ARRAY` line still needs an identity keyword to be kept at all
  (`config.c:634-638`). The `POLICY` domain half is consulted too: `domain_from_array()` calls
  `devid_policy()` per member and `domain_test()` gates the migration on `Monitor.c:1089-1094`, and the
  same gate decides whether a floating spare is adopted in `Assemble.c:581-603` (§25, parity `flo-*`).
- **Not implemented**: external metadata containers (IMSM/DDF — only their rejection text is verbatim,
  §36), the IMSM capability dump behind `--detail-platform` (the no-firmware degradation itself is
  reproduced verbatim, §34), upstream's
  fd-inherited `Grow_continue()` resume (`--grow --continue` works from RAIDman's own checkpoint), the
  cross-node DLM/CSM locking behind cluster-md — only its on-disk format and user-space logic are
  reproduced (§28) —, udev event integration (`Monitor.c:364`
  `udev_wait_for_events()`), `--write-journal`/`--add-journal`,
  `--consistency-policy` on create, `--write-zeroes`, `--sparc2.2`, and the auxiliary programs that upstream
  builds only for `make everything`/`make test` (`raid6check`, `test_stripe` — not `test_restripe` — and
  `swap_super`; `probe_roms` is not a program in 4.3 at all, it is the `/dev/mem` option-ROM scanner linked
  into `mdadm` for `--detail-platform`). None of them parse `mdadm` argv and `make install` does not ship
  them, so they are out of the compatibility target (§7.3). `--slot` and `--member` are **not mdadm 4.3 options** — upstream
  also answers `unrecognized option`, and RAIDman rejects them the same way. `--misc`, `--auto-detect`,
  `--update` (assemble-time superblock fixes) and `--homecluster` are implemented on upstream's own success and
  error paths, not refused.
- **Server**: single administrator account, audit log held in memory (lost on restart), no login rate limiting
  or multi-tenancy yet.
- A kernel defect in md/raid5 reshape (`recovery_active` underflow → `md_do_sync` hang) was reproduced on
  Linux `7.0.0-44-generic` by **both** RAIDman and upstream mdadm during a 200-round RAID5 3→4 disk stress
  test. Long reshapes should keep a checkpoint, watch for a stalled `sync_completed`, and be re-verified
  after the kernel fix; recovery from the hang requires a reboot.

## Security notes

- **RAID is not a backup.** Before any recovery, reshape or partition operation, keep an independent copy of
  the data outside the array. The `--backup-file` critical-section backup and the `.raidman-checkpoint.json`
  sidecar are migration metadata, not backups, and cannot roll data back automatically.
- Real array and partition operations need **root**; the systemd unit therefore runs as root. It enables
  `ProtectSystem`, `ProtectHome`, `NoNewPrivileges` and keeps `PrivateTmp`, but it can still write block devices.
  Validate the sandboxing on a test VM before trusting it in your environment.
- Keep the service bound to `127.0.0.1` and terminate **TLS at a reverse proxy** (`deploy/nginx.conf.example`);
  never expose the plain HTTP port to a network. The SPA stores the JWT in `localStorage`, so HTTPS is mandatory.
- Set `RAIDMAN_JWT_SECRET` explicitly (≥32 random characters) and rotate it; otherwise every restart invalidates
  existing tokens. Keep `/etc/raidman/raidman.env` at mode `0600`.
- Mounted disks are excluded from the web disk picker, but `raidman-mdadm --create` will still write metadata to a
  mounted device: verify with `lsblk` and `/proc/mounts` before destructive operations.
- The simulation backend is for functional testing only; it does not model disk I/O, rebuild duration or hardware failure.

## Deployment

1. Build and install, then edit `/etc/raidman/raidman.env`.
2. Confirm the admin password is ≥12 characters and the JWT secret is ≥32 characters.
3. Leave `RAIDMAN_BIND` on `127.0.0.1:8787`.
4. Use `deploy/nginx.conf.example` as the reverse-proxy starting point, with TLS and HTTP→HTTPS redirects.
5. If remote API clients are required, add only trusted origins to `RAIDMAN_CORS_ORIGIN`.
6. Enable the service: `sudo systemctl enable --now raidman`.

## Contributing

Contributions are welcome. Please:

1. Open an issue first for anything beyond a typo, so the scope can be agreed.
2. Work on a branch, add tests, and run `./scripts/test-all.sh` locally — it must pass before a pull request.
3. Run destructive suites (`integration-test.sh`, `mdadm-parity.sh`) only inside a disposable VM, and paste the
   summary into the pull request.
4. Keep `cargo fmt --all` and `npm --prefix web run typecheck` clean; commit messages should explain *why*, not just *what*.
5. If you change mdadm-visible behaviour, update the compatibility matrix and the parity markers in the same pull request.

By contributing you agree that your contributions will be licensed under the Apache License 2.0.

## License

Licensed under the **Apache License 2.0** — see [LICENSE](LICENSE). SPDX identifier: `Apache-2.0`.

RAIDman is an independent project. It is not affiliated with, sponsored by, or endorsed by the `mdadm` project;
`mdadm` is only used as a behavioural reference and is not required at build or run time.
