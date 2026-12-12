import publication from "./publication.json";
import type { Tree } from "./tree";

function escapeRegex(s: string) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

// Only fields that describe a provider or preserve past observations can name
// the site. A fetch URL in the very same catalog is still an input.
function isCatalog(path: string) {
  return (
    /^(registry\/|dist\/registry\/|apps\/[^/]+\/registry-dist\/)/.test(path) &&
    /\.(json|ya?ml)$/i.test(path)
  );
}
function inspectData(
  value: unknown,
  visit: (value: string, key: string, parent: string) => void,
  key = "",
  parent = "",
) {
  if (typeof value === "string") visit(value, key, parent);
  else if (Array.isArray(value))
    for (const item of value) inspectData(item, visit, "", key);
  else if (value && typeof value === "object") {
    for (const [name, item] of Object.entries(value)) {
      visit(name, "", "");
      inspectData(item, visit, name, key);
    }
  }
}

export function checkPublication(tree: Tree, site = publication): string[] {
  const repoName = site.repository.split("/").at(-1)!;
  const terms = [
    repoName,
    site.homepage,
    site.documentationHost,
    site.dispatchSecret,
  ];
  const locator = new RegExp(
    "(?<![\\w.@-])(?:https?://|//)?(?:(?:www\\.)?" +
      escapeRegex(site.homepage) +
      "|" +
      escapeRegex(site.documentationHost) +
      ")(?![\\w-]|\\.[\\w-])(?:[/?#][^\\s<>\\x22'\\x60\\]()}]*)?",
    "gi",
  );
  const homepage = "https://" + site.homepage;
  const isHomepage = (url: string) =>
    url === homepage || url === homepage + "/";
  const errors: string[] = [];
  const paths = new Set([...tree.matchingText(terms), ...tree.symlinks]);
  for (const path of paths) {
    if (path === "specs/repository/publication.json") continue; // policy data, never fetched
    const content = tree.read(path);
    if (
      [repoName, site.dispatchSecret].some((token) =>
        content.toLowerCase().includes(token.toLowerCase()),
      )
    ) {
      errors.push(
        path +
          ": references the downstream documentation checkout or its credentials",
      );
      continue;
    }
    if (!content.match(locator)) continue;
    // The local static publisher can name its own output origin. Network reads
    // remain inputs, and the old checkout/credential prohibition above still applies.
    if (
      path.startsWith("website/") &&
      !tree.symlinks.has(path) &&
      !/\bfetch\s*\(|\b(?:curl|wget)\s/.test(content)
    )
      continue;
    const catalog = isCatalog(path);
    const manifest =
      /^(?:\.claude-plugin|\.codex-plugin|\.agents\/plugins)\/[^/]+\.json$/.test(
        path,
      );
    const offenders = new Set<string>();
    function inspect(text: string, key = "", parent = "") {
      for (const [url] of text.matchAll(locator)) {
        if (
          url === text &&
          catalog &&
          [
            "doc_url",
            "source_url",
            "terms_of_service_url",
            "privacy_policy_url",
          ].includes(key)
        )
          continue;
        if (
          url === text &&
          manifest &&
          isHomepage(url) &&
          (key === "homepage" || (key === "url" && parent === "owner"))
        )
          continue;
        offenders.add(url);
      }
    }
    if ((catalog || manifest) && !tree.symlinks.has(path)) {
      const data = path.endsWith(".json")
        ? JSON.parse(content)
        : Bun.YAML.parse(content);
      inspectData(data, inspect);
    } else if (path === "README.md") {
      // Keep embeds and code examples visible. Only a navigation link may rely
      // on the public homepage, including Markdown reference-style links.
      const html = Bun.markdown
        .html(content)
        .replace(/<a href="([^"]+)"/g, (tag, href: string) =>
          isHomepage(href) ? "<a" : tag,
        );
      inspect(html);
    } else inspect(content);
    for (const url of offenders)
      errors.push(path + ": use an upstream source instead of " + url);
  }
  return errors;
}
