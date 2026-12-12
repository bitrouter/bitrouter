import { labs } from "./site";

// Only OSS destinations with an exact replacement are migrated here.
// Commercial/legal URL cutover requires verified SpareInference destinations.
const guides: Record<string, string[]> = {
  "README.md": ["/docs", "/docs/overview/what-is-bitrouter"],
  "installation.md": ["/docs/installation", "/docs/self-host-vs-cloud"],
  "quickstart.md": ["/docs/quickstart", "/docs/overview/quickstart", "/docs/cli/getting-started"],
  "clients.md": ["/docs/reference", "/docs/usage/responses-api", "/docs/reference/chat-completions-messages"],
  "providers.md": ["/docs/models-routing/byok-subscriptions", "/docs/models-routing/local-models", "/docs/routing/configuration"],
  "routing.md": ["/docs/routing/auto-router", "/docs/routing/strategies", "/docs/models-routing/virtual-models", "/docs/models-routing/model-fallback"],
  "operations.md": ["/docs/self-hosting", "/docs/cli/run-inspect", "/docs/troubleshooting"],
  "reference.md": ["/docs/usage/cli", "/docs/cli/reference"],
};

export function redirects() {
  return Object.entries(guides).flatMap(([file, paths]) =>
    paths.flatMap((path) => [path, path + ".md"].map((source) =>
      `${source} ${labs.repository}/blob/main/docs/${file} 301`,
    )),
  ).join("\n") + "\n";
}
