import type {
  ApiError,
  AuthStatusResponse,
  CreateMountPayload,
  DriverSchemasResponse,
  EntryMeta,
  ExchangeCredentialCodeResponse,
  HealthResponse,
  ListEntriesResponse,
  MetricsSnapshot,
  MountConfigSnapshot,
  MountInfo,
  ParseCredentialFileResponse,
  ProxyListResponse,
  ProxySummary,
  PutProxyPayload,
  SecretListResponse,
  SecretSummary,
} from "./types";

const TOKEN_STORAGE_KEY = "x_disk_api_token";

export class ApiClientError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "ApiClientError";
    this.status = status;
    this.code = code;
  }
}

export function getApiToken(): string {
  try {
    return window.sessionStorage.getItem(TOKEN_STORAGE_KEY) ?? "";
  } catch {
    return "";
  }
}

export function setApiToken(token: string): void {
  try {
    const trimmed = token.trim();
    if (trimmed) {
      window.sessionStorage.setItem(TOKEN_STORAGE_KEY, trimmed);
    } else {
      window.sessionStorage.removeItem(TOKEN_STORAGE_KEY);
    }
  } catch {
    // Ignore storage errors in restricted environments.
  }
}

export async function apiFetch<T>(path: string, init?: RequestInit): Promise<T> {
  const headers = new Headers(init?.headers);
  const token = getApiToken();
  if (token && !headers.has("Authorization")) {
    headers.set("Authorization", `Bearer ${token}`);
  }
  if (init?.body && !headers.has("Content-Type")) {
    headers.set("Content-Type", "application/json");
  }

  const resp = await fetch(path, {
    ...init,
    credentials: "same-origin",
    headers,
  });

  if (resp.status === 204) {
    return undefined as T;
  }

  const text = await resp.text();
  if (!resp.ok) {
    let parsed: ApiError | null = null;
    try {
      parsed = JSON.parse(text) as ApiError;
    } catch {
      parsed = null;
    }
    throw new ApiClientError(
      resp.status,
      parsed?.code ?? `HTTP_${resp.status}`,
      parsed?.message ?? (text.trim() || `HTTP ${resp.status}`)
    );
  }

  return (text ? JSON.parse(text) : undefined) as T;
}

export function fetchHealth(): Promise<HealthResponse> {
  return apiFetch<HealthResponse>("/api/v1/health");
}

export function fetchAuthStatus(): Promise<AuthStatusResponse> {
  return apiFetch<AuthStatusResponse>("/api/v1/auth/status");
}

export async function loginWithToken(token: string): Promise<AuthStatusResponse> {
  const res = await apiFetch<AuthStatusResponse>("/api/v1/auth/login", {
    method: "POST",
    body: JSON.stringify({ token: token.trim() }),
  });
  setApiToken("");
  return res;
}

export async function logoutSession(): Promise<AuthStatusResponse> {
  setApiToken("");
  return apiFetch<AuthStatusResponse>("/api/v1/auth/logout", {
    method: "POST",
  });
}

export function fetchDriverSchemas(): Promise<DriverSchemasResponse> {
  return apiFetch<DriverSchemasResponse>("/api/v1/drivers/schemas");
}

export function parseCredentialFile(
  endpoint: string,
  rawJson: string
): Promise<ParseCredentialFileResponse> {
  return apiFetch<ParseCredentialFileResponse>(endpoint, {
    method: "POST",
    body: JSON.stringify({ raw_json: rawJson }),
  });
}

