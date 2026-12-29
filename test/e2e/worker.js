// The Worker under test. The tests call its Durable Object through fetch():
// each request names an object, one of its methods and the arguments.
import { TailnetObject } from "../../src/index.js";

let engineMemory;
const { instantiate } = WebAssembly;
WebAssembly.instantiate = async (...args) => {
  const instance = await instantiate(...args);
  engineMemory = instance.exports.mem;
  return instance;
};

const text = (stream) => new Response(stream).text();
const within = (ms, promise) =>
  Promise.race([promise.then(() => true), new Promise((r) => setTimeout(r, ms, false))]);

export class Node extends TailnetObject {
  uploads = [];
  onLogThrows = false;

  tailnetOptions() {
    const { env, ctx } = this;
    const options = { ...super.tailnetOptions(), hostname: `${env.TS_HOSTNAME}${ctx.id.name}` };
    if (env.OIDC) {
      options.idToken = { getToken: async () => crypto.randomUUID() };
    }
    if (env.ON_LOG) {
      options.onLog = () => {
        if (this.onLogThrows) {
          throw new Error("thrown by onLog");
        }
      };
    }
    return options;
  }

  async onTailnet(tailnet) {
    tailnet.serve(80, async (request, who) => {
      const body = await request.text();
      this.uploads.push(body);
      return new Response(`${body} from ${who.nodeName}`);
    });
    this.closable = tailnet.serve(81, () => new Response("open"));
    tailnet.listen(7, (socket) => socket.readable.pipeTo(socket.writable));
    tailnet.listen(9, () => {
      throw new Error("thrown by a listen() callback");
    });
  }

  async status() {
    return (await this.tailnet()).status();
  }
  async logout() {
    await (await this.tailnet()).logout();
  }
  async fetchPeer(path, init) {
    const response = await (await this.tailnet()).fetch(`http://peer${path}`, init);
    return { status: response.status, body: await response.text() };
  }
  // Connects, reads to the end, tries to write, and says if the socket closed.
  async openSocket(address, options) {
    const socket = await (await this.tailnet()).connect(address, options);
    const received = await text(socket.readable);
    const writer = socket.writable.getWriter();
    const wrote = await writer.write(new Uint8Array(1)).then(() => true, () => false);
    await writer.close().catch(() => {});
    return { received, wrote, closed: await within(2000, socket.closed) };
  }
  async echo(message) {
    const socket = await (await this.tailnet()).connect("peer:7");
    const writer = socket.writable.getWriter();
    writer.write(new TextEncoder().encode(message));
    writer.close();
    return text(socket.readable);
  }
  // Makes many short connections. Returns the engine's memory in MB, and how
  // many connections failed.
  async churn(count, ports = 100) {
    const tailnet = await this.tailnet();
    let failed = 0;
    for (let i = 0; i < count; i += 20) {
      const batch = Array.from({ length: 20 }, async (_, j) => {
        const socket = await tailnet.connect(`peer:${7000 + ((i + j) % ports)}`);
        await text(socket.readable);
      });
      failed += (await Promise.allSettled(batch)).filter((r) => r.status === "rejected").length;
    }
    return { memory: engineMemory.buffer.byteLength / 2 ** 20, failed };
  }
  getUploads() {
    return this.uploads;
  }
  makeOnLogThrow() {
    this.onLogThrows = true;
  }
  closeServer() {
    this.closable.close();
  }
  crashEngine() {
    globalThis.__tailnet.newNode(undefined);
  }
}

export default {
  async fetch(request, env) {
    const { object, method, args } = await request.json();
    const stub = env.NODE.getByName(object);
    try {
      if (method === "rpcConnect") {
        const { readable } = await stub.tailnetConnect(...args);
        return Response.json({ result: await text(readable) });
      }
      return Response.json({ result: await stub[method](...args) });
    } catch (e) {
      return Response.json({ error: e.message });
    }
  },
};
