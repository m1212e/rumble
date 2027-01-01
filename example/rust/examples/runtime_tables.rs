//! Tables that people make while the app runs, here reports, and rights that
//! people give each other. Start it with
//! `cargo run -p rumble-example --example runtime_tables` and try it:
//!
//! ```sh
//! ask() { curl localhost:3000/graphql -H 'content-type: application/json' -H "x-user: $1" -d "{\"query\": \"$2\"}"; echo; }
//!
//! # Ada is the boss and may read every incident, Bob none: for him there is no such report
//! ask 1 '{ incidents { title severity site { terminal } } }'
//! ask 2 '{ incidents { title } }'
//!
//! # Ada shares the titles of terminal T1, and Bob those of them that are severe
//! ask 1 'mutation { share(table: \"t2\", with: 2, columns: [\"id\", \"f1\", \"f2\", \"f3\"], terminal: \"T1\") }'
//! ask 2 'mutation { share(table: \"t2\", with: 3, columns: [\"id\", \"f1\", \"f4\"], terminal: \"T2\") }'
//! ask 2 '{ incidents { title severity } }'
//!
//! # Bob could not give Cleo more than he has: no row is of both terminals
//! ask 3 '{ incidents { title } }'
//! ```
//!
//! Design another report. The API has it with the next request:
//!
//! ```sh
//! ask 1 'mutation { design(name: \"visits\", columns: [\"guest\", \"day\"]) }'
//! ask 1 '{ visits { id guest day } }'
//! ```
//!
//! There may be a hundred thousand reports, so no schema lists them all. Clients
//! find theirs with `runtimeTables(search: "inc")`, `describeRuntimeTables` and
//! `readRuntimeTable`, which are tools for AI agents as well. Everything that
//! loads a schema says which tables it needs: GraphiQL and code generators at
//! <http://localhost:3000/graphql?tables=incidents,sites>, and the OpenAPI
//! document at <http://localhost:3000/api/openapi.json?tables=incidents>. Each
//! shows what the caller may read.

use std::collections::HashMap;
use std::sync::Arc;

use rumble::{Condition, Error, RequestHead, Resolve, Rumble, RuntimeSchema, RuntimeTables, TableGrant, field};
use toasty::Db;
use toasty_driver_postgresql::PostgreSQL;

type AnyError = Box<dyn std::error::Error + Send + Sync>;

/// A real app has the first three tables in a migration, and makes the others when
/// someone designs a report, as [`design`] does. Their names and columns are numbers, so that
/// renaming a report changes a comment and no table.
///
/// `@references` leads to another report without a foreign key. Postgres doesn't
/// check it, but with thousands of reports that lead to the sites, foreign keys
/// would have it look into each of them to delete one site.
const TABLES: &str = r#"
do $$ begin
    create table if not exists employees (id int primary key, name text not null);
    insert into employees values (1, 'Ada'), (2, 'Bob'), (3, 'Cleo') on conflict do nothing;
    create table if not exists designs (id serial primary key, name text not null unique);
    create table if not exists report_rights (
        id serial primary key, table_name text not null, user_id int not null references employees,
        columns jsonb, rows jsonb, given_from int references report_rights on delete cascade);
    create index if not exists report_rights_of on report_rights (user_id, table_name);

    create schema if not exists reports;
    if to_regclass('reports.t2') is null then
        create table reports.t1 (id int primary key, f1 text);
        comment on table reports.t1 is '@name sites';
        comment on column reports.t1.f1 is '@name terminal';
        insert into reports.t1 values (1, 'T1'), (2, 'T2');

        create table reports.t2 (id int primary key, f1 text, f2 int, f3 int, f4 int references employees);
        comment on table reports.t2 is '@name incidents';
        comment on column reports.t2.f1 is '@name title';
        comment on column reports.t2.f2 is '@name severity';
        comment on column reports.t2.f3 is '@name site @references reports.t1';
        comment on column reports.t2.f4 is '@name reporter';
        insert into reports.t2 values (1, 'Lost bag', 1, 1, 2), (2, 'Smoke', 3, 1, 3), (3, 'Power cut', 3, 2, 3);
        insert into designs (name) values ('sites'), ('incidents');
        insert into report_rights (table_name, user_id) values ('t1', 1), ('t2', 1);
    end if;
