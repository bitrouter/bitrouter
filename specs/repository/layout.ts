import { posix as path } from "node:path";
import type { Tree } from "./tree";

const document = /\.(?:md|markdown|mdx|adoc|asciidoc|rst|txt)$/i;
const image = /\.(?:png|jpe?g|gif|webp|avif|svg)$/i;
const rootRoles = new Set([
  "README.md",
  "DEVELOPMENT.md",
  "AGENTS.md",
  "CONTRIBUTING.md",
  "CHANGELOG.md",
]);
const indexes = new Set([
  "specs/README.md",
  "specs/protocol/README.md",
  "specs/behavior/README.md",
]);
const specRoot =
  /^specs\/(?:repository(?=\/)|(?:protocol|behavior)\/[a-z0-9]+(?:-[a-z0-9]+)*(?=\/))/;

export function projectRoot(file: string): string | undefined {
  return file.match(specRoot)?.[0];
}

export function contractIdentifier(markdown: string): string | undefined {
  return /^Status:[^\n]*?`([a-z][a-z0-9-]*\/\d+\.\d+\.\d+(?:[-+][a-z0-9.+-]+)?)`/im.exec(
    markdown,
  )?.[1];
}

function links(markdown: string) {
  const targets: string[] = [];
  const anchors = new Set<string>();
  Bun.markdown.render(markdown, {
    link(label, { href }) {
      targets.push(href);
      return label;
    },
    image(alt, { src }) {
      targets.push(src);
      return alt;
    },
    codespan(value) {
      return value;
    },
    strong(value) {
      return value;
    },
    emphasis(value) {
      return value;
    },
    heading(title) {
      const slug = title
        .toLowerCase()
        .trim()
        .replace(/[^\p{L}\p{M}\p{N}_ -]/gu, "")
        .replace(/ /g, "-");
      let id = slug;
      for (let i = 1; anchors.has(id); i++) id = `${slug}-${i}`;
      anchors.add(id);
      return title;
    },
  });
  // Markdown also permits responsive HTML images, as used in the root README.
  const prose = markdown.replace(/^`{3,}[^\n]*\n[\s\S]*?^`{3,}\s*$/gm, "");
  for (const tag of prose.matchAll(/<(?:img|source)\b[^>]*>/gi)) {
    for (const attr of tag[0].matchAll(/\s(src|srcset)=["']([^"']+)["']/gi)) {
      for (const candidate of attr[2].split(","))
        targets.push(candidate.trim().split(/\s+/)[0]);
    }
  }
  return { targets, anchors };
}

export function project(tree: Tree, root: string) {
  const entry = root + "/README.md";
  if (!tree.files.has(entry)) return;
  const body = tree.read(entry);
  const id = /^Project ID: `([a-z0-9]+(?:-[a-z0-9]+)*)`$/m.exec(body)?.[1];
  const coverage = /^Coverage: (.+)$/m.exec(body)?.[1] ?? "";
  const deferred =
    coverage.startsWith("TODO ") && coverage.slice(5).trim().length > 0;
  return { entry, id, deferred, evidence: links(coverage).targets };
}

function cargoReadmes(tree: Tree): Set<string> {
  const allowed = new Set<string>();
  if (!tree.files.has("Cargo.toml") || tree.symlinks.has("Cargo.toml"))
    return allowed;
  const { workspace: ws } = Bun.TOML.parse(tree.read("Cargo.toml")) as {
    workspace?: { members?: string[]; exclude?: string[] };
  };
  const patterns = (items: string[] = []) =>
    items.map((glob) => new Bun.Glob(glob));
  const members = patterns(ws?.members),
    excluded = patterns(ws?.exclude);
  for (const file of tree.files) {
    if (path.basename(file) !== "Cargo.toml" || tree.symlinks.has(file)) continue;
    const dir = path.dirname(file);
    if (
      !members.some((g) => g.match(dir)) ||
      excluded.some((g) => g.match(dir))
    )
      continue;
    const { package: pkg } = Bun.TOML.parse(tree.read(file)) as {
      package?: { readme?: string | boolean; publish?: boolean | string[] };
    };
    if (!pkg || pkg.publish === false || pkg.readme === false) continue;
    const readme = typeof pkg.readme === "string" ? pkg.readme : "README.md";
    allowed.add(path.join(dir, readme));
    allowed.add(path.join(dir, "public-api-deps.txt"));
  }
  return allowed;
}

function localTarget(from: string, href: string) {
  if (!href || /^(?:[a-z][a-z\d+.-]*:|\/\/)/i.test(href)) return;
  const [name, fragment] = href.split("#", 2);
  const local = decodeURIComponent(name.split("?")[0]);
  const file = !local
    ? from
    : local.startsWith("/")
      ? path.normalize(local.slice(1))
      : path.join(path.dirname(from), local);
  return {
    file: file.replace(/\/$/, ""),
    anchor: fragment && decodeURIComponent(fragment),
  };
}

