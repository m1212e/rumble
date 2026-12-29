//! What happens to related rows when a row is deleted, against Postgres:
//! DATABASE_URL or the local dev database.

use std::process::Command;
use std::sync::Arc;

use rumble::Raw;
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug, toasty::Model)]
#[table = "folders"]
struct Folder {
    #[key]
    id: String,
    #[index]
    parent_id: Option<String>,
    #[belongs_to(key = parent_id, references = id)]
    parent: toasty::Deferred<Option<Folder>>,
    #[has_many(pair = parent)]
    children: toasty::Deferred<Vec<Folder>>,
    #[has_many(pair = folder)]
    files: toasty::Deferred<Vec<File>>,
}

#[derive(Debug, toasty::Model)]
#[table = "files"]
struct File {
    #[key]
    id: String,
    #[index]
    folder_id: String,
    #[belongs_to(key = folder_id, references = id)]
    folder: toasty::Deferred<Folder>,
}

fn psql(url: &str, sql: &str) -> String {
    let out = Command::new("psql").arg(url).arg("-Atc").arg(sql).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Deletes folder `a`, which holds folder `b` and file `f`. `parent` and
/// `folder` end the columns that refer to a folder. Answers with the result,
/// the folders (with their parents) and the files that are left.
async fn delete_folder(name: &str, parent: &str, folder: &str) -> (Option<Json>, String, String) {
    let server = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into());

    let db = format!("rumble_rs_test_deletes_{name}");
    psql(&server, &format!("drop database if exists {db} with (force)"));
    psql(&server, &format!("create database {db}"));

    let url = format!("{}/{db}", &server[..server.rfind('/').unwrap()]);
    psql(
        &url,
        &format!(
            "create table folders (id text primary key, parent_id text {parent});
             create table files (id text primary key, folder_id text not null {folder});
             insert into folders values ('a', null), ('b', 'a');
             insert into files values ('f', 'a'), ('g', 'b');"
        ),
    );

    let r = rumble::rumble()
        .models(toasty::models!(Folder, File))
        .driver(PostgreSQL::new(&url).unwrap())
        .connect()
        .await
        .unwrap();

    r.abilities::<Folder>().allow(["read", "delete"]);
    r.implement_object::<Folder>();
    r.implement_query::<Folder>();
    r.mutation_field("run").returns("JSON").resolve(|r: rumble::Resolve<(), Raw>| async move {
        let deleted = r.guarded.delete(Folder::filter_by_id("a")).await?;
        Ok(Raw(json!(deleted.iter().map(|f| &f.id).collect::<Vec<_>>())))
    });

    let res = r.execute(r.session(Arc::new(())), "mutation { run }").await;
    let deleted = res.errors.is_empty().then(|| res.data.into_json().unwrap()["run"].clone());
    let folders = psql(&url, "select string_agg(id || ':' || coalesce(parent_id, '-'), ' ' order by id) from folders");
    (deleted, folders, psql(&url, "select string_agg(id, ' ' order by id) from files"))
}

#[tokio::test(flavor = "multi_thread")]
async fn foreign_keys_decide_about_related_rows() {
    let left =
        delete_folder("actions", "references folders on delete set null", "references folders on delete cascade").await;

    assert_eq!(left, (Some(json!(["a"])), "b:-".into(), "g".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_key_can_forbid_the_delete() {
    let left = delete_folder("restrict", "", "references folders on delete restrict").await;
    assert_eq!(left, (None, "a:- b:a".into(), "f g".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn related_rows_stay_without_foreign_keys() {
    let left = delete_folder("none", "", "").await;
    assert_eq!(left, (Some(json!(["a"])), "b:a".into(), "f g".into()));
}
