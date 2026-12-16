# x-disk CLI User Guide

[简体中文](../zh/cli.md) | **English** · [Back to README](../../README.en.md)

This guide covers **end-user & operations usage** of the compiled or installed `x-disk` binary.
For repository development, `./manager` / `Makefile` workflows, Vite HMR debugging, or test gates, see the [Development & Manager Script Guide](./development.md).

---

## 0. One-Click Install & Self-Updating Wrapper

On macOS (`darwin-arm64` / `darwin-x86_64`) and Linux (`linux-x86_64` / `linux-aarch64`), install prebuilt release archives (bundling both `x-disk` and `web/` static assets) with:

```bash
curl -fsSL https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.sh | bash
```

### How the Wrapper Works

- **Layout**: Installs the wrapper script to `~/.local/bin/x-disk` (`X_DISK_BIN_DIR`) and versioned releases plus the `current` symlink under `~/.local/share/x-disk/` (`X_DISK_HOME`).
- **Auto-update & SHA-256 verification**: Enabled by default (`X_DISK_AUTO_UPDATE=1`), checking GitHub's latest release at most once every 24 hours (`X_DISK_UPDATE_INTERVAL=86400`) with short timeouts (`2s` connect / `4s` total). Offline or rate-limited environments fail open cleanly and execute the existing binary immediately; status messages go strictly to `stderr`. New versions must pass `SHA256SUMS.txt` verification before atomically switching `current` (keeping 1 previous version).
- **Automatic Web Console discovery**: Unless `X_DISK_WEB_DIR` is already set, the wrapper exports `X_DISK_WEB_DIR="$X_DISK_HOME/current/web"` so `x-disk serve` serves the UI from any working directory.

### Manual Upgrade, Pinning & Uninstall

```bash
# Check for newer releases without modifying local files
x-disk upgrade --check

# Upgrade to the latest release immediately (alias: x-disk self-update)
x-disk upgrade

# Install or roll back to a specific tag
x-disk upgrade --version v0.1.0

# Pin a version at install time or disable automatic updates
X_DISK_VERSION=v0.1.0 X_DISK_AUTO_UPDATE=0 \
  curl -fsSL https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.sh | bash

# Remove wrapper and all downloaded releases
x-disk self-uninstall
```

---

## 1. Command Overview

`x-disk` ships as a single binary combining the **gateway server**, **local directory mounter**, **HTTP control-plane CLI**, and **contract tooling**:

| Subcommand | Purpose | Mode |
| :--- | :--- | :--- |
| `x-disk serve` | Start the control-plane API, Web Console, WebDAV gateway, and optional SMB 2/3 gateway | Long-running server |
| `x-disk mount <TARGET>` | Mount configured drives onto an empty local directory (FUSE or driverless protocol mount) | Foreground mounter |
| `x-disk health` | Check health status and active database backend of a running server | HTTP client |
| `x-disk secret ...` | Manage AEAD-encrypted secrets on the server (auto-rebuilds dependent mounts) | HTTP client |
| `x-disk proxies ...` | Manage global outbound HTTP/HTTPS/SOCKS5/SOCKS5h proxy profiles | HTTP client |
| `x-disk mounts ...` | List, add, or remove active and persisted VFS mounts | HTTP client |
| `x-disk tui` | Interactive terminal console: overview, mounts, file browsing and transfers, secrets, proxies, logs | HTTP client (full-screen UI) |
| `x-disk driver ...` | Inspect built-in driver capabilities and step-by-step setup guides | Offline |
| `x-disk spec export` | Export OpenAPI 3.1 YAML and JSON Schemas from Rust SSOT definitions | Offline |

Inspect version and full flags anytime:

```bash
x-disk --version
x-disk <subcommand> --help
```

---

## 2. Running the Server (`x-disk serve`)

### 2.1 Database Backends & Encryption

