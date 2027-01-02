//! The host's own fields: their arguments, resolvers and results.

use std::sync::Arc;

use async_graphql::dynamic::{
    Field, FieldFuture, FieldValue, ObjectAccessor, SubscriptionField, SubscriptionFieldFuture, TypeRef,
};
use async_graphql::{Error as GqlError, SelectionField, Value as Gql};
use futures_util::{Stream, StreamExt};
use serde_json::Value as Json;

use super::objects::unreadable;
use super::{
    CustomField, Names, Output, ResolveParams, RowRef, SubscriptionDef, gql_err, output_ref, row, rows_value, session,
    type_ref,
};
use crate::engine::loader::response_name;
use crate::engine::types::{TypedName, Types, described};
use crate::engine::{Error, Resolved, Selection, Session};

/// A custom field's arguments as JSON, each parsed by its type.
fn custom_args(sent: &ObjectAccessor<'_>, args: &[TypedName], types: &Types) -> Result<Json, GqlError> {
    let mut json = Gql::Object(sent.as_index_map().clone()).into_json()?;
    for TypedName { name, ty, .. } in args {
        if let Some(value) = json.get_mut(name) {
            *value = types.parse(ty, value.take()).map_err(gql_err)?;
        }
    }

    Ok(json)
}

/// A host resolver's result as the field's value: a GraphQL type's value,
/// or rows read again through the caller's abilities.
async fn custom_output(
    session: &Session,
    output: &Output,
    types: &Types,
    result: Resolved,
    field: SelectionField<'_>,
) -> Result<Option<FieldValue<'static>>, GqlError> {
    let (model, list, is_nullable) = match output {
        Output::Type(ty) => return types.output(ty, result).map_err(gql_err),
        // no list is something else than an empty one
        Output::Model { nullable: true, .. } if result.is_null() => return Ok(None),
        Output::Model { model, list, nullable } => (*model, *list, *nullable),
    };

    let items: Vec<Json> = match result.into_json().map_err(gql_err)? {
        Json::Null => vec![],
        Json::Array(items) if list => items,
        other => vec![other],
    };

    let keys = items.iter().map(|i| session.key_of_json(model, i)).collect::<Result<Vec<_>, _>>().map_err(gql_err)?;
    let rows = session.read_returned(model, keys, &field).await.map_err(gql_err)?;
    if list {
        return Ok(Some(rows_value(rows)));
    }

    match rows.into_iter().next() {
        Some(row) => Ok(Some(FieldValue::owned_any(RowRef(row)))),
        None if is_nullable => Ok(None),
        // it may be gone as well, which is not the caller's to know
        None => Err(unreadable(Error::forbidden(format!(
            "Not allowed to read this `{}`",
            session.meta().model(model).name
        )))),
    }
}

/// The type a custom field is on.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum FieldOf {
    Query,
    Mutation,
    Object,
}

/// Builds a field calling a host resolver.
pub(super) fn custom_field(def: &CustomField, names: &Names, on: FieldOf) -> Result<Field, Error> {
    let ty = output_type(&def.output, names)?;
    let shared = Arc::new((def.clone(), names.host_types.clone()));
    let field = Field::new(&def.name, ty, move |ctx| {
        let shared = shared.clone();

        FieldFuture::new(async move {
            let (def, types) = &*shared;
            let session = session(&ctx)?.clone();
            let row = if on == FieldOf::Object { Some(row(&ctx)?.0.clone()) } else { None };
            let args = custom_args(&ctx.args, &def.args, types)?;
            session.mark_context_dependent();

            let params =
                ResolveParams { session: session.clone(), row, args, selection: Selection::below(&ctx.field()) };
            let result = (def.resolve)(params).await.map_err(gql_err)?;
            if on == FieldOf::Mutation {
                // it may have changed what the rules of the next field go by
                session.refresh_abilities();
            }

            custom_output(&session, &def.output, types, result, ctx.field()).await
        })
    });

    let field = def.args.iter().map(TypedName::input).fold(field, Field::argument);
    Ok(described!(field, def.description))
}

/// Builds a subscription field streaming a host's events.
pub(super) fn subscription_field(def: &SubscriptionDef, names: &Names) -> Result<SubscriptionField, Error> {
    let ty = output_type(&def.output, names)?;
    let shared = Arc::new((def.clone(), names.host_types.clone()));
    let field = SubscriptionField::new(&def.name, ty, move |ctx| {
        let shared = shared.clone();

        SubscriptionFieldFuture::new(async move {
            let session = session(&ctx)?.clone();
            let field = ctx.ctx.field();
            let (def, types) = &*shared;
            let args = custom_args(&ctx.args, &def.args, types)?;
            session.mark_context_dependent();

            let source = Arc::new(session.for_source());
            let selection = Selection::below(&field);
            let events = (def.subscribe)(ResolveParams { session: source, row: None, args, selection });

            let results = events.then(move |event| {
                let (session, shared) = (session.clone(), shared.clone());

                async move {
                    // also before the first event, which may be long in coming
                    session.renew().await.map_err(gql_err)?;

                    let (def, types) = &*shared;
                    let value = event.map_err(gql_err)?;
                    let output = custom_output(&session, &def.output, types, value, field).await?;
                    if output.is_none() {
                        session.errors.lock().unwrap().note_empty_event(response_name(&field));
                    }

                    Ok(output.unwrap_or(FieldValue::NULL))
                }
            });

            // a failed event (a revoked context, too) ends the stream
            Ok(until_failed(results))
        })
    });

    let field = def.args.iter().map(TypedName::input).fold(field, SubscriptionField::argument);
    Ok(described!(field, def.description))
}

/// The results up to and with the first error.
fn until_failed<T, E>(results: impl Stream<Item = Result<T, E>>) -> impl Stream<Item = Result<T, E>> {
    results.scan(false, |failed, result| {
        let out = (!*failed).then_some(result);
        *failed |= matches!(out, Some(Err(_)));
        futures_util::future::ready(out)
    })
}

fn output_type(output: &Output, names: &Names) -> Result<TypeRef, Error> {
    Ok(match output {
        Output::Type(t) => type_ref(t),
        Output::Model { model, list, nullable } => {
            let name =
                names.ty(*model).ok_or_else(|| Error::new("a custom field returns a model that has no object type"))?;

            output_ref(name, *list, *nullable)
        }
    })
}
