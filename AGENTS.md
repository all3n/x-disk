# x-disk 项目工程指南与协作规范

> **当前仓库状态**：Phase 1 核心骨架与 `web/` 前端控制台 MVP 已初始化并验证，已落地 `specs/` 契约目录、10 个工作区 Crate（`x-disk-spec`、`x-disk-core`、`x-disk-drivers`、`x-disk-cache`、`x-disk-proto-webdav`、`x-disk-proto-fuse`、`x-disk-proto-smb`、`x-disk-proto-nfs`、`x-disk-api`、`x-disk-cli`）及 React + Ant Design + AntV (G2/S2) 前端控制台 `web/`（由 `x-disk serve` 自动托管 `web/dist`）；`x-disk mount <TARGET>` 经 unifuse 把网盘挂到本地目录（语义见 `specs/contracts/vfs-semantics.md` 第 11 节），没有内核驱动的 macOS 上默认的 `--via auto` 改走协议挂载（`--via webdav` / `--via smb` / `--via nfs`，语义见第 14 节）；`x-disk serve --smb-bind [ADDR]` 把同一命名空间以 SMB 2/3 共享给系统自带的客户端，默认关闭（语义见第 13 节）；`x-disk tui` 打开连接运行中服务端的终端控制台（总览、挂载、文件浏览与传输、密钥、代理、日志；代码在 `crates/x-disk-cli/src/tui/`，设计与各里程碑的记录见 `docs/plans/2026-12-tui-terminal-console.md`）；网盘凭据有统一的生命周期管理（自动续期与轮换写回、凭据状态与事件、更新密钥后自动重建引用它的挂载，语义见第 15 节）；构建需要 Rust 1.95；Phase 3–4 模块（`x-disk-proto-dlna`、`x-disk-plugin-host`）尚待后续阶段落地，请勿假设未创建模块已存在。

## 1. 项目概述

`x-disk` 是一个基于 **Rust** 与 **Spec-Driven（契约驱动）** 的跨平台（Linux / macOS / Windows）多云统一存储网关，默认以单二进制文件内嵌 React Web 静态资源发布。

核心设计采用**四层单向解耦架构**：

1. **入口层**：CLI、React + AntV Web 控制台、OS 文件系统入口。
2. **协议网关层**：纯 Rust 异步暴露 **FUSE**、**WebDAV**、**SMB 2/3** 与 **DLNA / UPnP-AV**。
3. **统一异步 VFS 与缓存内核层**（`x-disk-vfs`）：路径优先的命名空间挂载表（Mount Table）、元数据缓存与分块预读引擎，将 `N 个云盘 × M 种协议` 降维为 `N + M`。
4. **双模可插拔存储驱动层**：基于 `Apache OpenDAL` 覆盖标准对象存储/云盘（Cloudflare R2/S3、Google Drive、OneDrive、WebDAV、SFTP、本地目录），结合原生 Rust 驱动（百度网盘、夸克网盘）与 `WASM Component` 沙箱插件生态。

## 2. 目标仓库拓扑与模块职责

