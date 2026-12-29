// The library in workerd, on a tailnet that testnet/ runs on this machine. Needs
// Go and the test build of the library: npm run build:test

import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { copyFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";

const here = import.meta.dirname;
const tmp = mkdtempSync(join(tmpdir(), "tailnet-do-"));
const env = { ...process.env, TS_NO_LOGS_NO_SUPPORT: "1", WRANGLER_SEND_METRICS: "false", CI: "1" };
for (const name of ["http_proxy", "https_proxy"]) {
  delete env[name];
  delete env[name.toUpperCase()];
}

let testnet, worker, workerURL;

// Starts a program and waits for a line of its output.
function start(command, args, pattern, cwd = here) {
  const child = spawn(command, args, { cwd, env, detached: true });
  const ready = new Promise((resolve, reject) => {
    let output = "";
    for (const stream of [child.stdout, child.stderr]) {
      stream.on("data", (chunk) => {
        if (process.env.VERBOSE) process.stderr.write(chunk);
        output += chunk;
        const match = output.match(pattern);
        if (match) resolve(match);
      });
    }
    child.on("exit", (code) => reject(new Error(`${command} exited with ${code}:\n${output}`)));
  });
  return { child, ready };
}

// Stops it with the processes it started.
async function stop({ child }) {
  if (child.exitCode !== null) return;
  const exited = new Promise((resolve) => child.on("exit", resolve));
  process.kill(-child.pid, "SIGTERM");
  await exited;
}

async function startWorker() {
  const wrangler = join(here, "node_modules/.bin/wrangler");
  worker = start(wrangler, ["dev", "--port", "0", "--persist-to", tmp], /Ready on (http:\S+)/);
  workerURL = (await worker.ready)[1];
}

async function get(url, init) {
  const response = await fetch(url, init);
  if (response.status >= 500) throw new Error(await response.text());
  return response;
}

const net = async (path, query) =>
  (await get(`http://127.0.0.1:9913/${path}?${new URLSearchParams(query)}`)).json();
const node = (name, operation, q = "", init = undefined) =>
  get(`${workerURL}/${name}/${operation}?${new URLSearchParams(typeof q === "string" ? { q } : q)}`, init);
const json = async (...args) => (await node(...args)).json();

async function eventually(what, check, ms = 20_000) {
  const end = Date.now() + ms;
  for (;;) {
    const value = await check();
    if (value) return value;
    assert.ok(Date.now() < end, `timed out: ${what}`);
    await sleep(200);
  }
}

async function joinTailnet(name, options) {
  await json(name, "start", JSON.stringify({ hostname: name, ...options }));
  return json(name, "ready");
}

before(async () => {
  copyFileSync(join(here, "../src/index.js"), join(here, "build/src/index.js"));
  const bin = join(tmp, "testnet");
  execFileSync("go", ["build", "-o", bin, "."], { cwd: join(here, "testnet"), stdio: "inherit" });
  testnet = start(bin, [], /testnet is up/);
  await testnet.ready;
  await startWorker();
});

after(async () => {
  await Promise.all([worker, testnet].filter(Boolean).map(stop));
  rmSync(tmp, { recursive: true });
});

test("joins with an auth key", async () => {
  const status = await joinTailnet("alice", { authKey: "tskey-alice", tags: ["tag:do"] });
  assert.equal(status.state, "Running");
  assert.equal(status.name, "alice.test.ts.net");
  const { addr, tags } = await net("node", { name: "alice" });
  assert.equal(status.addrs[0], addr);
  assert.deepEqual(tags, ["tag:do"]);
});

test("offers the auth key only once", async () => {
  const [first, ...rest] = await net("logins", { name: "alice" });
  assert.equal(first.authKey, "tskey-alice");
  assert.ok(rest.length > 0 && rest.every(({ authKey }) => authKey === ""), JSON.stringify(rest));
});

test("fetches from a device", async () => {
  for (const host of ["gopeer", "gopeer.test.ts.net", "GoPeer:80", "100.64.0.1"]) {
    const response = await node("alice", "fetch", `http://${host}/`);
    assert.equal(await response.text(), "hello from gopeer", host);
  }
  const body = "x".repeat(300_000);
  const response = await node("alice", "fetch", "http://gopeer/echo?a=1", {
    method: "PUT",
    headers: { "x-test": "yes" },
    body,
  });
  assert.equal(response.status, 201);
  assert.equal(response.headers.get("x-method"), "PUT");
  assert.equal(response.headers.get("x-host"), "gopeer");
  assert.equal(response.headers.get("x-test"), "yes");
  assert.equal(await response.text(), body);
});

test("says what it can't reach", async () => {
  await assert.rejects(json("alice", "fetch", "http://nobody/"), /no device .* nobody/);
  await assert.rejects(json("alice", "fetch", "http://1.1.1.1/"), /no device .* 1\.1\.1\.1/);
  await assert.rejects(json("alice", "fetch", "https://gopeer/"), /only http/);
  await assert.rejects(json("alice", "fetch", "http://gopeer:81/"), /connection reset/);
});

test("serves HTTP to devices and says who is calling", async () => {
  const { addr } = await net("node", { name: "alice" });
  const { who, host, pathname } = JSON.parse(await net("get", { addr }));
  assert.equal(host, addr);
  assert.equal(pathname, "/");
  assert.equal(who.nodeName, "gopeer.test.ts.net");
  assert.match(who.addr, /^100\.64\.0\.1:\d+$/);
  assert.deepEqual(await json("alice", "whois", "100.64.0.1:1").then(({ nodeName }) => nodeName), who.nodeName);
  assert.equal(await json("alice", "whois", "100.99.0.1:1"), null);
});

test("moves bytes both ways and half-closes", async () => {
  const { addr } = await net("node", { name: "alice" });
  for (const n of [0, 1, 70_000, 4 << 20]) {
    assert.equal(await net("echo", { addr: `${addr}:7`, n }), n);
  }
});

test("keeps its identity when the object restarts", async () => {
  const before = await json("alice", "status");
  await net("logins", { name: "alice" });
  await stop(worker);
  await startWorker();
  assert.deepEqual((await json("alice", "ready")).addrs, before.addrs);
  const logins = await net("logins", { name: "alice" });
  assert.ok(logins.every(({ authKey }) => authKey === ""), JSON.stringify(logins));
});

test("runs several objects in one isolate", async () => {
  await Promise.all(["bob", "carol"].map((name) => joinTailnet(name, { authKey: `tskey-${name}` })));
  const [bob, carol] = await Promise.all([
    json("bob", "echo", { q: "carol:7", n: 1 << 20 }),
    json("carol", "echo", { q: "alice:7", n: 1 << 20 }),
  ]);
  assert.deepEqual([bob, carol], [1 << 20, 1 << 20]);
});

test("serves Workers over RPC", async () => {
  assert.deepEqual(await json("alice", "rpc", "bob:7"), ["Running", "over RPC"]);
});

test("logs in interactively without an auth key", async () => {
  await json("dave", "start", JSON.stringify({ hostname: "dave" }));
  const { state, loginURL } = await eventually("login URL", async () => {
    const status = await json("dave", "status");
    return status.loginURL && status;
  });
  assert.equal(state, "NeedsLogin");
  assert.equal(await net("open", { url: loginURL }), true);
  assert.equal((await json("dave", "ready")).state, "Running");
});

test("mints an auth key with OIDC, and only to log in", async () => {
  await joinTailnet("erin", { oidc: "erin's+jwt", tags: ["tag:do"], preauthorized: true });
  const keys = (await net("logins", { name: "erin" })).map(({ authKey }) => authKey).filter(Boolean);
  assert.equal(keys.length, 1);
  assert.match(keys[0], /^tskey-minted-/);
  assert.deepEqual(await net("minted", { jwt: "erin's+jwt" }), {
    clientID: "client",
    create: { reusable: false, ephemeral: false, preauthorized: true, tags: ["tag:do"] },
  });
});

test("reports why OIDC failed, without the token", async () => {
  for (const [name, reason] of [
    ["refused", /token exchange failed: HTTP 403 subject does not match/],
    ["moved", /token exchange failed: HTTP 302/], // and doesn't follow
  ]) {
    await json(name, "start", JSON.stringify({ hostname: name, oidc: `${name}-jwt`, tags: ["tag:do"] }));
    const { error } = await eventually("an error", async () => {
      const status = await json(name, "status");
      return status.error && status;
    });
    assert.match(error, reason);
    assert.doesNotMatch(error, /jwt/);
  }
});

test("waits for approval without using up more keys", async () => {
  await net("approve", { on: 1 });
  try {
    await json("frank", "start", JSON.stringify({ hostname: "frank", oidc: "frank-jwt", tags: ["tag:do"] }));
    await eventually("approval", async () => (await json("frank", "status")).state === "NeedsMachineAuth");
    await sleep(4000); // time for some retries
  } finally {
    await net("approve", { on: 0 });
  }
  await json("frank", "ready");
  const logins = await net("logins", { name: "frank" });
  assert.ok(logins.length > 2, JSON.stringify(logins));
  assert.equal(logins.filter(({ authKey }) => authKey).length, 1);
});

test("recovers when the relay drops a transfer", async () => {
  const { addr } = await net("node", { name: "alice" });
  const n = 8 << 20;
  const transfer = net("echo", { addr: `${addr}:7`, n });
  await sleep(200);
  await net("outage", { of: "relay", ms: 500 });
  assert.equal(await transfer, n);
  assert.equal(await (await node("alice", "fetch", "http://gopeer/")).text(), "hello from gopeer");
});

test("outlives control", async () => {
  const { addr } = await net("node", { name: "alice" });
  // Long enough for tailscale-rs to give up on it.
  const outage = net("outage", { of: "control", ms: 12_000 });
  await sleep(10_000);
  assert.equal(await net("echo", { addr: `${addr}:7`, n: 70_000 }), 70_000, "during the outage");
  await outage;
  // Control is back once alice hears of a new device.
  await joinTailnet("heidi", { authKey: "tskey-heidi" });
  await eventually("news from control", () => node("alice", "fetch", "http://heidi/").catch(() => null), 50_000);
  await eventually("alice to be back", () => net("echo", { addr: `${addr}:7`, n: 1000 }).catch(() => null));
});

test("logs in again when control has forgotten the device", async () => {
  await net("logins", { name: "erin" });
  await net("forget", { name: "erin" });
  await net("outage", { of: "control", ms: 0 });
  await eventually("a new key", async () => {
    return (await net("logins", { name: "erin" }))?.some(({ authKey }) => authKey.startsWith("tskey-minted-"));
  }, 50_000);
  assert.equal((await json("erin", "ready")).state, "Running");
});

test("rejects options that make no sense", async () => {
  await assert.rejects(json("grace", "start", '{"clientID":"c"}'), /clientID needs idToken/);
  await assert.rejects(json("grace", "start", '{"oidc":"jwt"}'), /at least one tag/);
  await assert.rejects(json("grace", "start", '{"controlURL":"nonsense"}'), /controlURL/);
  await assert.rejects(json("grace", "start", '{"exitNode":true}'), /not supported/);
  await assert.rejects(json("grace", "start", '{"advertiseRoutes":["10.0.0.0/8"]}'), /not supported/);
});
