// Runs the test tailnet (testnet/main.go) and Workers that join it.
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../", import.meta.url));
const MODULES = {
  "test/e2e/worker.js": "esm",
  "src/index.js": "esm",
  "src/federation.js": "esm",
  "src/wasm_exec.js": "esm",
  "src/tailnet.wasm": "wasm",
};

/** Starts a tailnet for the calling test file. */
export async function startTestnet(...flags) {
  const child = spawn(join(root, "test/e2e/.testnet"), flags, {
    stdio: ["pipe", "pipe", "ignore"],
    env: { ...process.env, NO_PROXY: "*", no_proxy: "*", TS_NO_LOGS_NO_SUPPORT: "1" },
  });
  after(() => child.stdin.end());
  const [line] = await once(child.stdout, "data");
  const { url, ca, authKey } = JSON.parse(line);

  // Miniflare reads this once, when it is loaded.
  process.env.NODE_EXTRA_CA_CERTS = ca;
  const { Miniflare } = await import("miniflare");
  const modules = {};
  for (const [path, type] of Object.entries(MODULES)) {
    modules[path] = { type, contents: await readFile(join(root, path)) };
  }

  /** Calls the test server: testnet.call("nodes", { hostname }). */
  const call = async (path, params = {}, body) => {
    const response = await fetch(`${url}/test/${path}?${new URLSearchParams(params)}`, { method: "POST", body });
    const reply = await response.text();
    return reply && JSON.parse(reply);
  };

  let count = 0;

  /**
   * Starts a Worker whose devices are called `hostname` plus the name of their
   * object. It logs in with a reusable key unless `env` says otherwise.
   */
  const startWorker = async (t, { env = {}, compatibilityFlags = [], mayCrash = false } = {}) => {
    const hostname = `node${count++}`;
    const state = await mkdtemp(join(tmpdir(), "tailnet-do-"));
    const vars = { TS_HOSTNAME: hostname, TS_CONTROL_URL: url, TS_AUTHKEY: authKey, ...env };
    let log = "";
    const start = () =>
      new Miniflare({
        resourcePersistencePath: state,
        handleStructuredLogs: ({ message }) => (log += `${message}\n`),
        workers: [
          {
            config: {
              name: "test",
              compatibilityDate: "2026-10-01",
              compatibilityFlags,
              manifest: { mainModule: "test/e2e/worker.js", modules },
              env: {
                ...Object.fromEntries(Object.entries(vars).map(([k, value]) => [k, { type: "text", value }])),
                NODE: { type: "durable-object", worker: "test", exportName: "Node" },
              },
              exports: { Node: { type: "durable-object", storage: "sqlite" } },
            },
          },
        ],
      });
    let mf = start();
    t.after(async () => {
      await mf.dispose();
      await rm(state, { recursive: true, force: true });
      if (!mayCrash && /^(panic|fatal error):/m.test(log)) {
        throw new Error(`the engine crashed:\n${log.slice(log.search(/^(panic|fatal error):/m)).slice(0, 2000)}`);
      }
    });

    const device = (object) => ({
      hostname: hostname + object,
      /** Calls a method of the Durable Object in worker.js. */
      async call(method, ...args) {
        const response = await mf.dispatchFetch("http://test/", {
          method: "POST",
          body: JSON.stringify({ object, method, args }),
          signal: AbortSignal.timeout(60_000),
        });
        const { result, error } = await response.json();
        if (error) {
          throw new Error(error);
        }
        return result;
      },
      /** Waits until status() passes `test`, by default until it is Running. */
      async until(test = (s) => s.state === "Running", ms = 30_000) {
        for (const end = Date.now() + ms; ; await sleep(100)) {
          const status = await this.call("status");
          if (test(status)) {
            return status;
          }
          if (Date.now() > end) {
            throw new Error(`still ${JSON.stringify(status)}\n${log.slice(-3000)}`);
          }
        }
      },
    });
    return {
      ...device(""),
      device,
      /** Stops the Worker and starts it again with the same storage. */
      async restart() {
        await mf.dispose();
        mf = start();
      },
    };
  };
  return { call, startWorker };
}
