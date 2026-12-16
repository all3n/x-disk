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
| `AuthExpired` | `VFS_AUTH_EXPIRED` | `401` | 网关自身的鉴权没有通过：调用方的令牌或会话无效（第 9 节） |
| `CredentialExpired` | `VFS_CREDENTIAL_EXPIRED` | `502` | 云盘拒绝了自己的凭据：OAuth 令牌、refresh_token 或 Cookie 失效，需要重新授权（第 15 节） |
| `Unsupported` | `VFS_UNSUPPORTED` | `501` | 驱动不支持该能力 |
| `Backend` | `VFS_BACKEND_ERROR` | `502` | 上游网络或云盘接口异常 |
| `Internal` | `VFS_INTERNAL_ERROR` | `500` | 内部状态或序列化错误 |

**两种鉴权失败**：`401` 只表示网关自身的鉴权没有通过，客户端该做的是出示网关的令牌。云盘的凭据失效是网关上游的问题，换令牌没有用，所以回答 `502` 加 `VFS_CREDENTIAL_EXPIRED`：WebDAV 客户端不会把它当成登录问题去要密码，要重新授权的是网盘那一边（第 15 节）。

**错误文本约束**：错误文本会进入 `ApiError.message` 与日志，不得携带任何凭据。请求库的错误文本会原样附带请求地址，而百度等网盘把 `access_token`、`client_secret`、`refresh_token` 放在查询串里。因此驱动与控制面向外发起的请求失败时，错误文本只保留调用名与失败原因链，**不得携带请求地址**。

**WebDAV 类别与锁**：WebDAV 网关按类别 2 应答，支持独占写锁。锁与下面两个状态码只出现在 WebDAV 网关：

| 状态码 | 触发场景 |
| :--- | :--- |
| `412 Precondition Failed` | 请求带的 `If` 头没有一条成立；续期的令牌不在该资源上 |
| `422 Unprocessable Entity` | `LOCK` 要的是共享锁或读锁 |
| `423 Locked` | 资源被别的锁占住，或修改被锁覆盖的资源时没有出示该锁的令牌 |

- **锁表**：只在网关进程的内存里，按 VFS 路径索引，重启即清空。它只约束经 WebDAV 进来的请求，FUSE 等其他网关的写入不受它限制。
- **取锁**：`LOCK` 只接受独占写锁。`Depth` 取 `0`、`1` 或 `infinity`。目标不存在时先创建空文件再上锁，返回 `201`；目标已存在返回 `200`。两种响应都带 `Lock-Token` 头与 `lockdiscovery`。
- **有效期**：取 `Timeout` 头里的 `Second-N`，`Infinite` 与未带该头时按上限计，上限 3600 秒，到期自动失效。请求体为空的 `LOCK` 是续期，`If` 头里的令牌必须是该资源上的锁。
- **冲突**：目标已被上锁；目标的上级目录带有深度不为 `0` 的锁；或者请求的深度不为 `0` 而目标的下级已有锁。三者任一成立即返回 `423`。
- **`If` 头**：按 RFC 4918 第 10.4 节求值，对带该头的任何方法都适用。令牌条件为“该令牌的锁覆盖条件所指的资源”，实体标签条件为“该资源当前的 ETag 与之相符”；没有任何一条条件列表成立即返回 `412`。
- **写入校验**：`PUT`、`MKCOL`、`DELETE`、`MOVE`、`COPY` 影响到的资源（目标、源与目的地，以及被整体删除或移走的下级）被锁覆盖时，`If` 头里必须为该锁所能覆盖的资源出示它的令牌，否则返回 `423`。
- **`UNLOCK`**：`Lock-Token` 头与该资源上的锁相符返回 `204`，否则返回 `409`。
- **发现**：`PROPFIND` 的每个响应带 `supportedlock` 与 `lockdiscovery`；`OPTIONS` 的 `Allow` 列出 `LOCK` 与 `UNLOCK`。`LOCK` 与 `UNLOCK` 都是受保护方法。

## 3. 幂等性与读写边界

- **`stat("/")`**：任何合规驱动必须支持对自身根路径 `/` 返回 `EntryKind::Directory` 元数据。
- **目录的识别**：目录必须可由 `stat` 识别为 `EntryKind::Directory`。对象存储（S3 / R2 等）中仅由对象前缀隐含、没有 `dir/` 标记对象的目录同样是合法目录：前缀下存在对象即视为目录存在。
- **`mkdir(path)`**：父目录必须存在且是目录——父目录缺失返回 `NotFound`，父路径是文件返回 `NotADirectory`；目标若已存在（无论文件或目录），必须返回 `VfsError::AlreadyExists`；`mkdir("/")` 返回 `AlreadyExists`。底层接口无法区分“父目录缺失”与“父路径是文件”时（如百度 xpan 对二者均返回 `errno -9`），驱动必须在创建前解析父目录并给出正确的错误码。
- **`write(path, data)`**：默认覆盖写入文件并创建/更新元数据；覆盖必须**整体替换**内容，较短的新内容不得残留旧数据的尾部；返回的 `EntryMeta` 必须与随后 `stat` 的结果一致。若目标路径是已存在目录，返回 `IsADirectory`（含根目录 `/`）；父目录缺失返回 `NotFound`，父路径是文件返回 `NotADirectory`。
- **`read_range(path, range)`**：
  - `range.offset == 0 && range.length == None` 表示读取全文（空文件返回空 `Bytes`）。
  - 若 `range.offset > file_size`（或非空读时 `range.offset >= file_size` 且 `file_size > 0`），返回 `VfsError::InvalidRange`。
  - 若 `range.offset + len > file_size`，返回截断至 `file_size` 的有效字节切片；`range.offset == file_size && range.length == None` 返回空 `Bytes`。
  - 对空文件，`range.offset == 0` 的读取返回空 `Bytes`，`range.offset > 0` 返回 `InvalidRange`。
  - 对目录读取返回 `IsADirectory`，对不存在的路径返回 `NotFound`。
