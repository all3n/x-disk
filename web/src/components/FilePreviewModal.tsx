import { useEffect, useState } from "react";
import {
  CopyOutlined,
  DownloadOutlined,
  ExportOutlined,
  FullscreenExitOutlined,
  FullscreenOutlined,
  LeftOutlined,
  RightOutlined,
} from "@ant-design/icons";
import { Alert, Button, Modal, Space, Tag, Typography, message } from "antd";
import { davDownloadUrl, davFileUrl } from "../api/client";
import type { EntryMeta } from "../api/types";
import { formatBytes } from "../utils/format";
import { classifyFile } from "../utils/filePreview";
import { ImagePreview } from "./preview/ImagePreview";
import { MediaPreview } from "./preview/MediaPreview";
import { OfficePreview } from "./preview/OfficePreview";
import { PdfPreview } from "./preview/PdfPreview";
import { TextPreview } from "./preview/TextPreview";

interface FilePreviewModalProps {
  entry: EntryMeta | null;
  entries: EntryMeta[];
  onSelectEntry: (entry: EntryMeta) => void;
  onClose: () => void;
}

function isEditableEventTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) {
    return false;
  }
  const tag = target.tagName;
  return (
    tag === "INPUT" ||
    tag === "TEXTAREA" ||
    tag === "SELECT" ||
    target.isContentEditable
  );
}

export function FilePreviewModal({
  entry,
  entries,
  onSelectEntry,
  onClose,
}: FilePreviewModalProps) {
  const [fullscreen, setFullscreen] = useState(false);

  const currentIndex = entry
    ? entries.findIndex((item) => item.path === entry.path)
    : -1;
  const hasPrev = currentIndex > 0;
  const hasNext = currentIndex >= 0 && currentIndex < entries.length - 1;

  useEffect(() => {
    if (!entry) {
      setFullscreen(false);
      return;
    }
    const handleKeyDown = (ev: KeyboardEvent) => {
      if (isEditableEventTarget(ev.target)) {
        return;
      }
      if (ev.key === "ArrowLeft" && hasPrev) {
        ev.preventDefault();
        onSelectEntry(entries[currentIndex - 1]);
      } else if (ev.key === "ArrowRight" && hasNext) {
        ev.preventDefault();
        onSelectEntry(entries[currentIndex + 1]);
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => {
      window.removeEventListener("keydown", handleKeyDown);
    };
  }, [currentIndex, entries, entry, hasNext, hasPrev, onSelectEntry]);

  if (!entry) {
    return null;
  }

  const meta = classifyFile(entry.name, entry.mime_type);
  const inlineUrl = davFileUrl(entry.path);
  const downloadUrl = davDownloadUrl(entry.path);

  const copyDirectLink = async () => {
    const fullUrl = `${window.location.origin}${inlineUrl}`;
    try {
      await navigator.clipboard.writeText(fullUrl);
      message.success("已复制文件直链");
    } catch {
      message.info(fullUrl);
    }
  };

  const renderBody = () => {
    switch (meta.category) {
      case "image":
        return <ImagePreview entry={entry} />;
      case "video":
        return <MediaPreview entry={entry} kind="video" />;
      case "audio":
        return <MediaPreview entry={entry} kind="audio" />;
      case "pdf":
        return <PdfPreview entry={entry} />;
      case "text":
      case "code":
      case "markdown":
        return <TextPreview entry={entry} category={meta.category} />;
      case "spreadsheet":
      case "docx":
      case "pptx":
      case "legacy_office":
        return <OfficePreview entry={entry} category={meta.category} />;
      default:
        return (
          <Alert
            type="info"
            showIcon
            message="暂不支持在线预览此文件格式"
            description="您可以直接下载文件到本地查看。"
            action={
              <Button
                type="primary"
                icon={<DownloadOutlined />}
                href={downloadUrl}
                download={entry.name}
              >
                下载文件
              </Button>
            }
          />
        );
    }
  };

  return (
    <Modal
      open
      destroyOnClose
      centered
      footer={null}
      onCancel={onClose}
      width={fullscreen ? "100vw" : "min(1120px, 94vw)"}
      className={fullscreen ? "xd-preview-modal-fullscreen" : undefined}
      styles={{
        body: { paddingBlockStart: 12 },
      }}
      title={
        <div className="xd-preview-header">
          <Space wrap size={8} style={{ minInlineSize: 0 }}>
            <Tag color={meta.tagColor} style={{ margin: 0 }}>
              {meta.label}
            </Tag>
            <Typography.Text strong className="xd-mono xd-ellipsis">
              {entry.name}
            </Typography.Text>
            <Typography.Text type="secondary" style={{ fontSize: 12 }}>
              {formatBytes(entry.size)}
            </Typography.Text>
            {currentIndex >= 0 && entries.length > 1 && (
              <Tag style={{ margin: 0 }}>
                {currentIndex + 1} / {entries.length}
              </Tag>
            )}
          </Space>
          <Space wrap size={6} style={{ marginInlineEnd: 28 }}>
            <Button
              size="small"
              icon={<LeftOutlined />}
              disabled={!hasPrev}
              onClick={() => hasPrev && onSelectEntry(entries[currentIndex - 1])}
            >
              上一项
            </Button>
            <Button
              size="small"
              icon={<RightOutlined />}
              disabled={!hasNext}
              onClick={() => hasNext && onSelectEntry(entries[currentIndex + 1])}
            >
              下一项
            </Button>
            <Button
              size="small"
              icon={fullscreen ? <FullscreenExitOutlined /> : <FullscreenOutlined />}
              onClick={() => setFullscreen((v) => !v)}
            >
              {fullscreen ? "退出全屏" : "全屏"}
            </Button>
            <Button
              size="small"
              icon={<ExportOutlined />}
              href={inlineUrl}
              target="_blank"
              rel="noopener noreferrer"
            >
              新标签页
            </Button>
            <Button
              size="small"
              icon={<CopyOutlined />}
              onClick={() => void copyDirectLink()}
            >
              复制直链
            </Button>
            <Button
              size="small"
              type="primary"
              icon={<DownloadOutlined />}
              href={downloadUrl}
              download={entry.name}
            >
              下载
            </Button>
          </Space>
        </div>
      }
    >
      <div className={fullscreen ? "xd-preview-body-fullscreen" : "xd-preview-body"}>
        {renderBody()}
      </div>
    </Modal>
  );
}
