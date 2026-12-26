import { promisify } from "node:util";
import { randomBytes } from "node:crypto";
import { provision, observeHttp, closeObserver } from "./executions-fixture";
import { execFile, spawn, type ChildProcessByStdio } from "node:child_process";
import type { Readable } from "node:stream";

type BehaviorChild = ChildProcessByStdio<null, Readable, Readable>;
import { createServer } from "node:net";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { liveLedgerFromEnvironment } from "./live-budget";
import { startLiveProvider } from "./live-provider";

export const CALL_ID = "call_behavior_1";
export const TOOL_MARKER = "BITROUTER_BEHAVIOR_TOOL_OK";
export const SECOND_MARKER = "BITROUTER_SECOND_TOOL_OK";
export const FINAL_TEXT = "BITROUTER_BEHAVIOR_OK";

export type Protocol = "responses" | "messages";
export type Client = "pi" | "ai-sdk";

interface MockReady {
  uri: string;
}

interface CapturedLine {
  line: string;
  json?: unknown;
}

class LineCollector {
  readonly lines: CapturedLine[] = [];
  private buffer = "";

  push(chunk: Buffer): CapturedLine[] {
    this.buffer += chunk.toString("utf8");
    const parsed: CapturedLine[] = [];
    for (;;) {
      const newline = this.buffer.indexOf("\n");
      if (newline < 0) break;
      const line = this.buffer.slice(0, newline).replace(/\r$/, "");
      this.buffer = this.buffer.slice(newline + 1);
      if (!line) continue;
      const captured = parseLine(line);
      this.lines.push(captured);
      parsed.push(captured);
    }
    return parsed;
  }
}

function parseLine(line: string): CapturedLine {
  const space = line.indexOf(" ");
  const candidate = space >= 0 ? line.slice(space + 1) : "";
  try {
    return { line, json: JSON.parse(candidate) };
  } catch {
    return { line };
  }
}

function forwardOutput(child: BehaviorChild, name: string) {
  const collector = new LineCollector();
  child.stdout.on("data", (chunk: Buffer) => {
    for (const line of collector.push(chunk)) {
      process.stderr.write(`[${name}] ${line.line}\n`);
    }
  });
  child.stderr.on("data", (chunk: Buffer) => {
    process.stderr.write(`[${name}:err] ${chunk.toString("utf8")}`);
  });
  return collector;
}

function waitForLine(
  collector: LineCollector,
  prefix: string,
  child: BehaviorChild,
  timeoutMs: number,
): Promise<CapturedLine> {
  return new Promise((resolvePromise, reject) => {
    const deadline = setTimeout(() => {
      cleanup();
      reject(new Error(`timed out waiting for ${prefix}`));
    }, timeoutMs);
    let poll: NodeJS.Timeout | undefined;
    const exit = (code: number | null, signal: NodeJS.Signals | null) => {
      cleanup();
      reject(
        new Error(
          `${prefix} process exited before readiness (code=${code}, signal=${signal})`,
        ),
      );
    };
    const cleanup = () => {
      clearTimeout(deadline);
      if (poll) clearInterval(poll);
      child.off("exit", exit);
    };
    const check = () => {
      const found = collector.lines.find((line) =>
        line.line.startsWith(prefix),
      );
      if (!found) return;
      cleanup();
      resolvePromise(found);
    };
    child.on("exit", exit);
    poll = setInterval(check, 25);
    check();
  });
}

