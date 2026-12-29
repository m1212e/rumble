// On Cloudflare Workers, .wasm imports are compiled modules.
declare module "*.wasm" {
  const module: WebAssembly.Module;
  export default module;
}
