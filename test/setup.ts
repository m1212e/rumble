import { setDefaultTimeout } from "bun:test";

// The first test of a file compiles the wasm engine, which can take longer than
// Bun's 5 seconds on a busy machine.
setDefaultTimeout(20_000);
