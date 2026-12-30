//! The files of GraphiQL and the API reference, compiled in (feature `ui`).

use crate::engine::ui::Assets;

#[cfg(not(feature = "ui"))]
pub(crate) fn assets() -> Option<Assets> {
    None
}

#[cfg(feature = "ui")]
pub(crate) fn assets() -> Option<Assets> {
    Some(std::sync::Arc::new(|name: String| {
        let file = file(&name).map(<[u8]>::to_vec);
        Box::pin(async move { file })
    }))
}

/// A file by name, gzipped by `build.rs`.
#[cfg(feature = "ui")]
fn file(name: &str) -> Option<&'static [u8]> {
    macro_rules! embedded {
        ($name:literal) => {
            include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".gz"))
        };
    }

    Some(match name {
        "graphiql.js" => embedded!("graphiql.js"),
        "graphiql.css" => embedded!("graphiql.css"),
        "react.js" => embedded!("react.js"),
        "react-dom.js" => embedded!("react-dom.js"),
        "scalar.js" => embedded!("scalar.js"),
        _ => return None,
    })
}

#[cfg(all(test, feature = "ui"))]
mod tests {
    use super::*;

    #[test]
    fn every_file_is_compiled_in() {
        for name in crate::engine::ui::FILES {
            assert!(file(name).is_some_and(|f| f.starts_with(&[0x1f, 0x8b])), "{name}");
        }

        assert!(file("../Cargo.toml").is_none());
    }
}
