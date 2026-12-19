//! The GraphQL schema: one object type per exposed model, list, single and
//! count queries, where and order inputs, and the host's custom fields.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use async_graphql::dynamic::{
    Enum, Field, FieldFuture, FieldValue, InputObject, InputValue, Object, ResolverContext,
    Scalar, Schema, SchemaBuilder, Subscription, SubscriptionField, SubscriptionFieldFuture,
    TypeRef,
};
use async_graphql::SelectionField;
use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;

use crate::abilities::{BoxFuture, Ctx};
use crate::loader::{ListArgs, Related, Row};
use crate::meta::{Meta, ModelMeta, RelationMeta, ScalarKind};
use crate::pubsub::{Change, ChangeKind};
use crate::session::Session;
use crate::Error;

/// A loaded row as a GraphQL parent value.
#[derive(Clone)]
pub struct RowRef(pub Arc<Row>);

/// What a custom field returns.
#[derive(Debug, Clone)]
pub enum Output {
    /// A GraphQL type by name, e.g. `String!` or `[Int!]!`. Resolvers return
    /// its value as JSON.
    Type(String),
    /// Rows of a model. Resolvers return the rows (or their primary keys);
    /// rumble reads them again through the caller's read abilities, so
    /// nested selections and column masks work as for generated fields.
    Model {
        model: ModelId,
        list: bool,
        nullable: bool,
    },
}

pub struct ResolveParams {
    pub session: Arc<Session>,
    /// The parent row as JSON, for fields on object types.
    pub parent: Option<serde_json::Value>,
    pub args: serde_json::Value,
}

pub type Resolver =
    Arc<dyn Fn(ResolveParams) -> BoxFuture<Result<serde_json::Value, Error>> + Send + Sync>;

/// Streams the values of a custom subscription field.
pub type Subscriber = Arc<
    dyn Fn(ResolveParams) -> futures_util::stream::BoxStream<'static, Result<serde_json::Value, Error>> + Send + Sync,
>;

/// A custom subscription field: its own stream of events, each read as
/// [`Output`] like a custom field's result (rows through the caller's
/// abilities, which are resolved again for every event).
#[derive(Clone)]
pub struct SubscriptionDef {
    pub name: String,
    pub output: Output,
    pub args: Vec<(String, String)>,
    pub description: Option<String>,
    pub subscribe: Subscriber,
}

#[derive(Clone)]
pub struct CustomField {
    pub name: String,
    pub output: Output,
    /// Argument name and GraphQL type, e.g. `("id", "ID!")`.
    pub args: Vec<(String, String)>,
    pub description: Option<String>,
    pub resolve: Resolver,
    /// A mutation offered to AI agents as an MCP tool (see [`McpTool`]).
    pub mcp: Option<McpTool>,
}

/// A mutation field offered as an MCP tool, without turning on every
/// mutation (`mcp.mutations`).
#[derive(Clone, Copy, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpTool {
    /// The first call answers with a preview of what would run; the agent
    /// has to call again with `confirm: true`. For changes that reach
    /// people (messages, invitations) or can't be undone.
    pub confirm: bool,
}

pub type Guard = Arc<dyn Fn(Ctx) -> BoxFuture<Result<bool, Error>> + Send + Sync>;

#[derive(Clone)]
pub struct ObjectConfig {
    pub model: ModelId,
    pub type_name: String,
    pub fields: Vec<CustomField>,
    /// The columns the `search` argument looks at.
    pub search: SearchColumns,
}

impl ObjectConfig {
    pub fn new(model: ModelId, type_name: impl Into<String>) -> Self {
        Self {
            model,
            type_name: type_name.into(),
            fields: vec![],
            search: SearchColumns::default(),
        }
    }

    /// Names the GraphQL type.
    pub fn name(&mut self, type_name: impl Into<String>) -> &mut Self {
        self.type_name = type_name.into();
        self
    }

    /// Searches only these columns (default: every text column).
    pub fn search<S: Into<String>>(&mut self, columns: impl IntoIterator<Item = S>) -> &mut Self {
        self.search = SearchColumns::Only(columns.into_iter().map(Into::into).collect());
        self
    }

    /// No `search` argument for this type.
    pub fn no_search(&mut self) -> &mut Self {
        self.search = SearchColumns::Off;
        self
    }
}

/// Which columns of a model fuzzy search looks at.
#[derive(Clone, Debug, Default)]
pub enum SearchColumns {
    /// Every text column.
    #[default]
    Text,
    /// No search argument for this model.
    Off,
    /// Only these columns.
    Only(Vec<String>),
}

/// Fuzzy search with pg_trgm on list queries and relations.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct Search {
    /// The similarity (0 to 1) a row needs to match; Postgres defaults to 0.3.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub threshold: Option<f64>,
}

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
                    return Err(Error::new(format!(
                        "search on `{}` names no columns; turn it off instead",
                        m.name
                    )));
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