- **`list(path)`**：返回 `path` 的全部直接子项（不递归，顺序不作约束）；每一项的 `path` 必须是 `path` 的直接子路径、`name` 等于其文件名，`kind` 与 `size` 必须与对该项执行 `stat` 的结果一致（目录恒为 0）。对文件执行 `list` 返回 `NotADirectory`，对不存在的路径返回 `NotFound`。底层服务的列表接口不返回大小时（如 OpenDAL 的 Memory、Google Drive 列表器），驱动必须补齐（逐项 `stat`），不得把文件报告为 0 字节。
- **`delete(path)`**：删除已存在的文件或空/递归目录（目录删除必须连同全部后代）；删除不存在的路径返回 `VfsError::NotFound`；删除根目录 `/` 返回 `PermissionDenied`。
- **名称无损往返**：无需转义即可在本地磁盘使用的字符（空格、非 ASCII 字符、`+`、`%`、`&`、`?`、`'`）组成的文件名与目录名，必须在所有驱动的全部操作中保持一致，不得因 URL / 查询参数 / 表单编码而被改写。
- **缓存失效钩子**：`invalidate_cache()` 被调用后，后续 `stat` / `list` / 读取 / 变更必须反映后端的当前状态，持有内部身份或元数据缓存的驱动不得继续返回已失效的条目（见第 8 节）。
- **`write_stream(path, body, size_hint)`**：以有序字节块流写入 `path`，语义与 `write` 相同（覆盖写入、错误码），但**不得把整个对象缓冲在内存里**：驱动必须边收边传，内存占用只与分块大小和并发度相关，与对象大小无关。`size_hint` 是调用方声明的总长度（HTTP `Content-Length`），可能缺失。`body` 不借用调用方的任何数据（它是 `'static` 的），驱动可以直接把它交给 HTTP 客户端，而不必自己拉取分片。需要总长度或全量摘要才能发起上传的网盘（百度 `precreate` 的 `block_list`、夸克 `upload/pre` 的 `size`）必须先把流落到本地临时文件再分块上传，同样不得整体驻留内存。流中途失败时不得在 `path` 留下半成品：原有内容保持不变，远端的临时上传（multipart 会话等）必须中止，本地临时文件必须清理。
- **`copy(from, to)`**：在同一驱动内把**文件** `from` 复制为 `to`，由后端完成（S3 `CopyObject`、Drive `files.copy`、百度 `filemanager copy` 等），数据不得经过网关。`to` 的父目录必须存在且是目录（否则 `NotFound` / `NotADirectory`）；`to` 已存在为目录时返回 `IsADirectory`，已存在为文件时覆盖。返回 `to` 的元数据。驱动不支持时返回 `Unsupported`，由 `VfsService` 改走数据面。目录的递归复制由 `VfsService` 完成，驱动只需处理单个文件。
- **`rename(from, to)`**：在同一驱动内移动或重命名文件**或目录**，由后端完成；目的地规则与 `copy` 相同，成功后 `from` 不再存在。驱动不支持时返回 `Unsupported`，由 `VfsService` 以“递归复制后删除源”回退。
- **VFS 的复制 / 移动**：`VfsService::copy` / `rename` 接受文件或目录。源不存在返回 `NotFound`；源等于目的地是空操作；目的地位于源目录内部返回 `InvalidPath`；挂载根目录自身不可复制或移动（`PermissionDenied`）。源与目的地属于同一驱动时优先使用驱动的服务端操作，否则（跨驱动或 `Unsupported`）走数据面回退：递归列出目录、逐个复制文件，读写均以固定大小的分块进行（默认 8 MiB），内存占用与文件大小无关。目的地已存在同名目录时合并其内容；`rename` 在全部复制成功后才删除源。
- **WebDAV 入口**：`PUT` 必须把请求体以流交给 `write_stream`（不得整包缓冲）；`COPY` / `MOVE` 调用 `VfsService::copy` / `rename`，`Depth: 0` 只复制集合本身，其余按 `infinity` 递归；`GET` 的代理流以分块方式输出，不得整体读入内存。

## 4. 操作系统文件语义边界拦截

- **macOS Finder 噪音拦截**：任意路径段为 `.DS_Store` 或以 `._` 开头（AppleDouble 扩展属性）的请求，**必须在 `VfsService` 边界直接短路返回 `VfsError::NotFound`**，严禁穿透到底层驱动触发云端 API 请求。
- **Windows 语义预留**：`DriverCapabilities.case_insensitive` 标明后端大小写敏感性，供上层 SMB3 / FUSE 网关按需做名称解析与锁适配。本地目录驱动的这一项随宿主平台而定（Windows 与 macOS 默认忽略大小写，Linux 区分）：驱动实例与 `GET /api/v1/drivers/schemas` 报告的是**当前宿主**的情况。
- **契约文档与平台无关**：`specs/` 下的导出物必须是代码的纯函数，在哪个平台上导出都一字不差，否则 CI 的漂移检查不可复现。唯一随平台而变的 `case_insensitive`，在导出的 `driver-config.json` 里固定按参考平台书写，由文档顶层的 `platform` 字段标明（当前为 `linux`）。

## 5. 双路径读路由 (Dual-Path Read Routing)

- 当协议入口允许直链（如 WebDAV 客户端 / Web 控制台下载）且驱动 `direct_link(path)` 返回签名 URL 时，`VfsService::resolve_read_route` 返回 `ReadRoute::DirectUrl`（HTTP 层可响应 `302 Found`）。
- 当需要注入私有头（Referer / Cookie / User-Agent）、走本地分块缓存，或位于 FUSE / SMB3 随机读路径时，强制返回 `ReadRoute::ProxyStream`，经 `read_range` 通道服务。启用了分块预读缓存（第 10 节）时，`ProxyStream` 的读取先经过缓存再到驱动；`DirectUrl` 的读取由客户端直连云端，不经过缓存。

## 6. `vfs-conformance` 合规校验清单

所有存储驱动在合入前必须通过 `x_disk_core::conformance::run_conformance_suite`。结构化入口 `verify_conformance` 返回首个失败检查的名称与驱动的实际应答，便于定位。套件需要一个**可写**的驱动实例，只在 `/conformance-*` 路径下写入，并容忍后端已有的其他条目。检查项对应第 3 节的语义：

1. **根目录与拒止操作**：`stat("/")`、`list("/")` 成功；对 `/` 的读取与写入返回 `IsADirectory`，`mkdir` 返回 `AlreadyExists`，`delete` 返回 `PermissionDenied`。
2. **缺失路径**：对不存在路径的 `stat` / `read_range` / `list` / `delete` 返回 `NotFound`；在缺失的父目录下 `mkdir`、`write` 返回 `NotFound`。
3. **目录**：`mkdir` 创建目录且元数据正确；重复创建或覆盖已有文件返回 `AlreadyExists`；在文件之下 `mkdir`、`write` 返回 `NotADirectory`；向目录 `write` 返回 `IsADirectory`；支持嵌套创建。
4. **文件读写**：`write` 返回的元数据与随后的 `stat` 一致；全文读取与区间读取逐字节一致；跨 EOF 的区间读取截断至 EOF；从 EOF 起的开放读取返回空、带长度的读取返回 `InvalidRange`；越过 EOF 返回 `InvalidRange`；覆盖写入整体替换内容；空文件的读写边界；读取目录返回 `IsADirectory`。
5. **大对象与并发**：跨多个 I/O 分块的对象（256 KiB）在单分块内、跨分块边界与全文读取时逐字节一致，8 个并发区间读取各自正确。
6. **列表**：目录内容的 `kind` / `size` 精确一致；空目录返回空列表；每一项的路径是目录的直接子路径且与 `stat` 一致；对文件 `list` 返回 `NotADirectory`。
7. **删除**：删除文件后 `stat` / `read_range` 为 `NotFound` 且列表不再包含；重复删除返回 `NotFound`；删除非空目录后其自身与后代文件的 `stat` 均为 `NotFound`，对其 `list` 为 `NotFound`；套件创建的条目全部清理干净。
8. **特殊名称**：含空格、非 ASCII 字符与 `+`、`%`、`&`、`?` 的文件名、目录名在 `write` / `mkdir` / `stat` / `read_range` / `list` / `delete` 中无损往返。
9. **缓存失效**（第 8 节）：`invalidate_cache()` 之后 `stat` 与 `list` 仍与后端一致。

