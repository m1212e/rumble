// Vercel Edge Functions: `?module` imports a .wasm file as a compiled module.
import { initSync } from "../wasm/web/rumble_wasm.js";
import module from "../wasm/web/rumble_wasm_bg.wasm?module";

initSync({ module });

export {
  Engine,
  EngineBuilder,
  type FieldPath,
  Filter,
  GrantAnswer,
  Listener,
  Session,
} from "../wasm/web/rumble_wasm.js";
