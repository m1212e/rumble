// Cloudflare Workers (workerd): .wasm files import as compiled modules.
import { initSync } from "../wasm/rumble_wasm.js";
import module from "../wasm/rumble_wasm_bg.wasm";

// no `provideUiAssets`: there are no package files at the edge, so the API docs
// pages are not served
initSync({ module });

export {
  and,
  createBuilder,
  Engine,
  type EngineBuilder,
  type FieldPath,
  Filter,
  GrantAnswer,
  Listener,
  not,
  or,
  Session,
  scalarAddressInput,
  scalarEmailAddress,
  scalarPersonName,
  scalarPhoneNumber,
  type Transaction,
} from "../wasm/rumble_wasm.js";
