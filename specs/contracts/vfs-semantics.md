# x-disk VFS 语义与合规契约 (VFS Semantics Contract)

本文档定义 `x-disk-core` 虚拟文件系统（VFS）及所有内置驱动、`WASM Component` 插件必须遵守的行为语义规范，也是 `vfs-conformance` 测试套件的验收基准。

## 1. 规范路径规则 (Canonical Path Rules)

1. 所有 VFS 路径必须以 `/` 开头（绝对路径），除根目录 `/` 外不得以 `/` 结尾。
2. 连续斜杠（如 `//a///b`）必须在解析期折叠为单斜杠（`/a/b`）。
3. 路径段中严禁出现 `.`、`..`、NUL 字节（`\0`）或反斜杠 `\` 越界段；任何包含路径穿越或非法字符的输入必须返回 `VfsError::InvalidPath`。
4. 挂载路由采用**最长前缀匹配**（Longest-Prefix Match），驱动仅接收剥离挂载前缀后的相对根路径（例如挂载在 `/local` 下访问 `/local/docs/a.txt` 时，驱动收到 `/docs/a.txt`），返回的 `EntryMeta.path` 由 `VfsService` 统一重写回全局虚拟路径。

## 2. 统一错误码与 HTTP/WebDAV 状态映射

| `VfsError` 变体 | `code()` 标识 | HTTP / WebDAV 状态码 | 典型触发场景 |
| :--- | :--- | :--- | :--- |
| `NotFound` | `VFS_NOT_FOUND` | `404` | 目标路径不存在或命中 OS 噪音拦截 |
| `AlreadyExists` | `VFS_ALREADY_EXISTS` | `409` | `mkdir` 目标目录已存在 |
| `IsADirectory` | `VFS_IS_A_DIRECTORY` | `409` | 对目录执行 `read_range` / `write` |
| `NotADirectory` | `VFS_NOT_A_DIRECTORY` | `409` | 对文件执行 `list` 或以其作为父目录 |
| `PermissionDenied` | `VFS_PERMISSION_DENIED` | `403` | 只读挂载或凭据权限不足 |
| `InvalidPath` | `VFS_INVALID_PATH` | `400` | 空路径、非 `/` 开头、含 `..` 或 `\0` |
| `InvalidRange` | `VFS_INVALID_RANGE` | `416` | `ReadRange.offset` 超出或越界 |
| `RateLimited` | `VFS_RATE_LIMITED` | `429` | 上游云盘限流，附带可选 `retry_after_secs` |
| `AuthExpired` | `VFS_AUTH_EXPIRED` | `401` | OAuth Token / Cookie 失效 |
| `Unsupported` | `VFS_UNSUPPORTED` | `501` | 驱动不支持该能力 |
| `Backend` | `VFS_BACKEND_ERROR` | `502` | 上游网络或云盘接口异常 |
| `Internal` | `VFS_INTERNAL_ERROR` | `500` | 内部状态或序列化错误 |

## 3. 幂等性与读写边界

- **`stat("/")`**：任何合规驱动必须支持对自身根路径 `/` 返回 `EntryKind::Directory` 元数据。
- **`mkdir(path)`**：父目录必须存在（否则返回 `NotFound` 或 `NotADirectory`）；目标若已存在（无论文件或目录），必须返回 `VfsError::AlreadyExists`。
- **`write(path, data)`**：默认覆盖写入文件并创建/更新元数据；若目标路径是已存在目录，返回 `IsADirectory`；若父目录不存在，返回 `NotFound`。
- **`read_range(path, range)`**：
  - `range.offset == 0 && range.length == None` 表示读取全文（空文件返回空 `Bytes`）。
  - 若 `range.offset > file_size`（或非空读时 `range.offset >= file_size` 且 `file_size > 0`），返回 `VfsError::InvalidRange`。
  - 若 `range.offset + len > file_size`，返回截断至 `file_size` 的有效字节切片。
- **`delete(path)`**：删除已存在的文件或空/递归目录；删除不存在的路径返回 `VfsError::NotFound`；禁止删除根目录 `/`。

## 4. 操作系统文件语义边界拦截

- **macOS Finder 噪音拦截**：任意路径段为 `.DS_Store` 或以 `._` 开头（AppleDouble 扩展属性）的请求，**必须在 `VfsService` 边界直接短路返回 `VfsError::NotFound`**，严禁穿透到底层驱动触发云端 API 请求。
- **Windows 语义预留**：`DriverCapabilities.case_insensitive` 标明后端大小写敏感性，供上层 SMB3 / FUSE 网关按需做名称解析与锁适配。

## 5. 双路径读路由 (Dual-Path Read Routing)

- 当协议入口允许直链（如 WebDAV 客户端 / Web 控制台下载）且驱动 `direct_link(path)` 返回签名 URL 时，`VfsService::resolve_read_route` 返回 `ReadRoute::DirectUrl`（HTTP 层可响应 `302 Found`）。
- 当需要注入私有头（Referer / Cookie / User-Agent）、走本地分块缓存，或位于 FUSE / SMB3 随机读路径时，强制返回 `ReadRoute::ProxyStream`，经 `read_range` 通道服务。

## 6. `vfs-conformance` 合规校验清单

所有存储驱动在合入前必须通过 `x_disk_core::conformance::run_conformance_suite`：
1. 根目录 `stat("/")` 返回目录属性
2. `mkdir` 创建目录与重复创建返回 `AlreadyExists`
3. `write` 写入内容、`stat` 校验字节长度与类型
4. `read_range` 全文读取、子区间读取与越界 `InvalidRange`
5. `list` 列举目录条目名称与属性一致性
6. `delete` 删除文件与目录后再次 `stat` 返回 `NotFound`

## 7. 控制面动态挂载与多数据库加密存储

- **动态挂载/卸载与持久化**：控制面支持运行时 `POST /api/v1/mounts` 与 `DELETE /api/v1/mounts?path=...` 动态挂载或卸载驱动实例，并持久化到服务端配置的数据库（支持 **SQLite** 默认本地库、**PostgreSQL** 与 **MySQL**）。挂载表变更后立即清空元数据缓存，且挂载路径冲突必须返回 `VfsError::AlreadyExists`（HTTP `409`）。
- **服务端统一凭据管理与静态加密**：控制面提供 `/api/v1/secrets`（`GET` / `PUT` / `DELETE`）管理命名凭据，支持在驱动配置中通过 `secret://<key>` 引用服务端凭据；所有敏感凭据与持久化挂载配置在写入 SQLite / PostgreSQL / MySQL 前，必须使用 `XChaCha20Poly1305` 配合独立随机 24 字节 `XNonce` 加密后落盘，严禁明文写入磁盘或在日志/API 响应中回显。
- **访问控制**：当服务端配置 `--api-token` / `X_DISK_API_TOKEN` 时，除健康检查与登录状态接口外的全部控制面接口以及 WebDAV 入口都必须校验调用方凭据，详见第 9 节。