#[derive(Clone)]
pub struct QueryConfig {
    pub model: ModelId,
    pub list_name: Option<String>,
    pub single_name: Option<String>,
    /// The action the list query checks; `read` by default.
    pub list_action: Option<String>,
    /// The action the single query checks; `read` by default.
    pub read_action: Option<String>,
}

impl QueryConfig {
    pub fn new(model: ModelId) -> Self {
        Self {
            model,
            list_name: None,
            single_name: None,
            list_action: None,
            read_action: None,
        }
    }

    /// Renames the list query (default: the plural, `posts`).
    pub fn list_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.list_name = Some(name.into());
        self
    }

    /// Renames the single query (default: the singular, `post`).
    pub fn single_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.single_name = Some(name.into());
        self
    }

    /// The action the list query checks (default `read`).
    pub fn list_action(&mut self, action: impl crate::Action) -> &mut Self {
        self.list_action = Some(action.name().to_owned());
        self
    }

    /// The action the single query checks (default `read`).
    pub fn read_action(&mut self, action: impl crate::Action) -> &mut Self {
        self.read_action = Some(action.name().to_owned());
        self
    }
}

impl CountConfig {
    /// Renames the query (default: `postsCount`).
    pub fn name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    /// The action whose rules decide what is counted (default `read`).
    pub fn list_action(&mut self, action: impl crate::Action) -> &mut Self {
        self.list_action = Some(action.name().to_owned());
        self
    }

    /// Lets only callers `allowed` approves count at all.
    pub fn is_allowed<C: Send + Sync + 'static>(&mut self, allowed: impl Fn(&C) -> bool + Send + Sync + 'static) -> &mut Self {
        let allowed = Arc::new(allowed);
        self.is_allowed = Some(Arc::new(move |ctx: Ctx| {
            let allowed = allowed.clone();
            Box::pin(async move { Ok(crate::context::<C>(&ctx).map(|c| allowed(c)).unwrap_or(false)) })
        }));
        self
    }
}

#[derive(Clone)]
pub struct CountConfig {
    pub model: ModelId,
    pub name: Option<String>,
    pub is_allowed: Option<Guard>,
    pub list_action: Option<String>,
}

#[derive(Clone, Default)]
pub struct SchemaConfig {
    pub objects: Vec<ObjectConfig>,
    pub queries: Vec<QueryConfig>,
    pub counts: Vec<CountConfig>,
    pub query_fields: Vec<CustomField>,
    pub mutation_fields: Vec<CustomField>,
    pub subscription_fields: Vec<SubscriptionDef>,
    pub errors: ErrorConfig,
    /// Scalars, input and object types for custom fields.
    pub types: crate::types::Types,
    pub limits: Limits,
    /// `None` turns search off.
    pub search: Option<Search>,
}

/// How internal errors reach clients.
#[derive(Clone, Default)]
pub struct ErrorConfig {
    /// Replaces the message of internal errors with "Unexpected error.".
    pub mask: bool,
    /// Sees every internal error, e.g. to log it.
    pub report: Option<Arc<dyn Fn(&Error) + Send + Sync>>,
}

/// Protects the API from expensive or abusive requests; `null` lifts a
/// limit. The defaults suit production, as graphql-armor's: depth 6
/// (counting every field), complexity 5000, 50 directives, 15 aliases,
/// 1000 tokens, no introspection and no "did you mean" hints. API docs mode
/// lifts these; the request limits (body size, timeout, WebSocket
/// initialisation) always apply.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct Limits {
    /// Deepest allowed selection, counting every field (leaves included).
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_depth: Option<usize>,
    /// Highest allowed complexity (one point per field).
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_complexity: Option<usize>,
    /// Most directives allowed on one field.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_directives: Option<usize>,
    /// Most aliases in one document, so a request can't ask for the same
    /// expensive field many times over.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_aliases: Option<usize>,
    /// Most tokens in one document, checked before it is parsed.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_tokens: Option<usize>,
    /// Largest request body (and WebSocket message) in bytes; larger ones
    /// get 413. Default 1 MiB.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_body_bytes: Option<usize>,
    /// Queries running longer end with the error code `TIMEOUT` (HTTP 504
    /// over REST). Mutations and subscriptions are not cut. Default 30 s.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub query_timeout_ms: Option<u64>,
    /// WebSocket clients must send `connection_init` within this time, or
    /// the socket closes with 4408. Default 3 s.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub connection_init_timeout_ms: Option<u64>,
    /// Answers introspection queries (the schema, for tools and explorers)
    /// and suggests field names in errors.
    #[serde(skip)]
    pub introspection: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: Some(6),
            max_complexity: Some(5000),
            max_directives: Some(50),
            max_aliases: Some(15),
            max_tokens: Some(1000),
            max_body_bytes: Some(1024 * 1024),
            query_timeout_ms: Some(30_000),
            connection_init_timeout_ms: Some(3_000),
            introspection: false,
        }
    }
}

