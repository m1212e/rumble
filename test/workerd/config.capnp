using Workerd = import "/workerd/workerd.capnp";

const config :Workerd.Config = (
  services = [
    (name = "main", worker = .worker),
    (name = "internet", network = (allow = ["public", "private", "local"])),
  ],
  sockets = [(name = "http", address = "127.0.0.1:8787", http = (), service = "main")],
);

const worker :Workerd.Worker = (
  modules = [
    # the bundle keeps the engine's import of ../wasm/web/..., so it sits one folder down
    (name = "src/worker.js", esModule = embed "out/worker.js"),
    (name = "wasm/web/rumble_wasm_bg.wasm", wasm = embed "../../lib/wasm/web/rumble_wasm_bg.wasm"),
  ],
  bindings = [(name = "DATABASE_URL", fromEnvironment = "DATABASE_URL")],
  compatibilityDate = "2026-09-01",
);
