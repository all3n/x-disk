import { useEffect, useState } from "react";
import {
  CheckCircleOutlined,
  KeyOutlined,
  LinkOutlined,
  UploadOutlined,
} from "@ant-design/icons";
import {
  Alert,
  Button,
  Card,
  Input,
  Space,
  Tag,
  Typography,
  Upload,
  message,
} from "antd";
import type { FormInstance } from "antd";
import {
  ApiClientError,
  exchangeCredentialCode,
  parseCredentialFile,
} from "../api/client";
import type {
  DriverCredentialImport,
  ParseCredentialFileResponse,
} from "../api/types";
import { extractOAuthCode, formatOAuthExchangeError } from "../utils/oauth";

interface CredentialImportBoxProps {
  spec: DriverCredentialImport;
  form: FormInstance;
  driverKey: string;
  fieldPrefix?: string;
}

export function CredentialImportBox({
  spec,
  form,
  driverKey,
  fieldPrefix = "config",
}: CredentialImportBoxProps) {
  const [rawJson, setRawJson] = useState("");
  const [showPaste, setShowPaste] = useState(false);
  const [parsing, setParsing] = useState(false);
  const [parseError, setParseError] = useState<string | null>(null);
  const [parsed, setParsed] = useState<ParseCredentialFileResponse | null>(null);
  const [authCode, setAuthCode] = useState("");
  const [exchanging, setExchanging] = useState(false);

  useEffect(() => {
    setRawJson("");
    setShowPaste(false);
    setParseError(null);
    setParsed(null);
    setAuthCode("");
  }, [driverKey]);

  const applyFormFields = (fields: Record<string, string>) => {
    for (const [key, value] of Object.entries(fields)) {
      form.setFieldValue([fieldPrefix, key], value);
    }
  };

  const runParse = async (content: string) => {
    setParsing(true);
    setParseError(null);
    try {
      const res = await parseCredentialFile(spec.parse_endpoint, content);
      setParsed(res);
      if (Object.keys(res.fields).length > 0) {
        applyFormFields(res.fields);
      }
      if (res.missing_fields.length === 0) {
        message.success(`已自动识别 (${res.detected_format}) 并回填全部关键字段`);
      } else {
        message.info(
          `已识别 (${res.detected_format}) 并回填部分字段，缺少: ${res.missing_fields.join(", ")}`
        );
      }
    } catch (err) {
      const msg =
        err instanceof ApiClientError
          ? err.message
          : err instanceof Error
            ? err.message
            : "解析凭据文件失败";
      setParsed(null);
      setParseError(msg);
      message.error(msg);
    } finally {
      setParsing(false);
    }
  };

  const handleExchangeCode = async () => {
    if (!spec.exchange_endpoint) {
      return;
    }
    const cleanCode = extractOAuthCode(authCode);
    if (!cleanCode) {
      message.warning("请先粘贴授权码 code 或完整回调 URL");
      return;
    }

    const clientId = String(
      form.getFieldValue([fieldPrefix, "client_id"]) ?? ""
    ).trim();
    const clientSecret = String(
      form.getFieldValue([fieldPrefix, "client_secret"]) ?? ""
    ).trim();
    if (!clientId || !clientSecret) {
      message.warning("请先确保表单中已填写 client_id 与 client_secret");
      return;
    }

    setExchanging(true);
    try {
      const proxyId =
        String(form.getFieldValue("proxy_id") ?? "").trim() || null;
      const res = await exchangeCredentialCode(spec.exchange_endpoint, {
        client_id: clientId,
        client_secret: clientSecret,
        code: cleanCode,
        redirect_uri: parsed?.redirect_uri,
        token_uri: parsed?.token_uri,
        proxy_id: proxyId,
      });
      applyFormFields(res.fields);
      setParsed((prev) =>
        prev
          ? {
              ...prev,
              missing_fields: prev.missing_fields.filter(
                (f) => !(f in res.fields)
              ),
              fields: { ...prev.fields, ...res.fields },
            }
          : prev
      );
      setAuthCode("");
      message.success("已成功换取并回填 refresh_token");
    } catch (err) {
      message.error(formatOAuthExchangeError(err, "换取 refresh_token 失败"));
    } finally {
      setExchanging(false);
    }
  };

  return (
    <Card
      size="small"
      style={{ marginBlockEnd: 16, borderColor: "#99F6E4", background: "#F0FDFA" }}
      title={
        <Space>
          <KeyOutlined style={{ color: "#0F766E" }} />
          <span>{spec.label}</span>
        </Space>
      }
      extra={
        <Button
          size="small"
          type="link"
          onClick={() => setShowPaste((v) => !v)}
        >
          {showPaste ? "收起粘贴框" : "改为粘贴 JSON"}
        </Button>
      }
    >
      <Space direction="vertical" size="small" style={{ width: "100%" }}>
        <Typography.Text type="secondary">{spec.description}</Typography.Text>

        <Space wrap>
          <Upload
            accept={spec.accept}
            showUploadList={false}
            beforeUpload={(file) => {
              void file.text().then((content) => {
                setRawJson(content);
                return runParse(content);
              });
              return false;
            }}
          >
            <Button
              type="primary"
              ghost
              icon={<UploadOutlined />}
              loading={parsing}
            >
              上传凭据 JSON 文件
            </Button>
          </Upload>
          {parsed && (
            <Tag color="cyan" icon={<CheckCircleOutlined />}>
              格式：{parsed.detected_format}
              {parsed.project_id ? ` · ${parsed.project_id}` : ""}
            </Tag>
          )}
        </Space>

        {showPaste && (
          <Space direction="vertical" size="small" style={{ width: "100%" }}>
            <Input.TextArea
              rows={4}
              value={rawJson}
              onChange={(e) => setRawJson(e.target.value)}
              placeholder='粘贴 Google OAuth JSON（如 {"installed": {...}} 或 {"type":"authorized_user",...}）'
            />
            <Button
              size="small"
              loading={parsing}
              disabled={!rawJson.trim()}
              onClick={() => void runParse(rawJson)}
            >
              识别并回填表单
            </Button>
          </Space>
        )}

        {parseError && <Alert type="error" showIcon message={parseError} />}

        {parsed && (
          <Alert
            type={parsed.missing_fields.length === 0 ? "success" : "warning"}
            showIcon
            message={
              parsed.missing_fields.length === 0
                ? `已回填字段：${Object.keys(parsed.fields).join(", ")}`
                : `已回填：${Object.keys(parsed.fields).join(", ")}；仍缺少：${parsed.missing_fields.join(", ")}`
            }
            description={
              parsed.warnings.length > 0 ? (
                <ul style={{ margin: 0, paddingInlineStart: 18 }}>
                  {parsed.warnings.map((w, idx) => (
                    <li key={idx}>{w}</li>
                  ))}
                </ul>
              ) : undefined
            }
          />
        )}

        {spec.supports_auth_code_exchange &&
          spec.exchange_endpoint &&
          parsed?.auth_url &&
          parsed.missing_fields.includes("refresh_token") && (
            <Card size="small" style={{ background: "#FFFFFF" }}>
              <Space direction="vertical" size="small" style={{ width: "100%" }}>
                <Space wrap>
                  <Button
                    type="primary"
                    size="small"
                    icon={<LinkOutlined />}
                    href={parsed.auth_url}
                    target="_blank"
                    rel="noopener noreferrer"
                  >
                    1. 打开 Google 授权页获取授权码
                  </Button>
                  {parsed.redirect_uri && (
                    <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                      回调 URI: <code className="xd-mono">{parsed.redirect_uri}</code>
                    </Typography.Text>
                  )}
                </Space>
                <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                  授权后浏览器若跳转到 http://localhost/?code=... 无法打开页，直接复制地址栏完整 URL 或其中的 code 值粘贴到下方即可：
                </Typography.Text>
                <Space.Compact style={{ width: "100%" }}>
                  <Input.Password
                    value={authCode}
                    onChange={(e) => setAuthCode(e.target.value)}
                    placeholder="2. 粘贴授权码 code 或完整回调 URL"
                  />
                  <Button
                    type="primary"
                    loading={exchanging}
                    onClick={() => void handleExchangeCode()}
                  >
                    换取 Refresh Token
                  </Button>
                </Space.Compact>
                {spec.auth_tips && spec.auth_tips.length > 0 && (
                  <Alert
                    type="info"
                    showIcon
                    message="授权常见提示 (Tips)"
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
          )}
      </Space>
    </Card>
  );
}