impl Limits {
    /// No limits on what a document may ask for, introspection on; the
    /// request limits stay.
    pub fn development() -> Self {
        Self::default().lift_document_limits()
    }

    /// Lifts the limits on documents and turns introspection on.
    pub fn lift_document_limits(self) -> Self {
        Self {
            max_depth: None,
            max_complexity: None,
            max_directives: None,
            max_aliases: None,
            max_tokens: None,
            introspection: true,
            ..self
        }
    }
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

/// Marks internal errors so [`crate::Rumble::execute`] can mask them.
pub(crate) const INTERNAL: &str = "rumbleInternal";

fn gql_err(e: Error) -> async_graphql::Error {
    use async_graphql::ErrorExtensions;
    let mut err = async_graphql::Error::new(e.message().to_string());
    if e.is_internal() {
        err = err.extend_with(|_, ext| {
            ext.set(INTERNAL, true);
            ext.set("code", "INTERNAL_SERVER_ERROR");
        });
    }
    if let Some(code) = e.code() {
        err = err.extend_with(|_, ext| ext.set("code", code));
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
        Output::Model {
            model,
            list,
            nullable,
        } => {
            let name = names.ty(*model).ok_or_else(|| {
                Error::new("a custom field returns a model that has no object type")
            })?;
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
    let keys = items
        .iter()
        .map(|i| session.key_of_json(model, i))
        .collect::<Result<Vec<_>, _>>()
        .map_err(gql_err)?;
    let rows = session.read_by_keys(model, keys, Some(&field)).await.map_err(gql_err)?;
    if list {
        Ok(Some(rows_value(rows)))
    } else {
        Ok(rows.into_iter().next().map(|r| FieldValue::owned_any(RowRef(r))))
    }
}

fn with_args<F: FieldLike>(mut field: F, args: &[(String, String)], description: &Option<String>) -> F {
    for (name, ty) in args {
        field = field.arg(InputValue::new(name.clone(), type_ref(ty)));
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
            let parent = if on_object { Some(row(&ctx)?.0.to_json(session.meta())) } else { None };
            let args = custom_args(&ctx.args, &arg_types, &types)?;
            session.context_dependent();
            let result = resolve(ResolveParams { session: session.clone(), parent, args }).await.map_err(gql_err)?;
            custom_output(&session, &output, &types, result, ctx.field()).await
        })
    });
    Ok(with_args(field, &def.args, &def.description))
}

