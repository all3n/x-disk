import { useEffect, useRef, useState } from "react";
import {
  CopyOutlined,
  DownloadOutlined,
  SoundOutlined,
  VideoCameraOutlined,
} from "@ant-design/icons";
import { Alert, Button, Select, Space, Typography, message } from "antd";
import { davDownloadUrl, davFileUrl } from "../../api/client";
import type { EntryMeta } from "../../api/types";
import { formatBytes } from "../../utils/format";

interface MediaPreviewProps {
  entry: EntryMeta;
  kind: "video" | "audio";
}

const SPEED_OPTIONS = [
  { label: "0.75x", value: 0.75 },
  { label: "1.0x", value: 1 },
  { label: "1.25x", value: 1.25 },
  { label: "1.5x", value: 1.5 },
  { label: "2.0x", value: 2 },
];

export function MediaPreview({ entry, kind }: MediaPreviewProps) {
  const url = davFileUrl(entry.path);
  const mediaRef = useRef<HTMLVideoElement | HTMLAudioElement | null>(null);
  const [playbackRate, setPlaybackRate] = useState(1);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  useEffect(() => {
    setPlaybackRate(1);
    setErrorMsg(null);
    return () => {
      mediaRef.current?.pause();
    };
  }, [entry.path]);

  useEffect(() => {
    if (mediaRef.current) {
      mediaRef.current.playbackRate = playbackRate;
    }
  }, [playbackRate]);

  const copyDirectLink = async () => {
    const fullUrl = `${window.location.origin}${url}`;
    try {
      await navigator.clipboard.writeText(fullUrl);
      message.success("已复制流媒体直链（可粘贴至 VLC / IINA / PotPlayer）");
    } catch {
      message.info(fullUrl);
    }
  };

  return (
    <div className="xd-preview-pane">
      <div className="xd-preview-toolbar">
        <Space wrap size={8}>
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            倍速：
          </Typography.Text>
          <Select
            size="small"
            value={playbackRate}
            style={{ inlineSize: 88 }}
            options={SPEED_OPTIONS}
            onChange={(val) => setPlaybackRate(val)}
          />
          <Button size="small" icon={<CopyOutlined />} onClick={() => void copyDirectLink()}>
            复制直链（VLC / IINA）
          </Button>
        </Space>
        <Typography.Text type="secondary" style={{ fontSize: 12 }}>
          支持 HTTP Range 拖动定位
        </Typography.Text>
      </div>

      {errorMsg && (
        <Alert
          type="warning"
          showIcon
          style={{ marginBlockEnd: 12 }}
          message={errorMsg}
          description="部分封装或编码（如 MKV、AVI、HEVC/H.265、AC3 音轨）可能不受当前浏览器原生解码器支持，建议复制直链在本地播放器（VLC / IINA / PotPlayer）中打开，或直接下载。"
          action={
            <Space direction="vertical" size={6}>
              <Button size="small" icon={<CopyOutlined />} onClick={() => void copyDirectLink()}>
                复制直链
              </Button>
              <Button
                size="small"
                type="primary"
                icon={<DownloadOutlined />}
                href={davDownloadUrl(entry.path)}
                download={entry.name}
              >
                下载
              </Button>
            </Space>
          }
        />
      )}

      {kind === "video" ? (
        <div className="xd-preview-stage xd-preview-video-stage">
          <video
            key={url}
            ref={(el) => {
              mediaRef.current = el;
            }}
            controls
            playsInline
            preload="metadata"
            width={960}
            height={540}
            src={url}
            onLoadedMetadata={() => {
              if (mediaRef.current) {
                mediaRef.current.playbackRate = playbackRate;
              }
            }}
            onError={() => {
              setErrorMsg(`无法在浏览器中直接播放视频「${entry.name}」`);
            }}
            style={{
              inlineSize: "100%",
              blockSize: "100%",
              maxBlockSize: "100%",
              objectFit: "contain",
              borderRadius: 6,
            }}
          >
            <VideoCameraOutlined />
          </video>
        </div>
      ) : (
        <div className="xd-preview-stage xd-preview-audio-stage">
          <div className="xd-audio-card">
            <div className="xd-audio-icon">
              <SoundOutlined style={{ fontSize: 32, color: "#0F766E" }} />
            </div>
            <Typography.Title level={5} style={{ marginBlock: 4, textAlign: "center" }}>
              {entry.name}
            </Typography.Title>
            <Typography.Text type="secondary" style={{ marginBlockEnd: 16 }}>
              {formatBytes(entry.size)}
            </Typography.Text>
            <audio
              key={url}
              ref={(el) => {
                mediaRef.current = el;
              }}
              controls
              preload="metadata"
              src={url}
              onLoadedMetadata={() => {
                if (mediaRef.current) {
                  mediaRef.current.playbackRate = playbackRate;
                }
              }}
              onError={() => {
                setErrorMsg(`无法在浏览器中直接播放音频「${entry.name}」`);
              }}
              style={{ inlineSize: "100%" }}
            />
          </div>
        </div>
      )}
    </div>
  );
}
