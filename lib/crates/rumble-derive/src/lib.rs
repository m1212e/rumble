//! `#[derive(Output)]`, `#[derive(Input)]`, `#[derive(Args)]`,
//! `#[derive(Enum)]` and `#[derive(Scalar)]` for rumble's custom fields: the
//! GraphQL types come from the Rust types, so the compiler checks resolvers
//! against the schema.
//!
//! Field names become camelCase (`first_name` is `firstName`), enum values
//! SCREAMING_SNAKE_CASE (`InProgress` is `IN_PROGRESS`), and a type is called
//! as in Rust. `#[rumble(name = "...")]` renames any of them. The doc comments
//! of types, fields and arguments become their descriptions.
//!
//! A GraphQL name stands for one type: adding a field panics when its types
//! bring a second, different type of a name.
//!
//! The code names rumble as `::rumble`. Where it is called otherwise, e.g. in
//! a crate that passes it on, say so with `#[rumble(crate = "my_api::rumble")]`
//! on the type.

#![cfg_attr(not(test), warn(clippy::too_many_lines))]

mod attrs;
mod names;
mod parts;

use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::quote;
use syn::{Data, DeriveInput, Fields, parse_macro_input};

use crate::attrs::{TypeAttrs, doc_text, rename};
use crate::names::screaming_snake_case;
use crate::parts::{Parts, refuse_generics, register_once, type_name};

/// A GraphQL object type for values a custom field returns.
#[proc_macro_derive(Output, attributes(rumble))]
pub fn derive_output(input: TokenStream) -> TokenStream {
    expand(input, |input| output(Parts::read(input)?))
}

/// A GraphQL input object type for arguments.
#[proc_macro_derive(Input, attributes(rumble))]
pub fn derive_input(input: TokenStream) -> TokenStream {
    expand(input, |input| input_object(Parts::read(input)?))
}

/// The arguments of a custom field, one per struct field. Field doc
/// comments become the arguments' descriptions.
#[proc_macro_derive(Args, attributes(rumble))]
pub fn derive_args(input: TokenStream) -> TokenStream {
    expand(input, |input| args(Parts::read(input)?))
}

/// A GraphQL enum from a Rust enum with unit variants, usable as argument
/// and as return value.
#[proc_macro_derive(Enum, attributes(rumble))]
pub fn derive_enum(input: TokenStream) -> TokenStream {
    expand(input, enumeration)
}

/// A GraphQL scalar, usable as argument and as return value. Serde reads and
/// writes its values, so the type also derives `Serialize` and `Deserialize`,
/// and their attributes say how clients see it:
///
/// ```ignore
/// /// A lowercase name for URLs.
/// #[derive(Clone, serde::Serialize, serde::Deserialize, rumble::Scalar)]
/// #[serde(try_from = "String", into = "String")]
/// struct Slug(String);
///
/// impl TryFrom<String> for Slug {
///     type Error = String;
///
///     fn try_from(text: String) -> Result<Self, String> {
///         let slug = text.trim().to_lowercase().replace(' ', "-");
///         if slug.is_empty() { Err("a slug can't be empty".into()) } else { Ok(Self(slug)) }
///     }
/// }
///
/// impl From<Slug> for String {
///     fn from(slug: Slug) -> Self {
///         slug.0
///     }
/// }
/// ```
///
/// The error of `Deserialize` is what clients read. The type it reads, here a
/// string, is also what REST and MCP describe.
///
/// If the type derives `toasty::Embed` as well, it can be the type of a
/// model's field. The column is this scalar in the API then: filters read
/// their values with Serde, and compare what Toasty makes of them. Rows come
/// from Toasty, so `Deserialize` doesn't check them. This takes a struct
/// around one plain value, as above.
///
/// ```ignore
/// #[derive(toasty::Model)]
/// struct Post {
///     #[key]
///     id: String,
///     slug: Slug,
/// }
/// ```
#[proc_macro_derive(Scalar, attributes(rumble))]
pub fn derive_scalar(input: TokenStream) -> TokenStream {
    expand(input, scalar)
}

fn expand(input: TokenStream, derive: impl FnOnce(&DeriveInput) -> syn::Result<Tokens>) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive(&input).unwrap_or_else(|e| e.to_compile_error()).into()
}

fn output(parts: Parts) -> syn::Result<Tokens> {
    let Parts { ident, generics, attrs: TypeAttrs { krate, .. }, idents, types, names, .. } = &parts;
    let (impl_g, ty_g, where_g) = generics.split_for_impl();
    let name = parts.type_name();
    let description = description(parts.doc.clone());
    let fields = parts.typed_names(quote!(OutputType));
    let known = register_once("objects", &name, quote!(known.fields == fields));

    Ok(quote! {
        impl #impl_g #krate::OutputType for #ident #ty_g #where_g {
            fn type_ref() -> ::std::string::String {
                ::std::format!("{}!", #name)
            }
            fn register(types: &mut #krate::types::Types) {
                let fields = #fields;
                #known
                types.objects.insert(#name.to_string(), #krate::types::ObjectType {
                    name: #name.to_string(),
                    description: #description,
                    fields,
                });
                #(<#types as #krate::OutputType>::register(types);)*
            }
            fn into_json(self) -> ::core::result::Result<#krate::Json, #krate::Error> {
                let mut map = #krate::JsonMap::new();
                #(map.insert(#names.to_string(), #krate::OutputType::into_json(self.#idents)?);)*
                ::core::result::Result::Ok(#krate::Json::Object(map))
            }
        }
    })
}

