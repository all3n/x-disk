import { useEffect, useRef } from "react";
import { Chart } from "@antv/g2";
import { Empty } from "antd";

export interface TelemetryPoint {
  time: string;
  metric: string;
  value: number;
}

interface MetricsChartProps {
  points: TelemetryPoint[];
  /** What the vertical axis counts; the series must share one unit for it to make sense. */
  yAxisTitle?: string;
}

export function MetricsChart({ points, yAxisTitle = "实时计数" }: MetricsChartProps) {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const chartRef = useRef<Chart | null>(null);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) {
      return;
    }

    const chart = new Chart({
      container: el,
      autoFit: true,
    });
    chart.options({
      type: "line",
      data: points,
      encode: {
        x: "time",
        y: "value",
        color: "metric",
      },
      scale: {
        color: {
          range: ["#0F766E", "#2563EB"],
        },
        y: {
          nice: true,
          domainMin: 0,
        },
      },
      style: {
        lineWidth: 2,
      },
      axis: {
        x: { title: false },
        y: { title: yAxisTitle },
      },
      legend: {
        color: { position: "top" },
      },
    });
    void chart.render();
    chartRef.current = chart;

    return () => {
      chartRef.current = null;
      chart.destroy();
    };
    // Initial mount creates the G2 instance; updates flow via changeData below.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [yAxisTitle]);

  useEffect(() => {
    if (chartRef.current && points.length > 0) {
      void chartRef.current.changeData(points);
    }
  }, [points]);

  if (points.length === 0) {
    return (
      <div className="xd-chart-box" style={{ display: "grid", placeItems: "center" }}>
        <Empty description="等待 SSE 实时指标流推送..." />
      </div>
    );
  }

  return <div ref={containerRef} className="xd-chart-box" aria-label="实时指标趋势图" />;
}
