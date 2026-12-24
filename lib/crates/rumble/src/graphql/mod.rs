//! The GraphQL schema: one object type per exposed model, list, single and
//! count queries, where and order inputs, and the host's custom fields.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use async_graphql::SelectionField;
use async_graphql::Value as Gql;
use async_graphql::dynamic::{
    Enum, Field, FieldFuture, FieldValue, InputObject, InputValue, Object, ResolverContext, Scalar, Schema,
    SchemaBuilder, Subscription, SubscriptionField, SubscriptionFieldFuture, TypeRef,
};
use toasty_core::schema::app::ModelId;

use crate::Error;
use crate::loader::{ListArgs, Related, Row};
use crate::meta::{Meta, ModelMeta, RelationMeta, ScalarKind};
use crate::session::Session;

mod config;
mod queries;
mod subscription;

pub use config::*;
pub(crate) use queries::count_name;

/// A loaded row as a GraphQL parent value.
#[derive(Clone)]
pub struct RowRef(pub Arc<Row>);

/// The searchable columns per model, for the models that have search.
pub(crate) fn search_columns(meta: &Meta, config: &SchemaConfig) -> Result<HashMap<ModelId, Vec<usize>>, Error> {
    let mut out = HashMap::new();
    if config.search.is_none() {
        return Ok(out);
    }

    for object in &config.objects {
        let m = meta.model(object.model);
        let searchable = |c: &crate::meta::ColumnMeta| c.text && !c.list;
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

fn search_name(type_name: &str) -> String {
    format!("{type_name}SearchInputArgument")
}

fn search_types(m: &ModelMeta, type_name: &str, columns: &[usize]) -> (Enum, InputObject) {
    let fields = format!("{type_name}SearchFieldEnum");
    let mut e = Enum::new(&fields).description(format!("A column of {} the search can look at", m.name));
    for c in columns {
        e = e.item(m.columns[*c].name.clone());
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

fn gql_err(e: Error) -> async_graphql::Error {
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

fn session<'a>(ctx: &ResolverContext<'a>) -> Result<&'a Arc<Session>, async_graphql::Error> {
    ctx.ctx.data::<Arc<Session>>()
}

fn row<'a>(ctx: &ResolverContext<'a>) -> Result<&'a RowRef, async_graphql::Error> {
    ctx.parent_value.try_downcast_ref::<RowRef>()
}

fn rows_value(rows: Vec<Arc<Row>>) -> FieldValue<'static> {
    FieldValue::list(rows.into_iter().map(|r| FieldValue::owned_any(RowRef(r))))
}

struct Names {
    types: HashMap<ModelId, String>,
    types_host: Arc<crate::types::Types>,
    search: HashMap<ModelId, Vec<usize>>,
}

impl Names {
    fn ty(&self, model: ModelId) -> Option<&str> {
        self.types.get(&model).map(|s| s.as_str())
    }
}

fn where_name(type_name: &str) -> String {
    format!("{type_name}WhereInputArgument")
}

fn order_name(type_name: &str) -> String {
    format!("{type_name}OrderInputArgument")
}

fn scalar_filter_name(meta: &Meta, kind: ScalarKind, list: bool) -> String {
    let array = if list { "Array" } else { "" };
    format!("{}{array}WhereInputArgument", meta.type_name(kind))
}