可选的扩展套件（`verify_streaming_conformance`、`verify_copy_move_conformance`）覆盖实现了对应能力的驱动：

10. **流式写入**：以远小于对象的分块流写入跨多个 I/O 分块的对象，内容逐字节一致；流中途出错时 `path` 既没有半成品、原有内容也保持不变。
11. **服务端复制 / 移动**：复制文件后源与目的地内容逐字节一致；覆盖已存在的目的地；移动文件与目录后源消失、后代随之移动；源缺失 `NotFound`、目的地父目录缺失 `NotFound`、目的地是目录 `IsADirectory`。

内置驱动的接入方式：

| 驱动 | 合规测试 | 后端 |
| :--- | :--- | :--- |
| Memory | `crates/x-disk-drivers/tests/conformance.rs` | 进程内 |
| Local | 同上 | 临时目录 |
| OpenDAL Memory | 同上 | OpenDAL 内存服务 |
| S3 / R2 | `s3::conformance::s3_driver_passes_vfs_conformance` | 本地有状态 S3 mock：ListObjectsV2、HEAD、GET Range、PUT、DeleteObject(s)、multipart、CopyObject |
| Google Drive | `gdrive::tests::gdrive_driver_passes_vfs_conformance` | 本地有状态 Drive API mock：files.list / get、`alt=media`、multipart / media / resumable 上传会话、`files.copy`、`files.update` |
| 百度网盘 | `baidu::conformance::baidu_driver_passes_vfs_conformance` | 本地有状态 xpan mock：list、filemetas + dlink、precreate / superfile2 / create、filemanager（delete / copy / move） |
| 夸克网盘 | `quark::conformance::quark_driver_passes_vfs_conformance` | 本地有状态 Web API mock：sort、download、upload pre / PUT / finish、mkdir、delete、rename、copy / move 任务与 task 轮询 |

云盘驱动的 mock 必须是**有状态的**（真实维护文件树：写入可读回、列表反映变更、删除连带后代），并额外覆盖一条带外变更用例——后端被其他客户端修改后调用 `invalidate_cache()`，驱动的 `stat` / `mkdir` 必须反映该变更。实现了扩展套件的驱动（S3、Google Drive、百度网盘、夸克网盘）另外以 mock 的请求记录证明两件事：上传的分片在请求体结束之前就已经到达后端（流式转发而非整体缓冲），以及服务端复制 / 移动期间没有任何一次下载请求（数据不经过网关）。套件自身由 `suite_rejects_a_driver_that_violates_the_contract` 自检：注入已知违规的驱动必须以对应的检查名被拒绝。CI（`.github/workflows/ci.yml`）在每次推送与 Pull Request 上运行 `./manager check`，并校验 `spec export` 不产生差异。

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

**浏览器同源隔离（Browser Same-Origin Isolation）**：控制台与 `/dav` 同源，控制台令牌存放于 `sessionStorage`，会话 Cookie 由浏览器自动携带。网盘里的文件内容由 `/dav` 在控制台的源下提供，不得在该源下作为页面执行：

- `/dav` 的 `GET` / `HEAD` 文件响应一律携带 `X-Content-Type-Options: nosniff`，浏览器只按响应声明的 `Content-Type` 解释内容。
- 声明类型会被浏览器当作页面执行、或可以转化为页面的文件（`text/html`、`application/xhtml+xml`、`image/svg+xml` 以及一切 `xml` 结尾的类型），**按响应的 `Content-Type` 判定、与文件名无关**，一律改为下载：`Content-Disposition: attachment` 并附 `Content-Security-Policy: sandbox`。
- 图片、音视频、PDF 等其余类型保持内联，控制台的预览不受影响；`?download=1` 的行为不变（任何类型都强制下载）。
- 走 `302` 直链的读取由后端存储所在的源提供内容，不在控制台的源内。
- 控制台自身的静态响应携带 `X-Content-Type-Options: nosniff`、`Content-Security-Policy: frame-ancestors 'none'` 与 `Referrer-Policy: no-referrer`，不得被任何页面嵌入。
- 日志只记录请求方法与路径，不记录 `Authorization` 与 `Cookie` 请求头的值。

## 10. 分块预读缓存 (Block Read-Ahead Cache)

分块预读缓存（`x-disk-cache`）是包装任意 `StorageDriver` 的装饰器，由守护进程在装配时插入到 `VfsService` 与云盘驱动之间（`VfsService → ReadAheadCache → 驱动`）。协议层与驱动层都不感知它的存在；装饰器对外仍是一个 `StorageDriver`。

- **启用方式**：默认关闭。守护进程以 `--cache-dir <DIR>` 启用，可选 `--cache-size`（默认 1 GiB）、`--cache-block-size`（默认 4 MiB）、`--cache-read-ahead`（默认 3 个块）、`--cache-ttl`（默认 30 s）。本地目录与内存驱动不经过缓存。
- **分块**：文件按固定大小 `B` 切块，块 `i` 覆盖字节 `[i·B, min((i+1)·B, size))`。
- **读请求**：`read_range(path, range)` 的错误语义（`NotFound`、`IsADirectory`、`InvalidRange`、EOF 截断、空文件）与被包装驱动完全一致：对目录、缺失路径与越界的读取，装饰器不自行应答，而是把原请求原样转交被包装驱动。命中的块由缓存给出，未命中的块向驱动读取后写入缓存。
- **预读**：一次未命中的块若紧接该文件上一次访问的块，或是该文件的首次访问，视为顺序读：向驱动**一次**读取 `1 + read_ahead` 个块并逐块写入缓存；其余情况只读取所需的块。对同一块的并发未命中合并为一次驱动读取。
- **内存**：单次读取在内存中持有的数据不超过一个预读窗口（`(1 + read_ahead)·B`），与文件大小无关。
- **标识与失效**：缓存块以（驱动 id、路径、文件标识、块号）为键，文件标识由 `size`、`modified_at_ms` 与 `etag` 组成，键不随进程重启变化，因此上一轮存下的块在重启后仍可命中。经网关发生的 `write` / `write_stream` / `copy` / `rename` / `delete` 无论成败，都立即丢弃受影响路径的文件状态与块（路径是目录时，连同其全部已缓存后代）；一次读取进行途中路径被改动，该次读回的块不入库，已入库的随即删除。由此，即使新内容的标识（大小、修改时间、ETag）恰好与被替换的完全相同，旧块也不会被当成新内容给出。其他客户端直接改云端（带外修改）的可见性是有界的：每个文件至多每 `cache-ttl` 向驱动重新 `stat` 一次，标识一变即丢弃旧块；`invalidate_cache()` 立即丢弃全部文件状态。
- **磁盘 LRU**：块内容存放在缓存目录下的分片目录里，`redb` 索引记录每块的大小、最近访问时间与内容的 CRC-32；占用超过 `cache-size` 时淘汰最久未使用的块，不论它属于哪个文件。新块先写临时文件，换名与提交索引在同一步完成；读回时校验长度与 CRC，不符即丢弃并按未命中处理。启动时清扫没有索引的孤儿文件并重新核算占用。
- **旁路与降级**：`direct_link` 原样透传。缓存自身的任何故障（目录不可写、索引损坏、文件读写失败）只记录日志并退回驱动读取，绝不让一个读请求因缓存而失败；缓存目录在启动时打不开时同样只记错误，并以直通方式运行；连续失败达到阈值后缓存停止参与读取，直到进程重启。
- **可观测性**：随 `GET /api/v1/metrics/stream` 的 `block_cache` 字段发布——`enabled`、`hits`（无需另发驱动读取即可给出的块，含同一次预读窗口直接满足的块）、`misses`（触发驱动读取的块）、`bytes_served`、`bytes_read_from_driver`、`bytes_read_ahead`、`evicted_blocks`、`stored_blocks`、`stored_bytes`、`capacity_bytes`、`block_size`、`read_ahead_blocks`、`errors`；未启用时该字段缺省。
- **合规**：装饰器必须让被包装的驱动原样通过第 6 节的全部合规套件；预读窗口、失效与容量淘汰另有单元测试。

