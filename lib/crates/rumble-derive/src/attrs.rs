//! What stands above types, fields and variants: `#[rumble(...)]` and doc
//! comments.

use syn::meta::ParseNestedMeta;
use syn::{Attribute, Expr, ExprLit, Lit, LitStr, Meta, Path, parse_quote};

/// `#[rumble(...)]` of a type.
pub struct TypeAttrs {
    /// `name = "..."`
    pub name: Option<LitStr>,

    /// `crate = "..."`: where rumble is, `::rumble` unless given.
    pub krate: Path,
}

impl TypeAttrs {
    pub fn read(attrs: &[Attribute]) -> syn::Result<Self> {
        let mut out = Self { name: None, krate: parse_quote!(::rumble) };

        each(attrs, |meta| {
            if meta.path.is_ident("name") {
                out.name = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("crate") {
                out.krate = meta.value()?.parse::<LitStr>()?.parse_with(Path::parse_mod_style)?;
            } else {
                return Err(meta.error("expected `name = \"...\"` or `crate = \"...\"`"));
            }

            Ok(())
        })?;

        Ok(out)
    }
}

/// `#[rumble(name = "...")]` of a field or a variant, if any.
pub fn rename(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut name = None;

    each(attrs, |meta| {
        if !meta.path.is_ident("name") {
            return Err(meta.error("expected `name = \"...\"`"));
        }

        name = Some(meta.value()?.parse::<LitStr>()?.value());
        Ok(())
    })?;

    Ok(name)
}

fn each(attrs: &[Attribute], mut read: impl FnMut(ParseNestedMeta) -> syn::Result<()>) -> syn::Result<()> {
    attrs.iter().filter(|a| a.path().is_ident("rumble")).try_for_each(|a| a.parse_nested_meta(&mut read))
}

/// The text of the doc comment, if any.
pub fn doc_text(attrs: &[Attribute]) -> Option<String> {
    let lines: Vec<String> = attrs.iter().filter_map(doc_line).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn doc_line(attr: &Attribute) -> Option<String> {
    let Meta::NameValue(doc) = &attr.meta else { return None };
    let Expr::Lit(ExprLit { lit: Lit::Str(text), .. }) = &doc.value else { return None };
    doc.path.is_ident("doc").then(|| text.value().trim().to_string())
}
