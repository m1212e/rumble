//! The GraphQL schema: one object type per exposed model, list, single and
//! count queries, where and order inputs, and the host's custom fields.

use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::dynamic::{Enum, FieldValue, Object, ResolverContext, Scalar, Schema, Subscription, TypeRef};
use async_graphql::{ServerError, Value as Gql};
use toasty_core::schema::app::ModelId;

use self::custom::{FieldOf, custom_field, subscription_field};
use self::inputs::{column_filters, order_input, search_types, where_input};
use self::objects::object_type;
use crate::Error;
use crate::errors_ext::SUBSCRIPTION;
use crate::loader::Row;
use crate::meta::Meta;
use crate::session::Session;
use crate::time_text::{is_date, is_time};

mod config;
mod custom;
mod embedded;
mod inputs;
mod names;
mod objects;
mod queries;
mod subscription;
mod watch;

pub use config::*;
pub(crate) use inputs::{THEN, input_names, search_columns};
pub(crate) use names::{SchemaTypes, enum_scalars};
pub(crate) use queries::count_name;
pub(crate) use watch::models_read;

/// A loaded row as a GraphQL parent value.
#[derive(Clone)]
pub struct RowRef(pub Arc<Row>);

pub fn plural(name: &str) -> String {
    pluralizer::pluralize(name, 2, false)
}

pub fn singular(name: &str) -> String {
    pluralizer::pluralize(name, 1, false)
}

pub fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// A Rust name in the case GraphQL uses: `author_id` as `authorId`. Names in
/// camel case stay as they are.
pub fn camel_case(name: &str) -> String {
    let mut words = name.split('_').filter(|word| !word.is_empty());
    let first = words.next().unwrap_or_default().to_owned();
    words.fold(first, |name, word| name + &upper_first(word))
}

/// Parses `[String!]!` style type names.
pub fn type_ref(ty: &str) -> TypeRef {
    let ty = ty.trim();
    if let Some(inner) = ty.strip_suffix('!') {
        return TypeRef::NonNull(Box::new(type_ref(inner)));
    }

    if let Some(inner) = ty.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        return TypeRef::List(Box::new(type_ref(inner)));
    }

    TypeRef::Named(ty.to_string().into())
}

/// Marks internal errors so [`crate::Engine::execute`] can mask them.
pub(crate) const INTERNAL: &str = "rumbleInternal";

/// The error of a read whose row does not exist, or not for the caller.
fn is_not_found(e: &async_graphql::Error) -> bool {
    e.extensions.as_ref().and_then(|ext| ext.get("code")) == Some(&Gql::from(crate::ErrorCode::NotFound.name()))
}

pub(crate) fn gql_err(e: Error) -> async_graphql::Error {
    use async_graphql::ErrorExtensions;

    let mut err = async_graphql::Error::new(e.message().to_string());
    if e.is_internal() {
        err = err.extend_with(|_, ext| {
            ext.set(INTERNAL, true);
            ext.set("code", crate::error::INTERNAL_SERVER_ERROR);
        });
    }

    if let Some(code) = e.code() {
        err = err.extend_with(|_, ext| ext.set("code", code.name()));
    }

    err
}

/// The error as one of a whole response, which no field caused.
pub(crate) fn server_error(e: Error) -> ServerError {
    let mut error = gql_err(e).into_server_error(Default::default());
    error.locations.clear();
    error
}

fn session<'a>(ctx: &ResolverContext<'a>) -> Result<&'a Arc<Session>, async_graphql::Error> {
    ctx.ctx.data::<Arc<Session>>()
}

/// Whether a column or relation of this name gets a field: one of the app
/// replaces it, and `__` is reserved.
fn is_generated(name: &str, config: &ObjectConfig) -> bool {
    !name.starts_with("__") && !config.fields.iter().any(|field| field.name == name)
}

fn row<'a>(ctx: &ResolverContext<'a>) -> Result<&'a RowRef, async_graphql::Error> {
    ctx.parent_value.try_downcast_ref::<RowRef>()
}

fn rows_value(rows: Vec<Arc<Row>>) -> FieldValue<'static> {
    FieldValue::list(rows.into_iter().map(|r| FieldValue::owned_any(RowRef(r))))
}

struct Names {
    types: HashMap<ModelId, String>,
    host_types: Arc<crate::types::Types>,
    search: HashMap<ModelId, Vec<usize>>,
}

impl Names {
    fn ty(&self, model: ModelId) -> Option<&str> {
        self.types.get(&model).map(|s| s.as_str())
    }
}

