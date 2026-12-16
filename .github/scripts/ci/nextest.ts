import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { env, run, tasks } from "./process";
import { verifyBinary } from "./archives";

function suite(name: "bro" | "service", args: string[]) {
  const workspace = env("GITHUB_WORKSPACE"),
    target = join(workspace, "target"),
    restore = join(workspace, "ci-tests");
  const stamp = join(restore, "suite"),
    metadata = join(target, "nextest");
  if (
    !existsSync(stamp) ||
    readFileSync(stamp, "utf8").trim() !== name ||
    !existsSync(join(metadata, "binaries-metadata.json"))
  ) {
    mkdirSync(restore, { recursive: true });
    rmSync(join(restore, "target"), { recursive: true, force: true });
    run(
      "cargo-nextest",
      [
        "nextest",
        "list",
        "--list-type",
        "binaries-only",
        "--archive-file",
        "ci-artifacts/" + name + ".tar.zst",
        "--extract-to",
        restore,
        "--workspace-remap",
        workspace,
      ],
      { stdio: ["ignore", "ignore", "inherit"] },
    );
    // CARGO_BIN_EXE paths in the test binaries point at the original target directory.
    rmSync(target, { recursive: true, force: true });
    renameSync(join(restore, "target"), target);
    writeFileSync(stamp, name + "\n");
  }
  process.env.BITROUTER_TEST_PREBUILT_ONLY = "1";
  const examples = join(target, "debug", "examples");
  process.env.BITROUTER_TEST_EXAMPLES_DIR = examples;
  const suffix = process.platform === "win32" ? ".exe" : "";
  if (name === "bro") {
    const binary = join(target, "debug", "bro" + suffix);
    process.env.BITROUTER_TEST_BRO = binary;
    if (!existsSync(join(examples, "bro_acp_fixture" + suffix)))
      throw new Error("Missing BRO ACP fixture");
    verifyBinary(binary, "bitrouter-bro");
  } else {
    const binary = join(target, "debug", "bitrouter" + suffix);
    process.env.BITROUTER_TEST_GATEWAY_BINARY = binary;
    verifyBinary(binary, "bitrouter");
  }
  const report = join(metadata, "ci", "junit.xml");
  rmSync(report, { force: true });
  try {
    run("cargo-nextest", [
      "nextest",
      "run",
      "--cargo-metadata",
      join(metadata, "cargo-metadata.json"),
      "--binaries-metadata",
      join(metadata, "binaries-metadata.json"),
      "--workspace-remap",
      workspace,
      "--target-dir-remap",
      target,
      "--profile",
      "ci",
      "--retries",
      "0",
      "--no-fail-fast",
      "--no-tests",
      "fail",
      ...args,
    ]);
  } finally {
    if (existsSync(report)) {
      mkdirSync("ci-test-results", { recursive: true });
      copyFileSync(
        report,
        join(mkdtempSync(join("ci-test-results", name + ".")), "junit.xml"),
      );
    }
  }
}
function database(backend: "mysql" | "postgres") {
  if (backend === "mysql") {
    const sql = [
      "SET GLOBAL log_bin_trust_function_creators = 1;",
      "GRANT ALL PRIVILEGES ON `bitrouter\\_schema\\_%`.* TO 'fixture'@'%';",
      "GRANT ALL PRIVILEGES ON `bitrouter\\_eval\\_%`.* TO 'fixture'@'%';",
    ].join("\n");
    run(
      "docker",
      [
        "exec",
        "-i",
        "-e",
        "MYSQL_PWD=fixture-password",
        env("MYSQL_CONTAINER"),
        "mysql",
        "--user=root",
      ],
      { input: sql, stdio: ["pipe", "inherit", "inherit"] },
    );
  }
  const url =
    backend +
    "://fixture:fixture-password@127.0.0.1:" +
    (backend === "postgres" ? 5432 : 3306) +
    "/bitrouter_test";
  process.env.BITROUTER_TEST_DATABASE_URL = url;
  process.env.BITROUTER_TEST_MIGRATION_DATABASE_URL = url;
  const ignored = ["--test-threads", "1", "--run-ignored", "only", "-E"];
  suite("service", [
    ...ignored,
    "kind(lib) & (test(/^db::migration::baseline::server_tests::" +
      backend +
      "_/) | test(/::db_server_(both|" +
      backend +
      ")_[^:]+$/))",
  ]);
  if (backend === "postgres") {
    const groups = [
      "db::migration::baseline::postgres_capacity_tests::",
      "db::migration::provider_technical::identity_tests::postgres_",
      "tenancy::receipts::store::capacity_tests::postgres_",
      "tenancy::tests::owned_backends::postgres_",
      "tenancy::tests::startup::owned::postgres_",
      "tenancy::actor::provider_technical::tests::postgres_",
      "tenancy::tests::resources::profile_observation::read_admission::postgres_",
    ];
    suite("service", [
      ...ignored,
      "kind(lib) & (" +
        groups.map((group) => "test(/^" + group + "/)").join(" | ") +
        ")",
    ]);
  }
}
tasks({
  bro: () => {
    const args = ["--test-threads", "2"];
    if (env("RUNNER_OS") === "Linux")
      process.env.BRO_TEST_REQUIRE_WORKSPACE_SANDBOX = "1";
    else args.push("-E", env("FILTER"));
    suite("bro", args);
  },
  native: () => suite("service", ["--test-threads", "2", "-E", env("FILTER")]),
  modules: () =>
    suite("service", ["--test-threads", "4", "-E", "kind(lib) | kind(bin)"]),
  integration: () =>
    suite("service", ["--test-threads", "2", "-E", "kind(test)"]),
  routing: () =>
    suite("service", [
      "--run-ignored",
      "only",
      "-E",
      "binary(=product_process)",
    ]),
  sandbox: () =>
    suite("service", [
      "--test-threads",
      "4",
      "--run-ignored",
      "only",
      "-E",
      "kind(lib) & test(/server_tools::sandbox::docker_tests::/)",
    ]),
  postgres: () => database("postgres"),
  mysql: () => database("mysql"),
});
