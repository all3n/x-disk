# 里程碑 17–22：终端控制台（`x-disk tui`）

> 状态：M17、M18 已完成，M19–M22 尚未实现。已定的决定见本文第 5 节的 D1、D2。基线为 `main` @ `390c8ee`，实现分支 `feat/tui-terminal-console`。
> 文中的行号以该提交为准；实现时以函数名为准。

## 1. 背景

管理一个运行中的 x-disk 服务端，现在有两条路：浏览器里的 Web 控制台，和逐条执行的客户端子命令 `health`、`secret`、`proxies`、`mounts`（`docs/zh/cli.md` 第 4 节）。SSH、没有桌面的服务器、`docker exec` 进去的容器里没有浏览器；客户端子命令一次只做一件事，看不到指标随时间的变化，网盘的凭据失效了（`specs/contracts/vfs-semantics.md` 第 15 节）也不会自己出现在眼前。

这个计划给 `x-disk` 加一个子命令 `x-disk tui`：在终端里打开一个常驻界面，覆盖控制台的主要能力——实时总览，挂载、密钥、代理的管理，文件浏览与上传下载。它和控制台、客户端子命令一样，是服务端的另一个入口：自己不装配驱动，也不持有数据。

勘察得到的实现约束（行号见基线提交）：

- **客户端模式已经有了。** `ClientOpts`（`crates/x-disk-cli/src/main.rs:263-272`）给出 `--server` / `X_DISK_SERVER`（默认 `http://127.0.0.1:8080`）与 `--token` / `X_DISK_API_TOKEN`。四个客户端子命令用 `reqwest` 加 Bearer 令牌；辅助函数 `build_request`、`request_failure`、`send_json`、`send_empty`、`format_server_error`（`main.rs:1262-1340`）与 `send_create_mount`（`main.rs:1733`）都是 `main.rs` 里的自由函数，结果直接 `println!`。没有客户端封装，也没有配置文件、本地套接字或 pidfile。
- **管理面够用，不需要新增接口。** 控制面在 `/api/v1` 下有 20 个路径、27 个操作（`specs/openapi/control-plane.yaml`），请求与响应的类型都在 `x-disk-spec` 里带着 serde 派生。实时数据只有一条 SSE 指标流；文件的上传、下载、改名、复制、删除、建目录不在控制面里，走同一端口的 WebDAV 网关 `/dav`。所以 `specs/` 不用改。

  | 用途 | 接口 | 首版 |
  | :--- | :--- | :--- |
  | 连接与状态 | `GET /auth/status`、`GET /health` | 用 |
  | | `GET /system/status` | 不用，主机与进程的占用取自指标流 |
  | 实时数据 | `GET /metrics/stream`（SSE） | 用 |
  | 挂载 | `GET` / `POST` / `PUT` / `DELETE /mounts`、`GET /mounts/config`、`GET /drivers/schemas` | 用 |
  | | `POST /drivers/g_drive/exchange-code`、`POST /drivers/baidu/exchange-code`、`POST /drivers/g_drive/parse-oauth-json` | 不用（3.8 节） |
  | 宿主机本地挂载 | `GET` / `POST` / `DELETE /local-mount` | 用 |
  | 密钥 | `GET /secrets`、`PUT` / `DELETE /secrets/{key}` | 用 |
  | 代理 | `GET /proxies`、`PUT` / `DELETE /proxies/{id}` | 用 |
  | 文件元数据 | `GET /fs/list` | 用 |
  | | `GET /fs/stat` | 不用，列表里的条目已带元数据 |
  | 文件内容与命名空间 | WebDAV `/dav`：`GET`、`PUT`、`MKCOL`、`DELETE`、`MOVE`、`COPY` | 用 |
  | 浏览器会话 | `POST /auth/login`、`POST /auth/logout`、`GET /openapi.json` | 不用 |

- **日志会冲坏界面。** `init_tracing()`（`main.rs:495-501`）用 `tracing_subscriber::fmt()` 的默认 writer，也就是标准输出；`main()` 在解析参数之前就调用它。界面接管终端之后，任何一行日志都会被画进界面里。
- **指标只有累计值。** `MetricsSnapshot`（`crates/x-disk-spec/src/api.rs:161`）每 5 秒一条（`METRICS_EVERY`，`crates/x-disk-api/src/lib.rs:1750`）。没有每个挂载的吞吐，也没有并发连接数；能算出速率的只有块缓存的 `bytes_served`，而且只在服务端开了 `--cache-dir` 时才有这个字段。
- **没有任何 TUI 依赖。** `Cargo.lock` 里没有 ratatui、crossterm、unicode-width。

**为什么是服务端的客户端，而不是把后端装进 TUI 进程**（决策 D1）。挂载、凭据续期、写入暂存这些长生命周期的东西归服务端所有，界面关掉不该影响它们。`put_secret` 保存密钥后逐个挂载核对并重建（`rebuilt_on`，`crates/x-disk-api/src/lib.rs:1282`）这类业务逻辑只在服务端有一份，进程内装配要么照搬一份，要么自己再起一个监听。两个进程打开同一个 SQLite 库各自挂载还会互相打架。

## 2. 里程碑总览

| 编号 | 名称 | 优先级 | 规模 | 依赖 |
| :--- | :--- | :--- | :--- | :--- |
| M17 | 控制面客户端收拢 | P0 | 小 | 无 |
| M18 | `tui` 骨架与总览 | P0 | 大 | M17 |
| M19 | 挂载管理与本地挂载 | P0 | 中 | M18 |
| M20 | 密钥与代理 | P1 | 小 | M18 |
| M21 | 文件浏览与传输 | P1 | 中 | M18 |
| M22 | 文档与收尾 | P1 | 小 | M19、M20、M21 |

顺序 M17 → M18 → M19 → M20 → M21 → M22。M19 到 M21 互不依赖，哪一块更急可以提前。页签随各自的里程碑出现，做完之前不出现在页签栏里。

### 每个里程碑的共同门禁

- 契约先行：本计划不新增管理面接口，`specs/` 不变。实现中如果发现必须新增，先停下来改契约。
- `./manager check` 通过（fmt、clippy `-D warnings`、test、`deps-check`、`web-check`）。
- `cargo run -p x-disk-cli -- spec export --out-dir specs` 之后 `git diff --exit-code specs` 为空。
- `cargo tree -i crossterm` 只出现一个版本（M18 起）。依赖升级可能带进第二个，那等于两个库各改各的终端状态。
- 手工验收对着临时实例做，不用真实的服务端、令牌和网盘凭据（3.12 节）。
- 终端干净：每轮手工验收的退出之后，回显与 `Ctrl+C` 正常，没有留在备用屏里。
- 每个里程碑通过门禁后立即提交（AGENTS.md 第 6 节）。

