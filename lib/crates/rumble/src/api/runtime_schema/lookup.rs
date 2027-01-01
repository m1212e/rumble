//! How clients learn of the tables made at runtime, as no schema lists them all:
//! fields to search them, to describe some, and to read one that the schema of
//! the client does not have. MCP offers them as tools.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};

use super::{Access, MOST_TABLES, Runtime, Shared, Words};
use crate::api::{Error, Rumble, Session};
use crate::engine::meta::{ColumnMeta, ModelMeta};
use crate::engine::types::TypedName;
use crate::engine::{CustomField, Engine, Output, ResolveParams, Transport};

/// How many tables a page has without a `limit`, and at most.
const PAGE: usize = 20;
const LARGEST_PAGE: usize = 200;

/// How many tables one page asks the rules for at most: a caller who may read
/// few would have it ask for all.
const ASKED: usize = 5000;

/// How many are asked for at the same time.
const AT_ONCE: usize = 16;

/// Adds the fields, which reach the instance through `live`.
pub(super) fn add(r: &Rumble, live: &Weak<Shared>) {
    let about = "Searches the tables made at runtime that the caller may read, by name. `next` is the `after` of the \
                 next page, null on the last.";
    let args = [("search", "String"), ("after", "String"), ("limit", "Int")];
    field(r, live, "runtimeTables", about, &args, Lookup::search);

    let about = "Describes the fields of tables made at runtime, and what they lead to.";
    field(r, live, "describeRuntimeTables", about, &[("names", "[String!]!")], Lookup::describe);

    let about = "Reads rows of a table made at runtime. `arguments` are those of its query, such as \
                 `{\"where\": {\"amount\": {\"gt\": \"5\"}}, \"orderBy\": {\"day\": \"desc\"}, \"limit\": 10}`.";
    let args = [("name", "String!"), ("arguments", "JSON")];
    field(r, live, "readRuntimeTable", about, &args, Lookup::read);
}

fn field<A, Fut>(
    r: &Rumble,
    live: &Weak<Shared>,
    name: &str,
    about: &str,
    args: &[(&str, &str)],
    answer: fn(Lookup, A) -> Fut,
) where
    A: for<'de> Deserialize<'de> + Send + 'static,
    Fut: Future<Output = Result<Json, Error>> + Send + 'static,
{
    let live = live.clone();
    let resolve = move |params: ResolveParams| -> crate::BoxFuture<Result<_, Error>> {
        let lookup = live.upgrade().map(|live| Lookup { live, session: params.session });
        let args = serde_json::from_value(params.args);
        Box::pin(async move {
            let lookup = lookup.ok_or_else(|| Error::internal("the instance is gone"))?;
            let args = args.map_err(|e| Error::bad_request(format!("invalid arguments: {e}")))?;
            Ok(answer(lookup, args).await?.into())
        })
    };

    let field = CustomField {
        name: name.to_owned(),
        output: Output::Type("JSON!".to_owned()),
        args: args.iter().map(|(name, ty)| TypedName::new(*name, *ty)).collect(),
        description: Some(about.to_owned()),
        resolve: Arc::new(resolve),
        mcp: false,
    };

    r.configure("runtime_schema()", |b| b.schema.query_fields.push(field));
}

/// One caller's questions.
struct Lookup {
    live: Arc<Shared>,
    session: Arc<Session>,
}

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    search: Option<String>,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct Names {
    names: Vec<String>,
}

#[derive(Deserialize)]
struct Read {
    name: String,
    #[serde(default)]
    arguments: Option<Map<String, Json>>,
}

impl Lookup {
    fn runtime(&self) -> Result<&Arc<Runtime>, Error> {
        self.live.runtime().ok_or_else(|| Error::internal("there is no runtime schema"))
    }

