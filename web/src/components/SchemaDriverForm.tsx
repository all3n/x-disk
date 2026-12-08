import { Fragment } from "react";
import { Form, Input, InputNumber, Select, Space, Switch, Tag, Typography } from "antd";
import type { FormInstance } from "antd";
import type {
  DriverOAuthFlow,
  JsonSchemaObject,
  JsonSchemaProperty,
  SecretSummary,
} from "../api/types";
import { OAuthFlowBox } from "./OAuthFlowBox";

interface SchemaDriverFormProps {
  schema: JsonSchemaObject;
  form: FormInstance;
  secrets: SecretSummary[];
  fieldPrefix?: string;
  preservedSecretFields?: string[];
  oauthFlow?: DriverOAuthFlow | null;
  driverKey?: string;
}

const DEFINITIONS = "#/definitions/";

/** Whether `prop` is a credential: written as a password, and kept by the gateway. */
function isSecretField(prop: JsonSchemaProperty, schema: JsonSchemaObject): boolean {
  if (prop.format === "password") {
    return true;
  }
  const branches = [...(prop.allOf ?? []), ...(prop.anyOf ?? []), ...(prop.oneOf ?? [])];
  if (branches.some((part) => part.format === "password")) {
    return true;
  }
  // The gateway names the type of a credential field (`SecretString`) in a reference, which
  // sits inside `allOf` / `anyOf` / `oneOf` once wrapped with descriptions or nullability.
  const references = [prop.$ref, ...branches.map((part) => part.$ref)].filter(
    (ref): ref is string => Boolean(ref)
  );
  return references.some((ref) => {
    if (ref === `${DEFINITIONS}SecretString`) {
      return true;
    }
    if (!ref.startsWith(DEFINITIONS)) {
      return false;
    }
    return schema.definitions?.[ref.slice(DEFINITIONS.length)]?.format === "password";
  });
}

function isBooleanField(prop: JsonSchemaProperty): boolean {
  if (prop.type === "boolean") {
    return true;
  }
  return Array.isArray(prop.type) && prop.type.includes("boolean");
}

function isNumberField(prop: JsonSchemaProperty): boolean {
  if (prop.type === "integer" || prop.type === "number") {
    return true;
  }
  return (
    Array.isArray(prop.type) &&
    (prop.type.includes("integer") || prop.type.includes("number"))
  );
}

function humanizeFieldLabel(name: string): string {
  return name
    .split("_")
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
    .join(" ");
}

/**
 * Pure JSON Schema driven form renderer for storage driver configurations.
 * Dynamically inspects `config_schema.properties` without hardcoding driver forms.
 */