fn input_object(parts: Parts) -> syn::Result<Tokens> {
    let Parts { ident, generics, attrs: TypeAttrs { krate, .. }, types, .. } = &parts;
    let (impl_g, ty_g, where_g) = generics.split_for_impl();
    let name = parts.type_name();
    let description = description(parts.doc.clone());
    let fields = parts.typed_names(quote!(InputType));
    let known = register_once("inputs", &name, quote!(known.fields == fields));
    let read = parts.read_json();

    Ok(quote! {
        impl #impl_g #krate::InputType for #ident #ty_g #where_g {
            fn type_ref() -> ::std::string::String {
                ::std::format!("{}!", #name)
            }
            fn register(types: &mut #krate::types::Types) {
                let fields = #fields;
                #known
                types.inputs.insert(#name.to_string(), #krate::types::InputType {
                    name: #name.to_string(),
                    description: #description,
                    fields,
                    validate: ::core::option::Option::None,
                });
                #(<#types as #krate::InputType>::register(types);)*
            }
            fn from_json(value: #krate::Json) -> ::core::result::Result<Self, #krate::Error> {
                #read
            }
        }
    })
}

fn args(parts: Parts) -> syn::Result<Tokens> {
    let Parts { ident, generics, attrs: TypeAttrs { krate, name }, types, .. } = &parts;
    if let Some(name) = name {
        return Err(syn::Error::new_spanned(name, "arguments are no GraphQL type and have no name of their own"));
    }

    let (impl_g, ty_g, where_g) = generics.split_for_impl();
    let args = parts.typed_names(quote!(InputType));
    let read = parts.read_json();

    Ok(quote! {
        impl #impl_g #krate::Args for #ident #ty_g #where_g {
            fn args() -> ::std::vec::Vec<#krate::types::TypedName> {
                #args
            }
            fn register(types: &mut #krate::types::Types) {
                #(<#types as #krate::InputType>::register(types);)*
            }
            fn from_args(value: #krate::Json) -> ::core::result::Result<Self, #krate::Error> {
                #read
            }
        }
    })
}

fn enumeration(input: &DeriveInput) -> syn::Result<Tokens> {
    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new_spanned(&input.ident, "only enums can derive `Enum`"));
    };

    refuse_generics(&input.generics)?;
    let (mut variants, mut values) = (vec![], vec![]);
    for v in &data.variants {
        if !matches!(v.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(v, "enum values can't hold data"));
        }

        let value = rename(&v.attrs)?.unwrap_or_else(|| screaming_snake_case(&v.ident.to_string()));
        if values.contains(&value) {
            return Err(syn::Error::new_spanned(v, format!("another value is called `{value}` in GraphQL")));
        }

        variants.push(&v.ident);
        values.push(value);
    }

    let attrs = TypeAttrs::read(&input.attrs)?;
    let (ident, krate, name) = (&input.ident, &attrs.krate, type_name(&attrs, &input.ident));
    let description = description(doc_text(&input.attrs));
    let known = register_once("enums", &name, quote!(known.values == values));

    let input_type = input_like_output(
        krate,
        ident,
        &quote! {
            match value.as_str() {
                #(::core::option::Option::Some(#values) => ::core::result::Result::Ok(Self::#variants),)*
                _ => ::core::result::Result::Err(#krate::Error::new(::std::format!("`{}` is not a value of `{}`", value, #name))),
            }
        },
    );

    Ok(quote! {
        impl #krate::OutputType for #ident {
            fn type_ref() -> ::std::string::String {
                ::std::format!("{}!", #name)
            }
            fn register(types: &mut #krate::types::Types) {
                let values: ::std::vec::Vec<::std::string::String> = ::std::vec![#(#values.to_string()),*];
                #known
                types.enums.insert(#name.to_string(), #krate::types::EnumType {
                    name: #name.to_string(),
                    description: #description,
                    values,
                });
            }
            fn into_json(self) -> ::core::result::Result<#krate::Json, #krate::Error> {
                ::core::result::Result::Ok(#krate::Json::String(match self {
                    #(Self::#variants => #values,)*
                }.to_string()))
            }
        }
        #input_type
    })
}

