import { $ } from "bun";
import { join } from "node:path";

interface Package {
  name: string;
  version: string;
  publish: string[] | null;
}

interface RegistryVersion {
  vers: string;
  yanked: boolean;
  cksum: string;
}

function indexPath(name: string): string {
  if (name.length < 3) return `${name.length}/${name}`;
  if (name.length === 3) return `3/${name[0]}/${name}`;
  return `${name.slice(0, 2)}/${name.slice(2, 4)}/${name}`;
}

// With --registry-manifest-path, release-plz 0.4.3 ignores the archive's VCS commit.
// Sibling crates have no public tags. Supply their default lookup names only in the PR checkout.
async function setComparisonTag(tag: string, archiveDir: string) {
  const info = await Bun.file(join(archiveDir, ".cargo_vcs_info.json")).json();
  const commit = info.git?.sha1;
  if (typeof commit !== "string" || !/^[0-9a-f]{40}$/.test(commit)) {
    throw new Error(`Missing published commit for ${tag}`);
  }
  const ref = `refs/tags/${tag}^{commit}`;
  const existing = await $`git rev-parse --verify --quiet ${ref}`.quiet().nothrow();
  if (existing.exitCode === 0) {
    if (existing.text().trim() !== commit) throw new Error(`Published commit differs from ${tag}`);
    return;
  }
  await $`git tag --no-sign ${tag} ${commit}`.quiet();
}

const directory = process.argv[2];
if (!directory) throw new Error("Provide a baseline directory or --check-crate-names");

const { packages } = (await $`cargo metadata --locked --no-deps --format-version 1`
  .quiet()
  .json()) as { packages: Package[] };
const publishable = packages.filter(({ publish }) => publish === null || publish.includes("crates-io"));

async function hasRegistryEntry(name: string, output: string) {
  const url = `https://index.crates.io/${indexPath(name.toLowerCase())}`;
  const status = await $`curl --silent --show-error --retry 3 --retry-all-errors --max-time 30 --output ${output} --write-out "%{http_code}" ${url}`.quiet().text();
  if (status === "404") return false;
  if (status !== "200") throw new Error(`crates.io index for ${name} returned HTTP ${status}`);
  return true;
}

if (directory === "--check-crate-names") {
  const missing = await Promise.all(publishable.map(async ({ name }) =>
    await hasRegistryEntry(name, "/dev/null") ? null : name));
  const names = missing.filter(Boolean);
  if (names.length) {
    throw new Error(
      `Trusted Publishing cannot create new crates: ${names.join(", ")}. Bootstrap their names on crates.io and configure Trusted Publishing before rerunning this release.`,
    );
  }
  process.exit(0);
}

const baselines = await Promise.all(
  publishable.map(async ({ name, version }) => {
    const index = join(directory, `${name}.index`);
    if (!await hasRegistryEntry(name, index)) return null;

    const baseline = (await Bun.file(index).text())
      .trim()
      .split("\n")
      .map((entry) => JSON.parse(entry) as RegistryVersion)
      .filter(({ vers, yanked }) => !yanked && Bun.semver.order(vers, version) <= 0)
      .sort((a, b) => Bun.semver.order(b.vers, a.vers))[0];
    if (!baseline) return null;

    const member = `${name}-${baseline.vers}`;
    const archive = join(directory, `${member}.crate`);
    await $`curl --fail --silent --show-error --location --retry 3 --retry-all-errors --max-time 60 --output ${archive} https://static.crates.io/crates/${name}/${member}.crate`.quiet();
    const checksum = new Bun.CryptoHasher("sha256")
      .update(await Bun.file(archive).arrayBuffer())
      .digest("hex");
    if (checksum !== baseline.cksum) throw new Error(`Checksum mismatch for ${member}`);
    await $`tar -xzf ${archive} -C ${directory}`.quiet();
    if (name !== "bitrouter") {
      await setComparisonTag(`${name}-v${baseline.vers}`, join(directory, member));
    }
    console.error(`Release baseline for ${name} ${version}: ${baseline.vers}`);
    return member;
  }),
);

await Bun.write(
  join(directory, "Cargo.toml"),
  `[workspace]\nresolver = "3"\nmembers = ${JSON.stringify(baselines.filter((member) => member !== null))}\n`,
);
