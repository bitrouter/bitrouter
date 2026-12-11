import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { constants, existsSync, readFileSync } from "node:fs";
import { lstat, mkdir, open, realpath, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import type { Exchange } from "./executions-fixture";
import { clientSessionId } from "./real-client-evidence";
import { liveTestSkipReason } from "./live-budget";

export type NativeClient = "claude-code" | "codex";
const REPOSITORY = fileURLToPath(new URL("../../../", import.meta.url));
const PACKAGES = {
  "claude-code": ["@anthropic-ai/claude-code", "cli-wrapper.cjs"],
  codex: ["@openai/codex", "bin/codex.js"],
} as const;

export function clientEntrypoint(client: NativeClient): string {
  const [name, bin] = PACKAGES[client];
  const root = JSON.parse(readFileSync(join(REPOSITORY, "package.json"), "utf8"));
  const directory = join(REPOSITORY, "node_modules", name);
  const installed = JSON.parse(readFileSync(join(directory, "package.json"), "utf8"));
  if (installed.version !== root.devDependencies[name])
    throw new Error(`${name} does not match the pinned workspace version`);
  const entrypoint = join(directory, bin);
  if (!existsSync(entrypoint)) throw new Error(`missing local ${name} launcher`);
  return entrypoint;
}

export function liveClientSkipReason(client: NativeClient): string | undefined {
  const skip = liveTestSkipReason();
  if (skip) return skip;
  if (process.env.BITROUTER_BEHAVIOR_REAL_CLIENTS !== "1")
    return "requires explicit BITROUTER_BEHAVIOR_REAL_CLIENTS=1 opt-in";
  if (!("DEEPSEEK_BEHAVIOR_API_KEY" in process.env))
    return "DEEPSEEK_BEHAVIOR_API_KEY unavailable (not a live pass)";
  if (!process.env.BITROUTER_TEST_NODE)
    return "BITROUTER_TEST_NODE unavailable";
  try {
    clientEntrypoint(client);
  } catch {
    return `pinned local ${client} package unavailable; run bun install --frozen-lockfile`;
  }
}

export function clientEnvironment(root: string, endpoint: string, key: string): NodeJS.ProcessEnv {
  // Never inherit a user's OAuth/session files, provider keys, startup hooks,
  // NODE_OPTIONS, agent plugins, or the real repository's client configuration.
  return {
    PATH: process.env.PATH,
    LANG: "C.UTF-8",
    HOME: join(root, "home"),
    TMPDIR: tmpdir(),
    XDG_CONFIG_HOME: join(root, "config"),
    XDG_CACHE_HOME: join(root, "cache"),
    XDG_DATA_HOME: join(root, "data"),
    CODEX_HOME: join(root, "codex"),
    CLAUDE_CONFIG_DIR: join(root, "claude"),
    ANTHROPIC_BASE_URL: endpoint,
    ANTHROPIC_API_KEY: key,
    ANTHROPIC_DEFAULT_SONNET_MODEL: "deepseek-flash",
    ANTHROPIC_DEFAULT_OPUS_MODEL: "deepseek-flash",
    ANTHROPIC_DEFAULT_HAIKU_MODEL: "deepseek-flash",
    BITROUTER_NATIVE_CLIENT_KEY: key,
    DISABLE_NONESSENTIAL_TRAFFIC: "1",
    DISABLE_AUTOUPDATER: "1",
    NO_PROXY: "127.0.0.1,localhost",
  };
}

export function clientArguments(
  client: NativeClient,
  endpoint: string,
  node: string,
  prompt: string,
  session?: string,
): string[] {
  if (client === "claude-code") {
    return [
      "--bare", "--restricted", "--print", "--verbose",
      "--output-format", "stream-json", "--include-partial-messages",
      "--model", "deepseek-flash",
      "--tools", "Read,Edit,Write,Bash",
      "--allowedTools", `Read,Edit,Write,Bash(${node} --test *)`,
      "--permission-mode", "dontAsk", "--permission-prompts", "none",
      "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
      "--setting-sources", "", "--disable-slash-commands",
      ...(session ? ["--resume", session] : []),
      prompt,
    ];
  }
  return [
    "--no-daemon",
    "-c", 'model_provider="bitrouter"',
    "-c", 'model="deepseek-flash"',
    "-c", "disable_response_storage=true",
    "-c", 'model_providers.bitrouter.name="BitRouter synthetic smoke"',
    "-c", `model_providers.bitrouter.base_url=${JSON.stringify(endpoint + "/v1")}`,
    "-c", 'model_providers.bitrouter.env_key="BITROUTER_NATIVE_CLIENT_KEY"',
    "-c", 'model_providers.bitrouter.wire_api="responses"',
    "-c", "model_providers.bitrouter.requires_openai_auth=false",
    "-c", "model_providers.bitrouter.request_max_retries=0",
    "-c", "model_providers.bitrouter.stream_max_retries=0",
    "-c", "model_providers.bitrouter.supports_websockets=false",
    "-c", 'approval_policy="never"',
    "-c", 'sandbox_mode="workspace-write"',
    "exec", ...(session ? ["resume", session] : []),
    "--ignore-user-config", "--ignore-rules", "--skip-git-repo-check",
    "--json", prompt,
  ];
}

export async function runClient(options: {
  client: NativeClient;
  root: string;
  workspace: string;
  endpoint: string;
  key: string;
  prompt: string;
  session?: string;
}) {
  const node = process.env.BITROUTER_TEST_NODE;
  if (!node) throw new Error("BITROUTER_TEST_NODE is required");
  const env = clientEnvironment(options.root, options.endpoint, options.key);
  for (const name of ["HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR"])
    await mkdir(env[name]!, { recursive: true });
  const args = clientArguments(options.client, options.endpoint, node, options.prompt, options.session);
  const child = spawn(node, [clientEntrypoint(options.client), ...args], {
    cwd: options.workspace, env, stdio: ["ignore", "pipe", "pipe"],
    detached: process.platform !== "win32",
  });
  let stdout = "";
  let stderr = "";
  child.stdout.on("data", (chunk) => { stdout += chunk; });
  child.stderr.on("data", (chunk) => { stderr += chunk; });
  const exitCode = await new Promise<number | null>((resolve, reject) => {
    const timer = setTimeout(() => {
      // npm launchers spawn a native executable. Stop the entire owned process
      // tree, not only its wrapper, so a timeout cannot leave a billable client.
      if (process.platform === "win32" && child.pid) {
        spawn("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore" });
      } else if (child.pid) {
        try { process.kill(-child.pid, "SIGKILL"); } catch { child.kill("SIGKILL"); }
      }
      reject(new Error(`${options.client} exceeded 240 seconds`));
    }, 240_000);
    child.once("error", (error) => { clearTimeout(timer); reject(error); });
    child.once("close", (code) => { clearTimeout(timer); resolve(code); });
  });
  const events = stdout.split("\n").flatMap((line) => {
    try { return [JSON.parse(line)]; } catch { return []; }
  });
  const session = clientSessionId(options.client, events);
  return { exitCode, stdout, stderr, events, session };
}

