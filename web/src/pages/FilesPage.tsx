import { useCallback, useEffect, useMemo, useRef, useState, type DragEvent, type Key } from "react";
import {
  CodeOutlined,
  CopyOutlined,
  DeleteOutlined,
  DownloadOutlined,
  EditOutlined,
  EyeOutlined,
  FileExcelOutlined,
  FileImageOutlined,
  FileMarkdownOutlined,
  FileOutlined,
  FilePdfOutlined,
  FilePptOutlined,
  FileTextOutlined,
  FileWordOutlined,
  FileZipOutlined,
  FolderAddOutlined,
  FolderOpenOutlined,
  FolderOutlined,
  HomeOutlined,
  InboxOutlined,
  MoreOutlined,
  PlayCircleOutlined,
  ReloadOutlined,
  SearchOutlined,
  SoundOutlined,
  SwapOutlined,
  UploadOutlined,
} from "@ant-design/icons";
import {
  Alert,
  Breadcrumb,
  Button,
  Card,
  Dropdown,
  Input,
  Modal,
  Popconfirm,
  Segmented,
  Space,
  Table,
  Tag,
  Typography,
  message,
} from "antd";
import type { ColumnsType } from "antd/es/table";
import {
  ApiClientError,
  davDelete,
  davDownloadUrl,
  davMkcol,
  describeDavError,
  listFs,
} from "../api/client";
import type { EntryMeta, ListEntriesResponse } from "../api/types";
import { FilePreviewModal } from "../components/FilePreviewModal";
import { RenameModal } from "../components/RenameModal";
import { TransferModal, type TransferMode, type TransferRequest } from "../components/TransferModal";
import { UploadTasksPanel } from "../components/UploadTasksPanel";
import { useUploadQueue } from "../hooks/useUploadQueue";
import { formatBytes, formatTimestampMs } from "../utils/format";
import {
  collectDroppedFiles,
  withBrowserRelativeDir,
  type PickedFile,
} from "../utils/droppedFiles";
import { joinVfsPath, parentOf } from "../utils/vfsPath";
import {
  classifyFile,
  matchesCategoryGroup,
  type CategoryFilterGroup,
  type PreviewCategory,
} from "../utils/filePreview";

function renderFileIcon(category: PreviewCategory) {
  switch (category) {
    case "image":
      return <FileImageOutlined style={{ color: "#C026D3" }} />;
    case "video":
      return <PlayCircleOutlined style={{ color: "#7C3AED" }} />;
    case "audio":
      return <SoundOutlined style={{ color: "#2563EB" }} />;
    case "pdf":
      return <FilePdfOutlined style={{ color: "#DC2626" }} />;
    case "spreadsheet":
      return <FileExcelOutlined style={{ color: "#16A34A" }} />;
    case "docx":
      return <FileWordOutlined style={{ color: "#2563EB" }} />;
    case "pptx":
      return <FilePptOutlined style={{ color: "#EA580C" }} />;
    case "legacy_office":
      return <FileWordOutlined style={{ color: "#D97706" }} />;
    case "markdown":
      return <FileMarkdownOutlined style={{ color: "#0891B2" }} />;
    case "code":
      return <CodeOutlined style={{ color: "#CA8A04" }} />;
    case "text":
      return <FileTextOutlined style={{ color: "#4B5563" }} />;
    case "archive":
      return <FileZipOutlined style={{ color: "#6B7280" }} />;
    default:
      return <FileOutlined style={{ color: "#4B5563" }} />;
  }
}

const nameCollator = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });

/** Directories first, then files, both in natural (number-aware) name order. */
function compareEntries(a: EntryMeta, b: EntryMeta): number {
  if (a.kind !== b.kind) {
    return a.kind === "directory" ? -1 : 1;
  }
  return nameCollator.compare(a.name, b.name);
}

/** A listing fetched this recently is reused as-is; older ones render instantly, then revalidate. */
const FRESH_LISTING_MS = 30_000;
/** Resting on a directory row for this long fetches its listing before the click arrives. */
const PREFETCH_HOVER_DELAY_MS = 120;

