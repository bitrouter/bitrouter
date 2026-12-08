import { expect, test } from "bun:test";
import { checkResults, selection } from "./jobs";

test("the required product check waits for every CI job", async () => {
  const workflow = Bun.file(new URL("../../workflows/ci.yml", import.meta.url));
  const { jobs } = Bun.YAML.parse(await workflow.text());
  const { "test-ubuntu": aggregate, ...dependencies } = jobs;
  expect(aggregate.needs.toSorted()).toEqual(Object.keys(dependencies).sort());
});

test("CI selection covers both sides of product moves and falls back on an unknown base", () => {
  expect(selection(["specs/repository/layout.ts"])["cargo-args"]).toBe("");
  expect(selection(["specs/behavior/bro/README.md"])["cargo-args"]).toBe(
    "-p bitrouter-bro",
  );
  expect(
    selection(["apps/bitrouter/old.rs", "apps/bro/new.rs"])["cargo-args"],
  ).toBe("-p bitrouter-bro -p bitrouter");
  expect(selection(["registry/catalog.json"])).toMatchObject({
    registry: true,
    shared: false,
    gateway: false,
  });
  expect(selection(["apps/bro/src/gateway.rs"])).toMatchObject({
    bro: true,
    gateway: true,
  });
  expect(selection(null)).toEqual({
    bro: true,
    gateway: true,
    shared: true,
    registry: true,
    "cargo-args": "--workspace",
  });
});
test("a skip is allowed only for unselected jobs and a cancelled job fails the aggregate", () => {
  const success = { result: "success" },
    skipped = { result: "skipped" };
  const outputs = {
    gateway: "false",
    bro: "false",
    shared: "false",
    registry: "false",
  };
  const needs = {
    changes: { ...success, outputs },
    "repository-hygiene": success,
    "build-gateway-features": success,
    fmt: success,
    "agent-plugin": success,
    dist: skipped,
  };
  expect(() => checkResults(needs)).not.toThrow();
  expect(() =>
    checkResults({ ...needs, dist: { result: "cancelled" } }),
  ).toThrow("dist");
  outputs.registry = "true";
  expect(() => checkResults(needs)).toThrow("dist");
});

test("the aggregate requires strict feature checks on release and documentation PRs", () => {
  const success = { result: "success" }, skipped = { result: "skipped" };
  const docs = { bro: "false", gateway: "false", shared: "false", registry: "false" };
  for (const selection of [
    { changes: skipped, fmt: skipped, "agent-plugin": skipped },
    { changes: { ...success, outputs: docs }, fmt: success, "agent-plugin": success },
  ]) {
    const needs = { ...selection, "repository-hygiene": success };
    const aggregate = (result: string) =>
      checkResults({ ...needs, "build-gateway-features": { result } });
    expect(() => aggregate("success")).not.toThrow();
    for (const result of ["failure", "cancelled", "skipped"]) {
      expect(() => aggregate(result)).toThrow("build-gateway-features");
    }
  }
});

test("PR CI compiles every distribution acceptance feature set", async () => {
  const workflows = new URL("../../workflows/", import.meta.url);
  const read = async (name: string) => Bun.YAML.parse(await Bun.file(new URL(name, workflows)).text());
  const ci = await read("ci.yml");
  const acceptance = await read("distribution-acceptance.yml");
  const matrixJob = ci.jobs["build-gateway-features"];
  expect(matrixJob.if).toBe("!cancelled()");
  expect(ci.jobs["test-ubuntu"].if).toBe("always()");
  const profiles = matrixJob.strategy.matrix.include.flatMap(
    (group: Record<string, string>) => JSON.parse(group["production-features"]),
  );
  for (const features of acceptance.jobs["application-features"].strategy.matrix.features) {
    expect(profiles).toContain(features);
  }
});
