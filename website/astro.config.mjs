import { defineConfig } from "astro/config";

const site = new URL(process.env.SITE_URL || "https://bitrouter.ai");
if (site.pathname !== "/" || site.search || site.hash)
  throw new Error("SITE_URL must be a site origin without a path, query or fragment");
if (process.env.SITE_INDEXABLE === "true" && site.origin !== "https://bitrouter.ai")
  throw new Error("Only the production Labs origin may be indexed");

export default defineConfig({
  site: site.origin,
  output: "static",
  trailingSlash: "never",
  build: { inlineStylesheets: "never" },
});
