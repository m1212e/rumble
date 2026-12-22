//! `#[derive(Output)]`, `#[derive(Input)]`, `#[derive(Args)]` and
//! `#[derive(Enum)]` for rumble's custom fields: the GraphQL types come from the Rust types, so the
//! compiler checks resolvers against the schema.
//!
//! Field names become camelCase (`first_name` is `firstName`); rename one
//! with `#[rumble(name = "...")]`. A type's name is the struct's name unless
//! `#[rumble(name = "...")]` is on the struct. Enum values become
//! SCREAMING_SNAKE_CASE (`InProgress` is `IN_PROGRESS`), also renamed with
//! `#[rumble(name = "...")]`. Doc comments become descriptions.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::quote;
use syn::{Attribute, Data, DeriveInput, Fields, LitStr, parse_macro_input};

struct Field {
    ident: syn::Ident,
    ty: syn::Type,
    name: String,

    /// The doc comment, if any.
    doc: Option<String>,
}

fn camel(name: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for c in name.trim_start_matches("r#").chars() {
        if c == '_' {
            upper = !out.is_empty();
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }

    out
}

/// `#[rumble(name = "...")]`, if any.
fn rename(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut name = None;
    for attr in attrs.iter().filter(|a| a.path().is_ident("rumble")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                name = Some(meta.value()?.parse::<LitStr>()?.value());
                Ok(())
            } else {
                Err(meta.error("expected `name = \"...\"`"))
            }
        })?;
    }

    Ok(name)
}

fn doc_text(attrs: &[Attribute]) -> Option<String> {
    let lines: Vec<String> = attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .filter_map(|a| match &a.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => Some(s.value().trim().to_string()),
                _ => None,
            },
            _ => None,
        })
        .collect();

    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn doc(attrs: &[Attribute]) -> Tokens {
    match doc_text(attrs) {
        Some(text) => quote!(::core::option::Option::Some(#text.to_string())),
        None => quote!(::core::option::Option::None),
    }
}

fn fields(input: &DeriveInput) -> syn::Result<Vec<Field>> {
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(&input.ident, "only structs can be derived"));
    };

    match &data.fields {
        Fields::Named(named) => named
            .named
            .iter()
            .map(|f| {
                let ident = f.ident.clone().expect("named field");
                let name = rename(&f.attrs)?.unwrap_or_else(|| camel(&ident.to_string()));
                Ok(Field { ident, ty: f.ty.clone(), name, doc: doc_text(&f.attrs) })
            })
            .collect(),
        Fields::Unit => Ok(vec![]),
        Fields::Unnamed(_) => Err(syn::Error::new_spanned(&input.ident, "use a struct with named fields")),
    }
}

fn expand(input: TokenStream, f: fn(&DeriveInput, Vec<Field>) -> syn::Result<Tokens>) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    fields(&input).and_then(|fields| f(&input, fields)).unwrap_or_else(|e| e.to_compile_error()).into()
}

/// A GraphQL object type for values a custom field returns.
#[proc_macro_derive(Output, attributes(rumble))]
pub fn derive_output(input: TokenStream) -> TokenStream {
    expand(input, |input, fields| {
        let ident = &input.ident;
        let name = rename(&input.attrs)?.unwrap_or_else(|| ident.to_string());
        let description = doc(&input.attrs);
        let (impl_g, ty_g, where_g) = input.generics.split_for_impl();
        let names: Vec<&String> = fields.iter().map(|f| &f.name).collect();
        let idents: Vec<&syn::Ident> = fields.iter().map(|f| &f.ident).collect();
        let types: Vec<&syn::Type> = fields.iter().map(|f| &f.ty).collect();

        Ok(quote! {
            impl #impl_g ::rumble::OutputType for #ident #ty_g #where_g {
                fn type_ref() -> ::std::string::String {
                    ::std::format!("{}!", #name)
                }
                fn register(types: &mut ::rumble::types::Types) {
                    if types.objects.contains_key(#name) {
                        return;
                    }
                    types.objects.insert(#name.to_string(), ::rumble::types::ObjectType {
                        name: #name.to_string(),
                        description: #description,
                        fields: ::std::vec![#((#names.to_string(), <#types as ::rumble::OutputType>::type_ref())),*],
                    });
                    #(<#types as ::rumble::OutputType>::register(types);)*
                }
                fn into_json(self) -> ::core::result::Result<::rumble::Json, ::rumble::Error> {
                    let mut map = ::rumble::JsonMap::new();
                    #(map.insert(#names.to_string(), ::rumble::OutputType::into_json(self.#idents)?);)*
                    ::core::result::Result::Ok(::rumble::Json::Object(map))
                }
            }
        })
    })
}

