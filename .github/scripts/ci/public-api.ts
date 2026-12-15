import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { env, output, setOutput, tasks } from "./process";

const surfaces = {
  "bitrouter-ai": {
    features: ["--all-features"],
    required: [
      "pub enum bitrouter_ai::stream::ProtocolEnd",
      "pub struct bitrouter_ai::stream::ServerEvent<T>",
      "pub const bitrouter_ai::control::CONTROL_SPEC_VERSION",
      "pub const bitrouter_ai::executions::SPEC_VERSION",
      "pub struct bitrouter_ai::tenancy::resources::ResourcePut",
      "pub struct bitrouter_ai::tenancy::admission::AdmissionProfile",
      "pub enum bitrouter_ai::tenancy::admission::AdmissionMode",
      "pub struct bitrouter_ai::tenancy::profile_observation::AdmissionProfileObservationRequestV1",
      "pub struct bitrouter_ai::tenancy::profile_observation::AdmissionProfileObservationSnapshotV1",
      "pub struct bitrouter_ai::tenancy::profile_observation::ProfileObservationV1",
      "pub enum bitrouter_ai::tenancy::resources::Definition",
      "pub struct bitrouter_ai::control::TenantManagement",
      "pub struct bitrouter_ai::tenancy::generation_defaults::CanonicalGenerationDefaultsV1",
      "pub struct bitrouter_ai::tenancy::resources::ResourceStatus",
      "pub struct bitrouter_ai::tenancy::execution::ExecutionReceipt",
      "pub enum bitrouter_ai::tenancy::execution::Dispatch",
      "pub struct bitrouter_ai::tenancy::ordered::AcceptedSelection",
      "pub struct bitrouter_ai::tenancy::usage_evidence::ExecutionUsageEvidence",
      "pub struct bitrouter_ai::protocol::chat_completions::ChatRequest",
      "pub trait bitrouter_ai::conversion::protocol::InboundAdapter",
      "pub const bitrouter_ai::revision::SERVICE_API",
      "pub struct bitrouter_ai::gateway::ModelsResponse",
      "pub struct bitrouter_ai::control::reload::ReloadInput",
      "pub struct bitrouter_ai::control::requests::RequestFilters",
      "pub struct bitrouter_ai::control::status::StatusReport",
      "pub enum bitrouter_ai::control::action::Action",
      "pub struct bitrouter_ai::control::error::ErrorEnvelope",
      "pub struct bitrouter_ai::eval::EvalSubject",
      "pub struct bitrouter_ai::eval::AdmissionOutcome",
    ],
    forbidden:
      /bitrouter_ai::(axum|wire|event|observe|extension|error|core|harness)(::|[ {]|$)|protocol::mcp_skills::|tenancy::private_adapter::|tenancy::catalog::|UsageEvidenceCapabilities|PolicyCapabilities|ResourceCapabilities|AdmissionProfileObservationCapabilitiesV1|ReasoningEffortConfig|axum_core::|http::|futures_core::|ExtensionApi|NativeExecutionControl|NativePrivateContextRuntime|CommitGate|VerifiedBatch|CheckpointBatchExt|HarnessManifestExt|ClientMessageExt|ToolResultLimitsExt|::capture_cache|::commitment\(|ToolResultOutput::(from_untyped_value|to_provider_string)|DataContent::(to_url|from_url)|Source::synthesize_id|GenerationParams::(extras_for_protocol|extra_value_for_protocol)|Prompt::required_capabilities|ModelTokenLimits::output_reservation_covers_model|NativeRoute::requires_input_count|Limits::within|Capabilities::negotiate|bitrouter::|bitrouter_sdk::|reqwest::|tokio::|sea_orm|sqlx|opentelemetry|tracing_subscriber|agent_client_protocol|rmcp::/i,
  },
  "bitrouter-sdk": {
    features: ["--features", "http2"],
    required: [
      "pub struct bitrouter_sdk::gateway::GatewayClient",
      "bitrouter_sdk::gateway::GatewayClient::chat_reply",
      "bitrouter_sdk::control::ControlClient::put_upstream_credential",
      "bitrouter_sdk::control::ControlClient::publish_deployment",
      "bitrouter_sdk::control::ControlClient::tenant_operation_details",
      "bitrouter_sdk::tenancy::TenancyClient::eval_subject",
      "bitrouter_sdk::gateway::GatewayClient::chat_completions",
      "bitrouter_sdk::gateway::GatewayClient::chat_reply_with_correlation",
      "bitrouter_sdk::gateway::GatewayClient::stream_responses",
      "pub struct bitrouter_sdk::control::ControlClient",
      "bitrouter_sdk::control::ControlClient::reload",
      "bitrouter_sdk::control::ControlClient::operation",
      "bitrouter_sdk::gateway::GatewayClient::submit_eval_result",
      "bitrouter_sdk::gateway::GatewayClient::eval_snapshot",
    ],
    forbidden:
      /bitrouter_sdk::gateway::(execution|tenancy)::|TenancyClient::(put_resource|resource_capabilities|execution|ordered_capabilities)|bitrouter_sdk::cli::|clap::|bitrouter::|axum|sea_orm|sqlx|opentelemetry|tracing_subscriber|agent_client_protocol|rmcp::|tokio_tungstenite|tungstenite::/i,
  },
};
function pins() {
  const text = readFileSync("crates/bitrouter-sdk/public-api.pins", "utf8");
  for (const key of ["toolchain", "tool"]) {
    const matches = [
      ...text.matchAll(new RegExp("^" + key + "=([^\\s]+)$", "gm")),
    ];
    if (matches.length !== 1)
      throw new Error("Expected one renderer pin for " + key);
    setOutput(key, matches[0][1]);
  }
}
function checkReexports(dir: string) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const file = join(dir, entry.name);
    if (entry.isDirectory()) checkReexports(file);
    else if (
      entry.isFile() &&
      /^\s*pub use\s/m.test(readFileSync(file, "utf8"))
    )
      throw new Error("Public forwarding export in " + file);
  }
}
function render(pkg: string, flags: string[]) {
  return output("cargo", [
    "+" + env("TOOLCHAIN"),
    "public-api",
    "-p",
    pkg,
    ...flags,
    "--simplified",
  ]);
}
function verify() {
  for (const [pkg, surface] of Object.entries(surfaces)) {
    const list = render(pkg, surface.features);
    for (const symbol of surface.required)
      if (!list.includes(symbol))
        throw new Error(pkg + " is missing " + symbol);
    const leak = list
      .split(/\r?\n/)
      .find((line) => surface.forbidden.test(line));
    if (leak) throw new Error(pkg + " leaks runtime ownership: " + leak);
    checkReexports("crates/" + pkg + "/src");
    // Ignore built-in types such as u64::from and the crate's own namespace.
    const roots = new Set<string>();
    for (const m of list.matchAll(
      /\b([a-z_][a-z0-9_]*)(?:::[a-zA-Z_][a-zA-Z_0-9]*)+/g,
    )) {
      if (
        m[1] !== pkg.replaceAll("-", "_") &&
        !/^(core|std|alloc|bool|char|str|[ui](8|16|32|64|128|size)|f(16|32|64|128))$/.test(
          m[1],
        )
      )
        roots.add(m[1]);
    }
    const actual = [...roots].sort().join("\n");
    const expected = readFileSync(
      "crates/" + pkg + "/public-api-deps.txt",
      "utf8",
    )
      .split(/\r?\n/)
      .filter((l) => !l.startsWith("#"))
      .join("\n")
      .trimEnd();
    if (expected !== actual)
      throw new Error(
        pkg +
          " public dependencies differ\nExpected:\n" +
          expected +
          "\nFound:\n" +
          actual,
      );
  }
  const contracts = /bitrouter_ai::(control|eval|executions|policy|tenancy)::|bitrouter_ai::gateway::execution::/;
  const conversion = /bitrouter_ai::conversion\b/;
  const runtime = /axum::|axum_core::|http::|futures_core::|tokio::|reqwest::/;
  for (const [features, hidden] of [
    [[], [contracts, conversion]],
    [["--features", "contracts"], [conversion]],
    [["--features", "conversion"], [contracts]],
  ] as const) {
    const surface = render("bitrouter-ai", ["--no-default-features", ...features]);
    const leak = surface.split(/\r?\n/).find(
      (line) => [runtime, ...hidden].some((pattern) => pattern.test(line)),
    );
    if (leak)
      throw new Error("AI API leaked a disabled or runtime binding: " + leak);
    if (features[1] === "contracts") {
      if (!surface.includes("pub const bitrouter_ai::executions::SPEC_VERSION"))
        throw new Error("AI contracts must work without conversion");
      // Published SDKs rely on the default AI surface without naming a feature.
      if (render("bitrouter-ai", []) !== surface)
        throw new Error("Default AI API must match the contracts-only API");
    }
    if (features[1] === "conversion" && !surface.includes("pub trait bitrouter_ai::conversion::protocol::InboundAdapter"))
      throw new Error("AI conversion must work without contracts");
  }
}
tasks({ pins, verify });
