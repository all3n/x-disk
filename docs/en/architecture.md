# Architecture, Protocol Gateways & Storage Drivers

[简体中文](../zh/architecture.md) | **English** · [Back to README](../../README.en.md)

This document explains `x-disk`'s four-layer one-way decoupled architecture, Spec-Driven SSOT contracts, shared write staging across protocol gateways, built-in storage drivers, and credential lifecycle management.

---

## 1. Four-Layer One-Way Architecture

`x-disk` reduces `N cloud drives × M protocols` complexity down to `N + M`, enforced continuously in CI via `./manager deps-check`:

```mermaid
flowchart TD
    Entry["Entry Layer: x-disk CLI / React + AntV Console / OS Filesystem Clients"]
    Proto["Protocol Layer: WebDAV / FUSE / SMB 2-3 / NFSv3 / Control-Plane API"]
    Core["VFS & Cache Layer: x-disk-core (Mount Router / SecretStore) + x-disk-cache (Read-Ahead / Shared Staging)"]
    Drivers["Driver Layer: x-disk-drivers (Memory / Local / S3 / Google Drive / Baidu / Quark)"]
    Spec["Contract Layer: x-disk-spec + specs/ (OpenAPI / JSON Schema / WIT / VFS Semantics)"]

    Entry --> Proto
    Proto --> Core
    Core --> Drivers
    Proto -.-> Spec
    Core -.-> Spec
    Drivers -.-> Spec
```

**Dependency Boundaries**:
- Crates may **only depend downward** on `x-disk-spec` and `x-disk-core`.
- Protocol gateways (`x-disk-proto-*`, `x-disk-api`) and storage drivers (`x-disk-drivers`) **must never depend on each other**; they interact purely through `StorageDriver` and `VfsService`.
- Runtime dependency injection and wiring converge exclusively in `crates/x-disk-cli`.

---

## 2. Workspace Crates & UI

| Component | Responsibility |
| :--- | :--- |
| `crates/x-disk-spec` | Contract types, `VfsError`, redacted `SecretString`, driver configs, and schema export |
| `crates/x-disk-core` | Async `StorageDriver` trait, `VfsService` prefix router, single-flight metadata/listing cache, `SqlSecretStore`, `StoredCredentials`, and `vfs-conformance` suite |
| `crates/x-disk-cache` | `redb`-indexed disk LRU block read-ahead cache with CRC verification, plus path-based multi-protocol `Staging` |
| `crates/x-disk-drivers` | Built-in drivers (Memory, Local, OpenDAL S3/R2, Google Drive, Baidu Netdisk, Quark Netdisk), OAuth `TokenManager`, and proxy builder |
| `crates/x-disk-proto-webdav` | Async WebDAV gateway (`OPTIONS`/`PROPFIND`/`PROPPATCH`/`LOCK`/`UNLOCK`/`COPY`/`MOVE`/`Range`/`302` direct links) |
| `crates/x-disk-proto-fuse` | Cross-platform FUSE gateway (`unifuse`: Linux `rfuse3`, macOS `macFUSE`, Windows `WinFsp`) |
| `crates/x-disk-proto-smb` | Pure Rust SMB 2/3 gateway (`smb-server` + optional `smb-discovery` mDNS) built over shared staging |
| `crates/x-disk-proto-nfs` | Pure Rust loopback NFSv3 gateway (`nfsserve`) built over shared staging |
| `crates/x-disk-api` | Axum + Utoipa control-plane API, SSE metrics & credential event stream, system monitor, and static `web/dist` hosting |
| `crates/x-disk-cli` | Main `x-disk` binary (`serve`, `mount`, HTTP CLI, spec export, macOS protocol fallback mounting) |
| `web/` | React + TypeScript + Ant Design + AntV (G2 / S2) console dynamically rendering driver forms from `/api/v1/drivers/schemas` |

---

## 3. Spec-Driven SSOT Contracts

Everything under `specs/` is the Single Source of Truth (see [AGENTS.md](../../AGENTS.md)):

- [specs/contracts/vfs-semantics.md](../../specs/contracts/vfs-semantics.md): VFS error mapping, WebDAV lock semantics, `read_range` invariants, origin/cookie isolation, cache & staging behavior, FUSE/SMB/NFS/protocol mount rules, and credential lifecycle.
- [specs/openapi/control-plane.yaml](../../specs/openapi/control-plane.yaml): Validated at compile time by `utoipa` in `x-disk-api`.
- [specs/schemas/driver-config.json](../../specs/schemas/driver-config.json): Exported via `schemars` from `x-disk-spec` to drive dynamic frontend forms.
- [specs/wit/storage-driver.wit](../../specs/wit/storage-driver.wit): WIT ABI contract prepared for upcoming WASM Component plugins.