function requiredEnvironment(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is required`);
  return value;
}

function nodeBinary(): string {
  return requiredEnvironment("BITROUTER_TEST_NODE");
}

export function bitrouterBinary(): string {
  return resolve(
    process.env.BITROUTER_TEST_GATEWAY_BINARY ?? "target/debug/bitrouter",
  );
}

function upstreamBinary(): string {
  return resolve(
    process.env.BITROUTER_TEST_BEHAVIOR_UPSTREAM ??
      "target/debug/bitrouter-behavior-upstream",
  );
}

function piEntrypoint(): string {
  const modulePath = fileURLToPath(
    import.meta.resolve("@earendil-works/pi-coding-agent"),
  );
  // Pi exports dist/index.js and keeps its package.json private.
  const packagePath = resolve(dirname(modulePath), "../package.json");
  const packageJson = JSON.parse(readFileSync(packagePath, "utf8")) as {
    bin?: { pi?: string };
  };
  const entrypoint = packageJson.bin?.pi;
  if (!entrypoint) throw new Error("Pi package has no pi executable");
  return resolve(dirname(packagePath), entrypoint);
}

async function freePort(): Promise<number> {
  return new Promise((resolvePromise, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      if (!address || typeof address === "string") {
        server.close();
        reject(new Error("could not allocate a loopback port"));
        return;
      }
      const port = address.port;
      server.close((error) => (error ? reject(error) : resolvePromise(port)));
    });
  });
}

async function waitHealthy(endpoint: string, child: BehaviorChild) {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null || child.signalCode !== null) {
      throw new Error(`bitrouter exited before readiness (${child.exitCode})`);
    }
    try {
      const response = await fetch(`${endpoint}/health`);
      if (response.ok) return;
    } catch {
      // Retry until the listener accepts requests.
    }
    await delay(50);
  }
  throw new Error(`bitrouter did not become healthy at ${endpoint}`);
}

function delay(milliseconds: number): Promise<void> {
  return new Promise((resolvePromise) =>
    setTimeout(resolvePromise, milliseconds),
  );
}

async function mintVirtualKey(directory: string, db: string): Promise<string> {
  const { stdout } = await promisify(execFile)(
    bitrouterBinary(),
    ["key", "sign", "--user", "outer-client", "--db", db],
    {
      cwd: directory,
      env: cleanEnvironment(directory),
    },
  );
  return JSON.parse(stdout).secret;
}

type Chain = false | "file" | "control";

/** Additions to the configuration of a file-configured outer Core. */
export interface OuterCore {
  /** Top-level sections, such as `server_tools`. */
  sections?: Record<string, unknown>;
  /** Fields of the remote provider's model, such as `compatibility`. */
  model?: Record<string, unknown>;
}

type Observer = Awaited<ReturnType<typeof observeHttp>>;

class Serving {
  constructor(
    readonly endpoint: string,
    readonly key: string,
    readonly children: BehaviorChild[],
    readonly upstream: string,
    readonly chain?: {
      executions: Observer;
      native: Observer;
      deployment: string;
      innerKey: string;
    },
  ) {}

  static async start(
    root: string,
    protocol: NativeProtocol,
    model: string,
    providerUrl: string,
    secret: string,
    chained: Chain,
    additions: OuterCore = {},
  ) {
    const children: BehaviorChild[] = [];
    const spawnCore = (
      args: string[],
      extra: NodeJS.ProcessEnv = {},
      directory = root,
    ) => {
      const child = spawn(bitrouterBinary(), args, {
        cwd: directory,
        env: { ...cleanEnvironment(directory), ...extra },
        stdio: ["ignore", "pipe", "pipe"],
      });
      children.push(child);
      forwardOutput(child, "core");
      return child;
    };
    const port = await freePort();
    const endpoint = "http://127.0.0.1:" + port;
    const control = await freePort();
    const admin = randomBytes(32).toString("hex");
    const config = {
      inherit_defaults: false,
      registry: { enabled: false },
      database: { url: "sqlite://bitrouter.db?mode=rwc" },
      server: {
        listen: "127.0.0.1:" + port,
        skip_auth: !chained,
        control_socket: "s",
      },
      ...(chained
        ? {
            control: {
              enabled: true,
              listen: "127.0.0.1:" + control,
              credentials: [
                {
                  id: "test-admin",
                  token_env: "BEHAVIOR_ADMIN",
                  scopes: ["control:tenancy"],
                },
              ],
            },
            tenancy: { enabled: true, wrapping_key_env: "BEHAVIOR_WRAP" },
          }
        : {
            providers: {
              behavior: {
                api_base: providerUrl,
                api_key: "${BEHAVIOR_PROVIDER_KEY}",
                api_protocol: [{ "*": protocol }],
                models: [{
                  id: model,
                  ...(model === LIVE_MODEL ? {
                    capabilities: ["tools", "reasoning", "image_input", "file_input"],
                    compatibility: {
                      chat_completions: {
                        supports_prefix_completion: true, file_format: "deepseek_flat",
                        supports_store: false, supports_stream_options: true,
                        token_limit_field: "max_tokens",
                      },
                      messages: { unsigned_thinking: true, deferred_tool_loading: true },
                      responses: { stateless: true, client_tool_search: true },
                    },
                  } : {}),
                }],
              },
            },
          }),
    };
    const path = join(root, "core.json");
    await writeFile(path, JSON.stringify(config));
    let observation: Observer | undefined;
    let native: Observer | undefined;
    try {
      const core = spawnCore(["serve", "--config", path], {
        BEHAVIOR_ADMIN: admin,
        BEHAVIOR_WRAP: randomBytes(32).toString("base64"),
        BEHAVIOR_PROVIDER_KEY: secret,
      });
      await waitHealthy(endpoint, core);
      if (!chained)
        return new Serving(endpoint, "local-placeholder", children, endpoint);
      if (protocol === "chat_completions")
        throw new Error("two-Core live clients currently require Messages or Responses");
      const { token, deployment } = await provision(
        "http://127.0.0.1:" + control,
        admin,
        protocol,
        model,
        providerUrl,
        secret,
      );
      observation = await observeHttp(port);
      const outerPort = await freePort();
      const listen = "127.0.0.1:" + outerPort;
      const directory = join(root, "outer");
      await mkdir(directory);
      const controlPort = await freePort();
      const managed = chained === "control";
      const outerConfig = {
        ...config,
        server: { ...config.server, listen, skip_auth: false },
        control: managed
          ? { ...config.control, listen: "127.0.0.1:" + controlPort }
          : undefined,
        tenancy: managed ? config.tenancy : undefined,
        providers: managed
          ? undefined
          : {
              remote: {
                api_base: { executions: observation.url, deployment },
                api_key: "${BEHAVIOR_REMOTE_KEY}",
                api_protocol: [{ "*": protocol }],
                models: [{ id: model, ...additions.model }],
              },
            },
        ...additions.sections,
      };
      const outerPath = join(directory, "core.json");
      await writeFile(outerPath, JSON.stringify(outerConfig));
      const outerAdmin = randomBytes(32).toString("hex");
      const outer = spawnCore(
        ["serve", "--config", outerPath],
        {
          BEHAVIOR_ADMIN: outerAdmin,
          BEHAVIOR_WRAP: randomBytes(32).toString("base64"),
          BEHAVIOR_REMOTE_KEY: token,
        },
        directory,
      );
      await waitHealthy("http://" + listen, outer);
      const outerKey = managed
        ? (
            await provision(
              "http://127.0.0.1:" + controlPort,
              outerAdmin,
              protocol,
              model,
              observation.url,
              token,
              deployment,
            )
          ).token
        : await mintVirtualKey(directory, outerConfig.database.url);
      native = await observeHttp(outerPort);
      return new Serving(native.url, outerKey, children, endpoint, {
        executions: observation,
        native,
        deployment,
        innerKey: token,
      });
    } catch (error) {
      await Promise.all(children.map(stopChild));
      if (observation) await closeObserver(observation.server);
      if (native) await closeObserver(native.server);
      throw error;
    }
  }

  async dispose() {
    await Promise.all(this.children.map(stopChild));
    if (this.chain)
      await Promise.all(
        [this.chain.native, this.chain.executions].map((observer) =>
          closeObserver(observer.server),
        ),
      );
  }
}

export class BehaviorRun {
  private constructor(
    readonly root: string,
    readonly endpoint: string,
    readonly agentDir: string,
    readonly workspace: string,
    readonly inbound: Protocol,
    readonly outbound: Protocol,
    readonly serving: Serving,
    readonly upstream: BehaviorChild,
    readonly upstreamLines: LineCollector,
  ) {}

  /** `script` replaces the stateful two-file fixture with scripted replies. */
  static async start(
    inbound: Protocol,
    outbound: Protocol,
    chained: Chain = false,
    { script, outer }: { script?: NativeScriptStep[]; outer?: OuterCore } = {},
  ): Promise<BehaviorRun> {
    const root = await mkdtemp(join(tmpdir(), "br-beh-"));
    const workspace = join(root, "workspace");
    const agentDir = join(root, "pi-agent");
    let upstream: BehaviorChild | undefined;
    let serving: Serving | undefined;
    try {
      await mkdir(workspace, { recursive: true });
      await mkdir(agentDir, { recursive: true });
      await writeFile(join(workspace, "fixture.txt"), `${TOOL_MARKER}\n`);

      await writeFile(join(workspace, "second.txt"), SECOND_MARKER);
      const scriptPath = join(root, "script.json");
      if (script) await writeFile(scriptPath, JSON.stringify(script));
      upstream = spawn(
        upstreamBinary(),
        script
          ? ["--script", scriptPath]
          : ["--protocol", outbound, "--model", "test-model"],
        {
          cwd: root,
          env: cleanEnvironment(root),
          stdio: ["ignore", "pipe", "pipe"],
        },
      );
      const upstreamLines = forwardOutput(upstream, "upstream");
      const readyLine = await waitForLine(
        upstreamLines,
        "READY ",
        upstream,
        15_000,
      );
      const upstreamReady = readyLine.json as MockReady;
      if (!upstreamReady?.uri) throw new Error("mock upstream omitted its URI");

      serving = await Serving.start(
        root,
        outbound,
        "test-model",
        upstreamReady.uri,
        "fixture",
        chained,
        outer,
      );
      const endpoint = serving.endpoint;
      await writeFile(
        join(agentDir, "models.json"),
        `${JSON.stringify(
          {
            providers: {
              "bitrouter-behavior": {
                baseUrl: inbound === "responses" ? `${endpoint}/v1` : endpoint,
                api:
                  inbound === "responses"
                    ? "openai-responses"
                    : "anthropic-messages",
                apiKey: serving.key,
                models: [{ id: "test-model", name: "Behavior fixture" }],
              },
            },
          },
          null,
          2,
        )}\n`,
      );

      return new BehaviorRun(
        root,
        endpoint,
        agentDir,
        workspace,
        inbound,
        outbound,
        serving,
        upstream,
        upstreamLines,
      );
    } catch (error) {
      await Promise.all([serving?.dispose(), upstream && stopChild(upstream)]);
      await rm(root, { recursive: true, force: true });
      throw error;
    }
  }

  requests(): unknown[] {
    return this.upstreamLines.lines
      .filter((line) => line.line.startsWith("REQUEST "))
      .map((line) => line.json);
  }

  upstreamErrors(): string[] {
    return this.upstreamLines.lines
      .filter((line) => line.line.startsWith("ERROR "))
      .map((line) => line.line);
  }

  async runPi(): Promise<{
    settled: Record<string, unknown>;
    assistant: Record<string, unknown>;
    tools: Array<Record<string, unknown>>;
    exitCode: number | null;
    stderr: string;
  }> {
    const entrypoint = piEntrypoint();
    const child = spawn(
      nodeBinary(),
      [
        entrypoint,
        "--mode",
        "json",
        "--no-session",
        "--provider",
        "bitrouter-behavior",
        "--model",
        "test-model",
        "--tools",
        "read",
        "--no-approve",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-context-files",
        "--no-mcp",
        "--offline",
        "Read fixture.txt, then read second.txt in the next turn, then finish.",
      ],
      {
        cwd: this.workspace,
        env: {
          ...cleanEnvironment(this.root),
          PI_CODING_AGENT_DIR: this.agentDir,
        },
        stdio: ["ignore", "pipe", "pipe"],
      },
    );
    const events: Array<Record<string, unknown>> = [];
    let buffer = "";
    let stderr = "";
    child.stderr.on("data", (chunk: Buffer) => {
      stderr += chunk.toString("utf8");
    });
    child.stdout.on("data", (chunk: Buffer) => {
      buffer += chunk.toString("utf8");
      for (;;) {
        const newline = buffer.indexOf("\n");
        if (newline < 0) break;
        const line = buffer.slice(0, newline).replace(/\r$/, "");
        buffer = buffer.slice(newline + 1);
        if (!line) continue;
        try {
          events.push(JSON.parse(line) as Record<string, unknown>);
        } catch (error) {
          stderr += `invalid Pi JSON line: ${String(error)}\n${line}\n`;
        }
      }
    });
    const exitCode = await waitChild(child, 90_000);
    if (buffer.trim()) {
      try {
        events.push(JSON.parse(buffer) as Record<string, unknown>);
      } catch {
        // Incomplete trailing data is diagnosed by the event assertions.
      }
    }
    const settled = [...events]
      .reverse()
      .find((event) => event.type === "agent_settled");
    const assistant = [...events].reverse().find((event) => {
      const message = event.message as Record<string, unknown> | undefined;
      return event.type === "message_end" && message?.role === "assistant";
    });
    const tools = events.filter((event) =>
      ["tool_execution_start", "tool_execution_end"].includes(
        String(event.type),
      ),
    );
    if (!settled) throw new Error(`Pi did not settle.\nstderr:\n${stderr}`);
    if (!assistant)
      throw new Error(
        `Pi did not emit an assistant message.\nstderr:\n${stderr}`,
      );
    return {
      settled,
      assistant: assistant.message as Record<string, unknown>,
      tools,
      exitCode,
      stderr,
    };
  }

  async runAiSdk(): Promise<{
    text: string;
    finishReason: string;
    steps: Array<{
      toolCalls: Array<{ toolName: string; input: unknown }>;
      toolResults: Array<{ toolName: string; output: unknown }>;
    }>;
  }> {
    const { streamText, tool, jsonSchema, isStepCount } = await import("ai");
    const { createOpenAI } = await import("@ai-sdk/openai");
    const { createAnthropic } = await import("@ai-sdk/anthropic");
    const model =
      this.inbound === "responses"
        ? createOpenAI({
            baseURL: `${this.endpoint}/v1`,
            apiKey: this.serving.key,
          }).responses("test-model")
        : createAnthropic({
            baseURL: `${this.endpoint}/v1`,
            apiKey: this.serving.key,
          }).messages("test-model");
    const result = streamText({
      model,
      maxRetries: 0,
      stopWhen: isStepCount(3),
      tools: {
        read_fixture: tool({
          description: "Return the behavior fixture marker.",
          inputSchema: jsonSchema<{ path: string }>({
            type: "object",
            properties: {
              path: { type: "string", enum: ["fixture.txt", "second.txt"] },
            },
            required: ["path"],
            additionalProperties: false,
          }),
          execute: async ({ path }) => {
            if (path !== "fixture.txt" && path !== "second.txt")
              throw new Error("invalid fixture path");
            return {
              marker: readFileSync(join(this.workspace, path), "utf8").trim(),
            };
          },
        }),
      },
      prompt:
        "Read fixture.txt, then read second.txt in the next turn, then finish.",
    });
    for await (const part of result.fullStream) {
      if (part.type === "error") throw part.error;
    }
    return {
      text: await result.text,
      finishReason: await result.finishReason,
      steps: (await result.steps) as never,
    };
  }

  async dispose(): Promise<void> {
    await Promise.all([this.serving.dispose(), stopChild(this.upstream)]);
    await rm(this.root, { recursive: true, force: true });
  }
}

export type NativeProtocol = Protocol | "chat_completions";
export type NativeScriptStep =
  | { path: string; json: unknown; status?: number; delay_ms?: number }
  | { path: string; sse: string; status?: number; delay_ms?: number };
export type NativeRouting = {
  providers: Record<string, unknown>;
  models?: Record<string, unknown>;
  files?: { enabled: boolean };
};
export type NativeRequest = {
  sequence: number;
  method: string;
  path: string;
  body: Record<string, any>;
};

/**
 * The same Rust upstream and real gateway as the client-loop suite, but with
 * synthetic native replies. Tests assert the decoded/re-encoded public HTTP
 * boundary instead of depending on in-flight Rust DTO additions.
 */
export class NativeHttpRun {
  private constructor(
    readonly root: string,
    readonly endpoint: string,
    readonly protocol: NativeProtocol,
    private core: BehaviorChild,
    private readonly fixture: BehaviorChild,
    private readonly lines: LineCollector,
    readonly key: string,
    readonly tenant: Awaited<ReturnType<typeof provision>> | undefined,
    private readonly environment: NodeJS.ProcessEnv,
  ) {}

  static async start(
    protocol: NativeProtocol,
    steps: NativeScriptStep[],
    routing?: (uri: string) => NativeRouting,
    tenant?: { permissions?: string[], remote?: {url: string, secret: string, deployment: string} },
  ): Promise<NativeHttpRun> {
    // macOS sun_path is only 104 bytes, including the terminal's TMPDIR prefix.
    const root = await mkdtemp(join(tmpdir(), "br-http-"));
    let core: BehaviorChild | undefined;
    let fixture: BehaviorChild | undefined;
    try {
      const script = join(root, "script.json");
      await writeFile(script, JSON.stringify(steps));
      fixture = spawn(upstreamBinary(), ["--script", script], {
        cwd: root,
        env: cleanEnvironment(root),
        stdio: ["ignore", "pipe", "pipe"],
      });
      const lines = forwardOutput(fixture, "native-upstream");
      const ready = await waitForLine(lines, "READY ", fixture, 15_000);
      const { uri } = ready.json as MockReady;
      if (!uri) throw new Error("scripted fixture omitted its URI");
      const port = await freePort();
      const endpoint = `http://127.0.0.1:${port}`;
      const config = {
        inherit_defaults: false,
        registry: { enabled: false },
        database: { url: "sqlite://bitrouter.db?mode=rwc" },
        server: {
          listen: `127.0.0.1:${port}`,
          skip_auth: true,
          control_socket: "s",
        },
        ...(routing?.(uri) ?? {
          providers: {
            behavior: {
              api_base: uri,
              api_key: "synthetic-fixture",
              api_protocol: [{ "*": protocol }],
              models: [{ id: "test-model" }],
            },
          },
        }),
      };
      const controlPort = await freePort();
      const admin = randomBytes(32).toString("hex");
      const environment = { ...cleanEnvironment(root), BEHAVIOR_ADMIN:admin, BEHAVIOR_WRAP:randomBytes(32).toString("base64") };
      if (tenant) Object.assign(config, {
        server: {...config.server,skip_auth:false},
        tenancy:{enabled:true,wrapping_key_env:"BEHAVIOR_WRAP"},
        control:{enabled:true,listen:"127.0.0.1:"+controlPort,credentials:[{id:"test-admin",token_env:"BEHAVIOR_ADMIN",scopes:["control:tenancy"]}]},
      });
      const path = join(root, "core.json");
      await writeFile(path, JSON.stringify(config));
      core = spawn(bitrouterBinary(), ["serve", "--config", path], {
        cwd: root,
        env: environment,
        stdio: ["ignore", "pipe", "pipe"],
      });
      forwardOutput(core, "native-core");
      await waitHealthy(endpoint, core);
      const access = tenant ? await provision("http://127.0.0.1:"+controlPort,admin,protocol as Protocol,"test-model",tenant.remote?.url ?? uri,tenant.remote?.secret ?? "fixture",tenant.remote?.deployment,tenant.permissions ?? ["files.read","files.write"]) : undefined;
      return new NativeHttpRun(root, endpoint, protocol, core, fixture, lines, access?.token ?? "local", access, environment);
    } catch (error) {
      await Promise.all([
        core && stopChild(core),
        fixture && stopChild(fixture),
      ]);
      await rm(root, { recursive: true, force: true });
      throw error;
    }
  }

  async restart() {
    await stopChild(this.core);
    this.core = spawn(bitrouterBinary(), ["serve","--config",join(this.root,"core.json")], {cwd:this.root,env:this.environment,stdio:["ignore","pipe","pipe"]});
    forwardOutput(this.core,"restarted-core");
    await waitHealthy(this.endpoint,this.core);
  }

  async post(body: object): Promise<Response> {
    const path =
      this.protocol === "chat_completions"
        ? "/v1/chat/completions"
        : `/v1/${this.protocol}`;
    return fetch(this.endpoint + path, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(30_000),
    });
  }

  requests(): NativeRequest[] {
    return this.lines.lines
      .filter((line) => line.line.startsWith("REQUEST "))
      .map((line) => line.json as NativeRequest);
  }

  async waitForRequests(count: number): Promise<NativeRequest[]> {
    const deadline = Date.now() + 5_000;
    while (Date.now() < deadline) {
      if (this.requests().length >= count) return this.requests();
      await delay(10);
    }
    throw new Error(`expected ${count} upstream requests, saw ${this.requests().length}`);
  }

  errors(): string[] {
    return this.lines.lines
      .filter((line) => line.line.startsWith("ERROR "))
      .map((line) => line.line);
  }

  async dispose() {
    await Promise.all([stopChild(this.core), stopChild(this.fixture)]);
    await rm(this.root, { recursive: true, force: true });
  }
}

