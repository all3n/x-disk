# x-disk CLI 使用指南

**简体中文** | [English](../en/cli.md) · [返回 README](../../README.md)

本文档面向 **终端用户与运维场景**，介绍如何直接运行已构建或已安装的 `x-disk` 可执行文件。
如果你需要在本地仓库中进行源码编译、前后端联调、日志追踪或运行全量测试门禁，请参阅 [开发模式与管理脚本指南](./development.md)。

---

## 0. 一键安装与自动升级 Wrapper

在 macOS（`darwin-arm64` / `darwin-x86_64`）与 Linux（`linux-x86_64` / `linux-aarch64`）上，可直接通过官方安装脚本安装预编译 Release 包（含 `x-disk` 二进制与 `web/` 控制台资源）：

```bash
curl -fsSL https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.sh | bash
```

### Wrapper 工作机制

- **安装位置**：包装脚本安装在 `~/.local/bin/x-disk`（`X_DISK_BIN_DIR` 可改），多版本目录与 `current` 软链保存在 `~/.local/share/x-disk/`（`X_DISK_HOME` 可改）。
- **自动检测与 SHA-256 校验**：默认开启（`X_DISK_AUTO_UPDATE=1`），每 24 小时（`X_DISK_UPDATE_INTERVAL=86400`）最多探测一次 GitHub Latest Release（短超时 2–4 秒，离线/限流时自动降级并继续执行本地已安装版本，所有更新日志输出到 `stderr` 不污染 `stdout`）；发现新版本时下载校验 `SHA256SUMS.txt` 后原子切换 `current` 并保留最近 1 个历史版本。
- **内置 Web 控制台自动生效**：若未显式设置 `X_DISK_WEB_DIR`，Wrapper 会自动指向 `$X_DISK_HOME/current/web`，在任意目录执行 `x-disk serve` 即可访问控制台。

### 手动升级、指定版本与卸载

```bash
# 仅检查是否有新版本（不修改本地文件）
x-disk upgrade --check

# 立即升级到最新 Release（或使用 x-disk self-update）
x-disk upgrade

# 安装/回退到指定 Tag 版本
x-disk upgrade --version v0.1.0

# 安装期直接指定版本或关闭自动更新
X_DISK_VERSION=v0.1.0 X_DISK_AUTO_UPDATE=0 \
  curl -fsSL https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.sh | bash

# 卸载包装脚本及全部已下载版本
x-disk self-uninstall
```

---

## 1. 命令总览

`x-disk` 是集成了**服务端守护进程**、**本地挂载器**、**HTTP 远程管理客户端**及 **契约工具** 的单二进制程序：

| 子命令 | 作用 | 运行模式 |
| :--- | :--- | :--- |
| `x-disk serve` | 启动控制面 API、Web 控制台、WebDAV 网关与可选 SMB 2/3 网关 | 常驻服务端进程 |
| `x-disk mount <TARGET>` | 将网盘挂载到本地空目录（FUSE 或无驱动协议挂载） | 前台挂载进程 |
| `x-disk health` | 查询运行中 Server 的健康状态与数据库后端 | HTTP 客户端 |
| `x-disk secret ...` | 管理服务端 AEAD 加密密钥（支持热重建引用挂载） | HTTP 客户端 |
| `x-disk proxies ...` | 管理全局出站代理（HTTP / HTTPS / SOCKS5 / SOCKS5h） | HTTP 客户端 |
| `x-disk mounts ...` | 动态查看、添加或移除挂载点（支持持久化） | HTTP 客户端 |
| `x-disk tui` | 交互式终端控制台：总览、挂载、文件浏览与传输、密钥、代理、日志 | HTTP 客户端（常驻界面） |
| `x-disk driver ...` | 查看内置存储驱动能力矩阵与配置指南 | 本地离线 |
| `x-disk spec export` | 从 Rust SSOT 导出 OpenAPI 3.1 与 JSON Schema | 本地离线 |

查看版本与任意命令完整参数：

```bash
x-disk --version
x-disk <子命令> --help
```

---

## 2. 启动服务端 (`x-disk serve`)

### 2.1 数据库与静态加密模式

