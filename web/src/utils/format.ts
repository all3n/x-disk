export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return "0 B";
  }
  const units = ["B", "KB", "MB", "GB", "TB"];
  const idx = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
  const value = bytes / Math.pow(1024, idx);
  return `${value >= 10 || idx === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[idx]}`;
}

export function formatTimestampMs(ms: number | null | undefined): string {
  if (!ms) {
    return "-";
  }
  try {
    return new Date(ms).toLocaleString("zh-CN", { hour12: false });
  } catch {
    return String(ms);
  }
}

export function classifyFileCategory(name: string): string {
  const dot = name.lastIndexOf(".");
  if (dot < 0 || dot === name.length - 1) {
    return "Other";
  }
  const ext = name.slice(dot + 1).toLowerCase();
  if (["mp4", "mkv", "mov", "avi", "webm", "flv", "m4v"].includes(ext)) {
    return "Video";
  }
  if (["mp3", "flac", "wav", "aac", "ogg", "m4a"].includes(ext)) {
    return "Audio";
  }
  if (["png", "jpg", "jpeg", "gif", "webp", "svg", "avif", "heic"].includes(ext)) {
    return "Image";
  }
  if (
    ["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "md", "txt", "json", "yaml", "yml"].includes(
      ext
    )
  ) {
    return "Document";
  }
  if (["zip", "tar", "gz", "tgz", "7z", "rar", "xz"].includes(ext)) {
    return "Archive";
  }
  return "Other";
}
