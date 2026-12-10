import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import {
  CloudServerOutlined,
  DashboardOutlined,
  FolderOpenOutlined,
  GlobalOutlined,
  HddOutlined,
  KeyOutlined,
  LockOutlined,
  PieChartOutlined,
  WarningOutlined,
} from "@ant-design/icons";
import {
  Badge,
  Button,
  Card,
  ConfigProvider,
  Input,
  Modal,
  Space,
  Spin,
  Tag,
  Typography,
  message,
} from "antd";
import zhCN from "antd/locale/zh_CN";
import {
  fetchAuthStatus,
  fetchHealth,
  fetchLocalMount,
  fetchMounts,
  fetchSystemStatus,
  loginWithToken,
  logoutSession,
  subscribeMetrics,
} from "./api/client";
import type {
  AuthStatusResponse,
  CredentialEvent,
  CredentialState,
  HealthResponse,
  LocalMountStatus,
  MetricsSnapshot,
  MountInfo,
  ServerStatus,
} from "./api/types";
import type { TelemetryPoint } from "./components/MetricsChart";
import { splitDirtyVersion } from "./utils/format";
import { FilesPage } from "./pages/FilesPage";
import { MountsPage } from "./pages/MountsPage";
import { ProxiesPage } from "./pages/ProxiesPage";
import { SecretsPage } from "./pages/SecretsPage";

// The chart bundles (AntV G2/S2) are only needed on these two pages: load them on demand so
// the file browser does not pay for them on first paint.
const OverviewPage = lazy(() =>
  import("./pages/OverviewPage").then((module) => ({ default: module.OverviewPage }))
);
const AnalyticsPage = lazy(() =>
  import("./pages/AnalyticsPage").then((module) => ({ default: module.AnalyticsPage }))
);

type TabKey = "overview" | "files" | "mounts" | "proxies" | "secrets" | "analytics";

const NAV_ITEMS: Array<{ key: TabKey; label: string; icon: JSX.Element }> = [
  { key: "overview", label: "总览监控", icon: <DashboardOutlined /> },
  { key: "files", label: "文件浏览", icon: <FolderOpenOutlined /> },
  { key: "mounts", label: "挂载管理", icon: <CloudServerOutlined /> },
  { key: "proxies", label: "代理配置", icon: <GlobalOutlined /> },
  { key: "secrets", label: "加密密钥", icon: <KeyOutlined /> },
  { key: "analytics", label: "空间透视", icon: <PieChartOutlined /> },
];

const MAX_TELEMETRY_SAMPLES = 24;

