# 里程碑 7–16：网关加固与多协议支持

> 状态：全部完成。已完成 M7、M8、M10、M9、M11、M13、M16、M14、M12、M15。基线为 `main` @ `6d63beb`（PR #1 合并之后），分支 `feat/gateway-hardening-protocols`。
> 文中的行号以该提交为准；实现时以函数名为准。

## 1. 背景

本计划接续里程碑 1–6（访问控制、CI、流式上传、控制台文件操作、分块缓存、FUSE），内容来自两轮排查：

- **代码评审（PR #1）**：FUSE 网关有一个栈溢出崩溃和一处删除与回写的竞争；凭据会出现在错误文本和 URL 里；`/dav` 的文件与控制台同源；前端依赖 `xlsx` 有两条高危告警。
- **挂载实测（macOS 13.4.1，系统自带客户端）**：WebDAV、NFSv3、SMB 3.1.1 三条路线都能免 sudo 挂载。WebDAV 用现有网关，缺 `LOCK` 时只读；NFS 与 SMB 用架在 `VfsService` 上的仓库外原型跑通了完整读写。

实测基线（本地目录驱动，256 MiB 文件；NFS 与 SMB 的数字来自原型，不是产品代码）：

| 指标 | WebDAV | NFSv3 | SMB 3.1.1 |
| :--- | :--- | :--- | :--- |
| 顺序读 | 0.9–1.2 s（约 310 MB/s） | 1.8–3.0 s；`rsize`/`wsize` 取 1 MiB 并调大预读后 1.28 s | 1.2 s（约 218 MB/s） |
| 随机读 4 MiB | 29–32 ms | 21–39 ms | 31 ms |
| 写 32 MiB 到后端可见 | 0.14 s（写透） | 约 2.4 s（空闲回写） | 约 2.1 s（空闲回写） |
| 建目录、移动、删除、覆盖重命名、中文名 | 全部通过 | 全部通过 | 全部通过 |
| `fcntl` 字节范围锁 | 不支持 | 不支持 | 不支持 |
| `cp -p` 保留修改时间 | 否 | 否 | 否 |

## 2. 里程碑总览

| 编号 | 名称 | 优先级 | 规模 | 依赖 |
| :--- | :--- | :--- | :--- | :--- |
| M7 | FUSE 稳定性：崩溃与文件复活 | P0 | 小 | 无 |
| M8 | 凭据与同源安全 | P0 | 中 | 无 |
| M10 | WebDAV Class 2：`LOCK`/`UNLOCK` | P1 | 中 | 无 |
| M9 | 统一写入暂存层 | P1 | 中 | M7 |
| M11 | SMB 2/3 网关 | P1 | 大 | M9，决策 D1 |
| M13 | 免内核驱动的协议挂载 | P1 | 中 | M10（其余路线依赖 M11、M12） |
| M16 | 凭据生命周期自动化 | P1 | 中 | M8 |
| M12 | NFSv3 网关 | P2 | 中 | M9，决策 D2 |
| M14 | CI 与依赖收尾 | P2 | 小 | 无 |
| M15 | 保留修改时间 | P2（可选） | 中 | M9 |

建议顺序 M7 → M8 → M10 → M9 → M11 → M13 → M16 → M14 → M12 → M15。M10 不依赖 M9，排在前面是因为改动最小、用户最先受益（系统客户端从此能写）。M16 只依赖 M8，如果云盘凭据失效的困扰更急，可以提到 M10 之后。M7 与 M8 建议各作为一个小 PR 尽快合入。

### 每个里程碑的共同门禁

- 契约先行：涉及 VFS 语义、错误码或配置的条目，先改 `specs/`，再写代码。
- `./manager check` 通过（fmt、clippy `-D warnings`、test、`deps-check`、`web-check`）。
- 涉及 `specs/` 时，`cargo run -p x-disk-cli -- spec export --out-dir specs` 之后 `git diff --exit-code specs` 为空。
- 每个里程碑通过门禁后立即提交（AGENTS.md 第 6 节）。
- 提交后让运行中的服务用上新版本：`./manager build`、`./manager web-build`、`./manager restart`，再做一次健康检查（2026-12-07 起的要求）。

## 3. 里程碑明细

### M7 FUSE 稳定性

**崩溃：属性查询无限递归。** `attr()` 在 `VfsService` 找不到路径时，经 `handle_formerly_at()` 沿文件的旧名继续查（`crates/x-disk-proto-fuse/src/fs.rs:349-351`、`236-241`）。`rename` 会把旧路径追加进句柄的 `former` 列表（`fs.rs:837-844`）。文件改走再改回之后，`former` 里就包含它的当前路径；此时在句柄仍打开时删除它，`getattr` 沿同一路径无限递归，栈溢出，挂载进程终止。评审时已用最小程序复现。

方案：

- `rename` 更新 `former` 时去掉与新路径相同的旧项。
- `handle_formerly_at()` 不返回“当前路径就是查询路径”的句柄。
- `attr()` 改为循环，最多跟随一次旧名，之后按“已删除但仍打开”回答。

**文件复活：命名空间变更与在途上传的竞争。** `unlink` 先删云端对象、后把句柄标为孤儿（`fs.rs:777-788`）；`rename` 同样先改名、后处理目标路径上的句柄（`fs.rs:829-836`）；`release` 先把句柄移出表、再决定是否上传（`fs.rs:666-680`）。三者交叠时，正在进行的上传在删除之后才完成，或者 `unlink` 找不到已移出的句柄而拦不住它的上传，被删、被替换的文件重新出现。这违反契约第 11 节“被删、被替换的文件不会复活”。

方案：

- 命名空间变更前先冻结受影响的句柄：标为孤儿，等待其在途上传结束，然后才调用 `VfsService` 的 delete 或 rename。
- `release` 先完成最终上传，再把句柄移出表。
- 用一个可在上传时阻塞的测试驱动把竞争固定下来，不靠时序碰运气。

契约：`vfs-semantics.md` 第 11 节“脱链与跟随”补一句命名空间变更与在途上传的先后。

验收：

- 回归测试：打开 A → 改名为 B → 改回 A → 删除 A → `getattr(A)` 返回属性。
- 三条竞争各有一条确定性测试：flush 对 unlink、release 对 unlink、flush 对 rename 覆盖，断言结束后对象不存在。
- 现有文件系统测试全部通过。

### M8 凭据与同源安全（已完成）

**请求错误带出 URL。** 百度驱动的令牌刷新用 GET，`client_secret` 与 `refresh_token` 放在查询串里（`crates/x-disk-drivers/src/baidu.rs`，`BaiduTokenManager::force_refresh`）；网盘接口的 `access_token` 也在 URL 里。请求失败时直接把请求库的错误格式化进返回值，而 reqwest 的错误文本包含完整 URL。这违反 AGENTS.md 的凭据红线。

做法：