/// Builds a subscription field streaming a host's events.
fn subscription_field(def: &SubscriptionDef, names: &Names) -> Result<SubscriptionField, Error> {
    let ty = output_type(&def.output, names)?;
    let subscribe = def.subscribe.clone();
    let output = Arc::new(def.output.clone());
    let types = names.types_host.clone();
    let arg_types = def.args.clone();
    let field = SubscriptionField::new(def.name.clone(), ty, move |ctx| {
        let (subscribe, output, types, arg_types) = (subscribe.clone(), output.clone(), types.clone(), arg_types.clone());
        SubscriptionFieldFuture::new(async move {
            use futures_util::StreamExt;
            let session = session(&ctx)?.clone();
            let field = ctx.ctx.field();
            let args = custom_args(&ctx.args, &arg_types, &types)?;
            session.context_dependent();
            let events = subscribe(ResolveParams { session: session.clone(), parent: None, args });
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
    Ok(with_args(field, &def.args, &def.description))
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
        object = object.field(Field::new(
            column.name.clone(),
            column_type(meta, column),
            move |ctx| {
                // synchronous: column values are already in the row
                let row = match row(&ctx) {
                    Ok(r) => &r.0,
                    Err(e) => return FieldFuture::new(async move { Err::<Option<FieldValue>, _>(e) }),
                };
                if !row.is_hidden(index) {
                    return FieldFuture::Value(Some(FieldValue::value(crate::value::to_gql_as(&row.values[index], kind))));
                }
                if nullable {
                    return FieldFuture::Value(None);
                }
                let denied = denied.to_string();
                FieldFuture::new(async move { Err::<Option<FieldValue>, _>(gql_err(Error::forbidden(denied))) })
            },
        ));
    }

    for relation in &m.relations {
        if custom.contains(relation.name.as_str()) {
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
                        session
                            .load_relation(&rel, &mut rows, &key, args, &field)
                            .await
                            .map_err(gql_err)?;
                        rows.remove(0).related.remove(&key).unwrap()
                    }
                };
                Ok(match related {
                    Related::Many(rows) => Some(rows_value(rows)),
                    Related::One(row) => row.map(|r| FieldValue::owned_any(RowRef(r))),
                })
            })
        });
        let field = relation_args(field, target, relation.many, names.search.contains_key(&relation.target)).description(format!(
            "Get the {} related to this {}",
            relation.name,
            singular(&m.name)
        ));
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
    for r in &m.relations {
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
        types: config
            .objects
            .iter()
            .map(|o| (o.model, o.type_name.clone()))
            .collect(),
        search: search_columns(&meta, config)?,
        types_host: Arc::new(config.types.clone()),
    };
    let (scalars, inputs, objects, enums) = names.types_host.schema_types();

    let mut query = Object::new("Query");
    let has_mutation = !config.mutation_fields.is_empty();
    let mut subscription = Subscription::new("Subscription");
    let has_subscription = !config.queries.is_empty() || !config.subscription_fields.is_empty();
    let mut builder: SchemaBuilder = Schema::build(
        "Query",
        has_mutation.then_some("Mutation"),
        has_subscription.then_some("Subscription"),
    );

    builder = builder
        .register(Enum::new("SortingParameter").item("asc").item("desc"))
        .register(Scalar::new("JSON").description("Any JSON value"))
        .register(Scalar::new("DateTime").description("A point in time, ISO 8601 text"))
        .register(Scalar::new("Date").description("A calendar date, YYYY-MM-DD"))
        .register(Scalar::new("BigInt").description("A 64 bit integer"));
    for t in scalars {
        builder = builder.register(t);
    }
    for t in inputs {
        builder = builder.register(t);
    }
    for t in objects {
        builder = builder.register(t);
    }
    for t in enums {
        builder = builder.register(t);
    }
    for e in &meta.enums {
        let mut gql = Enum::new(&e.name);
        for v in &e.values {
            gql = gql.item(v.clone());
        }
        builder = builder.register(gql);
    }
    // the filter inputs of every column type in use, scalars always
    let mut filters: Vec<(ScalarKind, bool)> = ScalarKind::BUILT_IN.iter().map(|k| (*k, false)).collect();
    for object in &config.objects {
        for c in &meta.model(object.model).columns {
            if !filters.contains(&(c.kind, c.list)) {
                filters.push((c.kind, c.list));
            }
        }
    }
    for (kind, list) in filters {
        builder = builder.register(scalar_filter(&meta, kind, list));
    }

    for object in &config.objects {
        let m = meta.model(object.model);
        builder = builder
            .register(object_type(&meta, m, object, &names)?)
            .register(where_input(&meta, m, &names, &object.type_name))
            .register(order_input(m, &object.type_name));
        if let Some(columns) = names.search.get(&object.model) {
            let (e, input) = search_types(m, &object.type_name, columns);
            builder = builder.register(e).register(input);
        }
    }

    for q in &config.queries {
        let model = q.model;
        let m = meta.model(model);
        let type_name = names.ty(model).ok_or_else(|| {
            Error::new(format!("`{}` needs an object type before it gets a query", m.name))
        })?;
        let list_name = q.list_name.clone().unwrap_or_else(|| plural(&m.name));
        let single_name = q.single_name.clone().unwrap_or_else(|| singular(&m.name));
        if list_name == single_name {
            return Err(Error::new(format!(
                "`{}` has the same plural and singular name; set the query names explicitly",
                m.name
            )));
        }
        let searchable = names.search.contains_key(&model);
        let list_description = format!("List all {list_name}");
        let single_description = format!("Get a single {} by its id", singular(&m.name));

        let list_action = q.list_action.clone();
        let list = Field::new(list_name.clone(), TypeRef::named_nn_list_nn(type_name), move |ctx| {
            let action = list_action.clone();
            FieldFuture::new(async move {
                let session = session(&ctx)?;
                Ok(Some(resolve_list(session, model, ctx.field(), action.as_deref()).await?))
            })
        });
        query = query.field(relation_args(list, type_name, true, searchable).description(&list_description));

        let list_action = q.list_action.clone();
        let mut live_list = SubscriptionField::new(list_name.clone(), TypeRef::named_nn_list_nn(type_name), move |ctx| {
            let (action, ask_action) = (list_action.clone(), list_action.clone());
            let run: Run = Arc::new(move |session, field| {
                let action = action.clone();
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
            live(ctx, model, None, run, Some(ask))
        });
        for input in list_inputs(type_name, true, searchable) {
            live_list = live_list.argument(input);
        }
        subscription = subscription.field(live_list.description(format!("{list_description}, again whenever they change")));

        let pk: Vec<String> = m
            .primary_key
            .iter()
            .map(|i| m.column_by_index(*i).unwrap().name.clone())
            .collect();
        let not_found: Arc<str> = format!("{single_name} not found").into();
        let read_action = q.read_action.clone();
        let (pk_s, not_found_s) = (pk.clone(), not_found.clone());
        let mut single = Field::new(single_name.clone(), TypeRef::named_nn(type_name), move |ctx| {
            let (pk, not_found, action) = (pk_s.clone(), not_found_s.clone(), read_action.clone());
            FieldFuture::new(async move {
                let session = session(&ctx)?;
                let key = single_key(session, model, &pk, &ctx)?;
                Ok(Some(resolve_single(session, model, key, ctx.field(), action.as_deref(), &not_found).await?))
            })
        });
        let read_action = q.read_action.clone();
        let mut live_single = SubscriptionField::new(single_name.clone(), TypeRef::named_nn(type_name), move |ctx| {
            let (pk, not_found, action) = (pk.clone(), not_found.clone(), read_action.clone());
            let key = session(&ctx).and_then(|s| single_key(s, model, &pk, &ctx));
            let watched = key.as_ref().ok().map(|k| crate::loader::key_text(k)).unwrap_or_default();
            let run: Run = Arc::new(move |session, field| {
                let (key, not_found, action) = (key.clone(), not_found.clone(), action.clone());
                Box::pin(async move {
                    let row = read_single(&session, model, key?, field, action.as_deref(), &not_found).await?;
                    Ok((FieldValue::owned_any(RowRef(row.clone())), vec![row]))
                })
            });
            live(ctx, model, Some(watched), run, None)
        });
        for i in &m.primary_key {
            let name = m.column_by_index(*i).unwrap().name.clone();
            single = single.argument(InputValue::new(name.clone(), TypeRef::named_nn(TypeRef::ID)));
            live_single = live_single.argument(InputValue::new(name, TypeRef::named_nn(TypeRef::ID)));
        }
        query = query.field(single.description(&single_description));
        subscription = subscription.field(live_single.description(format!("{single_description}, again whenever it changes")));
    }

    for c in &config.counts {
        let model = c.model;
        let m = meta.model(model);
        let name = c.name.clone().unwrap_or_else(|| format!("{}Count", plural(&m.name)));
        let type_name = names.ty(model).map(|s| s.to_string()).unwrap_or_else(|| upper_first(&singular(&m.name)));
        let meta_c = meta.clone();
        let guard = c.is_allowed.clone();
        let list_action = c.list_action.clone();
        let mut field = Field::new(name, TypeRef::named_nn(TypeRef::INT), move |ctx| {
            let meta = meta_c.clone();
            let guard = guard.clone();
            let list_action = list_action.clone();
            FieldFuture::new(async move {
                let session = session(&ctx)?;
                if let Some(g) = guard {
                    if !g(session.ctx()).await.map_err(gql_err)? {
                        return Err(gql_err(Error::forbidden("Not allowed")));
                    }
                }
                let _ = &meta;
                let args = session
                    .list_args(model, &ctx.field().arguments()?, list_action.as_deref())
                    .await
                    .map_err(gql_err)?;
                let n = session
                    .count(model, args.filter, list_action.as_deref())
                    .await
                    .map_err(gql_err)?;
                Ok(Some(FieldValue::value(Gql::from(n as i64))))
            })
        });
        if names.ty(model).is_some() {
            field = field.argument(InputValue::new("where", TypeRef::named(where_name(&type_name))));
        }
        query = query.field(field);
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
    for def in &config.subscription_fields {
        subscription = subscription.field(subscription_field(def, &names)?);
    }
    if has_subscription {
        builder = builder.register(subscription);
    }

    if has_mutation {
        let mut mutation = Object::new("Mutation");
        for def in &config.mutation_fields {
            mutation = mutation.field(custom_field(def, &names, false)?);
        }
        builder = builder.register(mutation);
    }

    let limits = &config.limits;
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
    builder
        .extension(crate::guard::Guard { max_tokens: limits.max_tokens, max_aliases: limits.max_aliases })
        .extension(crate::errors_ext::ErrorPath)
        .finish()
        .map_err(|e| Error::new(format!("invalid schema: {e}")))
}

async fn resolve_list<'a>(
    session: &Session,
    model: ModelId,
    field: SelectionField<'a>,
    action: Option<&str>,
) -> Result<FieldValue<'static>, async_graphql::Error> {
    Ok(rows_value(read_list(session, model, field, action).await?))
}

