# Development & Manager Script Guide

[简体中文](../zh/development.md) | **English** · [Back to README](../../README.en.md)

This guide covers **local repository development, frontend/backend co-debugging, and CI verification**.
If you are running the compiled `x-disk` binary as an end user or operator, see the [x-disk CLI User Guide](./cli.md).

---

## 1. Development Workflow vs Direct CLI Usage

| Aspect | `x-disk` CLI (End-User) | `./manager` / `Makefile` (Source Development) |
| :--- | :--- | :--- |
| Audience | End users / production deployments | Developers working inside the repository |
| Configuration | CLI flags and shell environment variables | Automatically loads root `.env` (copied from `.env.example`) |
| Process Lifecycle | Runs directly in foreground | Manages background PID under `.run/`, `start`/`stop`/`restart`/`status`/`logs -f` |
| UI & QA | Serves prebuilt `web/dist` | Supports Vite HMR (`./manager web-dev`) and full `./manager check` gates |

---

## 2. Prerequisites & Setup

1. **Rust Toolchain**: Requires **Rust 1.95.0+** (pinned in [rust-toolchain.toml](../../rust-toolchain.toml), automatically picked up by `rustup` with `rustfmt` and `clippy`).
2. **Frontend Toolchain**: **Node.js 24+** and **pnpm** for `web/` (`React + TypeScript + Ant Design + AntV G2/S2`).
3. **Initialize `.env`**:

```bash
cp .env.example .env
```

`.env` is gitignored and pre-populates `X_DISK_BIND`, `X_DISK_SERVER`, `X_DISK_DATABASE_URL`, `X_DISK_MASTER_KEY`, `X_DISK_API_TOKEN`, `X_DISK_SMB_*`, and `RUST_LOG`.

> **macOS File Descriptor Note**: macOS shells often default to `256` open file descriptors; run `ulimit -Sn 4096` before running full parallel workspace tests (`x-disk-cache`).

---

## 3. Building & Local Installation

```bash
# Build debug / release binary
./manager build                 # or make build
./manager build --release       # or make build-release

# Copy binary into ~/.local/bin (override via --dir or X_DISK_BIN_DIR)
./manager install
./manager install --release

# Or symlink both `x-disk` and `x-disk-manager` (always reflects latest builds)
./manager install link          # or ./manager link / make install-link

# Remove installed or symlinked binaries
./manager uninstall
```

---

## 4. Background Server Lifecycle

`./manager` loads `.env` automatically and writes daemon logs to `.run/x-disk.log`:

```bash
./manager start                 # Start background server and wait for /api/v1/health
./manager status                # Show background PID and /api/v1/health output
./manager logs -f               # Tail .run/x-disk.log
./manager restart               # Restart background server
./manager stop                  # Stop background server

./manager serve                 # Foreground server (accepts extra flags like --no-db)
./manager clean                 # Stop server and clean .run/
./manager clean --all           # Also runs cargo clean
```

---

## 5. Frontend & Backend Co-Development

### Option A: Vite HMR Dev Server (Recommended for UI work)

```bash
./manager web-install           # Install web/ dependencies
./manager start                 # Start backend API + WebDAV (default 127.0.0.1:8080)
./manager web-dev               # Start Vite HMR server proxying /api & /dav to X_DISK_SERVER
```

### Option B: Embedded Production Assets Verification

```bash
./manager web-build             # Build production bundle into web/dist/
./manager restart               # x-disk serve auto-serves ./web/dist/index.html at /
```

Run frontend typecheck & build verification standalone:

```bash
./manager web-check             # pnpm --dir web run typecheck && pnpm --dir web run build
```

---

## 6. Convenience Client Commands via `./manager`

`./manager` injects `X_DISK_SERVER` and `X_DISK_API_TOKEN` from `.env` automatically:

```bash
./manager health
./manager drivers
./manager secret list
./manager secret set r2-sk --value "<SECRET>" --description "Cloudflare R2"
./manager mounts list
./manager cli proxies list      # Forward any arbitrary x-disk subcommand
```

---

## 7. Spec-First Export, Tests & Quality Gates

### 7.1 Synchronizing Contracts (`specs/`)

Whenever `x-disk-spec` types or `x-disk-api` `utoipa` routes change, re-export and commit `specs/`:

```bash
./manager spec                  # cargo run -p x-disk-cli -- spec export --out-dir specs
git diff --exit-code -- specs
```

### 7.2 Tests, Dependency Isolation & Full Gate

```bash
ulimit -Sn 4096                 # Recommended on macOS for parallel cache tests

./manager fmt                   # cargo fmt --all
./manager test                  # cargo test --workspace (including vfs-conformance)
./manager deps-check            # Verify strict one-way layering (no proto/API -> drivers deps)
./manager check                 # Full gate: fmt --check + clippy(-D warnings) + test + deps-check + web-check

# Optional CLI feature matrix check
cargo check -p x-disk-cli --all-features
```

External database integration tests (marked `#[ignore]` by default):

```bash
X_DISK_TEST_POSTGRES_URL="postgres://user:pass@127.0.0.1:5432/xdisk" ./manager test-db postgres
X_DISK_TEST_MYSQL_URL="mysql://user:pass@127.0.0.1:3306/xdisk" ./manager test-db mysql
```

### 7.3 Protocol Mount & Smoke Scripts ([scripts/](../../scripts))

- `scripts/proto-mount-smoke.sh`: End-to-end macOS protocol mount smoke test across `--via webdav / smb / nfs / auto`, `--read-only`, CRUD, and unmount signals.
- `scripts/nfs-probe.py`: Direct RPC probe against the loopback NFSv3 gateway verifying `WRITE` flush and `xid` consistency.

---

## 8. Makefile Targets

The root [Makefile](../../Makefile) forwards common commands to `./manager`:

| `Makefile` Target | Equivalent | Description |
| :--- | :--- | :--- |
| `make build` / `make build-release` | `./manager build [--release]` | Compile CLI binary |
| `make install` / `make install-link` | `./manager install` / `install link` | Install or symlink into `~/.local/bin` |
| `make serve` / `make start` / `make stop` | `./manager serve` / `start` / `stop` | Foreground or background server lifecycle |
| `make web-install` / `make web-dev` / `make web-build` | `./manager web-*` | Frontend deps, HMR dev server, production build |
| `make spec` | `./manager spec` | Export `specs/` contracts |
| `make check` | `./manager check` | Run all quality gates (mirrors GitHub Actions `Gate`) |

---

## 9. Publishing Multi-Platform Releases

Pushing any `v*` tag (or running `workflow_dispatch`) triggers [.github/workflows/release.yml](../../.github/workflows/release.yml) to build the Web Console, compile native binaries for `darwin-arm64`, `darwin-x86_64`, `linux-x86_64`, and `linux-aarch64`, generate `SHA256SUMS.txt`, and publish a GitHub Release:

```bash
git tag v0.1.0
git push origin v0.1.0
```
