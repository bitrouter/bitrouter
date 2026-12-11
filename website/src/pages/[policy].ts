import type { APIRoute } from "astro";
import { headers } from "../headers";
import { redirects } from "../redirects";

// Astro treats underscore-prefixed source files as private. Emit the static
// host configuration through explicit generated paths instead.
export function getStaticPaths() {
  return ["_headers", "_redirects"].map((policy) => ({ params: { policy } }));
}

export const GET: APIRoute = ({ params }) =>
  new Response(params.policy === "_headers" ? headers() : redirects(), {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