By default, `x-disk serve` stores encrypted secrets, proxy profiles, and mount definitions in local SQLite (`sqlite://x-disk.db?mode=rwc`). You can switch to PostgreSQL, MySQL, or an ephemeral keyless `--no-db` mode:

```bash
# 1) Default local SQLite + AEAD master key + API token
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve --bind 127.0.0.1:8080

# 2) PostgreSQL (or pass --database-url)
X_DISK_DATABASE_URL="postgres://user:pass@127.0.0.1:5432/xdisk" \
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve --bind 127.0.0.1:8080

# 3) MySQL
X_DISK_DATABASE_URL="mysql://user:pass@127.0.0.1:3306/xdisk" \
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve --bind 127.0.0.1:8080

# 4) Ephemeral demo mode (no database, auto-mounts in-memory /demo)
x-disk serve --no-db --bind 127.0.0.1:8080
```

> **Authentication**: When `--api-token` (`X_DISK_API_TOKEN`) is set:
> - HTTP API routes accept `Authorization: Bearer <token>` or the HttpOnly session cookie issued by the Web Console login.
> - WebDAV clients authenticate using HTTP Basic Auth with any username and `<token>` as the password.

### 2.2 WebDAV, Web Console, and Block Read-Ahead Cache

`x-disk serve` exposes all HTTP services on `--bind`:
- Control-Plane REST API & SSE telemetry: `/api/v1/*` (`/api/v1/openapi.json`, `/api/v1/metrics/stream`)
- WebDAV gateway: `/dav/`
- Web Console: served automatically at `/` if `./web/dist/index.html` exists or `--web-dir <DIR>` (`X_DISK_WEB_DIR`) is provided.

Common runtime flags:

```bash
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve \
  --bind 0.0.0.0:8080 \
  --web-dir ./web/dist \
  --enable-direct-link \
  --mount /local=/path/to/host/dir \
  --cache-dir ./x-disk-cache \
  --cache-size 4GiB \
  --cache-block-size 4MiB \
  --cache-read-ahead 3 \
  --cache-ttl 30s
```

- `--mount <VFS_PATH=LOCAL_DIR>` can be repeated to mount host directories directly.
- `--enable-direct-link` enables HTTP `302` presigned redirects for WebDAV `GET`/`HEAD` on drivers that support direct links (such as S3/R2).
- `--cache-dir` enables the `redb`-backed disk LRU block read-ahead cache in front of remote/cloud drivers (never caches `/demo` or local mounts).

### 2.3 Enabling SMB 2/3 File Sharing

Expose the exact same VFS namespace over SMB 2/3 with zero kernel drivers required:

```bash
X_DISK_MASTER_KEY="change-me-in-prod" \
X_DISK_API_TOKEN="dev-token" \
X_DISK_SMB_PASSWORD="smb-secret-password" \
  x-disk serve \
  --bind 127.0.0.1:8080 \
  --smb-bind 127.0.0.1:1445 \
  --smb-share x-disk \
  --smb-user x-disk
```

- `--smb-bind [<ADDR>]`: accepts `HOST:PORT` or `PORT` alone (binds `127.0.0.1:PORT`; passing `--smb-bind` with no value binds `127.0.0.1:1445`; port `445` typically requires root/admin).
- SMB password resolves from `X_DISK_SMB_PASSWORD`, falling back to `--api-token` / `X_DISK_API_TOKEN`.
- Optional flags: `--smb-read-only` and `--smb-leases` (client read caching; keep disabled if another gateway or upstream modifies files concurrently).

Client examples:
- **macOS**: `mount_smbfs '//x-disk:<password>@127.0.0.1:1445/x-disk' ~/mnt` (or Finder `Cmd+K` -> `smb://127.0.0.1:1445/x-disk`)
- **Linux**: `sudo mount -t cifs //127.0.0.1/x-disk /mnt/xdisk -o port=1445,username=x-disk,password=<password>`

---

