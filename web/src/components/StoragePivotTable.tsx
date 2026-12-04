import { useEffect, useRef } from "react";
import { PivotSheet, type S2DataConfig, type S2Options } from "@antv/s2";
import { Empty } from "antd";
import { formatBytes } from "../utils/format";

export interface StoragePivotRow {
  mount: string;
  category: string;
  file_count: number;
  total_bytes: number;
}

interface StoragePivotTableProps {
  rows: StoragePivotRow[];
}

export function StoragePivotTable({ rows }: StoragePivotTableProps) {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const sheetRef = useRef<PivotSheet | null>(null);

  useEffect(() => {
    const el = containerRef.current;
    if (!el || rows.length === 0) {
      return;
    }

    const dataCfg: S2DataConfig = {
      fields: {
        rows: ["mount"],
        columns: ["category"],
        values: ["file_count", "total_bytes"],
        valueInCols: true,
      },
      meta: [
        { field: "mount", name: "挂载点" },
        { field: "category", name: "文件类型" },
        { field: "file_count", name: "文件数" },
        {
          field: "total_bytes",
          name: "占用空间",
          formatter: (val) => formatBytes(Number(val) || 0),
        },
      ],
      data: rows as unknown as Record<string, string | number>[],
    };

    const options: S2Options = {
      width: Math.max(el.clientWidth, 480),
      height: 400,
      totals: {
        row: {
          showGrandTotals: true,
          showSubTotals: false,
          grandTotalsLabel: "全部挂载汇总",
        },
        col: {
          showGrandTotals: true,
          showSubTotals: false,
          grandTotalsLabel: "全部分类汇总",
        },
      },
    };

    const s2 = new PivotSheet(el, dataCfg, options);
    void s2.render();
    sheetRef.current = s2;

    const resizeObserver = new ResizeObserver((entries) => {
      const entry = entries[0];
      if (!entry || !sheetRef.current) {
        return;
      }
      const nextWidth = Math.floor(entry.contentRect.width);
      if (nextWidth > 200) {
        sheetRef.current.changeSheetSize(nextWidth, 400);
        void sheetRef.current.render(false);
      }
    });
    resizeObserver.observe(el);

    return () => {
      resizeObserver.disconnect();
      sheetRef.current = null;
      s2.destroy();
      el.innerHTML = "";
    };
  }, [rows]);

  if (rows.length === 0) {
    return (
      <div className="xd-pivot-box" style={{ display: "grid", placeItems: "center" }}>
        <Empty description="当前挂载下暂无可透视的文件数据" />
      </div>
    );
  }

  return <div ref={containerRef} className="xd-pivot-box" aria-label="多云空间多维透视表" />;
}