async fn read_list<'a>(
    session: &Session,
    model: ModelId,
    field: SelectionField<'a>,
    action: Option<&str>,
) -> Result<Vec<Arc<Row>>, async_graphql::Error> {
    let action = action.map(str::to_string).unwrap_or_else(|| session.inner.read_action.clone());
    let args = session
        .list_args(model, &field.arguments()?, Some(&action))
        .await
        .map_err(gql_err)?;
    session.read_as(model, args, false, Some(&field), &action).await.map_err(gql_err)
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
    let keys: Vec<Vec<toasty_core::stmt::Value>> = keys.iter().filter_map(|k| parse_key(m, k)).collect();
    if keys.is_empty() {
        return Ok(true);
    }
    let action = action.map(str::to_string).unwrap_or_else(|| session.inner.read_action.clone());
    let arguments = field.arguments().map_err(|e| Error::new(e.message))?;
    let args = session.list_args(model, &arguments, Some(&action)).await?;
    let filter = crate::filter::and(vec![
        args.filter.unwrap_or_else(crate::filter::always),
        crate::loader::key_filter(model, &m.primary_key, keys),
    ]);
    Ok(session.count(model, Some(filter), Some(&action)).await? > 0)
}

/// A key as changes name it (see [`crate::pubsub::key_text`]), as values.
fn parse_key(m: &crate::meta::ModelMeta, key: &str) -> Option<Vec<toasty_core::stmt::Value>> {
    let parts: Vec<String> = if m.primary_key.len() == 1 {
        vec![key.to_owned()]
    } else {
        serde_json::from_str(key).ok()?
    };
    if parts.len() != m.primary_key.len() {
        return None;
    }
    m.primary_key
        .iter()
        .zip(parts)
        .map(|(i, part)| {
            let c = m.column_by_index(*i)?;
            let text = serde_json::Value::String(part.clone());
            c.from_json(&text).ok().or_else(|| c.from_json(&serde_json::from_str(&part).ok()?).ok())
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

async fn resolve_single<'a>(
    session: &Session,
    model: ModelId,
    key: Vec<toasty_core::stmt::Value>,
    field: SelectionField<'a>,
    action: Option<&str>,
    not_found: &str,
) -> Result<FieldValue<'static>, async_graphql::Error> {
    let row = read_single(session, model, key, field, action, not_found).await?;
    Ok(FieldValue::owned_any(RowRef(row)))
}

async fn read_single<'a>(
    session: &Session,
    model: ModelId,
    key: Vec<toasty_core::stmt::Value>,
    field: SelectionField<'a>,
    action: Option<&str>,
    not_found: &str,
) -> Result<Arc<Row>, async_graphql::Error> {
    let action = action.map(str::to_string).unwrap_or_else(|| session.inner.read_action.clone());
    let pk_fields = session.meta().model(model).primary_key.clone();
    let rows = session
        .read_as(
            model,
            ListArgs {
                filter: Some(crate::loader::key_filter(model, &pk_fields, vec![key])),
                ..Default::default()
            },
            true,
            Some(&field),
            &action,
        )
        .await
        .map_err(gql_err)?;
    rows.into_iter().next().ok_or_else(|| gql_err(Error::not_found(not_found)))
}