function cleanEnvironment(home: string): NodeJS.ProcessEnv {
  const allowed = [
    "PATH",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTPS_PROXY",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
  ];
  const environment: NodeJS.ProcessEnv = {
    HOME: home,
    TMPDIR: tmpdir(),
  };
  for (const name of allowed) {
    const value = process.env[name];
    if (value) environment[name] = value;
  }
  return environment;
}

const LIVE_MODEL = "deepseek-flash";
const LIVE_INPUT = "live-input.txt";

export function livePiModel(maxTokens: number, protocol: Protocol) {
  return {
    id: LIVE_MODEL, name: "DeepSeek Flash", maxTokens,
    // Pi's reasoning:false only marks model capabilities; it does not send a
    // Responses reasoning policy. This fixture explicitly tests thinking off.
    ...(protocol === "responses" ? { samplingParams: { reasoning: { effort: "none" } } } : {}),
  };
}

export class LiveBehaviorRun {
  private constructor(
    readonly root: string,
    readonly endpoint: string,
    readonly agentDir: string,
    readonly workspace: string,
    readonly inbound: NativeProtocol,
    readonly serving: Serving,
    private readonly provider: Awaited<ReturnType<typeof startLiveProvider>>,
  ) {}

  static async start(
    inbound: NativeProtocol,
    chained: Chain = false,
    caseName = `${inbound.replaceAll("_", "-")}-live`,
  ): Promise<LiveBehaviorRun> {
    const apiKey = requiredEnvironment("DEEPSEEK_BEHAVIOR_API_KEY");
    const root = await mkdtemp(join(tmpdir(), "br-live-"));
    const workspace = join(root, "workspace");
    const agentDir = join(root, "pi-agent");
    let serving: Serving | undefined;
    let provider: Awaited<ReturnType<typeof startLiveProvider>> | undefined;
    try {
      await mkdir(workspace, { recursive: true });
      await mkdir(agentDir, { recursive: true });

      await writeFile(
        join(workspace, LIVE_INPUT),
        randomBytes(16).toString("hex"),
      );
      provider = await startLiveProvider(
        inbound, apiKey, liveLedgerFromEnvironment().startCase(caseName, inbound),
      );
      serving = await Serving.start(
        root,
        inbound,
        LIVE_MODEL,
        provider.url,
        provider.key,
        chained,
      );
      const endpoint = serving.endpoint;
      if (inbound !== "chat_completions") await writeFile(
        join(agentDir, "models.json"),
        `${JSON.stringify(
          {
            providers: {
              "bitrouter-live": {
                baseUrl: inbound === "responses" ? `${endpoint}/v1` : endpoint,
                api:
                  inbound === "responses"
                    ? "openai-responses"
                    : "anthropic-messages",
                apiKey: serving.key,
                models: [livePiModel(provider.limits.maxOutputTokens, inbound)],
              },
            },
          },
          null,
          2,
        )}\n`,
      );
      return new LiveBehaviorRun(
        root,
        endpoint,
        agentDir,
        workspace,
        inbound,
        serving,
        provider,
      );
    } catch (error) {
      await provider?.close();
      await serving?.dispose();
      await rm(root, { recursive: true, force: true });
      throw error;
    }
  }