## 11. FUSE 挂载语义 (FUSE Mount)

`x-disk-proto-fuse` 把 `VfsService` 命名空间经 `unifuse`（Linux / macOS 走 rfuse3，Windows 走 WinFsp）挂载为本地目录，是 VFS 之上的薄翻译层：除下列明确列出的本地行为外，每个操作都落到 `VfsService`。`VfsError` 映射为对应 errno——`NotFound → ENOENT`、`AlreadyExists → EEXIST`、`IsADirectory → EISDIR`、`NotADirectory → ENOTDIR`、`PermissionDenied → EACCES`、`Unsupported → ENOTSUP`，其余一律 `EIO`，并把原因写入日志（挂载内的程序只看得到 `EIO`）。

暂存写入的通用规则（回写时机、对所有入口可见、命名空间变更与在途回写的先后）见第 12 节。

- **读路径**：读取一律经 `VfsService::read_range`（代理流；启用分块预读缓存时先命中缓存），不使用直链。起始于文件末尾或之后的读取返回空，不报错。
- **写入暂存 (Staged Write)**：对象存储只能整体替换对象，所以文件在句柄上第一次被写时，先把当前内容以固定分块（8 MiB）拉取到本地暂存文件，写请求落在暂存文件上；`flush` / `fsync` / `release` 时把暂存内容以 `write_stream` 整体上传。内存占用与文件大小无关。首次改写已有的大文件必须先完整拉取，耗时与文件大小成正比。暂存文件放在系统临时目录的 `x-disk-fuse/` 下，句柄关闭时删除。
- **延迟创建**：`create` 不访问云端。新文件以“空的、待上传的句柄”出现，其他进程此时 `getattr` 看到的是暂存长度而不是“不存在”，同一进程的其他入口同样看得到它（第 12 节）；内容在首次 `flush` 时上传，因此建好没写就被删除的临时文件不会在云端留下对象。`mknod` 没有 `open` 跟随，立即写入空对象，目标已存在时返回 `EEXIST`。尚未上传的文件同样出现在目录列表里。
- **重命名前先上传**：`rename` 之前先把源路径（目录则含全部后代）尚未上传的内容上传完毕，应用“写完直接 rename、尚未 close”的原子保存因此不会丢数据。目标路径上已打开的句柄，在改名发生之前先结束正在进行的上传（见“脱链与跟随”）。
- **句柄之间**：同一文件的多个句柄看到同一份内容。没有暂存内容的句柄读取时，读到的是最近一次改动的句柄所暂存的内容，而不是云端旧内容；某个句柄首次写入前，先把其他句柄尚未上传的内容上传，再拉取文件，彼此的改动不会互相覆盖。
- **脱链与跟随**：文件在打开期间被 `unlink`，或被 `rename` 的目标所替换，其句柄成为孤儿——仍可读已暂存的内容，关闭时不上传，被删、被替换的文件不会“复活”。保证这一点的是先后顺序：`unlink`、`rmdir` 与 `rename` 先把受影响的句柄标为孤儿，等它们正在进行的上传结束，然后才改动命名空间；改动失败则这些句柄恢复原状，之后照常上传。句柄关闭时的最后一次上传结束之前，它一直算作打开着，删除会等它。`rename` 之后，打开的句柄跟随新路径。被删除或被改名的文件在句柄关闭前仍应答原来的名字（适配器在 `flush` 时按 `open` 那一刻的路径查询属性）：沿改名的链条跟到文件现在所在的路径，每个名字至多跟一次，改走又改回也不会让查询循环；但不出现在目录列表中，句柄关闭后即消失。
- **截断**：`truncate(n)` 作用于该路径全部已暂存的句柄。没有暂存句柄时：`n = 0` 直接写入空对象；`0 < n < size` 拉取前 `n` 字节后整体上传；`n > size` 拉取全文后以零填充。`mode` 的修改被接受但不落盘；`mtime` 的修改在驱动声明 `supports_set_mtime` 时落到网盘（本地目录的文件保留），否则接受但不落盘。文件或目录不存在时仍返回 `ENOENT`。
- **目录**：`rmdir` 遵循 POSIX——目标非空返回 `ENOTEMPTY`，不递归删除；`unlink` 目录返回 `EISDIR`，`rmdir` 文件返回 `ENOTDIR`。`rename` 把目录移到已存在的空目录上时先删除后者；目标非空返回 `ENOTEMPTY`。目录里存在尚未上传到云端的文件时，同样视为非空。
- **不可写的网盘**：驱动不支持写入时，以写方式 `open`（含带截断的只读打开）与 `create` 直接返回 `EACCES`，不会等到内容写完、`flush` 时才失败。
- **OS 噪音**：`.DS_Store` 与 `._*` 路径（第 4 节）的查找与读取在 FUSE 层直接回答 `ENOENT`；对它们的写入（`create` / `write` / `flush` / `unlink` / `rename`）被接受并丢弃；`readdir` 不列出它们。任何情况下都不触达 `VfsService` 与云端。
- **只读挂载**：`--read-only` 时文件与目录分别报告 `0444` / `0555`，所有改动请求（写、创建、删除、重命名、截断、建目录）返回 `EROFS`，并以只读方式挂进内核。
- **属主与可见范围**：条目的 uid / gid 取挂载点目录的属主（即运行命令的用户）。挂载默认只有挂载者可见；`--allow-other` 开放给其他用户后，他们拥有与挂载者相同的访问权（网关不再按用户区分权限）。
- **环境检测与降级**：挂载前先检查宿主，标准与平台实际依赖的一致——Linux 要求 `/dev/fuse` 可访问且 `fusermount3` 在搜索路径中（不论是否 root，挂载与卸载都经由它）；macOS 要求 macFUSE 的 `mount_macfuse` 存在且带 setuid 位、`/dev/macfuse*` 设备存在（缺失时先触发一次内核扩展加载，最多等 5 s 再复查）；Windows 要求 WinFsp DLL 存在且可加载（挂载前按安装路径预加载 `winfsp-x64.dll`，其平台导入为延迟加载，未装 WinFsp 时进程照常启动、其余网关不受影响）。检查不通过时立即返回，说明缺什么、怎么装，并指出 WebDAV 等网关不受影响。
- **挂载点与超时**：挂载点要求因平台而异——Linux / macOS 必须是已存在的空目录（FUSE 语义）；Windows 上 WinFsp 自己创建挂载点目录（junction 指向 WinFsp 卷，随 `DELETE_ON_CLOSE` 句柄在卸载或进程退出时删除），因此挂载点路径必须尚不存在、且落在一个已存在的目录内。平台自身的失败会立刻上报；Linux / macOS 上平台迟迟没有把文件系统挂到挂载点上（以挂载点的设备号变化为准）超过 45 s 时，同样给出明确提示后退出，而不是无限挂起。挂载建立之后不再有超时，直到被卸载；Ctrl-C 与 SIGTERM 会让 `x-disk mount` 卸载并退出。
- **已知限制（unifuse 0.3 适配层）**：内核的 `forget` 通知被忽略，已访问路径的 inode 映射在挂载期间不会因此释放；属性缓存有效期 60 s，带外修改的可见性受它与第 8 节的 5 分钟元数据缓存共同约束；不支持符号链接、硬链接与扩展属性（`ENOTSUP`）。