const REPAIR_TEST = `
const { test } = require("node:test");
const { readFileSync } = require("node:fs");
test("fresh marker repair", () => {
  const answer = JSON.parse(readFileSync("answer.json", "utf8"));
  if (answer.marker !== readFileSync("seed.txt", "utf8").trim()) throw new Error("MARKER_MISMATCH");
});
`;
const FOLLOWUP_TEST = `
const { test } = require("node:test");
const { readFileSync } = require("node:fs");
test("fresh followup repair", () => {
  const answer = JSON.parse(readFileSync("answer.json", "utf8"));
  if (answer.marker !== readFileSync("seed.txt", "utf8").trim()) throw new Error("MARKER_MISMATCH");
  if (answer.followup !== readFileSync("followup.txt", "utf8").trim()) throw new Error("FOLLOWUP_MISMATCH");
});
`;

export interface RepairProject {
  workspace: string;
  canonicalWorkspace: string;
  marker: string;
  followup?: string;
  fixtures: Map<string, string>;
}

export async function createRepairProject(workspace: string): Promise<RepairProject> {
  await mkdir(workspace, { recursive: true });
  const project: RepairProject = {
    workspace,
    canonicalWorkspace: await realpath(workspace),
    marker: randomBytes(24).toString("hex"),
    fixtures: new Map(),
  };
  await writeFile(join(workspace, "answer.json"), JSON.stringify({
    marker: "DELIBERATELY_WRONG", followup: "",
  }), { flag: "wx" });
  for (const [name, contents] of [["seed.txt", project.marker], ["repair.test.cjs", REPAIR_TEST]]) {
    await writeFile(join(workspace, name), contents, { flag: "wx" });
    project.fixtures.set(name, contents);
  }
  return project;
}