/// What a live query reads, to tell which changes concern it.
#[derive(Default)]
struct Watch {
    /// Every model the selection reads.
    models: HashSet<String>,
    /// Models read through a relation whose key is on the related rows
    /// (has many, has one): a new or updated row there may join.
    joinable: HashSet<String>,
    /// The model of a root list: whether a row enters is asked of the
    /// database (see [`may_enter`]).
    list: Option<String>,
    /// The row a single query asks for, even while it does not exist.
    single: Option<(String, String)>,
}

impl Watch {
    fn new(meta: &Meta, model: ModelId, field: SelectionField<'_>) -> Self {
        let mut watch = Self::default();
        watch.read(meta, model, field);
        watch
    }

    fn read(&mut self, meta: &Meta, model: ModelId, field: SelectionField<'_>) {
        let m = meta.model(model);
        self.models.insert(m.name.clone());
        for child in field.selection_set() {
            if let Some(relation) = m.relation(child.name()) {
                if relation.target_fields != meta.model(relation.target).primary_key {
                    self.joinable.insert(meta.model(relation.target).name.clone());
                }
                self.read(meta, relation.target, child);
            }
        }
    }
}

/// The rows a result holds, as `(model, key)`.
fn held(meta: &Meta, rows: &[Arc<Row>], into: &mut HashSet<(String, String)>) {
    for row in rows {
        let m = meta.model(row.model);
        into.insert((m.name.clone(), crate::loader::key_text(&row.key(&m.primary_key))));
        for related in row.related.values() {
            match related {
                crate::loader::Related::One(Some(r)) => held(meta, std::slice::from_ref(r), into),
                crate::loader::Related::One(None) => {}
                crate::loader::Related::Many(rs) => held(meta, rs, into),
            }
        }
    }
}