服务端默认使用当前目录下的 SQLite（`sqlite://x-disk.db?mode=rwc`），也支持 PostgreSQL、MySQL 或无库临时模式：

```bash
# 1) 默认本地 SQLite + AEAD 主密钥 + 控制面令牌
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve --bind 127.0.0.1:8080

# 2) PostgreSQL（也可用 --database-url 显式传入）
X_DISK_DATABASE_URL="postgres://user:pass@127.0.0.1:5432/xdisk" \
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve --bind 127.0.0.1:8080

# 3) MySQL
X_DISK_DATABASE_URL="mysql://user:pass@127.0.0.1:3306/xdisk" \
X_DISK_MASTER_KEY="change-me-in-prod" X_DISK_API_TOKEN="dev-token" \
  x-disk serve --bind 127.0.0.1:8080

# 4) 无数据库临时演示模式（不加密落盘，自动挂载内存盘 /demo）
x-disk serve --no-db --bind 127.0.0.1:8080
```

> **鉴权说明**：设置 `--api-token`（或 `X_DISK_API_TOKEN`）后，控制面 API、Web 控制台登录及 WebDAV 网关都会启用鉴权：
> - HTTP API：支持 `Authorization: Bearer <token>` 或控制台登录后签发的 HttpOnly Session Cookie；
> - WebDAV 客户端：用户名任意，密码填 `<token>`（HTTP Basic Auth）。

### 2.2 WebDAV、Web 控制台与块预读缓存

`x-disk serve` 默认在同一监听端口同时暴露：
- 控制面 API：`/api/v1/*`（含 OpenAPI `/api/v1/openapi.json` 与 SSE 指标流 `/api/v1/metrics/stream`）
- WebDAV 网关：`/dav/`
- Web 控制台：若存在 `./web/dist/index.html` 或通过 `--web-dir <DIR>`（`X_DISK_WEB_DIR`）指定，则自动托管静态资源于 `/`

常用增强参数：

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

- `--mount <VFS_PATH=LOCAL_DIR>` 可重复传入，用于快速启动本地目录挂载。
- `--enable-direct-link` 允许支持预签名直链的驱动（如 S3/R2）对 WebDAV `GET`/`HEAD` 返回 `302` 直链。
- `--cache-dir` 开启基于 `redb` 的磁盘分块预读缓存（仅作用于远端/云盘驱动，不缓存 `/demo` 与本地目录）。

### 2.3 开启 SMB 2/3 局域网/本地共享

无需任何内核驱动，即可将同一 VFS 命名空间通过 SMB 2/3 共享给系统原生文件管理器：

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

- `--smb-bind [<ADDR>]`：可写 `HOST:PORT` 或仅端口（如 `1445` 默认监听 `127.0.0.1:1445`；`--smb-bind` 不带值也默认 `127.0.0.1:1445`；监听 `445` 通常需要管理员权限）。
- SMB 密码优先级：`X_DISK_SMB_PASSWORD`，未设置时自动沿用 `--api-token` / `X_DISK_API_TOKEN`。
- 可选 `--smb-read-only`（只读共享）与 `--smb-leases`（启用客户端租约读缓存，注意多端同时修改同一文件时建议保持关闭以保证一致性）。

客户端挂载示例：
- **macOS**：`mount_smbfs '//x-disk:<密码>@127.0.0.1:1445/x-disk' ~/mnt`（或在 Finder 按 `Cmd+K` 连接 `smb://127.0.0.1:1445/x-disk`）
- **Linux**：`sudo mount -t cifs //127.0.0.1/x-disk /mnt/xdisk -o port=1445,username=x-disk,password=<密码>`
- **Windows**：映射端口或通过 SMB 客户端连接共享名 `x-disk`

---

## 3. 挂载到本地目录 (`x-disk mount`)

`x-disk mount <TARGET>` 会直接读取数据库持久化配置（或 `--no-db` / `--mount`），将全部挂载点聚合挂到一个**已存在的空目录** `<TARGET>`：

```bash
mkdir -p /tmp/x-disk-mnt
X_DISK_MASTER_KEY="change-me-in-prod" \
  x-disk mount /tmp/x-disk-mnt --cache-dir ./x-disk-cache
```

