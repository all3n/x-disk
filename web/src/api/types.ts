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
}

export interface JsonSchemaProperty {
  type?: string | string[];
  format?: string;
  default?: unknown;
  description?: string;
  $ref?: string;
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

export interface MountInfo {
  mount_path: string;
  driver_kind: DriverKind;
  driver_id: string;
  proxy_id?: string | null;
  capabilities: DriverCapabilities;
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
