// Writes the engine's address rules (crates/rumble/src/scalars/address_data.json)
// from the library's generated addressData.ts (`bun run generate:address-data`
// in the repository root refreshes that from Google's Address Data Service).
import { addressData } from "../../lib/scalars/addressData";

await Bun.write(
  new URL("../crates/rumble/src/scalars/address_data.json", import.meta.url),
  JSON.stringify(addressData),
);
