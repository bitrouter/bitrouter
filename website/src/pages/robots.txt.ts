import type { APIContext } from "astro";
import { indexable } from "../site";

export function GET({ site }: APIContext) {
  return new Response([
    "User-agent: *",
    indexable ? "Allow: /" : "Disallow: /",
    `Sitemap: ${new URL("/sitemap.xml", site)}`,
    "",
  ].join("\n"), { headers: { "Content-Type": "text/plain; charset=utf-8" } });
}
