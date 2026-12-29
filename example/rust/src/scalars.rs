//! A scalar of our own. Serde reads and writes its values, so its attributes
//! can check and convert them. With `toasty::Embed` it could also be the type of
//! a model's field, like `EmailAddress` in `models`.

use std::fmt;

/// A lowercase name for URLs.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, rumble::Scalar)]
#[serde(try_from = "String", into = "String")]
pub struct Slug(String);

impl TryFrom<String> for Slug {
    /// Clients get to read this.
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let slug = text.trim().to_lowercase().replace(' ', "-");
        if slug.is_empty() { Err("a slug can't be empty") } else { Ok(Self(slug)) }
    }
}

impl From<Slug> for String {
    fn from(slug: Slug) -> Self {
        slug.0
    }
}

impl fmt::Display for Slug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
