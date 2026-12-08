# 开发模式与管理脚本指南

**简体中文** | [English](../en/development.md) · [返回 README](../../README.md)

本文档面向 **本地仓库开发、联调与 CI 验证**。
若你是终端用户、直接运行已编译的 `x-disk` 程序进行挂载或管理，请参阅 [x-disk CLI 使用指南](./cli.md)。

---

## 1. 开发模式 vs 直接使用 CLI 的区别

| 维度 | `x-disk` CLI（终端用户） | `./manager` / `Makefile`（源码开发） |
| :--- | :--- | :--- |
| 定位 | 独立运行的网关与客户端二进制 | 仓库根目录的开发期编排与运维脚本 |
| 配置读取 | 命令行参数 / 系统环境变量 | 自动加载根目录 `.env`（复制自 `.env.example`） |
| 进程管理 | 前台运行 | 支持 `.run/` PID 管理、`start`/`stop`/`restart`/`status`/`logs -f` |
| 前后端联调 | 仅静态托管 `web/dist` | 支持 `./manager web-dev` 热更新代理与全量 `./manager check` |

---

## 2. 开发环境准备

1. **Rust 工具链**：需要 **Rust 1.95.0+**。仓库根目录的 [rust-toolchain.toml](../../rust-toolchain.toml) 会让 `rustup` 自动切换到 `1.95.0` 并附带 `rustfmt` / `clippy`。
2. **前端工具链**：`web/` 使用 **Node.js 24+** 与 **pnpm**（`React + TypeScript + Ant Design + AntV G2/S2`）。
3. **初始化本地环境变量**：

```bash
cp .env.example .env
```

`.env` 已被 `.gitignore` 忽略，默认包含 `X_DISK_BIND`、`X_DISK_SERVER`、`X_DISK_DATABASE_URL`、`X_DISK_MASTER_KEY`、`X_DISK_API_TOKEN`、`X_DISK_SMB_*` 与 `RUST_LOG`。

> **macOS 文件句柄提示**：macOS 默认终端单进程打开文件数上限通常为 `256`，并发运行 `x-disk-cache` 测试前建议先执行 `ulimit -Sn 4096`。

---

## 3. 编译、安装与本地软链

```bash
# 编译 debug / release 版本
./manager build                 # 等价于 make build
./manager build --release       # 等价于 make build-release

# 复制二进制到 ~/.local/bin（可通过 --dir 或 X_DISK_BIN_DIR 指定目录）
./manager install               # 默认安装 debug 版本
./manager install --release     # 安装 release 优化版本

# 或创建软链（同时生成 x-disk 与 x-disk-manager，重编译后即时生效）
./manager install link          # 或 ./manager link / make install-link

# 卸载已安装或软链的可执行文件
./manager uninstall
```

---

## 4. 开发期服务生命周期管理

`./manager` 会自动把 `.env` 注入进程环境，并把后台守护进程日志写入 `.run/x-disk.log`：

```bash
./manager start                 # 后台启动 x-disk serve，并等待 /api/v1/health 就绪
./manager status                # 查看后台进程状态与 Server 健康响应
./manager logs -f               # 实时跟踪 .run/x-disk.log
./manager restart               # 重启后台服务
./manager stop                  # 停止后台服务

./manager serve                 # 前台运行（支持透传额外参数，如 --no-db）
./manager clean                 # 停止后台服务并清理 .run/
./manager clean --all           # 额外执行 cargo clean
```

---

## 5. 前后端联调流程

### 方式 1：Vite 热更新联调（推荐开发前端时使用）

```bash
./manager web-install           # 安装 web/ 依赖（首次或 lockfile 变更时）
./manager start                 # 启动后端 API + WebDAV（默认 127.0.0.1:8080）
./manager web-dev               # 启动 Vite dev server，自动代理 /api 与 /dav 到 X_DISK_SERVER
```

### 方式 2：单二进制静态托管验证（贴近发布形态）

```bash
./manager web-build             # 输出生产产物到 web/dist/
./manager restart               # x-disk serve 检测到 ./web/dist/index.html 后自动托管于 /
```

