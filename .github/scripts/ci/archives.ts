import { createHash } from "node:crypto";
import {
  createReadStream,
  appendFileSync,
  chmodSync,
  copyFileSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { env, output, run, tasks } from "./process";

export function verifyBinary(binary: string, product: string) {
  const info = JSON.parse(output(binary, ["--json", "build-info"]));
  if (info.product !== product || info.source_revision !== env("GITHUB_SHA"))
    throw new Error("Unexpected product or revision for " + binary);
}
async function digest(file: string) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest("hex");
}
async function record(dir: string, files: string[]) {
  const lines = [];
  for (const file of files)
    lines.push((await digest(join(dir, file))) + "  " + file);
  writeFileSync(join(dir, "checksums.sha256"), lines.join("\n") + "\n");
}
async function verify(dir: string, files: string[]) {
  const manifest = readFileSync(join(dir, "checksums.sha256"), "utf8")
    .trimEnd()
    .split(/\r?\n/);
  if (manifest.length !== files.length)
    throw new Error("Unexpected checksum manifest in " + dir);
  for (const file of files) {
    if (!manifest.includes((await digest(join(dir, file))) + "  " + file))
      throw new Error("Checksum mismatch for " + file);
  }
}
async function build() {
  const suite = process.argv[3];
  const windows = env("RUNNER_OS") === "Windows",
    mac = env("RUNNER_OS") === "macOS";
  process.env.CARGO_TARGET_DIR = "target";
  let pkg: string, targets: string[], archive: string[];
  if (suite === "bro-companion") {
    run("cargo", [
      "build",
      "-p",
      "bitrouter-bro",
      "--locked",
      "--all-features",
      "--bin",
      "bro",
    ]);
    mkdirSync("ci-companion", { recursive: true });
    copyFileSync("target/debug/bro", "ci-companion/bro");
    await record("ci-companion", ["bro"]);
    return;
  } else if (suite === "service") {
    pkg = "bitrouter";
    targets = mac
      ? ["--example", "onboarding_fixture"]
      : windows
        ? []
        : ["--bin", "bitrouter", "--examples"];
    archive = [
      "--profile",
      "ci-service",
      ...(mac
        ? ["--lib", "--test", "mcp_config_pty", "--test", "native_cli"]
        : windows
          ? ["--lib", "--test", "invocation", "--test", "native_cli"]
          : []),
    ];
  } else if (suite === "bro") {
    pkg = "bitrouter-bro";
    targets = ["--example", "bro_acp_fixture"];
    archive = ["--profile", "ci-bro"];
    if (windows || mac)
      archive.push(
        "--bin",
        "bro",
        "--test",
        "native_boundaries",
        "--test",
        "acp_serve",
      );
    if (windows) archive.push("--test", "home_owner", "--test", "invocation");
  } else throw new Error("Unknown test suite " + suite);
  const flags = ["-p", pkg, "--locked", "--all-features"];
  if (targets.length) run("cargo", ["build", ...flags, ...targets]);
  mkdirSync("ci-artifacts", { recursive: true });
  run("cargo", [
    "nextest",
    "archive",
    ...flags,
    ...archive,
    "--archive-file",
    "ci-artifacts/" + suite + ".tar.zst",
  ]);
}
async function prepare() {
  const workspace = env("GITHUB_WORKSPACE");
  for (const [file, expected] of [
    ["tests.sha", env("GITHUB_SHA")],
    ["tests.workspace", workspace],
  ]) {
    if (readFileSync(join("ci-artifacts", file), "utf8").trimEnd() !== expected)
      throw new Error("Wrong artifact " + file);
  }
  const suite = env("PRODUCT");
  const files = [suite + ".tar.zst"];
  if (suite === "service") files.push("bitrouter-behavior-upstream");
  await verify("ci-artifacts", files);
  if (env("BRO_COMPANION") === "true") {
    await verify("ci-companion", ["bro"]);
    const binary = join(workspace, "ci-companion", "bro");
    chmodSync(binary, 0o755);
    verifyBinary(binary, "bitrouter-bro");
    appendFileSync(env("GITHUB_ENV"), "BITROUTER_TEST_BRO=" + binary + "\n");
  }
  // Test consumers may compile small fixtures with rustc but must use prebuilt Cargo artifacts.
  const blocker = join(env("RUNNER_TEMP"), "ci-no-build");
  mkdirSync(blocker, { recursive: true });
  writeFileSync(
    join(blocker, "cargo"),
    '#!/bin/sh\necho "CI test consumers must use prebuilt artifacts" >&2\nexit 97\n',
    { mode: 0o755 },
  );
  writeFileSync(
    join(blocker, "cargo.cmd"),
    "@echo CI test consumers must use prebuilt artifacts 1>&2\r\n@exit /b 97\r\n",
  );
  appendFileSync(env("GITHUB_PATH"), blocker + "\n");
}
if (import.meta.main)
  await tasks({
    build,
    prepare,
    fixture: () => {
      run("cargo", ["build", "--locked", "-p", "bitrouter-behavior-upstream"]);
      copyFileSync(
        "target/debug/bitrouter-behavior-upstream",
        "ci-artifacts/bitrouter-behavior-upstream",
      );
    },
    record: async () => {
      writeFileSync("ci-artifacts/tests.sha", env("GITHUB_SHA") + "\n");
      writeFileSync(
        "ci-artifacts/tests.workspace",
        env("GITHUB_WORKSPACE") + "\n",
      );
      await record("ci-artifacts", [
        "service.tar.zst",
        "bitrouter-behavior-upstream",
      ]);
    },
  });