fn scalar(input: &DeriveInput) -> syn::Result<Tokens> {
    refuse_generics(&input.generics)?;
    let attrs = TypeAttrs::read(&input.attrs)?;
    let (ident, krate, name) = (&input.ident, &attrs.krate, type_name(&attrs, &input.ident));
    let description = description(doc_text(&input.attrs));
    // the built-in scalars convert with `parse`, which would run besides Serde
    let known = register_once(
        "scalars",
        &name,
        quote!(known.parse.is_none() && known.serialize.is_none() && known.description == description),
    );

    let input_type = input_like_output(krate, ident, &quote!(#krate::__private::from_json(value)));

    Ok(quote! {
        impl #krate::OutputType for #ident {
            fn type_ref() -> ::std::string::String {
                ::std::format!("{}!", #name)
            }
            fn register(types: &mut #krate::types::Types) {
                let description: ::core::option::Option<::std::string::String> = #description;
                #known
                types.scalars.insert(#name.to_string(), #krate::types::ScalarType {
                    name: #name.to_string(),
                    description,
                    parse: ::core::option::Option::None,
                    serialize: ::core::option::Option::None,
                    json_schema: #krate::__private::json_schema::<Self>(),
                });
            }
            fn into_json(self) -> ::core::result::Result<#krate::Json, #krate::Error> {
                #krate::__private::to_json(self)
            }
        }
        #input_type
        const _: () = {
            // unused if the type also derives `toasty::Embed`
            #[allow(unused_imports)]
            use #krate::__private::NotEmbedded as _;
            const PROBE: #krate::__private::Probe<#ident> = #krate::__private::Probe(::core::marker::PhantomData);

            #krate::__private::inventory::submit! {
                #krate::__private::ColumnScalar {
                    newtype: || PROBE.newtype_id(),
                    scalar: |stored| PROBE.scalar(stored),
                    register: <#ident as #krate::OutputType>::register,
                }
            }
        };
    })
}

/// `InputType` for a type that arguments and answers share. `from_json` reads
/// `value`.
fn input_like_output(krate: &syn::Path, ident: &syn::Ident, from_json: &Tokens) -> Tokens {
    quote! {
        impl #krate::InputType for #ident {
            fn type_ref() -> ::std::string::String {
                <Self as #krate::OutputType>::type_ref()
            }
            fn register(types: &mut #krate::types::Types) {
                <Self as #krate::OutputType>::register(types)
            }
            fn from_json(value: #krate::Json) -> ::core::result::Result<Self, #krate::Error> {
                #from_json
            }
        }
    }
}

/// The `description` of a type.
fn description(doc: Option<String>) -> Tokens {
    match doc {
        Some(text) => quote!(::core::option::Option::Some(#text.to_string())),
        None => quote!(::core::option::Option::None),
    }
}

#[cfg(test)]
mod tests {
    use syn::parse_quote;

    use super::*;

    /// The error of a derive that is refused.
    fn refused(derive: fn(&DeriveInput) -> syn::Result<Tokens>, input: DeriveInput) -> String {
        derive(&input).expect_err("it is refused").to_string()
    }

    #[test]
    fn mistakes_are_named() {
        assert_eq!(
            refused(
                |i| output(Parts::read(i)?),
                parse_quote!(
                    struct Page<T> {
                        items: Vec<T>,
                    }
                )
            ),
            "GraphQL types can't be generic: write a struct for each type you need"
        );

        assert_eq!(
            refused(
                |i| output(Parts::read(i)?),
                parse_quote!(
                    struct Twice {
                        foo_bar: i32,
                        fooBar: i32,
                    }
                )
            ),
            "another field is called `fooBar` in GraphQL"
        );

        assert_eq!(
            refused(
                |i| args(Parts::read(i)?),
                parse_quote!(
                    #[rumble(name = "Find")]
                    struct Args {
                        term: String,
                    }
                )
            ),
            "arguments are no GraphQL type and have no name of their own"
        );

        assert_eq!(
            refused(
                |i| input_object(Parts::read(i)?),
                parse_quote!(
                    #[rumble(rename = "x")]
                    struct In {
                        a: i32,
                    }
                )
            ),
            "expected `name = \"...\"` or `crate = \"...\"`"
        );

        assert_eq!(
            refused(
                enumeration,
                parse_quote!(
                    enum Status {
                        OK,
                        Ok,
                    }
                )
            ),
            "another value is called `OK` in GraphQL"
        );

        assert_eq!(
            refused(
                scalar,
                parse_quote!(
                    struct Tagged<T>(T);
                )
            ),
            "GraphQL types can't be generic: write a struct for each type you need"
        );
    }

    #[test]
    fn rumble_can_be_called_otherwise() {
        let derived = args(
            Parts::read(&parse_quote!(
                #[rumble(crate = "api::rumble")]
                struct Find {
                    term: String,
                }
            ))
            .unwrap(),
        );
        let code = derived.unwrap().to_string();
        assert!(code.contains("impl api :: rumble :: Args for Find"), "{code}");
        assert_eq!(code.matches("rumble ::").count(), code.matches("api :: rumble ::").count(), "{code}");
    }
}