- 转换函数 `request_failed` / `request_failure` 放在 `x-disk-drivers`（`proxy.rs`）、`x-disk-api`、`x-disk-cli` 三处，都是私有的，内容一致：去掉请求地址，保留调用名和失败原因链（连接被拒、DNS、TLS 等）。原计划放在 `x-disk-spec`，但 `x-disk-spec` 与 `x-disk-core` 都不依赖 HTTP 客户端，为一个函数引入 reqwest 不合适；API 与驱动之间又不能互相依赖，所以各放一份，每份都有测试锁住。
- 改动范围：驱动 41 处（百度 19、夸克 18、Google 4）、API 两个换令牌接口 4 处、CLI 连接控制面 4 处。
- 实测发现（reqwest 0.12.28）：只有 `.send()` 失败的错误带 URL，`.json()`、`.bytes()`、`.text()` 的错误本来不带。真正的泄漏点全部在 `.send()`。
- 百度换令牌保持 GET。百度官方文档（<https://openauth.baidu.com/doc/doc.html> 与网盘开放平台的授权码模式文档）只给出 GET 加查询串的写法，没有说明是否接受 POST 表单；POST 是否可用需要用真实应用验证一次，在此之前不切，`exchange_baidu_oauth_code` 同理。靠去掉 URL 兜底：`access_token` 在 URL 里是百度接口规定的位置，无法挪走。
- 没有处理的：OpenDAL 的错误文本自带请求 URL（`context: { url: … }` 与 `source: … for url (…)`）。x-disk 里只有 S3 与 Google Drive 走 OpenDAL，这两者的 URL 不含凭据（签名与令牌都在请求头），所以这次不动；以后接入把凭据放在 URL 里的 OpenDAL 后端之前要先处理。

验收：

- `x-disk-drivers` 新增线级测试服务器 `test_support`：该成功的请求正常应答，其余请求直接挂断，让每个调用都在发送阶段失败。`baidu_failures_never_carry_credentials` 走完 8 条路径（换令牌、列表、filemetas、分片上传、建目录、删除、移动、复制），夸克 9 条，Google 6 条，断言错误文本既不含哨兵凭据也不含请求地址。把 `request_failure` 改回原样后，百度与夸克的测试立即失败。
- API：`token_exchange_failures_do_not_carry_credentials`；CLI：`a_failed_server_request_is_reported_without_its_address`。

刷新与重试本身的问题（失败后不重试、轮换的令牌不落库、没有退避重试）放在 M16。

**`/dav` 在控制台的源下内联渲染可执行内容。** `detect_content_type()`（`crates/x-disk-proto-webdav/src/lib.rs`）把 `.html`、`.svg` 等按原类型内联返回，没有 CSP、`nosniff` 或沙箱头。控制台与 `/dav` 同源，令牌存放在 `sessionStorage`（`web/src/api/client.ts`），另有会话 Cookie。网盘里任何一个 HTML 或 SVG 文件被浏览器打开，其中的脚本就在控制台的源下运行，等同于交出控制面。

做法：

- `describe_file` 负责文件响应的头。所有文件响应带 `X-Content-Type-Options: nosniff`，浏览器只按响应声明的类型解释内容。
- 按响应的 `Content-Type` 判定是否会作为页面执行，驱动声明的类型优先、与文件名无关：`text/html`、`application/xhtml+xml`、`image/svg+xml` 以及一切以 `xml` 结尾的类型，改为 `Content-Disposition: attachment` 并附 `Content-Security-Policy: sandbox`。
- 图片、音视频、PDF、文本保持内联，`?download=1` 行为不变，`302` 直链不受影响。
- 控制台自身的静态响应补上 `nosniff`、`Content-Security-Policy: frame-ancestors 'none'` 与 `Referrer-Policy: no-referrer`。只加在控制台的响应上，没有做成全局：控制台用 `<iframe>` 预览 PDF，全局的 `frame-ancestors 'none'` 会把它挡掉。
- 控制台里渲染网盘内容的地方（Markdown 预览、HTML 预览）已经过 DOMPurify，没有改动。

验收：`what_opens_as_a_page_is_handed_over_as_a_download` 覆盖 13 种文件各自的 GET、HEAD、Range 响应，包括“名字叫 `.pdf` 但类型是 `text/html`”和反过来的情况；`console_answers_cannot_be_framed_or_mistyped` 覆盖控制台的响应头。

**日志脱敏加回归测试。** TraceLayer 只记录方法与路径，WebDAV 的 span 也只有方法与路径，符合红线。控制面与 WebDAV 各补一条 `requests_are_logged_without_their_credentials`：带 `Authorization`（Bearer、Basic）与 `Cookie` 的请求走一遍，把日志连同 span 字段收进缓冲区，断言不含凭据值。临时往日志里加一行打印请求头，两条测试都会失败。

写测试时踩到的坑：tracing 对“某个日志点要不要记录”的判断是按进程缓存的。只给当前线程装订阅器时，其他测试线程同时在打日志会把缓存改回“不记录”，捕获为空，且时过时不过。改成给整个测试二进制装一次全局订阅器（`try_init`）之后稳定。

契约：`vfs-semantics.md` 第 2 节增补“错误文本约束”，第 9 节增补“浏览器同源隔离”。

顺带发现并已修复（单独一个提交）：夸克驱动的 `delete` 只看 HTTP 状态码、不读响应体，而夸克拒绝删除时返回的是 200 加非零 `code`，被拒绝的删除会被当成成功。现在和其他调用一样读响应体并检查 `code`，测试是 `a_delete_quark_refuses_is_not_a_success`。

### M10 WebDAV Class 2（已完成）

**问题。** `OPTIONS` 声明 `DAV: 1, 2`，却不支持 `LOCK`。macOS 系统客户端因此把挂载设为文件只读。Windows 客户端同样依赖 Class 2，这一点未验证。

实测的 macOS 写入序列：`OPTIONS` → `PROPFIND`（depth 0）→ `PUT`（长度 0）→ `LOCK`（depth 0，timeout 600）→ 带 `If: (<opaquelocktoken:…>)` 的 `PUT` → `PROPFIND` → `UNLOCK`。

做法（`crates/x-disk-proto-webdav/src/lock.rs` 与 `lib.rs`）：

- 进程内锁表 `LockTable`，按 VFS 路径索引；只支持独占写锁；深度 0、1 与 `infinity`；有效期取 `Timeout` 头，未带时 600 秒，上限 3600 秒，到期自动失效。锁表可以换一个时钟，到期用注入的时钟测，不用真的等。
- `LOCK`：新锁返回 `Lock-Token` 与 `lockdiscovery`（目标已存在 `200`，不存在时先创建空文件再上锁、返回 `201`；创建失败则把刚取的锁放回去）。请求体为空是续期，`If` 头里的令牌必须是该资源上的锁。共享锁与读锁返回 `422`，格式不对返回 `400`，被别的锁挡住返回 `423`。`Depth` 只在取新锁时必须带。
- `If` 头按 RFC 4918 第 10.4 节求值，对任何方法都适用：带资源标签的列表、`Not` 取反、令牌条件与实体标签条件都支持；没有任何一条列表成立返回 `412`。
- `PUT`、`MKCOL`、`DELETE`、`MOVE`、`COPY`：受影响的资源（目标、源、目的地，以及被整体删除或移走的下级）被锁覆盖时，`If` 头里必须为该锁能覆盖的资源出示它的令牌，否则 `423`。`MOVE` 不把锁带走（RFC 4918 第 7.6 节），锁留在原来的路径上。
- `UNLOCK`：`Lock-Token` 相符返回 `204`，否则 `409`。`PROPFIND` 每个响应带 `supportedlock` 与 `lockdiscovery`，`Allow` 列出 `LOCK`、`UNLOCK`，两者都是受保护方法。
- 锁表只在进程内存里，重启即清空；它只约束经 WebDAV 进来的请求，FUSE 等其他网关的写入不受它限制。

写的过程中被测试抓到并修掉的问题：读令牌时把后一个字符一起吞掉；把标准里可省略的 `owner` 当成格式错误；续期请求被不必要地要求带 `Depth`。

验收：

