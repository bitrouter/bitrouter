import { chmodSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { env, output, run, setOutput, tasks } from "./process";
import { verifyBinary } from "./archives";
function runClients(script: string) {
  const node = Bun.which("node");
  if (!node) throw new Error("Node is required to run the client suite");
  run(process.execPath, ["run", script], {
    env: { ...process.env, BITROUTER_TEST_NODE: node },
  });
}
tasks({
  deterministic: () => {
    chmodSync(env("BITROUTER_TEST_BEHAVIOR_UPSTREAM"), 0o755);
    run(process.execPath, ["install", "--frozen-lockfile", "--ignore-scripts"]);
    runClients("test:behavior");
  },
  live: () => {
    if (process.env.BITROUTER_BEHAVIOR_LIVE !== "1")
      throw new Error("Release live checks require operator-approved BITROUTER_BEHAVIOR_LIVE=1 and finite budget variables");
    runClients("test:behavior:live");
  },
  candidate: () => {
    const rev = (ref: string) => output("git", ["rev-parse", ref]).trim();
    const head = env("PR_HEAD");
    if (
      rev("HEAD") !== env("GITHUB_SHA") ||
      rev("HEAD^2") !== head ||
      rev("HEAD^{tree}") !== rev(head + "^{tree}")
    )
      throw new Error(
        "Update the release PR against main and rerun the checks",
      );
  },
  build: () => {
    run("cargo", [
      "build",
      "--locked",
      "-p",
      "bitrouter",
      "--bin",
      "bitrouter",
    ]);
    mkdirSync("behavior-bin", { recursive: true });
    run("tar", [
      "-czf",
      "behavior-bin/bitrouter.tar.gz",
      "-C",
      "target/debug",
      "bitrouter",
    ]);
    writeFileSync("behavior-bin/tests.sha", env("GITHUB_SHA") + "\n");
    setOutput("artifact-name", env("BEHAVIOR_ARTIFACT_NAME"));
  },
  unpack: () => {
    if (
      readFileSync("behavior-bin/tests.sha", "utf8").trimEnd() !==
      env("GITHUB_SHA")
    )
      throw new Error("Behavior archive revision mismatch");
    run("tar", ["-xzf", "behavior-bin/bitrouter.tar.gz", "-C", "behavior-bin"]);
    chmodSync("behavior-bin/bitrouter", 0o755);
    verifyBinary("behavior-bin/bitrouter", "bitrouter");
  },
});
