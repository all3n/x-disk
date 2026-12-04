export type PreviewCategory =
  | "image"
  | "video"
  | "audio"
  | "pdf"
  | "markdown"
  | "code"
  | "text"
  | "spreadsheet"
  | "docx"
  | "pptx"
  | "legacy_office"
  | "archive"
  | "other";

export type CategoryFilterGroup = "all" | "image" | "document" | "media" | "text";

export interface FileTypeMeta {
  category: PreviewCategory;
  extension: string;
  label: string;
  tagColor: string;
  previewable: boolean;
}

const IMAGE_EXTS = new Set([
  "png",
  "jpg",
  "jpeg",
  "gif",
  "webp",
  "svg",
  "bmp",
  "ico",
  "avif",
  "tif",
  "tiff",
]);

const VIDEO_EXTS = new Set(["mp4", "m4v", "webm", "mov", "ogv", "mkv", "avi"]);
const AUDIO_EXTS = new Set(["mp3", "m4a", "wav", "flac", "ogg", "oga", "aac", "opus", "weba"]);
const PDF_EXTS = new Set(["pdf"]);
const MARKDOWN_EXTS = new Set(["md", "markdown", "mdx"]);
const SPREADSHEET_EXTS = new Set(["xlsx", "xls", "xlsm", "xlsb", "ods", "csv", "tsv"]);
const DOCX_EXTS = new Set(["docx"]);
const PPTX_EXTS = new Set(["pptx"]);
const LEGACY_OFFICE_EXTS = new Set(["doc", "ppt", "rtf"]);
const ARCHIVE_EXTS = new Set(["zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar"]);

const CODE_EXTS = new Set([
  "json",
  "jsonc",
  "yaml",
  "yml",
  "toml",
  "xml",
  "html",
  "htm",
  "css",
  "scss",
  "less",
  "js",
  "jsx",
  "mjs",
  "cjs",
  "ts",
  "tsx",
  "rs",
  "py",
  "go",
  "java",
  "kt",
  "c",
  "cc",
  "cpp",
  "h",
  "hpp",
  "sh",
  "bash",
  "zsh",
  "sql",
  "graphql",
  "proto",
  "dockerfile",
  "makefile",
]);

const TEXT_EXTS = new Set([
  "txt",
  "log",
  "ini",
  "conf",
  "cfg",
  "env",
  "properties",
  "gitignore",
  "editorconfig",
  "srt",
  "vtt",
  "ass",
]);

const TEXT_BASENAMES = new Set([
  "readme",
  "license",
  "changelog",
  "makefile",
  "dockerfile",
  ".gitignore",
  ".env",
  ".env.example",
]);

export function extractExtension(name: string): string {
  const lower = name.trim().toLowerCase();
  const idx = lower.lastIndexOf(".");
  if (idx <= 0 || idx === lower.length - 1) {
    return "";
  }
  return lower.slice(idx + 1);
}

export function classifyFile(name: string, mimeType?: string | null): FileTypeMeta {
  const ext = extractExtension(name);
  const lowerName = name.trim().toLowerCase();
  const mime = (mimeType ?? "").toLowerCase();

  if (IMAGE_EXTS.has(ext) || mime.startsWith("image/")) {
    return { category: "image", extension: ext, label: "图片", tagColor: "magenta", previewable: true };
  }
  if (VIDEO_EXTS.has(ext) || mime.startsWith("video/")) {
    return { category: "video", extension: ext, label: "视频", tagColor: "purple", previewable: true };
  }
  if (AUDIO_EXTS.has(ext) || mime.startsWith("audio/")) {
    return { category: "audio", extension: ext, label: "音频", tagColor: "geekblue", previewable: true };
  }
  if (PDF_EXTS.has(ext) || mime === "application/pdf") {
    return { category: "pdf", extension: ext, label: "PDF", tagColor: "red", previewable: true };
  }
  if (SPREADSHEET_EXTS.has(ext)) {
    return { category: "spreadsheet", extension: ext, label: "表格", tagColor: "green", previewable: true };
  }
  if (DOCX_EXTS.has(ext)) {
    return { category: "docx", extension: ext, label: "Word", tagColor: "blue", previewable: true };
  }
  if (PPTX_EXTS.has(ext)) {
    return { category: "pptx", extension: ext, label: "PPT", tagColor: "volcano", previewable: true };
  }
  if (LEGACY_OFFICE_EXTS.has(ext)) {
    return {
      category: "legacy_office",
      extension: ext,
      label: ext === "ppt" ? "PPT" : ext === "rtf" ? "RTF" : "Word",
      tagColor: "orange",
      previewable: true,
    };
  }
  if (MARKDOWN_EXTS.has(ext) || mime === "text/markdown") {
    return {
      category: "markdown",
      extension: ext,
      label: "Markdown",
      tagColor: "cyan",
      previewable: true,
    };
  }
  if (CODE_EXTS.has(ext)) {
    return { category: "code", extension: ext, label: "代码", tagColor: "gold", previewable: true };
  }
  if (TEXT_EXTS.has(ext) || TEXT_BASENAMES.has(lowerName) || mime.startsWith("text/")) {
    return { category: "text", extension: ext, label: "文本", tagColor: "default", previewable: true };
  }
  if (ARCHIVE_EXTS.has(ext)) {
    return { category: "archive", extension: ext, label: "压缩包", tagColor: "default", previewable: false };
  }

  return { category: "other", extension: ext, label: "文件", tagColor: "default", previewable: false };
}

export function decodeTextBuffer(buffer: ArrayBuffer): { text: string; encoding: string } {
  const bytes = new Uint8Array(buffer);
  const hasUtf8Bom =
    bytes.length >= 3 && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf;
  const payload = hasUtf8Bom ? bytes.subarray(3) : bytes;

  try {
    const utf8 = new TextDecoder("utf-8", { fatal: true }).decode(payload);
    return { text: utf8, encoding: hasUtf8Bom ? "UTF-8 BOM" : "UTF-8" };
  } catch {
    try {
      const gb = new TextDecoder("gb18030").decode(bytes);
      return { text: gb, encoding: "GB18030" };
    } catch {
      return { text: new TextDecoder("utf-8").decode(payload), encoding: "UTF-8" };
    }
  }
}

export function isZipMagic(buffer: ArrayBuffer): boolean {
  const bytes = new Uint8Array(buffer);
  return (
    bytes.length >= 4 &&
    bytes[0] === 0x50 &&
    bytes[1] === 0x4b &&
    bytes[2] === 0x03 &&
    bytes[3] === 0x04
  );
}

export function looksLikeHtml(text: string): boolean {
  const head = text.trimStart().slice(0, 512).toLowerCase();
  return (
    head.startsWith("<!doctype html") ||
    head.startsWith("<html") ||
    head.includes("<meta ") ||
    head.includes("<body")
  );
}

export function matchesCategoryGroup(
  category: PreviewCategory,
  group: CategoryFilterGroup
): boolean {
  if (group === "all") {
    return true;
  }
  if (group === "image") {
    return category === "image";
  }
  if (group === "document") {
    return (
      category === "pdf" ||
      category === "spreadsheet" ||
      category === "docx" ||
      category === "pptx" ||
      category === "legacy_office"
    );
  }
  if (group === "media") {
    return category === "video" || category === "audio";
  }
  if (group === "text") {
    return category === "text" || category === "code" || category === "markdown";
  }
  return true;
}
