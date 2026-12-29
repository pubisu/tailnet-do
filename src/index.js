// tailnet-do: put a Durable Object on a Tailscale tailnet.
//
// The engine, tailscale-rs compiled to wasm, is loaded once per isolate and can
// host several nodes, one per Durable Object instance.

import { DurableObject } from "cloudflare:workers";

import { Node, setLog } from "./engine/index_bg.js";
import { authKeyMinter } from "./federation.js";

const KEEPALIVE_MS = 20_000;

// ---- engine logs ----------------------------------------------------------

const logSinks = new Set();

setLog((line) => {
  if (logSinks.size === 0) {
    console.log(line);
    return;
  }
  for (const sink of logSinks) sink(line);
});

// ---- socket adapter -------------------------------------------------------

// Engine sock object -> Socket shaped like cloudflare:sockets.
function sockToSocket(sock) {
  let resolveClosed;
  const closed = new Promise((r) => (resolveClosed = r));
  let done = false;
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
        const chunk = await sock.read();
        if (chunk === null) {
          controller.close();
        } else if (chunk.byteLength > 0) {
          controller.enqueue(chunk);
        }
      } catch (e) {
        controller.error(e);
        finish();
      }
    },
    cancel: finish,
  });
  const writable = new WritableStream({
    write: (chunk) => sock.write(chunk instanceof Uint8Array ? chunk : new Uint8Array(chunk)),
    close: () => sock.closeWrite(),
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
  return { method: request.method, url: request.url, headers: [...request.headers], body };
}

// ---- Tailnet ------------------------------------------------------------

const nodes = new WeakMap(); // DurableObjectState -> Promise<Tailnet>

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
   *   keepAlive       Keep the object in memory with an alarm (default true).
   *                   Your alarm() must call tailnet.alarm() if you set your own.
   *   statePrefix     Storage key prefix for Tailscale state (default "tailnet:").
   *   onLog(line)     Receive engine logs.
   */
  static start(ctx, options = {}) {
    let p = nodes.get(ctx);
    if (!p) {
      p = Tailnet.#create(ctx, options);
      nodes.set(ctx, p);
      p.catch(() => nodes.delete(ctx));
    }
    return p;
  }

  static async #create(ctx, options) {
    if (options.exitNode || options.advertiseRoutes?.length) {
      // It was possible once. Don't come up as a node that forwards nothing.
      throw new Error("tailnet: exitNode and advertiseRoutes are not supported anymore");
    }
    const getAuthKey = options.authKey ? null : authKeyMinter(options);
    if (options.onLog) {
      logSinks.add(options.onLog);
    }
    const kv = ctx.storage.kv;
    const prefix = options.statePrefix ?? "tailnet:";
    const t = new Tailnet(ctx, options);
    t.#node = new Node({
      authKey: options.authKey ?? "",
      getAuthKey,
      hostname: options.hostname ?? "",
      controlURL: options.controlURL ?? "",
      ephemeral: !!options.ephemeral,
      tags: options.tags ?? [],
      getState: (k) => kv.get(prefix + k) ?? null,
      setState: (k, v) => kv.put(prefix + k, v),
      onStatus: (s) => {
        Object.assign(t.#status, s);
        for (const fn of t.#statusListeners) {
          fn(t.status());
        }
      },
    });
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

  /** Current state: { state, name, addrs, loginURL?, error? }. */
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

  /** Open a TCP connection to a tailnet host ("host:port", MagicDNS names work). */
  async connect(address) {
    const addr = typeof address === "string" ? address : `${address.hostname}:${address.port}`;
    return sockToSocket(await this.#node.dial(addr));
  }

  /** fetch() over the tailnet, for http:// URLs. Bodies are buffered. */
  async fetch(input, init) {
    const request = new Request(input, init);
    const res = await this.#node.fetch(await requestToEngine(request));
    return new Response(res.body.byteLength ? res.body : null, {
      status: res.status,
      headers: res.headers,
    });
  }

  /** Accept raw TCP connections on a tailnet port: onSocket(socket, whois). */
  listen(port, onSocket) {
    this.#node.listen(port, (sock, who) => {
      return onSocket(sockToSocket(sock), who)
    });
    return {
      close: () => this.#node.unlisten(port),
    };
  }

  /**
   * Serve HTTP on a tailnet port. handler(request, whois) returns a Response.
   * whois is { nodeName, tags, addr } for the caller.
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
  async whois(addr) {
    return this.#node.whois(addr);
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
    if (!this.__tailnetPromise) {
      this.__tailnetPromise = Tailnet.start(this.ctx, this.tailnetOptions()).then(async (t) => {
        await this.onTailnet(t);
        return t;
      });
      this.__tailnetPromise.catch(() => (this.__tailnetPromise = null));
    }
    return this.__tailnetPromise;
  }

  async alarm() {
    const t = await this.tailnet();
    await t.alarm();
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