## 3. 设计

这一节是方案。实现与它不一致的地方记在第 4 节各里程碑的「与原方案的出入」里，两者不一致时以那里为准。

### 3.1 命令

```bash
# 连接默认地址 http://127.0.0.1:8080，令牌取 X_DISK_API_TOKEN
x-disk tui

# 指定地址；令牌建议走环境变量，不留在 shell 历史里
X_DISK_API_TOKEN=dev-token x-disk tui --server http://127.0.0.1:9090
```

- 参数只有 `ClientOpts` 已有的两个。不新增配置项，也不新增配置文件。
- 退出码：正常退出（`q`、`Ctrl+C`、`SIGTERM`）为 0；标准输入或标准输出不是终端、终端初始化失败为非 0。连不上服务端不算启动失败：界面照常打开，显示“无法连接”的全屏状态（3.5 节），可以改地址、重试或退出。
- 不记住上一次的地址与令牌。令牌不落盘（AGENTS.md 的凭据红线），地址每次由 `--server` 或环境变量给出。

### 3.2 落点与依赖

代码放在 `x-disk-cli` 的目录模块 `crates/x-disk-cli/src/tui/` 里，不新建 crate（决策 D3）。理由：它属于入口层（AGENTS.md 第 1 节），发布形态是单个二进制；`local_mount.rs` 与 `proto_mount.rs` 已经是“大功能作为 CLI crate 里的独立模块”的先例；仓库拓扑不变，`deps-check` 不涉及（它只约束协议层与 API 层，`manager:461-478`）。`main.rs` 已经 2674 行，界面的代码一行都不进去，只加一个子命令变体（`Commands`，`main.rs:59-99`）和一个分发分支（`main.rs:469-483`）。

| 文件 | 职责 | 做 I/O |
| :--- | :--- | :--- |
| `src/client.rs` | 控制面客户端（M17 从 `main.rs` 搬来并补全） | 是 |
| `src/tui/mod.rs` | `run()`：终端的接管与恢复、事件循环、任务的派发 | 是 |
| `src/tui/message.rs` | `Message`（送进界面的事件）与 `Effect`（界面要求执行的请求） | 否 |
| `src/tui/app.rs` | `App`：全部状态与 `update(Message)` | 否 |
| `src/tui/view/` | 各页签、浮层与全屏状态的绘制 | 否 |
| `src/tui/input.rs` | 单行输入框，普通与掩码两种 | 否 |
| `src/tui/form.rs` | 由驱动的 JSON Schema 生成表单，把表单装回 JSON | 否 |
| `src/tui/transfer.rs` | 上传与下载任务 | 是 |
| `src/tui/log_buffer.rs` | 日志的内存缓冲，作为 tracing 的 writer | 否 |

依赖加在根 `Cargo.toml` 的 `[workspace.dependencies]`，`x-disk-cli` 里照例 `workspace = true`：

```toml
ratatui = { version = "0.30", default-features = false, features = ["crossterm_0_29"] }
crossterm = { version = "0.29", features = ["event-stream"] }
```

- Ratatui 0.30.2 是写这份设计时的最新稳定版：纯 Rust，没有 C 依赖，最低 Rust 1.88，低于工作区的 1.95；四个发布目标都在它支持的平台上，实机编译在 M18 验收。
- 默认特性里的 `all-widgets`（日历）、`macros`、`layout-cache`、`underline-color` 用不上，按工作区一贯的做法关掉（`reqwest`、`sysinfo`、`sqlx` 都是 `default-features = false`）。
- `crossterm_0_29` 是 Ratatui 0.30 用来钉住 crossterm 版本的特性名，另有一个 `crossterm_0_28` 对接旧版。直接依赖的 `crossterm` 必须也是 0.29，两处才会合并成同一份；`event-stream` 提供 `EventStream`，让按键事件能进 `tokio::select!`。
- 已经在工作区、直接沿用的：`reqwest`（已开 `stream`）、`futures`、`percent-encoding`、`serde_json`、`tracing-subscriber`、`thiserror`。
- 发布流程不用改：仍然是单个 `x-disk` 二进制，`scripts/install.sh` 与 `.github/workflows/release.yml` 不感知这个变化。二进制大了：M18 实测（macOS arm64，release 配置）从 34.97 MiB 到 35.73 MiB，多 0.76 MiB，2.2%。

### 3.3 架构：单事件循环，消息驱动

```
事件源 ──mpsc──▶ 取一批消息 ──▶ App::update(Message) ──▶ Effect ──▶ tokio::spawn
   ▲                                                                     │
   └───────────────────── 结果作为新的 Message 送回 ─────────────────────┘

状态有变化时才 terminal.draw(view)
```

事件源有六个：按键与终端尺寸（crossterm 的 `EventStream`）、指标流任务、请求任务、传输任务、定时器、信号。

- **只有事件循环这一个任务修改 `App`。** 其他任务只往消息通道里发消息。
- **`App::update` 不做 I/O。** 它只改状态，返回零个或多个 `Effect`（“列出这个目录”“保存这个挂载”）。执行交给 `tokio::spawn`，结果作为 `Message` 送回来。
- **序号防乱序。** 每个请求带一个递增的序号，`App` 记着每类数据当前要的是第几号；结果回来时序号不是最新的就丢弃。连按两下进入不同目录时，先发的列表后到，不能覆盖当前目录。
- **绘制。** 每处理完一批消息画一帧。取到第一个消息后用非阻塞接收把已经排队的消息一并取完，快速滚动或整段粘贴时不会每按一下键画一帧。
- **定时器。** 每 250 ms 一个 tick，驱动时钟、重连倒计时、进度条与加载指示。
- **按需拉取。** 进入某个页签时拉它要的数据，`r` 刷新时再拉。挂载表、密钥表、代理表读的都是服务端的本地状态，不触达网盘，所以每次进入都拉。

这样拆之后，状态转移可以在不开终端、不连网络的情况下测：往 `update` 里喂 `Message`、断言状态；绘制用 Ratatui 的 `TestBackend` 画进缓冲区再断言内容（3.12 节）。

### 3.4 终端的接管与恢复

