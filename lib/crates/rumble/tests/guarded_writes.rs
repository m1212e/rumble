//! What writes through the guarded API store, answer and undo: rows the caller
//! can't read, columns the model fills in, actions of your own and composite
//! keys. Against Postgres: DATABASE_URL or the local dev database.

mod support;

use std::sync::Arc;

use rumble::{Error, Raw, Resolve, Rumble};
use serde_json::{Value as Json, json};
use support::{Database, data};
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug, toasty::Model)]
#[table = "accounts"]
struct Account {
    #[key]
    id: i64,
    name: String,
    // read rules leave it out, and it can't be `None`
    pin: String,
    note: Option<String>,
}

#[derive(Debug, toasty::Model)]
#[table = "owners"]
struct Owner {
    #[key]
    id: i64,
    #[has_many(pair = owner)]
    tasks: toasty::Deferred<Vec<Task>>,
}

#[derive(Debug, toasty::Model)]
#[table = "tasks"]
struct Task {
    #[key]
    id: i64,
    title: String,
    #[default("open".to_string())]
    state: String,
    #[update("rumble".to_string())]
    changed_by: String,
    // the database has a default for it
    place: Option<String>,
    #[index]
    owner_id: Option<i64>,
    #[belongs_to(key = owner_id, references = id)]
    owner: toasty::Deferred<Option<Owner>>,
}

#[derive(Debug, toasty::Model)]
#[table = "stock"]
#[key(shop, item)]
struct Stock {
    shop: String,
    item: i64,
    amount: i64,
}

async fn connect(name: &str) -> (Database, Rumble) {
    let database = Database::new(
        &format!("writes_{name}"),
        "create table accounts (id bigint primary key, name text not null, pin text not null, note text);
         insert into accounts values (1, 'Ada', '1111', null), (2, 'Bob', '2222', 'vip');
         create table owners (id bigint primary key);
         insert into owners values (1);
         create table tasks (id bigint primary key, title text not null, state text not null,
            changed_by text not null, place text default 'office', owner_id bigint references owners);
         insert into tasks values (1, 'water', 'open', 'sql', null, 1);
         create table stock (shop text, item bigint, amount bigint not null, primary key (shop, item));
         insert into stock values ('north', 1, 5), ('north', 2, 6), ('south', 1, 7), ('south', 2, 8);",
    );

    let r = rumble::rumble()
        .models(toasty::models!(Account, Owner, Task, Stock))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .connect()
        .await
        .unwrap();

    r.query_field("one").resolve(|_: Resolve<()>| async { Ok(1) });
    (database, r)
}

