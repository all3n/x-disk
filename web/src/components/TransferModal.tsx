import { useCallback, useEffect, useMemo, useState } from "react";
import { FolderOutlined, HomeOutlined, ArrowUpOutlined } from "@ant-design/icons";
import { Alert, Button, Breadcrumb, Checkbox, Modal, Space, Spin, Tag, Typography, message } from "antd";
import { ApiClientError, davCopy, davMove, describeDavError, listFs } from "../api/client";
import type { EntryMeta } from "../api/types";
import { isWithin, joinVfsPath, mountOf, parentOf } from "../utils/vfsPath";

export type TransferMode = "move" | "copy";

/** Entries waiting to be moved or copied somewhere else. */
export interface TransferRequest {
  mode: TransferMode;
  sources: EntryMeta[];
}

const verbOf = (mode: TransferMode) => (mode === "move" ? "移动" : "复制");

interface PickerProps {
  /** Path being offered as the destination. */
  value: string;
  onChange: (path: string) => void;
  /** Paths an entry must not land in: itself and, for a directory, everything below it. */
  forbidden: (path: string) => boolean;
  /** Paths that would change nothing, such as the folder a move starts from. */
  pointless: (path: string) => boolean;
}

/** Walks the virtual file system one directory at a time and offers the one on screen. */
function DirectoryPicker({ value, onChange, forbidden, pointless }: PickerProps) {
  const [subdirs, setSubdirs] = useState<EntryMeta[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setError(null);
    setLoading(true);
    listFs(value)
      .then((res) => {
        if (!cancelled) {
          setSubdirs(res.entries.filter((entry) => entry.kind === "directory"));
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          setError(err instanceof ApiClientError ? err.message : String(err));
        }
      })
      .finally(() => {
        if (!cancelled) {
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [value]);

  const segments = value.split("/").filter(Boolean);

  return (
    <div className="xd-dir-picker">
      <Space direction="vertical" size={8} style={{ inlineSize: "100%" }}>
        <Breadcrumb
          items={[
            {
              title: (
                <a href="#/" onClick={(e) => { e.preventDefault(); onChange("/"); }}>
                  <HomeOutlined /> 根目录
                </a>
              ),
            },
            ...segments.map((seg, idx) => {
              const target = `/${segments.slice(0, idx + 1).join("/")}`;
              return {
                title: (
                  <a
                    href={`#${target}`}
                    onClick={(e) => {
                      e.preventDefault();
                      onChange(target);
                    }}
                  >
                    {seg}
                  </a>
                ),
              };
            }),
          ]}
        />
        <Spin spinning={loading}>
          <div className="xd-dir-picker-list">
            {error && <Typography.Text type="danger">{error}</Typography.Text>}
            {!error && !loading && subdirs.length === 0 && (
              <Typography.Text type="secondary">没有子目录</Typography.Text>
            )}
            {value !== "/" && (
              <Button
                type="text"
                size="small"
                icon={<ArrowUpOutlined />}
                onClick={() => onChange(parentOf(value))}
              >
                上一级
              </Button>
            )}
            {subdirs.map((dir) => (
              <Button
                key={dir.path}
                type="text"
                size="small"
                icon={<FolderOutlined style={{ color: "#0F766E" }} />}
                onClick={() => onChange(dir.path)}
              >
                <span className="xd-mono">{dir.name}</span>
              </Button>
            ))}
          </div>
        </Spin>
        <Space wrap size={4}>
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            已选择
          </Typography.Text>
          <code className="xd-mono">{value}</code>
          {value === "/" && <Tag color="red">根目录不能存放文件，请进入一个挂载目录</Tag>}
          {value !== "/" && forbidden(value) && <Tag color="red">不能选择：源位于该目录内</Tag>}
          {pointless(value) && <Tag>源已在该目录</Tag>}
        </Space>
      </Space>
    </div>
  );
}

interface TransferModalProps {
  request: TransferRequest | null;
  /** Where the picker opens. */
  startDir: string;
  onClose: () => void;
  /** At least one entry changed place: listings of the folders involved are out of date. */
  onFinished: (touched: string[]) => void;
}

/** Moves or copies entries to a directory picked in the console, one WebDAV request each. */
export function TransferModal({ request, startDir, onClose, onFinished }: TransferModalProps) {
  const [target, setTarget] = useState(startDir);
  const [overwrite, setOverwrite] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failures, setFailures] = useState<string[] | null>(null);

  const sources = request?.sources ?? [];
  const mode = request?.mode ?? "copy";
  const verb = verbOf(mode);

  // Every opening of the dialog starts from the folder the page is showing.
  useEffect(() => {
    if (request) {
      setTarget(startDir);
      setOverwrite(false);
      setBusy(false);
      setFailures(null);
    }
  }, [request, startDir]);

  const forbidden = useCallback(
    (path: string) =>
      path === "/" ||
      sources.some(
        (source) => source.kind === "directory" && isWithin(source.path, path)
      ),
    [sources]
  );
  const pointless = useCallback(
    (path: string) => sources.every((source) => parentOf(source.path) === path),
    [sources]
  );

  const crossesMounts = useMemo(
    () => target !== "/" && sources.some((source) => mountOf(source.path) !== mountOf(target)),
    [sources, target]
  );

  if (!request) {
    return null;
  }

  const run = async () => {
    setBusy(true);
    const failed: string[] = [];
    let moved = 0;
    for (const source of sources) {
      try {
        const transfer = mode === "move" ? davMove : davCopy;
        await transfer(source.path, joinVfsPath(target, source.name), { overwrite });
        moved += 1;
      } catch (err) {
        failed.push(describeDavError(err, `${verb} ${source.name} 失败`));
      }
    }
    setBusy(false);
    setFailures(failed);
    if (moved > 0) {
      onFinished([...new Set([...sources.map((source) => parentOf(source.path)), target])]);
    }
    if (failed.length === 0) {
      message.success(`已${verb} ${moved} 项到 ${target}`);
      onClose();
    }
  };

  const blocked = forbidden(target) || pointless(target);

  return (
    <Modal
      title={`${verb} ${sources.length} 项`}
      open
      onCancel={busy ? undefined : onClose}
      footer={[
        <Button key="cancel" onClick={onClose} disabled={busy}>
          {failures ? "关闭" : "取消"}
        </Button>,
        <Button key="ok" type="primary" loading={busy} disabled={blocked} onClick={() => void run()}>
          {verb}到 <code className="xd-mono">{target}</code>
        </Button>,
      ]}
    >
      <Space direction="vertical" size={12} style={{ inlineSize: "100%" }}>
        <Typography.Text>
          {verb}对象：
          <Typography.Text className="xd-mono">
            {" "}
            {sources.map((source) => source.name).slice(0, 5).join("、")}
          </Typography.Text>
          {sources.length > 5 && ` 等 ${sources.length} 项`}
        </Typography.Text>
        <DirectoryPicker value={target} onChange={setTarget} forbidden={forbidden} pointless={pointless} />
        {mode === "move" && crossesMounts && (
          <Alert
            type="info"
            showIcon
            message="跨存储源移动会经网关逐个复制文件，全部到达后再删除源；大目录可能较慢。"
          />
        )}
        {sources.some((source) => source.kind === "directory") && (
          <Alert type="info" showIcon message="目标处已有同名目录时，内容会合并进去。" />
        )}
        <Checkbox
          checked={overwrite}
          disabled={busy}
          onChange={(e) => setOverwrite(e.target.checked)}
        >
          覆盖目标处的同名文件
        </Checkbox>
        {failures && (
          <Alert
            type="warning"
            showIcon
            message={`${failures.length} 项未能${verb}`}
            description={
              <ul className="xd-transfer-failures">
                {failures.map((line, index) => (
                  <li key={`${index}:${line}`}>{line}</li>
                ))}
              </ul>
            }
          />
        )}
      </Space>
    </Modal>
  );
}
