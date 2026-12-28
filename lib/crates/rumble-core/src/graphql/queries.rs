//! The generated list, single and count queries and how they read.

use std::sync::Arc;

use async_graphql::dynamic::{Field, FieldFuture, FieldValue, InputValue, ResolverContext, SubscriptionField, TypeRef};
use async_graphql::{SelectionField, Value as Gql};
use toasty_core::schema::app::ModelId;

use super::inputs::{list_inputs, where_name};
use super::subscription::{Ask, Run, subscription};
use super::{CountConfig, Names, QueryConfig, RowRef, gql_err, plural, rows_value, session, singular};
use crate::Error;
use crate::loader::{ListArgs, Row};
use crate::meta::{Meta, ModelMeta, ScalarKind};
use crate::session::Session;

/// The fields one `query()` adds: the list and single query, and both
/// again as query subscriptions.
pub(super) struct ModelQueries {
    pub list: Field,
    pub single: Field,
    pub list_subscription: SubscriptionField,
    pub single_subscription: SubscriptionField,
}

pub(super) fn model_queries(meta: &Meta, q: &QueryConfig, names: &Names) -> Result<ModelQueries, Error> {
    let m = meta.model(q.model);
    let type_name = names
        .ty(q.model)
        .ok_or_else(|| Error::new(format!("`{}` needs an object type before it gets a query", m.name)))?;

    let (list_name, single_name) = query_names(meta, q)?;

    let searchable = names.search.contains_key(&q.model);
    let list_description = format!("List all {list_name}");
    let single_description = format!("Get a single {} by its id", singular(&m.name));

    let inputs = || list_inputs(type_name, true, searchable).into_iter();
    let list = inputs().fold(list_query(q, &list_name, type_name), Field::argument);
    let list_subscription = inputs().fold(list_subscription(q, &list_name, type_name), SubscriptionField::argument);

    let pk: Vec<String> = m.primary_key.iter().map(|i| m.column_by_index(*i).unwrap().name.clone()).collect();
    let not_found: Arc<str> = format!("{single_name} not found").into();
    let mut single = single_query(q, &single_name, type_name, pk.clone(), not_found.clone());
    let mut single_subscription = single_subscription(q, &single_name, type_name, pk.clone(), not_found);
    for name in pk {
        let argument = || InputValue::new(name.clone(), key_type(m, &name));
        single = single.argument(argument());
        single_subscription = single_subscription.argument(argument());
    }

    Ok(ModelQueries {
        list: list.description(&list_description),
        list_subscription: list_subscription.description(format!("{list_description}, again whenever they change")),
        single: single.description(&single_description),
        single_subscription: single_subscription
            .description(format!("{single_description}, again whenever it changes")),
    })
}

/// The type of the argument for a key: an `ID`, whose values are texts and
/// numbers, or what else the column is.
fn key_type(m: &ModelMeta, name: &str) -> TypeRef {
    match m.column(name).map(|c| c.kind) {
        Some(ScalarKind::Boolean) => TypeRef::named_nn(TypeRef::BOOLEAN),
        _ => TypeRef::named_nn(TypeRef::ID),
    }
}

/// What the list and the single query are called.
pub(super) fn query_names(meta: &Meta, q: &QueryConfig) -> Result<(String, String), Error> {
    let name = &meta.model(q.model).name;
    let list = q.list_name.clone().unwrap_or_else(|| plural(name));
    let single = q.single_name.clone().unwrap_or_else(|| singular(name));
    if list == single {
        return Err(Error::new(format!(
            "`{name}` has the same plural and singular name; set the query names explicitly"
        )));
    }

    Ok((list, single))
}

fn list_query(q: &QueryConfig, name: &str, type_name: &str) -> Field {
    let (model, action) = (q.model, q.list_action.clone());

    Field::new(name, TypeRef::named_nn_list_nn(type_name), move |ctx| {
        let action = action.clone();

        FieldFuture::new(async move {
            let session = session(&ctx)?;
            let rows = read_list(session, model, ctx.field(), action.as_deref()).await?;
            Ok(Some(rows_value(rows)))
        })
    })
}

fn list_subscription(q: &QueryConfig, name: &str, type_name: &str) -> SubscriptionField {
    let (model, action) = (q.model, q.list_action.clone());

    SubscriptionField::new(name, TypeRef::named_nn_list_nn(type_name), move |ctx| {
        let (run_action, ask_action) = (action.clone(), action.clone());
        let run: Run = Arc::new(move |session, field| {
            let action = run_action.clone();

            Box::pin(async move {
                let rows = read_list(&session, model, field, action.as_deref()).await?;
                Ok((rows_value(rows.clone()), rows))
            })
        });

        let ask: Ask = Arc::new(move |session, field, keys| {
            let action = ask_action.clone();

            Box::pin(async move {
                // when unsure, run again
                may_enter(&session, model, field, action.as_deref(), &keys).await.unwrap_or(true)
            })
        });

        subscription(ctx, model, None, run, Some(ask))
    })
}

fn single_query(q: &QueryConfig, name: &str, type_name: &str, pk: Vec<String>, not_found: Arc<str>) -> Field {
    let (model, action) = (q.model, q.read_action.clone());

    Field::new(name, TypeRef::named_nn(type_name), move |ctx| {
        let (pk, not_found, action) = (pk.clone(), not_found.clone(), action.clone());

        FieldFuture::new(async move {
            let session = session(&ctx)?;
            let key = single_key(session, model, &pk, &ctx)?;
            let row = read_single(session, model, key, ctx.field(), action.as_deref()).await?;
            let row = row.ok_or_else(|| gql_err(Error::not_found(&*not_found)))?;
            Ok(Some(FieldValue::owned_any(RowRef(row))))
        })
    })
}

