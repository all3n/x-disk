import { useEffect, useRef, useState } from "react";
import {
  ApiClientError,
  davEnsureDir,
  davUpload,
  describeDavError,
  type DavUpload,
} from "../api/client";
import type { PickedFile } from "../utils/droppedFiles";
import { joinVfsPath } from "../utils/vfsPath";

export type UploadStatus = "queued" | "uploading" | "done" | "error" | "cancelled";

export interface UploadTask {
  id: number;
  /** The file's path below the directory it was dropped on; the name alone for a single file. */
  label: string;
  size: number;
  loaded: number;
  status: UploadStatus;
  error?: string;
}

/** Progress is pushed to the page at most this often, however often the browser reports. */
const PROGRESS_INTERVAL_MS = 80;
/** Uploads on the wire at the same time; each one holds its own request. */
const CONCURRENCY = 2;

interface Job {
  /** The directory the files were dropped on. */
  dir: string;
  file: PickedFile;
  taskId: number;
}

const labelOf = (file: PickedFile): string =>
  file.relativeDir ? `${file.relativeDir}/${file.file.name}` : file.file.name;

/**
 * Uploads files one after another, a few at a time, and reports the state of every task to
 * whoever subscribes. Each batch tells when its last file has settled.
 */
export class UploadQueue {
  private tasks: UploadTask[] = [];
  private pending: Job[] = [];
  private active = 0;
  private nextId = 1;
  private lastEmit = 0;
  private readonly handles = new Map<number, DavUpload>();
  private readonly listeners = new Set<() => void>();
  /** Files of each directory that have not settled yet. */
  private readonly open = new Map<string, number>();
  /** Directories this queue created already, so a dropped tree costs one request per folder. */
  private readonly madeDirs = new Set<string>();

  constructor(
    private readonly concurrency: number,
    private readonly onBatchSettled: (dir: string) => void
  ) {}

  get snapshot(): UploadTask[] {
    return this.tasks;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  enqueue(dir: string, files: PickedFile[]): void {
    const added = files.map((file) => {
      const taskId = this.nextId++;
      this.pending.push({ dir, file, taskId });
      const task: UploadTask = {
        id: taskId,
        label: labelOf(file),
        size: file.file.size,
        loaded: 0,
        status: "queued",
      };
      return task;
    });
    this.tasks = [...this.tasks, ...added];
    this.open.set(dir, (this.open.get(dir) ?? 0) + files.length);
    this.emit(true);
    this.pump();
  }

  /** Takes a queued task back, or aborts the upload of one that is on the wire. */
  cancel(id: number): void {
    const index = this.pending.findIndex((job) => job.taskId === id);
    const job = index >= 0 ? this.pending.splice(index, 1)[0] : null;
    if (job) {
      this.set(id, { status: "cancelled" });
      this.settle(job.dir);
      this.emit(true);
      return;
    }
    this.handles.get(id)?.abort();
  }

  clearFinished(): void {
    this.tasks = this.tasks.filter((task) => task.status === "queued" || task.status === "uploading");
    this.emit(true);
  }

  private set(id: number, patch: Partial<UploadTask>): void {
    this.tasks = this.tasks.map((task) => (task.id === id ? { ...task, ...patch } : task));
  }

  private emit(force = false): void {
    const now = Date.now();
    if (!force && now - this.lastEmit < PROGRESS_INTERVAL_MS) {
      return;
    }
    this.lastEmit = now;
    for (const listener of this.listeners) {
      listener();
    }
  }

  private settle(dir: string): void {
    const left = (this.open.get(dir) ?? 0) - 1;
    if (left > 0) {
      this.open.set(dir, left);
      return;
    }
    this.open.delete(dir);
    this.onBatchSettled(dir);
  }

  private pump(): void {
    while (this.active < this.concurrency && this.pending.length > 0) {
      const job = this.pending.shift();
      if (!job) {
        return;
      }
      this.active += 1;
      void this.run(job);
    }
  }

  /** Creates the folders of a dropped tree below `dir`, one level at a time. */
  private async ensureDirs(dir: string, relativeDir: string): Promise<void> {
    let current = dir;
    for (const segment of relativeDir.split("/")) {
      current = joinVfsPath(current, segment);
      if (!this.madeDirs.has(current)) {
        await davEnsureDir(current);
        this.madeDirs.add(current);
      }
    }
  }

  private async run(job: Job): Promise<void> {
    const { dir, file, taskId } = job;
    this.set(taskId, { status: "uploading" });
    this.emit(true);
    try {
      if (file.relativeDir) {
        await this.ensureDirs(dir, file.relativeDir);
      }
      const targetDir = file.relativeDir ? joinVfsPath(dir, file.relativeDir) : dir;
      const upload = davUpload(joinVfsPath(targetDir, file.file.name), file.file, (loaded) => {
        this.set(taskId, { loaded });
        this.emit();
      });
      this.handles.set(taskId, upload);
      await upload.done;
      this.set(taskId, { status: "done", loaded: file.file.size });
    } catch (err) {
      const aborted = err instanceof ApiClientError && err.code === "UPLOAD_ABORTED";
      this.set(taskId, {
        status: aborted ? "cancelled" : "error",
        error: aborted ? undefined : describeDavError(err, "上传失败"),
      });
    } finally {
      this.handles.delete(taskId);
      this.active -= 1;
      this.settle(dir);
      this.emit(true);
      this.pump();
    }
  }
}

/** The upload queue of the files page and the tasks it is working on. */
export function useUploadQueue(onBatchSettled: (dir: string) => void) {
  // The settled callback is read through a ref, so the queue itself lives as long as the page.
  const settled = useRef(onBatchSettled);
  settled.current = onBatchSettled;
  const queue = useRef<UploadQueue | null>(null);
  if (!queue.current) {
    queue.current = new UploadQueue(
      CONCURRENCY,
      (dir) => settled.current(dir)
    );
  }
  const [tasks, setTasks] = useState<UploadTask[]>(() => queue.current?.snapshot ?? []);

  useEffect(() => {
    const instance = queue.current;
    if (!instance) {
      return;
    }
    setTasks(instance.snapshot);
    return instance.subscribe(() => setTasks(instance.snapshot));
  }, []);

  return { tasks, queue: queue.current };
}
