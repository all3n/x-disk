import { useCallback, useEffect, useMemo, useState } from "react";
import {
  BookOutlined,
  DeleteOutlined,
  DisconnectOutlined,
  EditOutlined,
  HddOutlined,
  KeyOutlined,
  PlusOutlined,
  ReloadOutlined,
} from "@ant-design/icons";
import {
  Alert,
  Button,
  Card,
  Checkbox,
  Collapse,
  Form,
  Input,
  Modal,
  Popconfirm,
  Select,
  Space,
  Table,
  Tag,
  Tooltip,
  Typography,
  message,
} from "antd";
import {
  ApiClientError,
  createMount,
  deleteMount,
  fetchDriverSchemas,
  fetchMountConfig,
  fetchProxies,
  fetchSecrets,
  startLocalMount,
  stopLocalMount,
  updateMount,
} from "../api/client";
import type {
  CredentialStatus,
  CredentialState,
  DriverCapabilities,
  DriverKind,
  DriverSchemaDescriptor,
  DriverSetupGuide,
  LocalMountStatus,
  LocalMountVia,
  MountInfo,
  ProxySummary,
  SecretSummary,
} from "../api/types";
import { CredentialImportBox } from "../components/CredentialImportBox";
import { SchemaDriverForm } from "../components/SchemaDriverForm";
import { formatTimestampMs } from "../utils/format";

interface MountsPageProps {
  mounts: MountInfo[];
  localMount: LocalMountStatus | null;
  onRefreshLocalMount: () => Promise<void>;
  onRefreshMounts: () => Promise<void>;
  /** The mount was saved again in place of credentials its drive had refused. */
  onAuthorizedAgain: (mountPath: string) => void;
}

const LOCAL_MOUNT_PREFS_KEY = "x-disk:local-mount-prefs";

interface LocalMountPrefs {
  target?: string;
  via?: LocalMountVia;
  read_only?: boolean;
  allow_other?: boolean;
}

const VIA_LABELS: Record<LocalMountVia, string> = {
  auto: "自动 (优先 FUSE，macOS 无驱动自动回退协议挂载)",
  fuse: "FUSE 内核驱动 (macFUSE / FUSE 3 / WinFsp)",
  webdav: "WebDAV 回环挂载 (macOS 原生)",
  smb: "SMB 回环挂载 (macOS Finder)",
  nfs: "NFSv3 回环挂载 (macOS 原生)",
};