  async runPi(): Promise<{
    settled: Record<string, unknown>;
    assistant: Record<string, unknown>;
    tools: Array<Record<string, unknown>>;
    stderr: string;
  }> {
    if (this.inbound === "chat_completions")
      throw new Error("raw Chat live cases use post(), not the Messages/Responses Pi client");
    const child = spawn(
      nodeBinary(),
      [
        piEntrypoint(),
        "--mode",
        "json",
        "--no-session",
        "--provider",
        "bitrouter-live",
        "--model",
        LIVE_MODEL,
        "--tools",
        "read,write",
        "--no-approve",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-context-files",
        "--no-mcp",
        "--offline",
        "First use read to read live-input.txt. Wait for its result. Then use write to create live-result.txt containing exactly that value. After the write succeeds, finish.",
      ],
      {
        cwd: this.workspace,
        env: {
          ...cleanEnvironment(this.root),
          PI_CODING_AGENT_DIR: this.agentDir,
        },
        stdio: ["ignore", "pipe", "pipe"],
      },
    );
    const events: Array<Record<string, unknown>> = [];
    let buffer = "";
    let stderr = "";
    child.stderr.on("data", (chunk: Buffer) => {
      stderr += chunk.toString("utf8");
    });
    child.stdout.on("data", (chunk: Buffer) => {
      buffer += chunk.toString("utf8");
      for (;;) {
        const newline = buffer.indexOf("\n");
        if (newline < 0) break;
        const line = buffer.slice(0, newline).replace(/\r$/, "");
        buffer = buffer.slice(newline + 1);
        if (!line) continue;
        try {
          events.push(JSON.parse(line) as Record<string, unknown>);
        } catch {
          // A malformed event fails the assertions below.
        }
      }
    });
    const exitCode = await waitChild(child, 240_000);
    if (exitCode !== 0) {
      throw new Error(`Pi live run exited with code ${exitCode}: ${stderr}`);
    }
    const settled = [...events]
      .reverse()
      .find((event) => event.type === "agent_settled");
    const assistant = [...events].reverse().find((event) => {
      const message = event.message as Record<string, unknown> | undefined;
      return event.type === "message_end" && message?.role === "assistant";
    });
    if (!settled || !assistant) {
      throw new Error(`Pi live run did not settle: ${stderr}`);
    }
    return {
      settled,
      assistant: assistant.message as Record<string, unknown>,
      tools: events.filter((event) =>
        ["tool_execution_start", "tool_execution_end"].includes(
          String(event.type),
        ),
      ),
      stderr,
    };
  }

