import {
  CheckCircleOutlined,
  CloseCircleOutlined,
  LoadingOutlined,
  PauseCircleOutlined,
  StopOutlined,
  ClearOutlined,
} from "@ant-design/icons";
import { Button, Progress, Space, Typography } from "antd";
import type { UploadTask } from "../hooks/useUploadQueue";
import { formatBytes } from "../utils/format";

const isRunning = (task: UploadTask) => task.status === "queued" || task.status === "uploading";

function statusIcon(task: UploadTask) {
  switch (task.status) {
    case "done":
      return <CheckCircleOutlined style={{ color: "#16A34A" }} />;
    case "error":
      return <CloseCircleOutlined style={{ color: "#DC2626" }} />;
    case "uploading":
      return <LoadingOutlined style={{ color: "#2563EB" }} />;
    case "queued":
      return <PauseCircleOutlined style={{ color: "#9CA3AF" }} />;
    default:
      return <StopOutlined style={{ color: "#9CA3AF" }} />;
  }
}

interface UploadTasksPanelProps {
  tasks: UploadTask[];
  onCancel: (id: number) => void;
  onClearFinished: () => void;
}

/** Every upload of the page with its progress, until the user clears the finished ones. */
export function UploadTasksPanel({ tasks, onCancel, onClearFinished }: UploadTasksPanelProps) {
  if (tasks.length === 0) {
    return null;
  }
  const running = tasks.filter(isRunning).length;
  const failed = tasks.filter((task) => task.status === "error").length;
  const sent = tasks.reduce((sum, task) => sum + task.loaded, 0);
  const total = tasks.reduce((sum, task) => sum + task.size, 0);

  return (
    <section className="xd-upload-panel" aria-label="上传任务">
      <div className="xd-upload-panel-head">
        <Space size={8} wrap>
          <Typography.Text strong>上传任务</Typography.Text>
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            {running > 0 ? `${running} 个进行中，` : "全部结束，"}
            {failed > 0 ? `${failed} 个失败，` : ""}
            {formatBytes(sent)} / {formatBytes(total)}
          </Typography.Text>
        </Space>
        <Button
          size="small"
          type="text"
          icon={<ClearOutlined />}
          onClick={onClearFinished}
          disabled={tasks.every(isRunning)}
        >
          清除已结束
        </Button>
      </div>
      <ul className="xd-upload-list">
        {tasks.map((task) => {
          const percent = task.size > 0 ? Math.min(100, Math.round((task.loaded / task.size) * 100)) : task.status === "done" ? 100 : 0;
          return (
            <li key={task.id} className="xd-upload-item">
              <span className="xd-upload-item-icon">{statusIcon(task)}</span>
              <Typography.Text className="xd-mono xd-upload-item-name" ellipsis={{ tooltip: task.label }}>
                {task.label}
              </Typography.Text>
              <Typography.Text type="secondary" style={{ fontSize: 12, whiteSpace: "nowrap" }}>
                {formatBytes(task.size)}
              </Typography.Text>
              <div className="xd-upload-item-bar">
                {task.status === "error" ? (
                  <Typography.Text type="danger" style={{ fontSize: 12 }} ellipsis={{ tooltip: task.error }}>
                    {task.error ?? "上传失败"}
                  </Typography.Text>
                ) : task.status === "cancelled" ? (
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>已取消</Typography.Text>
                ) : (
                  <Progress
                    percent={percent}
                    size="small"
                    status={task.status === "done" ? "success" : "active"}
                    format={(value) => (task.status === "queued" ? "等待" : `${value}%`)}
                  />
                )}
              </div>
              {isRunning(task) && (
                <Button size="small" type="text" onClick={() => onCancel(task.id)}>
                  取消
                </Button>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}