pub(crate) fn build(meta: Arc<Meta>, config: &SchemaConfig) -> Result<Schema, Error> {
    let names = Names {
        types: config.objects.iter().map(|o| (o.model, o.type_name.clone())).collect(),
        search: search_columns(&meta, config)?,
        host_types: Arc::new(embedded::with_embedded_types(&meta, config)?),
    };

    names::check(&meta, config, &names)?;

    let has_mutation = !config.mutation_fields.is_empty();
    let has_subscription = !config.queries.is_empty() || !config.subscription_fields.is_empty();
    let types = SchemaTypes::new(Schema::build(
        "Query",
        has_mutation.then_some("Mutation"),
        has_subscription.then_some(SUBSCRIPTION),
    ));

    let types = add_shared_types(types, &meta, config, &names)?;
    let types = add_model_types(types, &meta, config, &names)?;

    let mut query = Object::new("Query");
    let mut subscription = Subscription::new(SUBSCRIPTION);
    for q in &config.queries {
        let fields = queries::model_queries(&meta, q, &names)?;
        query = query.field(fields.list).field(fields.single);
        subscription = subscription.field(fields.list_subscription).field(fields.single_subscription);
    }

    for c in &config.counts {
        query = query.field(queries::count_query(&meta, c, &names));
    }

    for def in &config.query_fields {
        query = query.field(custom_field(def, &names, FieldOf::Query)?);
    }

    if config.queries.is_empty() && config.counts.is_empty() && config.query_fields.is_empty() {
        return Err(Error::new(
            "the schema has no queries; GraphQL needs at least one (add one with query() or queryField())",
        ));
    }

    for def in &config.subscription_fields {
        subscription = subscription.field(subscription_field(def, &names)?);
    }

    let mut mutation = Object::new("Mutation");
    for def in &config.mutation_fields {
        mutation = mutation.field(custom_field(def, &names, FieldOf::Mutation)?);
    }

    let others = [has_subscription.then(|| subscription.into()), has_mutation.then(|| mutation.into())];
    let mut builder = types.with_roots(query, others);

    if !config.limits.introspection {
        builder = builder.disable_introspection().disable_suggestions();
    }

    builder
        .extension(crate::document::Phases)
        .extension(crate::errors_ext::ErrorPath)
        .finish()
        .map_err(|e| Error::new(format!("invalid schema: {e}")))
}

/// The built-in scalars, the host's own types, the database enums and the
/// filter inputs of every column type in use.
fn add_shared_types(
    types: SchemaTypes,
    meta: &Meta,
    config: &SchemaConfig,
    names: &Names,
) -> Result<SchemaTypes, Error> {
    let own = "a type of rumble";
    let mut types = types
        .add(Enum::new("SortingParameter").item("asc").item("desc"), own)?
        .add(Scalar::new("JSON").description("Any JSON value"), own)?
        .add(Scalar::new("DateTime").description("A point in time, ISO 8601 text").validator(is_time), own)?
        .add(Scalar::new("Date").description("A calendar date, YYYY-MM-DD").validator(is_date), own)?;

    types = names.host_types.add_to(types)?;

    // embedded enums, and those that are scalars, are among the host's types
    for e in meta.enums.iter().filter(|e| e.stored.is_empty() && names::is_graphql_enum(e)) {
        // the app may declare it again to use it in its own fields
        if names.host_types.enums.get(&e.name).is_some_and(|own| own.values == e.values) {
            continue;
        }

        let gql = e.values.iter().fold(Enum::new(&e.name), |gql, v| gql.item(v.clone()));
        types = types.add(gql, "an enum of the database")?;
    }

    let filters = column_filters(meta, config).into_iter().chain(embedded::inputs(meta, config));
    filters.into_iter().try_fold(types, |types, filter| types.add(filter, "a filter of columns"))
}

/// Per exposed model: its object type, its where, order and search inputs.
fn add_model_types(
    mut types: SchemaTypes,
    meta: &Arc<Meta>,
    config: &SchemaConfig,
    names: &Names,
) -> Result<SchemaTypes, Error> {
    for object in &config.objects {
        let m = meta.model(object.model);
        let owner = |what: &str| format!("the {what} of `{}`", m.name);
        types = types
            .add(object_type(meta, m, object, names)?, owner("type"))?
            .add(where_input(meta, m, names, &object.type_name), owner("filter"))?
            .add(order_input(meta, m, &object.type_name), owner("order"))?;

        if let Some(columns) = names.search.get(&object.model) {
            let (e, input) = search_types(m, &object.type_name, columns);
            types = types.add(e, owner("search columns"))?.add(input, owner("search"))?;
        }
    }

    Ok(types)
}
