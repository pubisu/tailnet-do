// tailnet-do: put a Durable Object on a Tailscale tailnet.
//
// The Go engine (Tailscale's userspace client compiled to wasm) is loaded once
// per isolate and can host several nodes, one per Durable Object instance.

import { DurableObject } from "cloudflare:workers";
import { connect as cfConnect } from "cloudflare:sockets";

import "./wasm_exec.js";
import engineWasm from "./tailnet.wasm";
import { authKeyMinter } from "./federation.js";

const DEFAULT_DOH = "https://cloudflare-dns.com/dns-query";
const KEEPALIVE_MS = 20_000;

// ---- engine (one per isolate) ------------------------------------------

let enginePromise = null;
let nodes = new WeakMap(); // DurableObjectState -> Promise<Tailnet>
const logSinks = new Map(); // Durable Object ID -> onLog

function loadEngine(options = {}) {
  if (enginePromise) {
    return enginePromise;
  }
  enginePromise = (async () => {
    const go = new Go();
    // Go's stdout/stderr: forward to console. Engine logs use host.log instead.
    const decoder = new TextDecoder();
    let partial = "";
    globalThis.fs.writeSync = (fd, buf) => {
      partial += decoder.decode(buf);
      const nl = partial.lastIndexOf("\n");
      if (nl !== -1) {
        for (const line of partial.slice(0, nl).split("\n")) emitLog(line);
        partial = partial.slice(nl + 1);
      }
      return buf.length;
    };
    const instance = await WebAssembly.instantiate(engineWasm, go.importObject);
    // The engine never ends by itself. If it does, it has crashed, and its nodes
    // are gone too: forget them all, so that the next use starts fresh ones.
    const crashed = (e) => {
      enginePromise = null;
      nodes = new WeakMap();
      emitLog(`tailnet engine crashed: ${e ?? "see the log above"}`);
    };
    go.run(instance).then(() => crashed(), crashed);
    const api = globalThis.__tailnet;
    if (!api) throw new Error("tailnet engine failed to start");
    const doh = options.dohURL ?? DEFAULT_DOH;
    api.init({
      log: emitLog,
      dialTCP: hostDialTCP,
      dnsQuery: (q) => dohQuery(doh, q),
    });
    return api;
  })();
  enginePromise.catch(() => {
    enginePromise = null;
  });
  return enginePromise;
}

function emitLog(line) {
  if (logSinks.size === 0) {
    console.log(line);
    return;
  }
  for (const sink of logSinks.values()) {
    try {
      sink(line);
    } catch (e) {
      console.error("tailnet: onLog failed:", e);
    }
  }
}

async function hostDialTCP(hostname, port) {
  const sock = cfConnect({ hostname, port }, { allowHalfOpen: true });
  await sock.opened;
  return streamsToSock(sock.readable, sock.writable, () => sock.close());
}

async function dohQuery(url, q) {
  const r = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/dns-message", accept: "application/dns-message" },
    body: q,
    signal: AbortSignal.timeout(5_000),
  });
  if (!r.ok) throw new Error(`DoH ${r.status}`);
  return new Uint8Array(await r.arrayBuffer());
}

// ---- socket adapters ------------------------------------------------------

// JS streams -> engine sock object.
function streamsToSock(readable, writable, close) {
  const reader = readable.getReader();
  const writer = writable.getWriter();
  return {
    async read() {
      const { value, done } = await reader.read();
      return done ? null : value;
    },
    write: (bytes) => writer.write(bytes),
    closeWrite: () => writer.close().catch(() => { }),
    close: () => {
      try {
        close();
      } catch { }
    },
  };
}

// Engine sock object -> Socket shaped like cloudflare:sockets. As there, the
// socket closes when the peer hangs up, unless allowHalfOpen keeps the writable
// side open until it is closed as well.
function sockToSocket(sock, allowHalfOpen) {
  let resolveClosed;
  const closed = new Promise((r) => (resolveClosed = r));
  let done = false;
  let readEnded = false;
  let writeEnded = false;
  const finish = () => {
    if (!done) {
      done = true;
      sock.close();
      resolveClosed();
    }
  };
  const readable = new ReadableStream({
    async pull(controller) {
      try {
        let chunk;
        do {
          chunk = done ? null : await sock.read();
        } while (chunk?.byteLength === 0);
        if (chunk) {
          controller.enqueue(chunk);
          return;
        }
        controller.close();
        readEnded = true;
        if (writeEnded || !allowHalfOpen) {
          finish();
        }
      } catch (e) {
        controller.error(e);
        finish();
      }
    },
    cancel: finish,
  });
  const writable = new WritableStream({
    async write(chunk) {
      if (done) {
        throw new Error("the socket is closed");
      }
      try {
        await sock.write(chunk instanceof Uint8Array ? chunk : new Uint8Array(chunk));
      } catch (e) {
        finish();
        throw e;
      }
    },
    close: () => {
      writeEnded = true;
      if (readEnded) {
        finish();
      } else if (!done) {
        sock.closeWrite();
      }
    },
    abort: finish,
  });
  return {
    readable,
    writable,
    opened: Promise.resolve({ remoteAddress: sock.remoteAddress, localAddress: sock.localAddress }),
    closed,
    close: async () => finish(),
  };
}

