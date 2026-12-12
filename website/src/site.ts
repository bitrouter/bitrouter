export const labs = {
  name: "BitRouter Labs",
  description: "Decentralize intelligence.",
  repository: "https://github.com/bitrouter/bitrouter",
  documentation: "https://github.com/bitrouter/bitrouter/tree/main/docs",
  research: "https://huggingface.co/BitRouterAI",
  commercial: "https://spareinference.ai",
  founder: "https://cal.com/kelsenliu/founder-call",
};

export const indexable = import.meta.env.SITE_INDEXABLE === "true";
export const mission =
  "We build open-source software and open markets so everyone can choose where their AI runs and what they pay for it.";
export const offer = "up to 10x cheaper for background agents";

export function markdown() {
  return [
    `# ${labs.name}`,
    labs.description,
    mission,
    `[GitHub](${labs.repository}) · [Hugging Face](${labs.research}) · [Talk to founder](${labs.founder})`,
    "## SpareInference",
    `A BitRouter Labs product — ${offer}`,
    `[Visit SpareInference](${labs.commercial})`,
    "",
  ].join("\n\n");
}
