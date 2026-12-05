import { useEffect, useState } from "react";
import { Input, Modal, Space, Typography, message } from "antd";
import { davMove, describeDavError } from "../api/client";
import type { EntryMeta } from "../api/types";
import { joinVfsPath, parentOf } from "../utils/vfsPath";

interface RenameModalProps {
  entry: EntryMeta | null;
  onClose: () => void;
  /** The entry has a new name: the listing of its folder is out of date. */
  onRenamed: (folder: string) => void;
}

/** Gives an entry a new name in its own folder: one WebDAV `MOVE`, refused when the name is taken. */
export function RenameModal({ entry, onClose, onRenamed }: RenameModalProps) {
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (entry) {
      setName(entry.name);
      setBusy(false);
    }
  }, [entry]);

  if (!entry) {
    return null;
  }

  const folder = parentOf(entry.path);
  const trimmed = name.trim();
  const invalid =
    trimmed.length === 0 || trimmed.includes("/") || trimmed === "."
      ? "名称不能为空，且不能包含 /"
      : null;
  const unchanged = trimmed === entry.name;

  const submit = async () => {
    if (invalid || unchanged) {
      return;
    }
    setBusy(true);
    try {
      await davMove(entry.path, joinVfsPath(folder, trimmed), { overwrite: false });
      message.success(`已重命名为 ${trimmed}`);
      onRenamed(folder);
      onClose();
    } catch (err) {
      message.error(describeDavError(err, "重命名失败"));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      title={entry.kind === "directory" ? "重命名目录" : "重命名文件"}
      open
      onCancel={onClose}
      onOk={() => void submit()}
      okText="重命名"
      confirmLoading={busy}
      okButtonProps={{ disabled: Boolean(invalid) || unchanged }}
    >
      <Space direction="vertical" size={8} style={{ inlineSize: "100%" }}>
        <Typography.Text type="secondary" style={{ fontSize: 12 }}>
          所在目录：<code className="xd-mono">{folder}</code>
        </Typography.Text>
        <Input
          autoFocus
          value={name}
          onChange={(e) => setName(e.target.value)}
          onPressEnter={() => void submit()}
          status={invalid ? "error" : undefined}
          maxLength={255}
        />
        {invalid && <Typography.Text type="danger">{invalid}</Typography.Text>}
        {unchanged && <Typography.Text type="secondary">名称未改变</Typography.Text>}
      </Space>
    </Modal>
  );
}