export function exchangeCredentialCode(
  endpoint: string,
  payload: {
    client_id: string;
    client_secret: string;
    code: string;
    redirect_uri?: string | null;
    token_uri?: string | null;
    proxy_id?: string | null;
  }
): Promise<ExchangeCredentialCodeResponse> {
  return apiFetch<ExchangeCredentialCodeResponse>(endpoint, {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export function fetchMounts(): Promise<MountInfo[]> {
  return apiFetch<MountInfo[]>("/api/v1/mounts");
}

export function fetchMountConfig(path: string): Promise<MountConfigSnapshot> {
  const params = new URLSearchParams({ path });
  return apiFetch<MountConfigSnapshot>(
    `/api/v1/mounts/config?${params.toString()}`
  );
}

export function createMount(payload: CreateMountPayload): Promise<MountInfo> {
  return apiFetch<MountInfo>("/api/v1/mounts", {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export function updateMount(payload: CreateMountPayload): Promise<MountInfo> {
  return apiFetch<MountInfo>("/api/v1/mounts", {
    method: "PUT",
    body: JSON.stringify(payload),
  });
}

export function deleteMount(path: string): Promise<void> {
  const params = new URLSearchParams({ path });
  return apiFetch<void>(`/api/v1/mounts?${params.toString()}`, {
    method: "DELETE",
  });
}

export function fetchSecrets(): Promise<SecretListResponse> {
  return apiFetch<SecretListResponse>("/api/v1/secrets");
}

export function putSecret(
  key: string,
  value: string,
  description?: string
): Promise<SecretSummary> {
  return apiFetch<SecretSummary>(`/api/v1/secrets/${encodeURIComponent(key)}`, {
    method: "PUT",
    body: JSON.stringify({
      value,
      description: description?.trim() ? description.trim() : null,
    }),
  });
}

export function deleteSecret(key: string): Promise<void> {
  return apiFetch<void>(`/api/v1/secrets/${encodeURIComponent(key)}`, {
    method: "DELETE",
  });
}

export function fetchProxies(): Promise<ProxyListResponse> {
  return apiFetch<ProxyListResponse>("/api/v1/proxies");
}

export function putProxy(
  id: string,
  payload: PutProxyPayload
): Promise<ProxySummary> {
  return apiFetch<ProxySummary>(`/api/v1/proxies/${encodeURIComponent(id)}`, {
    method: "PUT",
    body: JSON.stringify(payload),
  });
}

export function deleteProxy(id: string): Promise<void> {
  return apiFetch<void>(`/api/v1/proxies/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

export interface FsReadOptions {
  /** Bypass the server-side VFS metadata cache and revalidate against the backend. */
  refresh?: boolean;
}

export function listFs(
  path: string,
  options?: FsReadOptions
): Promise<ListEntriesResponse> {
  const params = new URLSearchParams({ path });
  if (options?.refresh) {
    params.set("refresh", "true");
  }
  return apiFetch<ListEntriesResponse>(
    `/api/v1/fs/list?${params.toString()}`,
    // Never let the browser HTTP cache serve a stale listing.
    { cache: "no-store" }
  );
}

export function statFs(
  path: string,
  options?: FsReadOptions
): Promise<EntryMeta> {
  const params = new URLSearchParams({ path });
  if (options?.refresh) {
    params.set("refresh", "true");
  }
  return apiFetch<EntryMeta>(`/api/v1/fs/stat?${params.toString()}`, {
    cache: "no-store",
  });
}

export function encodeDavPath(vfsPath: string): string {
  const segments = vfsPath
    .split("/")
    .filter((s) => s.length > 0)
    .map((s) => encodeURIComponent(s));
  return `/dav/${segments.join("/")}`;
}

export function davFileUrl(vfsPath: string): string {
  return encodeDavPath(vfsPath);
}

export function davProxyUrl(vfsPath: string): string {
  return `${encodeDavPath(vfsPath)}?proxy=1`;
}

export function davDownloadUrl(vfsPath: string): string {
  return `${encodeDavPath(vfsPath)}?download=1`;
}

export interface DavArrayBufferResult {
  buffer: ArrayBuffer;
  truncated: boolean;
  totalSize: number | null;
}

export async function davReadArrayBuffer(
  vfsPath: string,
  options?: { signal?: AbortSignal; maxBytes?: number }
): Promise<DavArrayBufferResult> {
  const headers = new Headers();
  const maxBytes = options?.maxBytes;
  if (maxBytes && maxBytes > 0) {
    headers.set("Range", `bytes=0-${maxBytes - 1}`);
  }
  const resp = await fetch(davProxyUrl(vfsPath), {
    method: "GET",
    signal: options?.signal,
    headers,
  });
  if (!resp.ok) {
    throw new ApiClientError(resp.status, "WEBDAV_GET_ERROR", await resp.text());
  }
  const buffer = await resp.arrayBuffer();
  let totalSize: number | null = null;
  const contentRange = resp.headers.get("Content-Range");
  if (contentRange) {
    const match = /bytes\s+\d+-\d+\/(\d+)/i.exec(contentRange);
    if (match?.[1]) {
      const parsed = Number(match[1]);
      if (Number.isFinite(parsed)) {
        totalSize = parsed;
      }
    }
  } else {
    const contentLength = resp.headers.get("Content-Length");
    if (contentLength) {
      const parsed = Number(contentLength);
      if (Number.isFinite(parsed)) {
        totalSize = parsed;
      }
    }
  }
  const truncated =
    totalSize !== null
      ? buffer.byteLength < totalSize
      : Boolean(maxBytes && buffer.byteLength >= maxBytes);
  return { buffer, truncated, totalSize };
}

export async function davMkcol(vfsPath: string): Promise<void> {
  const resp = await fetch(encodeDavPath(vfsPath), { method: "MKCOL" });
  if (!resp.ok) {
    throw new ApiClientError(resp.status, "WEBDAV_MKCOL_ERROR", await resp.text());
  }
}

export async function davUploadFile(vfsPath: string, file: Blob): Promise<void> {
  const resp = await fetch(encodeDavPath(vfsPath), {
    method: "PUT",
    body: file,
  });
  if (!resp.ok) {
    throw new ApiClientError(resp.status, "WEBDAV_PUT_ERROR", await resp.text());
  }
}

export async function davDelete(vfsPath: string): Promise<void> {
  const resp = await fetch(encodeDavPath(vfsPath), { method: "DELETE" });
  if (!resp.ok) {
    throw new ApiClientError(resp.status, "WEBDAV_DELETE_ERROR", await resp.text());
  }
}

export async function davReadText(vfsPath: string): Promise<string> {
  const resp = await fetch(encodeDavPath(vfsPath), { method: "GET" });
  if (!resp.ok) {
    throw new ApiClientError(resp.status, "WEBDAV_GET_ERROR", await resp.text());
  }
  return resp.text();
}

export function subscribeMetrics(
  onMessage: (snap: MetricsSnapshot) => void,
  onError?: () => void
): () => void {
  const es = new EventSource("/api/v1/metrics/stream");
  const listener = (ev: MessageEvent<string>) => {
    try {
      const parsed = JSON.parse(ev.data) as MetricsSnapshot;
      onMessage(parsed);
    } catch {
      // Ignore malformed frames.
    }
  };
  es.addEventListener("metrics", listener as EventListener);
  es.onerror = () => {
    onError?.();
  };
  return () => {
    es.removeEventListener("metrics", listener as EventListener);
    es.close();
  };
}
