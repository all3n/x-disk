export type DatabaseKind = "sqlite" | "postgres" | "mysql";

export type DriverKind =
  | "memory"
  | "local"
  | "s3"
  | "g_drive"
  | "baidu"
  | "quark"
  | "wasm";

export type EntryKind = "file" | "directory";

export interface DriverCapabilities {
  supports_direct_link: boolean;
  supports_write: boolean;
  supports_range_read: boolean;
  case_insensitive: boolean;
  supports_set_mtime?: boolean;
}

export interface JsonSchemaProperty {
  type?: string | string[];
  format?: string;
  default?: unknown;
  description?: string;
  $ref?: string;
  /** The gateway exports a field that is a named type as a reference inside `allOf`. */
  allOf?: JsonSchemaProperty[];
  anyOf?: JsonSchemaProperty[];
  oneOf?: JsonSchemaProperty[];
}

export interface JsonSchemaObject {
  $schema?: string;
  title?: string;
  description?: string;
  type?: string;
  required?: string[];
  definitions?: Record<string, JsonSchemaProperty>;
  properties?: Record<string, JsonSchemaProperty>;
}

export interface DriverSetupGuide {
  summary: string;
  steps: string[];
  doc_url: string | null;
  warning: string | null;
}

export interface DriverCredentialImport {
  label: string;
  description: string;
  accept: string;
  parse_endpoint: string;
  exchange_endpoint: string | null;
  supports_auth_code_exchange: boolean;
  auth_tips?: string[];
}

export interface DriverOAuthFlow {
  label: string;
  description: string;
  authorize_url_template: string;
  default_redirect_uri: string;
  client_id_field: string;
  client_secret_field: string;
  target_field: string;
  exchange_endpoint: string;
  authorize_button_label: string;
  code_placeholder: string;
  auth_tips?: string[];
}

export interface ParseCredentialFileResponse {
  detected_format: string;
  project_id: string | null;
  auth_uri: string | null;
  token_uri: string | null;
  redirect_uri: string | null;
  auth_url: string | null;
  fields: Record<string, string>;
  missing_fields: string[];
  warnings: string[];
}

export interface ExchangeCredentialCodeResponse {
  refresh_token: string;
  fields: Record<string, string>;
  token_type: string | null;
  scope: string | null;
  expires_in: number | null;
}

export type ProxyProtocol = "http" | "https" | "socks5" | "socks5h";

export interface ProxySummary {
  id: string;
  name: string;
  protocol: ProxyProtocol;
  host: string;
  port: number;
  username: string | null;
  has_password: boolean;
  no_proxy: string | null;
  description: string | null;
  endpoint: string;
  updated_at_ms: number;
}

export interface ProxyListResponse {
  database_kind: DatabaseKind;
  proxies: ProxySummary[];
}

export interface PutProxyPayload {
  name: string;
  protocol: ProxyProtocol;
  host: string;
  port: number;
  username?: string | null;
  password?: string | null;
  keep_existing_password?: boolean;
  no_proxy?: string | null;
  description?: string | null;
}

export interface DriverSchemaDescriptor {
  kind: DriverKind;
  display_name: string;
  description: string;
  capabilities: DriverCapabilities;
  supports_proxy?: boolean;
  setup_guide?: DriverSetupGuide | null;
  credential_import?: DriverCredentialImport | null;
  oauth_flow?: DriverOAuthFlow | null;
  config_schema: JsonSchemaObject;
}

export interface DriverSchemasResponse {
  drivers: DriverSchemaDescriptor[];
}

export interface HealthResponse {
  status: string;
  version: string;
  mount_count: number;
  database_kind: DatabaseKind | null;
}

export interface AuthStatusResponse {
  auth_required: boolean;
  authenticated: boolean;
  auth_method: string | null;
}

/** What a mount's drive said of the credentials it is given (`vfs-semantics.md`, section 15). */
export type CredentialState = "valid" | "expiring" | "expired" | "unknown";

export interface CredentialStatus {
  state: CredentialState;
  /** Why the state is not `valid`, in the drive's words, when it said anything. */
  reason?: string;
  /** When the access token runs out, in milliseconds since the Unix epoch, when the drive said. */
  expires_at_ms?: number;
}

/** What the credentials of a mount came to, told on the metrics stream whenever it changes. */
export interface CredentialEvent {
  mount_path: string;
  /** Absent for a mount whose drive is given no credentials, and for one that is gone. */
  credential?: CredentialStatus;
}

export interface MountInfo {
  mount_path: string;
  driver_kind: DriverKind;
  driver_id: string;
  proxy_id?: string | null;
  capabilities: DriverCapabilities;
  /** Absent for a drive that is given no credentials. */
  credential?: CredentialStatus;
}

