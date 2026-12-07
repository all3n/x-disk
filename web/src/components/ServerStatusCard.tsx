import { ClusterOutlined, CloudServerOutlined, DashboardOutlined } from "@ant-design/icons";
import { Card, Col, Descriptions, Divider, Progress, Row, Space, Tag, Typography } from "antd";
import type { BuildInfo, ResourceUsage, ServerStatus } from "../api/types";
import {
  formatBytes,
  formatDuration,
  formatPercent,
  formatTimestampMs,
  splitDirtyVersion,
} from "../utils/format";
import { MetricsChart, type TelemetryPoint } from "./MetricsChart";

interface ServerStatusCardProps {
  /** Read once when the console loads: the build, the machine and when the process started. */
  status: ServerStatus | null;
  /** What the process and its host use, as the metrics stream last reported it. */
  resources: ResourceUsage | null;
  resourcePoints: TelemetryPoint[];
}

/** `part` of `total` in percent, whole; nothing to say when there is no total. */
const share = (part: number, total: number): number =>
  total > 0 ? Math.min(100, Math.round((part / total) * 100)) : 0;

/** What is worth knowing about a build when the version alone does not say it. */
const buildDetails = (build: BuildInfo): string =>
  [
    build.commit ? `提交 ${build.commit}` : null,
    build.tag ? `标签 ${build.tag}` : "尚无标签",
    `构建于 ${build.built_at}`,
    build.rustc,
    build.target,
  ]
    .filter(Boolean)
    .join("\n");

const text = (value: string | null | undefined) => value || "-";

/** The gateway process, the machine it runs on, and what the two are using. */
export function ServerStatusCard({ status, resources, resourcePoints }: ServerStatusCardProps) {
  const build = status?.build ?? null;
  const host = status?.host ?? null;
  const process = status?.process ?? null;
  // The stream's reading is the freshest one; the one from loading the page does until it comes.
  const used = resources ?? process?.resources ?? null;

  return (
    <Card
      title={
        <Space>
          <span>后端服务与运行环境</span>
          <Tag color={status ? "success" : "default"}>{status ? "运行中" : "读取中"}</Tag>
        </Space>
      }
      style={{ marginBlockEnd: 20 }}
    >
      <Row gutter={[24, 20]}>
        <Col xs={24} md={8}>
          <Typography.Title level={5} style={{ marginBlockEnd: 12 }}>
            <CloudServerOutlined /> 后端服务
          </Typography.Title>
          <Typography.Text type="secondary">已运行</Typography.Text>
          <Typography.Title level={5} style={{ margin: 0 }}>
            {formatDuration(used?.uptime_ms)}
          </Typography.Title>
          <Descriptions column={1} size="small" style={{ marginBlockStart: 12 }}>
            <Descriptions.Item label="启动时间">
              {formatTimestampMs(process?.started_at_ms)}
            </Descriptions.Item>
            <Descriptions.Item label="进程 PID">
              <span className="xd-mono">{process ? process.pid : "-"}</span>
            </Descriptions.Item>
            <Descriptions.Item label="版本">
              <Space size={4}>
                <Typography.Text className="xd-mono" title={build ? buildDetails(build) : undefined}>
                  {build ? splitDirtyVersion(build.display).version : "-"}
                </Typography.Text>
                {build && splitDirtyVersion(build.display).dirty && (
                  <Tag color="warning" style={{ marginInlineEnd: 0 }}>
                    dirty
                  </Tag>
                )}
              </Space>
            </Descriptions.Item>
          </Descriptions>
        </Col>

        <Col xs={24} md={8}>
          <Typography.Title level={5} style={{ marginBlockEnd: 12 }}>
            <ClusterOutlined /> 运行环境
          </Typography.Title>
          <Descriptions column={1} size="small">
            <Descriptions.Item label="操作系统">
              {text(host?.os_version || host?.os_name)}
            </Descriptions.Item>
            <Descriptions.Item label="内核">{text(host?.kernel_version)}</Descriptions.Item>
            <Descriptions.Item label="架构">{text(host?.arch)}</Descriptions.Item>
            <Descriptions.Item label="主机名">{text(host?.hostname)}</Descriptions.Item>
            <Descriptions.Item label="处理器">{text(host?.cpu)}</Descriptions.Item>
            <Descriptions.Item label="逻辑核心 / 内存">
              {host ? `${host.cpu_cores} 核 / ${formatBytes(host.memory_total_bytes)}` : "-"}
            </Descriptions.Item>
          </Descriptions>
        </Col>

        <Col xs={24} md={8}>
          <Typography.Title level={5} style={{ marginBlockEnd: 12 }}>
            <DashboardOutlined /> 资源占用
          </Typography.Title>
          <Space direction="vertical" size={4} style={{ inlineSize: "100%" }}>
            <Typography.Text type="secondary">服务进程内存（RSS）</Typography.Text>
            <Typography.Text strong>{formatBytes(used?.memory_rss_bytes ?? 0)}</Typography.Text>
            <Progress
              percent={share(used?.memory_rss_bytes ?? 0, used?.host_memory_total_bytes ?? 0)}
              size="small"
              showInfo={false}
            />
            <Typography.Text type="secondary" style={{ marginBlockStart: 8 }}>
              服务进程 CPU（单核 = 100%）
            </Typography.Text>
            <Typography.Text strong>{formatPercent(used?.cpu_percent)}</Typography.Text>
            <Progress
              percent={share(used?.cpu_percent ?? 0, 100)}
              size="small"
              showInfo={false}
            />
            <Typography.Text type="secondary" style={{ marginBlockStart: 8 }}>
              主机 CPU / 内存
            </Typography.Text>
            <Typography.Text strong>
              {formatPercent(used?.host_cpu_percent)} /{" "}
              {used
                ? `${formatBytes(used.host_memory_used_bytes)} / ${formatBytes(used.host_memory_total_bytes)}`
                : "-"}
            </Typography.Text>
            <Progress
              percent={share(used?.host_memory_used_bytes ?? 0, used?.host_memory_total_bytes ?? 0)}
              size="small"
              showInfo={false}
            />
          </Space>
        </Col>
      </Row>

      <Divider plain>资源占用趋势</Divider>
      <MetricsChart points={resourcePoints} yAxisTitle="MB / %" />
    </Card>
  );
}
