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

const directory = process.argv[2];
if (!directory) throw new Error("Provide a temporary baseline workspace directory");

const { packages } = (await $`cargo metadata --locked --no-deps --format-version 1`
  .quiet()
  .json()) as { packages: Package[] };
const baselines = await Promise.all(
  packages
    .filter(({ publish }) => publish === null || publish.includes("crates-io"))
    .map(async ({ name, version }) => {
      const index = join(directory, `${name}.index`);
      const status = await $`curl --silent --show-error --retry 3 --max-time 30 --output ${index} --write-out "%{http_code}" https://index.crates.io/${indexPath(name.toLowerCase())}`
        .quiet()
        .text();
      if (status === "404") return null;
      if (status !== "200") throw new Error(`crates.io index for ${name} returned HTTP ${status}`);

      const baseline = (await Bun.file(index).text())
        .trim()
        .split("\n")
        .map((entry) => JSON.parse(entry) as RegistryVersion)
        .filter(({ vers, yanked }) => !yanked && Bun.semver.order(vers, version) <= 0)
        .sort((a, b) => Bun.semver.order(b.vers, a.vers))[0];
      if (!baseline) return null;

      const member = `${name}-${baseline.vers}`;
      const archive = join(directory, `${member}.crate`);
      await $`curl --fail --silent --show-error --location --retry 3 --max-time 60 --output ${archive} https://static.crates.io/crates/${name}/${member}.crate`.quiet();
      const checksum = new Bun.CryptoHasher("sha256")
        .update(await Bun.file(archive).arrayBuffer())
        .digest("hex");
      if (checksum !== baseline.cksum) throw new Error(`Checksum mismatch for ${member}`);
      await $`tar -xzf ${archive} -C ${directory}`.quiet();
      console.error(`Release baseline for ${name} ${version}: ${baseline.vers}`);
      return member;
    }),
);

await Bun.write(
  join(directory, "Cargo.toml"),
  `[workspace]\nresolver = "3"\nmembers = ${JSON.stringify(baselines.filter((member) => member !== null))}\n`,
);