- `lock.rs` 的 9 个单元测试：锁按深度覆盖的范围、相互重叠的锁被拒绝并指出是哪一把、到期失效、续期与释放只认令牌、`If` 头的读法与拒绝、`LOCK` 请求体的读法、`Timeout` 上限、`lockdiscovery` 的写法。
- 经路由的 6 个测试：完整的取锁、写入、续期、释放流程；集合锁覆盖下一级成员；`MOVE`、`COPY` 的令牌要求；锁把不存在的资源创建为空文件、创建失败时锁随之撤销；`If` 头的实体标签条件。加上原有的鉴权测试补了 `LOCK`、`UNLOCK` 与 `Allow`。
- `scripts/webdav-mount-smoke.sh`：起一个不带数据库的临时网关，用 macOS 自带的 `mount_webdav` 挂上，读写一遍再全部收走，17 项检查全过（小文件读写、追加、复制、移动、覆盖重命名、中文名、32 MiB 文件逐字节一致、二级目录、删除、256 MiB 首次顺序读不低于 300 MB/s、校验和一致）。
- 本地驱动、256 MiB 首次顺序读实测 0.43–0.67 秒，约 380–600 MB/s（第二次读命中客户端缓存，不算数）。
- Windows 客户端没有验证。

契约：`vfs-semantics.md` 第 2 节增补“WebDAV 类别与锁”，含 `412`、`422`、`423` 的触发场景。

### M9 统一写入暂存层（已完成）

分三步提交，每一步单独过门禁：

1. **暂存文件原语 `StagingFile`**（`99c3fca`）：把 FUSE 网关 `spool.rs` 里的本地暂存文件原样上提到 `x-disk-cache::staging`，FUSE 改用它。纯搬移，FUSE 的 32 个测试原样通过，作为后续改动的安全网。
2. **按路径共享的暂存表 `Staging`**（`3f6b0f0`）：契约先行的第 12 节随本步写入（把第 11 节的暂存规则上提为通用规则，写明各协议的回写时机、对所有入口可见、命名空间变更与在途回写的先后、并发打开、容量上限与遗留清扫）。`Staging` 按路径保存暂存副本：`open_write` 同一路径只有一份、所有持有者共用；空闲 2 s 自动回写；`settle`、`seal`（`Departing`：改动失败恢复、成功后 `keep_them_out`）、`relocate`；容量上限在动任何数据之前拒绝（`VFS_BACKEND_ERROR`，文本 `the local staging area is full`，常量 `NO_ROOM`）；打开时按文件名里的进程号清扫遗留文件（`kill(pid, 0)`，Windows 不清扫）。拉取长度只向网盘问一次（新增 `StagingFile::fetch_sized`，避免 `stat_with(Bypass)` 两次触发驱动的 `invalidate_cache`）。文件正在被删除期间以写方式打开它的调用方拿到一份新副本，不随旧文件作废，与 FUSE 的句柄行为一致。
3. **暂存内容对所有入口可见（D4）**（本节所在的提交）：
   - `x-disk-core` 定义 `StagedView`（`staged_size`、`staged_children`、`read_staged`、`settle`、`seal`、`relocate`）与 `Sealed`（`count`、`keep_out`）；`VfsService::show_staging_of` 以弱引用登记入口的视图，入口结束即自动消失。`stat` 与 `list` 每次调用在元数据缓存之上叠加暂存后的长度与尚未到达网盘的新文件，叠加结果不写进缓存；`read_range` 读暂存内容，越界按暂存后的长度判定；有暂存内容的路径读路由一律代理流。`write`、`write_stream`、`put` 的目的地与 `delete` 先 `seal`，成功后 `keep_out`，失败或调用被取消则恢复；`rename`、`copy` 的源先 `settle`，成功后 `relocate`。
   - `Staging` 与 FUSE 的 `OpenFiles` 各实现 `StagedView`。`seal` 的返回值在任何等待之前构造，调用方在等待期间被取消时文件照常恢复。
   - FUSE 的 `unlink`、`rmdir`、`rename`、`readdir`、`getattr` 不再自己安排先后，交给 VFS：“被删、被替换的文件不复活”从每个入口各写一遍变成只在 VFS 写一遍。挂载开始时清扫暂存目录里属于已结束进程的文件——unifuse 0.3 不调用 `destroy`，被强行结束的挂载自己清不了。

与原方案的出入：

- FUSE 保留按句柄暂存，没有迁移到按路径的暂存表。原方案写的是“FUSE 迁移到该组件”。FUSE 的句柄簿记（句柄在首次写入前不持有暂存内容、读的是最近一次改动的句柄所暂存的、创建后没有被 `open` 接手的句柄会被清扫）与按路径共享的表是两种模型，并在一起要重写 M7 刚修好、有 32 个测试护着的那部分。D4 要的是所有入口看到一致的数据，把视图加在 VFS 上就够了，FUSE 只把“文件现在是什么”报给 VFS。
- 暂存表在进程里的装配挪到 M11：目前没有入口使用它。
- 可见性的范围是同一进程。`x-disk mount` 现在是只带 FUSE 的独立进程，所以 FUSE 暂存的内容要等同一进程里出现第二个入口（M11 的 SMB 随 `serve` 运行，M13 的 `--via`）才谈得上被别的入口看到。本步对 FUSE 的实际效果是它对删除、改名、替换的处理与暂存表走同一段代码。

实现中靠测试定下来的两处：

- `Staging::seal` 起初先等锁、后记下停了哪些文件，等待期间调用方被取消时这些文件既不算被停也没有被明确放回；现在先记后等。
- 暂存表上传自己暂存的文件起初会经过 `write` 的钩子，等于自己停自己；暂存内容自己的回写因此走不接钩子的 `write_back`。

验收：

- `x-disk-core` 34 个测试通过，新增 10 个，用一个只按规则办事的假入口覆盖：暂存内容对所有读者可见、只以暂存形式存在的文件可以删除、删除等待在途的上传、等待中被取消则恢复、网盘拒绝则恢复、改名先上传再带走、复制上传源并丢弃目的地的暂存、经 VFS 写入会丢弃入口暂存的内容而暂存内容自己的上传不会、入口消失后不再显示。
- `x-disk-cache` 41 个，新增 5 个（`Staging` 经真实的 `VfsService`）：可见性、经 VFS 写入后暂存的旧内容不再出现、经 VFS 删除后作废、网盘拒绝删除后仍能上传、经 VFS 改名后跟随。
- FUSE 36 个：原有 32 个不变，新增 4 个——挂载暂存的内容经 VFS 可见且读路由是代理流、经 VFS 写入后暂存的旧内容不会覆盖上去、经 VFS 删除后句柄无法让文件复活、经 VFS 改名先上传且句柄跟随。
- 全工作区 226 个测试通过，`vfs-conformance` 7 项不变；`deps-check` 通过。

契约：第 12 节写明暂存表与 FUSE 都把暂存的内容报给 VFS、由 VFS 统一处理，清扫的时刻补上“FUSE 挂载开始”；第 11 节“延迟创建”注明同一进程的其他入口同样看得到尚未上传的文件。

以下为原始方案，保留备查。

**动机。** FUSE 的暂存文件与句柄簿记（`crates/x-disk-proto-fuse/src/spool.rs` 与 `fs.rs`）只服务 FUSE。NFS 与 SMB 原型各自又实现了一遍同样的东西：本地暂存、按路径共享、空闲回写、孤儿处理。三份实现就是三份竞争窗口。

方案：在 `x-disk-cache` 新增写入暂存组件（该 crate 只依赖 `x-disk-spec` 与 `x-disk-core`，协议层依赖它不违反 `deps-check`）：

