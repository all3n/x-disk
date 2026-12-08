import { useCallback, useEffect, useState } from "react";
import {
  CopyOutlined,
  DeleteOutlined,
  KeyOutlined,
  PlusOutlined,
  ReloadOutlined,
} from "@ant-design/icons";
import {
  Alert,
  Button,
  Card,
  Form,
  Input,
  Modal,
  Popconfirm,
  Space,
  Table,
  Tag,
  Typography,
  message,
} from "antd";
import {
  ApiClientError,
  deleteSecret,
  fetchSecrets,
  putSecret,
} from "../api/client";
import type { DatabaseKind, SecretSummary } from "../api/types";
import { formatTimestampMs } from "../utils/format";

interface SecretFormValues {
  key: string;
  value: string;
  description?: string;
}

interface SecretsPageProps {
  onMountsChanged?: () => void;
}

export function SecretsPage({ onMountsChanged }: SecretsPageProps) {
  const [secrets, setSecrets] = useState<SecretSummary[]>([]);
  const [dbKind, setDbKind] = useState<DatabaseKind | null>(null);
  const [loading, setLoading] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [modalOpen, setModalOpen] = useState(false);
  const [saving, setSaving] = useState(false);
  const [form] = Form.useForm<SecretFormValues>();

  const loadSecrets = useCallback(async () => {
    setLoading(true);
    setErrorMsg(null);
    try {
      const res = await fetchSecrets();
      setDbKind(res.database_kind);
      setSecrets(res.secrets);
    } catch (err) {
      if (err instanceof ApiClientError) {
        if (err.status === 401) {
          setErrorMsg("当前服务端启用了控制面鉴权，请先点击右上角「登录控制面」完成一次性登录。");
        } else if (err.status === 501) {
          setErrorMsg("服务端当前以 --no-db 无库模式运行，未启用加密凭据存储。");
        } else {
          setErrorMsg(err.message);
        }
      } else {
        setErrorMsg(String(err));
      }
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void loadSecrets();
  }, [loadSecrets]);

  const handleSave = async () => {
    try {
      const values = await form.validateFields();
      setSaving(true);
      const key = values.key.trim();
      const saved = await putSecret(key, values.value, values.description);
      if (saved.mounts.length === 0) {
        message.success(`已加密保存密钥 ${key}`);
      } else {
        // Every mount that takes a credential from the secret was built again on the new
        // value, unless its drive refused it: say what became of each.
        onMountsChanged?.();
        message.open({
          type: saved.mounts.some((mount) => !mount.rebuilt) ? "warning" : "success",
          duration: 8,
          content: (
            <Space direction="vertical" size={0}>
              <span>已加密保存密钥 {key}</span>
              {saved.mounts.map((mount) => (
                <span key={mount.mount_path}>
                  {mount.rebuilt
                    ? `${mount.mount_path} 已以新值重建${mount.reason ? `（未能核对：${mount.reason}）` : ""}`
                    : `${mount.mount_path} 保持原样${mount.reason ? `：${mount.reason}` : ""}`}
                </span>
              ))}
            </Space>
          ),
        });
      }
      setModalOpen(false);
      form.resetFields();
      await loadSecrets();
    } catch (err) {
      if (err && typeof err === "object" && "errorFields" in err) {
        return;
      }
      message.error(err instanceof Error ? err.message : "保存失败");
    } finally {
      setSaving(false);
    }
  };

  const handleDelete = async (key: string) => {
    try {
      await deleteSecret(key);
      message.success(`已删除密钥 ${key}`);
      await loadSecrets();
    } catch (err) {
      message.error(err instanceof Error ? err.message : "删除失败");
    }
  };

  const handleCopyRef = async (key: string) => {
    const ref = `secret://${key}`;
    try {
      await navigator.clipboard.writeText(ref);
      message.success(`已复制引用 ${ref}`);
    } catch {
      message.info(ref);
    }
  };

  return (
    <section aria-label="服务端加密凭据管理">
      <Card
        title={
          <Space>
            <KeyOutlined style={{ color: "#0F766E" }} />
            <span>服务端加密密钥库</span>
            {dbKind && <Tag color="cyan">数据库: {dbKind}</Tag>}
            <Tag color="green">XChaCha20Poly1305</Tag>
          </Space>
        }
        extra={
          <Space>
            <Button
              icon={<ReloadOutlined />}
              onClick={() => void loadSecrets()}
              loading={loading}
            >
              刷新
            </Button>
            <Button
              type="primary"
              icon={<PlusOutlined />}
              onClick={() => {
                form.resetFields();
                setModalOpen(true);
              }}
            >
              录入 / 轮换密钥
            </Button>
          </Space>
        }
      >
        <Alert
          type="info"
          showIcon
          style={{ marginBlockEnd: 16 }}
          message="所有密钥仅在服务端使用 XChaCha20Poly1305 加密落盘（SQLite / PostgreSQL / MySQL），API 永不返回明文；挂载配置中可直接填写 secret://<key> 引用。"
        />

        {errorMsg && (
          <Alert
            type="warning"
            showIcon
            message={errorMsg}
            style={{ marginBlockEnd: 16 }}
          />
        )}

        <Table<SecretSummary>
          rowKey="key"
          loading={loading}
          dataSource={secrets}
          pagination={false}
          columns={[
            {
              title: "密钥标识 (Key)",
              dataIndex: "key",
              render: (key: string) => <Typography.Text className="xd-mono">{key}</Typography.Text>,
            },
            {
              title: "备注说明",
              dataIndex: "description",
              render: (desc: string | null) => desc || "-",
            },
            {
              title: "更新时间",
              dataIndex: "updated_at_ms",
              width: 190,
              render: (ms: number) => formatTimestampMs(ms),
            },
            {
              title: "操作",
              key: "actions",
              width: 210,
              render: (_, record) => (
                <Space size="small">
                  <Button
                    size="small"
                    icon={<CopyOutlined />}
                    onClick={() => void handleCopyRef(record.key)}
                  >
                    复制引用
                  </Button>
                  <Popconfirm
                    title={`确认删除密钥 ${record.key}？`}
                    onConfirm={() => void handleDelete(record.key)}
                  >
                    <Button size="small" danger icon={<DeleteOutlined />} />
                  </Popconfirm>
                </Space>
              ),
            },
          ]}
        />
      </Card>

      <Modal
        title="录入或轮换加密密钥"
        open={modalOpen}
        confirmLoading={saving}
        onOk={() => void handleSave()}
        onCancel={() => setModalOpen(false)}
      >
        <Form form={form} layout="vertical">
          <Form.Item
            name="key"
            label="密钥名称 (Key)"
            rules={[
              { required: true, message: "请输入密钥标识" },
              { pattern: /^[^/\\]+$/, message: "不能包含斜杠 / 或 \\" },
            ]}
          >
            <Input placeholder="例如 r2-secret-key" />
          </Form.Item>
          <Form.Item
            name="value"
            label="密钥值 (Secret Value)"
            rules={[{ required: true, message: "请输入密钥内容" }]}
          >
            <Input.Password placeholder="输入需要加密保管的 Secret / Token" autoComplete="off" />
          </Form.Item>
          <Form.Item name="description" label="备注说明（可选）">
            <Input placeholder="例如 Cloudflare R2 生产桶密钥" />
          </Form.Item>
        </Form>
      </Modal>
    </section>
  );
}
