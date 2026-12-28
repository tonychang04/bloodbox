// Runs against a real server with the fake backend. Start them with sdk/test.sh.
import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { inspect } from "node:util";

import { Bloodbox, BloodboxError } from "../src/index.js";

const server = new Bloodbox();

afterEach(async () => {
  for (const sandbox of await server.list()) await sandbox.delete();
  for (const { id } of await server.snapshots()) await server.deleteSnapshot(id);
});

const refusedWith = (code: string) => (error: unknown) => error instanceof BloodboxError && error.code === code;

test("a sandbox can be used", async () => {
  const sandbox = await server.create({ name: "demo", memory_mb: 256 });
  assert.equal(sandbox.data.state, "running");
  const result = await sandbox.run("echo hi", { env: { A: "b" }, timeout_seconds: 5 });
  assert.deepEqual([result.stdout, result.exit_code], ["fake: echo hi\n", 0]);
  await sandbox.write("/work/a b.txt", "héllo");
  assert.equal(await sandbox.readText("/work/a b.txt"), "héllo");
  await sandbox.write("/work/bytes", new Uint8Array([0, 255]));
  assert.deepEqual(await sandbox.read("/work/bytes"), new Uint8Array([0, 255]));
  assert.deepEqual((await sandbox.listFiles("/work")).map(({ name }) => name), ["a b.txt", "bytes"]);
  const program = await sandbox.start("serve");
  let output = "";
  for await (const part of sandbox.follow(program.id)) output += part;
  assert.equal(output, "fake: serve\n");
  assert.deepEqual(await sandbox.programs(), [program]);
  assert.match(await sandbox.share(8000), /\.preview\.localhost/);
  await sandbox.unshare(8000);
  const before = sandbox.data.expires_at;
  assert.ok((await sandbox.extend(60)).data.expires_at > before);
  await sandbox.delete();
  await sandbox.delete();
  await assert.rejects(server.get(sandbox.id), refusedWith("not_found"));
});

test("saving and copying", async () => {
  const sandbox = await server.create();
  await sandbox.write("/work/mark", "1");
  assert.equal((await sandbox.pause()).data.state, "paused");
  await assert.rejects(sandbox.run("ls"), refusedWith("paused"));
  assert.equal((await sandbox.resume(5)).data.state, "running");
  const snapshot = await sandbox.snapshot("ready");
  const copies = [...(await sandbox.fork({ count: 2 })), await server.create({ snapshot: snapshot.id })];
  for (const copy of copies) assert.equal(await copy.readText("/work/mark"), "1");
  assert.deepEqual(await server.snapshots(), [snapshot]);
});

test("mistakes are explained, and the key stays hidden", async () => {
  await assert.rejects(new Bloodbox({ apiKey: "wrong" }).list(), refusedWith("unauthorized"));
  await assert.rejects(server.create({ cpus: 99 }), refusedWith("invalid_cpus"));
  assert.throws(() => new Bloodbox({ url: "http://example.com", apiKey: "key" }), /https/);
  assert.ok(!inspect(new Bloodbox({ apiKey: "hunter2" }), { showHidden: true, depth: 5 }).includes("hunter2"));
});
