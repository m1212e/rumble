//! With feature `ui`: gzips the docs UIs (GraphiQL, the Scalar API reference)
//! from the npm packages of the repository (pinned in its package.json, so
//! `bun install` first) into OUT_DIR, where `ui.rs` compiles them in. The
//! files to take are listed in `ui-assets.json`, which the TS package reads
//! too (`tsdown.config.ts` copies them, `lib/ts/wasm.ts` serves them).
use std::{fs, io::Write, path::PathBuf};

use flate2::{Compression, write::GzEncoder};

fn main() {
    println!("cargo::rerun-if-changed=ui-assets.json");

    if std::env::var_os("CARGO_FEATURE_UI").is_none() {
        return;
    }

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let node_modules = manifest.join("../../../node_modules");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let list: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&fs::read(manifest.join("ui-assets.json")).unwrap()).unwrap();

    for (name, path) in list {
        let source = node_modules.join(path.as_str().unwrap());
        println!("cargo::rerun-if-changed={}", source.display());

        let bytes = fs::read(&source).unwrap_or_else(|_| {
            panic!(
                "feature `ui` embeds {} from the npm packages: run `bun install` in the repository root \
                 (or turn off the feature with default-features = false)",
                source.display()
            )
        });

        let mut gz = GzEncoder::new(Vec::new(), Compression::best());
        gz.write_all(&bytes).unwrap();
        fs::write(out.join(format!("{name}.gz")), gz.finish().unwrap()).unwrap();
    }
}