---

## 4. Protocol Gateways & Shared Write Staging

| Gateway | Entrypoint | Write Path | Read Path | Best Fit |
| :--- | :--- | :--- | :--- | :--- |
| **WebDAV** | `x-disk serve` / `mount --via webdav` | Streaming `PUT`, `LOCK`/`UNLOCK` | Optional `302` direct link or Proxy Stream | Cross-platform WebDAV clients, browsers, sync tools |
| **FUSE** | `x-disk mount --via fuse` | Local temporary spool file uploaded on flush/close | Proxy Stream + block read-ahead cache | Native OS filesystem access (requires FUSE driver) |
| **SMB 2/3** | `x-disk serve --smb-bind` / `mount --via smb` | Shared `Staging` layer flushed on idle/close | Proxy Stream + block read-ahead cache | Finder, Windows Explorer, driverless macOS mounts |
| **NFSv3** | `x-disk mount --via nfs` | Shared `Staging` layer flushed on idle/close | Proxy Stream + block read-ahead cache | Rootless loopback mounting on macOS |

### Shared Staging Consistency

Files modified via FUSE, SMB, or NFS may temporarily live in local staging before reaching upstream storage. `VfsService` queries registered `StagedView` instances so every gateway (including WebDAV and API listings) observes consistent metadata and content, and coordinates deletes/renames/unmounts cleanly so deleted files never reappear.

### Dual-Path Read Routing & Noise Interception

- Object stores supporting presigned URLs (such as S3/R2) can serve `302` redirects for WebDAV `GET`/`HEAD` when `--enable-direct-link` is enabled.
- Drivers requiring custom headers (Baidu `User-Agent`, Quark `Referer`/`Cookie`) and random/seek reads (FUSE/SMB/NFS) route through **Proxy Stream + `x-disk-cache` block read-ahead**, while `VfsService` intercepts macOS `._*` and `.DS_Store` probes before they reach cloud APIs.

---

## 5. Built-In Drivers & Credential Lifecycle

| Driver | Authentication & Key Mechanics | Proxy Support | `set_mtime` |
| :--- | :--- | :--- | :--- |
| **Memory** | In-memory virtual filesystem (demo/testing) | - | Yes |
| **Local** | Host directory mapping with canonicalization and symlink escape checks | - | Yes |
| **S3 / Cloudflare R2** | AccessKey / SecretKey, optional `302` presigned direct links | Yes | No |
| **Google Drive** | OAuth 2.0 `TokenManager` proactive renewal & Refresh Token rotation | Yes | No |
| **Baidu Netdisk (`xpan`)** | OAuth 2.0 + fixed `User-Agent` + concurrent chunked Range reads | Yes | No |
| **Quark Netdisk** | Cookie heartbeat probe + `Set-Cookie: __puus` rotation capture + desktop UA | Yes | No |

### Encryption at Rest & Hot-Rebuild

1. **AEAD Encryption**: All secrets, mount configurations, and proxy passwords are encrypted using an `XChaCha20Poly1305` key derived from `X_DISK_MASTER_KEY` and persisted in SQLite, PostgreSQL, or MySQL. Logs and errors strictly redact credentials.
2. **Rotation Persistence**: Whenever Google Drive / Baidu rotates a `refresh_token`, or Quark returns a fresh `__puus` cookie, `StoredCredentials` atomically writes the rotated value back into either the referenced `secret://<key>` or the stored mount configuration.
3. **Secret Hot-Rebuild**: Updating a secret via Web UI or `x-disk secret set` probes dependent mounts and atomically swaps them using mount generation checks—leaving existing mounts running untouched if the cloud provider refuses the new credential.

---

## 6. Milestone Status & Roadmap

- **Phases 1–3 Completed**: Contracts, async VFS, block read-ahead & shared write staging, WebDAV / FUSE / SMB 2/3 / NFSv3, six built-in drivers, encrypted multi-DB control plane, and React + AntV Web Console (see [2026-12-gateway-hardening-and-protocols.md](../plans/2026-12-gateway-hardening-and-protocols.md)).
- **Phase 4 (Planned)**: DLNA / UPnP-AV gateway (`x-disk-proto-dlna`), WASM Component plugin host (`x-disk-plugin-host`), and cross-platform release installers.