> **Windows 挂载点**：与 Unix 相反，Windows 上 WinFsp 要求 `<TARGET>` **尚不存在**（WinFsp 自己创建挂载点目录，卸载或进程退出时随之删除），且要落在一个已存在的目录内：
>
> ```powershell
> x-disk mount C:\Users\me\x-disk-mnt   # 该路径不能事先建出来
> ```

### 3.1 `--via` 挂载路线选择

| `--via` 值 | 机制 | 前置要求与安全边界 |
| :--- | :--- | :--- |
| `auto`（默认） | 优先检测并使用 FUSE；若不支持，在 macOS 上自动降级为 SMB 协议挂载并提示缺失项 | 兼容无内核驱动的 macOS 开箱即用 |
| `fuse` | 经 `unifuse`（Linux `rfuse3` / macOS `macFUSE` / Windows `WinFsp`）挂载 | 需宿主机安装对应 FUSE 驱动；支持 `--allow-other` |
| `smb` | 进程内启动回环 SMB 网关，调用系统自带 SMB 客户端挂载 | 仅支持 macOS；免 sudo，每次生成一次性随机口令，挂载表不泄露密码 |
| `webdav` | 进程内启动回环 WebDAV 网关，调用系统客户端挂载 | 仅支持 macOS；凭据在随机 URL 路径中，本机其他进程可通过挂载表地址访问 |
| `nfs` | 进程内启动回环 NFSv3 网关，免 sudo 挂载 | 仅支持 macOS；NFSv3 无鉴权，仅监听 `127.0.0.1` 回环边界 |

### 3.2 FUSE 宿主机环境准备

- **Linux (FUSE 3)**：安装 `fuse3`（确保存在 `/dev/fuse` 与 `fusermount3`），并保证当前用户有 `/dev/fuse` 读写权限；使用 `--allow-other` 时需在 `/etc/fuse.conf` 开启 `user_allow_other`。
- **macOS (macFUSE)**：安装 `brew install --cask macfuse`，并在恢复模式启动安全性中允许第三方内核扩展后重启（出现 `/dev/macfuse*` 即就绪）；否则可直接使用默认的 `--via auto`（自动走 SMB）或 `--via nfs`。
- **Windows (WinFsp)**：安装 WinFsp（`https://winfsp.dev/`）。

> **退出与卸载**：按下 `Ctrl-C` / 发送 `SIGTERM`，或手动在系统层卸载 `<TARGET>` 都会触发写入暂存刷新并安全退出 `x-disk mount`。

---

## 4. 远程管理运行中的 Server（HTTP 客户端命令）

先配置目标地址与令牌（或每次通过 `--server` 和 `--token` 传参）：

```bash
export X_DISK_SERVER="http://127.0.0.1:8080"
export X_DISK_API_TOKEN="dev-token"
```

### 4.1 健康检查与驱动指南

```bash
x-disk health
x-disk driver list
x-disk driver guide quark      # 可选: memory / local / s3 / g_drive / baidu / quark
```

### 4.2 密钥托管 (`x-disk secret`)

密钥在服务端通过 `XChaCha20Poly1305` 加密存库，绝不以明文返回给客户端或写入日志；更新已挂载驱动引用的密钥时，服务端会自动探测新凭据有效性并热重建挂载实例：

```bash
# 创建或更新密钥
x-disk secret set r2-sk --value "<SECRET_VALUE>" --description "Cloudflare R2"

# 列出密钥摘要（仅返回 key、描述、时间戳）
x-disk secret list

# 删除密钥
x-disk secret delete r2-sk
```

### 4.3 全局出站代理 (`x-disk proxies`)

支持为云盘驱动流量配置全局 HTTP / HTTPS / SOCKS5 / SOCKS5h 代理：

```bash
x-disk proxies set corp-socks \
  --name "公司 SOCKS5 出口" \
  --protocol socks5h \
  --host 127.0.0.1 \
  --port 1080 \
  --no-proxy "127.0.0.1,localhost"

# 更新代理配置但保留已有加密密码
x-disk proxies set corp-socks \
  --name "公司 SOCKS5 出口" \
  --protocol socks5h \
  --host 127.0.0.1 \
  --port 1081 \
  --keep-existing-password

x-disk proxies list
x-disk proxies delete corp-socks   # 若仍被活跃挂载引用会返回冲突错误
```