fn single_subscription(
    q: &QueryConfig,
    name: &str,
    type_name: &str,
    pk: Vec<String>,
    not_found: Arc<str>,
) -> SubscriptionField {
    let (model, action) = (q.model, q.read_action.clone());

    SubscriptionField::new(name, TypeRef::named_nn(type_name), move |ctx| {
        let (not_found, action) = (not_found.clone(), action.clone());
        let key = session(&ctx).and_then(|s| single_key(s, model, &pk, &ctx));
        let watched = key.as_ref().ok().map(|k| crate::loader::key_text(k)).unwrap_or_default();
        let run: Run = Arc::new(move |session, field| {
            let (key, not_found, action) = (key.clone(), not_found.clone(), action.clone());

            Box::pin(async move {
                let row = read_single(&session, model, key?, field, action.as_deref()).await?;
                let row = row.ok_or_else(|| gql_err(Error::not_found(&*not_found)))?;
                Ok((FieldValue::owned_any(RowRef(row.clone())), vec![row]))
            })
        });

        subscription(ctx, model, Some(watched), run, None)
    })
}

pub(crate) fn count_name(meta: &Meta, c: &CountConfig) -> String {
    c.name.clone().unwrap_or_else(|| format!("{}Count", plural(&meta.model(c.model).name)))
}

/// `postsCount(where)`: how many rows the caller may see.
pub(super) fn count_query(meta: &Meta, c: &CountConfig, names: &Names) -> Field {
    let model = c.model;
    let (guard, action) = (c.is_allowed.clone(), c.list_action.clone());
    let field = Field::new(count_name(meta, c), TypeRef::named_nn(TypeRef::INT), move |ctx| {
        let (guard, action) = (guard.clone(), action.clone());

        FieldFuture::new(async move {
            let session = session(&ctx)?;
            if let Some(allowed) = guard
                && !allowed(session.caller()).await.map_err(gql_err)?
            {
                return Err(gql_err(Error::forbidden("Not allowed")));
            }

            let args = session.list_args(model, &ctx.field().arguments()?, action.as_deref()).await.map_err(gql_err)?;
            let n = session.count(model, args.filter, action.as_deref()).await.map_err(gql_err)?;
            Ok(Some(FieldValue::value(Gql::from(n as i64))))
        })
    });

    match names.ty(model) {
        Some(type_name) => field.argument(InputValue::new("where", TypeRef::named(where_name(type_name)))),
        None => field,
    }
}

async fn read_list<'a>(
    session: &Session,
    model: ModelId,
    field: SelectionField<'a>,
    action: Option<&str>,
) -> Result<Vec<Arc<Row>>, async_graphql::Error> {
    let action = action.unwrap_or(&session.shared.read_action);
    let args = session.list_args(model, &field.arguments()?, Some(action)).await.map_err(gql_err)?;
    session.read_as(model, args, Some(&field), action).await.map_err(gql_err)
}

/// Whether a row of `model` with one of `keys` passes the list query's
/// filter and the caller's abilities, so it can enter the list.
async fn may_enter(
    session: &Session,
    model: ModelId,
    field: SelectionField<'_>,
    action: Option<&str>,
    keys: &[String],
) -> Result<bool, Error> {
    let m = session.meta().model(model);
    let keys: Option<Vec<_>> = keys.iter().map(|k| parse_key(session.meta(), m, k)).collect();
    // an unreadable key may mean any row, as may a change without keys
    let Some(keys) = keys.filter(|keys| !keys.is_empty()) else { return Ok(true) };

    let action = action.unwrap_or(&session.shared.read_action);
    let arguments = field.arguments().map_err(|e| Error::new(e.message))?;
    let args = session.list_args(model, &arguments, Some(action)).await?;
    let filter = crate::filter::and(vec![
        args.filter.unwrap_or_else(crate::filter::always),
        crate::loader::key_filter(model, &m.primary_key, keys),
    ]);

    Ok(session.count(model, Some(filter), Some(action)).await? > 0)
}

/// A key as changes name it (see [`crate::pubsub::key_text`]), as values.
fn parse_key(meta: &Meta, m: &crate::meta::ModelMeta, key: &str) -> Option<Vec<toasty_core::stmt::Value>> {
    let parts: Vec<String> =
        if m.primary_key.len() == 1 { vec![key.to_owned()] } else { serde_json::from_str(key).ok()? };

    if parts.len() != m.primary_key.len() {
        return None;
    }

    m.primary_key
        .iter()
        .zip(parts)
        .map(|(i, part)| {
            let c = m.column_by_index(*i)?;
            let text = serde_json::Value::String(part.clone());
            c.from_json(meta, &text).ok().or_else(|| c.from_json(meta, &serde_json::from_str(&part).ok()?).ok())
        })
        .collect()
}

fn single_key(
    session: &Session,
    model: ModelId,
    pk: &[String],
    ctx: &ResolverContext<'_>,
) -> Result<Vec<toasty_core::stmt::Value>, async_graphql::Error> {
    let mut key = Vec::new();
    for name in pk {
        let v = ctx.args.try_get(name)?;
        key.push(crate::loader::column_value(session.meta(), model, name, v.as_value()).map_err(gql_err)?);
    }

    Ok(key)
}

async fn read_single<'a>(
    session: &Session,
    model: ModelId,
    key: Vec<toasty_core::stmt::Value>,
    field: SelectionField<'a>,
    action: Option<&str>,
) -> Result<Option<Arc<Row>>, async_graphql::Error> {
    let action = action.unwrap_or(&session.shared.read_action);
    let filter = crate::loader::key_filter(model, &session.meta().model(model).primary_key, vec![key]);
    let args = ListArgs { filter: Some(filter), ..Default::default() };
    session.read_first(model, args, Some(&field), action).await.map_err(gql_err)
}
