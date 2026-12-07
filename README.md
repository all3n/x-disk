# x-disk

基于 **Rust** 与 **Spec-Driven（契约驱动）** 的跨平台（Linux / macOS / Windows）多云统一存储网关。

完整架构设计与 16 周演进规划请参阅 [x_disk.html](./x_disk.html)，工程协作规范请参阅 [AGENTS.md](./AGENTS.md)。

## 当前阶段（Phase 1 · 核心 MVP）

已完成契约目录 `specs/` 与核心 Cargo Workspace 实现：

- `specs/`：单一事实来源（OpenAPI 3.1、WASM WIT ABI、驱动配置 JSON Schema、VFS 语义规范）
- `crates/x-disk-spec`：契约类型、统一错误枚举、脱敏凭据类型与 JSON Schema 导出
- `crates/x-disk-core`：异步 `StorageDriver` Trait、`VfsService` 挂载路由与缓存、加密多数据库 `SqlSecretStore`（SQLite / PostgreSQL / MySQL）及 `vfs-conformance` 测试套件
- `crates/x-disk-drivers`：内置 `MemoryDriver`、`LocalDriver`、Apache OpenDAL S3/Cloudflare R2 与 Google Drive（OAuth2 自动刷新）驱动
- `crates/x-disk-proto-webdav`：纯 Rust 异步 WebDAV 网关（支持 UTF-8 路径编解码、`OPTIONS`、`PROPFIND`、`GET`/`HEAD` Range 与 `302` 直链、`PUT`、`MKCOL`、`DELETE`、`COPY`、`MOVE`、`PROPPATCH` 的 `getlastmodified`）
- `crates/x-disk-api`：Axum + Utoipa 控制面 API（含 `/api/v1/secrets` 加密凭据管理、`/api/v1/mounts` 动态持久化挂载、SSE 实时指标流与可选 Bearer 鉴权）
- `crates/x-disk-cache`：分块预读缓存——插在 VFS 与云盘驱动之间的 `StorageDriver` 装饰器，磁盘 LRU 块存储（`redb` 索引 + CRC 校验）加顺序读预读，`serve --cache-dir <DIR>` 开启
- `crates/x-disk-proto-fuse`：跨平台 FUSE 网关（`unifuse`：Linux / macOS 走 rfuse3，Windows 走 WinFsp），`x-disk mount <DIR>` 把网盘挂到本地目录；写入先落本地暂存再整体上传，Finder 的 `.DS_Store` / `._*` 不出本机；没有内核驱动时可用 `--via webdav` / `--via smb` 改由系统自带的客户端挂载（macOS 上默认的 `--via auto` 会自动回退）
- `crates/x-disk-proto-smb`：SMB 2/3 网关（`smb-server`），`x-disk serve --smb-bind [ADDR]` 把同一命名空间共享给系统自带的文件共享客户端（macOS 的 Finder 与 `mount_smbfs`、Windows 的资源管理器、Linux 的 `mount.cifs`）；默认关闭，不需要内核驱动
- `crates/x-disk-proto-nfs`：NFSv3 网关（`nfsserve`），`x-disk mount --via nfs` 由系统自带的 `mount_nfs` 免 sudo 挂载；无鉴权，网关只监听回环地址，写入经与 SMB 共用的暂存层空闲回写
- `crates/x-disk-cli`：`x-disk` 服务端守护进程与 HTTP 客户端 CLI（`serve` / `health` / `secret` / `mounts` / `spec export` / `driver list`）

## 快速开始（Server + CLI 连接模式）

### 1. 启动 Server（默认本地 SQLite）

