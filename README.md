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
- parses, checksums and writes **v1.2 md superblocks itself** (`crates/core/src/md_ioctl.rs`, `superblock.rs`, `native.rs`, `discovery.rs`).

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
- Self-implemented v1.2 superblock read/write (including `--examine` field layout and checksums).
- Live discovery of arrays and physical disks from `/proc/mdstat`, `/sys/block`, `/sys/class/block`:
  transport (nvme/ata/usb/scsi/virtio/mmc/xen/loop), rotational vs SSD, removable, mounted, already-a-member.
  Hot-plugged disks show up on the next request without restarting the service.
- `simulation` backend for rootless development and CI.

**mdadm-compatible CLI (`raidman-mdadm`)**

- `--create`, `--assemble`, `--build`, `--examine`, `--detail`, `--manage`, `--grow`, `--stop`, `--wait`,
  `--action`, `--zero-superblock`, `--incremental`, `--query`, `--monitor`.
- Event monitoring (`--monitor`) with the same event vocabulary as upstream (`Fail`, `RebuildStarted`,
  `Rebuild <n>%`, `DeviceDisappeared`, `SpareActive`, `TestMessage`), delivered by mail through
  `/usr/sbin/sendmail -t`, by `--program`, or via syslog; shares `autorebuild.pid` with the distro service.
- mdadm-style exit codes: `2` for argument errors, `1` for runtime errors, `0–4` for `--detail --test` health.
- `--test` dry-run on create/build/assemble/manage/grow (a documented extension over upstream).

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
- **Diagnostics**: degraded arrays, faulty members, sync/reshape progress, inactive arrays, plus per-disk health
  (always kernel state and md `bad-blocks`; SMART attributes when the system has `smartctl`).
- **Recovery planning**: assemble, rebuild onto a healthy replacement disk, consistency check — preview first,
  execute second. Refuses to invent a recovery plan for a degraded RAID0/linear.
- **Online migration / reshape**: RAID4↔RAID5, RAID5→RAID6 and RAID4/5/6 shape changes, with a mandatory
  metadata checkpoint plus an upstream-compatible `md_backup_data` critical-section backup file.
- **`--array-size`, write-mostly/failfast members, `--bitmap=none`**, and other targeted options.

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

## Architecture

```text
.
├── Cargo.toml                 # workspace: core / cli / server
├── crates/
│   ├── core/                  # md ioctl + sysfs backend, v1.2 superblock, CLI parser,
│   │                          # discovery, slot identity, diagnostics, health,
│   │                          # recovery/migration planning, partition planning
│   ├── server/                # Axum REST API, JWT auth, audit log, static SPA hosting
│   └── cli/
│       └── src/bin/
│           ├── mdadm.rs       # -> raidman-mdadm (native compatibility front-end)
│           └── raidman.rs     # -> raidman (advanced CLI + `serve`)
├── web/                       # Vue 3 + TypeScript + Vite SPA
├── scripts/                   # dev, install, test-all, cli-compat, e2e-api,
│                              # integration-test, mdadm-parity, vm-test
├── deploy/                    # raidman.service, raidman.env.example, nginx.conf.example
└── docs/                      # feature audit, performance comparison, screenshots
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
cargo test --workspace --all-targets      # 131 unit/API tests
cargo build --workspace --release

npm --prefix web ci
npm --prefix web run typecheck            # tsc --noEmit (vue-tsc is not used)
npm --prefix web test                     # 19 vitest tests
npm --prefix web run build

./scripts/test-all.sh                     # everything above, plus CLI contract + API E2E
```

Individual suites:

```bash
./scripts/cli-compat.sh                   # 18 mdadm-style contract cases
SKIP_BUILD=1 ./scripts/e2e-api.sh         # 45 API checks against an isolated simulation backend
sudo env RAIDMAN_ALLOW_DESTRUCTIVE=1 ./scripts/integration-test.sh   # real loop devices
sudo ./scripts/mdadm-parity.sh            # side-by-side comparison with upstream mdadm
./scripts/vm-test.sh                      # sync source to a test VM and run the full suite
```