  async runAiSdk() {
    if (this.inbound === "chat_completions")
      throw new Error("raw Chat live cases use post(), not the Messages/Responses SDK client");
    const { streamText, tool, jsonSchema, isStepCount } = await import("ai");
    const { createOpenAI } = await import("@ai-sdk/openai");
    const { createAnthropic } = await import("@ai-sdk/anthropic");
    const model =
      this.inbound === "responses"
        ? createOpenAI({
            baseURL: `${this.endpoint}/v1`,
            apiKey: this.serving.key,
          }).responses(LIVE_MODEL)
        : createAnthropic({
            baseURL: `${this.endpoint}/v1`,
            apiKey: this.serving.key,
          }).messages(LIVE_MODEL);
    const result = streamText({
      model,
      maxRetries: 0,
      maxOutputTokens: 4_096,
      // Use stateless tool history without provider-owned reasoning items.
      providerOptions:
        this.inbound === "responses"
          ? {
              openai: {
                store: false,
                forceReasoning: true,
                reasoningEffort: "none",
              },
            }
          : undefined,
      stopWhen: isStepCount(4),
      tools: {
        read_marker: tool({
          description: "Read the value needed by write_result.",
          inputSchema: jsonSchema<Record<string, never>>({
            type: "object",
            properties: {},
            additionalProperties: false,
          }),
          execute: async () => this.marker(),
        }),
        write_result: tool({
          description: "Write the requested result file.",
          inputSchema: jsonSchema<{ content: string }>({
            type: "object",
            properties: { content: { type: "string" } },
            required: ["content"],
            additionalProperties: false,
          }),
          execute: async ({ content }) => {
            await writeFile(join(this.workspace, "live-result.txt"), content);
            return { written: true };
          },
        }),
      },
      prompt:
        "First call read_marker. Wait for its result. In the next turn call write_result with that exact content. After it succeeds, finish.",
    });
    for await (const part of result.fullStream) {
      if (part.type === "error") throw part.error;
    }
    return {
      text: await result.text,
      finishReason: await result.finishReason,
      toolSteps: (await result.steps).map((step) =>
        step.toolResults.map((tool) => tool.toolName),
      ),
    };
  }