interface CachedListing {
  entries: EntryMeta[];
  fetchedAt: number;
}

/**
 * Drops every cached listing below `dir` (a forced refresh invalidates the whole subtree).
 */
function dropCachedDescendants(cache: Map<string, CachedListing>, dir: string): void {
  const prefix = dir === "/" ? "/" : `${dir}/`;
  for (const key of [...cache.keys()]) {
    if (key !== dir && key.startsWith(prefix)) {
      cache.delete(key);
    }
  }
}

export function FilesPage({ active = true }: { active?: boolean }) {
  const [currentPath, setCurrentPath] = useState("/");
  const [entries, setEntries] = useState<EntryMeta[]>([]);
  const [loading, setLoading] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const [mkdirOpen, setMkdirOpen] = useState(false);
  const [folderName, setFolderName] = useState("");
  const [creatingDir, setCreatingDir] = useState(false);

  const [searchQuery, setSearchQuery] = useState("");
  const [categoryFilter, setCategoryFilter] = useState<CategoryFilterGroup>("all");
  const [previewEntry, setPreviewEntry] = useState<EntryMeta | null>(null);

  const [selectedKeys, setSelectedKeys] = useState<Key[]>([]);
  const [renaming, setRenaming] = useState<EntryMeta | null>(null);
  const [transfer, setTransfer] = useState<TransferRequest | null>(null);
  const [deleting, setDeleting] = useState(false);
  // Files dragged across the page. `dragenter` and `dragleave` come in pairs for every child
  // element the pointer crosses, so only a count tells when all of them have left again.
  const dragDepth = useRef(0);
  const [dragging, setDragging] = useState(false);
  const fileInput = useRef<HTMLInputElement>(null);
  const folderInput = useRef<HTMLInputElement | null>(null);

  // Last known listing per directory: revisits render instantly, then revalidate.
  const dirCache = useRef(new Map<string, CachedListing>());
  // Listings being fetched right now; a navigation joins a prefetch already in flight.
  const inflight = useRef(new Map<string, Promise<ListEntriesResponse>>());
  // Hover timers that have not fired yet, keyed by directory.
  const prefetchTimers = useRef(new Map<string, number>());
  // Directories whose prefetch failed recently, with the time until which it is not retried.
  const prefetchBackoff = useRef(new Map<string, number>());
  // Sequence number of the newest navigation; responses of superseded requests are dropped.
  const requestSeq = useRef(0);
  // The path and listing of the moment, for callbacks that must not go stale.
  const currentPathRef = useRef(currentPath);
  currentPathRef.current = currentPath;
  const entriesRef = useRef(entries);
  entriesRef.current = entries;

  const fetchListing = useCallback(
    (targetPath: string, refresh: boolean): Promise<ListEntriesResponse> => {
      const pending = refresh ? undefined : inflight.current.get(targetPath);
      if (pending) {
        return pending;
      }
      const request: Promise<ListEntriesResponse> = listFs(targetPath, { refresh })
        .then((res) => {
          dirCache.current.set(res.path, { entries: res.entries, fetchedAt: Date.now() });
          return res;
        })
        .finally(() => {
          if (inflight.current.get(targetPath) === request) {
            inflight.current.delete(targetPath);
          }
        });
      inflight.current.set(targetPath, request);
      return request;
    },
    []
  );

  const loadEntries = useCallback(
    async (targetPath: string, options?: { refresh?: boolean }) => {
      const seq = ++requestSeq.current;
      const cached = options?.refresh ? undefined : dirCache.current.get(targetPath);
      setErrorMsg(null);
      if (cached) {
        setEntries(cached.entries);
        setLoading(false);
        if (Date.now() - cached.fetchedAt < FRESH_LISTING_MS) {
          return;
        }
      } else {
        setLoading(true);
      }

      try {
        const res = await fetchListing(targetPath, Boolean(options?.refresh));
        if (seq !== requestSeq.current) return;
        setCurrentPath(res.path);
        setEntries(res.entries);
      } catch (err) {
        if (seq !== requestSeq.current) return;
        setErrorMsg(err instanceof ApiClientError ? err.message : String(err));
      } finally {
        if (seq === requestSeq.current) setLoading(false);
      }
    },
    [fetchListing]
  );

  useEffect(() => {
    setSearchQuery("");
    setCategoryFilter("all");
    void loadEntries(currentPath);
  }, [loadEntries, currentPath]);

  // The page stays mounted while other tabs are open: close any preview when hidden and
  // revalidate the current directory when the user comes back.
  const wasActive = useRef(active);
  useEffect(() => {
    if (active === wasActive.current) return;
    wasActive.current = active;
    setPreviewEntry(null);
    if (active) {
      void loadEntries(currentPath);
    }
  }, [active, loadEntries, currentPath]);

  // Rows picked in one directory mean nothing in the next.
  useEffect(() => setSelectedKeys([]), [currentPath]);

  // A drag that ends anywhere, even outside the page, stops highlighting the drop zone.
  useEffect(() => {
    const reset = () => {
      dragDepth.current = 0;
      setDragging(false);
    };
    window.addEventListener("dragend", reset);
    window.addEventListener("drop", reset);
    return () => {
      window.removeEventListener("dragend", reset);
      window.removeEventListener("drop", reset);
    };
  }, []);

  const cancelPrefetch = useCallback((path: string) => {
    const timer = prefetchTimers.current.get(path);
    if (timer !== undefined) {
      window.clearTimeout(timer);
      prefetchTimers.current.delete(path);
    }
  }, []);

  // Fetches a directory before it is opened. On cloud mounts the first visit costs a round
  // trip per directory, so resting on a row for a moment is enough to hide it.
  const schedulePrefetch = useCallback(
    (path: string) => {
      if (
        prefetchTimers.current.has(path) ||
        inflight.current.has(path) ||
        Date.now() < (prefetchBackoff.current.get(path) ?? 0)
      ) {
        return;
      }
      const cached = dirCache.current.get(path);
      if (cached && Date.now() - cached.fetchedAt < FRESH_LISTING_MS) {
        return;
      }
      const timer = window.setTimeout(() => {
        prefetchTimers.current.delete(path);
        void fetchListing(path, false).catch(() => {
          // A directory that keeps failing is not retried on every hover.
          prefetchBackoff.current.set(path, Date.now() + FRESH_LISTING_MS);
        });
      }, PREFETCH_HOVER_DELAY_MS);
      prefetchTimers.current.set(path, timer);
    },
    [fetchListing]
  );

  useEffect(
    () => () => {
      for (const timer of prefetchTimers.current.values()) {
        window.clearTimeout(timer);
      }
      prefetchTimers.current.clear();
    },
    []
  );

  const segments = currentPath.split("/").filter(Boolean);

  // Sorted once per listing; `filter` below keeps this order, so typing in the
  // filter box never re-sorts.
  const sortedEntries = useMemo(() => [...entries].sort(compareEntries), [entries]);

  const filteredEntries = useMemo(() => {
    const keyword = searchQuery.trim().toLowerCase();
    return sortedEntries.filter((item) => {
      if (keyword && !item.name.toLowerCase().includes(keyword)) {
        return false;
      }
      if (categoryFilter === "all") {
        return true;
      }
      if (item.kind === "directory") {
        return false;
      }
      const meta = classifyFile(item.name, item.mime_type);
      return matchesCategoryGroup(meta.category, categoryFilter);
    });
  }, [categoryFilter, sortedEntries, searchQuery]);

  const previewableEntries = useMemo(
    () =>
      filteredEntries.filter(
        (item) =>
          item.kind === "file" &&
          classifyFile(item.name, item.mime_type).previewable
      ),
    [filteredEntries]
  );

  const handleCreateDir = async () => {
    const trimmed = folderName.trim();
    if (!trimmed || trimmed.includes("/")) {
      message.warning("请输入合法的文件夹名称（不能包含 /）");
      return;
    }
    setCreatingDir(true);
    try {
      await davMkcol(joinVfsPath(currentPath, trimmed));
      message.success(`已创建文件夹 ${trimmed}`);
      setMkdirOpen(false);
      setFolderName("");
      dirCache.current.delete(currentPath);
      await loadEntries(currentPath);
    } catch (err) {
      message.error(err instanceof Error ? err.message : "创建文件夹失败");
    } finally {
      setCreatingDir(false);
    }
  };

  const deleteEntries = useCallback(
    async (targets: EntryMeta[]) => {
      setDeleting(true);
      const gone: string[] = [];
      const failed: string[] = [];
      for (const target of targets) {
        try {
          await davDelete(target.path);
          gone.push(target.path);
        } catch (err) {
          failed.push(describeDavError(err, `删除 ${target.name} 失败`));
        }
      }
      setDeleting(false);
      if (gone.length > 0) {
        // Drop the rows immediately instead of waiting for the revalidated listing.
        const remaining = entriesRef.current.filter((item) => !gone.includes(item.path));
        dirCache.current.set(currentPathRef.current, { entries: remaining, fetchedAt: 0 });
        void loadEntries(currentPathRef.current);
      }
      setSelectedKeys((keys) => keys.filter((key) => !gone.includes(String(key))));
      if (failed.length === 0) {
        message.success(`已删除 ${gone.length} 项`);
      } else {
        message.warning(
          `${gone.length} 项已删除，${failed.length} 项失败：${failed[0]}${
            failed.length > 1 ? `（另有 ${failed.length - 1} 项）` : ""
          }`
        );
      }
    },
    [loadEntries]
  );

  const confirmDelete = useCallback(
    (entry: EntryMeta) => {
      Modal.confirm({
        title: `确认删除 ${entry.name}？`,
        content: entry.kind === "directory" ? "目录将连同其全部内容一起删除。" : undefined,
        okText: "删除",
        okButtonProps: { danger: true },
        onOk: () => deleteEntries([entry]),
      });
    },
    [deleteEntries]
  );

  const selectedEntries = useMemo(
    () => entries.filter((item) => selectedKeys.includes(item.path)),
    [entries, selectedKeys]
  );

  const openTransfer = (mode: TransferMode, sources: EntryMeta[]) => {
    if (sources.length === 0) {
      return;
    }
    // A mount root lives directly below `/`: it belongs to the mount table, not to the files.
    const movable = sources.filter((source) => parentOf(source.path) !== "/");
    if (movable.length < sources.length) {
      message.warning("挂载根目录不能移动或复制");
    }
    if (movable.length > 0) {
      setTransfer({ mode, sources: movable });
    }
  };

  // A transfer changed listings behind the page: fetch the folders it touched anew.
  const afterTransfer = (touched: string[]) => {
    // Every listing the transfer changed is fetched again, the one on screen included.
    for (const folder of touched) {
      dirCache.current.delete(folder);
    }
    setSelectedKeys([]);
    void loadEntries(currentPath);
  };

  const onBatchSettled = useCallback(
    (dir: string) => {
      dirCache.current.delete(dir);
      if (dir === currentPathRef.current) {
        void loadEntries(dir);
      }
    },
    [loadEntries]
  );
  const { tasks, queue } = useUploadQueue(onBatchSettled);

  const startUpload = (files: PickedFile[]) => {
    if (files.length === 0) {
      message.warning("没有可上传的文件");
      return;
    }
    queue.enqueue(currentPath, files);
  };

  const pickFiles = (event: React.ChangeEvent<HTMLInputElement>) => {
    const files = withBrowserRelativeDir(event.target.files ?? []);
    // Let the same file be picked again after a failed upload.
    event.target.value = "";
    startUpload(files);
  };

  const carriesFiles = (dataTransfer: DataTransfer): boolean =>
    Array.from(dataTransfer.types ?? []).includes("Files");

  const onDragEnter = (event: DragEvent<HTMLDivElement>) => {
    if (!carriesFiles(event.dataTransfer)) {
      return;
    }
    event.preventDefault();
    dragDepth.current += 1;
    setDragging(true);
  };

  const onDragOver = (event: DragEvent<HTMLDivElement>) => {
    if (!carriesFiles(event.dataTransfer)) {
      return;
    }
    event.preventDefault();
    // The virtual root aggregates the mounts and holds no files of its own.
    event.dataTransfer.dropEffect = currentPath === "/" ? "none" : "copy";
  };

  const onDragLeave = (event: DragEvent<HTMLDivElement>) => {
    if (!carriesFiles(event.dataTransfer)) {
      return;
    }
    dragDepth.current = Math.max(0, dragDepth.current - 1);
    if (dragDepth.current === 0) {
      setDragging(false);
    }
  };

  const onDrop = async (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    dragDepth.current = 0;
    setDragging(false);
    if (currentPath === "/") {
      message.warning("请先进入一个挂载目录，再拖放文件");
      return;
    }
    // The entries of a drop are only good in this turn of the event loop.
    const files = await collectDroppedFiles(event.dataTransfer);
    startUpload(files);
  };

  // Stable column definitions: filtering by keyword no longer re-creates every column.
  const columns = useMemo<ColumnsType<EntryMeta>>(
    () => [
      {
        title: "名称",
        dataIndex: "name",
        render: (name: string, record) => {
          if (record.kind === "directory") {
            return (
              <Button
                type="link"
                style={{ paddingInline: 0 }}
                icon={<FolderOutlined style={{ color: "#0F766E" }} />}
                onClick={() => setCurrentPath(record.path)}
                onFocus={() => schedulePrefetch(record.path)}
                onBlur={() => cancelPrefetch(record.path)}
              >
                {name}
              </Button>
            );
          }
          const meta = classifyFile(name, record.mime_type);
          const icon = renderFileIcon(meta.category);
          if (meta.previewable) {
            return (
              <Button
                type="link"
                style={{ paddingInline: 0, textAlign: "start" }}
                icon={icon}
                onClick={() => setPreviewEntry(record)}
              >
                <span className="xd-mono">{name}</span>
              </Button>
            );
          }
          return (
            <Space>
              {icon}
              <Typography.Text className="xd-mono">{name}</Typography.Text>
            </Space>
          );
        },
      },
      {
        title: "类型",
        dataIndex: "kind",
        width: 110,
        render: (kind: EntryMeta["kind"], record) => {
          if (kind === "directory") {
            return <Tag color="cyan">目录</Tag>;
          }
          const meta = classifyFile(record.name, record.mime_type);
          return <Tag color={meta.tagColor}>{meta.label}</Tag>;
        },
      },
      {
        title: "大小",
        dataIndex: "size",
        width: 120,
        render: (size: number, record) =>
          record.kind === "directory" ? "-" : formatBytes(size),
      },
      {
        title: "修改时间",
        dataIndex: "modified_at_ms",
        width: 185,
        render: (ms: number | null) => formatTimestampMs(ms),
      },
      {
        title: "操作",
        key: "actions",
        width: 250,
        render: (_, record) => {
          const meta =
            record.kind === "file"
              ? classifyFile(record.name, record.mime_type)
              : null;
          // Mount roots sit directly below `/`; they are managed on the mounts page.
          const locked = currentPath === "/";
          return (
            <Space size="small">
              {record.kind === "file" && meta?.previewable && (
                <Button
                  size="small"
                  icon={<EyeOutlined />}
                  onClick={() => setPreviewEntry(record)}
                >
                  预览
                </Button>
              )}
              {record.kind === "file" && (
                <Button
                  size="small"
                  icon={<DownloadOutlined />}
                  href={davDownloadUrl(record.path)}
                  download={record.name}
                >
                  下载
                </Button>
              )}
              <Dropdown
                trigger={["click"]}
                menu={{
                  items: [
                    {
                      key: "rename",
                      icon: <EditOutlined />,
                      label: "重命名",
                      disabled: locked,
                    },
                    { key: "copy", icon: <CopyOutlined />, label: "复制到…", disabled: locked },
                    { key: "move", icon: <SwapOutlined />, label: "移动到…", disabled: locked },
                    { type: "divider" },
                    {
                      key: "delete",
                      icon: <DeleteOutlined />,
                      label: "删除",
                      danger: true,
                      disabled: locked,
                    },
                  ],
                  onClick: ({ key, domEvent }) => {
                    domEvent.stopPropagation();
                    if (key === "rename") {
                      setRenaming(record);
                    } else if (key === "copy" || key === "move") {
                      openTransfer(key, [record]);
                    } else if (key === "delete") {
                      confirmDelete(record);
                    }
                  },
                }}
              >
                <Button size="small" icon={<MoreOutlined />}>
                  更多
                </Button>
              </Dropdown>
            </Space>
          );
        },
      },
    ],
    [currentPath, confirmDelete]
  );

  return (
    <section aria-label="多云统一文件浏览器">
      <Card
        title="统一虚拟文件系统 (VFS)"
        extra={
          <Space wrap>
            <Button
              icon={<ReloadOutlined />}
              onClick={() => {
                dropCachedDescendants(dirCache.current, currentPath);
                void loadEntries(currentPath, { refresh: true });
              }}
              loading={loading}
            >
              刷新
            </Button>
            <Button
              icon={<FolderAddOutlined />}
              disabled={currentPath === "/"}
              onClick={() => setMkdirOpen(true)}
            >
              新建目录
            </Button>
            <Button
              icon={<FolderOpenOutlined />}
              disabled={currentPath === "/"}
              onClick={() => folderInput.current?.click()}
            >
              上传文件夹
            </Button>
            <Button
              type="primary"
              icon={<UploadOutlined />}
              disabled={currentPath === "/"}
              onClick={() => fileInput.current?.click()}
            >
              上传文件
            </Button>
          </Space>
        }
      >
        <Space
          direction="vertical"
          size={12}
          style={{ inlineSize: "100%", marginBlockEnd: 12 }}
        >
          <Breadcrumb
            items={[
              {
                title: (
                  <a
                    href="#/"
                    onClick={(e) => {
                      e.preventDefault();
                      setCurrentPath("/");
                    }}
                  >
                    <HomeOutlined /> 根目录
                  </a>
                ),
              },
              ...segments.map((seg, idx) => {
                const target = `/${segments.slice(0, idx + 1).join("/")}`;
                return {
                  title: (
                    <a
                      href={`#${target}`}
                      onClick={(e) => {
                        e.preventDefault();
                        setCurrentPath(target);
                      }}
                    >
                      {seg}
                    </a>
                  ),
                };
              }),
            ]}
          />
          {currentPath === "/" && (
            <Alert
              type="info"
              showIcon
              message="虚拟根目录聚合了所有已挂载存储源；请先进入任一挂载目录（如 /demo）再执行上传或新建目录操作。"
            />
          )}
          {errorMsg && <Alert type="error" showIcon message={errorMsg} />}
          <div className="xd-files-filter-bar">
            <Space wrap size={10}>
              <Input
                allowClear
                prefix={<SearchOutlined />}
                placeholder="筛选当前目录文件名..."
                value={searchQuery}
                onChange={(e) => setSearchQuery(e.target.value)}
                style={{ inlineSize: 240 }}
              />
              <Segmented
                value={categoryFilter}
                options={[
                  { label: "全部", value: "all" },
                  { label: "图片", value: "image" },
                  { label: "文档 (PDF/Office)", value: "document" },
                  { label: "音视频", value: "media" },
                  { label: "文本/代码", value: "text" },
                ]}
                onChange={(val) => setCategoryFilter(val as CategoryFilterGroup)}
              />
            </Space>
            <Typography.Text type="secondary" style={{ fontSize: 12 }}>
              显示 {filteredEntries.length} / {entries.length} 项（支持图片、PDF、Office、音视频与文本在线预览）
            </Typography.Text>
          </div>
        </Space>

        {selectedKeys.length > 0 && (
          <Space wrap className="xd-batch-bar" aria-label="批量操作">
            <Typography.Text strong>已选择 {selectedKeys.length} 项</Typography.Text>
            <Button
              size="small"
              icon={<CopyOutlined />}
              onClick={() => openTransfer("copy", selectedEntries)}
            >
              复制
            </Button>
            <Button
              size="small"
              icon={<SwapOutlined />}
              onClick={() => openTransfer("move", selectedEntries)}
            >
              移动
            </Button>
            <Popconfirm
              title={`确认删除选中的 ${selectedKeys.length} 项？`}
              description="目录将连同其全部内容一起删除。"
              okText="删除"
              okButtonProps={{ danger: true }}
              onConfirm={() => void deleteEntries(selectedEntries)}
            >
              <Button size="small" danger icon={<DeleteOutlined />} loading={deleting}>
                删除
              </Button>
            </Popconfirm>
            <Button size="small" type="text" onClick={() => setSelectedKeys([])}>
              取消选择
            </Button>
          </Space>
        )}

        <div
          className={dragging ? "xd-dropzone is-dragging" : "xd-dropzone"}
          onDragEnter={onDragEnter}
          onDragOver={onDragOver}
          onDragLeave={onDragLeave}
          onDrop={(event) => void onDrop(event)}
        >
          {dragging && (
            <div className="xd-dropzone-overlay" aria-hidden="true">
              <InboxOutlined />
              <Typography.Title level={5} style={{ margin: 0 }}>
                {currentPath === "/"
                  ? "请先进入一个挂载目录，再拖放文件"
                  : `松开鼠标，上传到 ${currentPath}`}
              </Typography.Title>
              <Typography.Text type="secondary">支持多个文件与整个文件夹</Typography.Text>
            </div>
          )}
          <Table<EntryMeta>
            key={currentPath}
            rowKey="path"
            // Listings that arrive within the delay never flash a spinner.
            loading={{ spinning: loading, delay: 120 }}
            dataSource={filteredEntries}
            pagination={{ pageSize: 20, showSizeChanger: true }}
            columns={columns}
            rowSelection={{ selectedRowKeys: selectedKeys, onChange: setSelectedKeys }}
            onRow={(record) =>
              record.kind === "directory"
                ? {
                    onMouseEnter: () => schedulePrefetch(record.path),
                    onMouseLeave: () => cancelPrefetch(record.path),
                  }
                : {}
            }
          />
        </div>

        <UploadTasksPanel
          tasks={tasks}
          onCancel={(id) => queue.cancel(id)}
          onClearFinished={() => queue.clearFinished()}
        />
      </Card>

      <input ref={fileInput} type="file" multiple hidden onChange={pickFiles} />
      <input
        // The folder picker is a non-standard attribute React does not know; the browser fills
        // `webkitRelativePath` of what it hands back.
        ref={(element) => {
          folderInput.current = element;
          element?.setAttribute("webkitdirectory", "");
        }}
        type="file"
        multiple
        hidden
        onChange={pickFiles}
      />

      <Modal
        title="新建目录"
        open={mkdirOpen}
        confirmLoading={creatingDir}
        onOk={() => void handleCreateDir()}
        onCancel={() => setMkdirOpen(false)}
      >
        <Typography.Paragraph type="secondary">
          当前父目录：<code className="xd-mono">{currentPath}</code>
        </Typography.Paragraph>
        <Input
          placeholder="输入目录名称"
          value={folderName}
          onChange={(e) => setFolderName(e.target.value)}
          onPressEnter={() => void handleCreateDir()}
        />
      </Modal>

      <RenameModal
        entry={renaming}
        onClose={() => setRenaming(null)}
        onRenamed={(folder) => {
          dirCache.current.delete(folder);
          void loadEntries(currentPath);
        }}
      />

      <TransferModal
        request={transfer}
        startDir={currentPath}
        onClose={() => setTransfer(null)}
        onFinished={afterTransfer}
      />

      <FilePreviewModal
        entry={previewEntry}
        entries={previewableEntries}
        onSelectEntry={setPreviewEntry}
        onClose={() => setPreviewEntry(null)}
      />
    </section>
  );
}
