import { useEffect, useMemo, useRef, useState } from "react";
import { DownloadOutlined, SearchOutlined } from "@ant-design/icons";
import {
  Alert,
  Button,
  Card,
  Empty,
  Input,
  Space,
  Spin,
  Switch,
  Table,
  Tabs,
  Tag,
  Typography,
} from "antd";
import type { ColumnsType } from "antd/es/table";
import { davDownloadUrl, davReadArrayBuffer } from "../../api/client";
import type { EntryMeta } from "../../api/types";
import { formatBytes } from "../../utils/format";
import {
  decodeTextBuffer,
  extractExtension,
  isZipMagic,
  looksLikeHtml,
} from "../../utils/filePreview";

interface OfficePreviewProps {
  entry: EntryMeta;
  category: "spreadsheet" | "docx" | "pptx" | "legacy_office";
}

interface SheetModel {
  name: string;
  rows: string[][];
  maxCols: number;
}

interface SlideModel {
  index: number;
  paragraphs: string[];
}

type OfficeRenderState =
  | { kind: "spreadsheet"; sheets: SheetModel[] }
  | { kind: "docx"; buffer: ArrayBuffer }
  | { kind: "pptx"; slides: SlideModel[] }
  | { kind: "html"; html: string }
  | { kind: "unsupported"; reason: string };

const LARGE_OFFICE_GUARD_BYTES = 25 * 1024 * 1024;

function colLetter(index: number): string {
  let n = index;
  let label = "";
  while (n >= 0) {
    label = String.fromCharCode((n % 26) + 65) + label;
    n = Math.floor(n / 26) - 1;
  }
  return label;
}

async function parseSpreadsheet(
  buffer: ArrayBuffer,
  ext: string
): Promise<SheetModel[]> {
  const XLSX = await import("xlsx");
  const workbook =
    ext === "csv" || ext === "tsv"
      ? XLSX.read(decodeTextBuffer(buffer).text, { type: "string" })
      : XLSX.read(buffer, { type: "array" });

  return workbook.SheetNames.map((name) => {
    const sheet = workbook.Sheets[name];
    const rawRows = XLSX.utils.sheet_to_json<unknown[]>(sheet, {
      header: 1,
      defval: "",
      raw: false,
    });
    const rows = rawRows.map((row) =>
      Array.isArray(row) ? row.map((cell) => String(cell ?? "")) : [String(row ?? "")]
    );
    const maxCols = rows.reduce((max, row) => Math.max(max, row.length), 0);
    return { name, rows, maxCols };
  });
}

async function parsePptxSlides(buffer: ArrayBuffer): Promise<SlideModel[]> {
  const JSZip = (await import("jszip")).default;
  const zip = await JSZip.loadAsync(buffer);
  const slidePaths = Object.keys(zip.files)
    .filter((name) => /^ppt\/slides\/slide\d+\.xml$/i.test(name))
    .sort((a, b) => {
      const numA = Number(/slide(\d+)\.xml$/i.exec(a)?.[1] ?? 0);
      const numB = Number(/slide(\d+)\.xml$/i.exec(b)?.[1] ?? 0);
      return numA - numB;
    });

  const parser = new DOMParser();
  const slides: SlideModel[] = [];

  for (let i = 0; i < slidePaths.length; i++) {
    const file = zip.file(slidePaths[i]);
    if (!file) {
      continue;
    }
    const xmlStr = await file.async("string");
    const doc = parser.parseFromString(xmlStr, "application/xml");
    const pNodes = Array.from(doc.getElementsByTagName("*")).filter(
      (el) => el.localName === "p"
    );
    const paragraphs: string[] = [];
    for (const p of pNodes) {
      const texts = Array.from(p.getElementsByTagName("*"))
        .filter((el) => el.localName === "t")
        .map((el) => el.textContent ?? "")
        .join("")
        .trim();
      if (texts) {
        paragraphs.push(texts);
      }
    }
    slides.push({ index: i + 1, paragraphs });
  }

  return slides;
}