## 12. 写入暂存与回写语义 (Staged Write & Write-Back)

对象存储只能整体替换对象，按字节区间修改文件的入口因此不能把修改直接写到网盘：修改落在本地暂存文件上，结果再经 `write_stream` 整体上传。第 11 节的 FUSE 挂载是这样做的第一个入口，它按句柄暂存；此后按路径打开文件的入口（SMB、NFS）共用 `x-disk-cache` 里的暂存表。两者都把暂存的内容报给 VFS：下面的“对所有入口可见”与“命名空间变更与在途回写的先后”由 VFS 在 `stat`、`list`、`read_range` 与命名空间变更时统一处理，入口自己不再各记一套。凡是暂存写入的入口都遵循下面的规则，第 11 节只写 FUSE 特有的部分。WebDAV 的 `PUT` 与控制台的写入是整体替换，经 `write_stream` 直接写透，不暂存。

- **一份暂存**：同一进程内，一条路径至多一份暂存内容，所有以写方式打开它的调用方共用这一份，彼此看到对方的修改。已有文件的当前内容在第一次写入之前以固定分块（8 MiB）拉取，拉取时的长度取自网盘本身而不是元数据缓存；新建文件的暂存内容从空开始。内存占用与文件大小无关。
- **回写时机**：各入口按自己的需要决定何时上传——FUSE 在首次 `flush`；SMB 与 NFS 在创建文件时立即写入空对象，此后文件空闲（默认 2 秒没有写入）即回写一次，关闭、`fsync` 与以它为源的复制、移动之前再回写一次。无论哪种时机，回写都是一次 `write_stream` 整体上传；上传进行期间该文件的写入等待，不会产生半新半旧的对象。
- **回写失败**：失败不丢弃暂存内容。它保持未回写的状态，按同样的空闲间隔重试直到成功；关闭时的失败报告给调用方。
- **对所有入口可见**：已暂存、尚未回写的内容在同一进程的每个入口都优先于网盘上的旧内容：`stat` 报告暂存后的长度，目录列表包含尚未到达网盘的新文件，`read_range` 读出暂存的内容，这类读取不重定向到直链（直链给出的是网盘上的旧内容）。进程退出后，尚未回写的内容不能恢复。
- **命名空间变更与在途回写的先后**：`delete`，以及 `rename`、`copy`、`write` 的目的地，其下已暂存的内容在改动之前先停止回写，正在进行的上传先结束；改动成功后这些暂存内容永久作废——被删、被替换的文件不会“复活”；改动失败则恢复原状。以某条路径为源的 `rename` 与 `copy`，先把该路径（目录则含全部后代）尚未回写的内容回写完毕，复制、移动的才是应用的最终结果。`rename` 成功后，源路径下仍在使用的暂存内容跟随新路径，此后的回写落在新的名字下。
- **并发打开**：文件正在被删除（已停止回写、网盘尚未答复）期间以写方式打开它的调用方，得到的是一份新的暂存内容，不随旧文件作废。
- **容量上限**：暂存表里的文件合计不超过上限（默认 8 GiB）。会把总量推过上限的拉取与写入在动任何数据之前拒绝，返回错误文本为 `the local staging area is full` 的 `VFS_BACKEND_ERROR`；上限只约束暂存，不影响读取与写透。
- **暂存文件**：放在系统临时目录下（FUSE 为 `x-disk-fuse/`，暂存表为 `x-disk-staging/`），文件名形如 `{pid}-{seq}.part`。不再使用的暂存文件随即删除；打开暂存目录时（暂存表打开、FUSE 挂载开始）清扫目录里属于已结束进程的遗留文件（例如被强行结束的挂载留下的），属于仍在运行的进程的不动。Windows 上没有可移植的办法判断进程是否还在，不清扫。

## 13. SMB 网关语义 (SMB Gateway)

`x-disk-proto-smb` 把 `VfsService` 命名空间以 SMB 2/3 共享出去（`smb-server`，实现它的 `ShareBackend`），供系统自带的客户端当网络磁盘使用：macOS 的 Finder 与 `mount_smbfs`、Windows 的资源管理器、Linux 的 `mount.cifs`。它是 VFS 之上的薄翻译层：除下列明确列出的本地行为外，每个操作都落到 `VfsService`。`VfsError` 映射为对应的 NTSTATUS——`NotFound → STATUS_OBJECT_NAME_NOT_FOUND`、`AlreadyExists → STATUS_OBJECT_NAME_COLLISION`、`IsADirectory → STATUS_FILE_IS_A_DIRECTORY`、`NotADirectory → STATUS_NOT_A_DIRECTORY`、`PermissionDenied → STATUS_ACCESS_DENIED`、`InvalidPath → STATUS_OBJECT_NAME_INVALID`、`Unsupported → STATUS_NOT_SUPPORTED`；暂存区已满（错误文本 `the local staging area is full`）报 `STATUS_DISK_FULL`；其余一律 `STATUS_UNEXPECTED_IO_ERROR`，原因写入日志。暂存写入遵循第 12 节，这里只写 SMB 特有的部分。

