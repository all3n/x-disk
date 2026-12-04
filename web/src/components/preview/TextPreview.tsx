import { useEffect, useMemo, useState } from "react";
import { CopyOutlined } from "@ant-design/icons";
import { Alert, Button, Segmented, Space, Spin, Switch, Tag, Typography, message } from "antd";
import { davDownloadUrl, davReadArrayBuffer } from "../../api/client";
import type { EntryMeta } from "../../api/types";
import { formatBytes } from "../../utils/format";
import { decodeTextBuffer, extractExtension } from "../../utils/filePreview";

interface TextPreviewProps {
  entry: EntryMeta;
  category: "text" | "code" | "markdown";
}

const LARGE_TEXT_THRESHOLD = 2 * 1024 * 1024;
const PREVIEW_SLICE_BYTES = 512 * 1024;

export function TextPreview({ entry, category }: TextPreviewProps) {
  const ext = extractExtension(entry.name);
  const isJson = ext === "json" || ext === "jsonc";
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [rawText, setRawText] = useState("");
  const [encoding, setEncoding] = useState("UTF-8");
  const [truncated, setTruncated] = useState(false);
  const [totalSize, setTotalSize] = useState<number | null>(null);
  const [markdownMode, setMarkdownMode] = useState<"rendered" | "source">("rendered");
  const [renderedHtml, setRenderedHtml] = useState<string>("");
  const [formatJson, setFormatJson] = useState(true);
  const [wordWrap, setWordWrap] = useState(true);
  const [showLineNumbers, setShowLineNumbers] = useState(category === "code");

  useEffect(() => {
    const controller = new AbortController();
    setLoading(true);
    setError(null);
    setRawText("");
    setRenderedHtml("");
    setTruncated(false);
    setMarkdownMode("rendered");

    const maxBytes =
      entry.size > LARGE_TEXT_THRESHOLD ? PREVIEW_SLICE_BYTES : undefined;

    void davReadArrayBuffer(entry.path, {
      signal: controller.signal,
      maxBytes,
    })
      .then((res) => {
        if (controller.signal.aborted) {
          return;
        }
        const decoded = decodeTextBuffer(res.buffer);
        setRawText(decoded.text);
        setEncoding(decoded.encoding);
        setTruncated(res.truncated);
        setTotalSize(res.totalSize ?? entry.size);
        setLoading(false);
      })
      .catch((err) => {
        if (controller.signal.aborted) {
          return;
        }
        setError(err instanceof Error ? err.message : "读取文件内容失败");
        setLoading(false);
      });

    return () => {
      controller.abort();
    };
  }, [entry.path, entry.size]);

  useEffect(() => {
    if (category !== "markdown" || markdownMode !== "rendered" || !rawText) {
      return;
    }
    let cancelled = false;
    void Promise.all([import("marked"), import("dompurify")])
      .then(async ([markedMod, purifyMod]) => {
        const html = await markedMod.marked.parse(rawText, {
          gfm: true,
          breaks: true,
        });
        const clean = purifyMod.default.sanitize(html);
        if (!cancelled) {
          setRenderedHtml(clean);
        }
      })
      .catch(() => {
        if (!cancelled) {
          setMarkdownMode("source");
        }
      });
    return () => {
      cancelled = true;
    };
  }, [category, markdownMode, rawText]);

  const { displayText, jsonFormatted } = useMemo(() => {
    if (isJson && formatJson && rawText) {
      try {
        const parsed = JSON.parse(rawText) as unknown;
        return {
          displayText: JSON.stringify(parsed, null, 2),
          jsonFormatted: true,
        };
      } catch {
        return { displayText: rawText, jsonFormatted: false };
      }
    }
    return { displayText: rawText, jsonFormatted: false };
  }, [formatJson, isJson, rawText]);

  const lines = useMemo(() => displayText.split(/\r?\n/), [displayText]);

  const copyContent = async () => {
    try {
      await navigator.clipboard.writeText(displayText);
      message.success("已复制文本内容");
    } catch {
      message.error("复制到剪贴板失败");
    }
  };

  if (loading) {
    return (
      <div className="xd-preview-stage xd-preview-center-overlay">
        <Spin tip="读取文本内容中..." />
      </div>
    );
  }

  if (error) {
    return (
      <Alert
        type="error"
        showIcon
        message="无法读取文本文件"
        description={error}
        action={
          <Button size="small" href={davDownloadUrl(entry.path)} download={entry.name}>
            下载文件
          </Button>
        }
      />
    );
  }

  return (
    <div className="xd-preview-pane">
      <div className="xd-preview-toolbar">
        <Space wrap size={8}>
          <Tag color="cyan" style={{ margin: 0 }}>
            {encoding}
          </Tag>
          <Tag style={{ margin: 0 }}>{lines.length} 行</Tag>
          {category === "markdown" && (
            <Segmented
              size="small"
              value={markdownMode}
              options={[
                { label: "渲染预览", value: "rendered" },
                { label: "源码", value: "source" },
              ]}
              onChange={(val) => setMarkdownMode(val as "rendered" | "source")}
            />
          )}
          {isJson && (
            <Space size={4}>
              <Switch size="small" checked={formatJson} onChange={setFormatJson} />
              <Typography.Text style={{ fontSize: 12 }}>
                格式化 JSON{!jsonFormatted && formatJson ? " (解析失败已回退)" : ""}
              </Typography.Text>
            </Space>
          )}
          {(category !== "markdown" || markdownMode === "source") && (
            <>
              <Space size={4}>
                <Switch size="small" checked={wordWrap} onChange={setWordWrap} />
                <Typography.Text style={{ fontSize: 12 }}>自动换行</Typography.Text>
              </Space>
              <Space size={4}>
                <Switch
                  size="small"
                  checked={showLineNumbers}
                  onChange={setShowLineNumbers}
                />
                <Typography.Text style={{ fontSize: 12 }}>行号</Typography.Text>
              </Space>
            </>
          )}
        </Space>
        <Button size="small" icon={<CopyOutlined />} onClick={() => void copyContent()}>
          复制内容
        </Button>
      </div>

      {truncated && (
        <Alert
          type="info"
          showIcon
          style={{ marginBlockEnd: 10 }}
          message={`文件较大（${formatBytes(totalSize ?? entry.size)}），当前仅预览前 ${formatBytes(PREVIEW_SLICE_BYTES)} 内容`}
          action={
            <Button size="small" href={davDownloadUrl(entry.path)} download={entry.name}>
              下载完整文件
            </Button>
          }
        />
      )}

      {category === "markdown" && markdownMode === "rendered" ? (
        <div
          className="xd-preview-stage xd-markdown"
          dangerouslySetInnerHTML={{ __html: renderedHtml }}
        />
      ) : (
        <div
          className={`xd-preview-stage xd-code-viewer${
            wordWrap ? " xd-code-wrap" : ""
          }`}
        >
          {showLineNumbers ? (
            <table className="xd-code-table xd-mono">
              <tbody>
                {lines.map((line, idx) => (
                  <tr key={idx}>
                    <td className="xd-code-ln">{idx + 1}</td>
                    <td className="xd-code-line">{line || " "}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : (
            <pre className="xd-mono xd-code-plain">{displayText}</pre>
          )}
        </div>
      )}
    </div>
  );
}
