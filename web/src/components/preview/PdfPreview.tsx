import { DownloadOutlined, ExportOutlined } from "@ant-design/icons";
import { Alert, Button, Space } from "antd";
import { davDownloadUrl, davFileUrl } from "../../api/client";
import type { EntryMeta } from "../../api/types";

interface PdfPreviewProps {
  entry: EntryMeta;
}

export function PdfPreview({ entry }: PdfPreviewProps) {
  const inlineUrl = davFileUrl(entry.path);
  const downloadUrl = davDownloadUrl(entry.path);

  return (
    <div className="xd-preview-pane">
      <Alert
        type="info"
        showIcon
        style={{ marginBlockEnd: 10 }}
        message="使用浏览器内置 PDF 阅读器在线预览"
        action={
          <Space size={6}>
            <Button
              size="small"
              icon={<ExportOutlined />}
              href={inlineUrl}
              target="_blank"
              rel="noopener noreferrer"
            >
              新标签页打开
            </Button>
            <Button
              size="small"
              icon={<DownloadOutlined />}
              href={downloadUrl}
              download={entry.name}
            >
              下载 PDF
            </Button>
          </Space>
        }
      />
      <div className="xd-preview-stage" style={{ padding: 0, overflow: "hidden" }}>
        <iframe
          key={inlineUrl}
          src={inlineUrl}
          title={entry.name}
          style={{
            border: "none",
            inlineSize: "100%",
            blockSize: "100%",
            display: "block",
            background: "#FFFFFF",
          }}
        />
      </div>
    </div>
  );
}
