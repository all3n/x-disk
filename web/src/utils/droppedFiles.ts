/** A file on its way up, with the folder it sits in below the directory it was dropped on. */
export interface PickedFile {
  file: File;
  /** `/`-separated folders below the upload root; empty for a file at the top level. */
  relativeDir: string;
}

type WebkitEntry = FileSystemEntry;

function fileFromEntry(entry: WebkitEntry): Promise<File | null> {
  return new Promise((resolve) => {
    (entry as FileSystemFileEntry).file(resolve, () => resolve(null));
  });
}

/** Reads the children of a directory entry. A reader hands them out in batches, so it is asked until it comes back empty. */
function childrenOf(entry: WebkitEntry): Promise<WebkitEntry[]> {
  return new Promise((resolve, reject) => {
    const reader = (entry as FileSystemDirectoryEntry).createReader();
    const children: WebkitEntry[] = [];
    const next = () =>
      reader.readEntries((batch) => {
        if (batch.length === 0) {
          resolve(children);
          return;
        }
        children.push(...batch);
        next();
      }, reject);
    next();
  });
}

async function collectEntry(entry: WebkitEntry, dir: string, out: PickedFile[]): Promise<void> {
  if (entry.isFile) {
    const file = await fileFromEntry(entry);
    if (file) {
      out.push({ file, relativeDir: dir });
    }
    return;
  }
  if (!entry.isDirectory) {
    return;
  }
  for (const child of await childrenOf(entry)) {
    await collectEntry(child, dir ? `${dir}/${child.name}` : child.name, out);
  }
}

function dirOf(relativePath: string): string {
  const cut = relativePath.lastIndexOf("/");
  return cut < 0 ? "" : relativePath.slice(0, cut);
}

/** The folder of a file the browser itself enumerated, such as one picked with a directory input. */
export function withBrowserRelativeDir(files: FileList | File[]): PickedFile[] {
  return Array.from(files).map((file) => ({
    file,
    relativeDir: dirOf(file.webkitRelativePath),
  }));
}

/**
 * Everything dropped on the console. A dropped folder keeps its tree: the browser's entries
 * are walked when it offers them, otherwise the flat file list is taken as it is.
 */
export async function collectDroppedFiles(dataTransfer: DataTransfer): Promise<PickedFile[]> {
  const entries = Array.from(dataTransfer.items ?? [])
    .filter((item) => item.kind === "file")
    .map((item) => (item.webkitGetAsEntry ? item.webkitGetAsEntry() : null))
    .filter((entry): entry is WebkitEntry => entry !== null);
  if (entries.length === 0) {
    return withBrowserRelativeDir(dataTransfer.files);
  }
  const out: PickedFile[] = [];
  for (const entry of entries) {
    await collectEntry(entry, "", out);
  }
  return out;
}
