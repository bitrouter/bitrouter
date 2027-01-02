import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { env, output, run, setOutput, tasks } from "../ci/process";
import { anthropicContract, anthropicFiles, difference, openaiContract } from "./contract";
import {
  issue,
  label,
  marker,
  prompt,
  providers,
  reportSchema,
  verify,
  type Provider,
  type Range,
  type Report,
} from "./findings";

type Changes = Record<Provider, Range & { changed: boolean }>;
type State = Record<Provider, string>;
interface Issue {
  number: number;
  title: string;
  state: string;
  body: string | null;
  pull_request?: unknown;
}

const directory = "upstream-api-changes";
const reportFile = "upstream-api-report.json";
const stateArtifact = "upstream-api-state";
const file = (name: string) => join(directory, name);
const json = (path: string) => JSON.parse(readFileSync(path, "utf8"));
const api = (path: string) => JSON.parse(output("gh", ["api", path]));

const sources: Record<
  Provider,
  { repository: string; paths: string[]; contract: (read: (path: string) => string) => Set<string> }
> = {
  openai: {
    repository: "openai/openai-openapi",
    paths: ["openapi.json"],
    contract: (read) => openaiContract(JSON.parse(read("openapi.json"))),
  },
  anthropic: {
    repository: "anthropics/anthropic-sdk-typescript",
    paths: Object.values(anthropicFiles),
    contract: anthropicContract,
  },
};

/** The upstream revisions that the last completed run on `main` handled. */
function previousState(): State | undefined {
  const { artifacts } = api(
    `repos/${env("GITHUB_REPOSITORY")}/actions/artifacts?name=${stateArtifact}&per_page=100`,
  ) as {
    artifacts: {
      expired: boolean;
      created_at: string;
      workflow_run: { id: number; head_branch: string; head_repository_id: number; repository_id: number };
    }[];
  };
  const latest = artifacts
    // A fork can upload an artifact with this name from a branch called main.
    .filter(
      ({ expired, workflow_run: run }) =>
        !expired && run.head_branch === "main" && run.head_repository_id === run.repository_id,
    )
    .sort((a, b) => b.created_at.localeCompare(a.created_at))[0];
  if (!latest) return;
  const target = mkdtempSync(join(tmpdir(), "upstream-api-state-"));
  const id = String(latest.workflow_run.id);
  run("gh", ["run", "download", id, "--repo", env("GITHUB_REPOSITORY"), "--name", stateArtifact, "--dir", target]);
  return json(join(target, "state.json"));
}

function existingIssues(): Issue[] {
  const issues: Issue[] = [];
  for (let page = 1; ; page++) {
    const batch: Issue[] = api(
      `repos/${env("GITHUB_REPOSITORY")}/issues?labels=${label}&state=all&per_page=100&page=${page}`,
    );
    issues.push(...batch.filter((item) => !item.pull_request));
    if (batch.length < 100) return issues;
  }
}

