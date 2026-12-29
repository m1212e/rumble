//! With feature `ui`: puts the gzipped docs UIs (GraphiQL, the Scalar API
//! reference) into OUT_DIR, where `ui.rs` compiles them in. The published crate
//! brings them along in `ui-assets/`; in the repository they come from its npm
//! packages. `scripts/ui-assets.ts` packs `ui-assets/` before publishing, from
//! the same list, `ui-assets.json`.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use flate2::{Compression, write::GzEncoder};

fn main() {
    println!("cargo::rerun-if-changed=ui-assets.json");
    println!("cargo::rerun-if-changed=ui-assets");

    if std::env::var_os("CARGO_FEATURE_UI").is_none() {
        return;
    }

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let list: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&fs::read(manifest.join("ui-assets.json")).unwrap()).unwrap();

    for (name, path) in list {
        let file = format!("{name}.gz");
        let gzipped = fs::read(manifest.join("ui-assets").join(&file))
            .unwrap_or_else(|_| gzip(&manifest.join("../../../node_modules").join(path.as_str().unwrap())));

        fs::write(out.join(file), gzipped).unwrap();
    }
}

/// A file of the repository's npm packages, gzipped.
fn gzip(source: &PathBuf) -> Vec<u8> {
    println!("cargo::rerun-if-changed={}", source.display());

    let bytes = fs::read(source).unwrap_or_else(|_| {
        panic!(
            "feature `ui` embeds {}: run `bun install` in the repository root \
             (or turn off the feature with default-features = false)",
            source.display()
        )
    });

    let mut gz = GzEncoder::new(Vec::new(), Compression::best());
    gz.write_all(&bytes).unwrap();
    gz.finish().unwrap()
}
