import { env, output, run, tasks } from "./process";

function tree(
  pkg: string,
  flags: string[] = [],
  edges = "normal,build",
  extra: string[] = [],
) {
  return output("cargo", [
    "tree",
    "--locked",
    "-p",
    pkg,
    ...flags,
    "-e",
    edges,
    "--prefix",
    "none",
    ...extra,
  ]);
}
function reject(list: string, pattern: RegExp, message: string) {
  const match = list.split(/\r?\n/).find((line) => pattern.test(line));
  if (match) throw new Error(message + ": " + match);
}
const noDefault = ["--no-default-features"];
const all = ["--all-features"];

function checkProfiles() {
  for (const features of JSON.parse(env("FEATURES")) as string[]) {
    const args = ["check", "--locked", "-p", "bitrouter", ...noDefault, "--features", features];
    // Dev dependencies can unify extra features, so check the binary independently first.
    run("cargo", [...args, "--bin", "bitrouter"]);
    run("cargo", [...args, "--all-targets"]);
  }
}

function production() {
  const profiles: string[] = JSON.parse(env("FEATURES"));
  for (const features of profiles) {
    const enabled = new Set(features.split(","));
    const flags = [...noDefault, "--features", features];
    const list = tree("bitrouter", flags);
    if (!features) reject(list, /^h2 v/, "minimal HTTP/1 gateway pulled h2");
    reject(list, /^agent-client-protocol\S* v/, "service feature pulled ACP");
    const owners = tree("bitrouter", flags, "normal,build", [
      "-i",
      "jsonschema",
      "--depth",
      "1",
    ]);
    reject(
      owners,
      /^(?!(?:jsonschema|bitrouter-registry) v).+/,
      "unexpected schema validator owner",
    );
    if (!enabled.has("mcp") && !enabled.has("server-tools"))
      reject(
        list,
        /^(rmcp|process-wrap) v/,
        "profile without MCP pulled its transport runtime",
      );
    if (!enabled.has("otel-http") && !enabled.has("otel-grpc"))
      reject(
        list,
        /^(opentelemetry\S*|tracing-opentelemetry) v/,
        "profile without OTLP pulled exporter dependencies",
      );
    if (!enabled.has("otel-grpc"))
      reject(list, /^tonic v/, "profile without gRPC pulled tonic");
    if (!enabled.has("db-postgres"))
      reject(
        list,
        /^sqlx-postgres v/,
        "profile without PostgreSQL pulled its driver",
      );
    if (!enabled.has("db-mysql"))
      reject(list, /^sqlx-mysql v/, "profile without MySQL pulled its driver");
  }
  // The full binary has its own archive job. Link each reduced production profile separately.
  const profile = env("PROFILE");
  if (profile === "full") return;
  const link: Record<string, string[]> = {
    minimal: noDefault,
    default: [],
    databases: [...noDefault, "--features", "db-postgres,http2"],
    grpc: [...noDefault, "--features", "otel-grpc"],
  };
  if (!Object.hasOwn(link, profile))
    throw new Error("Unknown gateway profile " + profile);
  run("cargo", [
    "build",
    "--locked",
    "-p",
    "bitrouter",
    ...link[profile],
    "--bin",
    "bitrouter",
  ]);
}
function gateway() {
  for (const flags of [
    [],
    noDefault,
    [...noDefault, "--features", "db-postgres,http2"],
    all,
  ]) {
    reject(
      tree("bitrouter", flags, "normal,build,dev"),
      /^(bitrouter-bro|agent-client-protocol\S*) v/,
      "service build or test closure includes BRO/ACP",
    );
  }
}
function withoutConversion(pkg: string, flags: string[] = []) {
  reject(
    tree(pkg, flags, "features", ["-i", "bitrouter-ai"]),
    /bitrouter-ai feature "conversion"/,
    pkg + " enabled AI conversion",
  );
}
function libraries() {
  const contracts = [...noDefault, "--features", "contracts"];
  const conversion = [...noDefault, "--features", "conversion"];
  for (const flags of [[], noDefault, contracts, conversion, all]) {
    reject(
      tree("bitrouter-ai", flags),
      /^(bitrouter(-sdk|-bro|-build|-update|-registry)?|reqwest|axum(-core)?|clap(-\S*)?|hyper(-\S*)?|tonic(-\S*)?|tokio(-\S*)?|async-std|smol|async-io|sea-orm(-\S*)?|sqlx(-\S*)?|opentelemetry\S*|tracing-opentelemetry|agent-client-protocol\S*|rmcp) v/,
      "AI pulled transport, runtime or application dependencies",
    );
  }
  for (const flags of [[], noDefault, contracts]) {
    reject(tree("bitrouter-ai", flags), /^(tracing|uuid) v/, "AI pulled conversion dependencies");
  }
  for (const flags of [[], noDefault, all]) {
    reject(
      tree("bitrouter-sdk", flags),
      /^(bitrouter(-bro|-build|-update)?|axum|clap(-\S*)?|sea-orm(-\S*)?|sqlx(-\S*)?|opentelemetry\S*|tracing-opentelemetry|agent-client-protocol\S*|rmcp) v/,
      "SDK pulled service, execution or UI dependencies",
    );
    withoutConversion("bitrouter-sdk", flags);
  }
  reject(
    tree("bitrouter-guardrails", all),
    /^(bitrouter(-sdk)?|axum|opentelemetry\S*) v/,
    "matcher depends on its host",
  );
}
tasks({
  "check-profiles": checkProfiles,
  production,
  gateway,
  libraries,
  matcher: () =>
    reject(
      tree("bitrouter"),
      /^bitrouter-guardrails v/,
      "default service links the optional matcher",
    ),
  bro: () => {
    withoutConversion("bitrouter-bro", all);
    reject(
      tree("bitrouter-bro", all, "normal,build,dev"),
      /^(bitrouter|bitrouter-registry|bitrouter-guardrails|sea-orm(-\S*)?|sqlx-(postgres|mysql)|axum|rmcp) v/,
      "BRO builds gateway implementation dependencies",
    );
  },
  yaml: () =>
    reject(
      output("cargo", ["tree", "--prefix", "none"]),
      /^(serde_yaml|serde_yml) v/,
      "deprecated YAML parser in the dependency graph",
    ),
  "sdk-no-http2": () => {
    run("cargo", [
      "check",
      "--locked",
      "-p",
      "bitrouter-sdk",
      ...noDefault,
      "--lib",
    ]);
    run("cargo", [
      "check",
      "--all-targets",
      "--locked",
      "-p",
      "bitrouter-sdk",
      ...noDefault,
      "--test",
      "transport_protocol",
    ]);
  },
  "library-builds": () => {
    for (const [pkg, flags] of [
      ["bitrouter-registry", all],
      ["bitrouter-ai", []],
      ["bitrouter-ai", noDefault],
      ["bitrouter-ai", [...noDefault, "--features", "contracts"]],
      ["bitrouter-ai", [...noDefault, "--features", "conversion"]],
      ["bitrouter-ai", [...noDefault, "--features", "schema"]],
      ["bitrouter-ai", all],
      ["bitrouter-sdk", []],
      ["bitrouter-sdk", all],
      ["bitrouter-guardrails", all],
    ] as const)
      run("cargo", ["check", "--locked", "--all-targets", "-p", pkg, ...flags]);
  },
});