```text
x-disk/
├── specs/                        # Spec-Driven 单一事实来源 (SSOT)
│   ├── openapi/control-plane.yaml  # 控制面 REST & SSE API 契约
│   ├── wit/storage-driver.wit      # WASM Component 驱动插件 ABI 定义
│   ├── schemas/driver-config.json  # 动态表单 JSON Schema（借鉴 ZFile 参数元数据模型）
│   └── contracts/vfs-semantics.md  # VFS 幂等、缓存与错误码语义规范
├── crates/
│   ├── x-disk-spec/              # 契约类型、错误枚举、配置 Schema 宏生成 (serde/schemars/utoipa)
│   ├── x-disk-core/              # 异步 StorageDriver Trait、VFS 挂载表 (Mount Router) 与目录缓存 (tokio/bytes/moka/futures)
│   ├── x-disk-cache/             # Range 分块预读 (Read-Ahead)、写回/直写策略与本地磁盘 LRU (redb + 分片文件缓存)
│   ├── x-disk-drivers/           # 内置驱动 (OpenDAL 封装 + 百度/夸克原生驱动，reqwest)，Cargo Features 按需裁剪
│   ├── x-disk-plugin-host/       # Wasmtime Component Model 沙箱宿主 (wasmtime::component / wit-component)
│   ├── x-disk-proto-fuse/        # 跨平台 FUSE 网关 (unifuse: rfuse3 + winfsp)
│   ├── x-disk-proto-webdav/      # WebDAV 网关 (dav-server，挂载至 Axum)
│   ├── x-disk-proto-smb/         # 纯 Rust SMB 2/3 网关 (smb-server + mDNS，实现 ShareBackend)
│   ├── x-disk-proto-nfs/         # 纯 Rust NFSv3 网关 (nfsserve，实现 NFSFileSystem，建在写入暂存层之上)
│   ├── x-disk-proto-dlna/        # 纯 Rust DLNA / UPnP-AV 媒体服务 (dlna-rs: SSDP + ContentDirectory XML + HTTP Range)
│   ├── x-disk-api/               # Axum + Utoipa 控制面 API、WebSocket/SSE 实时指标流、rust-embed 静态资源嵌入
│   └── x-disk-cli/               # Clap CLI (mount / serve / driver / spec / tui) 与守护进程装配入口；`src/tui/` 是终端控制台
└── web/                          # React + TypeScript + Vite + Ant Design + AntV (G2 监控 / S2 透视表)
```

## 3. 架构红线与 Spec-Driven 开发约束

### 3.1 零循环依赖与单向依赖流

- 所有业务 Crate **只能向下依赖** `x-disk-spec` 与 `x-disk-core`。
- **协议层**（`x-disk-proto-*`）与**驱动层**（`x-disk-drivers`、`x-disk-plugin-host`）**严禁互相依赖**，彼此完全不感知具体实现。
- 依赖注入与运行时装配（按配置文件组合驱动与协议实例）统一收敛在顶层守护进程（`x-disk-cli` / `x-disk-daemon`）入口完成。

### 3.2 契约先行（Spec-First）

凡涉及管理面 API、错误码、驱动配置参数、WASM ABI 或 VFS 语义的新增与变更，**必须先更新 `specs/` 下对应契约**，再推进后端、插件与前端代码：

1. **OpenAPI 3.1**（`specs/openapi/control-plane.yaml`）：使用 `utoipa` 进行 Rust 编译期校验，并通过 `Orval` 生成前端 TypeScript Client，保证端到端类型无漂移。
2. **WASM ABI**（`specs/wit/storage-driver.wit`）：通过 `wit-bindgen` 派生 Host/Guest 强类型绑定，沙箱仅向插件开放受限 `wasi:http` 与 KV 能力，**严格隔离宿主机文件系统与环境变量**。
3. **动态配置表单**（`specs/schemas/driver-config.json`）：由 Rust 结构体通过 `schemars` 导出，前端通过 `GET /api/v1/drivers/schemas` 动态渲染鉴权配置项。**新增存储驱动时，严禁通过硬编码修改前端表单来适配参数。**
4. **行为一致性**（`specs/contracts/vfs-semantics.md`）：所有内置驱动与 WASM 插件必须通过 `vfs-conformance` 合规测试套件（`cargo nextest`），确保一致的 POSIX 语义与并发边界处理。

## 4. 核心工程约束与跨平台陷阱

- **双路径读路由策略**：
  - Web 页面或支持直链的 WebDAV 客户端大文件读取：经鉴权签名后优先走 **302 Direct Link** 直连云端，降低网关中转带宽。
  - FUSE、SMB3 以及需要注入私有请求头的国内消费级网盘：强制走 **Proxy Stream + Range 分块预读缓存**，支撑视频拖动播放与随机读。
- **操作系统文件语义边界拦截**：
  - **Windows**：强依赖大小写不敏感与文件锁语义。
  - **macOS**：Finder 会高频探测 `._*` 扩展属性文件与 `.DS_Store`。
  - 以上探测请求**必须在 VFS 边界统一拦截或命中本地元数据缓存快速返回**，严禁穿透为云端 API 风暴。
