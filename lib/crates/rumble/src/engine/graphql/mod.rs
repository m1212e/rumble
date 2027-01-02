//! The GraphQL schema: one object type per exposed model, list, single and
//! count queries, where and order inputs, and the host's custom fields.

use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::dynamic::{
    Enum, FieldValue, Object, ResolverContext, Scalar, Schema, SchemaBuilder, Subscription, TypeRef,
};
use toasty_core::schema::app::ModelId;

use self::custom::{FieldOf, custom_field, subscription_field};
use self::inputs::{column_filters, order_input, search_types, where_input};
use self::objects::object_type;
use crate::engine::Error;
use crate::engine::errors_ext::SUBSCRIPTION;
use crate::engine::loader::Row;
use crate::engine::meta::Meta;
use crate::engine::session::Session;
use crate::engine::time_text::{is_date, is_time};

mod config;
mod custom;
mod embedded;
mod errors;
mod inputs;
mod names;
mod objects;
mod queries;
mod subscription;
mod watch;
mod words;

pub use config::*;
use errors::is_not_found;
pub(crate) use errors::{code_of, gql_err, server_error, take_internal};
pub(crate) use inputs::{THEN, input_names, search_columns};
#[cfg(feature = "runtime-schema")]
pub(crate) use inputs::{order_name, where_name};
pub use names::is_name;
#[cfg(feature = "runtime-schema")]
pub(crate) use names::is_own_type;
pub(crate) use names::{SchemaTypes, enum_scalars};
pub(crate) use queries::count_name;
pub(crate) use watch::{Rows, models_read};
pub use words::{camel_case, lower_first, plural, singular, upper_first};
#[cfg(feature = "runtime-schema")]
pub(crate) use {inputs::search_name, queries::query_names};

/// A loaded row as a GraphQL parent value.
#[derive(Clone)]
pub struct RowRef(pub Arc<Row>);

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

fn session<'a>(ctx: &ResolverContext<'a>) -> Result<&'a Arc<Session>, async_graphql::Error> {
    ctx.ctx.data::<Arc<Session>>()
}

/// The type of a field with one `name` or a list of them, whose items are never
/// null.
fn output_ref(name: &str, list: bool, nullable: bool) -> TypeRef {
    match (list, nullable) {
        (true, true) => TypeRef::named_nn_list(name),
        (true, false) => TypeRef::named_nn_list_nn(name),
        (false, true) => TypeRef::named(name),
        (false, false) => TypeRef::named_nn(name),
    }
}

/// Whether a column or relation is for rumble alone: GraphQL reserves these
/// names, so no client has one.
pub(crate) fn is_internal(name: &str) -> bool {
    name.starts_with("__")
}

/// Whether a column or relation of this name gets a field: one of the app
/// replaces it.
fn is_generated(name: &str, config: &ObjectConfig) -> bool {
    !is_internal(name) && !config.fields.iter().any(|field| field.name == name)
}

fn row<'a>(ctx: &ResolverContext<'a>) -> Result<&'a RowRef, async_graphql::Error> {
    ctx.parent_value.try_downcast_ref::<RowRef>()
}

fn rows_value(rows: Vec<Arc<Row>>) -> FieldValue<'static> {
    FieldValue::list(rows.into_iter().map(|r| FieldValue::owned_any(RowRef(r))))
}

struct Names {
    /// The object types of the exposed models.
    types: HashMap<ModelId, String>,

    /// The host's own types, with those of embedded structs and enums.
    host_types: Arc<crate::engine::types::Types>,

    /// The columns search looks at, by their index; none for a model without it.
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

    let mutation = has_mutation(config).then_some("Mutation");
    let subscription = has_subscription(config).then_some(SUBSCRIPTION);
    let types = SchemaTypes::new(Schema::build("Query", mutation, subscription));

    let types = add_shared_types(types, &meta, config, &names)?;
    let types = add_model_types(types, &meta, config, &names)?;
    let mut builder = add_roots(types, &meta, config, &names)?;
    if !config.api_docs {
        builder = builder.disable_introspection();
    }

    if !config.api_docs || config.has_secrets {
        builder = builder.disable_suggestions();
    }

    builder
        .extension(crate::engine::document::Phases)
        .extension(crate::engine::errors_ext::ErrorPath)
        .finish()
        .map_err(|e| Error::new(format!("invalid schema: {e}")))
}

fn has_mutation(config: &SchemaConfig) -> bool {
    !config.mutation_fields.is_empty()
}

fn has_subscription(config: &SchemaConfig) -> bool {
    !config.queries.is_empty() || !config.subscription_fields.is_empty()
}

/// The queries, mutations and subscriptions.
fn add_roots(types: SchemaTypes, meta: &Meta, config: &SchemaConfig, names: &Names) -> Result<SchemaBuilder, Error> {
    let mut query = Object::new("Query");
    let mut subscription = Subscription::new(SUBSCRIPTION);
    for q in &config.queries {
        let fields = queries::model_queries(meta, q, names)?;
        query = query.field(fields.list).field(fields.single);
        subscription = subscription.field(fields.list_subscription).field(fields.single_subscription);
    }

    for c in &config.counts {
        query = query.field(queries::count_query(meta, c, names));
    }

    for def in &config.query_fields {
        query = query.field(custom_field(def, names, FieldOf::Query)?);
    }

    if config.queries.is_empty() && config.counts.is_empty() && config.query_fields.is_empty() {
        return Err(Error::new(
            "the schema has no queries; GraphQL needs at least one (add one with query() or queryField())",
        ));
    }

    for def in &config.subscription_fields {
        subscription = subscription.field(subscription_field(def, names)?);
    }

    let mut mutation = Object::new("Mutation");
    for def in &config.mutation_fields {
        mutation = mutation.field(custom_field(def, names, FieldOf::Mutation)?);
    }

    let others = [has_subscription(config).then(|| subscription.into()), has_mutation(config).then(|| mutation.into())];
    Ok(types.with_roots(query, others))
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
    for e in names::shown_enums(meta).filter(|e| names::is_graphql_enum(e)) {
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
