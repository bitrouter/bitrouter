// pull_request_target runs this file from the trusted base commit without checking out PR code.
type Tree = { truncated: boolean; tree: { path: string; sha: string }[] };
type Pull = {
  base: { sha: string };
  head: { sha: string };
  labels: { name: string }[];
};

export async function reconcile(
  number: string,
  read: <T>(path: string) => Promise<T>,
  write: (path: string, method: string, body?: object) => Promise<void>,
) {
  if (!/^\d+$/.test(number)) throw new Error("Invalid pull request number");
  const current = await read<Pull>("pulls/" + number);
  const { merge_base_commit } = await read<{
    merge_base_commit: { sha: string };
  }>("compare/" + current.base.sha + "..." + current.head.sha + "?per_page=1");
  // Tree IDs include all descendants, independent of the PR files API's pagination cap.
  async function specTree(sha: string) {
    const result = await read<Tree>("git/trees/" + sha);
    if (result.truncated) throw new Error("Incomplete root tree for " + sha);
    return result.tree.find((child) => child.path === "specs")?.sha;
  }
  const [base, head] = await Promise.all([
    specTree(merge_base_commit.sha),
    specTree(current.head.sha),
  ]);
  const labels = "issues/" + number + "/labels";
  if (base !== head && !current.labels.some((l) => l.name === "spec-change"))
    await write(labels, "POST", { labels: ["spec-change"] });
  if (base === head && current.labels.some((l) => l.name === "spec-change"))
    await write(labels + "/spec-change", "DELETE");
}
if (import.meta.main) {
  const { GITHUB_API_URL, GITHUB_REPOSITORY, GH_TOKEN, NUMBER } = process.env;
  if (!GITHUB_API_URL || !GITHUB_REPOSITORY || !GH_TOKEN || !NUMBER)
    throw new Error("Missing GitHub PR environment");
  async function request(path: string, method = "GET", body?: object) {
    const response = await fetch(
      GITHUB_API_URL + "/repos/" + GITHUB_REPOSITORY + "/" + path,
      {
        method,
        headers: {
          Authorization: "Bearer " + GH_TOKEN,
          Accept: "application/vnd.github+json",
          "Content-Type": "application/json",
        },
        body: body ? JSON.stringify(body) : undefined,
      },
    );
    if (!response.ok)
      throw new Error(method + " " + path + " returned " + response.status);
    return response;
  }
  await reconcile(
    NUMBER,
    async (path) => (await request(path)).json(),
    async (path, method, body) => {
      await request(path, method, body);
    },
  );
}