- **共享与路径**：整个命名空间是一个共享（默认名 `x-disk`，`--smb-share` 可改），共享根对应 VFS 根 `/`，每个挂载是它下面的一个目录；挂载的增减立即反映，不需要重启网关。路径由 `smb-server` 先行校验（拒绝 `..`、空段与 Windows 不允许的字符），再逐段拼成 VFS 路径。共享跨多个挂载，只要有任一挂载区分大小写，共享就向客户端声明为区分大小写；声明不区分大小写的挂载由驱动自己解析名字（第 4 节）。
- **监听与认证**：默认不监听。`x-disk serve --smb-bind [ADDR]`（或 `X_DISK_SMB_BIND`）开启，不带地址时监听 `127.0.0.1:1445`。账号一组：用户名取 `--smb-user`（或 `X_DISK_SMB_USER`，默认 `x-disk`），密码只取环境变量 `X_DISK_SMB_PASSWORD`，没有设置时沿用 API 令牌（`X_DISK_API_TOKEN`）；两者都没有时 SMB 不启动并说明原因，不提供匿名访问。NTLM 认证、会话签名与加密（按客户端的要求）、登录失败限速由 `smb-server` 处理。端口 445 需要管理员权限（Linux 上可用 `net.ipv4.ip_unprivileged_port_start` 放开），因此默认用高端口；绑定非回环地址之前应确认局域网内可信。
- **读取**：一律经 `VfsService::read_range`（代理流；启用分块预读缓存时先命中缓存），不使用直链。起始于文件末尾或之后的读取返回空，不报错。客户端读自己正在写的文件时读到的是暂存的内容（第 12 节），用另一个句柄读回刚写的内容因此成立。
- **写入暂存**：以写方式打开的文件在第一次写入时取用暂存表里该路径的暂存副本——同一进程内所有入口共用这一份——`write` 落在副本上，写入留下的空洞读回为零。回写时机按第 12 节：`flush` 与关闭时，以及文件空闲 2 秒时——macOS 客户端在应用关闭文件约一分钟之后才发 `Close`，不能等到那时。回写失败的内容留在暂存表里按空闲间隔重试，关闭时的失败报告给客户端（`STATUS_UNEXPECTED_IO_ERROR`）。
- **创建与覆盖打开**：`FILE_CREATE` 立即在网盘上写入空对象，如同磁盘上的文件一创建就存在；因此建好没写就被删除的文件在网盘上短暂留下一个空对象。`FILE_OVERWRITE` 与 `FILE_OVERWRITE_IF` 覆盖已有文件时也立即把网盘上的对象清空；该路径已有的暂存副本随之截到零，正在通过别的句柄写它的调用方接着写的就是截断后的文件，如同磁盘上一样。
- **截断**：作用于该路径的暂存副本。没有暂存副本时：截到 0 直接写入空对象；其余长度先拉取再截断，同第 11 节。
- **目录**：`FILE_CREATE` 遇到已存在的目录报已存在，`FILE_OVERWRITE` 遇到目录被拒绝。删除目录要求它为空（`STATUS_DIRECTORY_NOT_EMPTY`），不递归删除；目录里存在尚未回写的文件时同样视为非空。改名时目的地已存在：未要求覆盖则报 `STATUS_OBJECT_NAME_COLLISION`，要求覆盖时只替换文件，目的地是目录则拒绝（`STATUS_ACCESS_DENIED`）。带“关闭时删除”打开的文件在最后一个句柄关闭时删除，关闭时不上传它的暂存内容。
- **删除与改名**：都经 `VfsService` 的 `delete` 与 `rename`，第 12 节的先后顺序（先停止回写、等在途上传、失败恢复、改名后暂存跟随）由 VFS 保证，被删、被替换的文件不会“复活”。
- **时间与属性**：修改时间来自驱动；`set_times` 的最后写入时间在驱动声明 `supports_set_mtime` 时落到网盘（本地目录的文件保留，rsync 这类按时间比对的工具因此不必全量重传），否则接受但不落盘。其余时间与文件属性接受但不落盘。驱动没有报告修改时间的文件，四个时间都是零。
- **文件标识**：`file_index` 由 VFS 路径散列得到，同一路径在所有句柄与目录列表里一致，改名后随之改变。网盘没有硬链接，标识与路径一一对应。
- **命名流与扩展属性**：声明为不支持。macOS 的 Finder 因此把扩展属性写进同目录的 `._*` 文件，由下一条处理。
- **OS 噪音**：`.DS_Store` 与 `._*` 路径（第 4 节）不出现在目录列表里；对它们的创建、写入、读取（空）、删除与改名（无论作为源还是目的地）一律接受，任何情况下都不触达 `VfsService` 与云端。
- **只读**：`--smb-read-only`（或 `X_DISK_SMB_READ_ONLY`）时共享以只读开放，写类请求在协议层返回 `STATUS_ACCESS_DENIED`。网盘本身不可写时，以写方式打开它下面的路径直接返回 `STATUS_ACCESS_DENIED`，不会等到内容写完才失败。
- **字节范围锁、租约与变更通知**：字节范围锁与目录变更通知由 `smb-server` 在进程内存里维护，只约束经 SMB 进来的请求，与 WebDAV 的锁、FUSE 挂载互不感知，重启即清空。租约默认关闭：持有租约的客户端在文件经别的入口或网盘本身改动之后，仍会读缓存里的旧内容，而这些改动不会打断租约；关闭后客户端只在自己打开文件期间缓存，看到的与其他入口一致（第 8 节）。`--smb-leases`（或 `X_DISK_SMB_LEASES`）打开租约，读取更快，代价就是这一条。不提供服务端复制（`COPYCHUNK`），服务器改为读取再写入。
- **停止**：服务端进程消失时，已挂载的客户端会卡住，直到服务端回到同一个地址（恢复后自动重连，原挂载可继续使用）；因此要先卸载再停止守护进程。守护进程收到停止信号时先让 SMB 的在途请求结束（最多等 2 秒）、把暂存的内容回写（最多再等 2 秒），然后退出。

## 14. 协议挂载语义 (Protocol Mount)

`x-disk mount <目录> --via auto|fuse|webdav|smb|nfs` 让没有内核驱动（macFUSE、WinFsp、FUSE 3），或驱动加载不了的机器也能把网盘挂到本地目录：协议网关在 `x-disk mount` 这个进程里启动，只监听回环地址，由系统自带的网络文件系统客户端挂上，随挂载结束而停止。它与 `x-disk serve` 的局域网共享（第 13 节）无关，也不需要那边的任何配置。

