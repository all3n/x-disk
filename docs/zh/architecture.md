# 架构、协议网关与存储驱动说明

**简体中文** | [English](../en/architecture.md) · [返回 README](../../README.md)

本文档介绍 `x-disk` 的四层单向解耦架构、Spec-Driven 契约体系、多协议共享写入暂存机制、内置存储驱动以及凭据生命周期管理。

---

## 1. 四层单向解耦架构

`x-disk` 将 `N 个存储源 × M 种访问协议` 降维为 `N + M`，并严格遵守单向依赖规则（由 `./manager deps-check` 在 CI 自动强制校验）：

```mermaid
flowchart TD
    Entry["入口层: x-disk CLI / React + AntV Web 控制台 / OS 文件系统客户端"]
    Proto["协议网关层: WebDAV / FUSE / SMB 2-3 / NFSv3 / Control-Plane API"]
    Core["VFS 与缓存层: x-disk-core (Mount Router / SecretStore) + x-disk-cache (块预读 / 共享写暂存)"]
    Drivers["驱动层: x-disk-drivers (Memory / Local / S3 / Google Drive / Baidu / Quark)"]
    Spec["契约层: x-disk-spec + specs/ (OpenAPI / JSON Schema / WIT / VFS 语义)"]

    Entry --> Proto
    Proto --> Core
    Core --> Drivers
    Proto -.-> Spec
    Core -.-> Spec
    Drivers -.-> Spec
```

**依赖红线**：
- 业务 Crate **只能向下依赖** `x-disk-spec` 与 `x-disk-core`。
- 协议层（`x-disk-proto-*`、`x-disk-api`）与驱动层（`x-disk-drivers`）**互不依赖**，彼此只面向 `StorageDriver` 与 `VfsService` 抽象编程。
- 运行时驱动工厂与各协议网关的组合装配统一收敛在 `crates/x-disk-cli`。

---

## 2. Workspace Crate 与前端职责

| 模块 | 职责 |
| :--- | :--- |
| `crates/x-disk-spec` | 契约类型、`VfsError` 错误枚举、`SecretString` 脱敏包装、驱动配置结构体与 Schema 导出 |
| `crates/x-disk-core` | 异步 `StorageDriver` Trait、`VfsService` 最长前缀路由、单飞目录/元数据缓存、`SqlSecretStore`、`StoredCredentials` 与 `vfs-conformance` 合规套件 |
| `crates/x-disk-cache` | 磁盘 LRU 分块预读缓存（`redb` 索引 + CRC 校验）与多协议共享写入暂存层（`Staging`） |
| `crates/x-disk-drivers` | 内置驱动（Memory、Local、OpenDAL S3/R2、Google Drive、Baidu、Quark）、统一 OAuth `TokenManager` 与出站代理构建器 |
| `crates/x-disk-proto-webdav` | 异步 WebDAV 网关（`OPTIONS`/`PROPFIND`/`PROPPATCH`/`LOCK`/`UNLOCK`/`COPY`/`MOVE`/`Range`/`302` 直链） |
| `crates/x-disk-proto-fuse` | 跨平台 FUSE 网关（基于 `unifuse`：Linux `rfuse3` / macOS `macFUSE` / Windows `WinFsp`） |
| `crates/x-disk-proto-smb` | 纯 Rust SMB 2/3 网关（`smb-server` + 可选 `smb-discovery` mDNS），共享写暂存与无驱动挂载 |
| `crates/x-disk-proto-nfs` | 纯 Rust 回环 NFSv3 网关（`nfsserve`），构建在共享写暂存层之上 |
| `crates/x-disk-api` | Axum + Utoipa 控制面 API、SSE 实时监控/凭据事件流、系统指标采集与静态托管 `web/dist` |
| `crates/x-disk-cli` | 主可执行入口 `x-disk`（`serve` / `mount` / HTTP 管理客户端 / 契约导出 / macOS 协议回退挂载） |
| `web/` | React + TypeScript + Ant Design + AntV (G2 / S2) 控制台，基于 `/api/v1/drivers/schemas` 动态渲染驱动表单 |

---

## 3. Spec-Driven（契约驱动）体系

`specs/` 是整个系统的单一事实来源（SSOT），详见 [AGENTS.md](../../AGENTS.md)：

- [specs/contracts/vfs-semantics.md](../../specs/contracts/vfs-semantics.md)：定义 VFS 错误码映射、WebDAV 锁语义、`read_range` 边界、同源与 Cookie 隔离、缓存与写暂存、FUSE / SMB / NFS / 协议挂载与凭据生命周期语义。
- [specs/openapi/control-plane.yaml](../../specs/openapi/control-plane.yaml)：由 `x-disk-api` 在编译期通过 `utoipa` 校验导出。
- [specs/schemas/driver-config.json](../../specs/schemas/driver-config.json)：由 `x-disk-spec` 通过 `schemars` 导出；Web 控制台根据它动态生成驱动表单。
- [specs/wit/storage-driver.wit](../../specs/wit/storage-driver.wit)：为后续 WASM Component 插件生态预留的 ABI 契约。