`integration-test.sh` and `mdadm-parity.sh` create and destroy loop devices and md arrays: run them **only
inside an isolated VM**. `mdadm-parity.sh` is the only script that needs upstream `mdadm` installed, purely as
a comparison reference.

## Compatibility with mdadm

The reference baseline is upstream `mdadm - v4.3` (Ubuntu `4.3-1ubuntu2.1`). `scripts/mdadm-parity.sh` runs
both implementations against the same loop devices and compares exit codes, stdout/stderr, sysfs state,
settled v1.2 superblock fields and cross-implementation `--examine` results.

Latest recorded full run: **135 cases, 0 failures** — 112 byte-for-byte identical, 23 matching a documented
known-boundary marker. The exhaustive per-mode and per-option matrix, the marker definitions and the
verification logs are maintained in [README.zh-CN.md](README.zh-CN.md#已知边界与-mdadm-兼容矩阵) and
[docs/feature-audit.md](docs/feature-audit.md).

Known boundary markers accepted by the parity script:

| Marker | Meaning |
|---|---|
| `PARITY-FORMAT` | wording of help/version/prompt text differs; runtime semantics match |
| `PARITY-MD-NAME` | auto-assembly device name (`/dev/md/<name>` + udev wait vs `/dev/mdN`) |
| `PARITY-MISC` | `--misc` is not implemented and is rejected explicitly |
| `PARITY-INCREMENTAL` | incremental assembly is local only: no udev integration, policy files or containers |
| `PARITY-TEST-EXTENSION` | `--test` dry-run on create/build/assemble/grow is an extension |
| `PARITY-MANAGE-TEST` | `--manage --test` is strictly side-effect free |
| `PARITY-MEMBER-FLAGS` | write-mostly / failfast / readwrite member flags are extensions |
| `PARITY-CREATE-EXISTING` | create onto an active/incompatible array is refused earlier than upstream |
| `PARITY-UPSTREAM-BUG` | upstream may abort (exit 134) on `--query` of an inactive md node; RAIDman returns 1 |
| `PARITY-GROW-SHRINK` | shrinking `raid-devices` (RAID6→RAID5) is out of scope |
| `PARITY-KERNEL-RESHAPE-LEAK` | kernel md/raid5 reshape deadlock, reproduced identically by upstream mdadm |

## Limitations (please read before production use)

- **Metadata**: v1.2 only. Other `--metadata` formats are rejected rather than guessed.
- **Bitmaps**: only `--bitmap=none`; internal and file-based bitmaps and `--bitmap-chunk` are rejected.
  Upstream auto-enables an internal write-intent bitmap above 100 GiB for RAID1/4/5/6/10, so `--examine`
  "Unused Space / Bad Block Log" lines at that size tier will differ unless you pass `--bitmap=none` explicitly.
- **Online reshape**: RAID4/5/6 shape changes and RAID4↔RAID5, RAID5→RAID6 only. Same-level online growth of
  RAID0, RAID1 and RAID10 is refused; RAID0/linear `--size` changes and RAID0 `--size=max` are refused.
  Whether a takeover actually works depends on your kernel; unverified combinations must not be tried on production data.
- **`--assemble --force`** permits assembling from members with mismatched event counts; that is a degraded
  assembly, not a data repair, and does not guarantee an automatic full rebuild.
- **Disk health** has no built-in SMART stack: SMART metrics come from the system `smartctl`. Without it, only
  kernel-level conclusions are reported, and "no collector" is displayed separately from "checks passed".
- **Not implemented**: `--misc`, `--detail-platform`, `--auto-detect`, `--update`, `--slot`, `--homecluster`,
  `--write-behind`, `--consistency-policy`, container/IMSM handling, `MONITORDELAY` and the `ARRAY` spare-
  pool options, udev-based incremental assembly.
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
