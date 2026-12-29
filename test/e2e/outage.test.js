// The relay goes away and comes back. A failed connection used to freeze the
// whole isolate, so these check that it keeps answering.
import assert from "node:assert/strict";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { startTestnet } from "./testnet.js";

const { call, startWorker } = await startTestnet();

const reachesPeer = async (node) => {
  for (const end = Date.now() + 30_000; Date.now() < end; await sleep(500)) {
    const response = await node.call("fetchPeer", "/up").catch(() => null);
    if (response?.status === 200) {
      return true;
    }
  }
  return false;
};

test("a node survives the relay being down", async (t) => {
  await call("relay", { on: false });
  const node = await startWorker(t);
  for (let i = 0; i < 10; i++) {
    assert.ok((await node.call("status")).state);
    await sleep(500);
  }
  await call("relay", { on: true });
  assert.ok(await reachesPeer(node), "didn't connect once the relay was up");

  await call("relay", { on: false });
  for (let i = 0; i < 6; i++) {
    assert.equal((await node.call("status")).state, "Running");
    await sleep(500);
  }
  await call("relay", { on: true });
  assert.ok(await reachesPeer(node), "didn't reconnect");
});
