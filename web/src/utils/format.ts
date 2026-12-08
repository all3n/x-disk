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

/** How long a span of milliseconds is, down to what makes a difference for it. */
export function formatDuration(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || !Number.isFinite(ms) || ms < 0) {
    return "-";
  }
  const seconds = Math.floor(ms / 1000);
  const days = Math.floor(seconds / 86400);
  const hours = Math.floor((seconds % 86400) / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  const rest = seconds % 60;
  if (days > 0) {
    return `${days} 天 ${hours} 小时 ${minutes} 分`;
  }
  if (hours > 0) {
    return `${hours} 小时 ${minutes} 分 ${rest} 秒`;
  }
  if (minutes > 0) {
    return `${minutes} 分 ${rest} 秒`;
  }
  return `${rest} 秒`;
}

/** The version without the marker that says the build had uncommitted changes, and whether it had. */
export function splitDirtyVersion(display: string): { version: string; dirty: boolean } {
  return display.endsWith("-dirty")
    ? { version: display.slice(0, -"-dirty".length), dirty: true }
    : { version: display, dirty: false };
}

export function formatPercent(value: number | null | undefined, digits = 1): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return "-";
  }
  return `${value.toFixed(digits)}%`;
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