/// What to do about a change.
enum Verdict {
    Skip,
    /// Run, for this reason.
    Run(&'static str),
    /// Run if one of these rows now passes the list's filter.
    Ask(Vec<String>),
}

fn verdict(watch: &Watch, held: &HashSet<(String, String)>, change: &Change) -> Verdict {
    if !watch.models.contains(&change.model) {
        return Verdict::Skip;
    }
    let Some((kind, keys)) = &change.rows else { return Verdict::Run("rows unknown") };
    let holds = |k: &String| held.contains(&(change.model.clone(), k.clone()));
    if keys.iter().any(holds) {
        return Verdict::Run("holds a changed row");
    }
    if *kind == ChangeKind::Delete {
        return Verdict::Skip;
    }
    if watch.joinable.contains(&change.model) {
        return Verdict::Run("reaches the model through a relation");
    }
    if watch.single.as_ref().is_some_and(|(m, k)| *m == change.model && keys.contains(k)) {
        return Verdict::Run("concerns the row it reads");
    }
    if watch.list.as_deref() == Some(change.model.as_str()) {
        return Verdict::Ask(keys.clone());
    }
    Verdict::Skip
}

type Run<'a> = Arc<
    dyn Fn(Arc<Session>, SelectionField<'a>) -> futures_util::future::BoxFuture<'a, Result<(FieldValue<'a>, Vec<Arc<Row>>), async_graphql::Error>>
        + Send
        + Sync
        + 'a,
>;

/// Asks whether one of the rows can enter a root list.
type Ask<'a> = Arc<dyn Fn(Arc<Session>, SelectionField<'a>, Vec<String>) -> futures_util::future::BoxFuture<'a, bool> + Send + Sync + 'a>;

struct LiveState<'a> {
    session: Arc<Session>,
    rx: tokio::sync::broadcast::Receiver<Arc<Change>>,
    index: usize,
    held: HashSet<(String, String)>,
    watch: Arc<Watch>,
    run: Run<'a>,
    ask: Option<Ask<'a>>,
    field: SelectionField<'a>,
}

impl<'a> LiveState<'a> {
    /// Waits for a change that concerns the result; `false` when the
    /// engine is gone. The changes arriving within the debounce window
    /// after the first one cause one run, and list probes for their rows
    /// go to Postgres as one query.
    async fn next_change(&mut self) -> bool {
        use tokio::sync::broadcast::error::RecvError;
        let mut asks = Vec::new();
        loop {
            let first = match self.rx.recv().await {
                Ok(change) => self.judge(&change, &mut asks),
                Err(RecvError::Lagged(_)) => return true,
                Err(RecvError::Closed) => return false,
            };
            if first == Some(false) {
                continue;
            }
            let gathered = self.gather(&mut asks).await;
            let run = first == Some(true) || gathered;
            if run {
                return true;
            }
            let ask = self.ask.clone().expect("lists ask");
            let entered = ask(self.session.clone(), self.field, std::mem::take(&mut asks)).await;
            tracing::debug!(entered, "live query probed whether changed rows enter its list");
            if entered {
                return true;
            }
        }
    }

    /// `Some(true)` when the change needs a run, `Some(false)` when it
    /// doesn't concern the result, `None` when its rows went to `asks`.
    fn judge(&self, change: &Change, asks: &mut Vec<String>) -> Option<bool> {
        match verdict(&self.watch, &self.held, change) {
            Verdict::Skip => Some(false),
            Verdict::Run(reason) => {
                tracing::debug!(model = %change.model, reason, "live query runs again");
                Some(true)
            }
            Verdict::Ask(keys) => {
                asks.extend(keys);
                None
            }
        }
    }

