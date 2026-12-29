# tailnet-do

Put a Cloudflare Durable Object on your Tailscale tailnet. The object becomes a normal tailnet device with its own `100.x` address. It can serve HTTP or TCP to your other devices and dial into private machines.

Under the hood this is [tailscale-rs](https://github.com/tailscale/tailscale-rs), Tailscale's Rust library (WireGuard, netstack, DERP), compiled to WebAssembly. It reaches the control plane and DERP relays over the outbound TCP sockets of Workers.

```js
import { TailnetObject } from "tailnet-do";

export class Node extends TailnetObject {
  async onTailnet(tailnet) {
    // Tailnet-only HTTP. `who` says which device is calling.
    tailnet.serve(80, (req, who) => new Response(`hi ${who?.nodeName}`));
  }
}

export default {
  async fetch(req, env) {
    const node = env.NODE.getByName("main");
    // Reach a private machine from a plain Worker, through the DO.
    return node.tailnetFetch("http://homelab:8080/status");
  },
};
```

The Worker needs a compatibility date of 2026-09-02 or later and the compatibility flag `new_module_registry`.

Set `TS_AUTHKEY` (and optionally `TS_HOSTNAME`, `TS_CONTROL_URL`) as secrets. Without an auth key, the node starts an interactive login and puts the URL in `status().loginURL`.

## Install

The package has the engine prebuilt, so you don't need Rust. It is in GitHub's npm registry, which asks for a token even for public packages. Put this in your project's `.npmrc`, with a classic personal access token that has `read:packages` in `GITHUB_TOKEN`:

```ini
@pubisu:registry=https://npm.pkg.github.com
//npm.pkg.github.com/:_authToken=${GITHUB_TOKEN}
```

```sh
npm install tailnet-do@npm:@pubisu/tailnet-do
```

Or install the same file from a [release](https://github.com/pubisu/tailnet-do/releases), without a token:

```sh
npm install tailnet-do@https://github.com/pubisu/tailnet-do/releases/download/v<VERSION>/pubisu-tailnet-do-<VERSION>.tgz
```

The package and the engine in it have an attestation that says which commit and workflow built them. To check a download, or the engine you have installed:

```sh
gh attestation verify pubisu-tailnet-do-<VERSION>.tgz --repo pubisu/tailnet-do
gh attestation verify node_modules/tailnet-do/src/engine/index_bg.wasm --repo pubisu/tailnet-do
```

## Logging in without an auth key

An [OIDC token binding](https://developers.cloudflare.com/workers/configuration/federated-credentials/oidc-tokens/) can replace `TS_AUTHKEY` through Tailscale's [workload identity federation](https://tailscale.com/docs/features/workload-identity-federation), so there is no secret to store or rotate. Under `worker.env` in `cloudflare.config.ts`:

```ts
TS_OIDC: bindings.oidcToken({ audience: "<from Tailscale>", alg: "RS256" }),
TS_CLIENT_ID: bindings.text("<from Tailscale>"),
TS_TAGS: bindings.text("tag:cf-worker"),
```

Or in `wrangler.jsonc`, with Wrangler 4.169 or later:

```jsonc
"oidc_tokens": [{ "binding": "TS_OIDC", "audience": "<from Tailscale>", "alg": "RS256" }],
"vars": { "TS_CLIENT_ID": "<from Tailscale>", "TS_TAGS": "tag:cf-worker" }
```

[`examples/oidc`](examples/oidc) is a complete Worker and walks through the setup on both sides.

The node gets a single-use auth key when it has to log in. Restarts reuse the stored identity and don't need one. If Tailscale refuses the token, the reason is in `status().error` and the node keeps retrying.

An auth key wins if both are set. When you call `Tailnet.start` yourself, pass `clientID`, `idToken: env.TS_OIDC` and `tags`.

## API

Inside a Durable Object, `Tailnet.start(ctx, options)` returns a node. `TailnetObject` wraps it for you.

- `connect("host:port")` opens TCP to a tailnet host. It returns a socket shaped like `cloudflare:sockets`, and MagicDNS names work.
- `fetch(url, init)` is HTTP over the tailnet, without TLS. It doesn't follow redirects.
- `serve(port, (request, who) => Response)` is an HTTP server on the node's tailnet address.
- `listen(port, (socket, who) => {})` accepts raw TCP.
- `whois("ip:port")`, `status()` and `ready()` do what their names say.

The options of `Tailnet.start`:

- `authKey`: a Tailscale auth key.
- `clientID`, `idToken`: log in with OIDC instead. `idToken` is an `oidc_tokens` binding, or any object with `getToken()`. Needs `tags`.
- `preauthorized`: with OIDC, skip device approval.
- `hostname`: the device's name on the tailnet.
- `controlURL`: another control server, such as Headscale.
- `ephemeral`: remove the device when it goes offline.
- `tags`: ACL tags to ask for, such as `["tag:do"]`.
- `keepAlive`: keep the object in memory with an alarm, which is the default. If you have an `alarm()` of your own, call `tailnet.alarm()` in it.
- `statePrefix`: what the storage keys of the node start with, `tailnet:` by default.
- `onLog(line)`: gets the log instead of the console.

`TailnetObject` also exposes `tailnetConnect`, `tailnetFetch` and `tailnetStatus` as RPC methods, so Workers without their own node can use the tailnet through a DO stub.

## Limits

tailscale-rs is young, and so is the Emscripten target for Workers that it is built for. Expect rough edges.

- The node can't be an exit node or subnet router, and can't use those of others: it reaches the devices on the tailnet and nothing behind them.
- `who` and `whois()` name the device and its tags, but not the user.
- Workers have no UDP, so all traffic goes through Tailscale's DERP relays. A connection has at most 32 KB on its way, so over a round trip of 50 ms it gets about 5 Mbit/s.
- The node goes offline when its key expires. Turn off key expiry for the device in the admin console, or give it a tag, which does the same.
- To log a node out, remove the device in the admin console.

### Coming from the Go engine

Up to version 0.1.2 the engine was Tailscale's Go client. An object from that time becomes a new device with a new address, so it needs an auth key that still works, or OIDC. Remove the old device in the admin console.

`exitNode`, `advertiseRoutes`, `dohURL`, `logout()`, `status().peers`, and `loginName` and `displayName` in `who` are gone, and `whois()` returns a promise.

## Layout and building

- `rust/` is the library: the JS API on top of tailscale-rs.
- `src/index.js` declares the one class that Rust can't. `src/engine/` is a build output: the wasm, and the JS that wasm-bindgen generates to load it.
- `vendor/tailscale-rs` is a git submodule pinned to the tested release.
- `patches/` holds our changes to it as `git format-patch` files.
- `test/` runs the library in `workerd` on a tailnet on localhost, with a control server, a relay and a device from Tailscale's Go code.
- `examples/serve/` serves a page on the tailnet.
- `examples/oidc/` does too, and logs in without an auth key.

```sh
git submodule update --init --depth 1
npm run build                      # apply patches, then build src/engine/
cd examples/serve && npm install && npm run dev
```

The build needs [rustup](https://rustup.rs) and Python, and downloads the rest: the compiler in `rust/rust-toolchain.toml`, Cloudflare's `worker-build` and an Emscripten SDK. The first one takes several minutes.

The tests also need Go:

```sh
npm run build:test
(cd test && npm install)
npm test
```

The examples use [`cf`](https://developers.cloudflare.com/cf/), the Cloudflare CLI, with Wrangler as its bundler. It needs Node.js 22.19 or later. The library itself works with `cf` and Wrangler projects alike.

To change tailscale-rs, commit on top of the existing patches and regenerate them:

```sh
git submodule update --force vendor/tailscale-rs
git -C vendor/tailscale-rs am "$PWD"/patches/tailscale-rs/*.patch
# edit and commit in vendor/tailscale-rs; ./scripts/build-engine.sh builds it as it is
./scripts/update-patches.sh
```

To move to a newer tailscale-rs, run `./scripts/bump-tailscale.sh`. It takes a release tag, or picks the latest release, and updates the patches and `rust/Cargo.lock` to match.