/// The fields of a struct read from a JSON object, by GraphQL name.
fn read_fields(fields: &[Field], trait_: Tokens) -> Tokens {
    let names: Vec<&String> = fields.iter().map(|f| &f.name).collect();
    let idents: Vec<&syn::Ident> = fields.iter().map(|f| &f.ident).collect();
    let types: Vec<&syn::Type> = fields.iter().map(|f| &f.ty).collect();
    quote! {
        let mut map = match value {
            ::rumble::Json::Object(map) => map,
            ::rumble::Json::Null => ::rumble::JsonMap::new(),
            _ => return ::core::result::Result::Err(::rumble::Error::new("expected an object")),
        };
        ::core::result::Result::Ok(Self {
            #(#idents: <#types as #trait_>::from_json(map.remove(#names).unwrap_or(::rumble::Json::Null))
                .map_err(|e| ::rumble::Error::new(::std::format!("`{}`: {}", #names, e.message())))?,)*
        })
    }
}

/// A GraphQL input object type for arguments.
#[proc_macro_derive(Input, attributes(rumble))]
pub fn derive_input(input: TokenStream) -> TokenStream {
    expand(input, |input, fields| {
        let ident = &input.ident;
        let name = rename(&input.attrs)?.unwrap_or_else(|| ident.to_string());
        let description = doc(&input.attrs);
        let (impl_g, ty_g, where_g) = input.generics.split_for_impl();
        let names: Vec<&String> = fields.iter().map(|f| &f.name).collect();
        let types: Vec<&syn::Type> = fields.iter().map(|f| &f.ty).collect();
        let read = read_fields(&fields, quote!(::rumble::InputType));

        Ok(quote! {
            impl #impl_g ::rumble::InputType for #ident #ty_g #where_g {
                fn type_ref() -> ::std::string::String {
                    ::std::format!("{}!", #name)
                }
                fn register(types: &mut ::rumble::types::Types) {
                    if types.inputs.contains_key(#name) {
                        return;
                    }
                    types.inputs.insert(#name.to_string(), ::rumble::types::InputType {
                        name: #name.to_string(),
                        description: #description,
                        fields: ::std::vec![#((#names.to_string(), <#types as ::rumble::InputType>::type_ref())),*],
                        validate: ::core::option::Option::None,
                    });
                    #(<#types as ::rumble::InputType>::register(types);)*
                }
                fn from_json(value: ::rumble::Json) -> ::core::result::Result<Self, ::rumble::Error> {
                    #read
                }
            }
        })
    })
}

/// The arguments of a custom field, one per struct field. Field doc
/// comments become the arguments' descriptions.
#[proc_macro_derive(Args, attributes(rumble))]
pub fn derive_args(input: TokenStream) -> TokenStream {
    expand(input, |input, fields| {
        let ident = &input.ident;
        let (impl_g, ty_g, where_g) = input.generics.split_for_impl();
        let names: Vec<&String> = fields.iter().map(|f| &f.name).collect();
        let types: Vec<&syn::Type> = fields.iter().map(|f| &f.ty).collect();
        let read = read_fields(&fields, quote!(::rumble::InputType));
        let (doc_names, docs): (Vec<&String>, Vec<&String>) =
            fields.iter().filter_map(|f| Some((&f.name, f.doc.as_ref()?))).unzip();

        Ok(quote! {
            impl #impl_g ::rumble::Args for #ident #ty_g #where_g {
                fn args() -> ::std::vec::Vec<(::std::string::String, ::std::string::String)> {
                    ::std::vec![#((#names.to_string(), <#types as ::rumble::InputType>::type_ref())),*]
                }
                fn arg_descriptions() -> ::std::vec::Vec<(::std::string::String, ::std::string::String)> {
                    ::std::vec![#((#doc_names.to_string(), #docs.to_string())),*]
                }
                fn register(types: &mut ::rumble::types::Types) {
                    #(<#types as ::rumble::InputType>::register(types);)*
                }
                fn from_args(value: ::rumble::Json) -> ::core::result::Result<Self, ::rumble::Error> {
                    #read
                }
            }
        })
    })
}

fn screaming_snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.trim_start_matches("r#").chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push('_');
        }

        out.extend(c.to_uppercase());
    }

    out
}

/// A GraphQL enum from a Rust enum with unit variants, usable as argument
/// and as return value.
#[proc_macro_derive(Enum, attributes(rumble))]
pub fn derive_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive_enum_impl(&input).unwrap_or_else(|e| e.to_compile_error()).into()
}

fn derive_enum_impl(input: &DeriveInput) -> syn::Result<Tokens> {
    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new_spanned(&input.ident, "only enums can derive `Enum`"));
    };

    let ident = &input.ident;
    let name = rename(&input.attrs)?.unwrap_or_else(|| ident.to_string());
    let description = doc(&input.attrs);
    let mut variants = Vec::new();
    let mut values = Vec::new();
    for v in &data.variants {
        if !matches!(v.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(v, "enum values can't hold data"));
        }

        variants.push(&v.ident);
        values.push(rename(&v.attrs)?.unwrap_or_else(|| screaming_snake(&v.ident.to_string())));
    }

    Ok(quote! {
        impl ::rumble::OutputType for #ident {
            fn type_ref() -> ::std::string::String {
                ::std::format!("{}!", #name)
            }
            fn register(types: &mut ::rumble::types::Types) {
                if types.enums.contains_key(#name) {
                    return;
                }
                types.enums.insert(#name.to_string(), ::rumble::types::EnumType {
                    name: #name.to_string(),
                    description: #description,
                    values: ::std::vec![#(#values.to_string()),*],
                });
            }
            fn into_json(self) -> ::core::result::Result<::rumble::Json, ::rumble::Error> {
                ::core::result::Result::Ok(::rumble::Json::String(match self {
                    #(Self::#variants => #values,)*
                }.to_string()))
            }
        }
        impl ::rumble::InputType for #ident {
            fn type_ref() -> ::std::string::String {
                <Self as ::rumble::OutputType>::type_ref()
            }
            fn register(types: &mut ::rumble::types::Types) {
                <Self as ::rumble::OutputType>::register(types)
            }
            fn from_json(value: ::rumble::Json) -> ::core::result::Result<Self, ::rumble::Error> {
                match value.as_str() {
                    #(::core::option::Option::Some(#values) => ::core::result::Result::Ok(Self::#variants),)*
                    _ => ::core::result::Result::Err(::rumble::Error::new(::std::format!("`{}` is not a value of `{}`", value, #name))),
                }
            }
        }
    })
}
