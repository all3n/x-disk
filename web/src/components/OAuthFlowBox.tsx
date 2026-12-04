import { useEffect, useMemo, useState } from "react";
import {
  CheckCircleOutlined,
  KeyOutlined,
  LinkOutlined,
  SettingOutlined,
} from "@ant-design/icons";
import {
  Alert,
  Button,
  Card,
  Form,
  Input,
  Space,
  Tag,
  Typography,
  message,
} from "antd";
import type { FormInstance } from "antd";
import { exchangeCredentialCode } from "../api/client";
import type { DriverOAuthFlow } from "../api/types";
import { extractOAuthCode, formatOAuthExchangeError } from "../utils/oauth";

interface OAuthFlowBoxProps {
  spec: DriverOAuthFlow;
  form: FormInstance;
  driverKey: string;
  fieldPrefix?: string;
  preservedSecretFields?: string[];
}

/**
 * Spec-driven OAuth 2.0 authorization & code-exchange helper widget.
 * Driven entirely by `DriverOAuthFlow` metadata returned from `/api/v1/drivers/schemas`.
 */
export function OAuthFlowBox({
  spec,
  form,
  driverKey,
  fieldPrefix = "config",
  preservedSecretFields = [],
}: OAuthFlowBoxProps) {
  const [redirectUri, setRedirectUri] = useState(spec.default_redirect_uri);
  const [editingRedirect, setEditingRedirect] = useState(false);
  const [authCode, setAuthCode] = useState("");
  const [exchanging, setExchanging] = useState(false);

  const clientIdRaw = Form.useWatch([fieldPrefix, spec.client_id_field], form);
  const clientSecretRaw = Form.useWatch([fieldPrefix, spec.client_secret_field], form);
  const targetValRaw = Form.useWatch([fieldPrefix, spec.target_field], form);

  const clientId = String(clientIdRaw ?? "").trim();
  const clientSecret = String(clientSecretRaw ?? "").trim();
  const hasTargetValue =
    String(targetValRaw ?? "").trim().length > 0 ||
    preservedSecretFields.includes(spec.target_field);
  const isSecretPreserved = preservedSecretFields.includes(spec.client_secret_field);

  useEffect(() => {
    setRedirectUri(spec.default_redirect_uri);
    setEditingRedirect(false);
    setAuthCode("");
  }, [driverKey, spec.default_redirect_uri]);

  const effectiveRedirectUri = redirectUri.trim() || spec.default_redirect_uri;

  const authorizeUrl = useMemo(() => {
    if (!clientId) {
      return "";
    }
    return spec.authorize_url_template
      .replace("{client_id}", encodeURIComponent(clientId))
      .replace("{redirect_uri}", encodeURIComponent(effectiveRedirectUri));
  }, [clientId, effectiveRedirectUri, spec.authorize_url_template]);

  const handleExchangeCode = async () => {
    const cleanCode = extractOAuthCode(authCode);
    if (!cleanCode) {
      message.warning("请先粘贴授权码 code 或完整回调 URL");
      return;
    }
    if (!clientId) {
      message.warning(`请先在上方填写 ${spec.client_id_field}`);
      return;
    }
    if (!clientSecret) {
      message.warning(
        isSecretPreserved
          ? `换取新凭证需要明文或 secret://<key> 形式的 ${spec.client_secret_field}，请先重新填写或引用 secret://`
          : `请先在上方填写 ${spec.client_secret_field}（或选择 secret://<key>）`
      );
      return;
    }

    setExchanging(true);
    try {
      const proxyId = String(form.getFieldValue("proxy_id") ?? "").trim() || null;
      const res = await exchangeCredentialCode(spec.exchange_endpoint, {
        client_id: clientId,
        client_secret: clientSecret,
        code: cleanCode,
        redirect_uri: effectiveRedirectUri,
        proxy_id: proxyId,
      });
      for (const [key, value] of Object.entries(res.fields)) {
        form.setFieldValue([fieldPrefix, key], value);
      }
      setAuthCode("");
      message.success(`已成功换取并回填 ${spec.target_field}`);
    } catch (err) {
      message.error(
        formatOAuthExchangeError(err, `换取 ${spec.target_field} 失败`)
      );
    } finally {
      setExchanging(false);
    }
  };

  return (
    <Card
      size="small"
      style={{ marginBlockEnd: 16, borderColor: "#99F6E4", background: "#F0FDFA" }}
      title={
        <Space size={8}>
          <KeyOutlined style={{ color: "#0F766E" }} />
          <span>{spec.label}</span>
          {hasTargetValue && (
            <Tag color="green" icon={<CheckCircleOutlined />}>
              已就绪
            </Tag>
          )}
        </Space>
      }
      extra={
        <Button
          size="small"
          type="link"
          icon={<SettingOutlined />}
          onClick={() => setEditingRedirect((v) => !v)}
        >
          {editingRedirect ? "收起回调设置" : "自定义回调 URI"}
        </Button>
      }
    >
      <Space direction="vertical" size="small" style={{ inlineSize: "100%" }}>
        <Typography.Text type="secondary">{spec.description}</Typography.Text>

        {editingRedirect && (
          <Input
            size="small"
            addonBefore="redirect_uri"
            value={redirectUri}
            onChange={(e) => setRedirectUri(e.target.value)}
            placeholder={spec.default_redirect_uri}
          />
        )}

        <Space wrap align="center">
          <Button
            type="primary"
            size="small"
            icon={<LinkOutlined />}
            disabled={!authorizeUrl}
            href={authorizeUrl || undefined}
            target="_blank"
            rel="noopener noreferrer"
          >
            {spec.authorize_button_label}
          </Button>
          {!clientId ? (
            <Typography.Text type="warning" style={{ fontSize: 12 }}>
              请先在上方填写 {spec.client_id_field} 后再打开授权页
            </Typography.Text>
          ) : (
            <Typography.Text type="secondary" style={{ fontSize: 12 }}>
              redirect_uri: <code className="xd-mono">{effectiveRedirectUri}</code>
            </Typography.Text>
          )}
        </Space>

        <Space.Compact style={{ inlineSize: "100%" }}>
          <Input.Password
            value={authCode}
            onChange={(e) => setAuthCode(e.target.value)}
            placeholder={spec.code_placeholder}
            autoComplete="off"
          />
          <Button
            type="primary"
            loading={exchanging}
            onClick={() => void handleExchangeCode()}
          >
            换取并回填
          </Button>
        </Space.Compact>

        {spec.auth_tips && spec.auth_tips.length > 0 && (
          <Alert
            type="info"
            showIcon
            message="授权说明 (Tips)"
            description={
              <ul style={{ margin: 0, paddingInlineStart: 18 }}>
                {spec.auth_tips.map((tip, idx) => (
                  <li key={idx}>{tip}</li>
                ))}
              </ul>
            }
          />
        )}
      </Space>
    </Card>
  );
}
