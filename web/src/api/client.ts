import type {
  ApiError,
  AuthStatusResponse,
  CreateMountPayload,
  CredentialEvent,
  DriverSchemasResponse,
  EntryMeta,
  ExchangeCredentialCodeResponse,
  HealthResponse,
  ListEntriesResponse,
  LocalMountStatus,
  MetricsSnapshot,
  MountConfigSnapshot,
  MountInfo,
  ParseCredentialFileResponse,
  ProxyListResponse,
  PutSecretResponse,
  ProxySummary,
  PutProxyPayload,
  SecretListResponse,
  ServerStatus,
  StartLocalMountRequest,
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

/** The gateway process, the machine it runs on and the build it is. */
export function fetchSystemStatus(): Promise<ServerStatus> {
  return apiFetch<ServerStatus>("/api/v1/system/status");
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

export function fetchLocalMount(): Promise<LocalMountStatus> {
  return apiFetch<LocalMountStatus>("/api/v1/local-mount");
}

export function startLocalMount(
  payload: StartLocalMountRequest
): Promise<LocalMountStatus> {
  return apiFetch<LocalMountStatus>("/api/v1/local-mount", {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export function stopLocalMount(): Promise<LocalMountStatus> {
  return apiFetch<LocalMountStatus>("/api/v1/local-mount", {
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
): Promise<PutSecretResponse> {
  return apiFetch<PutSecretResponse>(`/api/v1/secrets/${encodeURIComponent(key)}`, {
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

/** An upload in progress: `done` settles when the server answered, `abort` cancels it. */
export interface DavUpload {
  done: Promise<void>;
  abort: () => void;
}

/**
 * Streams `file` to `vfsPath` and reports how many bytes left the browser. The request carries
 * `Content-Length`, which lets the server pass the body straight on to the storage backend.
 * `XMLHttpRequest` is used because `fetch` cannot report upload progress.
 */
export function davUpload(
  vfsPath: string,
  file: Blob,
  onProgress?: (loaded: number, total: number) => void
): DavUpload {
  const xhr = new XMLHttpRequest();
  const done = new Promise<void>((resolve, reject) => {
    xhr.open("PUT", encodeDavPath(vfsPath));
    xhr.upload.onprogress = (ev) => {
      if (ev.lengthComputable) {
        onProgress?.(ev.loaded, ev.total);
      }
    };
    xhr.onload = () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        resolve();
      } else {
        reject(
          new ApiClientError(
            xhr.status,
            "WEBDAV_PUT_ERROR",
            (xhr.responseText || `HTTP ${xhr.status}`).slice(0, 300)
          )
        );
      }
    };
    xhr.onerror = () =>
      reject(new ApiClientError(0, "WEBDAV_PUT_ERROR", "网络错误：上传中断"));
    xhr.onabort = () => reject(new ApiClientError(0, "UPLOAD_ABORTED", "已取消"));
    xhr.send(file);
  });
  return { done, abort: () => xhr.abort() };
}

export interface DavTransferOptions {
  /** Replace a file that already sits at the destination (WebDAV `Overwrite`). */
  overwrite?: boolean;
}

async function davTransfer(
  method: "MOVE" | "COPY",
  from: string,
  to: string,
  options?: DavTransferOptions
): Promise<void> {
  const headers: Record<string, string> = { Destination: encodeDavPath(to) };
  if (!options?.overwrite) {
    headers.Overwrite = "F";
  }
  const resp = await fetch(encodeDavPath(from), { method, headers });
  if (!resp.ok) {
    throw new ApiClientError(
      resp.status,
      `WEBDAV_${method}_ERROR`,
      await resp.text()
    );
  }
}

/** Moves or renames `from` to `to`; a move across two mounts copies every file through the gateway and removes the source at the end. */
export function davMove(from: string, to: string, options?: DavTransferOptions): Promise<void> {
  return davTransfer("MOVE", from, to, options);
}

/** Copies `from` to `to`; a destination directory that exists already receives the children. */
export function davCopy(from: string, to: string, options?: DavTransferOptions): Promise<void> {
  return davTransfer("COPY", from, to, options);
}

/** Creates the directory unless it exists already; a file of that name is left to the upload to report. */
export async function davEnsureDir(vfsPath: string): Promise<void> {
  try {
    await davMkcol(vfsPath);
  } catch (err) {
    if (!(err instanceof ApiClientError) || err.status !== 409) {
      throw err;
    }
  }
}

/** Puts a failed WebDAV call into the words the console shows, from the status the gateway answered. */
export function describeDavError(err: unknown, fallback: string): string {
  if (!(err instanceof ApiClientError)) {
    return err instanceof Error ? `${fallback}：${err.message}` : fallback;
  }
  if (err.code === "UPLOAD_ABORTED") {
    return "已取消";
  }
  const reason = err.status === 0
    ? err.message
    : err.message.trim().split("\n")[0].slice(0, 160);
  switch (err.status) {
    case 403:
      return `${fallback}：没有权限（挂载根目录不能移动，或存储源只读）`;
    case 404:
      return `${fallback}：源路径不存在`;
    case 409:
      return `${fallback}：目标已存在，或与已有目录同名`;
    case 412:
      return `${fallback}：目标已存在（未选择覆盖）`;
    case 501:
      return `${fallback}：存储源不支持该操作`;
    case 502:
      return `${fallback}：存储源出错（${reason}）`;
    default:
      return reason ? `${fallback}：${reason}` : fallback;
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
  onError?: () => void,
  onCredential?: (event: CredentialEvent) => void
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
  // The same stream tells of a mount's credentials: every mount when it opens, then each
  // time its drive's word about them changes.
  const credentialListener = (ev: MessageEvent<string>) => {
    try {
      onCredential?.(JSON.parse(ev.data) as CredentialEvent);
    } catch {
      // Ignore malformed frames.
    }
  };
  es.addEventListener("metrics", listener as EventListener);
  es.addEventListener("credential", credentialListener as EventListener);
  es.onerror = () => {
    onError?.();
  };
  return () => {
    es.removeEventListener("metrics", listener as EventListener);
    es.removeEventListener("credential", credentialListener as EventListener);
    es.close();
  };
}