export function OfficePreview({ entry, category }: OfficePreviewProps) {
  const ext = extractExtension(entry.name);
  const [forceLargeLoad, setForceLargeLoad] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [renderState, setRenderState] = useState<OfficeRenderState | null>(null);

  // Spreadsheet view state
  const [activeSheet, setActiveSheet] = useState<string>("");
  const [firstRowHeader, setFirstRowHeader] = useState(true);
  const [sheetSearch, setSheetSearch] = useState("");

  // DOCX mount container
  const docxHostRef = useRef<HTMLDivElement | null>(null);
  const [docxError, setDocxError] = useState<string | null>(null);

  const needsSizeConfirm = entry.size > LARGE_OFFICE_GUARD_BYTES && !forceLargeLoad;

  useEffect(() => {
    setForceLargeLoad(false);
    setRenderState(null);
    setError(null);
    setDocxError(null);
    setActiveSheet("");
    setSheetSearch("");
    setFirstRowHeader(true);
  }, [entry.path]);

  useEffect(() => {
    if (needsSizeConfirm) {
      setLoading(false);
      return;
    }

    const controller = new AbortController();
    setLoading(true);
    setError(null);
    setDocxError(null);
    setRenderState(null);

    void davReadArrayBuffer(entry.path, { signal: controller.signal })
      .then(async ({ buffer }) => {
        if (controller.signal.aborted) {
          return;
        }
        if (category === "spreadsheet") {
          const sheets = await parseSpreadsheet(buffer, ext);
          if (!controller.signal.aborted) {
            setRenderState({ kind: "spreadsheet", sheets });
            setActiveSheet(sheets[0]?.name ?? "");
          }
        } else if (category === "docx") {
          setRenderState({ kind: "docx", buffer });
        } else if (category === "pptx") {
          const slides = await parsePptxSlides(buffer);
          if (!controller.signal.aborted) {
            setRenderState({ kind: "pptx", slides });
          }
        } else {
          // legacy_office (.doc / .ppt / .rtf): inspect real container format before fallback
          if (isZipMagic(buffer)) {
            if (ext === "ppt") {
              const slides = await parsePptxSlides(buffer);
              if (!controller.signal.aborted) {
                setRenderState({ kind: "pptx", slides });
              }
            } else {
              setRenderState({ kind: "docx", buffer });
            }
          } else {
            const decoded = decodeTextBuffer(buffer).text;
            if (looksLikeHtml(decoded)) {
              const DOMPurify = (await import("dompurify")).default;
              if (!controller.signal.aborted) {
                setRenderState({ kind: "html", html: DOMPurify.sanitize(decoded) });
              }
            } else {
              const formatLabel = ext.toUpperCase() || "旧版 Office";
              setRenderState({
                kind: "unsupported",
                reason: `该文件为传统二进制 ${formatLabel} 格式（OLE2 / RTF），浏览器端无法直接无损排版渲染。建议下载后使用本地 Office / WPS 打开，或转换为 .docx / .xlsx / .pdf 后在线预览。`,
              });
            }
          }
        }
        if (!controller.signal.aborted) {
          setLoading(false);
        }
      })
      .catch((err) => {
        if (controller.signal.aborted) {
          return;
        }
        setError(err instanceof Error ? err.message : "文档解析失败");
        setLoading(false);
      });

    return () => {
      controller.abort();
    };
  }, [category, entry.path, ext, needsSizeConfirm]);

  useEffect(() => {
    if (renderState?.kind !== "docx") {
      return;
    }
    const container = docxHostRef.current;
    if (!container) {
      return;
    }
    let cancelled = false;
    container.innerHTML = "";
    void import("docx-preview")
      .then((mod) =>
        mod.renderAsync(renderState.buffer, container, undefined, {
          inWrapper: true,
          ignoreWidth: false,
          ignoreHeight: false,
          useBase64URL: true,
        })
      )
      .catch((err) => {
        if (!cancelled) {
          setDocxError(
            err instanceof Error ? err.message : "Word 文档渲染失败，建议下载后打开"
          );
        }
      });

    return () => {
      cancelled = true;
      container.innerHTML = "";
    };
  }, [renderState]);

  const currentSheet = useMemo(() => {
    if (renderState?.kind !== "spreadsheet") {
      return null;
    }
    return (
      renderState.sheets.find((s) => s.name === activeSheet) ??
      renderState.sheets[0] ??
      null
    );
  }, [activeSheet, renderState]);

  const { tableColumns, tableRows } = useMemo(() => {
    if (!currentSheet) {
      return {
        tableColumns: [] as ColumnsType<Record<string, string | number>>,
        tableRows: [] as Array<Record<string, string | number>>,
      };
    }
    const rows = currentSheet.rows;
    const useHeader = firstRowHeader && rows.length > 0;
    const headerRow = useHeader ? rows[0] : [];
    const dataRows = useHeader ? rows.slice(1) : rows;
    const colCount = Math.max(currentSheet.maxCols, 1);

    const cols: ColumnsType<Record<string, string | number>> = [
      {
        title: "#",
        dataIndex: "__rowIndex",
        width: 64,
        fixed: "left",
        render: (val: string | number) => (
          <Typography.Text type="secondary" className="xd-mono">
            {val}
          </Typography.Text>
        ),
      },
    ];

    for (let c = 0; c < colCount; c++) {
      const rawTitle = useHeader ? headerRow[c]?.trim() : "";
      const title = rawTitle || colLetter(c);
      cols.push({
        title,
        dataIndex: `c_${c}`,
        width: 160,
        ellipsis: true,
      });
    }

    const keyword = sheetSearch.trim().toLowerCase();
    const mapped: Array<Record<string, string | number>> = [];
    dataRows.forEach((row, idx) => {
      if (
        keyword &&
        !row.some((cell) => cell.toLowerCase().includes(keyword))
      ) {
        return;
      }
      const record: Record<string, string | number> = {
        key: idx,
        __rowIndex: idx + (useHeader ? 2 : 1),
      };
      for (let c = 0; c < colCount; c++) {
        record[`c_${c}`] = row[c] ?? "";
      }
      mapped.push(record);
    });

    return { tableColumns: cols, tableRows: mapped };
  }, [currentSheet, firstRowHeader, sheetSearch]);

  if (needsSizeConfirm) {
    return (
      <div className="xd-preview-stage xd-preview-center-overlay">
        <Alert
          type="warning"
          showIcon
          message={`文档体积较大（${formatBytes(entry.size)}）`}
          description="浏览器端在线解析大型 Office 文件可能消耗较多内存并短暂卡顿，建议直接下载到本地打开，或确认继续在线加载。"
          action={
            <Space direction="vertical" size={8}>
              <Button type="primary" onClick={() => setForceLargeLoad(true)}>
                仍要加载预览
              </Button>
              <Button
                icon={<DownloadOutlined />}
                href={davDownloadUrl(entry.path)}
                download={entry.name}
              >
                直接下载
              </Button>
            </Space>
          }
        />
      </div>
    );
  }

  if (loading) {
    return (
      <div className="xd-preview-stage xd-preview-center-overlay">
        <Spin tip="正在解析文档..." />
      </div>
    );
  }

  if (error) {
    return (
      <Alert
        type="error"
        showIcon
        message="文档加载或解析失败"
        description={error}
        action={
          <Button size="small" href={davDownloadUrl(entry.path)} download={entry.name}>
            下载原文件
          </Button>
        }
      />
    );
  }

  if (!renderState) {
    return null;
  }

  if (renderState.kind === "unsupported") {
    return (
      <div className="xd-preview-stage xd-preview-center-overlay">
        <Alert
          type="info"
          showIcon
          message="暂不支持该旧版格式直接渲染"
          description={renderState.reason}
          action={
            <Button
              type="primary"
              icon={<DownloadOutlined />}
              href={davDownloadUrl(entry.path)}
              download={entry.name}
            >
              下载文件
            </Button>
          }
        />
      </div>
    );
  }

  if (renderState.kind === "html") {
    return (
      <div className="xd-preview-pane">
        <Alert
          type="info"
          showIcon
          style={{ marginBlockEnd: 10 }}
          message="检测到该文件为 HTML 内容格式，已安全清洗后渲染预览"
        />
        <div
          className="xd-preview-stage xd-markdown"
          dangerouslySetInnerHTML={{ __html: renderState.html }}
        />
      </div>
    );
  }

  if (renderState.kind === "docx") {
    return (
      <div className="xd-preview-pane">
        {docxError ? (
          <Alert
            type="error"
            showIcon
            message="Word 文档渲染失败"
            description={docxError}
            action={
              <Button size="small" href={davDownloadUrl(entry.path)} download={entry.name}>
                下载文件
              </Button>
            }
          />
        ) : (
          <div className="xd-preview-stage xd-docx-stage">
            <div ref={docxHostRef} className="xd-docx-host" />
          </div>
        )}
      </div>
    );
  }

  if (renderState.kind === "pptx") {
    return (
      <div className="xd-preview-pane">
        <div className="xd-preview-toolbar">
          <Tag color="volcano" style={{ margin: 0 }}>
            共 {renderState.slides.length} 页幻灯片（大纲文本预览）
          </Tag>
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            如需查看完整动画与版式，可下载后打开
          </Typography.Text>
        </div>
        <div className="xd-preview-stage" style={{ overflow: "auto" }}>
          {renderState.slides.length === 0 ? (
            <Empty description="未检测到幻灯片文本内容" />
          ) : (
            <Space direction="vertical" size={12} style={{ inlineSize: "100%" }}>
              {renderState.slides.map((slide) => (
                <Card
                  key={slide.index}
                  size="small"
                  title={`第 ${slide.index} 页`}
                  style={{ background: "#FFFFFF" }}
                >
                  {slide.paragraphs.length === 0 ? (
                    <Typography.Text type="secondary">
                      （本页无文本，可能仅含图片或图形）
                    </Typography.Text>
                  ) : (
                    <Space direction="vertical" size={4} style={{ inlineSize: "100%" }}>
                      {slide.paragraphs.map((text, idx) => (
                        <Typography.Paragraph key={idx} style={{ marginBlockEnd: 4 }}>
                          {text}
                        </Typography.Paragraph>
                      ))}
                    </Space>
                  )}
                </Card>
              ))}
            </Space>
          )}
        </div>
      </div>
    );
  }

  // Spreadsheet
  return (
    <div className="xd-preview-pane">
      <div className="xd-preview-toolbar">
        <Space wrap size={10}>
          <Input
            size="small"
            allowClear
            prefix={<SearchOutlined />}
            placeholder="在当前工作表筛选..."
            value={sheetSearch}
            onChange={(e) => setSheetSearch(e.target.value)}
            style={{ inlineSize: 220 }}
          />
          <Space size={4}>
            <Switch
              size="small"
              checked={firstRowHeader}
              onChange={setFirstRowHeader}
            />
            <Typography.Text style={{ fontSize: 12 }}>首行作为表头</Typography.Text>
          </Space>
        </Space>
        {currentSheet && (
          <Space size={6}>
            <Tag style={{ margin: 0 }}>{tableRows.length} 行</Tag>
            <Tag style={{ margin: 0 }}>{currentSheet.maxCols} 列</Tag>
          </Space>
        )}
      </div>

      {renderState.sheets.length > 1 && (
        <Tabs
          size="small"
          activeKey={currentSheet?.name}
          onChange={setActiveSheet}
          items={renderState.sheets.map((s) => ({ key: s.name, label: s.name }))}
          style={{ marginBlockEnd: 8 }}
        />
      )}

      <div className="xd-preview-stage" style={{ padding: 0, overflow: "hidden" }}>
        {currentSheet ? (
          <Table<Record<string, string | number>>
            size="small"
            bordered
            columns={tableColumns}
            dataSource={tableRows}
            scroll={{ x: "max-content", y: 460 }}
            pagination={{
              defaultPageSize: 50,
              pageSizeOptions: [50, 100, 200],
              showSizeChanger: true,
            }}
          />
        ) : (
          <Empty description="工作簿为空" />
        )}
      </div>
    </div>
  );
}
