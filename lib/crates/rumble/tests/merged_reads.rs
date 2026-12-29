//! Reads of resolvers that run side by side go to the database together, unless
//! `shared_reads` turns that off. Against Postgres, see `support`.

mod support;

use std::collections::BTreeSet;
use std::sync::Arc;

use futures_util::future::try_join_all;
use rumble::{Resolve, SharedReads, Toggle};
use serde_json::json;
use support::{Database, data};
use toasty_driver_postgresql::PostgreSQL;

/// A row of a view that tells which statement read it.
#[derive(Debug, toasty::Model)]
#[table = "moments"]
struct Moment {
    #[key]
    id: i64,

    /// The connection of the statement, and when it started there: two
    /// connections can start one in the same microsecond.
    read_by: String,
}

/// Reads five rows, one at a time but at once. How many statements it took.
async fn statements(name: &str, shared_reads: impl Into<Toggle<SharedReads>>) -> usize {
    let view = "create view moments as
        select n::bigint as id, pg_backend_pid() || ' ' || now() as read_by from generate_series(1, 5) n;";
    let database = Database::new(name, view);

    let r = rumble::rumble()
        .models(toasty::models!(Moment))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .shared_reads(shared_reads)
        .connect()
        .await
        .unwrap();

    r.abilities::<Moment>().allow("read");
    r.query_field("run").returns("JSON").resolve(|r: Resolve<(), ()>| async move {
        let reads = (1..=5).map(|id| {
            let guarded = &r.guarded;
            async move { guarded.find_many(Moment::filter_by_id(id)).await }
        });
        let found: Vec<Moment> = try_join_all(reads).await?.into_iter().flatten().collect();

        assert_eq!(found.iter().map(|moment| moment.id).collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
        Ok(json!(found.into_iter().map(|moment| moment.read_by).collect::<BTreeSet<_>>()))
    });

    data(&r, Arc::new(()), "{ run }").await["run"].as_array().unwrap().len()
}

#[tokio::test]
async fn reads_of_resolvers_are_one_statement() {
    assert_eq!(statements("merged", true).await, 1);
}

#[tokio::test]
async fn each_kind_of_merging_can_be_turned_off() {
    assert_eq!(statements("merged_off", false).await, 5);

    let own = SharedReads { host_reads: false, ..Default::default() };
    assert_eq!(statements("merged_own", own).await, 5);

    let equal_only = SharedReads { merge_parameters: false, ..Default::default() };
    assert_eq!(statements("merged_equal", equal_only).await, 5);
}
