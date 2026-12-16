import { spawnSync } from "node:child_process";
import { rustChecks } from "./crates";
import { env, setOutput, tasks } from "./process";

const crossProduct = new Set([
  "specs/behavior/bro/skill-names.json",
  "apps/bro/Cargo.toml",
  ...["main", "gateway", "runner", "tree", "acp", "acp/serve"].map(
    (s) => "apps/bro/src/" + s + ".rs",
  ),
  "apps/bitrouter/tests/product_process.rs",
  "apps/bitrouter/tests/support/product_bro.rs",
  ".github/scripts/ci-bro-sandbox.sh",
]);
const rootDocs = new Set([
  "DEVELOPMENT.md",
  "README.md",
  "CHANGELOG.md",
  "CONTRIBUTING.md",
  "LICENSE",
]);

export function selection(paths: string[] | null) {
  let bro = false,
    gateway = false,
    shared = paths === null,
    registry = paths === null,
    website = paths === null;
  for (const path of paths ?? []) {
    if (/^(?:website|docs)\//.test(path) || path === ".github/workflows/pages.yml") {
      website = true;
      continue;
    }
    if (["package.json", "bun.lock", ".github/workflows/ci.yml"].includes(path))
      website = true;
    if (path.startsWith("apps/bro/registry-dist/")) {
      bro = registry = true;
    } else if (path.startsWith("apps/bitrouter/registry-dist/")) {
      gateway = registry = true;
    } else if (/^(?:dist\/)?registry\//.test(path)) registry = true;
    else if (path.startsWith("specs/protocol/")) shared = true;
    else if (crossProduct.has(path) || path.startsWith("apps/bro/src/acp/serve/"))
      bro = gateway = true;
    else if (path.startsWith("specs/behavior/bro/")) bro = true;
    else if (path.startsWith("specs/behavior/")) gateway = true;
    else if (path.startsWith("specs/") || rootDocs.has(path)) continue;
    else if (path.startsWith("apps/bro/")) bro = true;
    else if (
      /^(?:helpers\/behavior-upstream|apps\/bitrouter|templates)\//.test(path)
    )
      gateway = true;
    else shared = true;
  }
  if (shared) bro = gateway = true;
  const packages = shared
    ? ["--workspace"]
    : [
        ...(bro ? ["-p", "bitrouter-bro"] : []),
        ...(gateway ? ["-p", "bitrouter"] : []),
      ];
  return { bro, gateway, shared, registry, website, "cargo-args": packages.join(" ") };
}

function select() {
  // A rename can affect two products. A missing base must select the full suite.
  const base = process.env.BASE_SHA;
  const diff =
    base && !/^0+$/.test(base)
      ? spawnSync(
          "git",
          ["diff", "--no-renames", "--name-only", "-z", base, "HEAD", "--"],
          { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
        )
      : null;
  const paths =
    diff?.status === 0 ? diff.stdout.split("\0").filter(Boolean) : null;
  const { crates, gatewayBuild } = rustChecks(paths);
  setOutput("check-crates", JSON.stringify(crates));
  setOutput("gateway-build", gatewayBuild);
  for (const [key, value] of Object.entries(selection(paths)))
    setOutput(key, value);
}

type Result = { result: string; outputs?: Record<string, string> };
function selectedJobs(changes?: Result) {
  // Only trusted release PRs skip the changes job in ci.yml.
  if (changes?.result === "skipped") return ["build-gateway-features"];
  const paths = changes?.outputs;
  if (
    !paths ||
    !["bro", "gateway", "shared", "registry", "website", "gateway-build"].every((k) =>
      ["true", "false"].includes(paths[k]),
    )
  )
    throw new Error("Missing CI path selection");
  const crates = JSON.parse(paths["check-crates"]);
  if (!Array.isArray(crates)) throw new Error("Invalid Cargo check selection");
  const required = ["changes", "fmt", "agent-plugin"];
  if (paths.website === "true") required.push("website");
  if (crates.length) required.push("check-crates");
  if (paths["gateway-build"] === "true") required.push("build-gateway-features");
  if (paths.bro === "true" || paths.gateway === "true")
    required.push("clippy", "msrv", "doc", "doctest");
  if (paths.bro === "true") required.push("test-bro");
  if (paths.gateway === "true")
    required.push(
      "build-gateway",
      "build-bro-companion",
      "test-gateway",
      "test-native-gateway",
    );
  if (paths.shared === "true")
    required.push("test-libraries", "feature-isolation", "sdk-public-api");
  if (paths.gateway === "true" || paths.registry === "true")
    required.push("dist");
  return required;
}

export function checkResults(needs: Record<string, Result>) {
  const required = ["repository-hygiene", ...selectedJobs(needs.changes)];
  const failed = new Set(
    required.filter((job) => needs[job]?.result !== "success"),
  );
  for (const [job, { result }] of Object.entries(needs))
    if (!["success", "skipped"].includes(result)) failed.add(job);
  if (failed.size)
    throw new Error("Unsuccessful CI jobs: " + [...failed].join(", "));
}
if (import.meta.main)
  tasks({ select, aggregate: () => checkResults(JSON.parse(env("RESULTS"))) });
