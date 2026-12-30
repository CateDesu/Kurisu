import assert from "node:assert/strict";
import { test } from "node:test";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { retentionPlan, pruneNativeReleases } from "./prune-native-releases.mjs";

const commit = "a".repeat(40);
const names = tag => ["kurisu-native", "kurisu-native.exe", `Kurisu-Native_${tag.slice(1)}_x64-install.exe`,
  `Kurisu_${tag.slice(1)}_linux-x64.tar.gz`].flatMap(name => [name, `${name}.sha256`]);
const release = (id, tag, native = true) => ({ id, tag_name: tag, draft: false, prerelease: false,
  assets: (native ? names(tag) : []).map((name, index) => ({
    id: id * 100 + index, name, state: "uploaded", size: name.endsWith(".sha256") ? 96 : 2048,
  })) });
const releases = () => [release(1, "v1.0.0", false), release(3, "v1.1.0"), release(4, "v1.1.4"), release(5, "v1.1.5")];

test("keep newest native, drafts, prereleases and historical non-native tags while pruning older native releases", () => {
  const rows = releases();
  rows.push({ ...release(6, "v1.1.3"), draft: true }, { ...release(7, "v1.1.6"), prerelease: true });
  const result = retentionPlan(rows, "v1.1.5");
  assert.deepEqual(result.remove.map(row => row.tag_name), ["v1.1.0", "v1.1.4"]);
  assert.equal(result.keep.tag_name, "v1.1.5");
});

test("refuse stale, missing, draft or incomplete replacement releases", () => {
  assert.throws(() => retentionPlan(releases(), "v1.1.4"), /newest/);
  assert.throws(() => retentionPlan(releases().slice(0, -1), "v1.1.5"), /required/);
  for (const field of ["draft", "prerelease"]) {
    const rows = releases(); rows.at(-1)[field] = true;
    assert.throws(() => retentionPlan(rows, "v1.1.5"), /required/);
  }
  const rows = releases(); rows.at(-1).assets.pop();
  assert.throws(() => retentionPlan(rows, "v1.1.5"), /required/);
});

test("preserve incomplete or unknown old releases", () => {
  const rows = releases(); rows.find(row => row.id === 3).assets.pop();
  rows.push(release(8, "historical-build", false), release(9, "0.9.0"), release(10, "v0.65536.0"));
  assert.deepEqual(retentionPlan(rows, "v1.1.5").remove.map(row => row.id), [4]);
});

for (const fault of ["zero byte", "starter", "duplicate"]) {
  test("preserve older releases with a " + fault + " mandatory asset", context => {
    const f = fixture(context);
    const older = f.remaining().find(row => row.id === 3);
    const asset = older.assets.at(-1);
    if (fault === "zero byte") asset.size = 0;
    if (fault === "starter") asset.state = "starter";
    if (fault === "duplicate") older.assets.push({ ...asset, id: 390 });
    const result = pruneNativeReleases("v1.1.5", f.directory, f.execute, commit);
    assert.deepEqual(result.removed, ["v1.1.4"]);
    assert.ok(f.remaining().includes(older));
  });
}

test("prune superseded native release carrying extra older assets", () => {
  const rows = releases();
  rows.find(row => row.id === 4).assets.push({ name: "Kurisu_1.0.0_x64-setup.exe" }, { name: "kurisu" });
  assert.deepEqual(retentionPlan(rows, "v1.1.5").remove.map(row => row.id), [3, 4]);
});

