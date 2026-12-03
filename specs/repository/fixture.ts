import type { Tree } from "./tree";

export function snapshot(contents: Record<string, string>): Tree {
  return {
    files: new Set(Object.keys(contents)),
    symlinks: new Set(),
    read: (file) => contents[file],
  };
}