end $$"#;

#[derive(Debug, toasty::Model)]
#[table = "employees"]
struct Employee {
    #[key]
    id: i32,
    name: String,
}

/// A report that someone designed. Its table is called `t` and the id.
#[derive(Debug, toasty::Model)]
#[table = "designs"]
struct Design {
    #[key]
    #[auto]
    id: i32,

    #[unique]
    name: String,
}

/// Lets someone read a report. It is not in the API, and the app would not start if it
/// were: whoever could write it could read everything.
#[derive(Debug, Clone, toasty::Model)]
#[table = "report_rights"]
struct Right {
    #[key]
    #[auto]
    id: i32,

    /// As the database calls it. This name stays when the report gets another one.
    table_name: String,
    user_id: i32,

    /// Like `["id", "f1"]`, as the database calls them as well. Every column without.
    #[column(type = jsonb)]
    columns: Option<toasty::Json<Vec<String>>>,

    /// Every row without.
    #[column(type = jsonb)]
    rows: Option<toasty::Json<Condition>>,

    /// The right of the boss that this one was made from.
    given_from: Option<i32>,
}

struct Caller {
    user_id: i32,
}

/// A real server would check a session or a token here.
async fn caller(request: RequestHead) -> Result<Caller, Error> {
    let id = request.headers.get("x-user").and_then(|id| id.to_str().ok()?.parse().ok());
    Ok(Caller { user_id: id.ok_or_else(|| Error::unauthenticated("Say who you are in `x-user`."))? })
}

/// Who may read which reports. rumble asks at every request, for all the reports
/// that it may mean at once, and again for every result of a subscription: a
/// right that is given or taken counts at once. A report without one does not
/// exist for the caller.
async fn rights(mut db: Db, caller: Arc<Caller>, tables: RuntimeTables) -> Result<Vec<TableGrant>, Error> {
    let of_tables = Right::fields().table_name().in_list(tables.names().to_vec());
    let own = Right::filter(of_tables.and(Right::fields().user_id().eq(caller.user_id))).exec(&mut db).await?;

    // what they were made from, one level after the other
    let mut all: HashMap<i32, Right> = own.iter().map(|right| (right.id, right.clone())).collect();
    let mut missing: Vec<i32> = own.iter().filter_map(|right| right.given_from).collect();
    while !missing.is_empty() {
        let above = Right::filter(Right::fields().id().in_list(missing)).exec(&mut db).await?;
        missing = above.iter().filter_map(|right| right.given_from).filter(|id| !all.contains_key(id)).collect();
        all.extend(above.into_iter().map(|right| (right.id, right)));
    }

    own.iter().map(|right| within_all_above(right, &all)).collect()
}

/// What a right allows: never more than the one it was made from does by now.
/// Taking something from the boss takes it from everyone below.
fn within_all_above(right: &Right, all: &HashMap<i32, Right>) -> Result<TableGrant, Error> {
    let mut grant = TableGrant::read(&right.table_name);
    let mut next = Some(right);
    while let Some(right) = next {
        // each of them narrows it further
        if let Some(toasty::Json(columns)) = &right.columns {
            grant = grant.columns(columns.clone());
        }

        if let Some(toasty::Json(rows)) = &right.rows {
            grant = grant.when(rows.clone());
        }

        let gone = || Error::internal("the right this one was made from is gone");
        next = right.given_from.map(|id| all.get(&id).ok_or_else(gone)).transpose()?;
    }

    Ok(grant)
}

#[derive(rumble::Args)]
struct Share {
    table: String,
    with: i32,

    /// By their names in the database, which the form of a real app would know.
    columns: Vec<String>,

    /// Only the incidents there.
    terminal: Option<String>,
}