function detect() {
  const { SINCE: since, UNTIL: until } = process.env;
  const state = since ? undefined : previousState();
  if (!since && !state) console.log("::notice::No previous state. This run records the baseline.");
  mkdirSync(directory, { recursive: true });

  const changes = {} as Changes;
  const next = {} as State;
  for (const provider of providers) {
    const { repository, paths, contract } = sources[provider];
    const clone = mkdtempSync(join(tmpdir(), `upstream-api-${provider}-`));
    run("git", ["clone", "--quiet", "--bare", "--filter=blob:none", `https://github.com/${repository}`, clone]);
    const git = (...args: string[]) => output("git", ["-C", clone, ...args]);
    const at = (date: string) => {
      const sha = git("rev-list", "-1", `--before=${date}`, "HEAD").trim();
      if (!sha) throw new Error(`${repository} has no commit before ${date}`);
      return sha;
    };
    const to = until ? at(until) : git("rev-parse", "HEAD").trim();
    const from = since ? at(since) : (state?.[provider] ?? to);
    const reader = (sha: string) => (path: string) => git("show", `${sha}:${path}`);

    const lines = from === to ? [] : difference(contract(reader(from)), contract(reader(to)));
    changes[provider] = { repository, from, to, changed: lines.length > 0 };
    next[provider] = to;
    writeFileSync(file(`${provider}.diff`), lines.join("\n"));
    writeFileSync(
      file(`${provider}.commits`),
      git("log", "--no-merges", "--format=%cs %s", `${from}..${to}`, "--", ...paths),
    );
    if (provider === "openai" && lines.length > 0) {
      const document = JSON.parse(reader(to)("openapi.json"));
      writeFileSync(file("openai.after"), [...openaiContract(document, { prose: true })].sort().join("\n"));
    }
    console.log(`${provider}: ${lines.length} changed lines in ${from}..${to}`);
  }
  const changed = providers.some((provider) => changes[provider].changed);
  writeFileSync(file("changes.json"), JSON.stringify(changes, null, 2));
  writeFileSync(file("state.json"), JSON.stringify(next, null, 2));
  if (changed) {
    const known = existingIssues().map(({ number, title, state, body }) => ({ number, title, state, body }));
    writeFileSync(file("issues.json"), JSON.stringify(known, null, 2));
  }
  setOutput("changed", changed);
}

function analyze() {
  const reply = output(
    "node_modules/.bin/claude",
    [
      "--print",
      ...["--output-format", "json"],
      ...["--json-schema", JSON.stringify(reportSchema)],
      // No shell, no writes, no files outside the checkout and no other hosts.
      "--restricted",
      "--strict-mcp-config",
      "--no-session-persistence",
      ...["--permission-prompts", "none"],
      ...["--tools", "Read,Grep,Glob,WebFetch"],
      ...["--allowedTools", "WebFetch(domain:developers.openai.com),WebFetch(domain:platform.claude.com)"],
      ...["--max-budget-usd", "10"],
    ],
    { input: prompt, stdio: ["pipe", "pipe", "inherit"] },
  );
  const { structured_output: report, subtype, total_cost_usd: cost } = JSON.parse(reply);
  if (!report) throw new Error(`The analysis returned no report: ${subtype}`);
  writeFileSync(reportFile, JSON.stringify(report, null, 2));
  console.log(`Analysis cost: $${cost}`);
}

function publish() {
  const dryRun = env("DRY_RUN") === "true";
  const changes: Changes = json(file("changes.json"));
  const report: Report = json(reportFile);
  const tracked = new Set(output("git", ["ls-files"]).split("\n"));
  verify(report, (path) =>
    tracked.has(path) && existsSync(path) ? readFileSync(path, "utf8").split("\n").length : undefined,
  );

  const summary = ["# Upstream API changes"];
  const repository = env("GITHUB_REPOSITORY");
  const source = { repository, sha: env("GITHUB_SHA") };
  const known = dryRun ? [] : existingIssues();
  if (!dryRun && report.findings.length > 0)
    run("gh", ["label", "create", label, "--repo", repository, "--force", "--color", "5319e7"]);
  for (const finding of report.findings) {
    const { title, body, labels } = issue(finding, changes[finding.provider], source);
    if (dryRun) {
      summary.push(`## ${title}`, `Labels: ${labels.join(", ")}`, body);
      continue;
    }
    // Re-running this job after a partial failure must not open an issue twice.
    const duplicate = known.find((item) => item.body?.includes(marker(finding.provider, finding.key)));
    if (duplicate) {
      summary.push(`- Already reported in #${duplicate.number}: ${title}`);
      continue;
    }
    const created = JSON.parse(
      output("gh", ["api", `repos/${repository}/issues`, "--method", "POST", "--input", "-"], {
        input: JSON.stringify({ title, body, labels }),
        stdio: ["pipe", "pipe", "inherit"],
      }),
    );
    summary.push(`- Opened #${created.number}: ${title}`);
  }
  summary.push("## No action", ...report.no_action.map((item) => `- ${item.provider}: ${item.change} (${item.reason})`));
  appendFileSync(env("GITHUB_STEP_SUMMARY"), summary.join("\n\n") + "\n");
}

await tasks({ detect, analyze, publish });
