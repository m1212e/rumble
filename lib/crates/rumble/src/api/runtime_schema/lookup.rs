//! How clients learn of the tables made at runtime, as no schema lists them all:
//! fields to search them, to describe some, and to read one that the schema of
//! the client does not have. MCP offers them as tools.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use serde::Deserialize;
use serde_json::{Map, Value as Json, json};

use super::grants::{ASKED_AT_ONCE, Granted};
use super::names::{Extent, Names};
use super::runtime::Runtime;
use super::slices::Needs;
use crate::api::instance::Shared;
use crate::api::{Error, Session};
use crate::engine::graphql::is_internal;
use crate::engine::meta::{Meta, ModelMeta, RelationMeta};
use crate::engine::types::TypedName;
use crate::engine::{Builder, Caller, CustomField, Output, ResolveParams, Transport};

/// How many tables a page has without a `limit`, and at most.
const PAGE: usize = 20;
const LARGEST_PAGE: usize = 200;

/// How many tables one search looks at, for who may read few of them.
const SEARCHED: usize = 5 * ASKED_AT_ONCE;

/// The field that searches.
pub(super) const SEARCH: &str = "runtimeTables";

/// How many are described at once.
const DESCRIBED: usize = 50;

/// Adds the fields, which reach the instance through `live`.
pub(super) fn add(b: &mut Builder, live: &Weak<Shared>) {
    let about = "Searches the tables made at runtime that the caller may read, by name. `next` is the `after` of the \
                 next page, null when there is none; also a page with few names or none can have one.";
    let args = [("search", "String"), ("after", "String"), ("limit", "Int")];
    field(b, live, SEARCH, about, &args, Lookup::search);

    let about = "Describes the fields of tables made at runtime, and what they lead to.";
    field(b, live, "describeRuntimeTables", about, &[("names", "[String!]!")], Lookup::describe);

    let about = "Reads rows of a table made at runtime. `arguments` are those of its query, such as \
                 `{\"where\": {\"amount\": {\"gt\": \"5\"}}, \"orderBy\": {\"day\": \"desc\"}, \"limit\": 10}`.";
    let args = [("name", "String!"), ("arguments", "JSON")];
    field(b, live, "readRuntimeTable", about, &args, Lookup::read);
}