export interface EntryMeta {
  path: string;
  name: string;
  kind: EntryKind;
  size: number;
  etag: string | null;
  mime_type: string | null;
  modified_at_ms: number | null;
}

export interface ListEntriesResponse {
  path: string;
  entries: EntryMeta[];
}

export interface SecretSummary {
  key: string;
  description: string | null;
  updated_at_ms: number;
}

/** What became of a mount that takes a credential from the secret that was saved. */
export interface SecretMountUpdate {
  mount_path: string;
  /** Whether the mount now runs on the new value. */
  rebuilt: boolean;
  /** Why the mount was left as it was, or why the new value could not be checked first. */
  reason?: string;
}

export interface PutSecretResponse extends SecretSummary {
  /** Empty when no saved mount takes a credential from the secret. */
  mounts: SecretMountUpdate[];
}

export interface SecretListResponse {
  database_kind: DatabaseKind;
  secrets: SecretSummary[];
}

/** How the block read-ahead cache in front of the cloud drives is doing. */
export interface BlockCacheStats {
  enabled: boolean;
  /** Blocks handed out without a driver read of their own, read-ahead included. */
  hits: number;
  /** Blocks that made the cache read from the driver. */
  misses: number;
  bytes_served: number;
  bytes_read_from_driver: number;
  /** The part of those read ahead of the block that was asked for. */
  bytes_read_ahead: number;
  evicted_blocks: number;
  stored_blocks: number;
  stored_bytes: number;
  capacity_bytes: number;
  block_size: number;
  read_ahead_blocks: number;
  /** Times the cache failed and left the reading to the driver. */
  errors: number;
}

export interface MetricsSnapshot {
  timestamp_ms: number;
  active_mounts: number;
  cache_entry_count: number;
  /** Only there while the server runs with a cache directory. */
  block_cache?: BlockCacheStats;
  resources: ResourceUsage;
}

/** How, when and from what the gateway binary was built. */
export interface BuildInfo {
  /** The version in the workspace Cargo.toml. */
  version: string;
  /** The tag; else the tag, how many commits past it and the commit; else the version and the commit. Ends in `-dirty` when the tree had uncommitted changes. */
  display: string;
  commit: string | null;
  tag: string | null;
  commits_since_tag: number | null;
  dirty: boolean;
  /** RFC 3339, in UTC. */
  built_at: string;
  rustc: string;
  target: string;
}

/** The machine the gateway runs on. */
export interface HostInfo {
  os_name: string;
  os_version: string;
  kernel_version: string | null;
  arch: string;
  hostname: string | null;
  cpu: string;
  cpu_cores: number;
  memory_total_bytes: number;
}

/** What the gateway process and its host are using; processor figures in percent of one processor. */
export interface ResourceUsage {
  uptime_ms: number;
  memory_rss_bytes: number;
  cpu_percent: number;
  host_memory_used_bytes: number;
  host_memory_total_bytes: number;
  host_cpu_percent: number;
}

export interface ProcessInfo {
  pid: number;
  started_at_ms: number;
  memory_virtual_bytes: number;
  cpu_time_ms: number;
  resources: ResourceUsage;
}

export interface ServerStatus {
  build: BuildInfo;
  host: HostInfo;
  process: ProcessInfo;
}

export interface ApiError {
  code: string;
  message: string;
  trace_id: string | null;
}

export interface CreateMountPayload {
  mount_path: string;
  driver_id?: string | null;
  proxy_id?: string | null;
  config: Record<string, unknown> & { kind: DriverKind };
}

export interface MountConfigSnapshot {
  mount_path: string;
  driver_id: string;
  driver_kind: DriverKind;
  proxy_id?: string | null;
  config: Record<string, unknown>;
  redacted_secret_fields: string[];
}

export type LocalMountVia = "auto" | "fuse" | "webdav" | "smb" | "nfs";

export type LocalMountState = "unmounted" | "mounting" | "mounted" | "error";

export interface StartLocalMountRequest {
  target?: string | null;
  via?: LocalMountVia | null;
  read_only?: boolean;
  allow_other?: boolean;
}

export interface LocalMountStatus {
  supported: boolean;
  state: LocalMountState;
  default_target: string;
  target?: string | null;
  configured_via?: LocalMountVia | null;
  effective_via?: LocalMountVia | null;
  read_only: boolean;
  allow_other: boolean;
  supported_vias: LocalMountVia[];
  fuse_ready: boolean;
  fuse_summary?: string | null;
  fuse_hint?: string | null;
  mounted_at_ms?: number | null;
  last_error?: string | null;
}