export function SchemaDriverForm({
  schema,
  form,
  secrets,
  fieldPrefix = "config",
  preservedSecretFields = [],
  oauthFlow = null,
  driverKey = "driver",
}: SchemaDriverFormProps) {
  const preservedSet = new Set(preservedSecretFields);
  const properties = schema.properties ?? {};
  const requiredSet = new Set(schema.required ?? []);
  const oauthRank = (name: string): number => {
    if (!oauthFlow) {
      return 3;
    }
    if (name === oauthFlow.client_id_field) {
      return 0;
    }
    if (name === oauthFlow.client_secret_field) {
      return 1;
    }
    if (name === oauthFlow.target_field) {
      return 2;
    }
    return 3;
  };
  const entries = Object.entries(properties).sort(([a], [b]) => {
    const aReq = requiredSet.has(a) ? 0 : 1;
    const bReq = requiredSet.has(b) ? 0 : 1;
    if (aReq !== bReq) {
      return aReq - bReq;
    }
    const aRank = oauthRank(a);
    const bRank = oauthRank(b);
    if (aRank !== bRank) {
      return aRank - bRank;
    }
    return a.localeCompare(b);
  });

  if (entries.length === 0) {
    return (
      <Typography.Text type="secondary">
        该存储驱动无需额外配置参数。
      </Typography.Text>
    );
  }

  return (
    <>
      {entries.map(([key, prop]) => {
        const isRequired = requiredSet.has(key);
        const namePath = [fieldPrefix, key];
        const label = humanizeFieldLabel(key);
        const extraHelp = prop.description ? (
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            {prop.description}
          </Typography.Text>
        ) : undefined;

        const oauthHelper =
          oauthFlow && key === oauthFlow.target_field ? (
            <OAuthFlowBox
              spec={oauthFlow}
              form={form}
              driverKey={driverKey}
              fieldPrefix={fieldPrefix}
              preservedSecretFields={preservedSecretFields}
            />
          ) : null;

        if (isBooleanField(prop)) {
          return (
            <Fragment key={key}>
              <Form.Item
                name={namePath}
                label={label}
                valuePropName="checked"
                initialValue={Boolean(prop.default ?? false)}
                extra={extraHelp}
              >
                <Switch />
              </Form.Item>
              {oauthHelper}
            </Fragment>
          );
        }

        if (isNumberField(prop)) {
          return (
            <Fragment key={key}>
              <Form.Item
                name={namePath}
                label={label}
                initialValue={typeof prop.default === "number" ? prop.default : undefined}
                extra={extraHelp}
                rules={
                  isRequired ? [{ required: true, message: `请输入 ${label}` }] : undefined
                }
              >
                <InputNumber
                  style={{ inlineSize: "100%" }}
                  min={0}
                  precision={0}
                  placeholder={isRequired ? `必填数值：${label}` : `可选数值（留空使用默认值）`}
                />
              </Form.Item>
              {oauthHelper}
            </Fragment>
          );
        }

        if (isSecretField(prop, schema)) {
          const isPreserved = preservedSet.has(key);
          return (
            <Fragment key={key}>
              <Form.Item
                label={
                  <Space size={6}>
                    <span>{label}</span>
                    {isPreserved && <Tag color="green">已加密保存</Tag>}
                  </Space>
                }
                required={isRequired && !isPreserved}
                extra={
                  extraHelp ?? (
                    <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                      {isPreserved
                        ? "当前凭据已在服务端加密保存；留空将沿用原值，填入新值或 secret://<key> 可覆盖"
                        : "支持直接输入明文（后端加密落盘）或引用服务端托管密钥 secret://<key>"}
                    </Typography.Text>
                  )
                }
              >
                <Space direction="vertical" style={{ inlineSize: "100%" }} size={6}>
                  <Form.Item
                    name={namePath}
                    noStyle
                    rules={
                      isRequired && !isPreserved
                        ? [{ required: true, message: `请输入 ${label}` }]
                        : undefined
                    }
                  >
                    <Input.Password
                      placeholder={
                        isPreserved
                          ? "已加密保存，留空保持不变；输入新值或 secret://<key> 可覆盖"
                          : "输入凭据值，或填入 secret://<key>"
                      }
                      autoComplete="off"
                    />
                  </Form.Item>
                  {secrets.length > 0 && (
                    <Select
                      allowClear
                      size="small"
                      placeholder="快速引用服务端加密密钥 (secret://<key>)"
                      options={secrets.map((s) => ({
                        label: `secret://${s.key}${s.description ? ` (${s.description})` : ""}`,
                        value: `secret://${s.key}`,
                      }))}
                      onChange={(refVal: string | undefined) => {
                        if (refVal) {
                          form.setFieldValue(namePath, refVal);
                        }
                      }}
                    />
                  )}
                </Space>
              </Form.Item>
              {oauthHelper}
            </Fragment>
          );
        }

        return (
          <Fragment key={key}>
            <Form.Item
              name={namePath}
              label={label}
              initialValue={typeof prop.default === "string" ? prop.default : undefined}
              extra={extraHelp}
              rules={
                isRequired ? [{ required: true, message: `请输入 ${label}` }] : undefined
              }
            >
              <Input
                placeholder={
                  isRequired ? `必填：${label}` : `可选：${label}`
                }
              />
            </Form.Item>
            {oauthHelper}
          </Fragment>
        );
      })}
    </>
  );
}