  marker(): string {
    return readFileSync(join(this.workspace, LIVE_INPUT), "utf8");
  }

  result(): string {
    return readFileSync(join(this.workspace, "live-result.txt"), "utf8");
  }

  get limits() { return this.provider.limits; }
  reservations() { return this.provider.reservations(); }

  /** Both lanes cross the same command-wide paid-provider reservation boundary. */
  async post(body: object, lane: "direct" | "gateway") {
    const path = this.inbound === "chat_completions" ? "chat/completions" : this.inbound;
    return fetch(lane === "direct" ? this.provider.url + this.provider.path : `${this.endpoint}/v1/${path}`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${lane === "direct" ? this.provider.key : this.serving.key}`,
        "content-type": "application/json",
        ...(lane === "direct" ? { "x-bitrouter-live-lane": "direct" } : {}),
        ...(this.inbound === "messages" ? { "anthropic-version": "2023-06-01" } : {}),
      },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(60_000),
    });
  }

  pass(proof?: Parameters<Awaited<ReturnType<typeof startLiveProvider>>["pass"]>[0]) {
    this.provider.pass(proof);
  }

  async dispose(): Promise<void> {
    try {
      // Close/abort the paid boundary before stopping clients or gateway processes.
      await this.provider.close();
    } finally {
      await this.serving.dispose();
      await rm(this.root, { recursive: true, force: true });
    }
  }
}

function waitChild(
  child: BehaviorChild,
  timeoutMs: number,
): Promise<number | null> {
  return new Promise((resolvePromise, reject) => {
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      reject(new Error(`child exceeded ${timeoutMs}ms`));
    }, timeoutMs);
    child.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.once("exit", (code) => {
      clearTimeout(timer);
      resolvePromise(code);
    });
  });
}

async function stopChild(child: BehaviorChild): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) return;
  child.kill("SIGTERM");
  const exited = await Promise.race([
    new Promise<boolean>((resolvePromise) =>
      child.once("exit", () => resolvePromise(true)),
    ),
    delay(3_000).then(() => false),
  ]);
  if (!exited) {
    child.kill("SIGKILL");
    await Promise.race([
      new Promise<void>((resolvePromise) =>
        child.once("exit", () => resolvePromise()),
      ),
      delay(1_000),
    ]);
  }
}
