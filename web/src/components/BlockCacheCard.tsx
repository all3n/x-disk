import { DatabaseOutlined } from "@ant-design/icons";
import { Card, Col, Descriptions, Progress, Row, Space, Statistic, Tag, Typography } from "antd";
import type { BlockCacheStats } from "../api/types";
import { formatBytes } from "../utils/format";

interface BlockCacheCardProps {
  /** Only there while the server runs with a cache directory. */
  stats: BlockCacheStats | null | undefined;
}

/** `part` of `total` in percent, to one decimal; nothing to say when there is no total. */
const share = (part: number, total: number): string | number =>
  total > 0 ? Math.round((part / total) * 1000) / 10 : "—";

/** The block read-ahead cache in front of the cloud drives, as the metrics stream last reported it. */
export function BlockCacheCard({ stats }: BlockCacheCardProps) {
  const state = stats ? (
    stats.enabled ? (
      <Tag color="success">运行中</Tag>
    ) : (
      <Tag color="error">已停用</Tag>
    )
  ) : (
    <Tag>未启用</Tag>
  );
  const asked = stats ? stats.hits + stats.misses : 0;

  return (
    <Card
      title={
        <span>
          <DatabaseOutlined /> 分块预读缓存 {state}
        </span>
      }
      style={{ marginBlockEnd: 20 }}
    >
      {!stats && (
        <Typography.Text type="secondary">
          服务端以 <code className="xd-mono">--cache-dir &lt;DIR&gt;</code>{" "}
          启动后，云盘文件的读取会先经过本地磁盘缓存，顺序读时自动预读后面的块。
        </Typography.Text>
      )}
      {stats && !stats.enabled && (
        <Typography.Text type="secondary">
          缓存目录不可用，或缓存连续失败后退出了读取路径：文件照常可读，但全部直接来自云盘。
          累计错误 {stats.errors} 次；处理完缓存目录后重启服务即可恢复。
        </Typography.Text>
      )}
      {stats && stats.enabled && (
        <Row gutter={[16, 16]}>
          <Col xs={12} md={6}>
            <Statistic title="块命中率" value={share(stats.hits, asked)} suffix="%" />
          </Col>
          <Col xs={12} md={6}>
            <Statistic title="命中 / 未命中" value={stats.hits} suffix={`/ ${stats.misses} 块`} />
          </Col>
          <Col xs={12} md={6}>
            <Statistic title="累计提供" value={formatBytes(stats.bytes_served)} />
          </Col>
          <Col xs={12} md={6}>
            <Statistic title="累计读取云盘" value={formatBytes(stats.bytes_read_from_driver)} />
            <Typography.Text type="secondary" style={{ fontSize: 12 }}>
              其中预读 {formatBytes(stats.bytes_read_ahead)}
            </Typography.Text>
          </Col>
        </Row>
      )}
      {stats && stats.enabled && (
        <div style={{ marginBlockStart: 8 }}>
          <Space size={6} wrap>
            <Typography.Text type="secondary">磁盘占用</Typography.Text>
            <Typography.Text strong>
              {formatBytes(stats.stored_bytes)} / {formatBytes(stats.capacity_bytes)}
            </Typography.Text>
            <Typography.Text type="secondary">（{stats.stored_blocks} 块）</Typography.Text>
          </Space>
          <Progress
            percent={Math.min(
              100,
              (stats.stored_bytes / Math.max(1, stats.capacity_bytes)) * 100
            )}
            size="small"
            showInfo={false}
            status="normal"
          />
        </div>
      )}
      {stats && stats.enabled && (
        <Descriptions column={{ xs: 1, sm: 3 }} size="small">
          <Descriptions.Item label="块大小">{formatBytes(stats.block_size)}</Descriptions.Item>
          <Descriptions.Item label="顺序读预读">{stats.read_ahead_blocks} 块</Descriptions.Item>
          <Descriptions.Item label="淘汰 / 错误">
            {stats.evicted_blocks} 块 / {stats.errors} 次
          </Descriptions.Item>
        </Descriptions>
      )}
    </Card>
  );
}
