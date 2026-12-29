// Everything a node does once it is on the tailnet.
import assert from "node:assert/strict";
import { createServer } from "node:net";
import { describe, test } from "node:test";
import { startTestnet } from "./testnet.js";

const { call, startWorker } = await startTestnet();

/** Has the peer connect to a node, send `data` and hang up. */
const dial = async (node, port, data = "", params = {}) => {
  const { addrs } = await node.until();
  return call("dial", { addr: `${addrs[0]}:${port}`, ...params }, data);
};
const post = (body, length = body.length) =>
  `POST / HTTP/1.1\r\nHost: node\r\nConnection: close\r\nContent-Length: ${length}\r\n\r\n${body}`;

describe("requests", { concurrency: 4 }, () => {
  test("fetch() reaches a peer and follows redirects unless told not to", async (t) => {
    const node = await startWorker(t, { compatibilityFlags: ["fetch_redirect_error"] });
    await node.until();
    assert.deepEqual(await node.call("fetchPeer", "/a"), { status: 200, body: "GET /a" });
    assert.deepEqual(await node.call("fetchPeer", "/redirect"), { status: 200, body: "GET /target" });
    assert.equal((await node.call("fetchPeer", "/redirect", { redirect: "manual" })).status, 302);
    await assert.rejects(node.call("fetchPeer", "/redirect", { redirect: "error" }), /unexpected redirect/);
  });

  test("serve() answers peers and knows who they are", async (t) => {
    const node = await startWorker(t);
    const { data } = await dial(node, 80, post("hello"));
    assert.match(data, /^HTTP\/1.1 200/);
    assert.match(data, /hello from peer\.tail\.test/);
  });

  test("serve() doesn't pass on a request that was cut off", async (t) => {
    const node = await startWorker(t);
    const { data } = await dial(node, 80, post("only a part", 1000));
    assert.match(data, /^HTTP\/1.1 400/);
    assert.deepEqual(await node.call("getUploads"), []);
  });

  test("a closed server refuses connections", async (t) => {
    const node = await startWorker(t);
    assert.match((await dial(node, 81, post(""))).data, /open/);
    await node.call("closeServer");
    assert.match((await dial(node, 81, post(""))).error, /refused/);
  });

  test("a port nobody listens on isn't forwarded to localhost", async (t) => {
    const local = createServer((socket) => socket.end("private")).listen(0, "127.0.0.1");
    t.after(() => local.close());
    const node = await startWorker(t);
    const { data, error } = await dial(node, local.address().port);
    assert.equal(data, undefined);
    assert.match(error, /refused/);
  });
});

describe("sockets", { concurrency: 4 }, () => {
  test("connect() sends and receives, by name and by address", async (t) => {
    const node = await startWorker(t);
    await node.until();
    assert.equal(await node.call("echo", "ping"), "ping");
    const [{ ipv6 }] = await call("nodes", { hostname: "peer" });
    const { received } = await node.call("openSocket", { hostname: ipv6, port: 7000 });
    assert.equal(received, "hello");
  });

  test("a socket closes when the peer hangs up, unless allowHalfOpen is set", async (t) => {
    const node = await startWorker(t);
    await node.until();
    assert.deepEqual(await node.call("openSocket", "peer:7001"), { received: "hello", wrote: false, closed: true });
    assert.deepEqual(await node.call("openSocket", "peer:7002", { allowHalfOpen: true }), {
      received: "hello",
      wrote: true,
      closed: true,
    });
  });

  test("tailnetConnect() works over RPC", async (t) => {
    const node = await startWorker(t);
    await node.until();
    assert.equal(await node.call("rpcConnect", "peer:7003"), "hello");
  });

  test("listen() can answer a peer that has hung up its side", async (t) => {
    const node = await startWorker(t);
    assert.deepEqual(await dial(node, 7, "question"), { data: "question" });
  });

  test("finished connections don't take up memory", async (t) => {
    const node = await startWorker(t);
    await node.until();
    // Now and then a connection fails: netstack, here and in native Tailscale,
    // ignores one that reuses the ports of another from the last minute.
    const { memory: before } = await node.call("churn", 200);
    const { memory: after } = await node.call("churn", 600);
    assert.ok(after - before < 8, `grew from ${before} to ${after} MB`);
  });
});

describe("the engine", { concurrency: 4 }, () => {
  test("survives errors in listen() callbacks and onLog", async (t) => {
    const node = await startWorker(t, { env: { ON_LOG: "1" } });
    await dial(node, 9, "x");
    await node.call("makeOnLogThrow");
    await node.call("fetchPeer", "/a");
    assert.equal((await node.call("status")).state, "Running");
  });

  test("starts again after a crash", async (t) => {
    const node = await startWorker(t, { mayCrash: true });
    await node.until();
    await node.call("crashEngine").catch(() => {});
    await node.until();
    assert.equal((await node.call("fetchPeer", "/a")).status, 200);
  });

  test("runs several nodes at once", async (t) => {
    const worker = await startWorker(t);
    const nodes = ["a", "b", "c"].map(worker.device);
    await Promise.all(nodes.map((node) => node.until()));
    for (let i = 0; i < 5; i++) {
      await Promise.all(
        nodes.flatMap((node) => [
          node.call("fetchPeer", "/a").then((r) => assert.equal(r.status, 200)),
          node.call("echo", `ping ${i}`).then((r) => assert.equal(r, `ping ${i}`)),
          dial(node, 80, post("hello")).then((r) => assert.match(r.data, /hello from peer/)),
        ]),
      );
    }
  });

  test("works with nodejs_compat", async (t) => {
    const node = await startWorker(t, { compatibilityFlags: ["nodejs_compat"] });
    await node.until();
    assert.equal((await node.call("fetchPeer", "/a")).status, 200);
  });
});
