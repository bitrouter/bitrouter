import { execFileSync } from "node:child_process";

function git(args: string[], cwd: string) {
  return execFileSync("git", args, { cwd, encoding: "utf8", maxBuffer: 16 * 1024 * 1024 }).trim();
}

const heading = /^## \[([0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?)\](?:\(|$)/m;

export function productRange(cwd: string, revision: string) {
  const head = git(["rev-parse", "--verify", `${revision}^{commit}`], cwd);
  const version = git(["show", `${head}:CHANGELOG.md`], cwd).match(heading)?.[1];
  if (!version) throw new Error("Missing previous product version in CHANGELOG.md");
  const tag = `v${version}`;
  // Pick the merge that introduced this version, even if a later commit edited its heading.
  const changes = git([
    "log", "--first-parent", "--reverse", "--format=%H", "-S", `## [${version}]`,
    head, "--", "CHANGELOG.md",
  ], cwd);
  for (const commit of changes.split("\n").filter(Boolean)) {
    if (git(["show", `${commit}:CHANGELOG.md`], cwd).match(heading)?.[1] !== version) continue;
    const manifest = Bun.TOML.parse(git(["show", `${commit}:Cargo.toml`], cwd));
    if (manifest.workspace?.package?.version !== version) {
      throw new Error(`Recorded release ${tag} disagrees with Cargo.toml at ${commit}`);
    }
    const hasTag = git(["tag", "--list", tag], cwd) === tag;
    if (hasTag && git(["rev-parse", `refs/tags/${tag}^{commit}`], cwd) !== commit) {
      throw new Error(`Release tag ${tag} differs from recorded release ${commit}`);
    }
    return { base: commit, head, compare: hasTag ? tag : commit };
  }
  throw new Error(`Cannot locate the first-parent introduction of ${tag}`);
}

function renderNotes(cwd: string, base: string, head: string, repoUrl: string) {
  return execFileSync("git-cliff", [
    "--config", ".github/release-cliff.toml", "--strip", "all", `${base}..${head}`,
  ], { cwd, env: { ...process.env, PRODUCT_REPO_URL: repoUrl }, encoding: "utf8", maxBuffer: 16 * 1024 * 1024 }).trim();
}

export function verifyChangelog(previous: string, candidate: string, title: string, notes: string) {
  const marker = /^## \[Unreleased\]$/m;
  if (!marker.test(previous)) throw new Error("Missing Unreleased heading");
  const expected = previous.replace(marker, line => [line, title, notes].filter(Boolean).join("\n\n"));
  const normalize = (s: string) => s.replace(/\n{3,}/g, "\n\n").trim();
  if (normalize(candidate) !== normalize(expected)) {
    throw new Error("Candidate CHANGELOG.md differs from the product commit range and existing release notes");
  }
}

if (import.meta.main) {
  const [, , mode, source, candidate] = process.argv;
  const cwd = process.cwd();
  if (mode === "--render") {
    const input = (await Bun.stdin.text()).trim();
    const match = /^product-release (\S+) (https?:\/\/\S+)$/.exec(input);
    if (!match) throw new Error("Expected release-plz version and repository URL");
    const [, version, repoUrl] = match;
    const { base, head, compare } = productRange(cwd, process.env.GITHUB_SHA || "HEAD");
    const notes = renderNotes(cwd, base, head, repoUrl);
    // release-plz appends the rendered body directly after the Unreleased heading.
    console.log(`\n## [${version}](${repoUrl}/compare/${compare}...v${version})\n\n${notes}`);
  } else if (mode === "--verify" && source && candidate && process.env.PRODUCT_REPO_URL) {
    const repoUrl = process.env.PRODUCT_REPO_URL;
    const { base, head, compare } = productRange(cwd, source);
    const notes = renderNotes(cwd, base, head, repoUrl);
    const version = Bun.TOML.parse(git(["show", `${candidate}:Cargo.toml`], cwd)).workspace.package.version;
    const previous = git(["show", `${head}:CHANGELOG.md`], cwd);
    const actual = git(["show", `${candidate}:CHANGELOG.md`], cwd);
    // A tag can be published after the candidate used the immutable commit link.
    const ref = compare !== base && actual.includes(`/compare/${base}...v${version})`) ? base : compare;
    const title = `## [${version}](${repoUrl}/compare/${ref}...v${version})`;
    verifyChangelog(previous, actual, title, notes);
  } else {
    throw new Error("Usage: product-release-notes.ts --render | --verify BASE CANDIDATE");
  }
}
