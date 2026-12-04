import { useCallback, useEffect, useState } from "react";
import {
  DeleteOutlined,
  EditOutlined,
  GlobalOutlined,
  PlusOutlined,
  ReloadOutlined,
} from "@ant-design/icons";
import {
  Alert,
  Button,
  Card,
  Form,
  Input,
  InputNumber,
  Modal,
  Popconfirm,
  Select,
  Space,
  Table,
  Tag,
  Typography,
  message,
} from "antd";
import {
  ApiClientError,
  deleteProxy,
  fetchProxies,
  putProxy,
} from "../api/client";
import type {
  DatabaseKind,
  ProxyProtocol,
  ProxySummary,
} from "../api/types";
import { formatTimestampMs } from "../utils/format";

interface ProxyFormValues {
  id: string;
  name: string;
  protocol: ProxyProtocol;
  host: string;
  port: number;
  username?: string;
  password?: string;
  no_proxy?: string;
  description?: string;
}

const PROTOCOL_TAG_COLOR: Record<ProxyProtocol, string> = {
  http: "blue",
  https: "cyan",
  socks5: "purple",
  socks5h: "geekblue",
};

export function ProxiesPage() {
  const [proxies, setProxies] = useState<ProxySummary[]>([]);
  const [dbKind, setDbKind] = useState<DatabaseKind | null>(null);
  const [loading, setLoading] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [modalOpen, setModalOpen] = useState(false);
  const [editingProxy, setEditingProxy] = useState<ProxySummary | null>(null);
  const [saving, setSaving] = useState(false);
  const [form] = Form.useForm<ProxyFormValues>();

  const loadProxies = useCallback(async () => {
    setLoading(true);
    setErrorMsg(null);
    try {
      const res = await fetchProxies();
      setDbKind(res.database_kind);
      setProxies(res.proxies);
    } catch (err) {
      if (err instanceof ApiClientError) {
        if (err.status === 401) {
          setErrorMsg("当前服务端启用了控制面鉴权，请先点击右上角「登录控制面」完成一次性登录后管理代理配置。");
        } else if (err.status === 501) {
          setErrorMsg("服务端当前以 --no-db 无库模式运行，未启用持久化代理配置存储。");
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
    void loadProxies();
  }, [loadProxies]);

  const openCreateModal = () => {
    setEditingProxy(null);
    form.resetFields();
    form.setFieldsValue({
      protocol: "socks5h",
      host: "127.0.0.1",
      port: 7890,
      no_proxy: "localhost,127.0.0.1",
    });
    setModalOpen(true);
  };

  const openEditModal = (record: ProxySummary) => {
    setEditingProxy(record);
    form.resetFields();
    form.setFieldsValue({
      id: record.id,
      name: record.name,
      protocol: record.protocol,
      host: record.host,
      port: record.port,
      username: record.username ?? undefined,
      password: "",
      no_proxy: record.no_proxy ?? undefined,
      description: record.description ?? undefined,
    });
    setModalOpen(true);
  };

  const handleSave = async () => {
    try {
      const values = await form.validateFields();
      const targetId = (editingProxy ? editingProxy.id : values.id).trim();
      setSaving(true);
      await putProxy(targetId, {
        name: values.name.trim(),
        protocol: values.protocol,
        host: values.host.trim(),
        port: values.port,
        username: values.username?.trim() ? values.username.trim() : null,
        password: values.password?.trim() ? values.password.trim() : null,
        keep_existing_password:
          Boolean(editingProxy?.has_password) &&
          !(values.password && values.password.trim().length > 0),
        no_proxy: values.no_proxy?.trim() ? values.no_proxy.trim() : null,
        description: values.description?.trim() ? values.description.trim() : null,
      });
      message.success(`已加密保存代理配置 ${targetId}`);
      setModalOpen(false);
      await loadProxies();
    } catch (err) {
      if (err && typeof err === "object" && "errorFields" in err) {
        return;
      }
      const msg = err instanceof ApiClientError ? err.message : String(err);
      message.error(msg);
    } finally {
      setSaving(false);
    }
  };

  const handleDelete = async (id: string) => {
    try {
      await deleteProxy(id);
      message.success(`已删除代理配置 ${id}`);
      await loadProxies();
    } catch (err) {
      if (err instanceof ApiClientError && err.status === 409) {
        message.error(`删除失败：${err.message}（请先卸载使用该代理的存储挂载）`);
        return;
      }
      const msg = err instanceof ApiClientError ? err.message : String(err);
      message.error(msg);
    }
  };

  return (
    <section className="xd-section">
      <Card
        title={
          <Space>
            <GlobalOutlined style={{ color: "#0F766E" }} />
            <span>全局代理配置 (HTTP / HTTPS / SOCKS5)</span>
            {dbKind && <Tag color="cyan">DB: {dbKind}</Tag>}
          </Space>
        }
        extra={
          <Space>
            <Button
              icon={<ReloadOutlined />}
              onClick={() => void loadProxies()}
              loading={loading}
            >
              刷新
            </Button>
            <Button
              type="primary"
              icon={<PlusOutlined />}
              onClick={openCreateModal}
            >
              新增代理配置
            </Button>
          </Space>
        }
      >
        <Alert
          type="info"
          showIcon
          style={{ marginBlockEnd: 16 }}
          message="全局管理 HTTP / HTTPS / SOCKS5 / SOCKS5h 代理配置文件（密码使用 XChaCha20Poly1305 加密落盘）；在「挂载管理」中可按存储源按需绑定指定代理，未绑定的存储保持直连。"
        />

        {errorMsg && (
          <Alert
            type="warning"
            showIcon
            message={errorMsg}
            style={{ marginBlockEnd: 16 }}
          />
        )}

        <Table<ProxySummary>
          rowKey="id"
          loading={loading}
          dataSource={proxies}
          pagination={false}
          columns={[
            {
              title: "代理 ID",
              dataIndex: "id",
              width: 150,
              render: (id: string) => (
                <Typography.Text className="xd-mono">{id}</Typography.Text>
              ),
            },
            {
              title: "名称",
              dataIndex: "name",
              width: 160,
            },
            {
              title: "协议",
              dataIndex: "protocol",
              width: 110,
              render: (proto: ProxyProtocol) => (
                <Tag color={PROTOCOL_TAG_COLOR[proto]}>
                  {proto.toUpperCase()}
                </Tag>
              ),
            },
            {
              title: "代理地址",
              dataIndex: "endpoint",
              render: (endpoint: string) => (
                <Typography.Text className="xd-mono">{endpoint}</Typography.Text>
              ),
            },
            {
              title: "认证",
              key: "auth",
              width: 140,
              render: (_, record) =>
                record.username || record.has_password ? (
                  <Tag color="green">
                    {record.username ?? "匿名"}
                    {record.has_password ? " + 密码" : ""}
                  </Tag>
                ) : (
                  <Tag>无认证</Tag>
                ),
            },
            {
              title: "No Proxy",
              dataIndex: "no_proxy",
              render: (val: string | null) =>
                val ? (
                  <Typography.Text className="xd-mono">{val}</Typography.Text>
                ) : (
                  "-"
                ),
            },
            {
              title: "备注",
              dataIndex: "description",
              render: (desc: string | null) => desc || "-",
            },
            {
              title: "更新时间",
              dataIndex: "updated_at_ms",
              width: 180,
              render: (ms: number) => formatTimestampMs(ms),
            },
            {
              title: "操作",
              key: "actions",
              width: 150,
              render: (_, record) => (
                <Space size="small">
                  <Button
                    size="small"
                    icon={<EditOutlined />}
                    onClick={() => openEditModal(record)}
                  >
                    编辑
                  </Button>
                  <Popconfirm
                    title={`确认删除代理配置 ${record.id}？`}
                    onConfirm={() => void handleDelete(record.id)}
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
        title={
          editingProxy
            ? `编辑代理配置: ${editingProxy.id}`
            : "新增全局代理配置"
        }
        open={modalOpen}
        confirmLoading={saving}
        onOk={() => void handleSave()}
        onCancel={() => setModalOpen(false)}
      >
        <Form form={form} layout="vertical">
          <Form.Item
            name="id"
            label="代理标识 (ID)"
            rules={[
              { required: true, message: "请输入代理 ID，例如 hk-clash" },
              {
                pattern: /^[^\s/\\]+$/,
                message: "不能包含空格、斜杠 / 或 \\",
              },
            ]}
          >
            <Input
              placeholder="例如 hk-clash 或 corp-http"
              disabled={Boolean(editingProxy)}
            />
          </Form.Item>

          <Form.Item
            name="name"
            label="显示名称"
            rules={[{ required: true, message: "请输入显示名称" }]}
          >
            <Input placeholder="例如 本地 Clash SOCKS5 / 公司出口 HTTP" />
          </Form.Item>

          <Space style={{ width: "100%" }} align="start">
            <Form.Item
              name="protocol"
              label="代理协议"
              rules={[{ required: true }]}
              style={{ minWidth: 220 }}
            >
              <Select
                options={[
                  {
                    label: "SOCKS5H（远程解析域名，推荐用于 Google Drive）",
                    value: "socks5h",
                  },
                  { label: "SOCKS5（本地解析域名）", value: "socks5" },
                  { label: "HTTP 代理", value: "http" },
                  { label: "HTTPS 代理", value: "https" },
                ]}
              />
            </Form.Item>

            <Form.Item
              name="host"
              label="主机 / IP"
              rules={[
                { required: true, message: "请输入主机名或 IP" },
                {
                  pattern: /^[^\s]+$/,
                  message: "不能包含空格（请勿带 http:// 等前缀）",
                },
              ]}
            >
              <Input placeholder="127.0.0.1" />
            </Form.Item>

            <Form.Item
              name="port"
              label="端口"
              rules={[{ required: true, message: "请输入端口" }]}
            >
              <InputNumber min={1} max={65535} style={{ width: 110 }} />
            </Form.Item>
          </Space>

          <Form.Item name="username" label="用户名（可选）">
            <Input placeholder="若代理需要认证可填写用户名" autoComplete="off" />
          </Form.Item>

          <Form.Item
            name="password"
            label={
              editingProxy?.has_password
                ? "密码（可选；留空则保留原加密密码）"
                : "密码（可选，支持 secret://<key>）"
            }
          >
            <Input.Password
              placeholder={
                editingProxy?.has_password
                  ? "留空保留现有密码，或输入新密码/secret://key"
                  : "可选代理密码，支持 secret://<key>"
              }
              autoComplete="off"
            />
          </Form.Item>

          <Form.Item name="no_proxy" label="绕过列表 No Proxy（可选）">
            <Input placeholder="localhost,127.0.0.1" />
          </Form.Item>

          <Form.Item name="description" label="备注说明（可选）">
            <Input placeholder="例如 Google Drive 专用科学出口" />
          </Form.Item>
        </Form>
      </Modal>
    </section>
  );
}
