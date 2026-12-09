//! Derive macros for the RhetSim Component Kit.
//!
//! `#[derive(ComponentConfig)]` implements the `ComponentConfig` contract for
//! a Serde configuration struct and emits a draft-07 JSON schema from the
//! field declarations. The schema is advisory documentation for tooling and
//! the descriptor façade; Serde remains the runtime authority.
//!
//! Supported field types: `bool`, integer and float primitives, `String`,
//! `PathBuf`, `Option<T>`, `Vec<T>`, `Box<T>` and references to those.
//! Unsupported container attributes (`flatten`) are reported as compile
//! errors instead of silently producing a wrong schema.

use proc_macro::TokenStream;
use quote::quote;
use serde_json::{json, Map, Value};
use syn::{parse_macro_input, Data, DeriveInput, Expr, ExprLit, Fields, Lit, LitStr, Path, Type};

/// Derive the Component API configuration contract and JSON schema.
#[proc_macro_derive(ComponentConfig, attributes(config, serde))]
pub fn derive_component_config(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand(input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

#[derive(Default)]
struct ContainerAttrs {
    rename_all: Option<String>,
    default: bool,
    deny_unknown_fields: bool,
    validate: Option<Path>,
}

#[derive(Default)]
struct FieldAttrs {
    rename: Option<String>,
    default: bool,
    skip: bool,
}

fn expand(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "ComponentConfig does not support generic structs",
        ));
    }
    let name = input.ident;
    let Data::Struct(data) = input.data else {
        return Err(syn::Error::new_spanned(
            name,
            "ComponentConfig can only be derived for structs",
        ));
    };
    let Fields::Named(fields) = data.fields else {
        return Err(syn::Error::new_spanned(
            name,
            "ComponentConfig requires a struct with named fields",
        ));
    };

    let mut container = ContainerAttrs::default();
    let mut description = Vec::new();
    for attr in &input.attrs {
        if attr.path().is_ident("serde") {
            parse_serde(attr, true, &mut container, &mut FieldAttrs::default())?;
        } else if attr.path().is_ident("config") {
            parse_config(attr, &mut container)?;
        } else if attr.path().is_ident("doc") {
            push_doc(attr, &mut description);
        }
    }

    let mut properties = Map::new();
    let mut required = Vec::new();
    for field in &fields.named {
        let ident = field
            .ident
            .as_ref()
            .ok_or_else(|| syn::Error::new_spanned(field, "named field is required"))?;
        let mut attrs = FieldAttrs::default();
        let mut docs = Vec::new();
        for attr in &field.attrs {
            if attr.path().is_ident("serde") {
                parse_serde(attr, false, &mut container, &mut attrs)?;
            } else if attr.path().is_ident("doc") {
                push_doc(attr, &mut docs);
            }
        }
        if attrs.skip {
            continue;
        }
        let key = attrs.rename.clone().unwrap_or_else(|| {
            container
                .rename_all
                .as_deref()
                .map(|style| rename(ident, style))
                .unwrap_or_else(|| ident.to_string())
        });
        let mut schema = type_schema(&field.ty);
        if let Some(doc) = join_doc(docs) {
            if let Value::Object(map) = &mut schema {
                map.insert("description".to_string(), Value::String(doc));
            }
        }
        if !is_option(&field.ty) && !attrs.default && !container.default {
            required.push(Value::String(key.clone()));
        }
        properties.insert(key, schema);
    }

    let mut schema = Map::new();
    schema.insert(
        "$schema".to_string(),
        Value::String("http://json-schema.org/draft-07/schema#".to_string()),
    );
    schema.insert("title".to_string(), Value::String(name.to_string()));
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".to_string(), Value::Array(required));
    }
    if container.deny_unknown_fields {
        schema.insert("additionalProperties".to_string(), Value::Bool(false));
    }
    if let Some(doc) = join_doc(description) {
        schema.insert("description".to_string(), Value::String(doc));
    }
    let schema = Value::Object(schema).to_string();

    let validate_body = match &container.validate {
        Some(path) => quote! { #path(self) },
        None => quote! { ::std::result::Result::Ok(()) },
    };
    Ok(quote! {
        impl ::rhetsim_component::config::ComponentConfig for #name {
            fn validate(&self) -> ::std::result::Result<(), ::std::string::String> {
                #validate_body
            }

            fn schema_json() -> ::std::option::Option<::std::string::String> {
                ::std::option::Option::Some(#schema.to_string())
            }
        }
    })
}

