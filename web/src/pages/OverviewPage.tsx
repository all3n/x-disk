import { CopyOutlined, DatabaseOutlined, HddOutlined, ThunderboltOutlined } from "@ant-design/icons";
import { Button, Card, Descriptions, Space, Statistic, Tag, Typography, message } from "antd";
import type { HealthResponse, MetricsSnapshot, MountInfo, ServerStatus } from "../api/types";
import { BlockCacheCard } from "../components/BlockCacheCard";
import { MetricsChart, type TelemetryPoint } from "../components/MetricsChart";
import { ServerStatusCard } from "../components/ServerStatusCard";

interface OverviewPageProps {
  health: HealthResponse | null;
  mounts: MountInfo[];
  systemStatus: ServerStatus | null;
  latestMetric: MetricsSnapshot | null;
  telemetryPoints: TelemetryPoint[];
  resourcePoints: TelemetryPoint[];
  sseConnected: boolean;
}

export function OverviewPage({
  health,
  mounts,
  systemStatus,
  latestMetric,
  telemetryPoints,
  resourcePoints,
  sseConnected,
}: OverviewPageProps) {
  const davEndpoint = `${window.location.origin}/dav`;

  const handleCopyDav = async () => {
    try {
      await navigator.clipboard.writeText(davEndpoint);
      message.success("已复制 WebDAV 接入地址");
    } catch {
      message.info(`WebDAV 地址：${davEndpoint}`);
    }
  };

  return (
    <section aria-label="总览与实时监控">
      <div className="xd-kpi-grid">
        <Card>
          <Statistic
            title="网关健康状态"
            value={health?.status === "ok" ? "运行中" : "连接中"}
            prefix={<ThunderboltOutlined style={{ color: "#0F766E" }} />}
            suffix={
              <Tag color={health?.database_kind ? "cyan" : "default"}>
                {health?.database_kind ?? "no-db"}
              </Tag>
            }
          />
        </Card>
        <Card>
          <Statistic
            title="活跃存储挂载"
            value={latestMetric?.active_mounts ?? health?.mount_count ?? mounts.length}
            prefix={<HddOutlined style={{ color: "#2563EB" }} />}
          />
        </Card>
        <Card>
          <Statistic
            title="VFS 元数据缓存条目"
            value={latestMetric?.cache_entry_count ?? 0}
            prefix={<DatabaseOutlined style={{ color: "#0F766E" }} />}
          />
        </Card>
        <Card>
          <div style={{ marginBlockEnd: 8, color: "rgba(0,0,0,0.45)", fontSize: 14 }}>
            WebDAV 协议入口
          </div>
          <Space style={{ inlineSize: "100%", justifyContent: "space-between" }}>
            <Typography.Text className="xd-mono xd-ellipsis" style={{ maxInlineSize: 170 }}>
              {davEndpoint}
            </Typography.Text>
            <Button size="small" icon={<CopyOutlined />} onClick={() => void handleCopyDav()}>
              复制
            </Button>
          </Space>
        </Card>
      </div>

      <ServerStatusCard
        status={systemStatus}
        resources={latestMetric?.resources ?? null}
        resourcePoints={resourcePoints}
      />

      <BlockCacheCard stats={latestMetric?.block_cache} />

      <Card
        title={
          <Space>
            <span>SSE 实时监控流 (AntV G2)</span>
            <Tag color={sseConnected ? "success" : "warning"}>
              {sseConnected ? "已连接 /api/v1/metrics/stream" : "重连中"}
            </Tag>
          </Space>
        }
        style={{ marginBlockEnd: 20 }}
      >
        <MetricsChart points={telemetryPoints} />
      </Card>

      <Card title="当前阶段协议与内核状态">
        <Descriptions column={{ xs: 1, sm: 2, md: 3 }} bordered size="small">
          <Descriptions.Item label="控制面版本">
            {systemStatus?.build.display ?? health?.version ?? "-"}
          </Descriptions.Item>
          <Descriptions.Item label="WebDAV (RFC 4918)">
            <Tag color="success">已启用 (/dav)</Tag>
          </Descriptions.Item>
          <Descriptions.Item label="凭据静态加密">
            <Tag color="processing">XChaCha20Poly1305</Tag>
          </Descriptions.Item>
          <Descriptions.Item label="FUSE 本地挂载">
            <Tag color="success">x-disk mount (unifuse)</Tag>
          </Descriptions.Item>
          <Descriptions.Item label="SMB 2/3 & DLNA">
            <Tag>Phase 3 规划</Tag>
          </Descriptions.Item>
          <Descriptions.Item label="WASM 插件沙箱">
            <Tag>Phase 4 规划 (WIT)</Tag>
          </Descriptions.Item>
        </Descriptions>
      </Card>
    </section>
  );
}
