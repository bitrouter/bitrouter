import { indexable } from "./site";

export function headers() {
  return [
    "/*",
    "  X-Content-Type-Options: nosniff",
    "  Referrer-Policy: strict-origin-when-cross-origin",
    "  Content-Security-Policy: default-src 'self'; script-src 'none'; style-src 'self'; img-src 'self'; base-uri 'none'; frame-ancestors 'none'",
    ...(!indexable ? ["  X-Robots-Tag: noindex"] : []),
    "/index.md",
    "  Content-Type: text/markdown; charset=utf-8",
    "/llms.txt",
    "  Content-Type: text/plain; charset=utf-8",
    "/sitemap.xml",
    "  Content-Type: application/xml; charset=utf-8",
    "",
  ].join("\n");
}