### 4.4 动态管理挂载点 (`x-disk mounts`)

所有敏感字段均推荐使用 `secret://<key>` 引用：

```bash
# 查看与卸载挂载
x-disk mounts list
x-disk mounts rm /r2

# 1) 内存盘 / 本地目录
x-disk mounts add-memory --path /scratch
x-disk mounts add-local --path /docs --root-dir /data/docs --readonly

# 2) Cloudflare R2 / S3
x-disk mounts add-s3 \
  --path /r2 \
  --endpoint "https://<ACCOUNT_ID>.r2.cloudflarestorage.com" \
  --bucket "my-bucket" \
  --region "auto" \
  --access-key-id "<ACCESS_KEY_ID>" \
  --secret-access-key "secret://r2-sk" \
  --proxy-id corp-socks

# 3) Google Drive（支持直接解析 OAuth JSON 文件）
x-disk mounts add-gdrive \
  --path /gdrive \
  --oauth-json ./client_secret.json \
  --refresh-token "secret://gdrive-rt" \
  --proxy-id corp-socks

# 4) 百度网盘（支持直接用 --auth-code 换取 refresh_token）
x-disk mounts add-baidu \
  --path /baidu \
  --app-key "<APP_KEY>" \
  --secret-key "secret://baidu-sk" \
  --auth-code "<AUTH_CODE>" \
  --root-path "/apps/x-disk"

# 5) 夸克网盘（推荐先将浏览器完整 Cookie 存入 secret://quark-cookie）
x-disk mounts add-quark \
  --path /quark \
  --cookie "secret://quark-cookie" \
  --root-fid "0"
```

### 4.5 终端控制台 (`x-disk tui`)

在 SSH 里或没有桌面的机器上，一条命令打开运行中 Server 的控制台：4.2–4.4 节的密钥、代理与挂载都能在这里管，还能在终端里看指标与日志、浏览网盘、上传和下载文件。它只连接已经启动的 Server，不会自己启动一个：

```bash
x-disk tui                                    # 连接 X_DISK_SERVER，令牌取 X_DISK_API_TOKEN
x-disk tui --server http://127.0.0.1:8080 --token "dev-token"
```

- 标准输入和输出都要是终端，否则不启动（退出码非 0）。窗口至少 60×20，再小就只提示「终端太小」。
- 连不上 Server、令牌不被接受都不算启动失败：界面照常打开，进入「连接」页，改地址或令牌后按 `Enter` 重连。
- 令牌建议走 `X_DISK_API_TOKEN`，不要留在 shell 历史里。凭据的值与代理的密码在界面上是星号，也不进日志。

| 范围 | 键 | 作用 |
| :--- | :--- | :--- |
| 全局 | `1`–`6`、`Tab` / `Shift+Tab`、`←` / `→` | 切换页签：总览、挂载、文件、密钥、代理、日志 |
| | `r` | 刷新当前页；文件页让 Server 重新问网盘，绕过它的缓存 |
| | `?` | 帮助：当前页的全部键位 |
| | `Esc` | 关闭浮层、清除底部的提示；文件页里回到上级目录 |
| | `Ctrl+X` | 取消屏幕上正在传的那一个（排队的下一个照常进行） |
| | `Ctrl+R` | 重新打开指标流 |
| | `q` / `Ctrl+C` | 退出；有传输在进行时先把它停掉 |
| 列表 | `↑` / `↓`、`k` / `j`、`g` / `G` | 移动、第一项、最后一项 |
| | `/` | 按子串过滤挂载、文件、密钥、代理；`Enter` 写完，`Esc` 清除 |
| | `Enter` | 进入目录；查看或编辑一个挂载、密钥、代理；启停宿主机本地挂载 |
| | `a` / `e` / `d` | 新增 / 编辑 / 删除挂载、密钥、代理；删除要再按一次 `Enter` 确认 |
| 文件页 | `Backspace` | 回到上级目录 |
| | `n` / `e` / `c` / `d` | 新建目录 / 改名 / 复制 / 删除（目录连同里面的东西一起） |
| | `u` / `s` | 上传到这里 / 下载到本机；相对路径从启动 `x-disk tui` 的目录算起，`~` 是主目录 |
| 表单 | 字符、`←` / `→`、`Home` / `End`、`Ctrl+A` / `Ctrl+E` / `Ctrl+U` | 编辑当前字段 |
| | `Tab` / `Shift+Tab`、`Space` | 下一 / 上一字段；勾选，或在几个选项里轮换 |
| | `Ctrl+Y` | 在保密字段里引用 Server 托管的密钥（`secret://<key>`） |
| | `Enter` / `Esc` | 提交 / 取消 |
| 连接页 | 字符、`Tab`、`Enter`、`Ctrl+C` | 写地址或令牌 / 在两者间切换 / 连接 / 退出 |

