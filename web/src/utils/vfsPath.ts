/** Joins a directory and a name into a canonical VFS path. */
export function joinVfsPath(dir: string, name: string): string {
  const cleanName = name.replace(/^\/+|\/+$/g, "");
  if (dir === "/") {
    return `/${cleanName}`;
  }
  return `${dir.replace(/\/+$/, "")}/${cleanName}`;
}

/** The directory a path sits in; `/` for the root itself. */
export function parentOf(vfsPath: string): string {
  const cut = vfsPath.lastIndexOf("/");
  return cut <= 0 ? "/" : vfsPath.slice(0, cut);
}

/** The mount a path belongs to: its first segment (`/demo`), or `/` for the virtual root. */
export function mountOf(vfsPath: string): string {
  const first = vfsPath.split("/").find((segment) => segment.length > 0);
  return first ? `/${first}` : "/";
}

/** Whether `candidate` is `dir` itself or lies below it. */
export function isWithin(dir: string, candidate: string): boolean {
  return candidate === dir || candidate.startsWith(dir === "/" ? "/" : `${dir}/`);
}

/** The names of the entries a transfer acts on, shortened once there are too many to read. */
export function sourceLabel(sources: { name: string }[], limit = 3): string {
  const names = sources.slice(0, limit).map((item) => item.name);
  return sources.length > limit ? `${names.join("、")} 等 ${sources.length} 项` : names.join("、");
}
