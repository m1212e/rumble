//! Data that is in no table of the app, here flights that another system has.
//! Clients query them like a table. Start it with
//! `cargo run -p rumble-example --example entities` and try it:
//!
//! ```sh
//! ask() { curl localhost:3000/graphql -H 'content-type: application/json' -H "x-user: $1" -d "{\"query\": \"$2\"}"; echo; }
//!
//! # Ada plans the flights and sees all of them
//! ask ada '{ flight(where: { seats: { gt: 150 } }, orderBy: { seats: desc }) { number seats aircraft { maker } } }'
//! ask ada '{ flightCount(where: { aircraft: { maker: { eq: \"Airbus\" } } }) }'
//!
//! # Bob has no seats to see: for him there is no such field
//! ask bob '{ flight { number } }'
//! ask bob '{ flight { seats } }'
//! ```
//!
//! No schema lists the entities, as there may be thousands. A client that loads one says
//! which it needs: <http://localhost:3000/graphql?tables=flight,aircraft>.

use std::cmp::Ordering;
use std::sync::Arc;

use rumble::{
    Entity, EntityNames, EntityQuery, Error, Json, Raw, RequestHead, Resolve, RuntimeSchema, RuntimeTables, TableGrant,
};
use serde_json::json;
use toasty_driver_postgresql::PostgreSQL;

struct Caller {
    name: String,
}

/// A real server would check a session or a token here.
async fn caller(request: RequestHead) -> Result<Caller, Error> {
    let name = request.headers.get("x-user").and_then(|name| name.to_str().ok());
    Ok(Caller { name: name.ok_or_else(|| Error::unauthenticated("Say who you are in `x-user`."))?.to_owned() })
}

/// What the entities look like that a request names, and then those that their
/// relations lead to. A real app would look them up by `asked.names()`. rumble asks at
/// every request, so what is changed there counts at the next one.
///
/// What is missing does not exist for the caller, so this is where rights on entities and
/// their fields are.
async fn describe(caller: Arc<Caller>, asked: EntityNames) -> Result<Vec<Entity>, Error> {
    let flight = Entity::new("Flight").field("number", "String!").relation("aircraft", "Aircraft");
    let flight = if caller.name == "ada" { flight.field("seats", "Int") } else { flight };
    let aircraft = Entity::new("Aircraft").description("What a flight is flown with").field("maker", "String");

    let mut described = Vec::new();
    if asked.has("Flight") {
        described.push(flight);
    }

    if asked.has("Aircraft") {
        described.push(aircraft);
    }

    Ok(described)
}

/// Reads the rows of an entity, or counts them. A real app would make a query for the
/// other system of it, with the rights of `r.context` on the rows.
async fn load(r: Resolve<Caller, EntityQuery>) -> Result<Raw, Error> {
    let EntityQuery { entity, count, filter, order_by, limit, offset } = r.args;
    let mut rows = Vec::new();
    for row in rows_of(&entity) {
        if matches(&filter, &row)? {
            rows.push(row);
        }
    }

    if count {
        return Ok(Raw(json!(rows.len())));
    }

    rows.sort_by(|a, b| {
        let by = order_by.iter().map(|by| {
            let order = compare(&a[&by.field], &b[&by.field]);
            if by.descending { order.reverse() } else { order }
        });
        by.fold(Ordering::Equal, Ordering::then)
    });

    let limit = limit.map_or(usize::MAX, |limit| limit as usize);
    Ok(Raw(rows.into_iter().skip(offset as usize).take(limit).collect()))
}

fn rows_of(entity: &str) -> Vec<Json> {
    let (airbus, boeing) = (json!({ "maker": "Airbus" }), json!({ "maker": "Boeing" }));
    match entity {
        "Aircraft" => vec![airbus, boeing],
        _ => vec![
            json!({ "number": "LH1", "seats": 180, "aircraft": airbus }),
            json!({ "number": "LH2", "seats": 410, "aircraft": boeing }),
            json!({ "number": "LH3", "seats": 90, "aircraft": airbus }),
        ],
    }
}

/// Whether a row, or one that it leads to, is what the `where` asks for. An operator
/// that it doesn't know is an error: without it, there would be too many rows.
fn matches(filter: &Json, row: &Json) -> Result<bool, Error> {
    for (name, value) in filter.as_object().into_iter().flatten() {
        let items = || value.as_array().into_iter().flatten().map(|item| matches(item, row));
        let is_match = match name.as_str() {
            "AND" => items().collect::<Result<Vec<_>, _>>()?.into_iter().all(|one| one),
            "OR" => items().collect::<Result<Vec<_>, _>>()?.into_iter().any(|one| one),
            "NOT" => !matches(value, row)?,
            "eq" => row == value,
            "ne" => row != value,
            "gt" => compare(row, value).is_gt(),
            "lt" => compare(row, value).is_lt(),
            field if row.is_object() => matches(value, &row[field])?,
            operator => return Err(Error::bad_request(format!("Flights can't be filtered by `{operator}`."))),
        };

        if !is_match {
            return Ok(false);
        }
    }

    Ok(true)
}

fn compare(a: &Json, b: &Json) -> Ordering {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        _ => a.as_str().cmp(&b.as_str()),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into());

    // the tables that people make are another matter, see the example `runtime_tables`:
    // this app has none, and nobody may read any
    let nobody = |_: Arc<Caller>, _: RuntimeTables| async { Ok(Vec::<TableGrant>::new()) };
    let r = rumble::rumble()
        .models(toasty::models!())
        .driver(PostgreSQL::new(url.as_str())?)
        .context(caller)
        .rest(true)
        .api_docs(true)
        .runtime_schema(RuntimeSchema::new("reports", nobody).entities(describe, load))
        .connect()
        .await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    println!("GraphiQL: http://localhost:3000/graphql");
    axum::serve(listener, rumble::axum::router(r)).await?;
    Ok(())
}
