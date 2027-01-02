type Json = null | boolean | number | string | Json[] | { [key: string]: Json };
type Object = { [key: string]: Json };

/** The operations whose wire format BitRouter parses or converts. */
const operations = [
  "/chat/completions",
  "/responses",
  "/responses/compact",
  "/responses/input_tokens",
];
const prose = new Set(["description", "example", "examples", "summary", "title"]);
// Keys here are names chosen by the API, so a field called `title` is structure.
const maps = new Set(["properties", "schemas"]);

const isObject = (value: Json | undefined): value is Object =>
  typeof value === "object" && value !== null && !Array.isArray(value);

function resolve(document: Object, ref: string): Json {
  let value: Json | undefined = document;
  for (const part of ref.slice(2).split("/")) {
    const key = part.replaceAll("~1", "/").replaceAll("~0", "~");
    value = isObject(value) ? value[key] : undefined;
  }
  if (value === undefined) throw new Error(`Unresolved reference ${ref}`);
  return value;
}

/**
 * One `path = value` line for each structural fact that the operations reach,
 * so that a changed line names its own schema and field. `prose` keeps the
 * descriptions, for reading rather than comparing.
 */
export function openaiContract(document: Object, options = { prose: false }): Set<string> {
  const lines = new Set<string>();
  const seen = new Set<string>();
  const pending: string[] = [];

  function visit(at: string, value: Json, names: boolean) {
    if (Array.isArray(value)) {
      value.forEach((item, index) => {
        const ref = isObject(item) ? item.$ref : undefined;
        if (typeof ref === "string") visit(`${at}[]`, item, false);
        else if (isObject(item) || Array.isArray(item)) visit(`${at}[${index}]`, item, false);
        // Scalar lists such as `required` and `enum` are sets.
        else lines.add(`${at}[] = ${JSON.stringify(item)}`);
      });
    } else if (isObject(value)) {
      if (typeof value.$ref === "string") {
        if (!value.$ref.startsWith("#/")) throw new Error(`External reference ${value.$ref}`);
        lines.add(`${at} -> ${value.$ref.slice(2)}`);
        pending.push(value.$ref);
      }
      for (const [key, child] of Object.entries(value)) {
        if (!names && (key === "$ref" || key.startsWith("x-"))) continue;
        if (!names && !options.prose && prose.has(key)) continue;
        // The registry sync owns model names.
        if (names && key === "model") lines.add(`${at}.model`);
        // Upstream rewrites one-value enums as `const` without changing meaning.
        else if (!names && key === "enum" && Array.isArray(child) && child.length === 1)
          visit(`${at}.const`, child[0], false);
        else visit(`${at}.${key}`, child, !names && maps.has(key));
      }
      if (Object.keys(value).length === 0) lines.add(`${at} = {}`);
    } else lines.add(`${at} = ${JSON.stringify(value)}`);
  }

  for (const path of operations) {
    const item = isObject(document.paths) ? document.paths[path] : undefined;
    const operation = isObject(item) ? item.post : undefined;
    if (operation === undefined) throw new Error(`OpenAI no longer documents POST ${path}`);
    visit(`POST ${path}`, operation, false);
  }
  for (let ref = pending.pop(); ref; ref = pending.pop()) {
    if (seen.has(ref)) continue;
    seen.add(ref);
    visit(ref.slice(2), resolve(document, ref), false);
  }
  return lines;
}

export const anthropicFiles = {
  client: "src/client.ts",
  messages: "src/resources/messages/messages.ts",
  beta: "src/resources/beta/messages/messages.ts",
};

/**
 * One `declaration > field: type` line for each exported wire type. Anthropic
 * publishes no OpenAPI document, so its generated SDK is the contract source.
 */
export function anthropicTypes(label: string, source: string): Set<string> {
  const lines = new Set<string>();
  const scope: string[] = [];
  let skipped = false;
  for (const line of source.replace(/\/\*[\s\S]*?\*\//g, "").split("\n")) {
    // Only the last member of a union ends in a semicolon, so its position moves.
    const text = line.trim().replace(/;$/, "");
    if (!text || text.startsWith("//")) continue;
    if (/^\S/.test(line) && !/^[}|&)]/.test(line)) {
      const name = /^export (?:interface|type) (\w+)/.exec(line)?.[1];
      // The registry sync owns model names.
      skipped = name === undefined || name === "Model";
      scope.length = 0;
      if (skipped) continue;
      lines.add(`${label} ${text}`);
      scope.push(name as string);
      continue;
    }
    if (skipped) continue;
    if (/^[})\]]/.test(text)) {
      if (scope.length > 1) scope.pop();
      continue;
    }
    lines.add(`${label} ${scope.join(" > ")}: ${text}`);
    if (/[{([]$/.test(text)) scope.push(text.replace(/\??:?\s*[^\w]*[{([]$/, ""));
  }
  if (lines.size === 0) throw new Error(`No exported types in the ${label} SDK source`);
  return lines;
}

export function anthropicContract(read: (file: string) => string): Set<string> {
  const version = /'anthropic-version': '([^']+)'/.exec(read(anthropicFiles.client))?.[1];
  if (!version) throw new Error("The Anthropic SDK no longer declares its API version");
  return new Set([
    `default anthropic-version = ${version}`,
    ...anthropicTypes("messages", read(anthropicFiles.messages)),
    ...anthropicTypes("beta.messages", read(anthropicFiles.beta)),
  ]);
}

/** Removed lines, then added lines, each sorted. Empty when nothing changed. */
export function difference(before: Set<string>, after: Set<string>): string[] {
  const only = (sign: string, left: Set<string>, right: Set<string>) =>
    [...left].filter((line) => !right.has(line)).sort().map((line) => `${sign} ${line}`);
  return [...only("-", before, after), ...only("+", after, before)];
}
