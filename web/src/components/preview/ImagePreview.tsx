import { useEffect, useState } from "react";
import {
  BorderOutlined,
  ExpandOutlined,
  RotateLeftOutlined,
  RotateRightOutlined,
  ZoomInOutlined,
  ZoomOutOutlined,
} from "@ant-design/icons";
import { Alert, Button, Space, Spin, Tag, Typography } from "antd";
import { davDownloadUrl, davFileUrl } from "../../api/client";
import type { EntryMeta } from "../../api/types";

interface ImagePreviewProps {
  entry: EntryMeta;
}

const MIN_SCALE = 0.25;
const MAX_SCALE = 4;

export function ImagePreview({ entry }: ImagePreviewProps) {
  const src = davFileUrl(entry.path);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(false);
  const [fitMode, setFitMode] = useState(true);
  const [scale, setScale] = useState(1);
  const [rotation, setRotation] = useState(0);
  const [checkerboard, setCheckerboard] = useState(false);
  const [naturalSize, setNaturalSize] = useState<{ w: number; h: number } | null>(null);

  useEffect(() => {
    setLoading(true);
    setError(false);
    setFitMode(true);
    setScale(1);
    setRotation(0);
    setNaturalSize(null);
  }, [entry.path]);

  const zoomBy = (delta: number) => {
    setFitMode(false);
    setScale((prev) => {
      const next = Math.round((prev + delta) * 100) / 100;
      return Math.min(MAX_SCALE, Math.max(MIN_SCALE, next));
    });
  };

  return (
    <div className="xd-preview-pane">
      <div className="xd-preview-toolbar">
        <Space wrap size={6}>
          <Button
            size="small"
            icon={<ZoomOutOutlined />}
            onClick={() => zoomBy(-0.25)}
            disabled={!fitMode && scale <= MIN_SCALE}
          >
            缩小
          </Button>
          <Tag style={{ margin: 0 }}>
            {fitMode ? "适应窗口" : `${Math.round(scale * 100)}%`}
          </Tag>
          <Button
            size="small"
            icon={<ZoomInOutlined />}
            onClick={() => zoomBy(0.25)}
            disabled={!fitMode && scale >= MAX_SCALE}
          >
            放大
          </Button>
          <Button
            size="small"
            type={fitMode ? "primary" : "default"}
            icon={<ExpandOutlined />}
            onClick={() => {
              setFitMode(true);
              setScale(1);
            }}
          >
            适应屏幕
          </Button>
          <Button
            size="small"
            type={!fitMode && scale === 1 ? "primary" : "default"}
            onClick={() => {
              setFitMode(false);
              setScale(1);
            }}
          >
            1:1 原图
          </Button>
          <Button
            size="small"
            icon={<RotateLeftOutlined />}
            onClick={() => setRotation((r) => (r - 90) % 360)}
            aria-label="逆时针旋转 90 度"
          />
          <Button
            size="small"
            icon={<RotateRightOutlined />}
            onClick={() => setRotation((r) => (r + 90) % 360)}
            aria-label="顺时针旋转 90 度"
          />
          <Button
            size="small"
            type={checkerboard ? "primary" : "default"}
            icon={<BorderOutlined />}
            onClick={() => setCheckerboard((v) => !v)}
          >
            透明网格
          </Button>
        </Space>
        {naturalSize && (
          <Typography.Text type="secondary" className="xd-mono" style={{ fontSize: 12 }}>
            {naturalSize.w} × {naturalSize.h} px
          </Typography.Text>
        )}
      </div>

      <div
        className={`xd-preview-stage xd-preview-image-stage${
          checkerboard ? " xd-preview-checkerboard" : ""
        }`}
      >
        {loading && !error && (
          <div className="xd-preview-center-overlay">
            <Spin tip="加载图片中..." />
          </div>
        )}
        {error ? (
          <Alert
            type="error"
            showIcon
            message="图片加载失败或当前浏览器不支持该格式"
            action={
              <Button
                size="small"
                href={davDownloadUrl(entry.path)}
                download={entry.name}
              >
                下载原图
              </Button>
            }
          />
        ) : (
          <img
            src={src}
            alt={entry.name}
            onLoad={(e) => {
              setLoading(false);
              setNaturalSize({
                w: e.currentTarget.naturalWidth,
                h: e.currentTarget.naturalHeight,
              });
            }}
            onError={() => {
              setLoading(false);
              setError(true);
            }}
            onDoubleClick={() => {
              setFitMode((prev) => {
                const nextFit = !prev;
                setScale(1);
                return nextFit;
              });
            }}
            style={{
              maxInlineSize: fitMode ? "100%" : "none",
              maxBlockSize: fitMode ? "100%" : "none",
              objectFit: "contain",
              transform: `scale(${fitMode ? 1 : scale}) rotate(${rotation}deg)`,
              transformOrigin: "center center",
              transition: "transform 0.15s ease",
              cursor: fitMode ? "zoom-in" : "zoom-out",
              userSelect: "none",
            }}
          />
        )}
      </div>
    </div>
  );
}
