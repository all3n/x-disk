# x-disk

[![Release](https://img.shields.io/github/v/release/all3n/x-disk?display_name=tag)](https://github.com/all3n/x-disk/releases)
[![CI](https://github.com/all3n/x-disk/actions/workflows/ci.yml/badge.svg)](https://github.com/all3n/x-disk/actions/workflows/ci.yml)
[![Release Workflow](https://github.com/all3n/x-disk/actions/workflows/release.yml/badge.svg)](https://github.com/all3n/x-disk/actions/workflows/release.yml)
[![Rust](https://img.shields.io/badge/rust-1.95%2B-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

[简体中文](./README.md) | **English**

A cross-platform (Linux / macOS / Windows) multi-cloud unified storage gateway built with **Rust** and a **Spec-Driven** workflow. Through an asynchronous VFS core, block read-ahead caching, and a shared write-staging engine, `x-disk` exposes local and cloud storage uniformly over **WebDAV**, **FUSE**, **SMB 2/3**, **NFSv3**, and a **Web Console**.

---

## Documentation

To clearly separate end-user `x-disk` CLI workflows from repository development and management scripts, the documentation is organized under `docs/`:

| Document | Description |
| :--- | :--- |
| [x-disk CLI User Guide](./docs/en/cli.md) | Complete usage of the `x-disk` binary: `serve`, local directory `mount`, remote `secret` / `proxies` / `mounts` administration, the `tui` terminal console, and environment variables |
| [Local Mount Caveats & Performance Guide](./docs/en/mount-caveats.md) | Important trade-offs for local mounts: `rm -rf` vs Web delete, massive small files, in-place large edits, Finder thumbnails, and `cp`/`mv` best practices |
| [Development & Manager Script Guide](./docs/en/development.md) | Source builds, local installation/symlinks, daemon lifecycle, frontend/backend co-development, spec export, and `./manager check` quality gates |
| [Architecture, Protocol Gateways & Drivers](./docs/en/architecture.md) | Four-layer one-way decoupled architecture, workspace crate responsibilities, protocol gateway comparison, staging/caching, drivers, and credential lifecycle |
| [Engineering Guidelines (AGENTS.md)](./AGENTS.md) | Architectural boundaries, Spec-First rules, and contribution workflow (in Chinese) |

### Spec-Driven SSOT Contracts

- [VFS Semantics Specification](./specs/contracts/vfs-semantics.md)
- [Control-Plane OpenAPI 3.1 Spec](./specs/openapi/control-plane.yaml)
- [Driver Configuration JSON Schema](./specs/schemas/driver-config.json)
- [WASM Component ABI (WIT)](./specs/wit/storage-driver.wit)

---

## Key Capabilities

- **Asynchronous VFS Core (`x-disk-core`)**: Longest-prefix mount routing, single-flight metadata/listing caches, and OS probe noise interception (`.DS_Store` / `._*`).
- **Multi-Protocol Gateways**:
  - **WebDAV (`x-disk-proto-webdav`)**: Full UTF-8 path handling, `OPTIONS`/`PROPFIND`/`PROPPATCH`, `LOCK`/`UNLOCK`, `Range`, and optional `302` direct links.
  - **FUSE (`x-disk-proto-fuse`)**: Cross-platform mounting via `unifuse` (Linux FUSE 3 / macOS macFUSE / Windows WinFsp) with automatic or explicit protocol-mount fallback when no kernel driver is available.
  - **SMB 2/3 (`x-disk-proto-smb`)**: Pure Rust SMB server (`--smb-bind`) for native Finder / Windows Explorer / `mount.cifs` access without kernel extensions.
  - **NFSv3 (`x-disk-proto-nfs`)**: Pure Rust loopback NFSv3 gateway (`--via nfs`) for rootless mounting.
- **Block Read-Ahead Cache & Shared Staging (`x-disk-cache`)**: `redb`-indexed disk LRU read-ahead cache plus path-based write staging shared consistently across FUSE, SMB, and NFS.
- **Built-in Storage Drivers (`x-disk-drivers`)**: Memory, Local Directory, S3 / Cloudflare R2, Google Drive (OAuth 2.0 auto-refresh), Baidu Netdisk (concurrent chunked Range streaming), and Quark Netdisk (Cookie keepalive heartbeat + `__puus` rotation), with global HTTP/HTTPS/SOCKS outbound proxy profiles.
- **Encrypted Control Plane & Web UI (`x-disk-api` + `web/`)**: AEAD (`XChaCha20Poly1305`) encrypted credential/mount persistence across SQLite, PostgreSQL, or MySQL, paired with a React + Ant Design + AntV (G2/S2) console and live SSE telemetry.
- **Terminal Console (`x-disk tui`)**: Connects to a running server to show its metrics and logs, manage mounts, secrets and proxies, browse the drives and carry files up and down, all without leaving the terminal: for SSH and machines without a desktop.

---

## Quick Start

Choose the workflow that matches how you are using `x-disk`:

### Workflow A: End-User `x-disk` CLI (One-Click Install & Auto-Upgrade)

> See the [x-disk CLI User Guide](./docs/en/cli.md) for all subcommands, flags, and OS prerequisites.

0. **One-click install (macOS / Linux, with self-updating wrapper)**:

```bash
curl -fsSL https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.sh | bash
```

This installs a lightweight `~/.local/bin/x-disk` wrapper that checks GitHub Releases every 24 hours (with SHA-256 verification and atomic symlink switching) and automatically exports `X_DISK_WEB_DIR` for the bundled Web Console. Run `x-disk upgrade` to update manually, or set `X_DISK_AUTO_UPDATE=0` to disable automatic checks.

**One-click install (Windows, PowerShell 5.1+)**:

```powershell
powershell -c "irm https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.ps1 | iex"
```

The installer downloads the platform archive from GitHub Releases, verifies its SHA-256, installs it under `%LOCALAPPDATA%\x-disk` (versioned releases + a `current` junction + the bundled Web Console), and adds the `x-disk.cmd` wrapper directory to your user PATH. To upgrade, run the same command again. Mounting on Windows additionally requires [WinFsp](https://winfsp.dev/).

1. **Start the server** (local SQLite + Bearer token + block cache + SMB 2/3 share):

```bash
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve --bind 127.0.0.1:8080 --cache-dir ./x-disk-cache --smb-bind 1445
```

> For quick ephemeral testing without a database: `x-disk serve --no-db` (mounts an in-memory drive at `/demo`).

2. **Store encrypted secrets and configure mounts via CLI**:

```bash
export X_DISK_SERVER="http://127.0.0.1:8080"
export X_DISK_API_TOKEN="dev-token"

x-disk health
x-disk secret set r2-sk --value "<YOUR_SECRET_ACCESS_KEY>" --description "Cloudflare R2"
x-disk mounts add-s3 \
  --path /r2 \
  --endpoint "https://<ACCOUNT_ID>.r2.cloudflarestorage.com" \
  --bucket "my-bucket" \
  --region "auto" \
  --access-key-id "<ACCESS_KEY_ID>" \
  --secret-access-key "secret://r2-sk"
x-disk mounts list
```

   To see and manage all of it from the terminal instead, open the console: `x-disk tui` (pages, keys and what to do about an unrestored terminal are in section 4.5 of the CLI guide).

3. **Mount drives onto a local directory** (one-click host mount to `~/x-disk` from the Web Console Mounts page, or via CLI):

```bash
mkdir -p /tmp/x-disk-mnt
X_DISK_MASTER_KEY="change-me-in-prod" x-disk mount /tmp/x-disk-mnt --cache-dir ./x-disk-cache
# Or force a driverless protocol mount on macOS: --via smb / --via webdav / --via nfs
```

> **Performance Note**: Operations such as `rm -rf` on large folders, extracting thousands of small files, `git`/`pnpm`, or modifying large files in place are much slower over any local POSIX mount (use the Web Console or WebDAV `DELETE`/`COPY` for large folders). See the [Local Mount Caveats & Performance Guide](./docs/en/mount-caveats.md).

---

### Workflow B: Source Development & `./manager` Scripts

> See the [Development & Manager Script Guide](./docs/en/development.md) for full developer setup, Vite HMR debugging, contract sync, and quality checks.

Requires **Rust 1.95.0** (pinned in `rust-toolchain.toml`) and **Node.js + pnpm** (for `web/`):

```bash
cp .env.example .env            # Configure ports, DB URL, master key, and API token
./manager web-install           # Install web/ dependencies
./manager web-build             # Build web/dist/ (served automatically by x-disk serve)
./manager build                 # Compile target/debug/x-disk
./manager start                 # Start server in background with health check (.run/x-disk.log)
./manager status                # Inspect PID and /api/v1/health
./manager check                 # Run fmt + clippy (-D warnings) + tests + deps-check + web-check
./manager stop                  # Stop background server
```

---

## Repository Layout

```text
x-disk/
├── docs/
│   ├── en/                       # English documentation (CLI / Development / Architecture)
│   └── zh/                       # Chinese documentation
├── specs/                        # Spec-Driven SSOT (OpenAPI / WIT / JSON Schema / VFS semantics)
├── crates/
│   ├── x-disk-spec/              # Contract types, error enums, schemas
│   ├── x-disk-core/              # Async VFS router, SecretStore, conformance suite
│   ├── x-disk-cache/             # Block read-ahead cache & shared write staging
│   ├── x-disk-drivers/           # Built-in drivers (Memory/Local/S3/GDrive/Baidu/Quark)
│   ├── x-disk-proto-webdav/      # WebDAV gateway
│   ├── x-disk-proto-fuse/        # Cross-platform FUSE gateway (unifuse)
│   ├── x-disk-proto-smb/         # SMB 2/3 gateway
│   ├── x-disk-proto-nfs/         # NFSv3 gateway
│   ├── x-disk-api/               # Axum control-plane API, SSE stream & static UI hosting
│   └── x-disk-cli/               # Main `x-disk` binary (server, local mounter, HTTP CLI, terminal console)
├── web/                          # React + TypeScript + Ant Design + AntV (G2/S2) console
├── scripts/                      # Protocol mount and NFS/SMB smoke-test scripts
├── manager                       # Unified dev lifecycle script (auto-loads .env)
└── Makefile                      # Convenience wrapper over ./manager
```

## License

Apache-2.0