async function requestToEngine(request) {
  const body = request.body ? new Uint8Array(await request.arrayBuffer()) : null;
  return {
    method: request.method,
    url: request.url,
    headers: [...request.headers],
    body,
    redirect: request.redirect,
  };
}

// ---- Tailnet ------------------------------------------------------------

export class Tailnet {
  /**
   * Join the tailnet from a Durable Object. Repeated calls with the same ctx
   * return the same node.
   *
   * options:
   *   authKey         Tailscale auth key. Omit to use interactive login
   *                   (the URL shows up in status().loginURL).
   *   clientID        Client ID of a Tailscale federated identity. With idToken
   *                   and tags, logs in without an auth key. Unused if authKey
   *                   is set.
   *   idToken         Where to get OIDC tokens for clientID: a Cloudflare
   *                   oidc_tokens binding, or any object with getToken().
   *   preauthorized   With clientID, skip device approval (default false).
   *   hostname        Device name on the tailnet.
   *   controlURL      Control server (Headscale etc.). Defaults to Tailscale.
   *   ephemeral       Remove the device when it goes offline.
   *   tags            ACL tags to advertise, e.g. ["tag:do"].
   *   exitNode        Advertise as an exit node.
   *   advertiseRoutes Extra subnet routes to advertise.
   *   dohURL          DoH upstream for exit-node DNS. Shared by all nodes in the
   *                   isolate: the first one to start sets it.
   *   keepAlive       Keep the object in memory with an alarm (default true).
   *                   Your alarm() must call tailnet.alarm() if you set your own.
   *   statePrefix     Storage key prefix for Tailscale state (default "tailnet:").
   *   onLog(line)     Receive engine logs, instead of the console. They are about
   *                   every node in the isolate.
   */
  static start(ctx, options = {}) {
    let p = nodes.get(ctx);
    if (!p) {
      p = Tailnet.#create(ctx, options);
      nodes.set(ctx, p);
      p.catch(() => {
        if (nodes.get(ctx) === p) {
          nodes.delete(ctx);
        }
      });
    }
    return p;
  }

  static async #create(ctx, options) {
    const getAuthKey = options.authKey ? null : authKeyMinter(options);
    const api = await loadEngine(options);
    if (options.onLog) {
      logSinks.set(ctx.id.toString(), options.onLog);
    }
    const kv = ctx.storage.kv;
    const prefix = options.statePrefix ?? "tailnet:";
    const t = new Tailnet(ctx, options);
    t.#node = api.newNode({
      authKey: options.authKey ?? "",
      getAuthKey,
      hostname: options.hostname ?? "",
      controlURL: options.controlURL ?? "",
      ephemeral: !!options.ephemeral,
      exitNode: !!options.exitNode,
      advertiseRoutes: options.advertiseRoutes ?? [],
      tags: options.tags ?? [],
      getState: (k) => kv.get(prefix + k) ?? null,
      setState: (k, v) => kv.put(prefix + k, v),
      onStatus: (s) => {
        Object.assign(t.#status, s);
        if (s.state === "Running") {
          delete t.#status.loginURL;
          delete t.#status.error;
        }
        for (const fn of t.#statusListeners) {
          fn(t.status());
        }
      },
    });
    await t.#node.started;
    if (t.#keepAlive) {
      await t.alarm();
    }
    return t;
  }

  #ctx;
  #node;
  #status = {};
  #statusListeners = new Set();
  #keepAlive;

  constructor(ctx, options) {
    this.#ctx = ctx;
    this.#keepAlive = options.keepAlive ?? true;
  }

  /** Current state: { state, name, addrs, peers, loginURL? }. */
  status() {
    return { ...this.#status, ...this.#node.status() };
  }

  /** Resolves once the node is Running (or rejects after timeoutMs). */
  ready(timeoutMs = 30_000) {
    if (this.status().state === "Running") {
      return Promise.resolve(this.status());
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#statusListeners.delete(check);
        reject(new Error(`tailnet not running: ${JSON.stringify(this.status())}`));
      }, timeoutMs);
      const check = (s) => {
        if (s.state === "Running") {
          clearTimeout(timer);
          this.#statusListeners.delete(check);
          resolve(s);
        }
      };
      this.#statusListeners.add(check);
    });
  }

  /**
   * Open a TCP connection to a tailnet host ("host:port", MagicDNS names work).
   * With allowHalfOpen, you can still write after the peer has hung up its side.
   */
  async connect(address, { allowHalfOpen = false } = {}) {
    let addr = address;
    if (typeof address !== "string") {
      const { hostname, port } = address;
      addr = hostname.includes(":") && !hostname.startsWith("[") ? `[${hostname}]:${port}` : `${hostname}:${port}`;
    }
    return sockToSocket(await this.#node.dial(addr), allowHalfOpen);
  }

  /** fetch() over the tailnet. Bodies are buffered. */
  async fetch(input, init) {
    const request = new Request(input, init);
    const res = await this.#node.fetch(await requestToEngine(request));
    return new Response(res.body.byteLength ? res.body : null, {
      status: res.status,
      headers: res.headers,
    });
  }

  /**
   * Accept raw TCP connections on a tailnet port: onSocket(socket, whois). The
   * socket stays open until both sides are closed, so close yours when done.
   */
  listen(port, onSocket) {
    this.#node.listen(port, (sock, who) => {
      return onSocket(sockToSocket(sock, true), who)
    });
    return {
      close: () => this.#node.unlisten(port),
    };
  }

  /**
   * Serve HTTP on a tailnet port. handler(request, whois) returns a Response.
   * whois is { loginName, displayName, nodeName, tags, addr } for the caller.
   */
  serve(port, handler) {
    this.#node.serveHTTP(port, async (req, who) => {
      const request = new Request(req.url, {
        method: req.method,
        headers: req.headers,
        body: req.body ?? null,
      });
      const res = await handler(request, who);
      return {
        status: res.status,
        headers: [...res.headers],
        body: res.body ? new Uint8Array(await res.arrayBuffer()) : null,
      };
    });
    return {
      close: () => this.#node.unlisten(port)
    };
  }

  /** Identity of a tailnet peer by "ip:port", or null. */
  whois(addr) {
    return this.#node.whois(addr);
  }

  async logout() {
    await this.#node.logout();
  }

  /** Call from your Durable Object's alarm() if you define one. */
  async alarm() {
    if (this.#keepAlive) {
      await this.#ctx.storage.setAlarm(Date.now() + KEEPALIVE_MS);
    }
  }
}

