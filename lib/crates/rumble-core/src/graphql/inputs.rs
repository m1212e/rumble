//! The input types: filters, order and search.

use std::collections::HashMap;

use async_graphql::dynamic::{Enum, InputObject, InputValue, TypeRef};
use toasty_core::schema::app::ModelId;

use super::{Names, SchemaConfig, SearchColumns};
use crate::Error;
use crate::meta::{ColumnMeta, Meta, ModelMeta, ScalarKind};

/// The searchable columns per model, for the models that have search.
pub(crate) fn search_columns(meta: &Meta, config: &SchemaConfig) -> Result<HashMap<ModelId, Vec<usize>>, Error> {
    let mut out = HashMap::new();
    if config.search.is_none() {
        return Ok(out);
    }

    for object in &config.objects {
        let m = meta.model(object.model);
        let searchable = |c: &ColumnMeta| c.text && !c.list;
        let columns: Vec<usize> = match &object.search {
            SearchColumns::Off => continue,
            SearchColumns::Text => m.columns.iter().filter(|c| searchable(c)).map(|c| c.index).collect(),
            SearchColumns::Only(names) => {
                if names.is_empty() {
                    return Err(Error::new(format!("search on `{}` names no columns; turn it off instead", m.name)));
                }

                names
                    .iter()
                    .map(|n| {
                        let c = m.column(n).ok_or_else(|| {
                            Error::new(format!("search on `{}` names `{n}`, which it does not have", m.name))
                        })?;

                        if !searchable(c) {
                            return Err(Error::new(format!(
                                "search on `{}` names `{n}`, which is not a text column",
                                m.name
                            )));
                        }

                        Ok(c.index)
                    })
                    .collect::<Result<_, _>>()?
            }
        };

        if !columns.is_empty() {
            out.insert(object.model, columns);
        }
    }

    Ok(out)
}

/// The input types that name the columns of an object type.
pub(crate) fn input_names(type_name: &str) -> Vec<String> {
    vec![where_name(type_name), order_name(type_name), search_field_name(type_name)]
}

pub(super) fn search_name(type_name: &str) -> String {
    format!("{type_name}SearchInputArgument")
}

fn search_field_name(type_name: &str) -> String {
    format!("{type_name}SearchFieldEnum")
}

pub(super) fn search_types(m: &ModelMeta, type_name: &str, columns: &[usize]) -> (Enum, InputObject) {
    let fields = search_field_name(type_name);
    let mut e = Enum::new(&fields).description(format!("A column of {} the search can look at", m.name));
    for column in m.columns.iter().filter(|c| columns.contains(&c.index)) {
        e = e.item(column.name.clone());
    }

    let input = InputObject::new(search_name(type_name))
        .description("Finds rows similar to `term`, closest first")
        .field(InputValue::new("term", TypeRef::named_nn(TypeRef::STRING)))
        .field(
            InputValue::new("fields", TypeRef::named_nn_list(fields))
                .description("Only these columns; all searchable columns without"),
        );

    (e, input)
}

pub(super) fn where_name(type_name: &str) -> String {
    format!("{type_name}WhereInputArgument")
}

pub(super) fn order_name(type_name: &str) -> String {
    format!("{type_name}OrderInputArgument")
}

fn scalar_filter_name(meta: &Meta, kind: ScalarKind, list: bool) -> String {
    let array = if list { "Array" } else { "" };
    format!("{}{array}WhereInputArgument", meta.type_name(kind))
}

/// The input object filtering one scalar (or array) column.
pub(super) fn scalar_filter(meta: &Meta, kind: ScalarKind, list: bool) -> InputObject {
    let name = scalar_filter_name(meta, kind, list);
    let t = meta.type_name(kind);
    let (value, values) = if list {
        (TypeRef::named_nn_list(t), TypeRef::List(Box::new(TypeRef::named_nn_list_nn(t))))
    } else {
        (TypeRef::named(t), TypeRef::named_nn_list(t))
    };

    let mut o = InputObject::new(&name)
        .field(InputValue::new("eq", value.clone()))
        .field(InputValue::new("ne", value.clone()))
        .field(InputValue::new("in", values.clone()))
        .field(InputValue::new("notIn", values))
        .field(InputValue::new("isNull", TypeRef::named(TypeRef::BOOLEAN)))
        .field(InputValue::new("isNotNull", TypeRef::named(TypeRef::BOOLEAN)));

    if list {
        for op in ["arrayContains", "arrayContained", "arrayOverlaps"] {
            o = o.field(InputValue::new(op, value.clone()));
        }
    } else {
        if kind.ordered() {
            for op in ["gt", "gte", "lt", "lte"] {
                o = o.field(InputValue::new(op, value.clone()));
            }
        }

        if kind == ScalarKind::String {
            for op in ["like", "ilike", "notLike", "notIlike"] {
                o = o.field(InputValue::new(op, TypeRef::named(TypeRef::STRING)));
            }
        }
    }

    o.field(InputValue::new("AND", TypeRef::named_nn_list(&name)))
        .field(InputValue::new("OR", TypeRef::named_nn_list(&name)))
        .field(InputValue::new("NOT", TypeRef::named(&name)))
}

/// The arguments of a field returning rows of the type `target`.
pub(super) fn list_inputs(target: &str, many: bool, search: bool) -> Vec<InputValue> {
    let mut inputs = vec![
        InputValue::new("where", TypeRef::named(where_name(target))),
        InputValue::new("orderBy", TypeRef::named(order_name(target))),
    ];

    if many {
        inputs.push(InputValue::new("limit", TypeRef::named(TypeRef::INT)));
        inputs.push(InputValue::new("offset", TypeRef::named(TypeRef::INT)));

        if search {
            inputs.push(InputValue::new("search", TypeRef::named(search_name(target))));
        }
    }

    inputs
}

pub(super) fn where_input(meta: &Meta, m: &ModelMeta, names: &Names, type_name: &str) -> InputObject {
    let name = where_name(type_name);
    let mut o = InputObject::new(&name);
    for c in &m.columns {
        o = o.field(InputValue::new(c.name.clone(), TypeRef::named(scalar_filter_name(meta, c.kind, c.list))));
    }

    for r in m.relations.iter().filter(|r| !r.name.starts_with("__")) {
        if let Some(t) = names.ty(r.target) {
            o = o.field(InputValue::new(r.name.clone(), TypeRef::named(where_name(t))));
        }
    }

    o.field(InputValue::new("AND", TypeRef::named_nn_list(&name)))
        .field(InputValue::new("OR", TypeRef::named_nn_list(&name)))
        .field(InputValue::new("NOT", TypeRef::named(&name)))
}

pub(super) fn order_input(m: &ModelMeta, type_name: &str) -> InputObject {
    let mut o = InputObject::new(order_name(type_name));
    for c in &m.columns {
        o = o.field(InputValue::new(c.name.clone(), TypeRef::named("SortingParameter")));
    }

    o
}