function fixture(context, fault = "") {
  const directory = mkdtempSync(join(tmpdir(), "kurisu-retention-test-"));
  context.after(() => rmSync(directory, { recursive: true, force: true }));
  let rows = releases();
  const files = new Map();
  for (const name of names("v1.1.5").filter(name => !name.endsWith(".sha256"))) {
    const bytes = Buffer.from(`payload ${name}`);
    files.set(name, bytes);
    files.set(`${name}.sha256`, Buffer.from(`${createHash("sha256").update(bytes).digest("hex")}  ${name}\n`));
  }
  for (const [name, bytes] of files) writeFileSync(join(directory, name), bytes);
  const commands = [];
  let downloaded = false;
  const execute = args => {
    commands.push(args);
    if (args.includes("--paginate")) {
      assert.ok(args.includes("--jq"), "expected --jq projection on paginated release listing");
      assert.ok(!args.includes("--slurp"), "gh api does not allow --slurp with --jq");
      if (downloaded && fault === "newer") rows = [...rows.filter(row => row.id !== 9), release(9, "v1.1.6")];
      if (downloaded && fault === "changed") rows.at(-1).assets[0].id++;
      return rows.map(row => JSON.stringify({
        id: row.id,
        tag_name: row.tag_name,
        draft: row.draft,
        prerelease: row.prerelease,
        assets: row.assets.map(({ id, name, size, state, digest, updated_at }) => ({
          id, name, size, state, digest, updated_at,
        })),
      })).join("\n");
    }
    if (args[0] === "release" && args[1] === "download") {
      const tag = args[2];
      const destination = args[args.indexOf("--dir") + 1];
      for (let index = 0; index < args.length; index++) if (args[index] === "--pattern") {
        const name = args[index + 1];
        let bytes = files.get(name);
        if (fault === "public" && tag === "v1.1.5" && name === "kurisu-native") bytes = Buffer.from("wrong release binary");
        if (fault === "missing" && name === "kurisu-native.exe") throw new Error("Asset missing");
        writeFileSync(join(destination, name), bytes);
      }
      downloaded = true;
      return "";
    }
    if (args[1]?.endsWith("/git/ref/tags/v1.1.5")) {
      assert.ok(downloaded);
      if (fault === "annotated") return JSON.stringify({object: {type: "tag", sha: "c".repeat(40)}});
      const moved = fault === "moved" || (fault === "between" && !rows.some(row => row.id === 3));
      return JSON.stringify({object: {type: "commit", sha: moved ? "b".repeat(40) : commit}});
    }
    if (args[1]?.endsWith("/git/tags/" + "c".repeat(40))) {
      return JSON.stringify({object: {type: "commit", sha: commit}});
    }
    assert.deepEqual(args.slice(0, 3), ["api", "--method", "DELETE"]);
    assert.match(args[3], /\/releases\/\d+$/);
    const id = Number(args[3].split("/").at(-1));
    if (fault !== "not-deleted") rows = rows.filter(row => row.id !== id);
    return "";
  };
  return { directory, commands, execute, remaining: () => rows };
}

test("verify published bytes before deleting only old native release records", context => {
  const f = fixture(context);
  f.remaining().unshift(release(8, "8.0.0"), release(9, "v65536.0.0"));
  const result = pruneNativeReleases("v1.1.5", f.directory, f.execute, commit);
  assert.deepEqual(result.removed, ["v1.1.0", "v1.1.4"]);
  assert.deepEqual(f.remaining().map(row => row.tag_name), ["8.0.0", "v65536.0.0", "v1.0.0", "v1.1.5"]);
  assert.ok(result.tagsRetained);
  assert.equal(f.commands.filter(args => args.includes("DELETE")).length, 2);
  assert.ok(f.commands.findIndex(args => args.includes("DELETE")) > f.commands.findLastIndex(args => args[1] === "download"));
  assert.ok(!f.commands.some(args => args.some(arg => arg.includes("git/refs") || arg === "--cleanup-tag")));
});

for (const fault of ["public", "missing", "newer", "changed"]) {
  test(`${fault} publication failure prevents all deletion`, context => {
    const f = fixture(context, fault);
    assert.throws(() => pruneNativeReleases("v1.1.5", f.directory, f.execute, commit));
    assert.equal(f.commands.filter(args => args.includes("DELETE")).length, 0);
  });
}

test("retention checks the planned tag after download and before each deletion", context => {
  for (const [fault, count] of [["moved", 0], ["between", 1]]) {
    const f = fixture(context, fault);
    assert.throws(() => pruneNativeReleases("v1.1.5", f.directory, f.execute, commit), /planned commit/);
    assert.equal(f.commands.filter(args => args.includes("DELETE")).length, count);
  }
  const f = fixture(context, "annotated");
  assert.throws(() => pruneNativeReleases("v1.1.5", f.directory, f.execute, ""), /planned release commit/);
  assert.equal(f.commands.length, 0);
  assert.equal(pruneNativeReleases("v1.1.5", f.directory, f.execute, commit).removed.length, 2);
  assert.equal(f.commands.filter(args => args[1]?.includes("/git/tags/")).length, 2);
});

test("a deletion that does not land stops cleanup", context => {
  const f = fixture(context, "not-deleted");
  assert.throws(() => pruneNativeReleases("v1.1.5", f.directory, f.execute, commit), /did not land/);
  assert.equal(f.commands.filter(args => args.includes("DELETE")).length, 1);
});