export async function createFollowup(project: RepairProject) {
  await verifyRepairProject(project);
  const marker = randomBytes(24).toString("hex");
  for (const [name, contents] of [["followup.txt", marker], ["followup.test.cjs", FOLLOWUP_TEST]]) {
    await writeFile(join(project.workspace, name), contents, { flag: "wx" });
    project.fixtures.set(name, contents);
  }
  project.followup = marker;
}

async function readRegularFixture(workspace: string, name: string): Promise<string> {
  // The client can edit its workspace. Never follow an answer/fixture symlink
  // into host files, block on a FIFO, or read an unbounded client-created file.
  const flags = constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0);
  if (!(await lstat(join(workspace, name))).isFile())
    throw new Error(`fixture must be a regular file: ${name}`);
  const file = await open(join(workspace, name), flags);
  try {
    if (!(await file.stat()).isFile()) throw new Error(`fixture must be a regular file: ${name}`);
    const buffer = Buffer.alloc(64 * 1024 + 1);
    let length = 0;
    while (length < buffer.length) {
      const { bytesRead } = await file.read(buffer, length, buffer.length - length, length);
      if (!bytesRead) break;
      length += bytesRead;
    }
    if (length === buffer.length) throw new Error(`fixture is too large: ${name}`);
    return buffer.toString("utf8", 0, length);
  } finally {
    await file.close();
  }
}

/**
 * Independent host verification is DATA ONLY. In particular, never import the
 * client's answer or launch Node on a client-edited test, even after checking
 * its contents: that would run outside the client sandbox with host secrets.
 * The supplied Node tests run only inside the sanitized client tool process.
 */
export async function verifyRepairProject(project: RepairProject) {
  const root = await lstat(project.workspace);
  if (!root.isDirectory() || root.isSymbolicLink()
      || await realpath(project.workspace) !== project.canonicalWorkspace)
    throw new Error("repair workspace was replaced");
  for (const [name, expected] of project.fixtures) {
    if (await readRegularFixture(project.workspace, name) !== expected)
      throw new Error(`immutable fixture changed: ${name}`);
  }
  let answer: unknown;
  try {
    answer = JSON.parse(await readRegularFixture(project.workspace, "answer.json"));
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    throw new Error("answer.json must contain JSON data only");
  }
  if (!answer || typeof answer !== "object" || Array.isArray(answer)
      || Object.keys(answer).sort().join(",") !== "followup,marker"
      || typeof (answer as Record<string, unknown>).marker !== "string"
      || typeof (answer as Record<string, unknown>).followup !== "string")
    throw new Error("answer.json must contain only marker and followup strings");
  const data = answer as { marker: string; followup: string };
  if (data.marker !== project.marker) throw new Error("MARKER_MISMATCH");
  if (data.followup !== (project.followup ?? "")) throw new Error("FOLLOWUP_MISMATCH");
  return data;
}

/** Native history evidence, not just a successful CLI exit or final prose. */
export function nativeToolEvidence(exchanges: Exchange[], client: NativeClient) {
  const requests = exchanges
    .filter((exchange) => exchange.method === "POST" && exchange.status === 200)
    .map((exchange) => JSON.parse(exchange.body));
  const calls = new Map<string, { name: string; input: string }>();
  const results = new Map<string, string>();
  for (const request of requests) {
    if (client === "claude-code") {
      for (const message of request.messages ?? []) {
        if (!Array.isArray(message.content)) continue;
        for (const block of message.content) {
          if (block.type === "tool_use")
            calls.set(block.id, { name: block.name, input: JSON.stringify(block.input) });
          if (block.type === "tool_result")
            results.set(block.tool_use_id, JSON.stringify(block.content));
        }
      }
    } else {
      if (request.previous_response_id || request.conversation)
        throw new Error("DeepSeek Responses client sent ID-only continuation");
      for (const item of Array.isArray(request.input) ? request.input : []) {
        if (item.type === "function_call" || item.type === "custom_tool_call")
          calls.set(item.call_id, { name: item.name, input: item.arguments ?? item.input });
        if (item.type === "function_call_output" || item.type === "custom_tool_call_output")
          results.set(item.call_id, JSON.stringify(item.output));
      }
    }
  }
  return { requests, calls, results };
}
