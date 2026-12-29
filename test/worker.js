// Drives the library for tailnet.test.js: http://localhost/<object>/<operation>
import { TailnetObject } from "./build/src/index.js"; // with the test build of the engine

// Gives the control server a name, since the real one has one. workerd looks up
// names for sockets with DNS over HTTPS.
const CONTROL = "control.test";
const realFetch = globalThis.fetch;
globalThis.fetch = async (input, init) => {
  const request = new Request(input, init);
  const url = new URL(request.url);
  if (url.hostname === CONTROL) {
    url.hostname = "127.0.0.1";
    return realFetch(new Request(url, request));
  }
  if (url.pathname !== "/dns-query") {
    return realFetch(request);
  }
  const name = url.searchParams.get("name");
  const isA = url.searchParams.get("type") === "A";
  return Response.json({
    Status: 0,
    Question: [{ name, type: isA ? 1 : 28 }],
    Answer: isA && name === CONTROL ? [{ name, type: 1, TTL: 60, data: "127.0.0.1" }] : [],
  });
};

export class Node extends TailnetObject {
  tailnetOptions() {
    const { oidc, ...options } = this.ctx.storage.kv.get("options");
    if (oidc) {
      Object.assign(options, { clientID: "client", idToken: { getToken: async () => oidc } });
    }
    return { controlURL: `http://${CONTROL}:9911`, ...options };
  }

  async onTailnet(tailnet) {
    tailnet.serve(80, async (request, who) => {
      const { host, pathname } = new URL(request.url);
      return Response.json({ who, host, pathname });
    });
    tailnet.listen(7, (socket) => socket.readable.pipeTo(socket.writable));
  }

  async fetch(request) {
    const { pathname, searchParams } = new URL(request.url);
    const [, , operation] = pathname.split("/");
    const input = searchParams.get("q");
    switch (operation) {
      case "start":
        this.ctx.storage.kv.put("options", JSON.parse(input));
        return Response.json(await this.tailnetStatus());
      case "ready": {
        const tailnet = await this.tailnet();
        return Response.json(await tailnet.ready());
      }
      case "status":
        return Response.json(await this.tailnetStatus());
      case "whois":
        return Response.json(await (await this.tailnet()).whois(input));
      case "fetch":
        return this.tailnetFetch(input, {
          method: request.method,
          headers: request.headers,
          body: request.body ? await request.arrayBuffer() : undefined,
        });
      case "echo": {
        // Send some bytes through a raw connection and count what comes back.
        const { readable, writable } = await this.tailnetConnect(input);
        const size = Number(searchParams.get("n"));
        const sent = new Blob([new Uint8Array(size)]).stream().pipeTo(writable);
        const received = (await new Response(readable).arrayBuffer()).byteLength;
        await sent;
        return Response.json(received);
      }
    }
    return new Response("not found", { status: 404 });
  }
}

export default {
  async fetch(request, env) {
    const { pathname, searchParams } = new URL(request.url);
    const [, name, operation] = pathname.split("/");
    const object = env.NODE.getByName(name);
    try {
      if (operation === "rpc") {
        // The methods for Workers without a node of their own.
        const { readable, writable } = await object.tailnetConnect(searchParams.get("q"));
        const writer = writable.getWriter();
        await writer.write(new TextEncoder().encode("over RPC"));
        await writer.close();
        const { state } = await object.tailnetStatus();
        return Response.json([state, await new Response(readable).text()]);
      }
      return await object.fetch(request);
    } catch (e) {
      return new Response(e.message, { status: 500 });
    }
  },
};
