// A tailnet where an admin has to approve new devices.
import assert from "node:assert/strict";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { startTestnet } from "./testnet.js";

const { call, startWorker } = await startTestnet("-approval");

// Takes a minute: that is when a node that isn't accepted asks for another key.
test("a node that waits for approval doesn't use up more keys", async (t) => {
  const env = { OIDC: "1", TS_AUTHKEY: "", TS_CLIENT_ID: "client", TS_TAGS: "tag:do" };
  const node = await startWorker(t, { env });
  await node.until((s) => s.state === "NeedsMachineAuth");
  await sleep(65_000);
  assert.equal((await node.call("status")).state, "NeedsMachineAuth");
  assert.equal((await call("client", { id: env.TS_CLIENT_ID })).keys.length, 1);
});