- **路线选择**：`fuse` 只走 FUSE（第 11 节），环境不满足时照旧给出检测提示并以失败退出；`webdav`、`smb`、`nfs` 只走对应的协议，不看 FUSE 环境；`auto`（默认）先做 FUSE 环境检测，满足就走 FUSE，不满足时改走协议并在日志里说明原因。`auto` 改走协议时：macOS 用 SMB（系统客户端能带上凭据，网关也支持字节范围锁；NFS 没有锁与鉴权，排在它后面）；Linux 与 Windows 的协议挂载尚未支持，这两个平台上 `auto` 等于 `fuse`。
- **平台**：macOS 自带 `mount_webdav`、`mount_smbfs` 与 `mount_nfs`，都不需要 sudo。Windows（`net use`）与 Linux 的挂载命令尚未验证，这些平台上 `--via webdav`、`--via smb`、`--via nfs` 直接说明“尚不支持”并退出。
- **挂载点**：已存在的空目录，与 FUSE 相同。只对挂载者可见；`--allow-other` 只对 `fuse` 有意义，与其他路线一起给出时被拒绝。
- **凭据**：协议网关以 `x-disk mount` 每次运行时随机生成的口令为凭据。它只在这个进程存活期间有效，进程退出即作废；日志里不出现它，也不使用 API 令牌（`X_DISK_API_TOKEN`）或任何云盘凭据。它经系统挂载命令的参数交给客户端，所以挂载命令运行的那一小段时间里，本机的进程列表看得到它。两条协议用它的方式不同：
  - SMB：网关以它为账号 `x-disk` 的密码，`mount_smbfs` 从地址里取得。挂载表里只有账号、地址与共享名，没有密码；本机其他进程要访问网关仍需出示它。
  - NFS：NFSv3 在这里没有鉴权（第 16 节），网关不给也不需要凭据；`mount_nfs` 以 `port` 与 `mountport` 指到网关的同一个回环端口，并以 `nolocks` 挂载（网关不实现 NLM）。挂载期间本机任何进程都能连上这个端口读写网盘——回环地址是唯一的边界。
  - WebDAV：macOS 的 `mount_webdav` 不接受地址里的用户名与密码，只从钥匙串或交互提问取凭据，所以网关不设在固定的 `/dav` 下，也不设鉴权，只在一个随机的路径下提供（`/dav-<口令>`），这个进程里没有别的入口。路径就是凭据，而挂载表里登记着这个地址：实测 macOS 登记时少了末尾两个字符，补上它最多 256 次尝试。也就是说挂载期间本机任何进程都能访问网盘——这是 macOS 这个客户端的限制，介意的话用 `--via smb`。
- **文件语义**：走哪条协议就是哪条协议的语义，回写时机、锁、时间与属性都以该协议为准。经 WebDAV 写入是写透的（第 2、12 节），经 SMB 与 NFS 写入先暂存，`flush`、关闭或空闲 2 秒时回写（第 13、16 节）。`.DS_Store` 与 `._*` 不会落到网盘上。
- **只读**：`--read-only` 时两条路线都以只读方式挂进系统，SMB 网关同时以只读开放；写入在客户端就被拒绝。
- **结束**：Ctrl-C 或 SIGTERM 时先卸载再停止协议网关——网关先于挂载消失会让挂载卡死。刚挂上就卸载可能暂时报“忙”，会重试，仍不行则强制卸载；实在卸不掉时网关继续运行并说明原因，等挂载被卸掉（例如手工 `umount -f`）再退出。目录被别的途径卸载（例如手工 `umount`）时，`x-disk mount` 察觉后自行退出。

## 15. 凭据生命周期 (Credential Lifecycle)

网盘的凭据有两类：能续期的 OAuth 令牌（百度网盘、Google Drive），和不能续期的 Cookie（夸克网盘）。本节说的是它们在网关里的行为。云盘拒绝了自己的凭据时，错误是 `CredentialExpired`（第 2 节），不是调用方的 `401`。

- **开始**：驱动的后台工作从它被挂载时开始，不是从它被构造时开始：VFS 在挂载与重挂载时调用 `StorageDriver::start`。令牌驱动一挂上就取第一个令牌，夸克一挂上就探测一次 Cookie。卸载或重挂载替换下来的驱动，它的后台任务随之结束。
- **取令牌**：访问令牌缓存在内存里，离到期不足 60 秒时不再交出，下一次索取时续期；寿命不足 4 分钟的令牌在最后四分之一里不再交出。同一驱动的续期一次只做一个，并发的索取等那一个的结果。
- **提前续期**：令牌寿命走过四分之三时后台主动续期，请求不必等一次 OAuth 往返。续期失败时按退避重试：先等 2 秒，每次加倍，最长 5 分钟。网盘明确拒绝 refresh_token 时不再重试，直到挂载被重新授权并重建。
- **被拒后重试**：网盘因为令牌拒绝了某个请求（HTTP 401，或响应体里的鉴权错误码）时，令牌作废并续期，该请求用新令牌重发一次，调用方看不到那次失败。被拒的请求没有被处理过，所以写请求也一样重发。
- **瞬态故障重试**：读请求遇到 HTTP 429、408、5xx 或网络错误时重发，一共最多 3 次，间隔 300 毫秒起每次加倍。写请求不因此重发。
- **轮换写回**：网盘在续期时给出新的 refresh_token，驱动先用上它，再交给进程写回它来的地方。持久化挂载的配置里该字段是 `secret://<key>` 时写回密钥库的同一个键，否则写回挂载保存的配置；与所有凭据一样加密落盘。写回失败时记一条错误日志，新的 refresh_token 只留在内存里，进程重启后会用旧的。命令行临时挂载（`--mount`）没有可写回的地方。
- **密钥更新**：`PUT /api/v1/secrets/{key}` 保存新值后，保存的配置里或所用代理的密码里以 `secret://<key>` 引用它的每个挂载都以新值重建：配置重新解析，驱动重新构建，先问一次网盘，再换上去。

  | 问网盘的结果 | 挂载 | `rebuilt` | `reason` |
  | :--- | :--- | :--- | :--- |
  | 网盘接受了新凭据 | 换成新驱动 | `true` | 无 |
  | 网盘拒绝了它 | 保留原来的驱动 | `false` | 网盘的话 |
  | 没能问成（网络故障，或 15 秒内没有答复） | 照样换上，之后由状态与事件说明结果 | `true` | 没能核对的原因 |

  没有凭据的驱动（本地目录、内存盘、S3）无需核对，直接重建。配置解析不了、引用的别的密钥或代理找不到、驱动构建失败时保留原来的驱动，`reason` 说明原因。响应在原有的字段上追加 `mounts`，每个受影响的挂载一项（`mount_path`、`rebuilt`、`reason`）；不引用这个键的挂载不在其中。没有数据库的实例与命令行临时挂载（`--mount`）没有保存的配置，`mounts` 为空。
- **夸克**：Cookie 不能续期。挂载时探测一次，之后每 `heartbeat_interval_secs`（默认 1800 秒，`0` 关闭定期探测）探测一次；任何一次请求被 401 或 403 拒绝也算失效。
- **状态**：每个挂载都带着它的凭据状态，`GET /api/v1/mounts` 的 `credential` 字段；驱动没有凭据可说时（本地目录、内存盘、S3）没有这个字段。

  | `state` | 含义 | `reason` | `expires_at_ms` |
  | :--- | :--- | :--- | :--- |
  | `valid` | 网盘接受了凭据 | 无 | 访问令牌到期时间（Cookie 没有则无） |
  | `expiring` | 凭据快到期或已到期，没能续期，正在重试 | 续期失败的原因 | 同上 |
  | `expired` | 网盘拒绝续期或拒绝凭据，要重新授权 | 网盘的话 | 访问令牌到期时间（仍可撑一阵时才有意义） |
  | `unknown` | 还没有问过网盘 | 无 | 无 |

  令牌驱动在续期成功、被拒、失败时更新状态；夸克在每次探测与每次被拒的请求后更新。
