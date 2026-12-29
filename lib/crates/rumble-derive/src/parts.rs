//! What the macros read from the struct they are derived for.

use proc_macro2::TokenStream as Tokens;
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, GenericParam, Generics, Ident, Type};

use crate::attrs::{TypeAttrs, doc_text, rename};
use crate::names::camel_case;

/// A struct, its fields as lists of their parts: `quote!` repeats those.
pub struct Parts<'a> {
    pub ident: &'a Ident,
    pub generics: &'a Generics,
    pub attrs: TypeAttrs,

    /// The doc comment, if any.
    pub doc: Option<String>,

    /// Each field's name in Rust.
    pub idents: Vec<&'a Ident>,
    pub types: Vec<&'a Type>,

    /// Each field's name in GraphQL.
    pub names: Vec<String>,

    /// Each field's doc comment, if any.
    pub docs: Vec<Option<String>>,
}

impl<'a> Parts<'a> {
    pub fn read(input: &'a DeriveInput) -> syn::Result<Self> {
        refuse_generics(&input.generics)?;

        let mut parts = Self {
            ident: &input.ident,
            generics: &input.generics,
            attrs: TypeAttrs::read(&input.attrs)?,
            doc: doc_text(&input.attrs),
            idents: vec![],
            types: vec![],
            names: vec![],
            docs: vec![],
        };

        for field in fields(input)? {
            let ident = field.ident.as_ref().expect("a named field");
            let name = rename(&field.attrs)?.unwrap_or_else(|| camel_case(&ident.to_string()));
            if parts.names.contains(&name) {
                return Err(syn::Error::new_spanned(ident, format!("another field is called `{name}` in GraphQL")));
            }

            parts.idents.push(ident);
            parts.types.push(&field.ty);
            parts.names.push(name);
            parts.docs.push(doc_text(&field.attrs));
        }

        Ok(parts)
    }

    /// The name of the GraphQL type.
    pub fn type_name(&self) -> String {
        type_name(&self.attrs, self.ident)
    }

    /// The list of the fields' names, GraphQL types and descriptions. `side` is
    /// the trait that knows the types, `InputType` or `OutputType`.
    pub fn typed_names(&self, side: Tokens) -> Tokens {
        let Self { types, names, docs, attrs: TypeAttrs { krate, .. }, .. } = self;
        let descriptions = docs.iter().cloned().map(crate::description);

        quote! {
            ::std::vec![#(#krate::types::TypedName {
                name: #names.to_string(),
                ty: <#types as #krate::#side>::type_ref(),
                description: #descriptions,
            }),*]
        }
    }

    /// The body of a function reading `Self` from `value`, a JSON object.
    pub fn read_json(&self) -> Tokens {
        let Self { idents, types, names, attrs: TypeAttrs { krate, .. }, .. } = self;

        quote! {
            let mut map = match value {
                #krate::Json::Object(map) => map,
                #krate::Json::Null => #krate::JsonMap::new(),
                _ => return ::core::result::Result::Err(#krate::Error::new("expected an object")),
            };
            ::core::result::Result::Ok(Self {
                #(#idents: <#types as #krate::InputType>::from_json(map.remove(#names).unwrap_or(#krate::Json::Null))
                    .map_err(|e| #krate::Error::new(::std::format!("`{}`: {}", #names, e.message())))?,)*
            })
        }
    }
}

pub fn type_name(attrs: &TypeAttrs, ident: &Ident) -> String {
    attrs.name.as_ref().map_or_else(|| ident.to_string(), |name| name.value())
}

/// A GraphQL type has one definition, so `Page<User>` and `Page<Post>` could
/// not both be `Page`.
pub fn refuse_generics(generics: &Generics) -> syn::Result<()> {
    match generics.params.iter().find(|param| !matches!(param, GenericParam::Lifetime(_))) {
        Some(param) => {
            Err(syn::Error::new_spanned(param, "GraphQL types can't be generic: write a struct for each type you need"))
        }
        None => Ok(()),
    }
}

/// The start of `register(types)`: ends it when `types.<kind>` already holds
/// this type, so types that hold each other come to an end. `same` tells
/// whether `known` is the definition of this type. Another type of the name is
/// a mistake: it would answer with the fields of the first one.
pub fn register_once(kind: &str, name: &str, same: Tokens) -> Tokens {
    let others = ["objects", "inputs", "enums", "scalars"].into_iter().filter(|other| *other != kind);
    let others = others.map(|other| format_ident!("{other}"));
    let kind = format_ident!("{kind}");
    let taken = format!(
        "rumble: two types are called `{name}` in GraphQL, rename one of them with `#[rumble(name = \"...\")]`"
    );

    quote! {
        #(::core::assert!(!types.#others.contains_key(#name), #taken);)*
        if let ::core::option::Option::Some(known) = types.#kind.get(#name) {
            ::core::assert!(#same, #taken);
            return;
        }
    }
}

fn fields(input: &DeriveInput) -> syn::Result<Vec<&syn::Field>> {
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(&input.ident, "only structs can be derived"));
    };

    match &data.fields {
        Fields::Named(named) => Ok(named.named.iter().collect()),
        Fields::Unit => Ok(vec![]),
        Fields::Unnamed(_) => Err(syn::Error::new_spanned(&input.ident, "use a struct with named fields")),
    }
}