- `open_write(path, create)`：首次写入前按 8 MiB 分块把当前内容拉到本地暂存文件。
- 覆盖层 `stat`、`read_range`、`list`：有暂存内容的路径优先回答暂存内容，同一进程内所有网关看到一致的数据。
- `upload(file)`：`write_stream` 整体上传。
- `settle(path)`：等待该路径及其后代的在途上传结束。
- `orphan(path)`、`relocate(from, to)`。
- 空闲回写（默认 2 s）、遗留暂存文件的清扫、暂存目录容量上限。

FUSE 迁移到该组件，M7 的修复与测试一并迁移。WebDAV 的 `PUT` 保持写透，是否接入覆盖层在实现时决定。

契约：`vfs-semantics.md` 新增第 12 节“写入暂存与回写语义”，把第 11 节的暂存条目上提为通用规则，并写明各协议的落盘时机：FUSE 首次 `flush`，SMB 与 NFS 创建即写空对象并空闲回写，WebDAV 写透。

验收：组件单元测试覆盖并发上传、删除、改名，以及进程重启后的遗留文件清理；FUSE 契约测试结果不变；`deps-check` 通过。

### M11 SMB 2/3 网关（已完成）

分两个提交：先把工具链升到 1.95（`e9ff430`），再交付网关（本节所在的提交）。

工具链（决策 D1）：工作区 `rust-version` 与 CI 的工具链版本改为 1.95.0，仓库带上 `rust-toolchain.toml`，rustup 在仓库目录内自动选用并按需安装，机器的默认工具链不用动。1.95 的 clippy 多出三条 lint（WebDAV 测试里的 `cloned_ref_to_slice_refs` 两处，CLI 里的 `manual_is_multiple_of` 一处），随该提交修掉。

做法（`crates/x-disk-proto-smb`，`src/backend.rs` 与 `src/lib.rs`）：

- `VfsShare` 实现 `smb-server` 的 `ShareBackend`。共享根是 VFS 根，每个挂载是它下面的目录，挂载的增减不需要重启网关。整个命名空间是一个共享，不是每个挂载一个：后者要随挂载的增减动态增删共享，换来的只是路径短一截。
- 读一律经 `VfsService::read_range`。写走 M9 的暂存表：第一次写入时取用该路径的暂存副本，`flush`、关闭与空闲 2 秒时回写。`Staging::open` 现在自己向 VFS 登记——此前靠调用方登记，登记两次会让“改动失败则恢复原状”出错。
- 创建与覆盖打开立即在网盘上写入空对象。该路径已有的暂存副本随之截到零，正在通过别的句柄写它的调用方接着写的就是截断后的文件，如同磁盘上一样。删除与改名交给 VFS（第 12 节的先后顺序），改名后打开的文件句柄与目录句柄都跟随新路径。
- `.DS_Store` 与 `._*` 由一个只进不出的句柄回答，不触达 VFS，也不出现在列表里。
- 密码只取环境变量 `X_DISK_SMB_PASSWORD`，未设置时沿用 API 令牌；两者都没有时 SMB 不启动并说明原因。账号类型的 `Debug` 不打印密码。
- 默认不监听，`serve --smb-bind [ADDR]` 开启。停止信号到来时 HTTP 立即停，SMB 最多等 2 秒收完在途请求，暂存内容最多再等 2 秒回写（`./manager stop` 在 5 秒后会 SIGKILL）。
- mDNS 广播是 crate 的可选特性 `discovery`，CLI 对应 `--features smb-discovery` 与 `--smb-discovery`。只验证了能编译，没有实机广播过。

与原方案的出入：

- 租约默认关闭，另给 `--smb-leases`。原方案没有提到租约。`smb-server` 默认发给客户端读缓存与句柄缓存租约，客户端在文件经别的入口或云端改动之后仍读缓存里的旧内容，而这些改动不会打断租约，对多入口的网关这是正确性问题。代价是顺序读变慢：本地目录驱动、256 MiB 首次顺序读，关租约 1.41–2.47 秒，开租约 0.74–1.27 秒。
- 只有一组账号，不是“每共享一组用户名与密码”。
- 共享向客户端声明区分大小写，当且仅当任一挂载区分大小写：共享跨多个挂载，而协议这里只有一个开关。

写的过程中被测试抓到并修掉的问题：

- 路径中间某一段是文件时，本地驱动返回的是后端错误而不是 `NotADirectory`，客户端看到的是“意外的 IO 错误”。共享层改为先看父路径是什么，再下结论。
- `Staging::open` 不自己向 VFS 登记（见上）。

验收：

- `x-disk-proto-smb` 的 19 个测试，走临时本地目录驱动：共享根与列表、通配符、读的边界、各种拒绝的 NTSTATUS 区分（`NotFound` 与 `PathNotFound`）、创建即落空对象与暂存到 flush、空闲回写、覆盖打开对所有句柄生效、删除不复活、改名先上传且句柄跟随、改名的规则、Finder 噪音不触达网盘、只读共享与不可写网盘在打开时就拒绝、时间与属性接受即丢、经 VFS 写入后暂存的旧内容不会覆盖回去、关闭时删除不上传、截断、暂存区满报磁盘满、网关的绑定、服务与停止、无名账号被拒且密码不出现在 `Debug` 里。
- `scripts/smb-mount-smoke.sh`：起一个不带数据库的临时网关，用 macOS 自带的 `mount_smbfs` 挂上，19 项检查全过——小文件读写、追加、复制、移动、覆盖重命名、中文名、二级目录、32 MiB 文件逐字节一致、删除、卸载干净、停止信号无 panic。其中一项正是 M9 的目的：经 SMB 刚写完、尚未回写的 32 MiB 文件，经同一进程的 WebDAV 网关 `PROPFIND` 立刻报告完整的长度。
- 全工作区 247 个测试通过；`deps-check` 把新 crate 纳入协议层的规则并通过。
- 没有做的：Windows 与 Linux 的客户端没有验证；只读共享由 `smb-server` 在协议层拦截，没有协议级的测试；CI 里的 `smbclient` 按 M14 的安排再补。

契约与文档：`vfs-semantics.md` 新增第 13 节“SMB 网关语义”；README 的功能列表与快速开始补了启用方式；`.env.example` 补了 `X_DISK_SMB_*`；AGENTS.md 的仓库状态段更新。

以下为原始方案，保留备查。

对应 AGENTS.md 拓扑中的 `x-disk-proto-smb`（`smb-server` + mDNS，实现 `ShareBackend`）。

**前置决策 D1（工具链）。** `smb-server` 0.12.2 需要 Rust 1.95，而工作区的 `rust-version` 与 CI 的工具链固定在 1.87.0（`.github/workflows/ci.yml:32`）。

范围：

- `ShareBackend` 建在 `VfsService` 与 M9 的暂存层之上，协议层不依赖 `x-disk-drivers`。
- 认证：每共享一组用户名与密码，来自命令行或密钥库；NTLM 由 crate 处理。
- `x-disk serve` 增加监听地址与只读开关；445 端口需要管理员权限，开发时默认用高端口。
- 大小写敏感性按驱动的 `case_insensitive` 处理（契约第 4 节）。
- `.DS_Store` 与 `._*` 在边界丢弃；声明不支持命名流与扩展属性。
- mDNS 广播做成可选特性。

实测得到的实现约束：

- macOS 客户端在应用关闭文件约 58 秒后才发 `Close`，所以不能等 `Close` 才回写：创建时写空对象，内容空闲 2 秒回写，`flush`、`rename` 时立即回写。
- 暂存内容按路径共享：客户端会用另一个句柄读回刚写的内容。
- `BackendCapabilities` 与 `OpenIntent` 是非穷尽的枚举与结构，要按字段赋值并留通配分支。
- 服务端进程消失时已有挂载会卡住，卸载必须在服务停止之前完成；服务端恢复后客户端自动重连，原挂载可继续使用。守护进程的退出流程要据此设计。