- **事件**：指标流（`GET /api/v1/metrics/stream`）除了每 5 秒一个 `metrics` 事件，还发 `credential` 事件，内容是 `CredentialEvent { mount_path, credential }`。连接建立时先给每个挂载各发一个（没有凭据可说的挂载 `credential` 为空），再发第一个 `metrics`；之后每 5 秒看一次，状态变了的挂载各发一个，卸载了的挂载发一个 `credential` 为空的。事件总在那一次的 `metrics` 之前。
- **重新授权**：状态为 `expired` 时，控制台给出“重新授权”入口，走现有的挂载编辑流程（`PUT /api/v1/mounts`），保存后挂载以新凭据重建，驱动被替换，状态从头开始。控制台接着按状态的变化说明结果：网盘接受了新凭据，或者仍然拒绝它（附网盘的话）。

## 16. NFS 网关语义 (NFS Gateway)

`x-disk-proto-nfs` 把 `VfsService` 命名空间以 NFSv3 over TCP 共享出去（`nfsserve`，实现它的 `NFSFileSystem`，MOUNT 协议由同一进程同一端口应答）。它只用于协议挂载（第 14 节的 `--via nfs`）：NFSv3 在这里没有任何鉴权（`AUTH_SYS`），文件一律归运行守护进程的用户所有，凡能连上端口的本机进程都能读写，因此网关只监听回环地址；`x-disk serve` 不提供 NFS 共享。它是 VFS 之上的薄翻译层：除下列明确列出的本地行为外，每个操作都落到 `VfsService`。

- **导出与文件号**：整个命名空间是一个导出（默认名 `x-disk`），导出根对应 VFS 根 `/`。文件号是进程内存里发的编号（根固定为 1），路径与号一一对应，改名后号跟随路径；网关重启后旧号全部失效，客户端对它们得到 `NFS3ERR_STALE`，要重新挂载。
- **错误映射**：`NotFound → NFS3ERR_NOENT`、`AlreadyExists → NFS3ERR_EXIST`、`IsADirectory → NFS3ERR_ISDIR`、`NotADirectory → NFS3ERR_NOTDIR`、`PermissionDenied → NFS3ERR_PERM`、`InvalidPath → NFS3ERR_ACCES`、`InvalidRange → NFS3ERR_INVAL`、`Unsupported → NFS3ERR_NOTSUPP`；其余一律 `NFS3ERR_IO`，原因写入日志。`nfsserve` 对格式错误的请求会断开整条 TCP 连接而不是只拒绝那一个请求。
- **读取**：一律经 `VfsService::read_range`（代理流；启用分块预读缓存时先命中缓存），不使用直链。客户端读自己正在写的文件读到的是暂存的内容（第 12 节），写回前读回刚写的内容因此成立。
- **写入暂存**：用第 12 节的暂存表，与进程里其他网关共用一份。写入落在该路径的暂存副本上，写入留下的空洞读回为零。NFSv3 没有 `close`，`nfsserve` 也不实现 `COMMIT`：回写完全靠暂存表的空闲上传器（文件空闲 2 秒时整体上传，失败的按空闲间隔重试）；macOS 客户端把一次写入拆成 32 KiB 的 `WRITE`，暂存层按第 12 节扛住高频小块写。
- **创建与截断**：创建文件立即在网盘上写入空对象，名字马上对其他网关可见（第 12 节）；截断（`SETATTR` 的 size）作用于该路径的暂存副本。`CREATE` 已存在时报 `NFS3ERR_EXIST`，`CREATE_EXCLUSIVE` 同样。
- **删除与改名**：都经 `VfsService` 的 `delete` 与 `rename`，第 12 节的先后顺序由 VFS 保证。改名前先把该路径的暂存内容上传——NFS 没有 close，客户端可能刚写完就要改名或移动，网盘上必须先有内容；改名后文件号跟随新路径，被替换的目的地旧号失效。
- **锁与属性**：不实现网络锁协议（NLM/NLMv4），客户端以 `nolocks`/`locallocks` 挂载；语义上 NFS 挂载的并发写靠各网关共用的暂存表与空闲回写收敛，不是靠锁。修改时间来自驱动；`SETATTR` 的 `SET_TO_CLIENT_TIME` 在驱动声明 `supports_set_mtime` 时落到网盘，否则接受但不落盘；其余字段接受但不落盘。`uid`/`gid` 是运行守护进程的用户的，`mode` 固定（目录 `0777`、文件 `0666`），网盘没有属主与位语义。
- **OS 噪音**：`.DS_Store` 与 `._*` 路径（第 4 节）不出现在目录列表里，也不触达 `VfsService` 与云端。
- **符号链接**：不支持（`NFS3ERR_NOTSUPP`）；网盘命名空间里没有符号链接。
- **停止**：与 SMB 相同（第 13 节）——先卸载再停止；协议挂载的网关随挂载结束而停止（第 14 节）。

## 17. 控制面触发的宿主机本地目录挂载 (`POST /api/v1/local-mount`)

- **单进程共享命名空间**：`x-disk serve` 可在受控白名单目录下把同一 `VfsService` 命名空间直接挂载到宿主机本地目录（默认目录为 `~/x-disk`，可通过 `--local-mount-dir` 或环境变量 `X_DISK_LOCAL_MOUNT_DIR` 配置默认目标路径）。
- **手动触发与单实例互斥**：本地目录挂载由控制台或控制面 API 显式触发，同一时间网关进程最多维护一个活动的本地挂载实例；在已有活动挂载时再次调用 `POST /api/v1/local-mount` 必须拒绝（`409 Conflict`）而不破坏现有挂载。
- **安全目标路径校验**：
  - 未显式传入 `target` 时使用服务端配置的默认挂载目录（默认为 `$HOME/x-disk`）；传入 `~/` 前缀时展开为当前用户主目录。
  - 仅接受绝对路径，且禁止挂载到根目录 `/`、`$HOME` 本身、常见系统根级目录（`/System`、`/Library`、`/Applications`、`/Users`、`/bin`、`/sbin`、`/usr`、`/etc`、`/var`、`/opt`、`/private`）或 Windows 盘符根目录。
  - 目标路径若不存在则自动创建；若存在则必须为目录且为空，避免覆盖用户已有文件。Windows 例外：挂载点路径必须尚不存在（WinFsp 自己创建并在卸载时删除，见第 11 节）。
- **挂载传输方式 (`via`)**：
  - 支持 `auto`、`fuse`、`webdav`、`smb`、`nfs`。
  - Linux / Windows 默认仅提供 `fuse`；macOS 在具备可用 FUSE 环境时优先 `auto`（可回退或显式选择 `webdav` / `smb` / `nfs` 协议挂载）。
- **状态同步与优雅关闭**：在网关控制台新增、更新或卸载云盘挂载点时，统一底层 `VfsService` 实时生效，无需重启本地目录挂载；收到退出信号或调用 `DELETE /api/v1/local-mount` 时，按第 11/14 节语义先停止/卸载本地挂载再关闭服务。

