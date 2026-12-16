# vendored unifuse

x-disk 仓库内置的 `unifuse` fork，来自 crates.io `unifuse 0.3.0`（MIT，[veged/omniFUSE](https://github.com/veged/omniFUSE)）。

## 为什么 vendor

`unifuse 0.3.0` 的 Windows 适配层（`src/winfsp_adapter.rs`）按 `windows` 0.58 的类型编写，而 crates.io 上所有已发布的 `winfsp 0.12.x` 均依赖 `windows` 0.61 —— 同名类型（如 `NTSTATUS`、`FILE_ACCESS_RIGHTS`）跨 crate 版本不互通，导致该发布版在 Windows 上无法编译（上游 git 已有修复但尚未发版，且顺带改动了 trait 面）。

## 本 fork 相对 0.3.0 的修改

1. `Cargo.toml`：`windows` ^0.58 → ^0.61，并增加 `Win32_Wdk_Storage_FileSystem` feature（`FILE_DIRECTORY_FILE` 的 0.61 新位置）。
2. `src/winfsp_adapter.rs`：对齐 `winfsp 0.12.6` API ——
   - `create`/`overwrite` 补齐新增参数（`extra_buffer` 等），`file_attributes` 用 `FILE_FLAGS_AND_ATTRIBUTES`；
   - `cleanup` 改为 `(context, file_name: Option<&U16CStr>, flags: u32)`（0.12.6 无 `CleanupFlags` 类型）；
   - `flush` 改为 `Option<&FileContext>`（None 表示整卷 flush）；
   - `set_delete`/`rename` 改为共享引用，`path`/`delete_on_close` 改用 `Mutex`/`AtomicBool` 内部可变；
   - `DirInfo::write_to_buffer` → `WideNameInfo::append_to_buffer`，`DirMarker` 用 `inner_as_cstr()`（不再实现 `Option` 风格 API），列表结束后调用 `finalize_buffer` 显式收尾；
3. `src/lib.rs`：`host.mount(&*mount_str)` 适配 `MountPoint` 的 `&str` 转换。

Linux/macOS 路径（rfuse3）未改动，与上游 0.3.0 完全一致。

> 注：本 fork 已用本仓库的 rustfmt 配置统一排版（rustfmt 的 `ignore` 选项仅 nightly 可用），与上游逐行 diff 时会有纯格式噪声。

## 同步上游

上游发布包含 Windows 修复的版本后，删除本目录并改回 crates.io 依赖；升级时注意核对 `UniFuseFilesystem` trait 是否变化（`feat(mount): add awaitable unmount lifecycle` 等提交会改动 trait 面）。
