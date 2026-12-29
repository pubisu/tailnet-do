import { bindings, defineConfig, exports } from "cf/config";

export default defineConfig({
  worker: {
    name: "tailnet-serve",
    entrypoint: "src/index.js",
    compatibilityDate: "2026-10-01",
    compatibilityFlags: ["new_module_registry"], // for the engine
    env: {
      NODE: bindings.durableObject({ worker: "tailnet-serve", exportName: "Node" }),
    },
    exports: {
      Node: exports.durableObject({ storage: "sqlite" }),
    },
    limits: { cpuMs: 300000 },
    observability: { enabled: true },
  },
});