test("pruneNativeReleases honors GITHUB_REPOSITORY and rejects uppercase sidecars", context => {
  const f = fixture(context);
  const sidecar = join(f.directory, "kurisu-native.sha256");
  const original = createHash("sha256").update(Buffer.from("payload kurisu-native")).digest("hex");
  writeFileSync(sidecar, `${original.toUpperCase()}  kurisu-native\n`);
  const prev = process.env.GITHUB_REPOSITORY;
  process.env.GITHUB_REPOSITORY = "ForkOwner/Kurisu";
  try {
    assert.throws(() => pruneNativeReleases("v1.1.5", f.directory, args => {
      const out = f.execute(args);
      if (args[0] === "release" && args[1] === "download" && args[2] === "v1.1.5") {
        const destination = args[args.indexOf("--dir") + 1];
        writeFileSync(join(destination, "kurisu-native.sha256"), `${original.toUpperCase()}  kurisu-native\n`);
      }
      return out;
    }, commit), /Published checksum does not match: kurisu-native/);
    assert.ok(f.commands[0].includes("repos/ForkOwner/Kurisu/releases?per_page=100"));
  } finally {
    if (prev === undefined) delete process.env.GITHUB_REPOSITORY;
    else process.env.GITHUB_REPOSITORY = prev;
  }
});

test("cli execution handles paginated release listings larger than default spawnSync buffer", {
  skip: process.platform === "win32",
}, context => {
  const f = fixture(context);
  const bin = join(f.directory, "bin");
  mkdirSync(bin);
  const releasesPath = join(f.directory, "huge-releases.json");
  const padding = "y".repeat(3_500);
  const manyDrafts = Array.from({ length: 450 }, (_, index) => ({
    id: 1000 + index,
    tag_name: `v1.0.0.${index + 100}-${padding}`,
    draft: true,
    prerelease: false,
    assets: [],
  }));
  writeFileSync(releasesPath, JSON.stringify([...f.remaining(), ...manyDrafts]));
  writeFileSync(join(bin, "gh"), `#!/usr/bin/env node
const fs = require("node:fs");
const path = require("node:path");
const args = process.argv.slice(2);
if (args[0] === "api" && args.includes("--paginate")) {
  if (!args.includes("--jq") || args.includes("--slurp")) process.exit(2);
  const rows = JSON.parse(fs.readFileSync(process.env.KURISU_HUGE_RELEASES, "utf8"));
  for (const row of rows) {
    console.log(JSON.stringify({
      id: row.id,
      tag_name: row.tag_name,
      draft: row.draft,
      prerelease: row.prerelease,
      assets: row.assets,
    }));
  }
} else if (args[0] === "release" && args[1] === "download") {
  const destination = args[args.indexOf("--dir") + 1];
  for (let index = 0; index < args.length; index++) if (args[index] === "--pattern") {
    const name = args[index + 1];
    fs.copyFileSync(path.join(process.env.KURISU_ASSET_DIR, name), path.join(destination, name));
  }
} else if (args[1]?.endsWith("/git/ref/tags/v1.1.5")) {
  console.log(JSON.stringify({object: {type: "commit", sha: process.env.RELEASE_COMMIT}}));
} else if (args[0] === "api" && args.includes("DELETE")) {
  const id = Number(args.at(-1).split("/").at(-1));
  const rows = JSON.parse(fs.readFileSync(process.env.KURISU_HUGE_RELEASES, "utf8")).filter(row => row.id !== id);
  fs.writeFileSync(process.env.KURISU_HUGE_RELEASES, JSON.stringify(rows));
}
`, { mode: 0o755 });
  const cli = spawnSync(process.execPath, [
    fileURLToPath(new URL("prune-native-releases.mjs", import.meta.url)),
    "v1.1.5",
    f.directory,
  ], {
    encoding: "utf8",
    env: {
      ...process.env,
      PATH: `${bin}:${process.env.PATH}`,
      RELEASE_COMMIT: commit,
      KURISU_HUGE_RELEASES: releasesPath,
      KURISU_ASSET_DIR: f.directory,
    },
  });
  assert.equal(cli.status, 0, cli.stderr);
  const parsed = JSON.parse(cli.stdout.trim().split("\n").at(-1));
  assert.deepEqual(parsed.removed, ["v1.1.0", "v1.1.4"]);
});