export function App() {
  const [activeTab, setActiveTab] = useState<TabKey>("overview");
  const [health, setHealth] = useState<HealthResponse | null>(null);
  const [mounts, setMounts] = useState<MountInfo[]>([]);
  const [latestMetric, setLatestMetric] = useState<MetricsSnapshot | null>(null);
  const [telemetryPoints, setTelemetryPoints] = useState<TelemetryPoint[]>([]);
  const [resourcePoints, setResourcePoints] = useState<TelemetryPoint[]>([]);
  const [sseConnected, setSseConnected] = useState(false);
  // What each mount's drive last said of its credentials, so that a refusal is told once, and
  // the mounts saved again with new credentials, to tell how the drive took them.
  const toldCredentials = useRef(new Map<string, CredentialState | undefined>());
  const waitingForTheDrive = useRef(new Set<string>());
  // The build the gateway runs, for the version at the bottom of the sidebar.
  const [systemStatus, setSystemStatus] = useState<ServerStatus | null>(null);

  const [tokenModalOpen, setTokenModalOpen] = useState(false);
  const [tokenDraft, setTokenDraft] = useState("");
  const [authStatus, setAuthStatus] = useState<AuthStatusResponse | null>(null);
  const [authChecked, setAuthChecked] = useState(false);
  const [authSubmitting, setAuthSubmitting] = useState(false);
  const [authRevision, setAuthRevision] = useState(0);
  // FilesPage keeps its directory position and listing cache once opened.
  const [filesVisited, setFilesVisited] = useState(false);
  const [localMount, setLocalMount] = useState<LocalMountStatus | null>(null);

  const refreshAuth = useCallback(async () => {
    try {
      const st = await fetchAuthStatus();
      setAuthStatus(st);
      // Nothing protected loads until a session exists, so ask for the token right away.
      if (st.auth_required && !st.authenticated) {
        setTokenModalOpen(true);
      }
    } catch {
      setAuthStatus(null);
    } finally {
      setAuthChecked(true);
    }
  }, []);

  const refreshLocalMount = useCallback(async () => {
    try {
      const lm = await fetchLocalMount();
      setLocalMount(lm);
    } catch {
      // Ignore transient auth/offline errors; handled by global status.
    }
  }, []);

  const refreshGlobal = useCallback(async () => {
    try {
      const [h, m, s, lm] = await Promise.all([
        fetchHealth(),
        fetchMounts(),
        fetchSystemStatus(),
        fetchLocalMount().catch(() => null),
      ]);
      setHealth(h);
      setMounts(m);
      setSystemStatus(s);
      if (lm) {
        setLocalMount(lm);
      }
    } catch {
      setHealth(null);
    }
  }, []);

  useEffect(() => {
    void refreshGlobal();
    void refreshAuth();
  }, [refreshGlobal, refreshAuth]);

  useEffect(() => {
    if (localMount?.state !== "mounted" && localMount?.state !== "mounting") {
      return;
    }
    const timer = window.setInterval(() => {
      void refreshLocalMount();
    }, 5000);
    return () => window.clearInterval(timer);
  }, [localMount?.state, refreshLocalMount]);

  // A mount's drive said something of its credentials: it is shown on the mount, a refusal
  // the stream has not told before is said out loud, and a mount that was authorized again is
  // told either way. What the stream tells when it opens is the state of things, not news.
  const tellCredentials = useCallback((event: CredentialEvent, news: boolean) => {
    const was = toldCredentials.current.get(event.mount_path);
    toldCredentials.current.set(event.mount_path, event.credential?.state);
    setMounts((prev) =>
      prev.map((mount) =>
        mount.mount_path === event.mount_path ? { ...mount, credential: event.credential } : mount
      )
    );
    const said = event.credential?.reason ? `（${event.credential.reason}）` : "";
    if (event.credential?.state === "expired" && was !== "expired") {
      if (waitingForTheDrive.current.delete(event.mount_path)) {
        message.error(`${event.mount_path}：网盘仍然拒绝新的凭据${said}`);
      } else if (news) {
        message.error(`${event.mount_path} 的凭据已失效${said}，请在「挂载管理」里重新授权`);
      }
    } else if (
      event.credential?.state === "valid" &&
      waitingForTheDrive.current.delete(event.mount_path)
    ) {
      message.success(`${event.mount_path}：网盘接受了新的凭据`);
    }
  }, []);

  // The mount was saved again with new credentials: how the drive takes them is told once it
  // says.
  const authorizedAgain = useCallback((mountPath: string) => {
    waitingForTheDrive.current.add(mountPath);
  }, []);

  // Re-subscribed whenever the session changes: an unauthenticated stream is refused with 401.
  useEffect(() => {
    // The stream tells of every mount before its first snapshot; that is not news.
    let opened = false;
    const unsubscribe = subscribeMetrics(
      (snap) => {
        opened = true;
        setSseConnected(true);
        setLatestMetric(snap);
        const label = new Date(snap.timestamp_ms).toLocaleTimeString("zh-CN", {
          hour12: false,
        });
        setTelemetryPoints((prev) => {
          const next = [
            ...prev,
            { time: label, metric: "VFS 缓存条目", value: snap.cache_entry_count },
            { time: label, metric: "活跃挂载数", value: snap.active_mounts },
          ];
          return next.slice(-MAX_TELEMETRY_SAMPLES * 2);
        });
        setResourcePoints((prev) =>
          [
            ...prev,
            { time: label, metric: "进程内存 (MB)", value: snap.resources.memory_rss_bytes / 1048576 },
            { time: label, metric: "进程 CPU (%)", value: snap.resources.cpu_percent },
          ].slice(-MAX_TELEMETRY_SAMPLES * 2)
        );
      },
      () => {
        setSseConnected(false);
      },
      (event) => tellCredentials(event, opened)
    );
    return unsubscribe;
  }, [authRevision, tellCredentials]);

  const handleLogin = async () => {
    const trimmed = tokenDraft.trim();
    if (!trimmed) {
      message.warning("请输入服务端 X_DISK_API_TOKEN");
      return;
    }
    setAuthSubmitting(true);
    try {
      const next = await loginWithToken(trimmed);
      setAuthStatus(next);
      setTokenDraft("");
      setTokenModalOpen(false);
      setAuthRevision((r) => r + 1);
      message.success("登录成功，已建立 30 天 HttpOnly 会话（刷新或重开页面无需重新填写）");
      await refreshGlobal();
    } catch (err) {
      const msg = err instanceof Error ? err.message : "登录失败，请检查 Token";
      message.error(msg);
    } finally {
      setAuthSubmitting(false);
    }
  };

  const handleLogout = async () => {
    setAuthSubmitting(true);
    try {
      const next = await logoutSession();
      setAuthStatus(next);
      setLocalMount(null);
      setTokenDraft("");
      setTokenModalOpen(false);
      setAuthRevision((r) => r + 1);
      message.info("已退出控制面登录");
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      message.error(msg);
    } finally {
      setAuthSubmitting(false);
    }
  };

  // While the gateway requires a login, protected pages are not rendered at all: they would
  // only produce a wall of 401 errors behind the login dialog.
  const needsLogin =
    authStatus?.auth_required === true && authStatus.authenticated === false;

  // The tag when the build is on one, else what the build made of the tag, the commit and the
  // version; until the gateway said which, the version the health check carries.
  const build = systemStatus?.build ?? null;
  // Mounts whose drive refused its credentials: nothing can be asked of them until they are
  // authorized again.
  const refusedMounts = mounts.filter((mount) => mount.credential?.state === "expired");
  const { version, dirty } = splitDirtyVersion(build?.display ?? health?.version ?? "");
  const versionDetails = build
    ? [
        build.commit ? `提交 ${build.commit}` : null,
        build.tag ? `标签 ${build.tag}` : "尚无标签",
        `构建于 ${build.built_at}`,
        build.rustc,
        build.target,
      ]
        .filter(Boolean)
        .join("\n")
    : undefined;

  return (
    <ConfigProvider
      locale={zhCN}
      theme={{
        token: {
          colorPrimary: "#0F766E",
          borderRadius: 6,
        },
      }}
    >
      <div className="xd-shell">
        <aside className="xd-sidebar">
          <div className="xd-brand">
            <h1 className="xd-brand-title">x-disk</h1>
            <div className="xd-brand-sub">多云统一存储网关</div>
          </div>

          <nav className="xd-nav" aria-label="主导航">
            {NAV_ITEMS.map((item) => (
              <button
                key={item.key}
                type="button"
                className="xd-nav-btn"
                aria-current={activeTab === item.key ? "page" : undefined}
                onClick={() => {
                  setActiveTab(item.key);
                  if (item.key === "files") {
                    setFilesVisited(true);
                  }
                }}
              >
                {item.icon}
                <span>{item.label}</span>
              </button>
            ))}
          </nav>

          <div className="xd-sidebar-foot">
            <Space size={4}>
              <Typography.Text className="xd-mono xd-version" type="secondary" title={versionDetails}>
                {version || "x-disk"}
              </Typography.Text>
              {dirty && (
                <Tag color="warning" style={{ marginInlineEnd: 0 }}>
                  dirty
                </Tag>
              )}
            </Space>
          </div>
        </aside>

        <header className="xd-header">
          <Space wrap>
            <Badge
              status={health?.status === "ok" ? "success" : "error"}
              text={
                <Typography.Text strong>
                  {health?.status === "ok" ? "Gateway 在线" : "等待连接"}
                </Typography.Text>
              }
            />
            {health?.database_kind && (
              <Tag color="cyan">DB: {health.database_kind}</Tag>
            )}
            <Tag color="blue">挂载: {mounts.length}</Tag>
            {localMount?.supported && (
              <Tag
                color={
                  localMount.state === "mounted"
                    ? "success"
                    : localMount.state === "error"
                      ? "error"
                      : "default"
                }
                icon={<HddOutlined />}
                style={{ cursor: "pointer" }}
                title={
                  localMount.state === "mounted" && localMount.target
                    ? `宿主机已挂载: ${localMount.target} (${localMount.effective_via ?? localMount.configured_via ?? "auto"})`
                    : `点击前往配置宿主机本地目录挂载 (默认 ${localMount.default_target || "~/x-disk"})`
                }
                onClick={() => setActiveTab("mounts")}
              >
                {localMount.state === "mounted"
                  ? `本地: ${localMount.target ?? "~/x-disk"}`
                  : localMount.state === "mounting"
                    ? "本地挂载中..."
                    : "本地未挂载"}
              </Tag>
            )}
            {refusedMounts.length > 0 && (
              <Button
                size="small"
                danger
                icon={<WarningOutlined />}
                onClick={() => setActiveTab("mounts")}
              >
                凭据失效: {refusedMounts.length}
              </Button>
            )}
          </Space>

          <Space>
            {authStatus && !authStatus.auth_required ? (
              <Tag>免鉴权模式</Tag>
            ) : (
              <Button
                size="small"
                icon={<LockOutlined />}
                type={authStatus?.authenticated ? "default" : "primary"}
                ghost={!authStatus?.authenticated}
                onClick={() => {
                  setTokenDraft("");
                  setTokenModalOpen(true);
                }}
              >
                {authStatus?.authenticated ? "已登录（会话有效）" : "登录控制面"}
              </Button>
            )}
            <Button
              size="small"
              href="/api/v1/openapi.json"
              target="_blank"
              rel="noopener noreferrer"
            >
              OpenAPI
            </Button>
          </Space>
        </header>

        <main className="xd-main">
          {!authChecked && <Spin />}
          {authChecked && needsLogin && (
            <Card className="xd-login-gate">
              <Space direction="vertical" size={16}>
                <Typography.Title level={4} style={{ margin: 0 }}>
                  此控制台已启用访问控制
                </Typography.Title>
                <Typography.Text type="secondary">
                  文件浏览、挂载与密钥管理均需登录。请输入服务端{" "}
                  <code className="xd-mono">X_DISK_API_TOKEN</code> 建立会话；WebDAV
                  客户端请使用同一 Token 作为密码。
                </Typography.Text>
                <Button
                  type="primary"
                  icon={<LockOutlined />}
                  onClick={() => {
                    setTokenDraft("");
                    setTokenModalOpen(true);
                  }}
                >
                  登录控制面
                </Button>
              </Space>
            </Card>
          )}
          {authChecked && !needsLogin && activeTab === "overview" && (
            <Suspense fallback={<Spin />}>
              <OverviewPage
                health={health}
                mounts={mounts}
                systemStatus={systemStatus}
                latestMetric={latestMetric}
                telemetryPoints={telemetryPoints}
                resourcePoints={resourcePoints}
                sseConnected={sseConnected}
              />
            </Suspense>
          )}
          {authChecked && !needsLogin && filesVisited && (
            <div hidden={activeTab !== "files"}>
              {/* Remounted on login/logout so a listing fetched under the old session never lingers. */}
              <FilesPage key={authRevision} active={activeTab === "files"} />
            </div>
          )}
          {authChecked && !needsLogin && activeTab === "mounts" && (
            <MountsPage
              key={`mounts-${authRevision}`}
              mounts={mounts}
              localMount={localMount}
              onRefreshLocalMount={refreshLocalMount}
              onRefreshMounts={refreshGlobal}
              onAuthorizedAgain={authorizedAgain}
            />
          )}
          {authChecked && !needsLogin && activeTab === "proxies" && (
            <ProxiesPage key={`proxies-${authRevision}`} />
          )}
          {authChecked && !needsLogin && activeTab === "secrets" && (
            <SecretsPage
              key={`secrets-${authRevision}`}
              onMountsChanged={() => {
                void refreshGlobal();
              }}
            />
          )}
          {authChecked && !needsLogin && activeTab === "analytics" && (
            <Suspense fallback={<Spin />}>
              <AnalyticsPage mounts={mounts} />
            </Suspense>
          )}
        </main>
      </div>

      <Modal
        title="控制面会话登录"
        open={tokenModalOpen}
        onCancel={() => setTokenModalOpen(false)}
        footer={[
          authStatus?.authenticated && authStatus.auth_required ? (
            <Button
              key="logout"
              danger
              loading={authSubmitting}
              onClick={() => void handleLogout()}
            >
              退出登录
            </Button>
          ) : null,
          <Button key="cancel" onClick={() => setTokenModalOpen(false)}>
            取消
          </Button>,
          <Button
            key="login"
            type="primary"
            loading={authSubmitting}
            onClick={() => void handleLogin()}
          >
            登录并保持 30 天
          </Button>,
        ].filter(Boolean)}
      >
        <Typography.Paragraph type="secondary">
          请输入服务端 <code className="xd-mono">X_DISK_API_TOKEN</code>（来自{" "}
          <code className="xd-mono">.env</code> 或{" "}
          <code className="xd-mono">--api-token</code>
          ）。校验通过后服务端将签发 30 天有效的{" "}
          <code className="xd-mono">HttpOnly</code> 会话 Cookie，跨标签页、刷新页面或重启后均无需重复填写。
        </Typography.Paragraph>
        <Input.Password
          placeholder="输入服务端 X_DISK_API_TOKEN"
          value={tokenDraft}
          onChange={(e) => setTokenDraft(e.target.value)}
          onPressEnter={() => void handleLogin()}
          autoComplete="off"
        />
      </Modal>
    </ConfigProvider>
  );
}
