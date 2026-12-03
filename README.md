# x-disk

基于 **Rust** 与 **Spec-Driven（契约驱动）** 的跨平台（Linux / macOS / Windows）多云统一存储网关。

完整架构设计与 16 周演进规划请参阅 [x_disk.html](./x_disk.html)，工程协作规范请参阅 [AGENTS.md](./AGENTS.md)。

## 当前阶段（Phase 1 · 核心 MVP 骨架）

已完成契约目录 `specs/` 与核心 Cargo Workspace 骨架初始化：

- `specs/`：单一事实来源（OpenAPI 3.1、WASM WIT ABI、驱动配置 JSON Schema、VFS 语义规范）
- `crates/x-disk-spec`：契约类型、统一错误枚举、脱敏凭据类型与 JSON Schema 导出
- `crates/x-disk-core`：异步 `StorageDriver` Trait、路径优先的 VFS 挂载路由、OS 元数据噪音拦截与 `vfs-conformance` 测试套件
- `crates/x-disk-drivers`：内置 `MemoryDriver` 与 `LocalDriver`（及 Phase 1–2 扩展 Feature 预留）
- `crates/x-disk-proto-webdav`：纯 Rust 异步 WebDAV 网关（支持 `OPTIONS`、`PROPFIND`、`GET`/`HEAD` Range 与 302 直链、`PUT`、`MKCOL`、`DELETE`）
- `crates/x-disk-api`：Axum + Utoipa 控制面 API 与 SSE 实时指标流
- `crates/x-disk-cli`：`x-disk` 守护进程与 CLI 装配入口（`serve` / `spec export` / `driver list` / `mount`）

## 快速开始

```bash
# 运行全部工作区测试（含 vfs-conformance、WebDAV 与控制面 API 测试）
cargo test --workspace

# 查看已注册驱动及其能力矩阵
cargo run -p x-disk-cli -- driver list

# 启动控制面与 WebDAV 网关（默认挂载内存演示盘到 /demo，WebDAV 位于 /dav）
cargo run -p x-disk-cli -- serve --bind 127.0.0.1:8080

# 挂载本地目录并启动网关
cargo run -p x-disk-cli -- serve --bind 127.0.0.1:8080 --mount /local=.

# 从 Rust SSOT 类型重新导出 OpenAPI 与驱动 JSON Schema 契约
cargo run -p x-disk-cli -- spec export --out-dir specs
```