测试：后端单元测试走临时本地目录驱动；CI 里用 `smbclient` 做协议级读写；macOS 上用 `mount_smbfs` 做挂载冒烟。

契约与文档：`vfs-semantics.md` 新增第 13 节“SMB 网关语义”；README 补启用方式；AGENTS.md 的仓库状态段更新。

### M13 免内核驱动的协议挂载（已完成）

**动机。** `x-disk mount` 此前离不开 macFUSE、WinFsp 或 FUSE 3，而本机的 macFUSE 加载不了。AGENTS.md 第 4 节要求缺少内核驱动时协议网关照常运行，这一步把“照常运行”延伸到“照常挂载”。

做法（`crates/x-disk-cli/src/proto_mount.rs`，`main.rs` 的 `run_mount`）：

- `x-disk mount <目录> --via auto|fuse|webdav|smb`。`fuse` 只走 FUSE，环境不满足时照旧说明缺什么并以失败退出；`webdav`、`smb` 不看 FUSE 环境；`auto`（默认）先做 FUSE 环境检测，满足就走 FUSE，不满足时改走协议并在日志里写明缺的是什么、改走了哪条路线。
- 协议网关在 `x-disk mount` 进程内启动，只监听回环地址，与 `x-disk serve` 的局域网共享（第 13 节）无关。SMB 直接复用 M11 的网关与 M9 的暂存表；WebDAV 复用 M10 的路由，只是挂在进程内一个随机的路径前缀下。
- 由系统自带的客户端挂上：`mount_smbfs -N [-o ro] //x-disk:<口令>@localhost:端口/x-disk <目录>`、`mount_webdav [-o rdonly] http://localhost:端口/dav-<口令> <目录>`。
- 结束：Ctrl-C 或 SIGTERM 时先卸载再停网关（网关先于挂载消失会让挂载卡死）。卸载报“忙”时重试，仍不行则 `umount -f`；实在卸不掉时网关继续运行并说明原因，等挂载被卸掉再退出。目录被别的途径卸载时，进程每 0.5 秒看一次挂载点的设备号，察觉后自行退出。

与原方案的出入：

- **凭据（决策 D3）。** 不用 API 令牌，也不用云盘凭据：每次运行随机生成一个口令，进程退出即作废，日志里不出现。SMB 网关以它为账号 `x-disk` 的密码，`mount_smbfs` 从地址里取。macOS 的 `mount_webdav` 不接受地址里的用户名与密码（带上即以退出码 22 拒绝），只从钥匙串或交互提问取凭据，所以 WebDAV 路线把口令用作路径前缀：这个进程里没有任何别的入口。代价是挂载期间本机任何进程都能访问网关；契约与 README 写明了这一点，介意的人用 `--via smb`。
- `auto` 改走协议时只有 macOS 会回退（用 SMB：系统客户端能带上凭据，网关也支持字节范围锁）。Linux 与 Windows 的协议挂载这次没有做，这两个平台上 `auto` 等于 `fuse`，`--via webdav`、`--via smb` 直接说明“尚不支持”并退出。
- `--allow-other` 只对 `fuse` 有意义，与其他路线一起给出时被拒绝：协议挂载只对挂载者可见。
- `nfs` 路线随 M12 的 NFS 网关一起交付，这次没有。

写的过程中被测试抓到并修掉的问题：

- WebDAV 的路由挂在 `/` 下而客户端访问的是随机前缀，得到 404，`mount_webdav` 以退出码 19 拒绝。改为把路由嵌到前缀之下。
- `mount_webdav` 的选项必须写在地址前面，`-o rdonly` 放在后面是用法错误。
- 冒烟脚本本身的两处：已退出但尚未被父进程回收的子进程仍能通过 `kill -0`，改看进程状态；`--allow-other` 的检查用了一个不存在的挂载点，先撞上了挂载点检查。

验收：

- `scripts/proto-mount-smoke.sh`：每轮自己起一个 `x-disk mount`，走临时目录、不带数据库，用 macOS 自带的 `mount_smbfs` 与 `mount_webdav` 挂上，62 项检查全过。`webdav`、`smb`、`auto` 三条路线各一轮读写（小文件读、中文目录读、写入、复制、改名、中文名、删除、网盘上没有多出任何文件），卸载后进程自行退出且退出码为 0，停止信号后卸载并退出，`--read-only` 下写入被系统拒绝，`--allow-other` 与 `--via smb` 一起给出时被拒绝，结束时没有残留的挂载。
- CLI 的 27 个测试里有 `--via` 的解析与默认值、口令不出现在拒绝理由里、`auto` 只在能挂协议的平台上回退、`--allow-other` 的拒绝。
- 全工作区 251 个测试通过；clippy、`deps-check` 通过；`spec export` 的 OpenAPI 与 JSON Schema 没有变化（这一步不改管理面）。
- 两条路线在挂载表里留下什么，冒烟脚本里各有一项检查（另有进程外读者的手工实测）：WebDAV 不带任何凭据、照挂载表里的地址就能读到网盘（macOS 登记这个地址时少了末尾两个字符，补全最多 256 次尝试，已穷举验证）；SMB 的挂载表里是 `//x-disk@localhost:端口/x-disk`，没有密码。两条路线的日志里都不出现口令。
- 没有做的：Windows（`net use`）与 Linux 的挂载命令没有验证，也没有实现。

契约与文档：`vfs-semantics.md` 新增第 14 节“协议挂载语义”；README 的功能列表与快速开始补了 `--via`；AGENTS.md 的仓库状态段更新。

以下为原始方案，保留备查。

**动机。** `x-disk mount` 现在离不开 macFUSE、WinFsp 或 FUSE 3。实测证明在 macOS 上三条协议路线都能免 sudo 挂载，本机的 macFUSE 又加载不了。AGENTS.md 第 4 节要求缺少内核驱动时协议网关照常运行，这一步把“照常运行”延伸到“照常挂载”。

方案：

- `x-disk mount <目录> --via auto|fuse|webdav|smb|nfs`。`auto` 在 FUSE 环境检测失败时改用协议挂载，并说明原因。
- 协议服务在进程内启动，默认只监听回环地址；局域网共享走 `x-disk serve` 的独立开关。
- 调用系统命令挂载并在 Ctrl-C 时卸载。macOS 上已验证的三条命令：
  - `/sbin/mount_webdav http://localhost:端口/dav <目录>`（URL 必须用主机名，写 `127.0.0.1` 会被拒绝）
  - `/sbin/mount_nfs -o port=端口,mountport=端口,tcp,vers=3,soft,nolocks localhost:/xdisk <目录>`
  - `/sbin/mount_smbfs //用户:密码@localhost:端口/xdisk <目录>`
- 文档写明各路线的差异：NFS 必须带 `nolocks`，读 1 MiB 块更快；三条路线都没有字节范围锁，也不保留修改时间。

待验证后才能定稿（决策 D3）：

- 带令牌时 WebDAV 的挂载方式。实测用的是无令牌的临时实例；把令牌写进 URL 会出现在进程列表里，需要比较 URL、钥匙串、专用 SMB 账号几种做法。
- Windows（`net use`）与 Linux（需要 root 或 gvfs）的挂载命令。

契约：`vfs-semantics.md` 新增第 14 节“协议挂载语义”。

### M16 凭据生命周期自动化（已完成）

**进度。** 分四个提交交付，每个都先改契约：

