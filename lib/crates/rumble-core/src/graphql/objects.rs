//! The object types of the exposed models.

use std::sync::Arc;

use async_graphql::ErrorExtensions;
use async_graphql::dynamic::{Field, FieldFuture, FieldValue, Object, TypeRef};

use super::custom::{FieldOf, custom_field};
use super::inputs::list_inputs;
use super::{Names, ObjectConfig, RowRef, gql_err, is_generated, row, rows_value, session, singular};
use crate::Error;
use crate::errors_ext::UNREADABLE;
use crate::loader::{Related, response_name};
use crate::meta::{ColumnMeta, Meta, ModelMeta, RelationMeta, ScalarKind};
use crate::types::Types;
use crate::value::{has_null_item, json_to_gql, to_gql_as};

pub(super) fn object_type(
    meta: &Arc<Meta>,
    m: &ModelMeta,
    config: &ObjectConfig,
    names: &Names,
) -> Result<Object, Error> {
    let generated = |name: &str| is_generated(name, config);

    let mut object = Object::new(&config.type_name);
    for column in m.columns.iter().filter(|c| generated(&c.name)) {
        object = object.field(column_field(meta, column, &config.type_name, &names.host_types));
    }

    for relation in m.relations.iter().filter(|r| generated(&r.name)) {
        if let Some(target) = names.ty(relation.target) {
            object = object.field(relation_field(m, relation, target, &config.type_name, names));
        }
    }

    for def in &config.fields {
        object = object.field(custom_field(def, names, FieldOf::Object)?);
    }

    Ok(object)
}

fn column_field(meta: &Arc<Meta>, column: &ColumnMeta, type_name: &str, types: &Arc<Types>) -> Field {
    let (meta, types, c) = (meta.clone(), types.clone(), column.clone());
    let ty = column_type(&meta, column);
    let ty_name = ty.to_string();
    let serializes = column.scalar.as_ref().is_some_and(|scalar| scalar.serialize.is_some());
    let denied: Arc<str> = format!("Not allowed to read `{}` of this {type_name}", column.name).into();

    // synchronous: column values are already in the row
    Field::new(column.name.clone(), ty, move |ctx| {
        let row = match row(&ctx) {
            Ok(r) => &r.0,
            Err(e) => return failed(e),
        };

        if row.is_hidden(c.index) {
            return if c.nullable { FieldFuture::Value(None) } else { failed(unreadable(Error::forbidden(&*denied))) };
        }

        // no value rather than a null one, which lists refuse
        let value = c.unwrap(&row.values[c.index]);
        if has_null_item(value) {
            return failed(unreadable(Error::new(format!("an item of `{}` is null", c.name))));
        }

        FieldFuture::Value(match c.kind {
            _ if value.is_null() => None,
            ScalarKind::Embedded(_) | ScalarKind::Enum(_) => {
                match c.to_json(&meta, value).and_then(|json| types.output(&ty_name, json)) {
                    Ok(value) => value,
                    Err(e) => return failed(gql_err(e)),
                }
            }
            // complete with that, `types.output` would serialize it again
            _ if serializes => match c.to_json(&meta, value).and_then(json_to_gql) {
                Ok(value) => Some(FieldValue::value(value)),
                Err(e) => return failed(gql_err(e)),
            },
            kind => match to_gql_as(value, kind) {
                Ok(value) => Some(FieldValue::value(value)),
                Err(e) => return failed(unreadable(e)),
            },
        })
    })
}

fn relation_field(m: &ModelMeta, relation: &RelationMeta, target: &str, type_name: &str, names: &Names) -> Field {
    let rel = relation.clone();
    let denied: Arc<str> = format!("Not allowed to read `{}` of this {type_name}", relation.name).into();
    let mut field = Field::new(relation.name.clone(), relation_type(target, relation), move |ctx| {
        let (rel, denied) = (rel.clone(), denied.clone());

        FieldFuture::new(async move {
            let parent = &row(&ctx)?.0;
            let field = ctx.field();
            let key = response_name(&field);
            let related = match parent.related.get(key) {
                Some(r) => r.clone(),
                None => {
                    // not planned ahead (e.g. a row from a custom field): load it alone
                    let session = session(&ctx)?;
                    let mut rows = [(**parent).clone()];
                    session.load_relation(&rel, &mut rows, &field).await.map_err(gql_err)?;
                    let [mut row] = rows;
                    row.related.remove(key).expect("the relation was loaded")
                }
            };

            Ok(match related {
                Related::Many(rows) => Some(rows_value(rows)),
                Related::One(None) if !rel.nullable => return Err(unreadable(Error::forbidden(&*denied))),
                Related::One(row) => row.map(|r| FieldValue::owned_any(RowRef(r))),
            })
        })
    });

    for input in list_inputs(target, relation.many, names.search.contains_key(&relation.target)) {
        field = field.argument(input);
    }

    field.description(format!("Get the {} related to this {}", relation.name, singular(&m.name)))
}

pub(super) fn column_type(meta: &Meta, c: &ColumnMeta) -> TypeRef {
    let t = c.type_name(meta);
    match (c.list, c.nullable) {
        (true, true) => TypeRef::named_nn_list(t),
        (true, false) => TypeRef::named_nn_list_nn(t),
        (false, true) => TypeRef::named(t),
        (false, false) => TypeRef::named_nn(t),
    }
}

fn relation_type(target: &str, relation: &RelationMeta) -> TypeRef {
    if relation.many {
        TypeRef::named_nn_list_nn(target)
    } else if relation.nullable {
        TypeRef::named(target)
    } else {
        TypeRef::named_nn(target)
    }
}

/// The error of a field that can't show its value. REST and MCP leave the field
/// out and answer the rest.
pub(super) fn unreadable(e: Error) -> async_graphql::Error {
    gql_err(e).extend_with(|_, ext| ext.set(UNREADABLE, true))
}

fn failed<'a>(e: async_graphql::Error) -> FieldFuture<'a> {
    FieldFuture::new(async move { Err::<Option<FieldValue>, _>(e) })
}