/// Runs `write` as a mutation that must not fail; what it answers.
async fn run<F, Fut>(r: Rumble, write: F) -> Json
where
    F: Fn(Resolve<(), Raw>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Raw, Error>> + Send + 'static,
{
    r.mutation_field("run").returns("JSON").resolve(write);
    data(&r, Arc::new(()), "mutation { run }").await["run"].take()
}

/// What a call answered, or the message it failed with.
fn answer<T>(result: Result<T, Error>, show: impl FnOnce(T) -> Json) -> Json {
    result.map_or_else(|e| json!({ "failed": e.message() }), show)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_insert_answers_with_what_the_caller_may_read_and_stores_everything() {
    let (database, r) = connect("answers").await;
    r.abilities::<Account>().allow("create");
    r.abilities::<Account>()
        .allow("read")
        .columns(|a| (a.id(), a.name(), a.pin()))
        .when(Account::fields().name().ne("hidden"));

    let out = run(r, |r| async move {
        let account = |id: i64, name: &str| Account::create().id(id).name(name).pin("0").note("vip");
        let hidden = r.guarded.insert(account(3, "hidden")).await?;
        let shown = r.guarded.insert(account(4, "shown")).await?;
        let some = r.guarded.insert_many([account(5, "hidden"), account(6, "shown")]).await?;
        Ok(Raw(json!({
            "hidden": hidden.map(|a| a.id),
            "shown": shown.map(|a| (a.id, a.note)),
            "some": some.iter().map(|a| a.id).collect::<Vec<_>>(),
        })))
    })
    .await;

    assert_eq!(out, json!({ "hidden": null, "shown": [4, null], "some": [6] }));
    let stored = database.sql("select id, name, note from accounts where id > 2 order by id");
    assert_eq!(stored, "3|hidden|vip\n4|shown|vip\n5|hidden|vip\n6|shown|vip");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_refused_row_keeps_the_others_of_its_insert_out() {
    let (database, r) = connect("all_or_none").await;
    r.abilities::<Account>().allow("read");
    r.abilities::<Account>().allow("create").when(Account::fields().name().ne("root"));

    let out = run(r, |r| async move {
        let account = |id: i64, name: &str| Account::create().id(id).name(name).pin("0");
        let refused = r.guarded.insert_many([account(3, "Cleo"), account(4, "root"), account(5, "Eve")]).await;
        let added = r.guarded.insert_many([account(6, "Fay"), account(7, "Gus")]).await?;
        Ok(Raw(json!([answer(refused, |rows| json!(rows.len())), added.len()])))
    })
    .await;

    assert_eq!(out, json!([{ "failed": "Not allowed to create this `account`" }, 2]));
    assert_eq!(database.sql("select id from accounts order by id"), "1\n2\n6\n7");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_insert_adds_nothing() {
    let (database, r) = connect("failed_insert").await;
    r.abilities::<Account>().allow("read").columns(|a| (a.id(), a.name()));
    r.abilities::<Account>().allow("create");

    let out = run(r, |r| async move {
        let added = r.guarded.insert(Account::create().id(3).name("Cleo").pin("3333")).await;
        Ok(Raw(answer(added, |row| json!(row.map(|a| a.id)))))
    })
    .await;

    let failed = out.get("failed").is_some();
    let stored = database.sql("select id from accounts where id = 3");
    assert!(!failed || stored.is_empty(), "the insert failed and its row stayed: {out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_counted_write_changes_what_the_caller_may() {
    let (database, r) = connect("counted").await;
    r.abilities::<Stock>().allow(["update", "delete"]).when(Stock::fields().amount().lt(8));

    let out = run(r, |r| async move {
        let south = || Stock::filter(Stock::fields().shop().eq("south"));
        let north = || Stock::filter(Stock::fields().shop().eq("north"));
        let updated = r.guarded.update_count(south(), |s| s.amount(3)).await?;
        // these rows would leave the rule
        let refused = r.guarded.update_count(north(), |s| s.amount(9)).await;
        // a page has to know its rows
        let paged = r.guarded.update_count(north().order_by(Stock::fields().item().desc()).limit(1), |s| s.amount(4));
        let paged = paged.await?;
        let deleted = r.guarded.delete_count(south()).await?;
        Ok(Raw(json!([updated, answer(refused, |n| json!(n)), paged, deleted])))
    })
    .await;

    let refused = "Not allowed to update this `stock` like that";
    assert_eq!(out, json!([1, { "failed": refused }, 1, 1]));
    assert_eq!(database.sql("select * from stock order by 1, 2"), "north|1|5\nnorth|2|4\nsouth|2|8");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_constraint_says_what_is_wrong() {
    let (_database, r) = connect("constraints").await;
    r.abilities::<Account>().allow("create");
    r.abilities::<Task>().allow("create");
    r.abilities::<Owner>().allow("delete");

    let out = run(r, |r| async move {
        let told = |e: Error| json!([e.message(), e.code().map(|code| code.name()), e.columns()]);
        let taken = r.guarded.insert(Account::create().id(1).name("Eve").pin("0")).await.unwrap_err();
        let said = std::error::Error::source(&taken).map(ToString::to_string).unwrap_or_default();
        assert!(said.contains("accounts_pkey"), "{said}");

        let dangling = r.guarded.insert(Task::create().id(2).title("x").owner_id(9)).await.unwrap_err();
        let referred = r.guarded.delete(Owner::filter(Owner::fields().id().eq(1))).await.unwrap_err();
        Ok(Raw(json!([told(taken), told(dangling), told(referred)])))
    })
    .await;

    assert_eq!(
        out,
        json!([
            ["Another `account` has the same values.", "CONFLICT", ["id"]],
            ["This `task` refers to a row that does not exist.", "BAD_REQUEST", ["ownerId"]],
            ["Other rows still refer to this `owner`.", "CONFLICT", []],
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_update_or_delete_changes_nothing() {
    let (database, r) = connect("failed_update").await;
    r.abilities::<Account>().allow("read").columns(|a| (a.id(), a.name()));
    r.abilities::<Account>().allow(["update", "delete"]);

    let out = run(r, |r| async move {
        let updated = r.guarded.update(Account::filter_by_id(1), |a| a.name("changed")).await;
        let deleted = r.guarded.delete(Account::filter_by_id(2)).await;
        Ok(Raw(json!([answer(updated, |rows| json!(rows.len())), answer(deleted, |rows| json!(rows.len()))])))
    })
    .await;

    let failed = |i: usize| out[i].get("failed").is_some();
    let updated = database.sql("select name from accounts where id = 1") == "changed";
    let deleted = database.sql("select name from accounts where id = 2").is_empty();
    assert!(!(failed(0) && updated || failed(1) && deleted), "a write failed and its change stayed: {out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_column_the_rule_leaves_out_is_set_by_those_who_may_only() {
    let (database, r) = connect("left_out").await;
    r.abilities::<Task>().allow(["read", "manage"]);
    r.abilities::<Task>().allow(["create", "update"]).columns(|t| (t.id(), t.title(), t.changed_by()));

    let out = run(r, |r| async move {
        let done = |id: i64| Task::create().id(id).title("rake").state("done");
        let g = &r.guarded;
        let refused = [
            g.insert(done(2)).await.map(|_| ()),
            g.update(Task::filter_by_id(1), |t| t.state("done")).await.map(|_| ()),
        ];

        g.insert(done(3)).action("manage").await?;
        g.update(Task::filter_by_id(1), |t| t.title("dig").state("done")).action("manage").await?;
        Ok(Raw(json!(refused.map(|r| answer(r, |()| Json::Null)))))
    })
    .await;

    let refused = json!({ "failed": "Not allowed to set `state` of `task`" });
    assert_eq!(out, json!([refused, refused]));
    assert_eq!(database.sql("select id, title, state from tasks order by id"), "1|dig|done\n3|rake|done");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_insert_needs_no_right_to_the_defaults_of_the_model() {
    let (database, r) = connect("filled_insert").await;
    r.abilities::<Task>().allow("read");
    r.abilities::<Task>().allow("create").columns(|t| (t.id(), t.title(), t.changed_by()));

    let out = run(r, |r| async move {
        let added = r.guarded.insert(Task::create().id(2).title("weed")).await;
        Ok(Raw(answer(added, |row| json!(row.map(|t| t.state)))))
    })
    .await;

    assert_eq!(out, "open", "the default was taken for the caller's");
    assert_eq!(database.sql("select title, state from tasks where id = 2"), "weed|open");
}

// Toasty writes NULL for what an insert leaves out, too
#[tokio::test(flavor = "multi_thread")]
async fn none_is_stored_as_null_and_not_as_the_default_of_the_database() {
    let (database, r) = connect("explicit_none").await;
    r.abilities::<Task>().allow(["read", "create"]);

    run(r, |r| async move {
        r.guarded.insert(Task::create().id(2).title("weed").place(None::<String>)).await?;
        r.guarded.insert(Task::create().id(3).title("rake").place("shed")).await?;
        r.transaction(|mut tx| async move { Ok(Task::create().id(4).title("dig").exec(&mut tx.toasty).await?) })
            .await?;

        Ok(Raw(Json::Null))
    })
    .await;

    let stored = database.sql("select id, coalesce(place, 'null') from tasks where id > 1 order by id");
    assert_eq!(stored, "2|null\n3|shed\n4|null");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_needs_no_right_to_what_the_model_updates() {
    let (database, r) = connect("filled_update").await;
    r.abilities::<Task>().allow("read");
    r.abilities::<Task>().allow("update").columns(|t| t.title());

    let out = run(r, |r| async move {
        let updated = r.guarded.update_one(Task::filter_by_id(1), |t| t.title("dig")).await;
        Ok(Raw(answer(updated, |t| json!(t.changed_by))))
    })
    .await;

    assert_eq!(out, "rumble", "the update value was taken for the caller's");
    assert_eq!(database.sql("select title, changed_by from tasks where id = 1"), "dig|rumble");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_insert_through_a_relation_keeps_the_relation() {
    let (database, r) = connect("through").await;
    r.abilities::<Owner>().allow("read");
    r.abilities::<Task>().allow(["read", "create"]);

    let out = run(r, |r| async move {
        let owner = r.guarded.find_first_or_throw(Owner::filter_by_id(1)).await?;
        let added = r.guarded.insert(owner.tasks().create().id(10).title("weed")).await;
        r.transaction(
            |mut tx| async move { Ok(owner.tasks().create().id(20).title("weed").exec(&mut tx.toasty).await?) },
        )
        .await?;

        Ok(Raw(answer(added, |row| json!(row.map(|t| t.owner_id)))))
    })
    .await;

    assert_eq!(database.sql("select owner_id from tasks where id = 20"), "1", "toasty");
    // refusing the insert is fine as well
    let failed = out.get("failed").is_some();
    assert!(
        failed || database.sql("select owner_id from tasks where id = 10") == "1",
        "the task lost its owner: {out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn every_call_checks_the_action_it_is_given() {
    let (database, r) = connect("actions").await;
    r.abilities::<Account>().allow("read");
    r.abilities::<Account>().allow("audit").when(Account::fields().name().eq("Ada"));

    let out = run(r, |r| async move {
        let g = &r.guarded;
        let code = |e: Error| e.code().map(rumble::ErrorCode::name);
        let account = |id: i64, name: &str| Account::create().id(id).name(name).pin("0");
        let last = || Account::all().order_by(Account::fields().id().desc());

        let without = json!([
            g.find_first(last()).await?.map(|a| a.name),
            g.find_first_or_throw(last()).await?.name,
            g.count(last()).await?,
            code(g.insert(account(3, "Ada")).await.unwrap_err()),
            g.update(last(), |a| a.pin("0")).await?.len(),
            code(g.update_or_throw(last(), |a| a.pin("0")).await.unwrap_err()),
            code(g.update_one(Account::filter_by_id(1), |a| a.pin("0")).await.unwrap_err()),
            g.delete(last()).await?.len(),
            code(g.delete_or_throw(last()).await.unwrap_err()),
            code(g.delete_one(Account::filter_by_id(1)).await.unwrap_err()),
        ]);

        let with = json!([
            g.find_first(last()).action("audit").await?.map(|a| a.name),
            g.find_first_or_throw(last()).action("audit").await?.name,
            g.count(last()).action("audit").await?,
            g.insert(account(3, "Ada")).action("audit").await?.map(|a| a.id),
            code(g.insert(account(4, "Bob")).action("audit").await.unwrap_err()),
            g.update(last(), |a| a.pin("1")).action("audit").await?.len(),
            g.update_or_throw(last(), |a| a.pin("2")).action("audit").await?.len(),
            g.update_one(Account::filter_by_id(1), |a| a.pin("3")).action("audit").await?.pin,
            code(g.update_one(Account::filter_by_id(2), |a| a.pin("3")).action("audit").await.unwrap_err()),
            g.delete_one(Account::filter_by_id(1)).action("audit").await?.pin,
            g.delete_or_throw(last()).action("audit").await?.iter().map(|a| a.id).collect::<Vec<_>>(),
            g.delete(last()).action("audit").await?.len(),
        ]);

        Ok(Raw(json!({ "without": without, "with": with })))
    })
    .await;

    let (none, refused) = ("NOT_FOUND", "FORBIDDEN");
    assert_eq!(out["without"], json!(["Bob", "Bob", 2, refused, 0, none, none, 0, none, none]));
    assert_eq!(out["with"], json!(["Ada", "Ada", 1, 3, refused, 2, 2, "3", none, "3", [3], 0]));
    assert_eq!(database.sql("select id, name, pin from accounts"), "2|Bob|2222");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_composite_key_picks_one_row() {
    let (database, r) = connect("composite").await;
    r.abilities::<Stock>().allow(["read", "create", "update", "delete"]);

    let out = run(r, |r| async move {
        let g = &r.guarded;
        let show = |s: Stock| json!([s.shop, s.item, s.amount]);
        // the same shop and the same item exist once more each
        let found = g.find_many(Stock::filter_by_shop_and_item("north", 1)).await?;
        let updated = g.update_one(Stock::filter_by_shop_and_item("north", 1), |s| s.amount(50)).await?;
        let deleted = g.delete_one(Stock::filter_by_shop_and_item("south", 2)).await?;
        let added = g
            .insert_many([
                Stock::create().shop("south").item(3).amount(9),
                Stock::create().shop("east").item(1).amount(10),
            ])
            .await?;

        Ok(Raw(json!({
            "found": found.into_iter().map(show).collect::<Vec<_>>(),
            "updated": show(updated),
            "deleted": show(deleted),
            "added": added.len(),
        })))
    })
    .await;

    assert_eq!(
        out,
        json!({ "found": [["north", 1, 5]], "updated": ["north", 1, 50], "deleted": ["south", 2, 8], "added": 2 })
    );

    let left = database.sql("select shop, item, amount from stock order by shop, item");
    assert_eq!(left, "east|1|10\nnorth|1|50\nnorth|2|6\nsouth|1|7\nsouth|3|9");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_or_throw_write_to_rows_the_caller_cannot_read_changes_nothing() {
    let (database, r) = connect("unseen").await;
    r.abilities::<Account>().allow(["update", "delete"]);

    let out = run(r, |r| async move {
        let code = |e: Error| e.code().map(rumble::ErrorCode::name);
        let updated = r.guarded.update_or_throw(Account::filter_by_id(1), |a| a.name("Eve")).await;
        let deleted = r.guarded.delete_or_throw(Account::filter_by_id(2)).await;
        Ok(Raw(json!([code(updated.unwrap_err()), code(deleted.unwrap_err())])))
    })
    .await;

    assert_eq!(out, json!(["NOT_FOUND", "NOT_FOUND"]));
    assert_eq!(database.sql("select id, name from accounts order by id"), "1|Ada\n2|Bob");
}