1. 错误码区分（决策 D6）——已完成。
2. 统一令牌管理：单飞续期、被拒后重试、瞬态重试、轮换写回、挂载时开始后台续期——已完成。
3. 凭据状态与事件：`MountInfo.credential`、指标流的 `credential` 事件、控制台的显示与重新授权入口——已完成。
4. 密钥更新自动生效：`PUT /api/v1/secrets/{key}` 之后重建引用它的挂载——已完成。

**勘察后定稿的实现设计**（与下文原方案的出入及理由）：

- **状态用拉取，不用观察者。** `StorageDriver` 增加 `credentials()`，由 VFS 在汇总 `MountInfo` 时向每个驱动要；指标流本来是每个连接每 5 秒轮询一次，没有广播通道，所以在同一次轮询里比较每个挂载的状态、变了就发 `credential` 事件。拉取对“驱动被替换”天然成立，不需要给每个新驱动重新接一次观察者。只有需要别的层做事的“轮换后的 refresh_token 写回”走出口：`StorageDriver::set_credential_sink`。
- **驱动的后台工作从挂载时开始。** `StorageDriver::start()` 由 VFS 在挂载与重挂载时调用，所有挂载路径（控制面、启动恢复、命令行、协议挂载）都经过 VFS，不会漏；驱动测试直接构造驱动，不受影响。顺带修掉夸克心跳跳过第一个刻度的问题：此前默认要等 30 分钟才做第一次探测，服务重启时 Cookie 已失效的话这段时间没人知道。
- **块缓存装饰器转发这三个方法。** `--cache-dir` 开启后挂在 VFS 上的是 `x-disk-cache` 的装饰器，不是驱动本身，`credentials`、`start`、`set_credential_sink` 与凭据核对都要穿透到内层驱动。
- **瞬态重试只对读请求，落在驱动的发送层。** 百度与 Google 各有自己的请求出口，重试放在出口上，VFS 不改；写请求只在令牌被拒时重发（被拒的请求没有被处理过，重发是安全的）。
- **`PUT /api/v1/secrets/{key}` 的响应在原有字段上追加 `mounts`**（原字段以 `flatten` 保持原样），列出每个受影响的挂载是重建了还是保留了旧的及原因，原有客户端不受影响。引用关系不另外记录：持久化的配置里原样保留着 `secret://<key>`，更新时扫一遍即可；挂载所用代理的密码引用同一个键时也算。
- **前端类型是手写的。** 仓库里没有 Orval，`web/src/api/types.ts` 与 Rust 类型手工对应，新字段要在那里补。

**已完成：错误码区分。** `VfsError::CredentialExpired`（`VFS_CREDENTIAL_EXPIRED`，HTTP `502`）只给“云盘拒绝了自己的凭据”用，三个网盘驱动里原先返回 `AuthExpired` 的地方全部改过来；`AuthExpired`（`401`）只剩网关自身的鉴权（第 9 节）。WebDAV 与控制面各有一个测试守住这一对照：有网关令牌时答 `502` 且不带 `WWW-Authenticate`，没有令牌时才是 `401`。FUSE 与 SMB 对这类错误本来就按通用分支处理（记一条告警、报 IO 错误），行为不变。

**已完成：统一令牌管理。** `x-disk-drivers/src/token.rs` 里的 `TokenManager` 取代了百度与 Google 各自的管理器：按提供方参数化续期请求（百度放在查询串、Google 放在表单），续期一次只做一个（原先两个管理器都在持有写锁期间发 OAuth 请求，令牌端点一慢，该挂载的所有请求都跟着等），不再跨请求持锁；轮换后的 refresh_token 交给 `StorageDriver::set_credential_sink` 指定的出口，核心 crate 的 `StoredCredentials` 把它写回它来的地方（`secret://<key>` 对应的密钥，或挂载保存的配置），三个构建持久化挂载驱动的位置都已接上。

- 百度的每个 xpan 调用包进了 `authorized`：网盘因令牌拒绝请求（HTTP 401 或响应体里的鉴权错误码）时续期并重发一次；读请求再经 `send_again`，遇到 429、408、5xx 或网络错误重发，最多 3 次。Google 在它统一的请求出口上做了同样的两件事（它原先就有 401/403 后重发）。
- 写的过程中发现的：百度的建目录、删除、上传三步原先不检查 HTTP 401，直接解析响应体——网盘用空响应体的 401 拒绝时会被当成“响应解析失败”，不会续期重发。现在每个调用都先看 401。
- 写测试时改的设计：到期的余量原先固定 60 秒，比短命令牌的整个寿命还长（寿命 1 秒的令牌每次索取都要续期）。改为取 60 秒与寿命四分之一的较小者，寿命超过 4 分钟的令牌行为不变。
- 被测试拦下的两处设计失误：对已被网关拒绝的 refresh_token 再问一次只会再被拒绝，所以 `authorized` 在提供方拒绝后不再重发；后台续期任务只持有管理器的弱引用，管理器一放下任务就结束，不会让一个已卸载的挂载继续续期。
- 夸克的心跳从构造时挪到 `start()`，并且第一步就探测一次：原先跳过第一个刻度，默认要等 30 分钟才做第一次探测。
- 验收对应：令牌被网盘提前作废时一次调用内部续期后成功（百度与 Google 各一个驱动层面的测试）；到期前后台已续期（`a_started_manager_renewal_ahead_of_time_and_stops_with_the_manager`）；轮换后的 refresh_token 写回（`StoredCredentials` 的两个测试）。“进程重启后仍被使用”没有端到端测：写回落盘由测试覆盖，重启后的读取走的是原有的挂载恢复路径。

**已完成：凭据状态与事件。** `StorageDriver::credentials()` 让 VFS 汇总 `MountInfo` 时向每个驱动要一句状态（`valid`、`expiring`、`expired`、`unknown`，带网盘的话与访问令牌的到期时间）；没有凭据的驱动返回空，`MountInfo` 里就没有这个字段。指标流每次轮询时比较每个挂载的状态，变了就发 `credential` 事件；连接建立时先把每个挂载各发一次，卸载了的挂载发一个不带状态的。块缓存装饰器把 `credentials` 转发到内层驱动。

- 控制台：挂载页多一列“凭据”；失效的挂载列在表格上方的告警里，带网盘的原话；操作里多一个“重新授权”，打开的就是现有的挂载编辑表单，表单里说明网盘拒绝了什么。顶栏在有线盘凭据失效时给出入口，凭据突然失效时弹一次提示。重新授权保存后按状态的变化说明结果：网盘接受了新凭据，或者仍然拒绝它。
- 验证时发现并修掉的控制台缺陷：后端导出的驱动 Schema 把凭据字段写成 `{"allOf": [{"$ref": "#/definitions/SecretString"}]}`，表单只认直接的 `$ref`，所以 S3、Google、百度、夸克的凭据输入框一直是明文文本框，没有“已加密保存，留空保持不变”的提示，编辑已有挂载时还要求重新输入保密字段（否则报“请输入 Secret Key”），“重新授权”走不通。现在按 `allOf` 里的引用识别。
- 验收对应：令牌的状态跟随续期（`what_is_told_of_the_credentials_follows_the_renewals`）；夸克探测前后与 Cookie 死掉时的状态（两个夸克驱动测试）；VFS 汇总（`the_vfs_tells_of_each_mount_s_credentials_what_its_driver_says`）；指标流（`the_stream_tells_of_each_mount_s_credentials_as_they_come_and_change`）与挂载列表（`the_mount_listing_tells_what_each_drive_said_of_its_credentials`）。控制台的三种结果（突然失效、重新授权被接受、重新授权仍被拒）对着一个替身控制面用浏览器看过，仓库里没有自动化的界面测试。
- “夸克 Cookie 失效后，控制台在两次心跳之内显示已失效”：心跳间隔默认 1800 秒；任何一次请求被 401 或 403 拒绝时立即显示，不等下一次心跳。

