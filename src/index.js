// All of tailnet-do is in rust/ but this: a Durable Object has to extend
// DurableObject, which a class from Rust can't.
import { DurableObject } from "cloudflare:workers";
import * as engine from "./engine/index_bg.js";

export const { Tailnet } = engine;

export class TailnetObject extends DurableObject {}

const { alarm, onTailnet, tailnet, tailnetConnect, tailnetFetch, tailnetOptions, tailnetStatus } = engine;
Object.assign(TailnetObject.prototype, {
  alarm, onTailnet, tailnet, tailnetConnect, tailnetFetch, tailnetOptions, tailnetStatus,
});