前端独立校验（TypeScript 类型检查 + Vite 打包）：

```bash
./manager web-check             # 等价于 pnpm --dir web run typecheck && pnpm --dir web run build
```

---

## 6. 管理脚本客户端快捷命令

`./manager` 会自动把 `.env` 中的 `X_DISK_SERVER` 与 `X_DISK_API_TOKEN` 传给已编译的 `x-disk`：

```bash
./manager health
./manager drivers
./manager secret list
./manager secret set r2-sk --value "<SECRET>" --description "Cloudflare R2"
./manager mounts list
./manager cli proxies list      # 通过 cli 子命令透传任意 x-disk 原生命令
```

---

## 7. Spec-First 契约同步、测试与质量门禁

### 7.1 同步契约 (`specs/`)

每当修改 `x-disk-spec` 结构体或 `x-disk-api` 的 `utoipa` 接口定义后，必须重新导出并提交 `specs/`：

```bash
./manager spec                  # 等价于 cargo run -p x-disk-cli -- spec export --out-dir specs
git diff --exit-code -- specs   # 确认生成结果与仓库一致
```

### 7.2 单元测试、架构检查与全量门禁

```bash
ulimit -Sn 4096                 # macOS 并发跑测试建议调高 fd 上限

./manager fmt                   # cargo fmt --all
./manager test                  # cargo test --workspace（含 vfs-conformance 合规套件）
./manager deps-check            # 校验单向依赖红线（proto-*/api 不得依赖 x-disk-drivers）
./manager check                 # 全量门禁：fmt --check + clippy(-D warnings) + test + deps-check + web-check

# 可选：测试特性开关全开时的编译情况
cargo check -p x-disk-cli --all-features
```

外置数据库实时集成测试（默认 `#[ignore]`）：

```bash
X_DISK_TEST_POSTGRES_URL="postgres://user:pass@127.0.0.1:5432/xdisk" ./manager test-db postgres
X_DISK_TEST_MYSQL_URL="mysql://user:pass@127.0.0.1:3306/xdisk" ./manager test-db mysql
```

### 7.3 协议挂载与端到端冒烟脚本（[scripts/](../../scripts)）

`scripts/` 目录提供针对真实系统客户端或原始协议包的手动冒烟脚本：
- `scripts/proto-mount-smoke.sh`：在 macOS 上真机验证 `--via webdav / smb / nfs / auto`、`--read-only`、读写删改与卸载信号退出。
- `scripts/nfs-probe.py`：直接向回环 NFSv3 网关发送 RPC 调用并校验 `WRITE` 落盘与 `xid` 一致性。

---

## 8. Makefile 快捷目标对照

根目录 [Makefile](../../Makefile) 只是对 `./manager` 的轻量转发，常用目标如下：

| `Makefile` 目标 | 对应命令 | 说明 |
| :--- | :--- | :--- |
| `make build` / `make build-release` | `./manager build [--release]` | 编译 CLI 二进制 |
| `make install` / `make install-link` | `./manager install` / `install link` | 安装或软链到 `~/.local/bin` |
| `make serve` / `make start` / `make stop` | `./manager serve` / `start` / `stop` | 前台或后台启停服务 |
| `make web-install` / `make web-dev` / `make web-build` | `./manager web-*` | 前端依赖、热更新与打包 |
| `make spec` | `./manager spec` | 导出 `specs/` 契约 |
| `make check` | `./manager check` | 运行全部本地质量门禁（与 GitHub Actions `Gate` 一致） |

---

## 9. 发布多平台 Release（GitHub Actions）

仓库 [.github/workflows/release.yml](../../.github/workflows/release.yml) 会在推送 `v*` 标签或手动触发 `workflow_dispatch` 时自动构建并发布多平台归档（当前覆盖 `darwin-arm64`、`darwin-x86_64`、`linux-x86_64`、`linux-aarch64`，含 `web/` 静态资源与 `SHA256SUMS.txt`）：

```bash
# 确认 CI 通过、Cargo.toml 版本与待发布版本一致后打 Tag 并推送
git tag v0.1.0
git push origin v0.1.0
```
