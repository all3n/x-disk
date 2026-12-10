# Local Mount Caveats & Performance Guide

[简体中文](../zh/mount-caveats.md) | **English** · [Back to README](../../README.en.md)

Whether you mount `x-disk` via the **Web Console one-click mount** (`~/x-disk` by default), `x-disk mount`, or native OS mounts over **SMB / NFS / FUSE**, a local mount exposes standard POSIX filesystem semantics over HTTP-backed cloud drives and immutable object stores.

Because of that mismatch, the performance characteristics and edge cases below are **not specific to FUSE**—they apply equally across **FUSE, SMB, and NFS**. Understanding where local mounts shine versus when to use the Web Console / WebDAV helps avoid slowdowns and upstream rate limits.

---

## Quick Comparison

| Operation | Local Mount (`FUSE` / `SMB` / `NFS`) | Web Console / WebDAV | Why |
| :--- | :--- | :--- | :--- |
| **Delete a large directory** (`rm -rf dir`) | Slow (minutes) | **Fast (seconds)** | `rm -rf` issues serial per-file `unlink` calls; Web / `DELETE /dav/...` deletes the whole tree in one API call |
| **Move / rename within same drive** (`mv`) | **Fast (seconds)** | **Fast (seconds)** | Delegated directly to the cloud drive's native server-side move API |
| **Copy a large directory on same drive** (`cp -r`) | Slow (2x bandwidth) | **Fast (seconds)** | Shell `cp -r` downloads and re-uploads every byte; Web / WebDAV `COPY` executes server-side |
| **Thousands of small files / `git` / `pnpm`** | Very slow & error-prone | Upload a single archive | Multi-step per-file uploads hit 429 rate limits; cloud drives lack symlinks & true file locks |
| **In-place edits to large files / SQLite** | Very slow | Keep hot files on local SSD | Cloud objects are immutable; closing a modified staged file re-uploads the entire file |
| **Video scrubbing / PDF / reading files** | **Smooth** | **Smooth** | Backed by `x-disk-cache` range read-ahead and disk LRU cache |
| **Finder thumbnails / Spotlight indexing** | Can cause read storms | Unaffected | Disable icon previews and Spotlight indexing on the mount directory |

---

## Detailed Caveats & Recommendations

### 1. Deleting Large Directories with `rm -rf`

- **Symptom**: Running `rm -rf ~/x-disk/baidu/data` on a mounted folder with hundreds of files takes minutes, whereas deleting the same folder in the cloud provider's web app takes 1–2 seconds.
- **Why**: POSIX does not have a "delete non-empty directory" syscall (`rmdir` only accepts empty directories). `rm -rf` walks the entire tree itself and sends **one synchronous `unlink` per file**, one after another. On drives like Baidu Netdisk, each `filemanager` delete round-trip takes ~0.3–1.5s, so deleting `N` files scales linearly with `N`.
- **Best Practice**: Delete non-empty large directories from **Web Console → Files**, or send a single recursive WebDAV `DELETE`:
  ```bash
  curl -X DELETE http://127.0.0.1:8080/dav/baidu/data
  # If X_DISK_API_TOKEN is set: -H "Authorization: Bearer $X_DISK_API_TOKEN"
  ```
  > Note: `x-disk` updates parent directory caches in place during deletes to avoid extra cloud `list` calls, but each individual file removal still requires a remote API round-trip when triggered via POSIX `unlink`.

---

### 2. Massive Small-File Writes, Archive Extraction & Dev Toolchains

- **Typical workloads**: Extracting archives (`unzip`, `tar -xf`) directly inside the mount, `cp -r` of thousands of small files, `git clone` / `git status`, `npm`/`pnpm install`, `cargo build`.
- **Why**:
  1. **Upload amplification**: Each newly created file stages locally and triggers a multi-step cloud upload on close/idle, quickly hitting upstream `429 Too Many Requests` rate limits.
  2. **Missing POSIX primitives**: Cloud drives and object stores do not support **symlinks, hardlinks, Unix permissions (`chmod`/`chown`), or real distributed file locks**, causing package managers and VCS tools to fail or retry excessively.
- **Best Practice**: Extract, build, and manage source trees on your local SSD, then archive (`.tar.zst` / `.zip`) and copy the single archive into the mount.

---

### 3. In-Place Random Writes & Databases (SQLite / DuckDB)

- **Typical workloads**: Running SQLite/DuckDB databases directly on the mount, appending repeatedly to large log files, or modifying archives/disk images in place.
- **Why**: Cloud drives store immutable objects rather than mutable byte-range files. Even if you modify a single byte of a 1 GB file via SMB/NFS/FUSE write staging, closing the file must upload the **entire** staged file again.
- **Best Practice**: Keep active databases and frequently mutated files on local storage and copy snapshots to cloud storage when finished.

---

### 4. Deep Directory Tree Scans

- **Typical workloads**: `find`, `du -sh`, `grep -r` / `rg`, `rsync` full tree checksums, or macOS Spotlight indexing.
- **Why**: Cold metadata traversal requires at least one paginated cloud `list` request per directory, and content scanners (`grep -r`) download every file.
- **Tip**: `x-disk` caches directory listings and metadata for 5 minutes by default so repeat browsing is fast, but avoid full-tree recursive tools on very deep cloud trees.

---

### 5. `cp -r` vs Same-Drive `mv` vs Cross-Drive Moves

- **Same-drive `mv` (Fast)**: Moving or renaming files/folders within the same mounted drive (`mv ~/x-disk/baidu/a ~/x-disk/baidu/b`) delegates to the provider's native server-side move API and completes nearly instantaneously.
- **Same-drive `cp -r` (Slow via POSIX)**: Shell `cp -r` reads every byte out of the mount and writes it back, consuming 2x host bandwidth. Use the **Web Console** or **WebDAV `COPY`** for server-side copies within the same drive.
- **Cross-drive `mv` / `cp`**: Moving data between two different drives (e.g., Baidu → Quark or S3/R2) must stream through the `x-disk` gateway and is bounded by your upload/download bandwidth.

---

### 6. macOS Finder Thumbnail & Preview Storms

- **Symptom**: Opening a folder with hundreds of large photos or videos in Finder feels sluggish or triggers cloud rate limits.
- **Why**: `x-disk` already short-circuits `.DS_Store` and `._*` AppleDouble noise at the VFS boundary, so Finder metadata probes never hit cloud APIs. However, **Icon View / Show icon preview** instructs Finder to read image and video bytes concurrently to generate thumbnails.
- **Best Practice**:
  - Switch Finder to **List View** on mounted directories and uncheck **Show icon preview** in View Options (`⌘J`).
  - Add your mount folder (e.g., `~/x-disk`) to **System Settings → Siri & Spotlight → Spotlight Privacy** so `mds` does not index cloud directories.

---

## Summary: Choosing the Right Entry Point

- **Use Local Mount (`~/x-disk` via FUSE / SMB / NFS)** for: streaming & scrubbing video in desktop players (IINA / Infuse / VLC / PotPlayer), opening documents/PDFs directly, uploading/downloading individual or large files, and organizing folders within the same drive via `mv`.
- **Use Web Console / WebDAV** for: deleting large directories, server-side copying of large folders within the same drive, and fast multi-cloud tree management.