- **进入之前**先确认标准输入和标准输出都是终端（`std::io::IsTerminal`）。不是就打印一行说明、以失败退出，不进原始模式。重定向输出（`x-disk tui | cat`）和没有 TTY 的 CI 都落在这条路上。
- **接管与恢复**用 `ratatui::init()` 与 `ratatui::restore()`：进入备用屏与原始模式，并装上 panic 钩子，panic 时先恢复终端再打印。
- **所有退出路径都先恢复终端再返回**，`main()` 里的 `eprintln!("error: …")` 因此落在正常屏幕上。退出的几条路：`q`（输入框没有焦点时）；`Ctrl+C`——原始模式下终端不再把它变成 `SIGINT`，而是作为一个按键事件送来，必须显式处理；`SIGTERM`（`kill`、`./manager stop`），监听方式沿用 `until_signalled`（`main.rs:1917`）；启动失败。
- **`kill -9` 恢复不了**，任何 TUI 都一样。文档写明：之后执行 `reset`，或者重开一个终端。
- **日志不进终端。** `main()` 改为先解析参数、再初始化日志；`tui` 不写标准输出，而是把日志写进进程内的有界缓冲（最近 1000 行），「日志」页显示它。做法是给 `tracing_subscriber::fmt()` 一个自定义的 `MakeWriter`，`x-disk-api` 的测试里已有一处同样的写法（`crates/x-disk-api/src/lib.rs:2718-2731`）。`RUST_LOG` 照常生效。
- **终端太小**（宽或高小于 60×20）时不画各页签，只画一行“终端太小：至少 60×20，当前 W×H”，放大后自动恢复。中文按双宽计算，Ratatui 自带按 Unicode 宽度排版。

### 3.5 数据获取

**指标流。** 一个独立任务用 `reqwest` 的 `bytes_stream()` 读 `GET /api/v1/metrics/stream`，交给 SSE 解析器（纯函数：喂字节分片，吐事件）。连接建立时服务端先把每个挂载的凭据状态各发一条 `credential`，再发第一条 `metrics`（`stream_metrics`，`crates/x-disk-api/src/lib.rs:1721`），所以界面一连上就有完整的状态。之后每 5 秒一条 `metrics`；凭据状态有变化时，变化的那条 `credential` 排在那一次的 `metrics` 之前（契约第 15 节）。

**断线。** 流结束或出错时，界面头的状态变成“指标流：重连中（n 秒）”，按 1、2、4、8、16、30 秒退避重连，连上后归零；`Ctrl+R` 立即重连。重连期间其余功能照常，它们是各自独立的请求。

**启动序列。**

1. `GET /api/v1/auth/status`。`auth_required` 而未通过时，显示“需要令牌”的全屏输入（掩码），提交后重查。
2. `GET /api/v1/health`、`GET /api/v1/mounts`、`GET /api/v1/local-mount`，启动指标流，进入总览。

**连不上**（连接被拒、3 秒内没有应答、应答不是这个服务的 JSON）时显示全屏的“无法连接到 `<地址>`”，附一句提示（服务端是否已启动、地址是否对）。`r` 重试，`e` 修改地址与令牌，`q` 退出。

**超时。** 普通请求 10 秒。保存密钥时服务端可能要等网盘核对，最多 15 秒（契约第 15 节），这一类给 20 秒。上传与下载不限时。

**两种鉴权失败分开处理**（契约第 2 节）。`401 VFS_AUTH_EXPIRED` 是网关自己的鉴权没过：任何请求拿到它都回到“需要令牌”的全屏状态。`502 VFS_CREDENTIAL_EXPIRED` 是云盘拒绝了自己的凭据：提示到挂载页重新授权，不提示换令牌。

### 3.6 页面

页签六个，键位 `1`–`6`：

| 页签 | 内容 | 数据来源 |
| :--- | :--- | :--- |
| 1 总览 | 健康与版本、运行时长；挂载与凭据状态；进程与主机的处理器和内存；块缓存；宿主机本地挂载 | 指标流、`/health`、`/mounts`、`/local-mount` |
| 2 挂载 | 挂载表：路径、驱动、读写、代理、凭据状态 | `/mounts`、`/mounts/config`、`/drivers/schemas` |
| 3 文件 | 当前目录的条目：名称、类型、大小、修改时间；底部的传输面板 | `/fs/list`、WebDAV `/dav` |
| 4 密钥 | 密钥表：键、描述、更新时间 | `/secrets` |
| 5 代理 | 代理表：名称、协议、地址、是否设了密码 | `/proxies` |
| 6 日志 | 本进程最近的日志 | 内存缓冲 |

