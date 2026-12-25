//! `#[derive(Output)]`, `#[derive(Input)]`, `#[derive(Args)]` and
//! `#[derive(Enum)]` for rumble's custom fields: the GraphQL types come from
//! the Rust types, so the compiler checks resolvers against the schema.
//!
//! Field names become camelCase (`first_name` is `firstName`), enum values
//! SCREAMING_SNAKE_CASE (`InProgress` is `IN_PROGRESS`), and a type is called
//! as in Rust. `#[rumble(name = "...")]` renames any of them. The doc comments
//! of types and of arguments become their descriptions.
//!
//! A GraphQL name stands for one type: adding a field panics when its types
//! bring a second, different type of a name.
//!
//! The code names rumble as `::rumble`. Where it is called otherwise, e.g. in
//! a crate that passes it on, say so with `#[rumble(crate = "my_api::rumble")]`
//! on the type.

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

fn expand(input: TokenStream, derive: impl FnOnce(&DeriveInput) -> syn::Result<Tokens>) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive(&input).unwrap_or_else(|e| e.to_compile_error()).into()
}

fn output(parts: Parts) -> syn::Result<Tokens> {
    let Parts { ident, generics, attrs: TypeAttrs { krate, .. }, idents, types, names, .. } = &parts;
    let (impl_g, ty_g, where_g) = generics.split_for_impl();
    let name = parts.type_name();
    let description = description(parts.doc.clone());
    let known = register_once("objects", &name, quote!(known.fields == fields));

    Ok(quote! {
        impl #impl_g #krate::OutputType for #ident #ty_g #where_g {
            fn type_ref() -> ::std::string::String {
                ::std::format!("{}!", #name)
            }
            fn register(types: &mut #krate::types::Types) {
                let fields = ::std::vec![#((#names.to_string(), <#types as #krate::OutputType>::type_ref())),*];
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
    let Parts { ident, generics, attrs: TypeAttrs { krate, .. }, types, names, .. } = &parts;
    let (impl_g, ty_g, where_g) = generics.split_for_impl();
    let name = parts.type_name();
    let description = description(parts.doc.clone());
    let known = register_once("inputs", &name, quote!(known.fields == fields));
    let read = parts.read_json();

    Ok(quote! {
        impl #impl_g #krate::InputType for #ident #ty_g #where_g {
            fn type_ref() -> ::std::string::String {
                ::std::format!("{}!", #name)
            }
            fn register(types: &mut #krate::types::Types) {
                let fields = ::std::vec![#((#names.to_string(), <#types as #krate::InputType>::type_ref())),*];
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
    let Parts { ident, generics, attrs: TypeAttrs { krate, name }, types, names, docs, .. } = &parts;
    if let Some(name) = name {
        return Err(syn::Error::new_spanned(name, "arguments are no GraphQL type and have no name of their own"));
    }

    let (impl_g, ty_g, where_g) = generics.split_for_impl();
    let (described, docs): (Vec<_>, Vec<_>) =
        names.iter().zip(docs).filter_map(|(name, doc)| Some((name, doc.as_ref()?))).unzip();
    let read = parts.read_json();

    Ok(quote! {
        impl #impl_g #krate::Args for #ident #ty_g #where_g {
            fn args() -> ::std::vec::Vec<(::std::string::String, ::std::string::String)> {
                ::std::vec![#((#names.to_string(), <#types as #krate::InputType>::type_ref())),*]
            }
            fn arg_descriptions() -> ::std::vec::Vec<(::std::string::String, ::std::string::String)> {
                ::std::vec![#((#described.to_string(), #docs.to_string())),*]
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
        impl #krate::InputType for #ident {
            fn type_ref() -> ::std::string::String {
                <Self as #krate::OutputType>::type_ref()
            }
            fn register(types: &mut #krate::types::Types) {
                <Self as #krate::OutputType>::register(types)
            }
            fn from_json(value: #krate::Json) -> ::core::result::Result<Self, #krate::Error> {
                match value.as_str() {
                    #(::core::option::Option::Some(#values) => ::core::result::Result::Ok(Self::#variants),)*
                    _ => ::core::result::Result::Err(#krate::Error::new(::std::format!("`{}` is not a value of `{}`", value, #name))),
                }
            }
        }
    })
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