一次只传一个文件，其余排队。本机或服务端已有同名文件时，都要再按一次 `Enter` 才覆盖；上传前控制台会向 Server 核对有没有同名文件（列表里看不到的，也让 Server 直接问一次网盘），核对不上时表单会写明，再按一次 `Enter` 才不经核对直接传。只能上传文件，目录不传。下载先写成 `<文件名>.part`，传完再改名，中途取消不留残余文件；保存的位置是目录，或者旁边已经有 `<文件名>.part`（比如上次被强杀留下的）时不会动它，先把它改名或挪走再传。

**终端没有恢复时。** 正常退出、`Ctrl+C`、`SIGTERM` 和 panic 都会把终端还原；只有 `kill -9` 这类来不及处理的方式会把它留在原始模式（不回显，看不到自己敲的命令）。这时执行 `reset` 或 `stty sane` 即可；在 tmux 里也可以直接关掉那个会话。

---

## 5. 环境变量速查

| 变量名 | 用途 | 默认值 |
| :--- | :--- | :--- |
| `X_DISK_DATABASE_URL` | 数据库连接串（`sqlite:` / `postgres://` / `mysql://`） | `sqlite://x-disk.db?mode=rwc` |
| `X_DISK_MASTER_KEY` | AEAD 加密主密钥（建议通过环境变量注入，勿写入命令行历史） | - |
| `X_DISK_API_TOKEN` | 控制面 API / WebDAV / 控制台鉴权令牌 | -（不设则为开放模式） |
| `X_DISK_SERVER` | CLI 客户端连接的目标 Server URL | `http://127.0.0.1:8080` |
| `X_DISK_WEB_DIR` | Web 控制台构建产物目录（`index.html` 所在目录） | 若存在则自动用 `./web/dist` |
| `X_DISK_CACHE_DIR` | 块预读缓存目录（设置即开启缓存） | 关闭 |
| `X_DISK_SMB_BIND` | SMB 2/3 网关监听地址 | 关闭 |
| `X_DISK_SMB_USER` | SMB 账号用户名 | `x-disk` |
| `X_DISK_SMB_SHARE` | SMB 共享名称 | `x-disk` |
| `X_DISK_SMB_PASSWORD` | SMB 密码（未设置时沿用 `X_DISK_API_TOKEN`） | - |
| `X_DISK_SMB_READ_ONLY` | 是否开启 SMB 只读模式 | `false` |
| `X_DISK_SMB_LEASES` | 是否开启 SMB 客户端租约读缓存 | `false` |
| `X_DISK_BIN_DIR` | 一键安装脚本生成的 Wrapper 路径目录 | `~/.local/bin` |
| `X_DISK_HOME` | 多版本二进制与 `current` 软链存放目录 | `~/.local/share/x-disk` |
| `X_DISK_AUTO_UPDATE` | Wrapper 是否自动检测新版本（`1` 开启 / `0` 关闭） | `1` |
| `X_DISK_UPDATE_INTERVAL` | Wrapper 自动检测最小间隔（秒） | `86400` |
| `X_DISK_VERSION` | 安装期固定下载的 Release Tag（如 `v0.1.0`） | 最新 Release |
| `RUST_LOG` | 日志过滤级别（如 `info`、`x_disk_drivers=debug`） | `info` |
