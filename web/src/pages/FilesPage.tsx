import { useCallback, useEffect, useMemo, useState } from "react";
import {
  CodeOutlined,
  DeleteOutlined,
  DownloadOutlined,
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
  FolderOutlined,
  HomeOutlined,
  PlayCircleOutlined,
  ReloadOutlined,
  SearchOutlined,
  SoundOutlined,
  UploadOutlined,
} from "@ant-design/icons";
import {
  Alert,
  Breadcrumb,
  Button,
  Card,
  Input,
  Modal,
  Popconfirm,
  Segmented,
  Space,
  Table,
  Tag,
  Typography,
  Upload,
  message,
} from "antd";
import type { UploadProps } from "antd";
import {
  ApiClientError,
  davDelete,
  davDownloadUrl,
  davMkcol,
  davUploadFile,
  listFs,
} from "../api/client";
import type { EntryMeta } from "../api/types";
import { FilePreviewModal } from "../components/FilePreviewModal";
import { formatBytes, formatTimestampMs } from "../utils/format";
import {
  classifyFile,
  matchesCategoryGroup,
  type CategoryFilterGroup,
  type PreviewCategory,
} from "../utils/filePreview";

function joinVfsPath(dir: string, name: string): string {
  const cleanName = name.replace(/^\/+|\/+$/g, "");
  if (dir === "/") {
    return `/${cleanName}`;
  }
  return `${dir.replace(/\/+$/, "")}/${cleanName}`;
}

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

export function FilesPage() {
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

  const loadEntries = useCallback(async (targetPath: string) => {
    setLoading(true);
    setErrorMsg(null);
    try {
      const res = await listFs(targetPath);
      setCurrentPath(res.path);
      setEntries(res.entries);
    } catch (err) {
      const msg = err instanceof ApiClientError ? err.message : String(err);
      setErrorMsg(msg);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    setSearchQuery("");
    setCategoryFilter("all");
    void loadEntries(currentPath);
  }, [loadEntries, currentPath]);

  const segments = currentPath.split("/").filter(Boolean);

  const filteredEntries = useMemo(() => {
    const keyword = searchQuery.trim().toLowerCase();
    return entries.filter((item) => {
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
  }, [categoryFilter, entries, searchQuery]);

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
      await loadEntries(currentPath);
    } catch (err) {
      message.error(err instanceof Error ? err.message : "创建文件夹失败");
    } finally {
      setCreatingDir(false);
    }
  };

  const handleDelete = async (entry: EntryMeta) => {
    try {
      await davDelete(entry.path);
      message.success(`已删除 ${entry.name}`);
      await loadEntries(currentPath);
    } catch (err) {
      message.error(err instanceof Error ? err.message : "删除失败");
    }
  };

  const uploadProps: UploadProps = {
    showUploadList: false,
    disabled: currentPath === "/",
    customRequest: async ({ file, onSuccess, onError }) => {
      const blob = file as File;
      const target = joinVfsPath(currentPath, blob.name);
      try {
        await davUploadFile(target, blob);
        message.success(`已上传 ${blob.name}`);
        onSuccess?.("ok");
        await loadEntries(currentPath);
      } catch (err) {
        const errObj = err instanceof Error ? err : new Error("上传失败");
        message.error(errObj.message);
        onError?.(errObj);
      }
    },
  };

  return (
    <section aria-label="多云统一文件浏览器">
      <Card
        title="统一虚拟文件系统 (VFS)"
        extra={
          <Space wrap>
            <Button
              icon={<ReloadOutlined />}
              onClick={() => void loadEntries(currentPath)}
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
            <Upload {...uploadProps}>
              <Button
                type="primary"
                icon={<UploadOutlined />}
                disabled={currentPath === "/"}
              >
                上传文件
              </Button>
            </Upload>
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

        <Table<EntryMeta>
          rowKey="path"
          loading={loading}
          dataSource={filteredEntries}
          pagination={{ pageSize: 20, showSizeChanger: true }}
          columns={[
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
              width: 220,
              render: (_, record) => {
                const meta =
                  record.kind === "file"
                    ? classifyFile(record.name, record.mime_type)
                    : null;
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
                    {currentPath !== "/" && (
                      <Popconfirm
                        title={`确认删除 ${record.name}？`}
                        onConfirm={() => void handleDelete(record)}
                      >
                        <Button size="small" danger icon={<DeleteOutlined />} />
                      </Popconfirm>
                    )}
                  </Space>
                );
              },
            },
          ]}
        />
      </Card>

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

      <FilePreviewModal
        entry={previewEntry}
        entries={previewableEntries}
        onSelectEntry={setPreviewEntry}
        onClose={() => setPreviewEntry(null)}
      />
    </section>
  );
}