// ---- TailnetObject ----------------------------------------------------------

/**
 * A Durable Object base class that joins the tailnet on first use, keeps
 * itself alive, and exposes RPC methods so plain Workers can use it:
 *
 *   const sock = await env.TAILNET.getByName("main").tailnetConnect("db:5432");
 *   const res  = await env.TAILNET.getByName("main").tailnetFetch(request);
 *
 * Override tailnetOptions() to configure, and onTailnet(tailnet) to serve.
 */
export class TailnetObject extends DurableObject {
  /** Options for Tailnet.start(). Defaults read TS_* vars from env. */
  tailnetOptions() {
    const env = this.env ?? {};
    return {
      authKey: env.TS_AUTHKEY,
      clientID: env.TS_CLIENT_ID,
      controlURL: env.TS_CONTROL_URL,
      hostname: env.TS_HOSTNAME,
      idToken: env.TS_OIDC,
      tags: env.TS_TAGS?.split(/[\s,]+/).filter(Boolean),
    };
  }

  /** Called once after the node is created. Set up serve()/listen() here. */
  async onTailnet(tailnet) {}

  async tailnet() {
    // The node is also gone after the engine has crashed.
    if (!this.__tailnetPromise || !nodes.has(this.ctx)) {
      const p = Tailnet.start(this.ctx, this.tailnetOptions()).then(async (t) => {
        await this.onTailnet(t);
        return t;
      });
      this.__tailnetPromise = p;
      p.catch(() => {
        if (this.__tailnetPromise === p) {
          this.__tailnetPromise = null;
        }
      });
    }
    return this.__tailnetPromise;
  }

  async alarm() {
    try {
      const t = await this.tailnet();
      await t.alarm();
    } catch (e) {
      // Don't throw: Cloudflare drops an alarm that keeps failing, and then
      // nothing would bring the node back.
      console.error("tailnet: the node didn't start, trying again:", e);
      await this.ctx.storage.setAlarm(Date.now() + KEEPALIVE_MS);
    }
  }

  /** RPC: node status. */
  async tailnetStatus() {
    return (await this.tailnet()).status();
  }

  /** RPC: open a TCP connection into the tailnet; returns { readable, writable }. */
  async tailnetConnect(address) {
    const t = await this.tailnet();
    await t.ready();
    const s = await t.connect(address);
    return {
      readable: s.readable,
      writable: s.writable,
    };
  }

  /** RPC: fetch() over the tailnet. */
  async tailnetFetch(input, init) {
    const t = await this.tailnet();
    await t.ready();
    return t.fetch(input, init);
  }
}