export function checkLayout(tree: Tree): string[] {
  const errors: string[] = [];
  const allowed = cargoReadmes(tree);
  const projects = new Set<string>();
  const directories = new Set<string>();
  const pages = new Map<string, ReturnType<typeof links>>();
  const edges = new Map<string, Set<string>>();
  const ids = new Set<string>();
  for (const file of tree.files) {
    for (let dir = path.dirname(file); dir !== "."; dir = path.dirname(dir))
      directories.add(dir);
    const root = projectRoot(file);
    if (root) projects.add(root);
    if (file.startsWith("specs/")) {
      if (
        tree.symlinks.has(file) ||
        (!indexes.has(file) &&
          !root &&
          !/^specs\/behavior\/vitest(?:\.live)?\.config\.ts$/.test(file)) ||
        !(/\.(?:md|json|ts)$/.test(file) || image.test(file))
      )
        errors.push(`Unowned or unsupported specification material: ${file}`);
      if (file.endsWith(".md") && !tree.symlinks.has(file))
        pages.set(file, links(tree.read(file)));
      continue;
    }
    if (!document.test(file)) continue;
    if (file === "AGENTS.md" || file === "CONTRIBUTING.md") {
      if (
        !links(tree.read(file)).targets.some(
          (link) =>
            localTarget(file, link)?.file === "specs/repository/README.md",
        )
      ) {
        errors.push(
          `Contributor entry must link the pre-commit rules: ${file}`,
        );
      }
    }
    if (tree.symlinks.has(file)) {
      if (
        file !== "CLAUDE.md" ||
        tree.read(file) !== "AGENTS.md" ||
        !tree.files.has("AGENTS.md")
      )
        errors.push(`Invalid documentation alias: ${file}`);
      continue;
    }
    if (file.startsWith("docs/")) {
      if (!file.endsWith(".md"))
        errors.push(`User guides must be plain Markdown: ${file}`);
      else pages.set(file, links(tree.read(file)));
      continue;
    }
    if (
      /^website\/src\/content\/notes\/.+\.md$/.test(file) ||
      /^website\/public\/[^/]+\.txt$/.test(file)
    )
      continue;
    const skill =
      /^skills\/([^/]+)\/(?:SKILL\.md|references\/(?!.*\bSKILL\.md$).+\.md)$/.exec(
        file,
      );
    if (skill && tree.files.has(`skills/${skill[1]}/SKILL.md`)) continue;
    if (
      !rootRoles.has(file) &&
      file !== ".github/copilot-instructions.md" &&
      !allowed.has(file)
    )
      errors.push(`Document has no repository or distribution role: ${file}`);
  }
  for (const root of projects) {
    const info = project(tree, root);
    if (!info?.id) {
      errors.push(`Project needs an entry and stable ID: ${root}`);
      continue;
    }
    if (ids.has(info.id)) errors.push(`Duplicate project ID: ${info.id}`);
    ids.add(info.id);
    if (
      root.startsWith("specs/protocol/") &&
      !contractIdentifier(tree.read(info.entry))
    )
      errors.push(
        `Protocol entry needs a versioned contract in its Status line: ${info.entry}`,
      );
    if (info.deferred && root !== "specs/repository") continue;
    if (
      !info.evidence.length ||
      info.evidence.some((href) => {
        const file = localTarget(info.entry, href)?.file;
        return (
          !file ||
          !tree.files.has(file) ||
          !(
            file.endsWith(".rs") ||
            (file.startsWith(root + "/") && file.endsWith(".test.ts"))
          )
        );
      })
    )
      errors.push(
        `Coverage must link verification sources or state a deferred scenario: ${info.entry}`,
      );
  }
  for (const [from, page] of pages) {
    const outgoing = new Set<string>();
    edges.set(from, outgoing);
    for (const href of page.targets) {
      const target = localTarget(from, href);
      if (!target) continue;
      const file = directories.has(target.file)
        ? target.file + "/README.md"
        : target.file;
      outgoing.add(file);
      if (!tree.files.has(file) && !directories.has(target.file))
        errors.push(`Broken link in ${from}: ${href}`);
      else if (
        target.anchor &&
        pages.has(file) &&
        !pages.get(file)!.anchors.has(target.anchor)
      )
        errors.push(`Missing heading in ${from}: ${href}`);
    }
  }
  const reachable = (start: string, within: string) => {
    const seen = new Set([start]);
    for (const from of seen)
      for (const to of edges.get(from) ?? [])
        if (to.startsWith(within)) seen.add(to);
    return seen;
  };
  const indexed = reachable("specs/README.md", "specs/");
  const guides = reachable("docs/README.md", "docs/");
  for (const file of pages.keys())
    if (file.startsWith("docs/") && !guides.has(file))
      errors.push(`Unindexed user guide: ${file}`);
  const rootImages = new Set(
    tree.files.has("README.md")
      ? links(tree.read("README.md")).targets.map(
          (h) => localTarget("README.md", h)?.file,
        )
      : [],
  );
  for (const file of tree.files) {
    if (
      file.startsWith("assets/") &&
      (!image.test(file) || !rootImages.has(file))
    )
      errors.push(`Root asset has no README use: ${file}`);
  }
  for (const root of projects) {
    const entry = root + "/README.md";
    if (!indexed.has(entry)) errors.push(`Unindexed project: ${entry}`);
    const reached = reachable(entry, root + "/");
    for (const file of tree.files) {
      if (
        file.startsWith(root + "/") &&
        (/\.(?:md|json)$/.test(file) || image.test(file)) &&
        !reached.has(file)
      )
        errors.push(`Unreferenced project material: ${file}`);
    }
  }
  return errors;
}