/// The input object filtering one scalar (or array) column.
fn scalar_filter(meta: &Meta, kind: ScalarKind, list: bool) -> InputObject {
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

fn column_type(meta: &Meta, c: &crate::meta::ColumnMeta) -> TypeRef {
    let t = meta.type_name(c.kind);
    match (c.list, c.nullable) {
        (true, true) => TypeRef::named_nn_list(t),
        (true, false) => TypeRef::named_nn_list_nn(t),
        (false, true) => TypeRef::named(t),
        (false, false) => TypeRef::named_nn(t),
    }
}

fn relation_args(mut field: Field, target: &str, many: bool, search: bool) -> Field {
    for input in list_inputs(target, many, search) {
        field = field.argument(input);
    }

    field
}

fn list_inputs(target: &str, many: bool, search: bool) -> Vec<InputValue> {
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

fn relation_type(target: &str, relation: &RelationMeta) -> TypeRef {
    if relation.many {
        TypeRef::named_nn_list_nn(target)
    } else if relation.nullable {
        TypeRef::named(target)
    } else {
        TypeRef::named_nn(target)
    }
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

/// A custom field's arguments as JSON, each parsed by its type.
fn custom_args(
    args: &async_graphql::dynamic::ObjectAccessor<'_>,
    arg_types: &[(String, String)],
    types: &crate::types::Types,
) -> Result<serde_json::Value, async_graphql::Error> {
    let mut map = match Gql::Object(args.as_index_map().clone()).into_json()? {
        serde_json::Value::Object(map) => map,
        _ => Default::default(),
    };

    for (name, ty) in arg_types {
        if let Some(v) = map.remove(name) {
            map.insert(name.clone(), types.parse(ty, v).map_err(gql_err)?);
        }
    }

    Ok(serde_json::Value::Object(map))
}

/// A host resolver's result as the field's value: a GraphQL type's value,
/// or rows read again through the caller's abilities.
async fn custom_output(
    session: &Session,
    output: &Output,
    types: &crate::types::Types,
    result: serde_json::Value,
    field: SelectionField<'_>,
) -> Result<Option<FieldValue<'static>>, async_graphql::Error> {
    let (model, list) = match output {
        Output::Type(ty) => return types.output(ty, result).map_err(gql_err),
        Output::Model { model, list, .. } => (*model, *list),
    };

    let items: Vec<serde_json::Value> = match result {
        serde_json::Value::Null => vec![],
        serde_json::Value::Array(items) if list => items,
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
fn custom_field(def: &CustomField, names: &Names, on_object: bool) -> Result<Field, Error> {
    let ty = output_type(&def.output, names)?;
    let resolve = def.resolve.clone();
    let output = def.output.clone();
    let types = names.types_host.clone();
    let arg_types = def.args.clone();
    let field = Field::new(def.name.clone(), ty, move |ctx| {
        let (resolve, output, types, arg_types) = (resolve.clone(), output.clone(), types.clone(), arg_types.clone());

        FieldFuture::new(async move {
            let session = session(&ctx)?.clone();
            let row = if on_object { Some(row(&ctx)?.0.clone()) } else { None };
            let parent = row.as_ref().map(|r| r.to_json(session.meta()));
            let args = custom_args(&ctx.args, &arg_types, &types)?;
            session.context_dependent();

            let result =
                resolve(ResolveParams { session: session.clone(), parent, row, args }).await.map_err(gql_err)?;

            custom_output(&session, &output, &types, result, ctx.field()).await
        })
    });

    Ok(with_args(field, &def.args, &def.arg_descriptions, &def.description))
}

/// Builds a subscription field streaming a host's events.
fn subscription_field(def: &SubscriptionDef, names: &Names) -> Result<SubscriptionField, Error> {
    let ty = output_type(&def.output, names)?;
    let subscribe = def.subscribe.clone();
    let output = Arc::new(def.output.clone());
    let types = names.types_host.clone();
    let arg_types = def.args.clone();
    let field = SubscriptionField::new(def.name.clone(), ty, move |ctx| {
        let (subscribe, output, types, arg_types) =
            (subscribe.clone(), output.clone(), types.clone(), arg_types.clone());

        SubscriptionFieldFuture::new(async move {
            use futures_util::StreamExt;

            let session = session(&ctx)?.clone();
            let field = ctx.ctx.field();
            let args = custom_args(&ctx.args, &arg_types, &types)?;
            session.context_dependent();

            let events = subscribe(ResolveParams { session: session.clone(), parent: None, row: None, args });

            Ok(events
                .enumerate()
                .then(move |(index, event)| {
                    let (session, output, types) = (session.clone(), output.clone(), types.clone());

                    async move {
                        if index > 0 {
                            session.renew().await.map_err(gql_err)?;
                        }

                        let value = event.map_err(gql_err)?;
                        Ok(custom_output(&session, &output, &types, value, field).await?.unwrap_or(FieldValue::NULL))
                    }
                })
                // a failed event (a revoked context, too) ends the stream
                .scan(false, |failed, item: Result<FieldValue<'_>, async_graphql::Error>| {
                    let out = (!*failed).then_some(item);
                    if let Some(Err(_)) = &out {
                        *failed = true;
                    }

                    futures_util::future::ready(out)
                }))
        })
    });

    Ok(with_args(field, &def.args, &def.arg_descriptions, &def.description))
}

fn object_type(meta: &Arc<Meta>, m: &ModelMeta, config: &ObjectConfig, names: &Names) -> Result<Object, Error> {
    let mut object = Object::new(&config.type_name);
    let custom: BTreeSet<&str> = config.fields.iter().map(|f| f.name.as_str()).collect();

    for column in &m.columns {
        if custom.contains(column.name.as_str()) || column.name.starts_with("__") {
            continue;
        }

        let index = column.index;
        let kind = column.kind;
        let nullable = column.nullable;
        let denied: Arc<str> = format!("Not allowed to read `{}` of this {}", column.name, config.type_name).into();
        object = object.field(Field::new(column.name.clone(), column_type(meta, column), move |ctx| {
            // synchronous: column values are already in the row
            let row = match row(&ctx) {
                Ok(r) => &r.0,
                Err(e) => return FieldFuture::new(async move { Err::<Option<FieldValue>, _>(e) }),
            };

            if !row.is_hidden(index) {
                // no value rather than a null one, which lists refuse
                return FieldFuture::Value(match crate::value::to_gql_as(&row.values[index], kind) {
                    Gql::Null => None,
                    value => Some(FieldValue::value(value)),
                });
            }

            if nullable {
                return FieldFuture::Value(None);
            }

            let denied = denied.to_string();
            FieldFuture::new(async move { Err::<Option<FieldValue>, _>(gql_err(Error::forbidden(denied))) })
        }));
    }

    for relation in &m.relations {
        if custom.contains(relation.name.as_str()) || relation.name.starts_with("__") {
            continue;
        }

        let Some(target) = names.ty(relation.target) else {
            continue;
        };

        let rel = relation.clone();
        let meta = meta.clone();
        let field = Field::new(relation.name.clone(), relation_type(target, relation), move |ctx| {
            let rel = rel.clone();
            let meta = meta.clone();

            FieldFuture::new(async move {
                let parent = &row(&ctx)?.0;
                let key = ctx.field().alias().unwrap_or(ctx.field().name()).to_string();
                let related = match parent.related.get(&key) {
                    Some(r) => r.clone(),
                    None => {
                        // not planned ahead (e.g. a row from a custom field): load it alone
                        let session = session(&ctx)?;
                        let arguments = ctx.field().arguments()?;
                        let _ = &meta;
                        let args = session.list_args(rel.target, &arguments, None).await.map_err(gql_err)?;
                        let mut rows = vec![(**parent).clone()];
                        let field = ctx.field();
                        session.load_relation(&rel, &mut rows, &key, args, &field).await.map_err(gql_err)?;
                        rows.remove(0).related.remove(&key).unwrap()
                    }
                };

                Ok(match related {
                    Related::Many(rows) => Some(rows_value(rows)),
                    Related::One(row) => row.map(|r| FieldValue::owned_any(RowRef(r))),
                })
            })
        });

        let field = relation_args(field, target, relation.many, names.search.contains_key(&relation.target))
            .description(format!("Get the {} related to this {}", relation.name, singular(&m.name)));

        object = object.field(field);
    }

    for def in &config.fields {
        object = object.field(custom_field(def, names, true)?);
    }

    Ok(object)
}

fn where_input(meta: &Meta, m: &ModelMeta, names: &Names, type_name: &str) -> InputObject {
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

fn order_input(m: &ModelMeta, type_name: &str) -> InputObject {
    let mut o = InputObject::new(order_name(type_name));
    for c in &m.columns {
        o = o.field(InputValue::new(c.name.clone(), TypeRef::named("SortingParameter")));
    }

    o
}

pub(crate) fn build(meta: Arc<Meta>, config: &SchemaConfig) -> Result<Schema, Error> {
    let names = Names {
        types: config.objects.iter().map(|o| (o.model, o.type_name.clone())).collect(),
        search: search_columns(&meta, config)?,
        types_host: Arc::new(config.types.clone()),
    };

    let has_mutation = !config.mutation_fields.is_empty();
    let has_subscription = !config.queries.is_empty() || !config.subscription_fields.is_empty();
    let mut builder =
        Schema::build("Query", has_mutation.then_some("Mutation"), has_subscription.then_some("Subscription"));

    builder = register_shared_types(builder, &meta, config, &names);
    builder = register_model_types(builder, &meta, config, &names)?;

    let mut query = Object::new("Query");
    let mut subscription = Subscription::new("Subscription");
    for q in &config.queries {
        let fields = queries::model_queries(&meta, q, &names)?;
        query = query.field(fields.list).field(fields.single);
        subscription = subscription.field(fields.list_subscription).field(fields.single_subscription);
    }

    for c in &config.counts {
        query = query.field(queries::count_query(&meta, c, &names));
    }

    for def in &config.query_fields {
        query = query.field(custom_field(def, &names, false)?);
    }

    if config.queries.is_empty() && config.counts.is_empty() && config.query_fields.is_empty() {
        return Err(Error::new(
            "the schema has no queries; GraphQL needs at least one (add one with query() or queryField())",
        ));
    }

    builder = builder.register(query);

    if has_subscription {
        for def in &config.subscription_fields {
            subscription = subscription.field(subscription_field(def, &names)?);
        }

        builder = builder.register(subscription);
    }

    if has_mutation {
        let mut mutation = Object::new("Mutation");
        for def in &config.mutation_fields {
            mutation = mutation.field(custom_field(def, &names, false)?);
        }

        builder = builder.register(mutation);
    }

    apply_limits(builder, &config.limits)
        .extension(crate::errors_ext::ErrorPath)
        .finish()
        .map_err(|e| Error::new(format!("invalid schema: {e}")))
}

/// The built-in scalars, the host's own types, the database enums and the
/// filter inputs of every column type in use.
fn register_shared_types(
    mut builder: SchemaBuilder,
    meta: &Meta,
    config: &SchemaConfig,
    names: &Names,
) -> SchemaBuilder {
    builder = builder
        .register(Enum::new("SortingParameter").item("asc").item("desc"))
        .register(Scalar::new("JSON").description("Any JSON value"))
        .register(Scalar::new("DateTime").description("A point in time, ISO 8601 text"))
        .register(Scalar::new("Date").description("A calendar date, YYYY-MM-DD"))
        .register(Scalar::new("BigInt").description("A 64 bit integer"));

    let (scalars, inputs, objects, enums) = names.types_host.schema_types();
    builder = scalars.into_iter().fold(builder, SchemaBuilder::register);
    builder = inputs.into_iter().fold(builder, SchemaBuilder::register);
    builder = objects.into_iter().fold(builder, SchemaBuilder::register);
    builder = enums.into_iter().fold(builder, SchemaBuilder::register);

    for e in &meta.enums {
        let gql = e.values.iter().fold(Enum::new(&e.name), |gql, v| gql.item(v.clone()));
        builder = builder.register(gql);
    }

    // built-in scalars always get a filter, other column types when used
    let mut filters: Vec<(ScalarKind, bool)> = ScalarKind::BUILT_IN.iter().map(|k| (*k, false)).collect();
    for object in &config.objects {
        for c in &meta.model(object.model).columns {
            if !filters.contains(&(c.kind, c.list)) {
                filters.push((c.kind, c.list));
            }
        }
    }

    filters.into_iter().fold(builder, |b, (kind, list)| b.register(scalar_filter(meta, kind, list)))
}

/// Per exposed model: its object type, its where, order and search inputs.
fn register_model_types(
    mut builder: SchemaBuilder,
    meta: &Arc<Meta>,
    config: &SchemaConfig,
    names: &Names,
) -> Result<SchemaBuilder, Error> {
    for object in &config.objects {
        let m = meta.model(object.model);
        builder = builder
            .register(object_type(meta, m, object, names)?)
            .register(where_input(meta, m, names, &object.type_name))
            .register(order_input(m, &object.type_name));

        if let Some(columns) = names.search.get(&object.model) {
            let (e, input) = search_types(m, &object.type_name, columns);
            builder = builder.register(e).register(input);
        }
    }

    Ok(builder)
}

fn apply_limits(mut builder: SchemaBuilder, limits: &Limits) -> SchemaBuilder {
    if let Some(n) = limits.max_depth {
        builder = builder.limit_depth(n);
    }

    if let Some(n) = limits.max_complexity {
        builder = builder.limit_complexity(n);
    }

    if let Some(n) = limits.max_directives {
        builder = builder.limit_directives(n);
    }

    if !limits.introspection {
        builder = builder.disable_introspection().disable_suggestions();
    }

    builder.extension(crate::guard::Guard { max_tokens: limits.max_tokens, max_aliases: limits.max_aliases })
}