    /// Waits out the debounce window and takes in what arrived meanwhile;
    /// `true` when one of those changes needs a run.
    async fn gather(&mut self, asks: &mut Vec<String>) -> bool {
        use tokio::sync::broadcast::error::TryRecvError;
        if let (Some(window), Some(sleep)) = (self.session.inner.debounce, &self.session.inner.sleep) {
            sleep(window).await;
        }
        let mut run = false;
        loop {
            match self.rx.try_recv() {
                Ok(change) => run |= self.judge(&change, asks) == Some(true),
                Err(TryRecvError::Lagged(_)) => run = true,
                Err(_) => return run,
            }
        }
    }
}

/// A live query: runs once, then again after each change that concerns
/// its result (see [`verdict`]).
fn live<'a>(ctx: ResolverContext<'a>, model: ModelId, single: Option<String>, run: Run<'a>, ask: Option<Ask<'a>>) -> SubscriptionFieldFuture<'a> {
    SubscriptionFieldFuture::new(async move {
        let session = session(&ctx)?.clone();
        let field = ctx.ctx.field();
        let mut watch = Watch::new(session.meta(), model, field);
        let name = session.meta().model(model).name.clone();
        match single {
            Some(key) => watch.single = Some((name, key)),
            None => watch.list = Some(name),
        }
        // subscribe before the first run so no change slips through
        let state = LiveState {
            rx: session.inner.pubsub.subscribe(),
            session,
            index: 0,
            held: HashSet::new(),
            watch: Arc::new(watch),
            run,
            ask,
            field,
        };
        Ok(futures_util::stream::unfold(state, |mut s| async move {
            if s.index == usize::MAX {
                return None;
            }
            if s.index > 0 {
                if !s.next_change().await {
                    return None;
                }
                if let Err(e) = s.session.renew().await {
                    // the caller lost its context: end with the reason
                    s.index = usize::MAX;
                    return Some((Err(gql_err(e)), s));
                }
            }
            let event = crate::telemetry::span!("graphql.subscribe.event", rumble.subscription.event_index = s.index);
            let item = tracing::Instrument::instrument((s.run)(s.session.clone(), s.field), event.clone()).await;
            let item = match item {
                Ok((value, rows)) => {
                    s.held.clear();
                    held(s.session.meta(), &rows, &mut s.held);
                    Ok(value)
                }
                Err(e) => {
                    crate::telemetry::fail(&event, &e.message);
                    Err(e)
                }
            };
            s.index += 1;
            Some((item, s))
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(model: &str, kind: ChangeKind, keys: &[&str]) -> Change {
        Change { model: model.into(), rows: Some((kind, keys.iter().map(|k| k.to_string()).collect())) }
    }

    fn run(v: Verdict) -> &'static str {
        match v {
            Verdict::Skip => "skip",
            Verdict::Run(_) => "run",
            Verdict::Ask(_) => "ask",
        }
    }

    #[test]
    fn packs_changes() {
        use crate::pubsub::{pack, unpack, Change};
        let changes = ["posts;update;[\"p1\"]", "posts;update;[\"p2\",\"p1\"]", "users", "users;update;[\"u1\"]", "posts;delete;[\"p3\"]"];
        let messages = pack("i", changes.map(String::from));
        assert_eq!(messages, ["i:posts;update;[\"p1\",\"p2\"]\nusers\nposts;delete;[\"p3\"]"]);
        let back: Vec<Change> = unpack(messages[0].split_once(':').unwrap().1).collect();
        assert_eq!(back.len(), 3);
        // large batches split at the message limit
        let many = (0..2000).map(|i| format!("m{i}"));
        let messages = pack("i", many);
        assert!(messages.len() > 1 && messages.iter().all(|m| m.len() <= 7000));
        assert_eq!(messages.iter().map(|m| unpack(m.split_once(':').unwrap().1).count()).sum::<usize>(), 2000);
    }

    #[test]
    fn verdicts() {
        // users(…) { posts { … } author_of_something }: a list of users with their posts
        let watch = Watch {
            models: ["users", "posts", "orgs"].map(String::from).into(),
            joinable: ["posts"].map(String::from).into(),
            list: Some("users".into()),
            single: None,
        };
        let held: HashSet<(String, String)> =
            [("users", "u1"), ("posts", "p1"), ("orgs", "o1")].map(|(m, k)| (m.into(), k.into())).into();
        let v = |c: Change| run(verdict(&watch, &held, &c));
        assert_eq!(v(Change::any("users")), "run");
        assert_eq!(v(Change::any("comments")), "skip");
        assert_eq!(v(change("users", ChangeKind::Update, &["u1"])), "run");
        assert_eq!(v(change("users", ChangeKind::Delete, &["u2"])), "skip");
        assert_eq!(v(change("users", ChangeKind::Update, &["u2"])), "ask");
        assert_eq!(v(change("users", ChangeKind::Insert, &["u3"])), "ask");
        // a post can join a held user through its foreign key
        assert_eq!(v(change("posts", ChangeKind::Insert, &["p9"])), "run");
        assert_eq!(v(change("posts", ChangeKind::Delete, &["p9"])), "skip");
        // a belongs-to target only changes through the held row pointing at it
        assert_eq!(v(change("orgs", ChangeKind::Update, &["o2"])), "skip");
        assert_eq!(v(change("orgs", ChangeKind::Update, &["o1"])), "run");

        let single = Watch {
            models: ["users"].map(String::from).into(),
            single: Some(("users".into(), "u5".into())),
            ..Default::default()
        };
        // not found yet, then created
        assert_eq!(run(verdict(&single, &HashSet::new(), &change("users", ChangeKind::Insert, &["u5"]))), "run");
        assert_eq!(run(verdict(&single, &HashSet::new(), &change("users", ChangeKind::Insert, &["u6"]))), "skip");
    }

    #[test]
    fn change_messages() {
        let c = change("posts", ChangeKind::Update, &["p1", "[\"a\",\"1\"]"]);
        assert_eq!(Change::decode(&c.encode()), c);
        assert_eq!(Change::decode("posts"), Change::any("posts"));
        let many = Change { model: "posts".into(), rows: Some((ChangeKind::Delete, vec!["x".repeat(100); 100])) };
        assert_eq!(many.encode(), "posts", "too long for NOTIFY: any row");
    }
}