## 3. Mounting to a Local Directory (`x-disk mount`)

`x-disk mount <TARGET>` loads persisted mounts (or `--no-db` / `--mount`) and mounts them onto an **existing empty directory** `<TARGET>`:

```bash
mkdir -p /tmp/x-disk-mnt
X_DISK_MASTER_KEY="change-me-in-prod" \
  x-disk mount /tmp/x-disk-mnt --cache-dir ./x-disk-cache
```

> **Windows mount points**: the other way around — WinFsp requires `<TARGET>` to **not exist yet** (it creates the mount-point directory itself and removes it again on unmount or process exit), inside an existing parent directory:
>
> ```powershell
> x-disk mount C:\Users\me\x-disk-mnt   # do not create this path beforehand
> ```

### 3.1 `--via` Modes

| `--via` | Transport | Requirements & Trust Boundary |
| :--- | :--- | :--- |
| `auto` (default) | Uses FUSE when available; on macOS without macFUSE, automatically falls back to SMB protocol mount and logs what is missing | Zero-config fallback on macOS |
| `fuse` | Uses `unifuse` (Linux `rfuse3`, macOS `macFUSE`, Windows `WinFsp`) | Requires kernel/user-space FUSE driver; supports `--allow-other` |
| `smb` | Runs a loopback SMB gateway in-process and mounts with `/sbin/mount_smbfs` | macOS only; rootless, ephemeral random password per run, never exposed in the mount table |
| `webdav` | Runs a loopback WebDAV gateway in-process and mounts with `/sbin/mount_webdav` | macOS only; secret lives in the URL path (visible to local processes via the mount table) |
| `nfs` | Runs a loopback NFSv3 gateway in-process and mounts with `/sbin/mount_nfs` | macOS only; rootless, unauthenticated, bound strictly to `127.0.0.1` |

### 3.2 FUSE Host Prerequisites

- **Linux (FUSE 3)**: Install `fuse3` so `/dev/fuse` and `fusermount3` exist with user read/write access; `--allow-other` requires `user_allow_other` in `/etc/fuse.conf`.
- **macOS (macFUSE)**: `brew install --cask macfuse` and allow third-party kernel extensions in Recovery Mode; otherwise omit `macfuse` and rely on `--via auto` (SMB) or `--via nfs`.
- **Windows (WinFsp)**: Install WinFsp (`https://winfsp.dev/`).

Sending `Ctrl-C` / `SIGTERM` or unmounting `<TARGET>` flushes staged writes and stops the mounter cleanly.

---

## 4. Managing a Running Server (`x-disk` HTTP Client Commands)

Set target server URL and token once in your shell (or pass `--server` / `--token`):

```bash
export X_DISK_SERVER="http://127.0.0.1:8080"
export X_DISK_API_TOKEN="dev-token"
```

### 4.1 Health & Driver Guides

```bash
x-disk health
x-disk driver list
x-disk driver guide quark      # memory | local | s3 | g_drive | baidu | quark
```

### 4.2 Encrypted Secrets (`x-disk secret`)

Secrets are encrypted at rest (`XChaCha20Poly1305`) and never returned in plaintext. Updating a secret automatically probes and hot-rebuilds any active mount referencing it:

```bash
x-disk secret set r2-sk --value "<SECRET_VALUE>" --description "Cloudflare R2"
x-disk secret list
x-disk secret delete r2-sk
```

### 4.3 Outbound Proxy Profiles (`x-disk proxies`)

Configure global HTTP, HTTPS, SOCKS5, or SOCKS5h proxies that drivers can bind via `--proxy-id`:

```bash
x-disk proxies set corp-socks \
  --name "SOCKS5 Egress" \
  --protocol socks5h \
  --host 127.0.0.1 \
  --port 1080 \
  --no-proxy "127.0.0.1,localhost"

# Update host/port while preserving the stored encrypted password
x-disk proxies set corp-socks \
  --name "SOCKS5 Egress" \
  --protocol socks5h \
  --host 127.0.0.1 \
  --port 1081 \
  --keep-existing-password

x-disk proxies list
x-disk proxies delete corp-socks
```

