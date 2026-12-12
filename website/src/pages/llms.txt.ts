import type { APIContext } from "astro";
import { labs } from "../site";

export function GET({ site }: APIContext) {
  return new Response([
    `# ${labs.name}`,
    "",
    `> ${labs.description}`,
    "",
    "BitRouter Labs maintains the open-source BitRouter inference gateway.",
    "SpareInference is our separate commercial product. This site is not a",
    "Cloud console, inference endpoint, model market or hosted documentation service.",
    "",
    "## Website",
    `- [Labs overview](${new URL("/index.md", site)}): Plain Markdown homepage.`,
    "",
    "## BitRouter — open source",
    `- [Repository](${labs.repository}): Implementation, releases and issues.`,
    `- [Documentation](${labs.repository}/blob/main/docs/README.md): GitHub-only user guides.`,
    `- [Quickstart](${labs.repository}/blob/main/docs/quickstart.md): Configure a provider and send a request.`,
    `- [Client setup](${labs.repository}/blob/main/docs/clients.md): OpenAI and Anthropic base URLs and examples.`,
    `- [Agent Skill](${labs.repository}/blob/main/skills/bitrouter/SKILL.md): Coding-agent setup and operation.`,
    `- [Specifications](${labs.repository}/blob/main/specs/README.md): Normative OSS contracts.`,
    `- [Research evidence](${labs.repository}#benchmarks): Routing study and limitations.`,
    "",
    "Guides on main describe the development revision. For a released binary,",
    "read the same files at its release tag. The Labs site does not serve /docs or MCP.",
    "",
    "## Commercial product",
    `- [SpareInference](${labs.commercial}): Commercial product information.`,
    "",
  ].join("\n"), {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
}
