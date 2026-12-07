import { execFileSync, type ExecFileSyncOptions } from "node:child_process";
import { appendFileSync } from "node:fs";

export function env(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error("Missing environment variable " + name);
  return value;
}

export function run(
  command: string,
  args: string[],
  options: ExecFileSyncOptions = {},
) {
  execFileSync(command, args, { stdio: "inherit", ...options });
}

export function output(
  command: string,
  args: string[],
  options: ExecFileSyncOptions = {},
): string {
  return execFileSync(command, args, {
    maxBuffer: 64 * 1024 * 1024,
    stdio: ["ignore", "pipe", "inherit"],
    ...options,
    encoding: "utf8",
  }).toString();
}

export function setOutput(name: string, value: string | boolean) {
  if (/[\r\n]/.test(String(value)))
    throw new Error("Invalid multiline output: " + name);
  appendFileSync(env("GITHUB_OUTPUT"), name + "=" + value + "\n");
}

export function tasks(commands: Record<string, () => void | Promise<void>>) {
  const name = process.argv[2];
  if (!Object.hasOwn(commands, name))
    throw new Error("Expected one of: " + Object.keys(commands).join(", "));
  return commands[name]();
}
