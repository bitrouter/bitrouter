import { markdown } from "../site";

export function GET() {
  return new Response(markdown(), {
    headers: { "Content-Type": "text/markdown; charset=utf-8" },
  });
}