    async fn search(self, args: Search) -> Result<Json, Error> {
        let limit = args.limit.unwrap_or(PAGE).clamp(1, LARGEST_PAGE);
        let (search, after) = (args.search.unwrap_or_default(), args.after.unwrap_or_default());
        let found: Vec<(String, String)> = {
            let directory = self.runtime()?.directory.read().unwrap();
            let found = directory.search(&search, &after).into_iter().take(ASKED + 1);
            found.map(|(name, table)| (name.clone(), table.name.clone())).collect()
        };

        let end = found.last().map(|(name, _)| name.clone());
        let lookup = &self;
        let asked = stream::iter(found.into_iter().take(ASKED));
        let mut answers = asked
            .map(|(name, table)| async move { Ok::<_, Error>((name, lookup.may_read(&table).await?)) })
            .buffered(AT_ONCE);
        let (mut names, mut last) = (Vec::new(), None);
        while names.len() < limit
            && let Some(answer) = answers.next().await
        {
            let (name, is_readable) = answer?;
            last = Some(name.clone());
            names.extend(is_readable.then_some(name));
        }

        let is_last = last.is_none() || last == end;
        Ok(json!({ "names": names, "next": last.filter(|_| !is_last) }))
    }

    async fn may_read(&self, table: &str) -> Result<bool, Error> {
        let Some(rules) = &self.runtime()?.schema.rules else { return Ok(false) };
        Ok(!rules(self.session.ctx(), Access::listed(table, self.session.is_ai())).await?.is_empty())
    }

    async fn describe(self, args: Names) -> Result<Json, Error> {
        if args.names.len() > MOST_TABLES {
            return Err(Error::bad_request(format!("describes {MOST_TABLES} tables at once at most")));
        }

        let Some(engine) = self.engine(args.names.iter().cloned().collect()).await? else { return Ok(json!([])) };
        let session = self.session.on(engine.clone());
        let mut described = Vec::new();
        for name in args.names {
            let Ok(model) = engine.meta().by_name(&name) else { continue };
            let Some(rules) = &self.runtime()?.schema.rules else { continue };
            let Some(table) = self.runtime()?.directory.read().unwrap().get(&name).map(|listed| listed.name.clone())
            else {
                continue;
            };

            let access = Access::new(&table, model.id, "read", session.shared_meta()).with_ai(session.is_ai());
            let grants = rules(session.ctx(), access).await?;
            if grants.is_empty() {
                continue;
            }

            let shows = |column: &ColumnMeta| {
                grants.iter().any(|grant| grant.columns.as_ref().is_none_or(|columns| columns.contains(&column.name)))
            };
            described.push(description(&engine, model, shows));
        }

        Ok(Json::Array(described))
    }

    async fn read(self, args: Read) -> Result<Json, Error> {
        let unknown = || Error::not_found(format!("there is no table `{}`", args.name));
        let engine = self.engine(HashSet::from([args.name.clone()])).await?.ok_or_else(unknown)?;
        let transport = if self.session.is_ai() { Transport::Mcp } else { Transport::Rest };
        let session = engine.session_via(self.session.ctx(), transport);
        engine.read_list(&args.name, args.arguments.unwrap_or_default(), session).await.ok_or_else(unknown)?
    }

    async fn engine(&self, names: HashSet<String>) -> Result<Option<Engine>, Error> {
        self.runtime()?.engine(&self.live, &Words::whole(names)).await
    }
}

fn description(engine: &Engine, model: &ModelMeta, shows: impl Fn(&ColumnMeta) -> bool) -> Json {
    let meta = engine.meta();
    let columns = model.columns.iter().filter(|column| shows(column)).map(|column| {
        let item = meta.type_name(column.kind);
        let ty = if column.list { format!("[{item}!]") } else { item.to_owned() };
        json!({ "name": column.name, "type": ty, "nullable": column.nullable, "key": column.primary_key })
    });

    let relations = model.relations.iter().map(
        |relation| json!({ "name": relation.name, "leads to": meta.model(relation.target).name, "many": relation.many }),
    );
    json!({ "name": model.name, "fields": columns.collect::<Vec<_>>(), "relations": relations.collect::<Vec<_>>() })
}
