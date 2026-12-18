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
  packChanges,
  Session,
  scalarAddressInput,
  scalarEmailAddress,
  scalarPersonName,
  scalarPhoneNumber,
} from "../wasm/web/rumble_wasm.js";