---

## 4. 协议网关与共享写入暂存

| 协议网关 | 触发入口 | 写入机制 | 读路由策略 | 适用场景 |
| :--- | :--- | :--- | :--- | :--- |
| **WebDAV** | `x-disk serve` / `mount --via webdav` | 直接流式上传（`PUT`），支持 `LOCK`/`UNLOCK` | 可选 `302` 直链或 Proxy Stream | 跨平台 WebDAV 客户端、浏览器、自动化同步 |
| **FUSE** | `x-disk mount --via fuse` | 经本地临时暂存文件，flush/close 整体上传 | 强制 Proxy Stream + 块预读缓存 | 宿主机原生文件系统交互（需 FUSE 驱动） |
| **SMB 2/3** | `x-disk serve --smb-bind` / `mount --via smb` | 经共享 `Staging` 暂存层按路径协同后回写 | 强制 Proxy Stream + 块预读缓存 | macOS Finder / Windows 资源管理器 / 无内核驱动挂载 |
| **NFSv3** | `x-disk mount --via nfs` | 经共享 `Staging` 暂存层空闲回写 | 强制 Proxy Stream + 块预读缓存 | macOS 免 `sudo` 协议挂载 |

### 共享暂存层 (`Staging`) 的一致性语义

FUSE / SMB / NFS 写入或修改的文件可能尚未回写到远端云盘，此时 `VfsService` 通过注册的 `StagedView` 让所有入口（含 WebDAV、控制台文件列表、其他协议客户端）看到与本地暂存一致的文件视图；在发生跨文件/目录 `rename`、`delete` 或 `unmount` 时，VFS 会先协调 `Staging` 挂起或清理对应暂存项，避免"已删文件复活"或"改名丢失"。

### 双路径读路由与分块预读

- 支持预签名直链的对象存储（如 S3/R2）在 WebDAV `GET`/`HEAD` 且开启 `--enable-direct-link` 时优先返回 `302` 直链。
- 需要注入私有请求头（如百度 `User-Agent`、夸克 `Referer`/`Cookie`）以及 FUSE/SMB/NFS 随机读场景统一走 **Proxy Stream + `x-disk-cache` 块预读缓存**，并由 `VfsService` 在边界拦截 macOS Finder 的 `._*` 与 `.DS_Store` 探测请求，避免打爆云盘 API 配额。

---

## 5. 内置驱动与凭据生命周期

| 驱动 | 鉴权与关键机制 | 代理支持 | 修改时间 (`set_mtime`) |
| :--- | :--- | :--- | :--- |
| **Memory** | 内存虚拟盘（用于演示/测试） | - | 支持 |
| **Local** | 宿主机目录映射（校验路径规范化与防符号链接逃逸） | - | 支持 |
| **S3 / Cloudflare R2** | AccessKey / SecretKey，支持可选 `302` 预签名直链 | 支持 | 不支持 |
| **Google Drive** | OAuth 2.0 `TokenManager` 自动提前续期与 Refresh Token 轮换 | 支持 | 不支持 |
| **百度网盘 (`xpan`)** | OAuth 2.0 + 固定 `User-Agent` + 多分片并发 Range 读取 | 支持 | 不支持 |
| **夸克网盘** | Cookie 心跳探测 + `Set-Cookie: __puus` 轮换吸收 + 桌面端 UA | 支持 | 不支持 |

### 凭据加密与热更新流程

1. **静态加密**：用户托管的密钥、`Mount` 配置及代理密码均通过主密钥派生的 `XChaCha20Poly1305` AEAD 加密落盘于 SQLite / PostgreSQL / MySQL，日志与错误文本中强制脱敏。
2. **轮换自动写回**：当 Google Drive / 百度网盘轮换 `refresh_token`，或夸克返回新的 `__puus` Cookie 时，驱动通过 `StoredCredentials` 写回 `secret://<key>` 对应密钥或挂载配置，重启后仍保持最新凭据。
3. **密钥更新热重建**：通过控制台或 `x-disk secret set` 更新密钥时，控制面会探测引用该密钥（或绑定代理密码）的挂载；若新凭据有效或不可探测，则按挂载代际（generation）安全热重建；若云盘明确拒绝新凭据，则保留原运行中挂载并给出提示。

---

## 6. 当前演进阶段

- 已完成 **Phase 1–3**：契约骨架、异步 VFS、缓存与写入暂存层、WebDAV / FUSE / SMB 2/3 / NFSv3、六大内置驱动、加密多数据库控制面与 React + AntV Web 控制台（详见近期实现计划 [2026-12-gateway-hardening-and-protocols.md](../plans/2026-12-gateway-hardening-and-protocols.md)）。
- 后续 **Phase 4** 规划方向（尚待落地）：DLNA / UPnP-AV 媒体服务（`x-disk-proto-dlna`）、WASM Component 插件宿主（`x-disk-plugin-host`）与三端发布安装器。