function loadLocalMountPrefs(): LocalMountPrefs {
  try {
    const raw = window.localStorage.getItem(LOCAL_MOUNT_PREFS_KEY);
    if (!raw) {
      return {};
    }
    const parsed = JSON.parse(raw) as LocalMountPrefs;
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

function saveLocalMountPrefs(prefs: LocalMountPrefs): void {
  try {
    window.localStorage.setItem(LOCAL_MOUNT_PREFS_KEY, JSON.stringify(prefs));
  } catch {
    // Ignore storage errors in restricted environments.
  }
}

function HostLocalMountCard({
  status,
  onRefresh,
}: {
  status: LocalMountStatus | null;
  onRefresh: () => Promise<void>;
}) {
  const initialPrefs = useMemo(() => loadLocalMountPrefs(), []);
  const [target, setTarget] = useState<string>(
    initialPrefs.target ?? status?.default_target ?? "~/x-disk"
  );
  const [targetTouched, setTargetTouched] = useState<boolean>(
    Boolean(initialPrefs.target)
  );
  const [via, setVia] = useState<LocalMountVia>(initialPrefs.via ?? "auto");
  const [readOnly, setReadOnly] = useState<boolean>(
    initialPrefs.read_only ?? false
  );
  const [allowOther, setAllowOther] = useState<boolean>(
    initialPrefs.allow_other ?? false
  );
  const [busy, setBusy] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

  useEffect(() => {
    if (!targetTouched && status?.default_target) {
      setTarget(status.default_target);
    }
  }, [status?.default_target, targetTouched]);

  useEffect(() => {
    if (status?.supported_vias.length && !status.supported_vias.includes(via)) {
      setVia(status.supported_vias[0]);
    }
  }, [status?.supported_vias, via]);

  if (status && !status.supported) {
    return null;
  }

  const isMounted = status?.state === "mounted";
  const isMounting = status?.state === "mounting";
  const isLocked = isMounted || isMounting || busy;
  const availableVias =
    status?.supported_vias && status.supported_vias.length > 0
      ? status.supported_vias
      : (["auto", "fuse"] as LocalMountVia[]);
  const allowOtherBlocked =
    via === "webdav" || via === "smb" || via === "nfs";

  const handleMount = async () => {
    setBusy(true);
    setActionError(null);
    const trimmedTarget = target.trim();
    saveLocalMountPrefs({
      target: trimmedTarget || undefined,
      via,
      read_only: readOnly,
      allow_other: allowOtherBlocked ? false : allowOther,
    });
    try {
      const next = await startLocalMount({
        target: trimmedTarget || null,
        via,
        read_only: readOnly,
        allow_other: allowOtherBlocked ? false : allowOther,
      });
      message.success(`已挂载到宿主机目录 ${next.target ?? trimmedTarget}`);
      await onRefresh();
    } catch (err) {
      const msg =
        err instanceof ApiClientError
          ? err.message
          : err instanceof Error
            ? err.message
            : "本地目录挂载失败";
      setActionError(msg);
      message.error(msg);
      await onRefresh();
    } finally {
      setBusy(false);
    }
  };

  const handleUnmount = async () => {
    setBusy(true);
    setActionError(null);
    try {
      await stopLocalMount();
      message.success("已卸载宿主机本地目录");
      await onRefresh();
    } catch (err) {
      const msg =
        err instanceof ApiClientError
          ? err.message
          : err instanceof Error
            ? err.message
            : "卸载本地目录失败";
      setActionError(msg);
      message.error(msg);
    } finally {
      setBusy(false);
    }
  };

  const resetToDefaultTarget = () => {
    const fallback = status?.default_target || "~/x-disk";
    setTarget(fallback);
    setTargetTouched(false);
    const prefs = loadLocalMountPrefs();
    delete prefs.target;
    saveLocalMountPrefs(prefs);
  };

  return (
    <Card
      title={
        <Space>
          <HddOutlined />
          <span>宿主机本地目录挂载</span>
          {status?.state === "mounted" ? (
            <Tag color="success">已挂载</Tag>
          ) : status?.state === "mounting" ? (
            <Tag color="processing">挂载中</Tag>
          ) : status?.state === "error" ? (
            <Tag color="error">异常</Tag>
          ) : (
            <Tag>未挂载</Tag>
          )}
        </Space>
      }
      style={{ marginBlockEnd: 20 }}
      extra={
        <Button
          size="small"
          icon={<ReloadOutlined />}
          onClick={() => void onRefresh()}
          loading={busy}
        >
          刷新状态
        </Button>
      }
    >
      <Space direction="vertical" size="middle" style={{ width: "100%" }}>
        <Typography.Text type="secondary">
          将当前网关内的全部网盘命名空间直接挂载到运行 x-disk 服务端的宿主机目录（默认{" "}
          <Typography.Text code>{status?.default_target || "~/x-disk"}</Typography.Text>
          ）；控制台后续新增、编辑或移除网盘挂载源后无需重启本地挂载即可实时生效。
        </Typography.Text>

        {isMounted && status?.target && (
          <Alert
            type="success"
            showIcon
            message={
              <Space wrap>
                <span>本地目录已就绪：</span>
                <Typography.Text copyable className="xd-mono">
                  {status.target}
                </Typography.Text>
                {status.effective_via && (
                  <Tag color="cyan">{status.effective_via.toUpperCase()}</Tag>
                )}
                {status.read_only && <Tag color="orange">只读</Tag>}
                {status.mounted_at_ms && (
                  <Typography.Text type="secondary">
                    挂载于 {formatTimestampMs(status.mounted_at_ms)}
                  </Typography.Text>
                )}
              </Space>
            }
          />
        )}

        {(actionError || status?.last_error) && (
          <Alert
            type="error"
            showIcon
            message={actionError ?? status?.last_error}
          />
        )}

        {status && !status.fuse_ready && (
          <Alert
            type="info"
            showIcon
            message={status.fuse_summary ?? "当前宿主机未检测到可用的 FUSE 内核驱动"}
            description={status.fuse_hint ?? undefined}
          />
        )}

        <Space wrap align="center" size="middle" style={{ width: "100%" }}>
          <Space.Compact style={{ minWidth: 320, maxWidth: 480, width: "100%" }}>
            <Input
              aria-label="本地挂载目录"
              value={target}
              disabled={isLocked}
              placeholder={status?.default_target || "~/x-disk"}
              onChange={(e) => {
                setTarget(e.target.value);
                setTargetTouched(true);
              }}
            />
            <Button disabled={isLocked} onClick={resetToDefaultTarget}>
              默认目录
            </Button>
          </Space.Compact>

          <Select<LocalMountVia>
            aria-label="本地挂载方式"
            value={via}
            disabled={isLocked}
            style={{ minWidth: 280 }}
            onChange={(nextVia) => {
              setVia(nextVia);
              if (
                nextVia === "webdav" ||
                nextVia === "smb" ||
                nextVia === "nfs"
              ) {
                setAllowOther(false);
              }
            }}
            options={availableVias.map((item) => ({
              value: item,
              label: VIA_LABELS[item] ?? item,
            }))}
          />

          <Checkbox
            checked={readOnly}
            disabled={isLocked}
            onChange={(e) => setReadOnly(e.target.checked)}
          >
            只读挂载
          </Checkbox>

          <Tooltip
            title={
              allowOtherBlocked
                ? "仅 FUSE 挂载支持 allow_other"
                : "允许宿主机其他用户访问此 FUSE 挂载点"
            }
          >
            <Checkbox
              checked={allowOtherBlocked ? false : allowOther}
              disabled={isLocked || allowOtherBlocked}
              onChange={(e) => setAllowOther(e.target.checked)}
            >
              allow_other
            </Checkbox>
          </Tooltip>

          {isMounted || isMounting ? (
            <Button
              danger
              type="primary"
              icon={<DisconnectOutlined />}
              loading={busy}
              onClick={() => void handleUnmount()}
            >
              卸载本地目录
            </Button>
          ) : (
            <Button
              type="primary"
              icon={<HddOutlined />}
              loading={busy}
              onClick={() => void handleMount()}
            >
              挂载到宿主机
            </Button>
          )}
        </Space>
      </Space>
    </Card>
  );
}

interface MountFormValues {
  mount_path: string;
  driver_id?: string;
  proxy_id?: string;
  kind: DriverKind;
  config?: Record<string, unknown>;
}

function CapabilityTags({ caps }: { caps: DriverCapabilities }) {
  return (
    <Space wrap size={4}>
      {caps.supports_write && <Tag color="green">可写</Tag>}
      {caps.supports_range_read && <Tag color="cyan">Range 读</Tag>}
      {caps.supports_direct_link && <Tag color="purple">302 直链</Tag>}
      {caps.case_insensitive && <Tag color="orange">忽略大小写</Tag>}
    </Space>
  );
}

const CREDENTIAL_WORDS: Record<CredentialState, { label: string; color: string }> = {
  valid: { label: "有效", color: "green" },
  expiring: { label: "即将到期", color: "warning" },
  expired: { label: "已失效", color: "error" },
  unknown: { label: "未确认", color: "default" },
};

// What the drive said of a mount's credentials; what it said exactly is in the tooltip.
function CredentialTag({ status }: { status?: CredentialStatus }) {
  if (!status) {
    return <Typography.Text type="secondary">—</Typography.Text>;
  }
  const word = CREDENTIAL_WORDS[status.state];
  const detail = [
    status.reason,
    status.expires_at_ms ? `访问令牌到期：${formatTimestampMs(status.expires_at_ms)}` : null,
  ].filter(Boolean);
  return (
    <Tooltip title={detail.length > 0 ? detail.join("；") : undefined}>
      <Tag color={word.color}>{word.label}</Tag>
    </Tooltip>
  );
}

function SetupGuidePanel({ guide }: { guide: DriverSetupGuide }) {
  return (
    <Space direction="vertical" size={8} style={{ inlineSize: "100%" }}>
      <Typography.Text>{guide.summary}</Typography.Text>
      <ol style={{ margin: 0, paddingInlineStart: 20 }}>
        {guide.steps.map((step, idx) => (
          <li key={idx} style={{ marginBlockEnd: 4 }}>
            <Typography.Text>{step}</Typography.Text>
          </li>
        ))}
      </ol>
      {guide.doc_url && (
        <Typography.Link
          href={guide.doc_url}
          target="_blank"
          rel="noopener noreferrer"
        >
          查看官方参考文档
        </Typography.Link>
      )}
      {guide.warning && (
        <Alert type="warning" showIcon message={guide.warning} />
      )}
    </Space>
  );
}

export function MountsPage({
  mounts,
  localMount,
  onRefreshLocalMount,
  onRefreshMounts,
  onAuthorizedAgain,
}: MountsPageProps) {
  const [schemas, setSchemas] = useState<DriverSchemaDescriptor[]>([]);
  const [secrets, setSecrets] = useState<SecretSummary[]>([]);
  const [proxies, setProxies] = useState<ProxySummary[]>([]);
  const [modalOpen, setModalOpen] = useState(false);
  const [editingMountPath, setEditingMountPath] = useState<string | null>(null);
  const [preservedSecretFields, setPreservedSecretFields] = useState<string[]>([]);
  const [loadingEditPath, setLoadingEditPath] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [schemaError, setSchemaError] = useState<string | null>(null);
  const [selectedKind, setSelectedKind] = useState<DriverKind>("s3");
  const [form] = Form.useForm<MountFormValues>();

  const loadSchemas = useCallback(async () => {
    setSchemaError(null);
    try {
      const res = await fetchDriverSchemas();
      setSchemas(res.drivers);
      if (res.drivers.length > 0) {
        const preferred =
          res.drivers.find((d) => d.kind === "s3")?.kind ?? res.drivers[0].kind;
        setSelectedKind(preferred);
      }
    } catch (err) {
      setSchemaError(err instanceof Error ? err.message : "加载驱动 Schema 失败");
    }
  }, []);

  const loadSecretsForPicker = useCallback(async () => {
    try {
      const res = await fetchSecrets();
      setSecrets(res.secrets);
    } catch {
      // Secret store may be disabled or unauthenticated; picker simply stays empty.
      setSecrets([]);
    }
  }, []);

  const loadProxiesForPicker = useCallback(async () => {
    try {
      const res = await fetchProxies();
      setProxies(res.proxies);
    } catch {
      setProxies([]);
    }
  }, []);

  useEffect(() => {
    void loadSchemas();
  }, [loadSchemas]);

  const activeSchema = useMemo(
    () => schemas.find((d) => d.kind === selectedKind) ?? null,
    [schemas, selectedKind]
  );

  const reusableMount = useMemo(
    () =>
      editingMountPath
        ? null
        : (mounts.find((m) => m.driver_kind === selectedKind) ?? null),
    [editingMountPath, mounts, selectedKind]
  );

  const openCreateModal = (kindOverride?: DriverKind) => {
    const targetKind = kindOverride ?? selectedKind;
    setEditingMountPath(null);
    setPreservedSecretFields([]);
    setSelectedKind(targetKind);
    form.resetFields();
    form.setFieldsValue({
      kind: targetKind,
      mount_path: kindOverride ? `/${kindOverride}` : "/cloud",
      config: {},
    });
    void loadSecretsForPicker();
    void loadProxiesForPicker();
    setModalOpen(true);
  };

  const openEditModal = async (mountPath: string) => {
    setLoadingEditPath(mountPath);
    try {
      const snapshot = await fetchMountConfig(mountPath);
      const { kind: _ignoredKind, ...restConfig } = snapshot.config;
      const prefillConfig: Record<string, string | number | boolean | undefined> = {};
      for (const [k, v] of Object.entries(restConfig)) {
        if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
          prefillConfig[k] = v;
        }
      }
      setEditingMountPath(snapshot.mount_path);
      setSelectedKind(snapshot.driver_kind);
      setPreservedSecretFields(snapshot.redacted_secret_fields);
      form.resetFields();
      form.setFieldsValue({
        mount_path: snapshot.mount_path,
        driver_id: snapshot.driver_id,
        kind: snapshot.driver_kind,
        proxy_id: snapshot.proxy_id ?? undefined,
        config: prefillConfig,
      });
      void loadSecretsForPicker();
      void loadProxiesForPicker();
      setModalOpen(true);
    } catch (err) {
      if (err instanceof ApiClientError && err.status === 401) {
        message.error("控制面未登录（HTTP 401）：请先点击右上角「登录控制面」");
      } else {
        const msg = err instanceof ApiClientError ? err.message : String(err);
        message.error(`加载已有配置失败: ${msg}`);
      }
    } finally {
      setLoadingEditPath(null);
    }
  };

  const handleKindChange = (kind: DriverKind) => {
    setSelectedKind(kind);
    setPreservedSecretFields([]);
    form.setFieldValue("config", {});
    const nextSchema = schemas.find((d) => d.kind === kind);
    if (!nextSchema?.supports_proxy) {
      form.setFieldValue("proxy_id", undefined);
    }
  };

  const handleSubmit = async () => {
    try {
      const values = await form.validateFields();
      setSubmitting(true);
      const configPayload: Record<string, unknown> & { kind: DriverKind } = {
        ...(values.config ?? {}),
        kind: values.kind,
      };
      if (editingMountPath) {
        for (const secretField of preservedSecretFields) {
          if (configPayload[secretField] === undefined || configPayload[secretField] === null) {
            configPayload[secretField] = "";
          }
        }
      }
      const payload = {
        mount_path: values.mount_path.trim(),
        driver_id: values.driver_id?.trim() ? values.driver_id.trim() : null,
        proxy_id: values.proxy_id?.trim() ? values.proxy_id.trim() : null,
        config: configPayload,
      };

      if (editingMountPath) {
        await updateMount(payload);
        message.success(`已更新并热重载挂载 ${values.mount_path}`);
        if (editingRefused) {
          onAuthorizedAgain(values.mount_path);
        }
      } else {
        await createMount(payload);
        message.success(`已挂载 ${values.mount_path}`);
      }
      setModalOpen(false);
      await onRefreshMounts();
    } catch (err) {
      if (err && typeof err === "object" && "errorFields" in err) {
        return;
      }
      const msg = err instanceof ApiClientError ? err.message : String(err);
      message.error(msg);
    } finally {
      setSubmitting(false);
    }
  };

  // Mounts whose drive refused its credentials: they answer 502 until authorized again.
  const refusedMounts = mounts.filter((mount) => mount.credential?.state === "expired");
  const editingRefused = Boolean(
    editingMountPath &&
      refusedMounts.some((mount) => mount.mount_path === editingMountPath)
  );

  const handleUnmount = async (mountPath: string) => {
    try {
      await deleteMount(mountPath);
      message.success(`已卸载 ${mountPath}`);
      await onRefreshMounts();
    } catch (err) {
      message.error(err instanceof ApiClientError ? err.message : "卸载失败");
    }
  };

  return (
    <section aria-label="存储挂载管理">
      <HostLocalMountCard
        status={localMount}
        onRefresh={onRefreshLocalMount}
      />
      <Card
        title="挂载源路由表 (Mount Router)"
        style={{ marginBlockEnd: 20 }}
        extra={
          <Space>
            <Button icon={<ReloadOutlined />} onClick={() => void onRefreshMounts()}>
              刷新
            </Button>
            <Button
              type="primary"
              icon={<PlusOutlined />}
              onClick={() => openCreateModal()}
              disabled={schemas.length === 0}
            >
              新增挂载
            </Button>
          </Space>
        }
      >
        {schemaError && (
          <Alert
            type="error"
            showIcon
            message={schemaError}
            style={{ marginBlockEnd: 16 }}
          />
        )}

        {refusedMounts.length > 0 && (
          <Alert
            type="error"
            showIcon
            style={{ marginBlockEnd: 16 }}
            message="网盘拒绝了这些挂载的凭据：访问它们只会得到 502，要重新授权"
            description={
              <ul style={{ margin: 0, paddingInlineStart: 20 }}>
                {refusedMounts.map((mount) => (
                  <li key={mount.mount_path}>
                    <Typography.Text className="xd-mono">{mount.mount_path}</Typography.Text>
                    {mount.credential?.reason ? `：${mount.credential.reason}` : ""}
                  </li>
                ))}
              </ul>
            }
          />
        )}

        <Table<MountInfo>
          rowKey="mount_path"
          dataSource={mounts}
          pagination={false}
          columns={[
            {
              title: "挂载路径",
              dataIndex: "mount_path",
              // The path stays on one line: a column of paths broken in the middle reads as
              // other paths.
              render: (p: string) => (
                <Typography.Text className="xd-mono" style={{ whiteSpace: "nowrap" }}>
                  {p}
                </Typography.Text>
              ),
            },
            {
              title: "驱动类型",
              dataIndex: "driver_kind",
              width: 120,
              render: (k: DriverKind) => <Tag color="blue">{k}</Tag>,
            },
            {
              title: "驱动实例 ID",
              dataIndex: "driver_id",
              render: (id: string) => (
                <Typography.Text className="xd-mono">{id}</Typography.Text>
              ),
            },
            {
              title: "网络代理",
              dataIndex: "proxy_id",
              width: 140,
              render: (proxyId?: string | null) =>
                proxyId ? (
                  <Tag color="purple" className="xd-mono">
                    {proxyId}
                  </Tag>
                ) : (
                  <Tag>直连</Tag>
                ),
            },
            {
              title: "能力矩阵",
              dataIndex: "capabilities",
              render: (caps: MountInfo["capabilities"]) => (
                <CapabilityTags caps={caps} />
              ),
            },
            {
              title: "凭据",
              dataIndex: "credential",
              width: 110,
              render: (credential?: CredentialStatus) => <CredentialTag status={credential} />,
            },
            {
              title: "操作",
              key: "actions",
              width: 300,
              render: (_, record) => (
                <Space size="small">
                  {record.credential?.state === "expired" && (
                    <Button
                      size="small"
                      type="primary"
                      ghost
                      icon={<KeyOutlined />}
                      loading={loadingEditPath === record.mount_path}
                      onClick={() => void openEditModal(record.mount_path)}
                    >
                      重新授权
                    </Button>
                  )}
                  <Button
                    size="small"
                    icon={<EditOutlined />}
                    loading={loadingEditPath === record.mount_path}
                    onClick={() => void openEditModal(record.mount_path)}
                  >
                    编辑配置
                  </Button>
                  <Popconfirm
                    title={`确认卸载 ${record.mount_path}？（将同步从服务端持久化配置移除）`}
                    onConfirm={() => void handleUnmount(record.mount_path)}
                  >
                    <Button size="small" danger icon={<DeleteOutlined />}>
                      卸载
                    </Button>
                  </Popconfirm>
                </Space>
              ),
            },
          ]}
        />
      </Card>

      {schemas.length > 0 && (
        <Card
          title={
            <Space>
              <BookOutlined style={{ color: "#0F766E" }} />
              <span>驱动接入指引与参数说明</span>
            </Space>
          }
        >
          <Typography.Paragraph type="secondary" style={{ marginBlockEnd: 12 }}>
            所有接入步骤均由后端契约（<code className="xd-mono">GET /api/v1/drivers/schemas</code>
            ）实时下发，涵盖百度网盘、夸克网盘、Cloudflare R2/S3、Google Drive 与本地目录。
          </Typography.Paragraph>
          <Collapse
            items={schemas.map((schema) => ({
              key: schema.kind,
              label: (
                <Space wrap>
                  <Typography.Text strong>{schema.display_name}</Typography.Text>
                  <Tag color="blue">{schema.kind}</Tag>
                  <CapabilityTags caps={schema.capabilities} />
                </Space>
              ),
              extra: (
                <Button
                  size="small"
                  type="link"
                  onClick={(e) => {
                    e.stopPropagation();
                    openCreateModal(schema.kind);
                  }}
                >
                  使用此驱动挂载
                </Button>
              ),
              children: schema.setup_guide ? (
                <SetupGuidePanel guide={schema.setup_guide} />
              ) : (
                <Typography.Text type="secondary">
                  {schema.description}
                </Typography.Text>
              ),
            }))}
          />
        </Card>
      )}

      <Modal
        title={
          editingMountPath
            ? `重新配置挂载: ${editingMountPath} (自动填充已有配置)`
            : "新增存储挂载 (Schema 动态表单)"
        }
        open={modalOpen}
        confirmLoading={submitting}
        okText={editingMountPath ? "保存并重载挂载" : "确认挂载"}
        width={640}
        onOk={() => void handleSubmit()}
        onCancel={() => setModalOpen(false)}
      >
        <Form form={form} layout="vertical">
          {editingRefused && (
            <Alert
              type="error"
              showIcon
              style={{ marginBlockEnd: 14 }}
              message="网盘拒绝了当前凭据，重新授权后这个挂载才会恢复"
              description={
                <>
                  {mounts
                    .find((mount) => mount.mount_path === editingMountPath)
                    ?.credential?.reason && (
                    <>
                      网盘的话：
                      <Typography.Text type="danger">
                        {mounts.find((mount) => mount.mount_path === editingMountPath)?.credential
                          ?.reason}
                      </Typography.Text>
                      。
                    </>
                  )}
                  重新完成授权，或者把被拒绝的凭据填成新的（留空的保密字段保持不变），保存后挂载以新凭据重建。
                </>
              }
            />
          )}

          {reusableMount && (
            <Alert
              type="info"
              showIcon
              style={{ marginBlockEnd: 14 }}
              message={`检测到已存在 ${reusableMount.driver_kind} 挂载（${reusableMount.mount_path}）`}
              action={
                <Button
                  size="small"
                  type="primary"
                  ghost
                  loading={loadingEditPath === reusableMount.mount_path}
                  onClick={() => void openEditModal(reusableMount.mount_path)}
                >
                  重新配置 {reusableMount.mount_path}（自动填充已有配置）
                </Button>
              }
            />
          )}

          <Form.Item
            name="mount_path"
            label="虚拟挂载路径"
            rules={[
              { required: true, message: "请输入挂载路径，例如 /r2" },
              { pattern: /^\/.+/, message: "必须以 / 开头且不能为根路径 /" },
            ]}
          >
            <Input placeholder="/r2" disabled={Boolean(editingMountPath)} />
          </Form.Item>

          <Form.Item name="driver_id" label="驱动实例 ID（可选）">
            <Input placeholder="留空则由服务端自动生成" />
          </Form.Item>

          <Form.Item
            name="kind"
            label="存储驱动类型"
            rules={[{ required: true }]}
          >
            <Select
              onChange={handleKindChange}
              options={schemas.map((s) => ({
                label: `${s.display_name} (${s.kind})`,
                value: s.kind,
              }))}
            />
          </Form.Item>

          {activeSchema && (
            <>
              {activeSchema.supports_proxy && (
                <Form.Item
                  name="proxy_id"
                  label="网络代理（可选，留空直连）"
                  extra="可在「代理配置」页预先新增 HTTP / HTTPS / SOCKS5 / SOCKS5h 代理，仅对该存储源生效。"
                >
                  <Select
                    allowClear
                    placeholder="直连（不使用代理）"
                    options={proxies.map((p) => ({
                      label: `${p.name} (${p.id}) — ${p.endpoint}`,
                      value: p.id,
                    }))}
                  />
                </Form.Item>
              )}
              <Alert
                type="info"
                showIcon
                message={activeSchema.description}
                style={{ marginBlockEnd: 12 }}
              />
              {activeSchema.setup_guide && (
                <Collapse
                  key={`guide-${editingMountPath ?? "new"}`}
                  size="small"
                  defaultActiveKey={editingMountPath ? [] : ["guide"]}
                  style={{ marginBlockEnd: 16 }}
                  items={[
                    {
                      key: "guide",
                      label: "配置引导（获取鉴权参数与最佳实践）",
                      children: (
                        <SetupGuidePanel guide={activeSchema.setup_guide} />
                      ),
                    },
                  ]}
                />
              )}
              {activeSchema.credential_import && (
                <CredentialImportBox
                  key={`${activeSchema.kind}-${String(modalOpen)}`}
                  spec={activeSchema.credential_import}
                  form={form}
                  driverKey={activeSchema.kind}
                />
              )}
              <SchemaDriverForm
                schema={activeSchema.config_schema}
                form={form}
                secrets={secrets}
                preservedSecretFields={preservedSecretFields}
                oauthFlow={activeSchema.oauth_flow}
                driverKey={activeSchema.kind}
              />
            </>
          )}
        </Form>
      </Modal>
    </section>
  );
}
