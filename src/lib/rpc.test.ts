import { test } from "node:test";
import assert from "node:assert/strict";
import { createRpc } from "./rpc.ts";

test("an invoke with no reply rejects within the timeout", async () => {
  let timedOut = 0;
  const rpc = createRpc(() => {}, 20, () => timedOut++);
  await assert.rejects(rpc.call("set_preferences", {}), /didn't answer "set_preferences"/);
  assert.equal(rpc.size, 0);
  assert.equal(timedOut, 1);
});

test("a reply resolves and cancels the timer", async () => {
  const sent: string[] = [];
  const rpc = createRpc((f) => sent.push(f), 20);
  const p = rpc.call("ping", { a: 1 });
  const { id } = JSON.parse(sent[0]);
  rpc.reply({ id, ok: 42 });
  assert.equal(await p, 42);
  await new Promise((r) => setTimeout(r, 40)); // would have fired by now
  assert.equal(rpc.size, 0);
});

test("an err reply rejects; a send on a dead socket rejects at once", async () => {
  const sent: string[] = [];
  const rpc = createRpc((f) => sent.push(f), 1000);
  const p = rpc.call("x", {});
  rpc.reply({ id: JSON.parse(sent[0]).id, err: "nope" });
  await assert.rejects(p, (e) => e === "nope");
  const dead = createRpc(() => {
    throw new Error("not open");
  }, 1000);
  await assert.rejects(dead.call("x", {}), /lost the connection/);
  assert.equal(dead.size, 0);
});

test("failAll rejects everything pending", async () => {
  const rpc = createRpc(() => {}, 1000);
  const p = rpc.call("x", {});
  rpc.failAll("gone");
  await assert.rejects(p, (e) => e === "gone");
});