## 8. 元数据缓存与刷新语义 (Metadata Caching & Refresh)

`VfsService` 在驱动之上维护 `stat` 与 `list` 两级 TTL 元数据缓存，所有协议入口（控制面 API、WebDAV、后续 FUSE / SMB3）共享同一份缓存：

- **新鲜窗口**：`stat` 与 `list` 共用 5 分钟 TTL（与 rclone 默认 `dir-cache-ttl` 对齐）。窗口内的重复访问（如浏览器前进/后退、WebDAV 客户端重复 `PROPFIND`）不得穿透到云端。
- **并发合并 (Single-Flight)**：同一虚拟路径上的并发冷请求必须合并为**一次**驱动调用；不同路径之间不得相互阻塞。
- **父目录列表回填**：对已缓存目录的直接子项执行 `stat` 时，直接复用该列表中的元数据（并继承列表的获取时间），不得额外触发驱动 `stat`。
- **失效与一致性**：
  - `write` / `mkdir` / `delete` 以及挂载表变更后，受影响条目（自身、父目录列表；目录删除时还包括其全部后代缓存）必须立即失效。
  - 任何在失效/变更之前发起、却在之后才返回的驱动请求，其结果**不得**写回缓存（epoch 守卫），避免把过期列表重新缓存。
- **强制刷新**：`GET /api/v1/fs/list?path=...&refresh=true` 与 `GET /api/v1/fs/stat?...&refresh=true` 必须绕过 VFS 缓存重新向后端校验；`list` 的刷新同时失效该目录整棵子树缓存。即便此刻已有同路径的普通请求在途，强制刷新也必须发起新的驱动调用，不得复用在途结果。
- **驱动缓存钩子**：强制刷新会调用驱动的 `StorageDriver::invalidate_cache()`（默认空实现），持有内部身份/元数据缓存（如网盘 `FileID ↔ Path` 映射）的驱动必须实现该钩子，保证刷新可以穿透到底层缓存。

## 9. 访问控制语义 (Access Control)

网关只有一个调用方凭据：运行方通过 `--api-token` / `X_DISK_API_TOKEN` 配置的 API Token。未配置时网关处于**开放模式**（所有入口免鉴权，仅供本机或可信网络使用）；配置后，除下列公开接口外，**所有入口都必须先校验凭据**：

- **公开接口**：`GET /api/v1/health`、`GET /api/v1/auth/status`、`POST /api/v1/auth/login`、`POST /api/v1/auth/logout`，以及 WebDAV 的 `OPTIONS`（供客户端在登录前探测能力）。
- **受保护范围**：其余全部 `/api/v1/*`（含目录列表、`stat`、指标流、挂载 / 代理 / 密钥的只读接口与 OpenAPI 文档）以及 `/dav` 下的全部方法。
- **可接受的凭据形式**（三选一）：
  1. `Authorization: Bearer <token>`；
  2. `Authorization: Basic base64(<任意用户名>:<token>)`——密码即 Token、用户名忽略，用于 Finder / 资源管理器 / rclone 等 WebDAV 客户端；
  3. 控制台登录后签发的 `HttpOnly` 会话 Cookie `x_disk_session`（值为 Token 的 SHA-256 派生值，不携带 Token 本身）。
- **未通过校验**：控制面接口返回 `401` 与 `ApiError(code = VFS_AUTH_EXPIRED)`；WebDAV 返回 `401` 并附带 `WWW-Authenticate: Basic realm="x-disk", Bearer realm="x-disk"` 质询。
- **比对方式**：Token 与会话 Cookie 的比较必须使用不因长度差异而短路的常数时间实现。
- **不受影响**：驱动直链（`302` 到预签名 URL）由后端存储自行鉴权；CORS 预检请求不要求凭据。
- **合规要求**：新增控制面接口默认受保护；只有 OpenAPI 契约中以 `security(())` 显式标注的接口才是公开接口，且必须有测试覆盖该约束。
