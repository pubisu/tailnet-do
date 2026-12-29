// Logging in: with an OIDC token, an auth key, or by hand.
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { startTestnet } from "./testnet.js";

const { call, startWorker } = await startTestnet();

let clients = 0;
/** Settings for logging in with OIDC, each time as a new client. */
const oidc = () => ({ OIDC: "1", TS_AUTHKEY: "", TS_CLIENT_ID: `client${clients++}`, TS_TAGS: "tag:do, tag:x" });
const client = (env) => call("client", { id: env.TS_CLIENT_ID });

describe("OIDC", { concurrency: 4 }, () => {
  test("a new node gets a single-use key", async (t) => {
    const env = oidc();
    const node = await startWorker(t, { env });
    const status = await node.until();
    assert.equal(status.loginURL, undefined);
    assert.deepEqual((await client(env)).keys, [
      { reusable: false, ephemeral: false, preauthorized: false, tags: ["tag:do", "tag:x"] },
    ]);
    const [registered] = await call("nodes", { hostname: node.hostname });
    assert.deepEqual(registered.tags, ["tag:do", "tag:x"]);
  });

  test("a restart needs no key, unless the node was deleted meanwhile", async (t) => {
    const env = oidc();
    const node = await startWorker(t, { env });
    await node.until();
    await node.restart();
    await node.until();
    assert.equal((await client(env)).exchanges, 1);

    await node.restart();
    assert.equal(await call("delete", { hostname: node.hostname }), 1);
    await node.until();
    assert.equal((await client(env)).exchanges, 2);
  });

  test("logout() logs out and makes no key", async (t) => {
    const env = oidc();
    const node = await startWorker(t, { env });
    await node.until();
    // The restored node hasn't asked for a key yet, so this is when it would.
    await node.restart();
    await node.until();
    await node.call("logout");
    await sleep(3000);
    assert.equal((await node.call("status")).state, "NeedsLogin");
    assert.equal((await client(env)).exchanges, 1);
  });

  test("a refused token is reported and tried again, with a new token", async (t) => {
    const env = oidc();
    await call("refuse", { id: env.TS_CLIENT_ID, times: 1 });
    const node = await startWorker(t, { env });
    const { state, error } = await node.until((s) => s.error);
    assert.equal(state, "NeedsLogin");
    assert.match(error, /token exchange failed: HTTP 403 subject does not match/);
    assert.equal((await node.until()).error, undefined);
    const { jwts } = await client(env);
    assert.equal(new Set(jwts).size, 2);
  });

  test("logout() ends the retries", async (t) => {
    const env = oidc();
    await call("refuse", { id: env.TS_CLIENT_ID, times: 99 });
    const node = await startWorker(t, { env });
    await node.until((s) => s.error);
    await node.call("logout");
    const { exchanges } = await client(env);
    await sleep(7000);
    assert.equal((await client(env)).exchanges, exchanges);
  });

  // Takes a minute: that is how long the node waits before it gives up on a key.
  test("a key that is used up without the node knowing is replaced", async (t) => {
    const env = oidc();
    const node = await startWorker(t, { env });
    await call("lose", { hostname: node.hostname });
    await node.until((s) => s.error?.includes("invalid key"));
    await node.until(undefined, 90_000);
    assert.equal((await client(env)).keys.length, 2);
  });

  test("incomplete settings are refused", async (t) => {
    const noToken = await startWorker(t, { env: { ...oidc(), OIDC: "" } });
    await assert.rejects(noToken.call("status"), /clientID needs idToken/);
    const noTags = await startWorker(t, { env: { ...oidc(), TS_TAGS: "" } });
    await assert.rejects(noTags.call("status"), /at least one tag/);
  });
});

describe("other logins", { concurrency: 4 }, () => {
  test("an auth key wins over OIDC", async (t) => {
    const { TS_AUTHKEY: _, ...env } = oidc();
    const node = await startWorker(t, { env });
    await node.until();
    assert.equal((await client(env)).exchanges, 0);
  });

  test("a node with an auth key stays logged out after logout()", async (t) => {
    const node = await startWorker(t);
    await node.until();
    await node.call("logout");
    await sleep(3000);
    assert.equal((await node.call("status")).state, "NeedsLogin");
  });

  test("without a key there is a login URL, until the login is done", async (t) => {
    const node = await startWorker(t, { env: { TS_AUTHKEY: "" } });
    const { loginURL } = await node.until((s) => s.loginURL);
    assert.equal(await call("visit", { loginURL }), true);
    assert.equal((await node.until()).loginURL, undefined);
  });
});