fn field<A, Fut>(
    b: &mut Builder,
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

    b.schema.query_fields.push(field);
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
struct Describe {
    names: Vec<String>,
}

#[derive(Deserialize)]
struct Read {
    name: String,
    #[serde(default)]
    arguments: Option<Map<String, Json>>,
}

impl Lookup {
    fn runtime(&self) -> Result<&Runtime, Error> {
        self.live.runtime()
    }

    fn caller(&self) -> Caller {
        Caller { ctx: self.session.ctx(), is_ai: self.session.is_ai() }
    }

    async fn search(self, args: Search) -> Result<Json, Error> {
        let limit = args.limit.unwrap_or(PAGE).clamp(1, LARGEST_PAGE);
        let (search, after) = (args.search.unwrap_or_default(), args.after.unwrap_or_default());
        let (after, skipped) = position(&after);
        let found = self.runtime()?.directory.read().unwrap().search(&search, after);
        let found = found.get(skipped..).unwrap_or_default();

        // one more than a page tells whether there is another: nothing else may, as
        // it would tell of a table that the caller can't read
        let mut names = Vec::new();
        for tables in found.chunks(ASKED_AT_ONCE).take(SEARCHED / ASKED_AT_ONCE) {
            let asked = tables.iter().map(|(_, table)| table.clone()).collect();
            let granted = self.runtime()?.ask(&self.caller(), asked).await?;
            names.extend(tables.iter().filter(|(_, table)| granted.contains_key(table)).map(|(name, _)| name));
            if names.len() > limit {
                break;
            }
        }

        let next = if names.len() > limit {
            names.truncate(limit);
            names.last().map(|name| (*name).clone())
        } else {
            // the name of the last one it looked at would tell of it
            (found.len() > SEARCHED).then(|| format!("{after}:{}", skipped + SEARCHED))
        };

        Ok(json!({ "names": names, "next": next }))
    }

    async fn describe(self, args: Describe) -> Result<Json, Error> {
        if args.names.len() > DESCRIBED {
            return Err(Error::bad_request(format!("describes {DESCRIBED} tables at once at most")));
        }

        let runtime = self.runtime()?;
        let asked: BTreeSet<String> = {
            let directory = runtime.directory.read().unwrap();
            let named = || args.names.iter().filter_map(|name| directory.table(name));
            named().chain(named().flat_map(|table| directory.targets(table))).cloned().collect()
        };

        let granted = runtime.ask(&self.caller(), asked.into_iter().collect()).await?;
        // only its models are looked at
        let needs = Needs { extent: Extent::Related(0), ..Needs::default() };
        let engine = runtime.engine_for(&self.live, granted.clone(), needs, &self.caller()).await?;
        let Some(engine) = engine else { return Ok(json!([])) };
        let models = args.names.iter().filter(|name| self.is_granted(&granted, name));
        let models = models.filter_map(|name| engine.meta().by_name(name).ok());
        Ok(models.map(|model| self.description(engine.meta(), model, &granted)).collect())
    }

    /// Whether the caller may read the table with this name in the API.
    fn is_granted(&self, granted: &Granted, name: &str) -> bool {
        let Ok(runtime) = self.live.runtime() else { return false };
        runtime.directory.read().unwrap().table(name).is_some_and(|table| granted.contains_key(table))
    }

    fn description(&self, meta: &Meta, model: &ModelMeta, granted: &Granted) -> Json {
        let columns = model.columns.iter().filter(|column| !is_internal(&column.name)).map(|column| {
            let item = meta.type_name(column.kind);
            let ty = if column.list { format!("[{item}!]") } else { item.to_owned() };
            json!({ "name": column.name, "type": ty, "nullable": column.nullable, "key": column.primary_key })
        });

        // those a client can follow
        let is_shown = |relation: &&RelationMeta| {
            let outline = self.live.runtime().ok().and_then(|runtime| runtime.app.get()).map(|app| &app.outline);
            let is_object = outline.is_some_and(|outline| outline.has_object(relation.target));
            let target = &meta.model(relation.target).name;
            !is_internal(&relation.name) && (is_object || self.is_granted(granted, target))
        };

        let relations = model.relations.iter().filter(is_shown).map(|relation| {
            json!({ "name": relation.name, "leads to": meta.model(relation.target).name, "many": relation.many })
        });

        json!({
            "name": model.name,
            "fields": columns.collect::<Vec<_>>(),
            "relations": relations.collect::<Vec<_>>(),
        })
    }

    async fn read(self, args: Read) -> Result<Json, Error> {
        let unknown = || Error::not_found(format!("there is no table `{}`", args.name));
        if self.runtime()?.directory.read().unwrap().table(&args.name).is_none() {
            return Err(unknown());
        }

        let arguments = args.arguments.unwrap_or_default();
        let names = Names::of_read(&args.name, &arguments);
        let engine = self.runtime()?.engine(&self.live, &names, &self.caller()).await?;
        let engine = engine.ok_or_else(unknown)?;

        let transport = if self.session.is_ai() { Transport::Mcp } else { Transport::Rest };
        let session = engine.session_via(self.session.ctx(), transport);
        engine.read_list(&args.name, arguments, session).await.ok_or_else(unknown)?
    }
}

/// Where a page begins: after a name, and how many tables behind it were looked at
/// already. No name has a colon.
fn position(after: &str) -> (&str, usize) {
    let (name, skipped) = after.split_once(':').unwrap_or((after, ""));
    (name, skipped.parse().unwrap_or_default())
}