### 4.4 Dynamic Mounts (`x-disk mounts`)

Prefer `secret://<key>` references for all sensitive credentials:

```bash
x-disk mounts list
x-disk mounts rm /r2

# 1) Memory & Local Directory
x-disk mounts add-memory --path /scratch
x-disk mounts add-local --path /docs --root-dir /data/docs --readonly

# 2) S3 / Cloudflare R2
x-disk mounts add-s3 \
  --path /r2 \
  --endpoint "https://<ACCOUNT_ID>.r2.cloudflarestorage.com" \
  --bucket "my-bucket" \
  --region "auto" \
  --access-key-id "<ACCESS_KEY_ID>" \
  --secret-access-key "secret://r2-sk" \
  --proxy-id corp-socks

# 3) Google Drive (auto-extracts client credentials from OAuth JSON)
x-disk mounts add-gdrive \
  --path /gdrive \
  --oauth-json ./client_secret.json \
  --refresh-token "secret://gdrive-rt" \
  --proxy-id corp-socks

# 4) Baidu Netdisk (supports --auth-code exchange)
x-disk mounts add-baidu \
  --path /baidu \
  --app-key "<APP_KEY>" \
  --secret-key "secret://baidu-sk" \
  --auth-code "<AUTH_CODE>" \
  --root-path "/apps/x-disk"

# 5) Quark Netdisk (recommended: store browser cookie in secret://quark-cookie)
x-disk mounts add-quark \
  --path /quark \
  --cookie "secret://quark-cookie" \
  --root-fid "0"
```

### 4.5 Terminal Console (`x-disk tui`)

Over SSH or on a machine without a desktop, one command opens a console of the running server: the secrets, proxies and mounts of 4.2 to 4.4 are managed here too, and so are watching the metrics and the log, browsing the drives and carrying files up and down, without leaving the terminal. It only connects to a server that is already running; it does not start one:

```bash
x-disk tui                                    # connects to X_DISK_SERVER with X_DISK_API_TOKEN
x-disk tui --server http://127.0.0.1:8080 --token "dev-token"
```

- Both the standard input and the standard output have to be a terminal, or it does not start (a non-zero exit code). The window needs at least 60×20; anything smaller only says so.
- A server that cannot be reached, or that does not take the token, is not a failure to start: the console opens on its connect page, where the address or the token can be changed and `Enter` connects again.
- Prefer `X_DISK_API_TOKEN` over `--token`, so that the token stays out of the shell history. The values of secrets and the passwords of proxies are shown as stars and never reach the log.

| Scope | Key | Does |
| :--- | :--- | :--- |
| Global | `1`–`6`, `Tab` / `Shift+Tab`, `←` / `→` | Change the page: overview, mounts, files, secrets, proxies, logs |
| | `r` | Read the page again; on the page of the files the server asks the drive again, past its cache |
| | `?` | Help: every key of the page that is open |
| | `Esc` | Close what is open over the page, clear what is said at the bottom; on the files page, go to the directory above |
| | `Ctrl+X` | Stop the transfer that is on the screen; what waits goes on |
| | `Ctrl+R` | Open the metrics stream again |
| | `q` / `Ctrl+C` | Leave; a transfer that is going is stopped first |
| Lists | `↑` / `↓`, `k` / `j`, `g` / `G` | Move; first; last |
| | `/` | Show only what has a word in it, over the mounts, files, secrets and proxies; `Enter` finishes the word, `Esc` clears it |
| | `Enter` | Enter a directory; see or change a mount, a secret or a proxy; start or stop the mount on the host |
| | `a` / `e` / `d` | Add / change / take away a mount, a secret or a proxy; taking away takes `Enter` again |
| Files | `Backspace` | Go to the directory above |
| | `n` / `e` / `c` / `d` | Make a directory / rename / copy / take away (a directory with what is in it) |
| | `u` / `s` | Upload here / download to this host; a relative path is from where `x-disk tui` was started, and `~` is the home directory |
| Forms | Characters, `←` / `→`, `Home` / `End`, `Ctrl+A` / `Ctrl+E` / `Ctrl+U` | Edit the field that has the keys |
| | `Tab` / `Shift+Tab`, `Space` | Next / previous field; tick, or move round the choices |
| | `Ctrl+Y` | Refer to a secret the server keeps in a credential field (`secret://<key>`) |
| | `Enter` / `Esc` | Send / leave |
| Connect page | Characters, `Tab`, `Enter`, `Ctrl+C` | Write the address or the token / move between the two / connect / leave |

