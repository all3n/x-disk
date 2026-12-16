# x-disk

[![Release](https://img.shields.io/github/v/release/all3n/x-disk?display_name=tag)](https://github.com/all3n/x-disk/releases)
[![CI](https://github.com/all3n/x-disk/actions/workflows/ci.yml/badge.svg)](https://github.com/all3n/x-disk/actions/workflows/ci.yml)
[![Release Workflow](https://github.com/all3n/x-disk/actions/workflows/release.yml/badge.svg)](https://github.com/all3n/x-disk/actions/workflows/release.yml)
[![Rust](https://img.shields.io/badge/rust-1.95%2B-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

**简体中文** | [English](./README.en.md)

基于 **Rust** 与 **Spec-Driven（契约驱动）** 的跨平台（Linux / macOS / Windows）多云统一存储网关。通过异步 VFS 内核与分块预读/写入暂存引擎，将多种云盘与本地存储统一映射为 **WebDAV**、**FUSE**、**SMB 2/3**、**NFSv3** 与 **Web 控制台** 入口。

---

## 文档导航

为区分「日常使用 `x-disk` CLI」与「仓库开发及管理脚本」，完整文档拆分为以下子目录：

| 文档 | 内容说明 |
| :--- | :--- |
| [x-disk CLI 使用指南](./docs/zh/cli.md) | `x-disk` 二进制的完整用法：`serve` 启动服务端、`mount` 挂载本地目录、`secret` / `proxies` / `mounts` 远程管理、`tui` 终端控制台与环境变量速查 |
| [本地挂载注意事项与性能指南](./docs/zh/mount-caveats.md) | 必读：大目录删除 (`rm -rf`)、海量小文件、就地改大文件、Finder 缩略图与 `cp`/`mv` 等挂载慢/踩坑场景及最佳实践 |
| [开发模式与管理脚本指南](./docs/zh/development.md) | 基于 `./manager` 与 `Makefile` 的开发期构建、软链、守护进程启停、前后端联调、契约同步与 `./manager check` 质量门禁 |
| [架构、协议网关与存储驱动](./docs/zh/architecture.md) | 四层单向解耦架构、Workspace 模块职责、协议网关对比、写暂存与块缓存机制、内置驱动与凭据生命周期 |
| [工程协作规范](./AGENTS.md) | 架构红线、契约先行约束与提交流程 |

### 契约规范（Spec-Driven SSOT）

- [VFS 语义规范](./specs/contracts/vfs-semantics.md)
- [控制面 OpenAPI 3.1 契约](./specs/openapi/control-plane.yaml)
- [存储驱动动态配置 Schema](./specs/schemas/driver-config.json)
- [WASM Component ABI (WIT)](./specs/wit/storage-driver.wit)

---

## 核心特性

- **统一异步 VFS (`x-disk-core`)**：多云路径前缀路由、单飞目录/元数据缓存与 macOS/Windows OS 探测噪声拦截（`.DS_Store` / `._*`）。
- **多协议网关**：
  - **WebDAV (`x-disk-proto-webdav`)**：支持 RFC UTF-8 路径、`OPTIONS`/`PROPFIND`/`PROPPATCH`、`LOCK`/`UNLOCK`、`Range` 与可选 `302` 直链。
  - **FUSE (`x-disk-proto-fuse`)**：基于 `unifuse` 把命名空间挂载为本地目录（Linux FUSE 3 / macOS macFUSE / Windows WinFsp），无内核驱动时自动/手动降级协议挂载。
  - **SMB 2/3 (`x-disk-proto-smb`)**：纯 Rust SMB 服务端，`--smb-bind` 一键共享给 macOS Finder / Windows 资源管理器 / `mount.cifs`。
  - **NFSv3 (`x-disk-proto-nfs`)**：纯 Rust 回环 NFSv3 服务，免 `sudo` 挂载。
- **块预读缓存与共享写暂存 (`x-disk-cache`)**：`redb` 索引 + 本地分片 LRU 块预读；FUSE / SMB / NFS 写入经共享暂存层按路径协同并在空闲或关闭时落盘上传。
- **内置存储驱动 (`x-disk-drivers`)**：Memory、Local Directory、S3 / Cloudflare R2、Google Drive（OAuth 2.0 刷新轮换）、百度网盘（分片并发 Range 读）、夸克网盘（Cookie 保活心跳 + `__puus` 轮换），支持全局 HTTP/SOCKS 出站代理。
- **加密控制面与控制台 (`x-disk-api` + `web/`)**：AEAD（`XChaCha20Poly1305`）加密存储于 SQLite / PostgreSQL / MySQL；React + Ant Design + AntV（G2 / S2）Web 控制台实时展示 SSE 指标与凭据状态。
- **终端控制台 (`x-disk tui`)**：连接运行中的服务端，在终端里看指标与日志、管理挂载 / 密钥 / 代理、浏览网盘并上传下载，适合 SSH 与无桌面环境。

---

## 快速开始

请根据你的使用方式选择对应入口：

### 场景 A：使用 `x-disk` CLI（一键安装与自动升级）

> 完整命令、参数与各系统挂载前置条件请参阅 [x-disk CLI 使用指南](./docs/zh/cli.md)。

0. **一键安装（macOS / Linux，带自动更新 Wrapper）**：

```bash
curl -fsSL https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.sh | bash
```

安装后 `~/.local/bin/x-disk` 是一个轻量级包装脚本：默认每 24 小时自动检测 GitHub Release 并完成 SHA-256 校验与原子升级，同时自动加载随包分发的 Web 控制台静态资源；也可手动运行 `x-disk upgrade` 或设置 `X_DISK_AUTO_UPDATE=0` 关闭自动检测。

**一键安装（Windows，PowerShell 5.1+）**：

```powershell
powershell -c "irm https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.ps1 | iex"
```

安装脚本从 GitHub Release 下载对应平台的压缩包并完成 SHA-256 校验，装到 `%LOCALAPPDATA%\x-disk`（版本化目录 + `current` junction + 随包 Web 控制台），并把 `x-disk.cmd` 所在目录写入用户 PATH。升级时重跑同一条命令即可；Windows 挂载还需安装 [WinFsp](https://winfsp.dev/)。

1. **启动服务端**（示例使用本地 SQLite + 控制面 Token + 块预读缓存 + SMB 共享）：

```bash
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve --bind 127.0.0.1:8080 --cache-dir ./x-disk-cache --smb-bind 1445
```

> 仅需快速体验时可使用无库演示模式：`x-disk serve --no-db`（自动挂载内存盘 `/demo`）。

2. **通过 CLI 托管加密密钥并添加云盘挂载**：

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

   想在终端里直接看和管，打开控制台：`x-disk tui`（页签、键位与终端恢复办法见 CLI 使用指南 4.5 节）。

3. **挂载到本地目录**（支持在 Web 控制台「挂载管理」一键挂载到默认 `~/x-disk`，或使用 CLI）：

```bash
mkdir -p /tmp/x-disk-mnt
X_DISK_MASTER_KEY="change-me-in-prod" x-disk mount /tmp/x-disk-mnt --cache-dir ./x-disk-cache
# 或在无内核驱动的 macOS 上直接指定协议：--via smb / --via webdav / --via nfs
```

> **使用提示**：在本地挂载目录中执行 `rm -rf` 删大目录、海量小文件解压、`git`/`pnpm` 或原地修改大文件会显著变慢（例如删大目录建议在 Web 控制台或用 `DELETE /dav/...` 秒删）。使用前建议阅读 [本地挂载注意事项与性能指南](./docs/zh/mount-caveats.md)。

---

### 场景 B：源码开发与项目管理模式（`./manager` / `Makefile`）

> 完整联调流程、构建安装、契约导出与测试门禁请参阅 [开发模式与管理脚本指南](./docs/zh/development.md)。

构建需要 **Rust 1.95.0**（根目录 `rust-toolchain.toml` 自动锁定）与 **Node.js + pnpm**（前端控制台）：

```bash
cp .env.example .env            # 配置本地开发端口、数据库、主密钥与 Token
./manager web-install           # 安装 web/ 依赖
./manager web-build             # 构建前端静态资源到 web/dist（serve 自动托管）
./manager build                 # 编译 target/debug/x-disk
./manager start                 # 后台启动服务端并做健康检查（日志在 .run/x-disk.log）
./manager status                # 查看后台进程与 /api/v1/health
./manager check                 # 运行 fmt + clippy(-D warnings) + workspace test + deps-check + web-check
./manager stop                  # 停止后台服务端
```

---

## 仓库结构概览

```text
x-disk/
├── docs/
│   ├── zh/                       # 中文用户与开发文档（CLI / 开发脚本 / 架构说明）
│   └── en/                       # 英文对应文档
├── specs/                        # OpenAPI / WIT / JSON Schema / VFS 语义规范（SSOT）
├── crates/
│   ├── x-disk-spec/              # 契约类型、错误枚举、配置 Schema
│   ├── x-disk-core/              # 异步 VFS 内核、SecretStore 与 conformance 套件
│   ├── x-disk-cache/             # 分块预读缓存与多协议共享写入暂存层
│   ├── x-disk-drivers/           # 内置存储驱动（Memory/Local/S3/GDrive/Baidu/Quark）
│   ├── x-disk-proto-webdav/      # WebDAV 网关
│   ├── x-disk-proto-fuse/        # 跨平台 FUSE 网关（unifuse）
│   ├── x-disk-proto-smb/         # SMB 2/3 网关
│   ├── x-disk-proto-nfs/         # NFSv3 网关
│   ├── x-disk-api/               # Axum 控制面 API、SSE 指标与静态托管
│   └── x-disk-cli/               # x-disk 主二进制入口（服务端、挂载器、HTTP CLI 与终端控制台）
├── web/                          # React + TypeScript + Ant Design + AntV (G2/S2) 控制台
├── scripts/                      # 协议挂载与 NFS/SMB 冒烟测试脚本
├── manager                       # 开发期统一管理脚本（自动加载 .env）
└── Makefile                      # manager 的快捷目标封装
```

## License

Apache-2.0