```bash
# 使用本地 SQLite (sqlite://x-disk.db?mode=rwc) + 加密主密钥 + 可选控制面 Token 启动
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  cargo run -p x-disk-cli -- serve --bind 127.0.0.1:8080

# 切换为 PostgreSQL 或 MySQL（只需修改 --database-url 或 X_DISK_DATABASE_URL）
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  cargo run -p x-disk-cli -- serve --database-url "postgres://user:pass@127.0.0.1:5432/xdisk"

X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  cargo run -p x-disk-cli -- serve --database-url "mysql://user:pass@127.0.0.1:3306/xdisk"

# 无数据库临时演示模式（挂载内存盘 /demo）
cargo run -p x-disk-cli -- serve --no-db

# 开启分块预读缓存：云盘文件的读取先经过本地磁盘缓存，顺序读自动预读后面的块，重启后仍可复用
# （--cache-size 默认 1GiB，--cache-block-size 默认 4MiB，--cache-read-ahead 默认 3 块，--cache-ttl 默认 30s）
cargo run -p x-disk-cli -- serve --no-db --cache-dir ./x-disk-cache --cache-size 2GiB

# 把同一批网盘挂到本地目录（macOS 需 macFUSE，Linux 需 FUSE 3，Windows 需 WinFsp；缺什么会直接说明）
# 读取走代理流与分块预读缓存；写入先落到本地暂存，flush 时整体上传；--read-only 为只读挂载
cargo run -p x-disk-cli -- mount /mnt/x-disk --no-db --cache-dir ./x-disk-cache

# 没有内核驱动的机器（或驱动加载不了）：--via auto 是默认值，FUSE 环境不满足时改走协议挂载，并在日志里说明缺什么
# 目前只有 macOS 会回退（走 SMB）；--via webdav / --via smb / --via nfs 可以直接指定路线。协议网关在 x-disk mount 进程里只监听
# 回环地址，由系统自带的客户端挂上，不需要 sudo。SMB 与 WebDAV 的凭据是每次运行随机生成的口令，进程退出即作废；WebDAV 路线下
# 本机任何进程都能凭挂载表里的地址访问网盘，介意就用 --via smb。NFSv3 无鉴权，本机任何进程都能连上网关（回环是唯一边界）。
# 卸载目录或 Ctrl-C 都会让 x-disk mount 退出
cargo run -p x-disk-cli -- mount /mnt/x-disk --no-db --via smb

# 同时以 SMB 共享出去，不需要内核驱动：给出地址即开启（HOST:PORT，或只写端口即监听 127.0.0.1）
# 账号用户名取 --smb-user（默认 x-disk），密码取环境变量 X_DISK_SMB_PASSWORD，未设置时沿用 API 令牌
# 445 端口需要管理员权限，日常用高端口即可；--smb-read-only 为只读共享，--smb-leases 让客户端缓存读取（更快，但别的入口改了文件后客户端可能仍读旧内容）
cargo run -p x-disk-cli -- serve --no-db --smb-bind 1445
# macOS 挂载：mount_smbfs '//x-disk:<密码>@127.0.0.1:1445/x-disk' ~/xdisk   （先卸载再停止服务）
```

### 2. 使用 CLI 连接 Server 管理密钥与存储源

```bash
export X_DISK_SERVER="http://127.0.0.1:8080"
export X_DISK_API_TOKEN="dev-token"

# 查看服务健康与当前数据库类型
cargo run -p x-disk-cli -- health

# 将密钥托管到 Server（AEAD 加密落盘，绝不以明文返回）
cargo run -p x-disk-cli -- secret set r2-sk --value "<YOUR_SECRET_ACCESS_KEY>" --description "Cloudflare R2"
cargo run -p x-disk-cli -- secret list

# 通过 secret:// 引用挂载 S3 / R2（重启自动恢复）
cargo run -p x-disk-cli -- mounts add-s3 \
  --path /r2 \
  --endpoint "https://<ACCOUNT_ID>.r2.cloudflarestorage.com" \
  --bucket "my-bucket" \
  --region "auto" \
  --access-key-id "<ACCESS_KEY_ID>" \
  --secret-access-key "secret://r2-sk"

cargo run -p x-disk-cli -- mounts list
```

### 3. 测试与契约导出

```bash
# 运行全部工作区测试（含 SQLite 文件/内存加密测试、vfs-conformance、WebDAV 与控制面 API 测试）
cargo test --workspace

# 从 Rust SSOT 类型重新导出 OpenAPI 与驱动 JSON Schema 契约
cargo run -p x-disk-cli -- spec export --out-dir specs
```

## 项目全局管理脚本 (`./manager` / `Makefile`)

仓库根目录提供了统一项目管理脚本 [manager](./manager)（以及对应的 [Makefile](./Makefile) 快捷入口），可自动读取根目录 `.env`（可从 [.env.example](./.env.example) 复制）：

构建需要 Rust 1.95 或更新版本。仓库根目录的 `rust-toolchain.toml` 固定为 1.95.0：rustup 在仓库目录内自动选用它，缺失时自动安装，机器上的默认工具链不受影响。

```bash
cp .env.example .env

# 查看所有管理命令
./manager help        # 或 make help

# 构建 CLI / 安装或软链到 ~/.local/bin（软链会同时生成 x-disk 与 x-disk-manager）
./manager build       # 或 make build / make build-release
./manager install     # 复制安装 x-disk 到 ~/.local/bin
./manager install link # 或 ./manager link / make install-link（软链到 ~/.local/bin）
./manager uninstall   # 移除 ~/.local/bin 下的 x-disk 与 x-disk-manager

# 后台守护进程管理（自动健康检查，日志写入 .run/x-disk.log）
./manager start       # 或 ./manager serve（前台运行）
./manager status
./manager logs -f
./manager restart
./manager stop

# 客户端快捷操作（自动注入 X_DISK_SERVER / X_DISK_API_TOKEN）
./manager health
./manager secret set r2-sk --value "<SECRET_ACCESS_KEY>"
./manager secret list
./manager mounts list
./manager drivers

# 契约导出、前端控制台与全量质量门禁（fmt + clippy -D warnings + test + deps-check + web-check）
./manager spec
./manager web-install   # 安装 web/ 依赖 (React + Ant Design + AntV G2/S2)
./manager web-build     # 构建前端静态资源到 web/dist（x-disk serve 自动托管）
./manager web-dev       # 启动 Vite 热更新开发服务器
./manager check
./manager clean
```