/// Gives someone a part of every right the caller has on a report.
///
/// The condition comes from the app and not as JSON from the client. Conditions
/// see every column and row, also those their author can't: with
/// `{"f2": {"gt": 2}}` one could find out a severity that is hidden. An app
/// that takes them from people has to check what they name.
async fn share(mut db: Db, rumble: Rumble, r: Resolve<Caller, Share>) -> Result<i32, Error> {
    let Share { table, with, columns, terminal } = r.args;
    let of_caller = Right::fields().user_id().eq(r.context.user_id);
    let own = Right::filter(of_caller.and(Right::fields().table_name().eq(&table))).exec(&mut db).await?;
    if own.is_empty() {
        return Err(Error::not_found(format!("There is no report `{table}`.")));
    }

    // over the reference to the site, a report that the other one needs no right for
    let rows = terminal.map(|terminal| field("f3").to("f1").eq(terminal));
    let given = TableGrant::read(&table).columns(columns.clone());
    // before it is stored: one that is wrong fails every read of the report
    rumble.check_grant(&rows.iter().cloned().fold(given, TableGrant::when)).await?;
    for right in &own {
        let given = Right::create().table_name(&table).user_id(with);
        let given = given.columns(toasty::Json(columns.clone())).rows(rows.clone().map(toasty::Json));
        given.given_from(right.id).exec(&mut db).await?;
    }

    Ok(own.len() as i32)
}

#[derive(rumble::Args)]
struct NewReport {
    name: String,

    /// All of them hold text here.
    columns: Vec<String>,
}

/// Makes the table of a new report, which its author may read, and then has rumble
/// look at it.
async fn design(mut db: Db, rumble: Rumble, r: Resolve<Caller, NewReport>) -> Result<String, Error> {
    let NewReport { name, columns } = r.args;
    // they go into the SQL below
    let is_plain = |name: &String| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric());
    if !is_plain(&name) || !columns.iter().all(is_plain) {
        return Err(Error::bad_request("Names have only letters and digits."));
    }

    let mut tx = db.transaction().await?;
    let table = format!("t{}", Design::create().name(&name).exec(&mut tx).await?.id);
    let fields: String = (1..=columns.len()).map(|number| format!(", f{number} text")).collect();
    let mut statements = vec![
        format!("create table reports.{table} (id serial primary key{fields})"),
        format!("comment on table reports.{table} is '@name {name}'"),
    ];
    statements.extend(
        columns
            .iter()
            .zip(1..)
            .map(|(column, number)| format!("comment on column reports.{table}.f{number} is '@name {column}'")),
    );

    for statement in statements {
        toasty::sql::statement(statement).exec(&mut tx).await?;
    }

    Right::create().table_name(&table).user_id(r.context.user_id).exec(&mut tx).await?;
    tx.commit().await?;

    // only now can others see the table. This tells the other instances as well, if
    // the app has a `pubsub`.
    let refreshed = rumble.refresh_tables([&table]).await?;
    match refreshed.skipped.first() {
        Some(problem) => Err(Error::bad_request(problem)),
        None => Ok(table),
    }
}

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into());

    let mut db = Db::builder().models(toasty::models!(Right, Design)).build(PostgreSQL::new(url.as_str())?).await?;
    toasty::sql::statement(TABLES).exec(&mut db).await?;

    let asked = db.clone();
    let reports =
        RuntimeSchema::new("reports", move |caller, tables| rights(asked.clone(), caller, tables)).rights_in::<Right>();
    let r = rumble::rumble()
        .models(toasty::models!(Employee))
        .driver(PostgreSQL::new(url.as_str())?)
        .context(caller)
        .rest(true)
        .mcp(true)
        .api_docs(true)
        .runtime_schema(reports)
        .connect()
        .await?;

    // what the app defines itself, as without reports
    r.abilities::<Employee>().allow("read");
    r.implement_object::<Employee>();
    r.implement_query::<Employee>();

    let (sharing, designing) = ((db.clone(), r.clone()), (db, r.clone()));
    r.mutation_field("share").resolve(move |r: Resolve<Caller, Share>| share(sharing.0.clone(), sharing.1.clone(), r));
    r.mutation_field("design")
        .resolve(move |r: Resolve<Caller, NewReport>| design(designing.0.clone(), designing.1.clone(), r));

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    println!("GraphiQL: http://localhost:3000/graphql");
    axum::serve(listener, rumble::axum::router(r)).await?;
    Ok(())
}