fn parse_serde(
    attr: &syn::Attribute,
    container: bool,
    container_attrs: &mut ContainerAttrs,
    field_attrs: &mut FieldAttrs,
) -> syn::Result<()> {
    attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("rename") {
            let value: LitStr = meta.value()?.parse()?;
            if container {
                return Err(
                    meta.error("container-level serde(rename) is not supported; use rename_all")
                );
            }
            field_attrs.rename = Some(value.value());
            Ok(())
        } else if meta.path.is_ident("rename_all") {
            let value: LitStr = meta.value()?.parse()?;
            if !container {
                return Err(meta.error("serde(rename_all) is only supported on the struct"));
            }
            container_attrs.rename_all = Some(value.value());
            Ok(())
        } else if meta.path.is_ident("default") {
            if meta.input.peek(syn::Token![=]) {
                let _: Expr = meta.value()?.parse()?;
            }
            if container {
                container_attrs.default = true;
            } else {
                field_attrs.default = true;
            }
            Ok(())
        } else if meta.path.is_ident("deny_unknown_fields") {
            container_attrs.deny_unknown_fields = true;
            Ok(())
        } else if meta.path.is_ident("skip") || meta.path.is_ident("skip_deserializing") {
            field_attrs.skip = true;
            Ok(())
        } else if meta.path.is_ident("flatten") {
            Err(meta.error(
                "ComponentConfig does not support serde(flatten); declare the fields inline",
            ))
        } else {
            // Other serde attributes do not change the schema shape, but a
            // value must still be consumed for syn's attribute parser.
            if meta.input.peek(syn::Token![=]) {
                let _: Expr = meta.value()?.parse()?;
            }
            Ok(())
        }
    })
}

fn parse_config(attr: &syn::Attribute, container: &mut ContainerAttrs) -> syn::Result<()> {
    attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("validate") {
            let value: LitStr = meta.value()?.parse()?;
            let path: Path = syn::parse_str(&value.value()).map_err(|error| {
                syn::Error::new(value.span(), format!("invalid validate path: {error}"))
            })?;
            container.validate = Some(path);
            Ok(())
        } else {
            Err(meta.error("unknown config attribute; expected `validate = \"path\"`"))
        }
    })
}

fn push_doc(attr: &syn::Attribute, out: &mut Vec<String>) {
    if let syn::Meta::NameValue(value) = &attr.meta {
        if let Expr::Lit(ExprLit {
            lit: Lit::Str(text),
            ..
        }) = &value.value
        {
            let text = text.value();
            let text = text.trim();
            if !text.is_empty() {
                out.push(text.to_string());
            }
        }
    }
}

fn join_doc(lines: Vec<String>) -> Option<String> {
    if lines.is_empty() {
        None
    } else {
        Some(lines.join(" "))
    }
}

fn is_option(ty: &Type) -> bool {
    path_ident(ty).is_some_and(|ident| ident == "Option")
}

fn path_ident(ty: &Type) -> Option<&syn::Ident> {
    let Type::Path(path) = ty else {
        return None;
    };
    path.path.segments.last().map(|segment| &segment.ident)
}

fn type_schema(ty: &Type) -> Value {
    match ty {
        Type::Reference(reference) => type_schema(&reference.elem),
        Type::Path(path) => {
            let Some(segment) = path.path.segments.last() else {
                return json!({});
            };
            let ident = segment.ident.to_string();
            match ident.as_str() {
                "bool" => json!({"type": "boolean"}),
                "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize" => {
                    json!({"type": "integer"})
                }
                "f32" | "f64" => json!({"type": "number"}),
                "String" | "str" | "PathBuf" | "Path" => json!({"type": "string"}),
                "Option" => generic_schema(segment).unwrap_or_else(|| json!({})),
                "Vec" => json!({
                    "type": "array",
                    "items": generic_schema(segment).unwrap_or_else(|| json!({})),
                }),
                "Box" | "Arc" | "Rc" => generic_schema(segment).unwrap_or_else(|| json!({})),
                "HashMap" | "BTreeMap" | "IndexMap" => json!({"type": "object"}),
                _ => json!({}),
            }
        }
        Type::Slice(slice) => json!({
            "type": "array",
            "items": type_schema(&slice.elem),
        }),
        Type::Array(array) => json!({
            "type": "array",
            "items": type_schema(&array.elem),
        }),
        _ => json!({}),
    }
}

fn generic_schema(segment: &syn::PathSegment) -> Option<Value> {
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    args.args.iter().find_map(|arg| match arg {
        syn::GenericArgument::Type(ty) => Some(type_schema(ty)),
        _ => None,
    })
}

fn rename(ident: &syn::Ident, style: &str) -> String {
    let name = ident.to_string();
    match style {
        "snake_case" | "lowercase" => name,
        "UPPERCASE" => name.to_uppercase(),
        "SCREAMING_SNAKE_CASE" => name.to_uppercase(),
        "kebab-case" => name.replace('_', "-"),
        "camelCase" => camel(&name, false),
        "PascalCase" => camel(&name, true),
        _ => name,
    }
}

fn camel(name: &str, upper_first: bool) -> String {
    let mut out = String::new();
    for (index, part) in name.split('_').enumerate() {
        if part.is_empty() {
            continue;
        }
        let mut chars = part.chars();
        let first = chars.next().unwrap_or_default();
        if index == 0 && !upper_first {
            out.extend(first.to_lowercase());
        } else {
            out.extend(first.to_uppercase());
        }
        out.push_str(chars.as_str());
    }
    out
}
