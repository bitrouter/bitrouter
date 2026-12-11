export const labs = {
  name: "BitRouter Labs",
  description: "Decentralize intelligence.",
  repository: "https://github.com/bitrouter/bitrouter",
  documentation: "https://github.com/bitrouter/bitrouter/tree/main/docs",
  commercial: "https://spareinference.ai",
  email: "contact@bitrouter.ai",
};

// Preview builds are not indexable unless deliberately enabled for production.
export const indexable = import.meta.env.SITE_INDEXABLE === "true";

export const mission = [
  "Everyone should have access to machine intelligence, no matter who they are, where they live, or what they can afford.",
  "That’s why we build open-source software. It’s why we care about permissionless access and the price of inference.",
];

export const projects = [
  {
    name: "BitRouter",
    description: "Our open-source, OpenAI- and Anthropic-compatible inference gateway & router. Connect your existing clients to the models and providers you choose.",
    links: [
      { label: "Source code", href: labs.repository },
      { label: "Documentation", href: labs.documentation },
      { label: "Routing benchmark", href: `${labs.repository}#benchmarks` },
    ],
  },
  {
    name: "SpareInference",
    description: "Our commercial inference product, separate from the open-source router.",
    links: [{ label: "Visit SpareInference", href: labs.commercial }],
  },
];

export function markdown() {
  return [
    `# ${labs.name}`, labs.description, ...mission,
    ...projects.flatMap(project => [
      `## ${project.name}`, project.description,
      project.links.map(link => `- [${link.label}](${link.href})`).join("\n"),
    ]),
    `[Contact](mailto:${labs.email})`, "",
  ].join("\n\n");
}
