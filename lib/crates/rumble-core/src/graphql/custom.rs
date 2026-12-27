//! The host's own fields: their arguments, resolvers and results.

use std::sync::Arc;

use async_graphql::dynamic::{
    Field, FieldFuture, FieldValue, InputValue, ObjectAccessor, SubscriptionField, SubscriptionFieldFuture, TypeRef,
};
use async_graphql::{Error as GqlError, SelectionField, Value as Gql};
use futures_util::{Stream, StreamExt};
use serde_json::Value as Json;

use super::{
    CustomField, Names, Output, ResolveParams, RowRef, SubscriptionDef, gql_err, row, rows_value, session, type_ref,
};
use crate::types::Types;
use crate::{Error, Session};

/// A custom field's arguments as JSON, each parsed by its type.
fn custom_args(args: &ObjectAccessor<'_>, arg_types: &[(String, String)], types: &Types) -> Result<Json, GqlError> {
    let mut map = match Gql::Object(args.as_index_map().clone()).into_json()? {
        Json::Object(map) => map,
        _ => Default::default(),
    };

    for (name, ty) in arg_types {
        if let Some(v) = map.remove(name) {
            map.insert(name.clone(), types.parse(ty, v).map_err(gql_err)?);
        }
    }

    Ok(Json::Object(map))
}

/// A host resolver's result as the field's value: a GraphQL type's value,
/// or rows read again through the caller's abilities.
async fn custom_output(
    session: &Session,
    output: &Output,
    types: &Types,
    result: Json,
    field: SelectionField<'_>,
) -> Result<Option<FieldValue<'static>>, GqlError> {
    let (model, list) = match output {
        Output::Type(ty) => return types.output(ty, result).map_err(gql_err),
        Output::Model { model, list, .. } => (*model, *list),
    };

    let items: Vec<Json> = match result {
        Json::Null => vec![],
        Json::Array(items) if list => items,
        other => vec![other],
    };

    let keys = items.iter().map(|i| session.key_of_json(model, i)).collect::<Result<Vec<_>, _>>().map_err(gql_err)?;
    let rows = session.read_by_keys(model, keys, Some(&field)).await.map_err(gql_err)?;
    if list {
        Ok(Some(rows_value(rows)))
    } else {
        Ok(rows.into_iter().next().map(|r| FieldValue::owned_any(RowRef(r))))
    }
}

fn with_args<F: FieldLike>(
    mut field: F,
    args: &[(String, String)],
    arg_descriptions: &[(String, String)],
    description: &Option<String>,
) -> F {
    for (name, ty) in args {
        let mut input = InputValue::new(name.clone(), type_ref(ty));
        if let Some((_, text)) = arg_descriptions.iter().find(|(n, _)| n == name) {
            input = input.description(text.clone());
        }

        field = field.arg(input);
    }

    match description {
        Some(d) => field.describe(d.clone()),
        None => field,
    }
}

/// Query and subscription fields alike.
trait FieldLike: Sized {
    fn arg(self, input: InputValue) -> Self;
    fn describe(self, text: String) -> Self;
}

impl FieldLike for Field {
    fn arg(self, input: InputValue) -> Self {
        self.argument(input)
    }

    fn describe(self, text: String) -> Self {
        self.description(text)
    }
}

impl FieldLike for SubscriptionField {
    fn arg(self, input: InputValue) -> Self {
        self.argument(input)
    }

    fn describe(self, text: String) -> Self {
        self.description(text)
    }
}

/// Builds a field calling a host resolver.
pub(super) fn custom_field(def: &CustomField, names: &Names, on_object: bool) -> Result<Field, Error> {
    let ty = output_type(&def.output, names)?;
    let resolve = def.resolve.clone();
    let output = def.output.clone();
    let types = names.host_types.clone();
    let arg_types = def.args.clone();
    let field = Field::new(def.name.clone(), ty, move |ctx| {
        let (resolve, output, types, arg_types) = (resolve.clone(), output.clone(), types.clone(), arg_types.clone());

        FieldFuture::new(async move {
            let session = session(&ctx)?.clone();
            let row = if on_object { Some(row(&ctx)?.0.clone()) } else { None };
            let args = custom_args(&ctx.args, &arg_types, &types)?;
            session.context_dependent();

            let result = resolve(ResolveParams { session: session.clone(), row, args }).await.map_err(gql_err)?;

            custom_output(&session, &output, &types, result, ctx.field()).await
        })
    });

    Ok(with_args(field, &def.args, &def.arg_descriptions, &def.description))
}

/// Builds a subscription field streaming a host's events.
pub(super) fn subscription_field(def: &SubscriptionDef, names: &Names) -> Result<SubscriptionField, Error> {
    let ty = output_type(&def.output, names)?;
    let subscribe = def.subscribe.clone();
    let output = Arc::new(def.output.clone());
    let types = names.host_types.clone();
    let arg_types = def.args.clone();
    let field = SubscriptionField::new(def.name.clone(), ty, move |ctx| {
        let (subscribe, output, types, arg_types) =
            (subscribe.clone(), output.clone(), types.clone(), arg_types.clone());

        SubscriptionFieldFuture::new(async move {
            let session = session(&ctx)?.clone();
            let field = ctx.ctx.field();
            let args = custom_args(&ctx.args, &arg_types, &types)?;
            session.context_dependent();

            let events = subscribe(ResolveParams { session: session.clone(), row: None, args });

            let results = events.enumerate().then(move |(index, event)| {
                let (session, output, types) = (session.clone(), output.clone(), types.clone());

                async move {
                    if index > 0 {
                        session.renew().await.map_err(gql_err)?;
                    }

                    let value = event.map_err(gql_err)?;
                    Ok(custom_output(&session, &output, &types, value, field).await?.unwrap_or(FieldValue::NULL))
                }
            });

            // a failed event (a revoked context, too) ends the stream
            Ok(until_failed(results))
        })
    });

    Ok(with_args(field, &def.args, &def.arg_descriptions, &def.description))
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

            match (list, nullable) {
                (true, false) => TypeRef::named_nn_list_nn(name),
                (true, true) => TypeRef::named_nn_list(name),
                (false, false) => TypeRef::named_nn(name),
                (false, true) => TypeRef::named(name),
            }
        }
    })
}