总览在 80×24 下的样子（示意，以实现为准）：

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ x-disk 0.1.0 | 127.0.0.1:8080 | 已连接 | 指标流正常              12:03:45    │
│ 1 总览   2 挂载   3 文件   4 密钥   5 代理   6 日志                          │
├──────────────────────────────────────────────────────────────────────────────┤
│ 挂载 (3)                                                       进程 CPU 3.2% │
│ /r2     s3     读写  凭据 正常                                   内存 84 MiB │
│ /baidu  baidu  读写  凭据 已失效: refresh_token 已失效   [重新授权]          │
│ /quark  quark  读写  凭据 即将过期                          运行 2 天 3 小时 │
├────────────────────────────────────────┬─────────────────────────────────────┤
│ 块缓存            命中率 96.4%         │ 读取速率 (最近 5 分钟)              │
│ 占用 [#######.............]            │                #                    │
│ 512 MiB / 1 GiB                        │     .    #  #  #       #   12.4 MB/s│
│ 命中 12,345  未命中 460                │   . # ## # ## # # # # #             │
│ 淘汰 12  错误 0                        │                                     │
├────────────────────────────────────────┴─────────────────────────────────────┤
│ 本地挂载  ~/x-disk  已挂载 (smb)  自 12:01                                   │
├──────────────────────────────────────────────────────────────────────────────┤
│ j/k 移动  Enter 查看  r 刷新  1-6 切换页签  ? 帮助  q 退出                   │
└──────────────────────────────────────────────────────────────────────────────┘
```

- **凭据状态**在总览的挂载表和挂载页里都有，由 `credential` 事件即时更新，不等下一次拉取。文案按契约第 15 节的表：`valid` 正常、`expiring` 即将过期、`expired` 已失效（附网盘的话 `reason`）、`unknown` 未核对。没有凭据可说的挂载（本地目录、内存盘、S3）不显示这一项。已失效的排在最前，带“重新授权”入口。
- **块缓存**取自 `MetricsSnapshot.block_cache`。命中率是 `hits / (hits + misses)`；占用是 `stored_bytes / capacity_bytes`；读取速率是相邻两个快照 `bytes_served` 的差除以时间差，保留最近 60 个点画成迷你图，也就是 5 分钟。服务端重启后计数从头开始，差值为负的那一个点不画。
- **速率只统计经过块缓存的读。** 本地目录、内存盘和走直链的下载不经过缓存，不在其中。服务端没开块缓存时，这一块显示“未启用：`x-disk serve --cache-dir <DIR>`”。
- **资源**取自 `MetricsSnapshot.resources`：进程的处理器占用、常驻内存与运行时长，主机的处理器与内存占用（`ResourceUsage`，`crates/x-disk-spec/src/api.rs:226`）。
- **「日志」页是 TUI 进程自己的日志**（请求失败、重连之类），不是服务端的日志。服务端目前不对外提供日志流（本文第 7 节）。

### 3.7 键位

| 范围 | 键 | 作用 |
| :--- | :--- | :--- |
| 全局 | `1`–`6`、`←` / `→` | 切换页签 |
| | `Tab` / `Shift+Tab` | 下一 / 上一页签 |
| | `r` | 刷新当前页签的数据；文件页绕过缓存重新列目录 |
| | `Ctrl+R` | 重连指标流 |
| | `?` | 帮助浮层，列出当前页的键位 |
| | `q` | 退出 |
| | `Ctrl+C` | 随时退出 |
| | `Esc` | 关闭浮层；文件页里回到上级目录 |
| 列表 | `↑` / `↓`、`k` / `j` | 移动 |
| | `Enter` | 打开或查看 |
| | `a` / `e` / `d` | 新增 / 编辑 / 删除；删除要再按一次 `Enter` 确认 |
| | `/` | 按子串过滤，`Esc` 清除 |
| | `g` / `G` | 第一项 / 最后一项 |
| 表单 | 字符、`←` / `→`、`Backspace`、`Home` / `End` | 编辑当前字段 |
| | `Tab` / `Shift+Tab` | 下一 / 上一字段 |
| | `Space` | 切换勾选框 |
| | `↑` / `↓` | 在单选列表里选 |
| | `Ctrl+Y` | 在保密字段里从已有密钥中选一个，填入 `secret://<key>` |
| | `Enter` / `Esc` | 提交 / 取消 |
| 全屏状态 | `r` / `e` / `q` | 重试 / 修改地址与令牌 / 退出 |
| 文件页 | `n` / `e` / `c` | 新建目录 / 改名 / 复制 |
| | `u` / `s` | 上传 / 下载 |
| | `Ctrl+X` | 取消当前的传输 |

浮层（表单、确认、帮助）是模态的：按键先交给浮层，浮层不处理的才到底下那一页。输入框有焦点时，字符与编辑键都作为输入处理，数字、`q`、`r` 不会触发对应的全局动作；只有表单自己列出的那几个键（`Tab`、`Enter`、`Esc`、`Space`、`Ctrl+Y`、`Ctrl+C`）例外。

原始模式下输入法是否可用取决于终端模拟器。要在界面里输入的主要是路径和凭据，基本都是 ASCII；中文的名字来自服务端，只显示不输入。

### 3.8 表单：挂载的新增与编辑

AGENTS.md 第 3.2 节要求新增驱动时不许靠改前端表单来适配参数。TUI 也照此办理：表单由 `GET /api/v1/drivers/schemas` 返回的 `config_schema` 生成（`DriverSchemaDescriptor`，`crates/x-disk-spec/src/driver.rs:510`），驱动增减不改 TUI 的代码。

**由 Schema 推出字段。** 识别规则与控制台的 `web/src/components/SchemaDriverForm.tsx` 一致，TUI 另有测试锁住：

- `properties` 里的每个键是一个字段：标题是键名，说明取 `description`，顺序按 Schema 里的顺序。
- 类型：`string` 是单行输入，`integer` 与 `number` 是数字输入，`boolean` 是勾选框，`enum` 是单选列表。
- **保密字段**是掩码输入，回显 `*`。判断依据是 `format` 为 `password`，它有四种写法：直接写在属性上；在 `allOf`、`anyOf`、`oneOf` 的分支里；经 `$ref` 指向 `definitions` 里带这个格式的定义（S3 的 `secret_access_key` 就是这一种，见 `specs/schemas/driver-config.json`）；以上几处叠加。
- 可空：`type` 是数组（如 `["string", "null"]`）时，空输入提交 `null`。有 `default` 的预填。`required` 里的字段留空不能提交。
- **值的两种写法。** 保密字段可以直接填值（服务端加密落盘），也可以填 `secret://<key>` 引用服务端托管的密钥（契约第 7 节）。`Ctrl+Y` 列出已有的密钥，选中即填入引用。

**提交。** 新增是 `POST /api/v1/mounts`，编辑是 `PUT /api/v1/mounts`，请求体都是 `CreateMountRequest { mount_path, driver_id, proxy_id, config }`（`crates/x-disk-spec/src/api.rs:266`）。`config` 是按驱动的 JSON 对象，由表单的值按 Schema 的类型装回去。挂载路径以 `/` 开头、不以 `/` 结尾，不含 `//`、`.`、`..`（契约第 1 节）。

**编辑**用 `GET /api/v1/mounts/config?path=` 回填。返回的配置里保密字段已经脱敏，`redacted_secret_fields` 列出它们（`MountConfigSnapshot`，`api.rs:449`）。这些字段显示“已加密保存，留空保持不变”；提交时空值不覆盖旧值（服务端的 `merge_empty_secrets_from`，`driver.rs:384`）。

**校验。** 界面只查必填与数字格式。其余的——挂载路径冲突（`409`）、引用的密钥不存在（`404`）、驱动参数不合法（`400`）——原样显示服务端的 `ApiError.message`。

**重新授权**（契约第 15 节）。凭据 `expired` 的挂载上按 `Enter`，进入的就是编辑表单，表单顶部写明网盘拒绝的原因。保存后挂载以新凭据重建，服务端随后发来这个挂载的 `credential` 事件，界面据此提示结果：`valid` 是“网盘接受了新凭据”，`expired` 是“网盘仍然拒绝”并附原因。最多等 20 秒，没有等到就提示“还没得到网盘的答复，状态见挂载列表”。

**首版不做**授权码换取向导与凭据文件导入。表单里直接填 `refresh_token` 或它的 `secret://` 引用；需要换取时用 `x-disk mounts add-baidu --auth-code` 或控制台。

### 3.9 文件操作与传输

- **列表**用 `GET /api/v1/fs/list?path=…`，默认取自 VFS 的元数据缓存（5 分钟，契约第 8 节）；`r` 时带 `refresh=true` 绕过缓存。目录在前、文件在后，各自按名称排序。
- **路径编码**与控制台的 `encodeDavPath`（`web/src/api/client.ts:286`）相同：按 `/` 切段，逐段百分号编码，再拼成 `/dav/<段>/…`。名字里的空格、`+`、`%`、`&`、`?` 和中文必须原样到达网关（契约第 3 节“名称无损往返”），测试用这些字符各走一遍。

| 操作 | 请求 | 语义 |
| :--- | :--- | :--- |
| 新建目录 | `MKCOL /dav/<路径>` | 父目录不存在 `404`，已存在 `409`（契约第 3 节） |
| 改名 | `MOVE`，`Destination` 是目的地的 `/dav/` 路径，`Overwrite: F` | 目的地已存在时不覆盖，得 `412` |
| 复制 | `COPY`，头同上 | 跨挂载时由 VFS 走数据面回退，数据经过网关（契约第 3 节） |
| 删除 | `DELETE /dav/<路径>` | 目录连同后代一起删（契约第 3 节）；必须确认 |
| 上传 | `PUT /dav/<路径>`，请求体是本地文件的流，带 `Content-Length` | 整体替换；经 WebDAV 的写入是写透的，不暂存（契约第 12 节） |
| 下载 | `GET /dav/<路径>?proxy=1`，响应体流式写进本地文件 | `proxy=1` 让读取留在网关，不跳 `302` 直链 |

- **内存占用与文件大小无关。** 上传下载都按 1 MiB 一块边读边传。
- **进度。** 传输任务每传完一块发一次进度消息。总字节取本地文件大小（上传）或响应的 `Content-Length`（下载），没有就只显示已传的字节。
- **一次一个。** 首版串行，后面的排队；`Ctrl+X` 取消当前的。上传中途取消时网盘上不留半成品（契约第 3 节 `write_stream`）；下载取消后删掉不完整的本地文件。
- **选文件。** 上传时输入本地文件的路径，`~` 会展开。下载时输入保存路径，预填 `./<文件名>`，已存在要确认覆盖。
- **锁。** WebDAV 的锁只约束经 WebDAV 进来的请求（契约第 2 节）。TUI 的写操作不带 `If` 头；目标被别的 WebDAV 客户端锁着时得到 `423`，原样显示。
- **错误**按状态码说清楚，与控制台的 `describeDavError`（`client.ts:455`）对应：`403` 没有权限（挂载根目录不能移动，或存储源只读），`404` 源路径不存在，`409` 目标已存在，`412` 目标已存在而没有选择覆盖，`501` 存储源不支持，`502` 存储源出错。

### 3.10 密钥、代理与本地挂载

**密钥**（契约第 7、15 节）。表来自 `GET /api/v1/secrets`，只有键、描述与更新时间，值从不由服务端返回。新建或更新是 `PUT /api/v1/secrets/{key}`，值是掩码输入，只存在内存里。响应里的 `PutSecretResponse.mounts`（`api.rs:98`）列出每个受这个密钥影响的挂载：`rebuilt` 为真是以新值重建了；为假是保留了原值，`reason` 是网盘的话。界面逐条说明。

**代理。** `PUT /api/v1/proxies/{id}` 的请求体是 `PutProxyRequest`（`crates/x-disk-spec/src/proxy.rs:176`）：名称、协议、主机、端口、用户名、密码、`keep_existing_password`、`no_proxy`、描述。表里不显示密码，只有“已设置”或“未设置”（`has_password`）。删除一个正被挂载使用的代理得 `409`，提示先解除引用。

**没有数据库的实例**（`--no-db`，`/health` 的 `database_kind` 为空）没有密钥库，密钥与代理的接口都答 `501 VFS_UNSUPPORTED`（`list_secrets` 与 `list_proxies`）。这两页只显示一句说明，不发请求。

**宿主机本地挂载**（契约第 17 节）。总览里显示它的状态：未挂载、挂载中、已挂载、出错（`LocalMountState`），以及目标目录和实际走的路线。未挂载时按 `Enter` 填目标目录（预填 `default_target`）、路线（从 `supported_vias` 里选）、是否只读、是否 `allow_other`，提交 `POST /api/v1/local-mount`（`StartLocalMountRequest`）。已挂载时 `DELETE /api/v1/local-mount`。挂载中每秒查一次，直到状态变了。`supported` 为假时不显示这一块；`fuse_ready` 为假时显示 `fuse_hint`。

### 3.11 错误、凭据与日志

- **令牌与在界面里输入的凭据**都以 `SecretString` 保存：不落盘，不进日志，`Debug` 输出里是脱敏的。保密字段的输入回显 `*`。
- **请求失败的文本不带请求地址**，沿用 `request_failure`（`main.rs:1280`，M8 的约定）。
- **「日志」页里不能出现令牌。** 测试的做法与 `requests_are_logged_without_their_credentials`（`crates/x-disk-api/src/lib.rs:2740`）相同：带着令牌把全部接口走一遍，断言缓冲里没有令牌。
- **`--token` 会留在 shell 历史和进程列表里。** 文档建议用 `X_DISK_API_TOKEN`，与现在对 `X_DISK_MASTER_KEY` 的建议一样。
- **服务端错误**显示成 `HTTP <状态> [<code>]: <message>`，与 `format_server_error`（`main.rs:1329`）的格式一致。提示浮在底部：查看类的错误停 5 秒，操作类的停到按 `Esc`。
- **服务端与客户端版本不一致**（旧服务端缺字段）：响应解析失败时提示“无法解析服务端的响应，版本是否匹配”，不 panic。后加的字段在 `x-disk-spec` 的类型上本来就是 `#[serde(default)]`。
- **panic。** 钩子先恢复终端再打印，`RUST_BACKTRACE=1` 照常生效。

### 3.12 测试

`x-disk-cli` 是纯二进制 crate（没有 `lib.rs`），测试都写在各模块的 `#[cfg(test)]` 里，沿用现状。

| 层 | 测什么 | 怎么测 |
| :--- | :--- | :--- |
| 纯逻辑 | SSE 解析器 | 喂在任意字节上切开的数据，覆盖多行 `data`、`:` 开头的保活行、CRLF，断言事件序列 |
| | Dav 路径编码 | 含空格、`+`、`%`、`&`、`?`、中文的路径编码后逐段解码回到原名 |
| | Schema 到表单字段 | `password` 的四种写法都识别为掩码；可空、默认值、必填；`builtin_driver_schema_descriptors()` 的每个驱动都能生成表单，新增驱动自动覆盖 |
| | 序号防乱序 | 两个在途的列表请求，先发的后回，被丢弃 |
| | 重连退避 | 1 到 30 秒封顶，连上后归零 |
| | 指标推算 | 命中率与速率；首帧和计数回退（服务端重启）时不出负数 |
| 状态转移 | `App::update` | 喂 `Message` 断言状态：凭据事件即时改徽标，`401` 回到令牌输入，流结束进入重连，提交表单发出内容正确的请求 |
| 绘制 | 每个页签、每个浮层、每个全屏状态 | `TestBackend` 在 80×24 与 60×20 下绘制不 panic，关键文字（挂载路径、“已失效”）在缓冲区里 |
| 客户端 | `ApiClient` 的每个方法 | 把 `api_router(ApiState { … })` 架在 `127.0.0.1:0` 的真实端口上（与 `crates/x-disk-proto-webdav/tests/real_server.rs` 同样的做法），走一遍增删改查、指标流的头几个事件、WebDAV 的六种方法 |
| 日志 | 缓冲里没有令牌 | 见 3.11 节 |
| 参数解析 | `x-disk tui --server … --token …` | `Cli::try_parse_from`，与现有的 `serve_with`（`main.rs:2205`）等测试一样 |

**手工验收**对着临时实例做，不用真实的服务端、令牌和网盘凭据，也不为了让某个状态出现去动真实的挂载。

不需要网盘状态时，起一个不带数据库、不带令牌的临时网关，把一个临时目录挂进去，另开一个终端运行 `x-disk tui` 指向它：

```bash
env -i HOME="$HOME" PATH="$PATH" RUST_LOG=warn \
  ./target/debug/x-disk serve --no-db --bind 127.0.0.1:18099 --mount /local=/tmp/x-disk-tui-demo

# 另一个终端
X_DISK_SERVER=http://127.0.0.1:18099 ./target/debug/x-disk tui
```

- 需要令牌、密钥和持久化时，换成带临时数据库和一次性主密钥的网关，用完连同临时目录一起删掉。
- 需要编造的网盘状态时（凭据失效，重新授权后被接受或仍被拒），起一个只实现相关接口、按 SSE 发事件的替身；或者只在状态转移测试里喂消息。
- 每轮结束确认终端干净（见共同门禁）。

## 4. 里程碑明细

### M17 控制面客户端收拢（已完成）

**已完成。** `build_request`、`request_failure`、`send_json`、`send_empty` 搬到 `crates/x-disk-cli/src/client.rs`，错误在内部换成 `ClientError`（`Connect`、`Read`、`Refused`、`Decode`），对旧的调用方仍交出逐字相同的文本；`ApiClient::create_mount` 是 `send_create_mount` 现在走的路。

与原方案的出入：

- **只有带着调用方的部分随 M17 提交**：`create_mount`。其余端点方法、按请求的超时、SSE 解析与 `metrics_stream()` 随 M18 的控制台一起提交。`x-disk-cli` 是纯二进制 crate，没有调用方的代码就是死代码，过不了 clippy `-D warnings`，而仓库不用 `allow`。
- `send_create_mount` 留在 `main.rs`：它负责打印，属于命令层。
- `format_server_error` 并入 `Refused` 的 `Display`。三种应答体（`ApiError`、空的、别的）的文本与原来逐字相同，有测试守着。
- 多了一个 `Read`：应答读到一半断开，既不是连不上，也不是服务端拒绝。原方案的 `Unauthorized` 没有做成变体，改为按 `Refused` 的状态判断：`401` 的应答体不一定带 code（反向代理的页面就是这样）。
- 现有命令的行为没有变，新增挂载的请求也和原来一样不设超时；三档超时随 M18 的界面引入。

验收：

- 新增三个测试：`a_refusal_is_stated_with_its_code_its_message_or_nothing`、`an_answer_that_breaks_off_is_reported_as_unread`、`a_mount_is_sent_as_written_and_a_refusal_is_read_as_answered`。CLI 的 31 个测试全部通过，包括 `a_failed_server_request_is_reported_without_its_address`。
- 打印输出的代码一行没有动，所以 `health`、`secret`、`proxies`、`mounts` 的输出不变；错误文本由上面第一个测试守着。
- 下面两条原始验收随 M18 完成：SSE 解析器的单元测试，以及客户端对着真实路由走一遍每个方法。

以下为原始方案，保留备查。

**方案。** 这一步不改任何行为，也不加界面，是后面几步的安全网。

- 把 `build_request`、`request_failure`、`send_json`、`send_empty`、`format_server_error`、`send_create_mount` 从 `main.rs` 搬到 `src/client.rs`。对 `main.rs` 里的调用方来说签名不变，错误文本逐字不变。
- 错误在内部换成 `ClientError`（`thiserror`，工作区不用 `anyhow`）：`Connect`（原因链，不带地址）、`Unauthorized`、`Server { status, code, message }`、`Decode`。它的 `Display` 输出与现在的文本相同。搬走的函数对旧调用方仍在边界上交出 `String`；`ApiClient` 的方法直接返回 `ClientError`，界面靠变体区分“连不上”“要令牌”“服务端拒绝”。
- 新增 `ApiClient`，持有 `reqwest::Client`、地址与令牌：每个端点一个方法，参数与返回值用 `x-disk-spec` 里现成的类型，内部仍走搬来的那几个函数。
- 新增 SSE 解析器与 `ApiClient::metrics_stream()`，返回解析好的 `metrics` 与 `credential` 事件。

**验收。**

- 现有的 CLI 测试原样通过，包括 `a_failed_server_request_is_reported_without_its_address`（`main.rs:2084`）。
- SSE 解析器的单元测试（3.12 节）。
- 客户端对着真实路由走一遍每个方法。指标流的头几个事件是每个挂载一条 `credential`，随后一条 `metrics`。
- `x-disk health`、`secret`、`proxies`、`mounts` 的输出与搬移前逐字相同。

### M18 `tui` 骨架与总览（已完成）

**已完成。** `x-disk tui` 可用：接管终端，连上服务端，显示总览（挂载与凭据状态、块缓存、进程与主机的资源、读取速率、宿主机本地挂载），跟随指标流并在断线后重连，看本进程的日志。代码在 `crates/x-disk-cli/src/tui/`：`mod.rs` 是终端的接管与事件循环，`app.rs` 是全部状态与 `App::update`，`message.rs` 是消息与随之要做的事，`view/` 是绘制，另有 `input.rs`、`format.rs`、`log_buffer.rs`。`client.rs` 补上了总览要的四个请求、指标流和分档的等待。依赖是 3.2 节的 `ratatui 0.30.2` 与 `crossterm 0.29.0`。

与原方案的出入：

- **两个全屏状态合成一个「连接页」。**「无法连接」和「需要令牌」是同一件事的两种经过，要做的也相同：改地址或令牌再连。画面上依次是原因、地址、令牌（掩码）、一句「怎么办」和按键提示；`Enter` 连接，`Ctrl+C` 退出。「怎么办」按原因分三类：没有人应答（确认服务端已启动，地址与端口无误）、令牌不被接受（与服务端启动时设定的一致）、应答不是 x-disk 服务端的（确认地址与版本）。画面上每个字符都进输入框，所以没有单独的 `r` / `e` / `q`，这与 3.7 节「有输入焦点时字符不触发全局动作」是同一条规则。「终端太小」仍是独立的全屏状态。
- **`Effect` 是 `Effects`**，`App::update` 直接返回的一个结构：要发的请求（带序号）、对指标流的一条指令、是否换了客户端、是否退出。
- **信号监听没有沿用 `until_signalled`**。事件循环要的是一条消息，不是阻塞到信号到来，所以用 `tokio::signal` 把 `SIGINT` / `SIGTERM` 做成消息源。`ratatui::init()` 换成 `try_init()`：终端接管失败时按 3.1 节以失败退出并说明原因，而不是 panic。
- **指标流用 `Response::chunk()` 读**，不是 `bytes_stream()`：省掉一层流的适配，SSE 解析器照旧按任意分片切。
- **重连计数收到一份快照后才归零**，不是连上就归零。连上只说明连接建好了；一个连上就断的服务端会把计数不停地清零，变成每秒重试一次。
- **被放弃的流说的话不算数。**令牌失效回到连接页时，通道里可能还留着那条流的快照、凭据事件或「结束」消息，而且带着当前这一代的编号。所以这三条消息都先问「现在是否在跟着一条流」，不只核对编号。
- **多了一档等待 `Patient`（30 秒）**，给 `GET /api/v1/local-mount`。服务端应答前要探 FUSE，结果缓存 5 分钟；在装了 macFUSE 而内核扩展没有加载的机器上，缓存冷时实测 5.6 秒才应答（代码里是 5 秒的 settle）。普通请求的 10 秒在这类机器上不够稳妥。
- **查看类的失败提示 5 秒后消失**，按 3.11 节；失败同时写进日志页。一行放不下时，保留「哪一类读取失败」和原因的末尾（根因在末尾，如 `Connection refused`），完整的一句在日志页。
- **解析失败的文案**是「无法解析服务端的响应，版本是否匹配：…」，连接页和底部提示都这么说。
- **日志页自己折行。**按格子宽度在空格处折，过长的词才硬断，然后按折出来的行数滚到底。`Paragraph` 的折行不报告折成了几行，按原行数滚动会让最新的日志被挤出画面。
- **页签的提示只说已有的页签。**M18 只有 `1` 和 `6`，底部和帮助里写的是 `1/6`；页签凑齐后自动写成 `1-6`。
- **总览的空间分配。**挂载表按实际行数占高（最多 6 行），本地挂载块按它要说的话占高，余下的给下方三块。本地挂载的应答没到之前这一块就在，写着「读取中…」，免得应答到了整页跳动。标题行放不下时依次舍弃版本的构建后缀、地址的 `http://`、地址的开头（端口在末尾，保住），「指标流是否正常」始终可见。手工验收在 60×20 上看到的折断和截断都是这样修掉的。
- `←` / `→` 切页签。3.7 节有，第一版漏了，已补。

验收：

- CLI 的测试从 31 个到 67 个，新增 36 个：SSE 解析 2 个，客户端对真实路由 2 个（M17 留下的两条原始验收就此完成），状态转移 10 个，绘制 10 个，日志脱敏 1 个，重连退避 1 个，数字格式 4 个，输入框 4 个，日志缓冲 1 个，参数解析 1 个。
- `the_log_never_says_the_token`：把 trace 级别的订阅器限定在跑测试的那个线程上，带着令牌对真实服务端走一遍探测、健康、挂载、指标流、被拒的令牌和连不上的地址。HTTP 库自己的日志（连接、握手、连接池）都进了缓冲，没有一行含令牌。不装全局订阅器，所以不受 `RUST_LOG` 影响，也不和别的测试抢它。
- 状态转移测试找出并修掉了四个实现问题：速率的窗口差一个点、倒计时最后一秒显示「0 秒」、被放弃的流的消息仍会触发重连、重连计数连上就清零。
- `cargo tree -i crossterm` 只有 0.29.0 一个版本。
- 手工验收在 tmux 的伪终端里对着临时网关做（`127.0.0.1:18099`，`--no-db`、临时令牌、两个临时目录、临时的块缓存目录和本地挂载目录）：
  - 总览在 100×30、80×24、60×20 下各块不折断、不截断；缩到 50×12 出现「终端太小」，放大后恢复。
  - 错误的令牌进连接页，令牌打码；`Tab` 切到令牌，`Ctrl+U` 清掉，重输，`Enter` 连上。服务端不可达时，连接页给出原因和提示句。
  - 停掉服务端：头部变成「指标流 N 秒后重连」，`r` 的失败提示带着根因出现，5 秒后消失。重启服务端：头部恢复「指标流正常」，提示「指标流重新连上了」，日志页记着每次断开和等待了多久。
  - 退出四种都试了：`q`、作为按键的 `Ctrl+C`、`kill -INT`、`kill -TERM`，都是退出码 0、终端复原、没有残留进程。
  - `x-disk tui < /dev/null` 与 `x-disk tui | cat` 都给出一行说明，以 1 退出。
  - 网关冷启动时，本地挂载块从第一秒起显示「读取中…」，约 6 秒后填上内容。
- 没有验证的：经 SSH 使用。伪终端走的是同一条路径，但没有在真的 SSH 会话里跑过。
- 二进制体积记在 3.2 节。

以下为原始方案，保留备查。

**方案。**

- `Commands` 加 `Tui(ClientOpts)` 变体与分发分支；`main()` 改为先解析参数再初始化日志。
- 依赖进工作区（3.2 节）。
- 终端的接管与恢复（3.4 节），事件循环与 `App` / `Message` / `Effect`（3.3 节），日志缓冲。
- 三个全屏状态：无法连接、需要令牌、终端太小。帮助浮层。页签栏与状态栏；其余页签随各自的里程碑出现。
- 指标流与重连（3.5 节），总览页与指标推算（3.6 节），「日志」页。

**验收。**

- `TestBackend` 下总览与三个全屏状态在 80×24、60×20 下绘制不 panic。
- `cargo tree -i crossterm` 只有一个版本。
- 状态转移：连接失败进入全屏状态；`auth_required` 进入令牌输入；收到 `metrics` 与 `credential` 后总览更新；流结束后进入重连，退避序列正确。
- 日志缓冲里没有令牌。
- 手工：对着临时网关走一遍；`q`、`Ctrl+C`、`kill -TERM` 三种退出后终端干净；`x-disk tui | cat` 与 `x-disk tui < /dev/null` 给出提示并以失败退出；经 SSH 可用。
- 把二进制的体积变化记进 3.2 节。

### M19 挂载管理与本地挂载

**方案。** 挂载页的表与凭据徽标；输入框（`input.rs`）；由 Schema 生成的表单（`form.rs`，3.8 节）；新增、编辑、删除确认、重新授权；总览里的宿主机本地挂载（3.10 节）。

**验收。**

- Schema 到字段的推导测试覆盖 `builtin_driver_schema_descriptors()` 的每个驱动，`password` 的四种写法都识别。
- 提交表单时发出的请求体与表单的值一致；编辑时留空的保密字段保持原值。
- 删除必须经过确认。凭据 `expired` 的挂载进入的是编辑表单，且写明原因；保存后按随后的 `credential` 事件提示结果。
- 本地挂载：未挂载时能启动，挂载中每秒查一次，已挂载时能停止；`supported` 为假时不出现。
- 手工：对着带临时数据库的临时网关，新增一个本地目录挂载、编辑、删除。凭据失效的几种结果用替身或测试驱动。

### M20 密钥与代理

**方案。** 密钥页与代理页（3.10 节）。

**验收。**

- 保存密钥后，响应里每个挂载的结果都逐条显示：重建了，或者保留了原值及原因。
- 删除被引用的代理得到 `409` 时有提示。
- 密钥值与代理密码不出现在界面上，也不出现在日志缓冲里。
- 没有数据库的实例上两页只显示说明。

### M21 文件浏览与传输

**方案。** 文件页（3.9 节）：浏览、过滤、刷新；建目录、改名、复制、删除；上传与下载的串行队列与进度面板（`transfer.rs`）。

**验收。**

- 客户端对着真实网关：`MKCOL`、`PUT`、`MOVE`、`COPY`、`DELETE` 各一遍，含特殊字符名称的往返。
- 取消一次上传后，网盘上没有那个文件。
- 传一个 256 MiB 的文件，TUI 进程的常驻内存不随文件大小增长（传完后的常驻内存与传之前相差不超过几十 MiB）；下载下来的文件与原文件校验和一致。
- 手工：对着临时网关的本地目录挂载浏览，进入中文目录，上传、下载并比对。

### M22 文档与收尾

- `docs/zh/cli.md` 与 `docs/en/cli.md`：第 1 节的命令总览表加一行 `tui`（“交互式终端控制台”，“HTTP 客户端（常驻界面）”）；第 4 节加一小节讲 `x-disk tui`——用法、键位表、`kill -9` 之后终端的恢复办法。`X_DISK_SERVER` 与 `X_DISK_API_TOKEN` 已在第 5 节的表里。
- `README.md` 与 `README.en.md`：核心特性与快速开始各补一句。
- `AGENTS.md`：仓库状态段补上 `x-disk tui`；第 2 节拓扑里 `x-disk-cli` 的说明补 `tui`。
- 本文档：状态与各里程碑的完成记录，做法与 M7–M16 的计划文档相同。
- CI 不用改：`./manager check` 已经覆盖 `x-disk-cli` 的测试，跨平台检查在 Windows 上本来就排除 `x-disk-cli`（`.github/workflows/ci.yml:96`）。

## 5. 需要决定的事项

| 编号 | 事项 | 结论 |
| :--- | :--- | :--- |
| D1 | `x-disk tui` 的数据从哪里来：连接运行中的服务端，还是把后端装进 TUI 进程 | 已定：连接运行中的服务端（本文第 1 节）。 |
| D2 | 首版覆盖到哪一步 | 已定：总览，挂载、密钥、代理的管理，文件浏览与传输，日志页（M18–M21）。 |
| D3 | 代码落点 | `x-disk-cli` 里的目录模块，不新建 crate（3.2 节）。 |
| D4 | TUI 库 | Ratatui 0.30 加 crossterm 0.29（3.2 节）。 |
| D5 | TUI 进程的日志写到哪里 | 进程内的有界缓冲，「日志」页显示；不写终端（3.4 节）。 |
| D6 | 界面文案的语言 | 中文，与控制台一致；键位用符号。 |
| D7 | 文件传输走哪条通道 | WebDAV `/dav`，一次一个，可取消（3.9 节）。 |
| D8 | 速率怎么来 | 由块缓存的累计字节数在快照之间求差，只统计经过块缓存的读。要每个挂载的吞吐得新增接口，另行提案（3.6 节、本文第 7 节）。 |

## 6. 风险

| 风险 | 应对 |
| :--- | :--- |
| 日志写进终端，冲坏界面 | `tui` 模式下日志只进内存缓冲；在任何请求发出之前就换好 writer（3.4 节） |
| 异常退出后终端留在备用屏和原始模式 | 所有退出路径先恢复终端；panic 钩子；`Ctrl+C` 与 `SIGTERM` 都处理；`kill -9` 的恢复办法写进文档；每个里程碑的手工验收都检查终端是否干净 |
| 依赖树里出现两个 crossterm | 显式用 `crossterm_0_29`；`cargo tree -i crossterm` 进共同门禁 |
| 响应乱序 | 每个请求带序号，旧的结果丢弃（3.3 节） |
| 服务端与客户端版本不一致 | 解析失败给出提示而不 panic；后加的字段本来就是 `#[serde(default)]` |
| 凭据泄露 | 令牌与凭据用 `SecretString`；掩码输入；错误文本不带地址；日志缓冲不含令牌的测试（3.11 节） |
| 大文件传输拖住界面 | 传输在独立任务里流式进行，进度经消息回传；内存与文件大小无关 |
| 指标流经反向代理被缓冲 | 界面头显示重连中；其余数据是普通请求，`r` 照常可用；文档提示 `X_DISK_SERVER` 指向直连地址 |
| 输入法在原始模式下不可用 | 需要输入的主要是 ASCII（3.7 节）；记为已知限制 |
| 窄终端与中文宽字符 | 按 Unicode 宽度排版；小于 60×20 时只显示提示，不崩 |

## 7. 不在本计划范围内

- 把后端装进 TUI 进程，或检测不到服务端时自动拉起一个。
- 服务端的日志流、每个挂载的吞吐、并发连接数。现有接口不提供，要新增就得先改 `specs/`，另行提案。
- 鼠标操作；主题与键位的配置；记住上一次地址的配置文件。
- 授权码换取向导与凭据文件导入。
- 批量传输、断点续传、目录同步。
- 控制台的其余功能：空间透视、文件预览与在线编辑、多任务并发的上传面板。
- Windows 终端。发布矩阵里没有 Windows，CI 的跨平台检查本来就排除 `x-disk-cli`；Ratatui 与 crossterm 支持 Windows，但这里没有验证。
