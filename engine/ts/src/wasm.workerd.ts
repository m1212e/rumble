// Cloudflare Workers (workerd): .wasm files import as compiled modules.
import { initSync } from "../wasm/web/rumble_wasm.js";
import module from "../wasm/web/rumble_wasm_bg.wasm";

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
