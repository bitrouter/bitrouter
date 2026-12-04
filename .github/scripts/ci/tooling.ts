import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { env, output, run, tasks } from "./process";

function plugin() {
  const directory = mkdtempSync(join(tmpdir(), "bitrouter-codex-"));
  const options = { env: { ...process.env, CODEX_HOME: directory } };
  const prefix = ["x", "--bun", "codex", "plugin"];
  try {
    run(
      process.execPath,
      [...prefix, "marketplace", "add", process.cwd()],
      options,
    );
    run(process.execPath, [...prefix, "add", "bitrouter@bitrouter"], options);
    const list = JSON.parse(
      output(process.execPath, [...prefix, "list", "--json"], options),
    );
    if (
      !list.installed.some(
        (item: { name: string }) => item.name === "bitrouter",
      )
    )
      throw new Error("Codex did not load the bitrouter plugin");
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

function cargo(command: string, extra: string[]) {
  const packages = env("CARGO_ARGS").split(/\s+/);
  run("cargo", [command, ...packages, ...extra]);
}
tasks({
  plugin,
  clippy: () =>
    cargo("clippy", ["--all-features", "--tests", "--", "-D", "warnings"]),
  msrv: () => cargo("check", ["--all-features"]),
  doc: () => cargo("doc", ["--all-features", "--no-deps"]),
  doctest: () => cargo("test", ["--doc", "--all-features"]),
  "install-api": () => run("cargo", ["install", "--locked", env("TOOL")]),
});
