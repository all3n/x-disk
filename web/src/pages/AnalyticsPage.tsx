import { useCallback, useEffect, useState } from "react";
import { PieChartOutlined, ReloadOutlined } from "@ant-design/icons";
import { Alert, Button, Card, Space, Statistic, Typography } from "antd";
import { listFs } from "../api/client";
import type { MountInfo } from "../api/types";
import {
  StoragePivotTable,
  type StoragePivotRow,
} from "../components/StoragePivotTable";
import { classifyFileCategory, formatBytes } from "../utils/format";

interface AnalyticsPageProps {
  mounts: MountInfo[];
}

const MAX_SCAN_DIRS_PER_MOUNT = 120;
// Directories are listed in small batches: on cloud mounts every listing is a round trip, so a
// serial scan spends almost all of its time waiting for the network.
const SCAN_CONCURRENCY = 8;

interface MountScan {
  buckets: Map<string, StoragePivotRow>;
  files: number;
  bytes: number;
  hitLimit: boolean;
  failedDirs: number;
}

/** Walks one mount breadth-first, listing up to `MAX_SCAN_DIRS_PER_MOUNT` directories. */
async function scanMount(mount: MountInfo): Promise<MountScan> {
  const scan: MountScan = {
    buckets: new Map(),
    files: 0,
    bytes: 0,
    hitLimit: false,
    failedDirs: 0,
  };
  let queue: string[] = [mount.mount_path];
  let visitedDirs = 0;

  while (queue.length > 0) {
    if (visitedDirs >= MAX_SCAN_DIRS_PER_MOUNT) {
      scan.hitLimit = true;
      break;
    }
    const batch = queue.splice(
      0,
      Math.min(SCAN_CONCURRENCY, MAX_SCAN_DIRS_PER_MOUNT - visitedDirs)
    );
    visitedDirs += batch.length;
    // One unreadable directory must not discard the whole analysis.
    const listings = await Promise.all(
      batch.map((dir) => listFs(dir).catch(() => null))
    );
    for (const listing of listings) {
      if (!listing) {
        scan.failedDirs += 1;
        continue;
      }
      for (const entry of listing.entries) {
        if (entry.kind === "directory") {
          queue.push(entry.path);
          continue;
        }
        const category = classifyFileCategory(entry.name);
        const key = `${mount.mount_path}\0${category}`;
        const prev = scan.buckets.get(key) ?? {
          mount: mount.mount_path,
          category,
          file_count: 0,
          total_bytes: 0,
        };
        prev.file_count += 1;
        prev.total_bytes += entry.size;
        scan.buckets.set(key, prev);

        scan.files += 1;
        scan.bytes += entry.size;
      }
    }
  }
  return scan;
}

export function AnalyticsPage({ mounts }: AnalyticsPageProps) {
  const [rows, setRows] = useState<StoragePivotRow[]>([]);
  const [totalFiles, setTotalFiles] = useState(0);
  const [totalBytes, setTotalBytes] = useState(0);
  const [truncated, setTruncated] = useState(false);
  const [failedDirs, setFailedDirs] = useState(0);
  const [loading, setLoading] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const scanStorage = useCallback(async () => {
    setLoading(true);
    setErrorMsg(null);
    setTruncated(false);
    setFailedDirs(0);

    try {
      const scans = await Promise.all(mounts.map(scanMount));
      const buckets = new Map<string, StoragePivotRow>();
      let filesSum = 0;
      let bytesSum = 0;
      let hitLimit = false;
      let failures = 0;
      for (const scan of scans) {
        for (const [key, row] of scan.buckets) {
          buckets.set(key, row);
        }
        filesSum += scan.files;
        bytesSum += scan.bytes;
        hitLimit = hitLimit || scan.hitLimit;
        failures += scan.failedDirs;
      }

      setRows(Array.from(buckets.values()));
      setTotalFiles(filesSum);
      setTotalBytes(bytesSum);
      setTruncated(hitLimit);
      setFailedDirs(failures);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : "扫描存储分布失败");
    } finally {
      setLoading(false);
    }
  }, [mounts]);

  useEffect(() => {
    void scanStorage();
  }, [scanStorage]);

  return (
    <section aria-label="多云空间多维透视分析">
      <div className="xd-kpi-grid">
        <Card>
          <Statistic title="已分析挂载源" value={mounts.length} />
        </Card>
        <Card>
          <Statistic title="扫描文件总数" value={totalFiles} />
        </Card>
        <Card>
          <Statistic title="累计空间占用" value={formatBytes(totalBytes)} />
        </Card>
      </div>

      <Card
        title={
          <Space>
            <PieChartOutlined style={{ color: "#0F766E" }} />
            <span>跨云存储多维透视表 (AntV S2)</span>
          </Space>
        }
        extra={
          <Button
            icon={<ReloadOutlined />}
            loading={loading}
            onClick={() => void scanStorage()}
          >
            重新扫描
          </Button>
        }
      >
        {truncated && (
          <Alert
            type="warning"
            showIcon
            style={{ marginBlockEnd: 12 }}
            message={`单挂载点最多扫描 ${MAX_SCAN_DIRS_PER_MOUNT} 个目录，部分深层子目录已跳过。`}
          />
        )}
        {failedDirs > 0 && (
          <Alert
            type="warning"
            showIcon
            style={{ marginBlockEnd: 12 }}
            message={`有 ${failedDirs} 个目录读取失败，统计结果可能不完整。`}
          />
        )}
        {errorMsg && (
          <Alert
            type="error"
            showIcon
            style={{ marginBlockEnd: 12 }}
            message={errorMsg}
          />
        )}
        <Typography.Paragraph type="secondary" style={{ marginBlockEnd: 12 }}>
          按「挂载点 × 文件类型」交叉汇总文件数与占用空间，快速识别冷数据与冗余大文件。
        </Typography.Paragraph>
        <StoragePivotTable rows={rows} />
      </Card>
    </section>
  );
}
