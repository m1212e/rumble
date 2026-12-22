// Vercel Edge Functions: `?module` imports a .wasm file as a compiled module.
import { initSync } from "../wasm/rumble_wasm.js";
import module from "../wasm/rumble_wasm_bg.wasm?module";

initSync({ module });

export {
  createBuilder,
  Engine,
  type EngineBuilder,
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
  type Transaction,
} from "../wasm/rumble_wasm.js";

/** No package files at the edge: the API docs pages are not served. */
export const readUiAsset:
  | ((name: string) => Promise<Uint8Array | undefined>)
  | undefined = undefined;