- **各云盘驱动专项要求**：
  - **Cloudflare R2 / S3**：优先复用 OpenDAL S3 驱动，支持 Presigned URL 直链与大文件 Multipart 并行读写。
  - **Google Drive**：使用 `moka` 维护 `FileID ↔ Path` 内存映射缓存降低列表配额消耗；支持 OAuth 2.0 Refresh Token 自动轮换。
  - **百度网盘**：参考 ZFile 参数模型实现原生 Rust 驱动；代理流注入固定 `User-Agent`，按 4–8 MB 分块并发 Range 拉取缓解单连接限速。
  - **夸克网盘**：支持 Cookie 保活心跳与失效告警事件；强制 Proxy Stream 补齐 `Referer` / `Cookie` 头，配合本地磁盘 LRU 缓冲视频拖动。
- **无内核驱动降级运行**：宿主机未安装 Windows WinFsp 或 macOS macFUSE 时，WebDAV、SMB3 与 DLNA 协议网关仍须零依赖正常运行；FUSE 挂载失败应给出明确的环境检测提示。
- **凭据安全（不可逾越红线）**：
  - 所有 OAuth Token、Refresh Token、AccessKey、Cookie 等凭据必须使用本地主密钥加密存储于嵌入式 SQLite/`redb` 或操作系统钥匙串，**严禁明文落盘或提交进 Git**。
  - 日志与监控链路必须对 `Authorization` 与 `Cookie` 请求头执行强制脱敏拦截。
- **全链路可观测性**：引入 `tracing` + OpenTelemetry，确保每个请求的 `TraceID` 贯通「协议入口 → VFS 缓存 → 云盘 HTTP 调用」，便于定位 429 限流与拖动卡顿；Web 端通过 AntV G2（实时吞吐/缓存命中率/协议并发连接）与 AntV S2（百万级多维文件与配额透视）消费指标与数据。

## 5. 分阶段迭代路线

开发须按里程碑渐进交付，聚焦当前阶段目标，避免在骨架期提前过度实现后续阶段特性：

| 阶段 | 周期 | 核心交付目标 |
| :--- | :--- | :--- |
| **Phase 1 · 核心 MVP** | W1–W4 | 确立 `specs/` 契约骨架、异步 VFS 内核、R2/Google Drive 接入与 WebDAV 网关（单二进制可用） |
| **Phase 2 · 挂载与网盘** | W4–W8 | `unifuse` 三端本地挂载、`x-disk-cache` 分块预读缓存、百度网盘与夸克网盘原生驱动 |
| **Phase 3 · 局域网与前端** | W8–W12 | 纯 Rust SMB 2/3 与 DLNA 服务、React + Ant Design + AntV (G2/S2) 控制台 |
| **Phase 4 · 插件与发布** | W12–W16 | WASM WIT 驱动 SDK 与插件热插拔、GitHub Actions 三端交叉编译（musl / Universal / MSVC）与安装器 |

## 6. 协作与验收约定

- **语言规范**：默认使用中文沟通并编写说明文档；代码符号、Crate/模块命名、配置键名与契约标识符使用规范英文。
- **变更验证**：
  - Rust 工作区：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（含 `vfs-conformance`；若本地安装 `cargo-nextest`，可运行 `cargo nextest run`）。
  - 契约同步：涉及 `specs/` 变更时，运行 `cargo run -p x-disk-cli -- spec export --out-dir specs` 同步 OpenAPI / JSON Schema，并核对 WIT 与文档一致。
  - 前端工程（`web/`）：`pnpm --dir web run typecheck` 与 `pnpm --dir web run build`（或运行 `./manager web-check` / `./manager check`）。
- **阶段性提交**：每完成一个可验证的阶段性成果并通过上述验证门禁后立即提交代码，不把多个阶段的改动堆在工作区。
- **文档边界**：严格遵守单向解耦与最小变更原则；未明确要求时，不修改与当前任务无关的注释、契约或设计文档（如 `x_disk.html`）。