**已完成：密钥更新自动生效。** `PUT /api/v1/secrets/{key}` 保存之后，保存的配置里或所用代理的密码里以 `secret://<key>` 引用它的挂载都以新值重建：重新解析配置、重新构建驱动，并先问一次网盘（`StorageDriver::check_credentials`：令牌驱动续期一次，夸克探测一次 Cookie，其余驱动无需核对）。网盘明确拒绝新凭据时保留原来的驱动；没能问成（网络故障或 15 秒内没有答复）时照样换上，由状态与事件说明结果。响应在原有字段上追加 `mounts`，每个受影响的挂载一项（`mount_path`、`rebuilt`、`reason`），命令行 `secret set` 与控制台照此说明结果。

- 与原方案的出入：不另外记录“挂载引用了哪些键”，更新时扫一遍保存的配置即可，`DriverConfig::uses_secret` 与 `ProxyProfile::uses_secret` 负责判断；受影响的挂载并行核对，不会因为一个网盘慢而让后面的都等。
- 验收对应：保存密钥后引用它的挂载以新值重建、不引用的不动（`a_saved_secret_builds_again_the_mounts_that_take_a_credential_from_it`）；网盘拒绝时保留原来的驱动、没能问成时照样换上并说明（`a_mount_runs_on_as_it_was_when_its_drive_refuses_the_new_value_of_its_secret`）；代理密码引用同一个键时也算（`a_mount_is_built_again_when_the_secret_behind_its_proxy_s_password_is_saved`）；超时的归类（`a_drive_that_does_not_answer_in_time_does_not_hold_the_new_value_back`）。另外对一个带临时数据库的一次性网关实例走了一遍：S3 挂载引用 `secret://` 键，保存密钥后响应与日志都说该挂载已重建，CLI 与控制台照此提示。真实网盘拒绝新凭据的路径只有单元测试。

**现状（勘察时的）。** 三个带凭据的驱动各写了一套刷新逻辑：

| 驱动 | 刷新时机 | 鉴权失败后重试 | 轮换后的 refresh_token | 状态对外可见 |
| :--- | :--- | :--- | :--- | :--- |
| 百度网盘 | 令牌到期前一分钟，下一次请求到来时刷新（`crates/x-disk-drivers/src/baidu.rs:176-194`） | 不重试，只清掉缓存（`baidu.rs:412-415`） | 只在内存里（`baidu.rs:249-257`） | 否 |
| Google Drive | 同上 | 刷新后重试一次（`crates/x-disk-drivers/src/gdrive.rs:404-418`、`540-552`） | 只在内存里 | 否 |
| 夸克网盘 | Cookie 不能刷新；每 30 分钟探测一次（`crates/x-disk-drivers/src/quark.rs:31`、`250-282`） | 不适用 | 不适用 | 只有一条告警日志 |

四个共同缺口：

- **没有后台刷新。** 令牌只在该挂载的下一次请求到来时才刷新。
- **控制面看不到状态。** `MountInfo` 没有凭据字段，`is_cookie_alive()` 在驱动之外无人读取，`metrics` 流只有指标快照。AGENTS.md 要求的夸克“失效告警事件”现在只是一条日志。
- **恢复靠手工。** `secret://` 引用只在建立挂载时解析一次（`crates/x-disk-api/src/lib.rs:800`），之后更新密钥不会重建已挂载的驱动，要重新保存挂载或重启。
- **状态码混淆。** 驱动凭据失效返回的 `AuthExpired` 被映射成 HTTP 401（`crates/x-disk-spec/src/error.rs:66`），与“网关令牌无效”是同一个状态码。WebDAV 客户端会把 401 当成登录问题处理，而真正的原因是网盘要重新授权。

方案：

- **统一令牌管理器。** 百度与 Google 的两份实现几乎相同（`baidu.rs:146-270`、`gdrive.rs:73-180`），合并成一个按提供方参数化的实现，自带三项能力：
  - 鉴权失败后刷新并重试一次，调用方看不到那次失败（参考 `all3n/diskfly` 的 `internal/backend/baidu/baidu.go:1876-1893`）。
  - 轮换后的 `refresh_token` 写回密钥库（参考 `baidu.go:408-425`）。`DriverFactory::build` 目前拿不到密钥库，需要给驱动一个写回的出口。
  - 对 5xx、429、408 与网络错误做有上限的退避重试，仅限幂等请求（参考 `baidu.go:1777-1815`）。
- **后台刷新。** 每个带到期时间的挂载在令牌寿命约四分之三处主动刷新，同一时刻只刷新一次；失败按退避重试。
- **凭据状态与事件。** 驱动通过一个观察者接口上报“已刷新、即将过期、已失效、已轮换”；`VfsService` 汇总每个挂载的状态，`MountInfo` 增加凭据字段，`metrics` 流增加 `credential` 事件。夸克心跳走同一个通道。
- **密钥更新自动生效。** 记录每个挂载的配置引用了哪些 `secret://` 键，`PUT /api/v1/secrets/{key}` 之后自动重建引用它的挂载。新凭据先校验、通过才切换，校验不过时继续用旧的并报告原因。
- **状态码区分。** 为“驱动的凭据失效”新增错误变体，401 只留给网关自身的鉴权（决策 D6）。
- **控制台。** 每个挂载显示凭据状态（正常、即将过期、已失效及原因），失效时给出“重新授权”入口，走现有的 OAuth 流程，保存后自动重建挂载。

契约：`vfs-semantics.md` 第 2 节的错误码映射；OpenAPI 增加 `MountInfo` 的凭据字段、`credential` 事件与自动重建的行为。导出后前端类型由 Orval 生成。

验收：

- 令牌被服务端提前作废时，一次调用在内部刷新后成功；轮换后的 `refresh_token` 在进程重启后仍被使用。
- 令牌到期前后台已刷新，到期后的第一次请求不等 OAuth 往返。
- 夸克 Cookie 失效后，控制台在两次心跳之内显示该挂载“已失效”，`metrics` 流收到 `credential` 事件。
- 更新一个被挂载引用的密钥后，不重新保存挂载、不重启，新凭据即生效。
- 驱动凭据失效时，控制面与 `/dav` 不再返回 401。

### M12 NFSv3 网关（已完成）

**前置决策 D2（范围）。** NFS 不在 AGENTS.md 第 2 节的拓扑里，加入它属于范围变更，需要同步修改拓扑说明。

**已完成。** 新 crate `x-disk-proto-nfs`（`nfsserve` 0.11），实现 `NFSFileSystem`，建在 M9 的暂存层之上；文件号在进程内存里维护（根为 1，改名跟随，重启失效报 `NFS3ERR_STALE`），导出名可配（默认 `x-disk`），全部文件归守护进程的用户所有。`x-disk mount --via nfs` 由 macOS 自带的 `mount_nfs` 免 sudo 挂载（`-o port=PORT,mountport=PORT,nolocks`，MOUNT 与 NFS 由同一端口应答）；`auto` 的回退仍是 SMB（NFS 无锁无鉴权，排在它后面）。`x-disk serve` 不提供 NFS 共享：无鉴权协议不进局域网。

