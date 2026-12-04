import { ApiClientError } from "../api/client";

/**
 * Extracts the OAuth `code` query parameter when a full callback URL is pasted,
 * or returns the trimmed literal authorization code.
 */
export function extractOAuthCode(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.startsWith("http://") || trimmed.startsWith("https://")) {
    try {
      const parsed = new URL(trimmed);
      const code = parsed.searchParams.get("code");
      if (code && code.trim()) {
        return code.trim();
      }
    } catch {
      // Fall back to raw value if URL parsing fails.
    }
  }
  return trimmed;
}

/**
 * Formats OAuth code-exchange errors with actionable control-plane auth guidance.
 */
export function formatOAuthExchangeError(err: unknown, fallback: string): string {
  if (err instanceof ApiClientError && err.status === 401) {
    return "控制面未登录或会话已过期（HTTP 401）：请先点击页面右上角「登录控制面」填入服务端 X_DISK_API_TOKEN，再重试换取。";
  }
  if (err instanceof ApiClientError) {
    return err.message;
  }
  if (err instanceof Error) {
    return err.message;
  }
  return fallback;
}
