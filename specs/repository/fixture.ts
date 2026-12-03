import type { Tree } from "./tree";

export function snapshot(contents: Record<string, string>): Tree {
  return {
    files: new Set(Object.keys(contents)),
    symlinks: new Set(),
    matchingText: (terms) =>
      Object.keys(contents).filter(
        (file) =>
          !contents[file].includes("\0") &&
          terms.some((term) =>
            contents[file].toLowerCase().includes(term.toLowerCase()),
          ),
      ),
    read: (file) => contents[file],
  };
}