- 与原型的出入：写入暂存不再用原型自带的 `Staged`，直接用 M9 的暂存表——空闲上传器是暂存表自带的，NFS 没有 `close` 恰好对上它的空闲回写；删除与改名由 VFS 按第 12 节协调（先停回写、失败恢复、暂存跟随、改名前先上传），后端比原型薄了一半。
- 验证：`vfs-semantics.md` 第 16 节（原计划写第 15 节，该节已给凭据生命周期）；crate 单元测试 8 个（错误映射、文件号跟随、分页列表、创建即存在、截断、改名带内容、只读、网关起停）；`scripts/nfs-probe.py` 协议级探针（NULL/MNT/GETATTR/ACCESS/READDIR/LOOKUP 两级/READ 整段与中段/WRITE/FSINFO，WRITE 后从网盘侧确认空闲回写落地）加 `scripts/nfs-probe.sh` 包装；挂载冒烟 `proto-mount-smoke.sh` 扩到三条路线共 84 项全过（含 `--read-only`：客户端与网关两侧都拒绝写）。
- 实测约束确认：macOS 把一次写入拆成小块 `WRITE`，空闲约 2 秒后落盘；`nolocks` 必须带（无 NLM）；MNT 的导出名带斜杠（`/x-disk`）。
- 没有做的：Linux 的 `mount.nfs` 与 Windows 客户端未验证（同 M13 的边界）；nfsserve 对格式错误请求断开整条连接的行为未改（契约里如实记下）。

### M14 CI 与依赖收尾（已完成）

**已完成。**

- Actions 升到 Node.js 24 的版本：`actions/checkout@v5`、`actions/setup-node@v5`；`pnpm/action-setup@v4` 与 `Swatinem/rust-cache@v2` 用活动主标签，等它们发布 Node 24 版本后自动跟上（workflow 里有注释说明）。
- CI 增加一步 `apt-get install smbclient`；`crates/x-disk-proto-smb/tests/smbclient.rs` 用 Samba 客户端对网关做协议级读写（列目录、上传、取回、删除、网关停止后暂存内容落盘、经共享删除的不落盘），本机没有 `smbclient` 时自动跳过。
- M10 与 M13 的 Linux 可跑协议测试：`crates/x-disk-proto-webdav/tests/real_server.rs` 把网关架在真实 TCP 监听上，用 reqwest 独立客户端走 PUT、整读与 Range 读、PROPFIND、非 ASCII 文件名、DELETE——协议挂载靠的就是一个普通 HTTP 客户端对这套语义的理解。
- 决策 D5：`web/package.json` 的 `xlsx` 从 npm 的 0.18.5（两条高危，npm 上无修复版本）换成 SheetJS 官方发布的 `0.20.3` 构建（`cdn.sheetjs.com` 的 tarball，锁文件记录其完整性），预览代码不变。
- AGENTS.md 状态段补了凭据生命周期；README 的挂载说明 M13 时已更新。
- sysinfo 保持 `default-features = false, features = ["system"]`，已是按需裁剪的最小接入，不动。

**没有做的：** `pnpm audit` 在本机走的是 npmmirror 镜像，没有审计端点可用；两条高危针对 npm 上的 0.18.5，0.20.3 是上游修复版本本身。本机后来装上了 Samba 4.25.2（前两次源码构建被上游对出口 IP 的 429 限流挡住，后台重试成功），协议级测试对着真实客户端跑通过；它抓到并修掉测试自身的一个问题——`#[tokio::test]` 是单线程运行时，阻塞的 `std::process::Command::output()` 会把同运行时里网关的任务饿死在协商阶段，改成 `tokio::process` 的异步等待后即通过。

- 升级 GitHub Actions：`actions/checkout@v4`、`pnpm/action-setup@v4`、`actions/setup-node@v4` 仍面向 Node.js 20，CI 已给出弃用警告。
- CI 为 M11 增加 `smbclient`，为 M10、M13 增加可在 Linux 上跑的协议测试。
- 前端依赖 `xlsx`（npm 上的 0.18.5）有两条高危告警：原型污染与正则拒绝服务。处理方式见决策 D5。
- README 更新挂载说明；AGENTS.md 的仓库状态段随各里程碑更新。

### M15 保留修改时间（可选，已完成）

**动机。** 三条路线都不保留修改时间。rsync 这类工具默认靠修改时间加大小判断是否要传，修改时间丢失意味着每次都全量重传；Finder 与资源管理器的按时间排序也不正常。

**已完成。** `DriverCapabilities` 增加 `supports_set_mtime`，`StorageDriver::set_mtime` 是可选实现；目前声明该能力的只有本地目录驱动（文件，目录的时间不保留）。四个网关都接到 VFS 的转发上：WebDAV 新实现 `PROPPATCH` 的 `getlastmodified`（RFC 1123 与 RFC 3339 都收），SMB 的 `set_times` 取最后写入时间，NFS 的 `SETATTR` 取 `SET_TO_CLIENT_TIME`，FUSE 的 `setattr` 取 `mtime`。驱动没有该能力时，网关照旧接受请求但不落盘（第 11、13、16 节的措辞已改），客户端无感。

- 验证：合规套件对声明能力的驱动检查“设置后读回一致”（本地目录驱动过套件）；WebDAV 真实监听测试里 `PROPPATCH` 一个 RFC 1123 时间，驱动文件上的 `mtime` 随之变化。FUSE 与 NFS 的接线由各自的 setattr 测试与挂载冒烟覆盖；SMB 的 `set_times` 在真实客户端场景由 Finder 写回时间触发（本机无 smbclient，协议级确认留给 CI）。
- macOS 的 WebDAV 客户端不发 `PROPPATCH`，这条路线仍然不保留（契约第 14 节写明）。
- 没有做的：S3/OpenDAL 与三个网盘驱动未实现该能力（对象存储与消费级网盘没有对应语义），`MemoryDriver` 也没有；需要时按 `supports_set_mtime` 补即可。

## 4. 需要决定的事项

| 编号 | 事项 | 建议 |
| :--- | :--- | :--- |
| D1 | SMB 需要 Rust 1.95：整体提高 MSRV，还是让该 crate 不进默认构建？ | 整体提高。M11 的第一个提交同时改工作区 `rust-version`、CI 的工具链版本和文档；M7–M10 仍可在 1.87 上完成。代价是开发机要有 1.95：仓库带上 `rust-toolchain.toml`（1.95.0），rustup 在仓库目录内自动选用并按需安装，机器的默认工具链不用动。 |
| D2 | 是否把 NFS 纳入仓库拓扑？ | 纳入，排在 SMB 之后。它在 macOS 上没有锁，价值主要在其他客户端；如果周期紧可以整体后移。 |
| D3 | 协议挂载如何选路线、如何传递凭据？ | 默认 `--via auto`。macOS 上优先 SMB 或 WebDAV，凭据先比较三种做法再定。已定（M13）：macOS 回退到 SMB；凭据是每次运行随机生成的口令，不用 API 令牌。 |
| D4 | 暂存但未上传的内容是否对其他网关可见？ | 可见（M9 的覆盖层）。否则经 SMB 写了一半的文件在 Web 控制台里看不到。 |
| D5 | 前端的 `xlsx` 怎么处理？ | npm 上没有修复版本。改用 SheetJS 官方发布的 0.20 及以上的构建，或者去掉这个依赖。 |
| D6 | 驱动凭据失效时，控制面与 `/dav` 返回什么状态码？ | 502 加独立错误码，与现在换取 OAuth 令牌失败时的用法一致；401 只表示网关自身的鉴权。备选是 424。 |

## 5. 不在本计划范围内

- Finder 界面操作（拖拽、扩展属性、`.DS_Store` 的实际写入）。
- Windows 与 Linux 的系统客户端，以及局域网访问。
- 真实云盘驱动下的表现：所有数字来自本地目录驱动。
- DLNA（Phase 3 的另一项）与 WASM 插件（Phase 4）。