One file goes at a time and the rest wait. Where a file of the name is already there, on this host or on the server, `Enter` has to say a second time that it is to be written over. Before an upload the console has the server ask the drive whether a file of that name is there, for the listing may be out of date; where that cannot be found out the form says so, and `Enter` says a second time that the file is to be written all the same. Only files are uploaded, not directories. A download is written as `<name>.part` and put under its own name once it is whole, so that one stopped on the way leaves nothing behind. It writes over nothing it did not put there itself: where the place it would be written is a directory, or where a `<name>.part` is there already (say, from a console that was killed for good), it does not start, and that file is to be renamed or moved first.

**When the terminal is left unrestored.** Leaving, `Ctrl+C`, `SIGTERM` and a panic all give the terminal back; only what cannot be handled, such as `kill -9`, leaves it in raw mode (no echo, and nothing of what is typed can be seen). Then `reset` or `stty sane` puts it right; inside tmux, closing that session does too.

---

## 5. Environment Variables Reference

| Variable | Description | Default |
| :--- | :--- | :--- |
| `X_DISK_DATABASE_URL` | Database URL (`sqlite:`, `postgres://`, or `mysql://`) | `sqlite://x-disk.db?mode=rwc` |
| `X_DISK_MASTER_KEY` | Passphrase used to derive the AEAD master key | - |
| `X_DISK_API_TOKEN` | Token protecting API routes, WebDAV, and Web Console | - (open mode if unset) |
| `X_DISK_SERVER` | Target server base URL for CLI HTTP commands | `http://127.0.0.1:8080` |
| `X_DISK_WEB_DIR` | Directory containing built Web UI (`index.html`) | `./web/dist` if present |
| `X_DISK_CACHE_DIR` | Block read-ahead cache directory (enables cache when set) | disabled |
| `X_DISK_SMB_BIND` | SMB 2/3 listen address | disabled |
| `X_DISK_SMB_USER` | SMB account username | `x-disk` |
| `X_DISK_SMB_SHARE` | SMB share name | `x-disk` |
| `X_DISK_SMB_PASSWORD` | SMB password (falls back to `X_DISK_API_TOKEN`) | - |
| `X_DISK_SMB_READ_ONLY` | Expose SMB share read-only | `false` |
| `X_DISK_SMB_LEASES` | Enable SMB client read leases | `false` |
| `X_DISK_BIN_DIR` | Directory where the wrapper script is installed | `~/.local/bin` |
| `X_DISK_HOME` | Directory storing versioned releases and `current` symlink | `~/.local/share/x-disk` |
| `X_DISK_AUTO_UPDATE` | Enable automatic update checks in wrapper (`1` on / `0` off) | `1` |
| `X_DISK_UPDATE_INTERVAL` | Minimum seconds between automatic checks | `86400` |
| `X_DISK_VERSION` | Explicit tag to install via `install.sh` (e.g. `v0.1.0`) | latest release |
| `RUST_LOG` | Tracing filter (e.g., `info`, `x_disk_drivers=debug`) | `info` |
