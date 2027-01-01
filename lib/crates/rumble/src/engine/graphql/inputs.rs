//! The input types: filters, order and search.

use std::collections::HashMap;

use async_graphql::dynamic::{Enum, InputObject, InputValue, TypeRef};
use toasty_core::schema::app::ModelId;

use super::embedded::embedded_types;
use super::{Names, SchemaConfig, SearchColumns, is_internal};
use crate::engine::Error;
use crate::engine::meta::{ColumnMeta, EmbeddedShape, Meta, ModelMeta, ScalarKind};

/// The searchable columns per model, for the models that have search.
pub(crate) fn search_columns(meta: &Meta, config: &SchemaConfig) -> Result<HashMap<ModelId, Vec<usize>>, Error> {
    if config.search.is_none() {
        return no_columns_named(meta, config).map(|()| HashMap::new());
    }

    let mut out = HashMap::new();

    for object in &config.objects {
        let m = meta.model(object.model);
        let columns = match &object.search {
            SearchColumns::Off => vec![],
            SearchColumns::Text => shown(m).filter(|c| is_searchable(c)).map(|c| c.index).collect(),
            SearchColumns::Only(names) => named_search_columns(m, names)?,
        };

        if !columns.is_empty() {
            out.insert(object.model, columns);
        }
    }

    Ok(out)
}

/// Search is off: naming the columns of an object would do nothing.
fn no_columns_named(meta: &Meta, config: &SchemaConfig) -> Result<(), Error> {
    let named = config.objects.iter().find(|object| matches!(object.search, SearchColumns::Only(_)));
    let Some(object) = named else { return Ok(()) };
    let name = &meta.model(object.model).name;
    Err(Error::new(format!(
        "search on `{name}` names columns, but search is off; turn it on with `search: true` (Rust: `.search(true)`)"
    )))
}

fn is_searchable(column: &ColumnMeta) -> bool {
    column.text && !column.list
}

fn named_search_columns(m: &ModelMeta, names: &[String]) -> Result<Vec<usize>, Error> {
    if names.is_empty() {
        return Err(Error::new(format!("search on `{}` names no columns; turn it off instead", m.name)));
    }

    let searchable = |name: &String| match m.column(name) {
        Some(column) if is_searchable(column) => Ok(column.index),
        Some(_) => Err(Error::new(format!("search on `{}` names `{name}`, which is not a text column", m.name))),
        None => Err(Error::new(format!("search on `{}` names `{name}`, which it does not have", m.name))),
    };

    names.iter().map(searchable).collect()
}

/// The input types that name the columns of an object type.
pub(crate) fn input_names(type_name: &str) -> Vec<String> {
    vec![where_name(type_name), order_name(type_name), search_field_name(type_name)]
}

pub(crate) fn search_name(type_name: &str) -> String {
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

/// The field of an order with what to sort by next.
pub(crate) const THEN: &str = "THEN";

pub(super) fn order_name(type_name: &str) -> String {
    format!("{type_name}OrderInputArgument")
}

fn scalar_filter_name(type_name: &str, list: bool) -> String {
    let array = if list { "Array" } else { "" };
    format!("{type_name}{array}WhereInputArgument")
}

/// The filters of columns: built-in scalars always get one, other column types
/// when used.
pub(super) fn column_filters(meta: &Meta, config: &SchemaConfig) -> Vec<InputObject> {
    let mut filters: Vec<(&str, ScalarKind, bool)> =
        ScalarKind::BUILT_IN.iter().map(|k| (meta.type_name(*k), *k, false)).collect();

    let embedded = embedded_types(meta, config).into_iter().flat_map(|i| meta.embedded[i].filterable());
    let columns = config.objects.iter().flat_map(|object| shown(meta.model(object.model)));
    for c in columns.chain(embedded) {
        let filter = (c.type_name(meta), c.kind, c.list);
        if !matches!(c.kind, ScalarKind::Embedded(_)) && !filters.contains(&filter) {
            filters.push(filter);
        }
    }

    filters.into_iter().map(|(type_name, kind, list)| scalar_filter(type_name, kind, list)).collect()
}

/// The input object filtering one scalar (or array) column of the type `t`.
fn scalar_filter(t: &str, kind: ScalarKind, list: bool) -> InputObject {
    let name = scalar_filter_name(t, list);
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

    combinable(o)
}

/// A filter with the operators that combine it with others of its kind.
pub(super) fn combinable(filter: InputObject) -> InputObject {
    let name = filter.type_name().to_owned();
    filter
        .field(InputValue::new("AND", TypeRef::named_nn_list(&name)))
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

/// The columns clients may know of.
fn shown(m: &ModelMeta) -> impl Iterator<Item = &ColumnMeta> {
    m.columns.iter().filter(|column| !is_internal(&column.name))
}

pub(super) fn where_input(meta: &Meta, m: &ModelMeta, names: &Names, type_name: &str) -> InputObject {
    let name = where_name(type_name);
    let mut o = shown(m).filter_map(|c| filter_field(meta, c)).fold(InputObject::new(&name), InputObject::field);

    for r in m.relations.iter().filter(|r| !is_internal(&r.name)) {
        if let Some(t) = names.ty(r.target) {
            o = o.field(InputValue::new(r.name.clone(), TypeRef::named(where_name(t))));
        }
    }

    combinable(o)
}

/// The field that filters by a column. Lists of structs have none.
pub(super) fn filter_field(meta: &Meta, c: &ColumnMeta) -> Option<InputValue> {
    let embedded_list = c.list && matches!(c.kind, ScalarKind::Embedded(_));
    let filter = || TypeRef::named(scalar_filter_name(c.type_name(meta), c.list));
    (!embedded_list).then(|| InputValue::new(c.name.clone(), filter()))
}

pub(super) fn order_input(meta: &Meta, m: &ModelMeta, type_name: &str) -> InputObject {
    order_object(&order_name(type_name), shown(m).filter_map(|c| order_field(meta, c)))
}

/// Sorts by its fields in their order. Not everything that carries JSON keeps
/// the order of keys, so [`THEN`] says it another way.
pub(super) fn order_object(name: &str, fields: impl Iterator<Item = InputValue>) -> InputObject {
    let then = InputValue::new(THEN, TypeRef::named(name))
        .description("Sorts what the other fields leave equal. Says the order where keys may lose theirs");

    fields.fold(InputObject::new(name), InputObject::field).field(then)
}

/// The field that sorts by a column, or by the fields of an embedded struct.
/// Enums with data and lists of structs have none.
pub(super) fn order_field(meta: &Meta, c: &ColumnMeta) -> Option<InputValue> {
    let ty = match c.kind {
        ScalarKind::Embedded(_) if c.list => return None,
        ScalarKind::Embedded(i) => match &meta.embedded[i].shape {
            EmbeddedShape::Struct(_) => order_name(&meta.embedded[i].name),
            EmbeddedShape::Enum { .. } => return None,
        },
        _ => "SortingParameter".into(),
    };

    Some(InputValue::new(c.name.clone(), TypeRef::named(ty)))
}
