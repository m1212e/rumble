//! What `Catalog::resolved` fills in: the fields of `relations`, and the
//! GraphQL names of enums; and what `Catalog::build` refuses.

use rumble::engine::Error;
use rumble_wasm::catalog::{Catalog, CatalogField};
use serde_json::{Value, json};

fn catalog(models: Value) -> Result<Catalog, Error> {
    Catalog::from_json(&json!({ "models": models }).to_string())?.resolved()
}

fn refused(models: Value) -> String {
    catalog(models).unwrap_err().message().to_string()
}

/// A table of text columns, those in `key` making its primary key.
fn table(name: &str, key: &[&str], columns: &[&str], relations: Value) -> Value {
    let column = |c: &&str, key| json!({ "name": c, "type": "text", "primaryKey": key });
    let fields: Vec<_> = key.iter().map(|c| column(c, true)).chain(columns.iter().map(|c| column(c, false))).collect();
    json!({ "name": name, "table": name, "fields": fields, "relations": relations })
}

fn join(name: &str, target: &str, many: bool, from: &[&str], to: &[&str]) -> Value {
    json!({ "name": name, "target": target, "many": many, "from": from, "to": to })
}

fn one(name: &str, target: &str, from: &str, to: &str) -> Value {
    join(name, target, false, &[from], &[to])
}

/// Drizzle's `optional: false`.
fn required(mut relation: Value) -> Value {
    relation["optional"] = false.into();
    relation
}

fn many(name: &str, target: &str, from: &str, to: &str) -> Value {
    join(name, target, true, &[from], &[to])
}

fn field<'c>(c: &'c Catalog, model: &str, name: &str) -> &'c CatalogField {
    let model = c.models.iter().find(|m| m.name == model).unwrap();
    model.fields.iter().find(|f| f.name == name).unwrap_or_else(|| panic!("no field {name}"))
}

/// Target, key and references of a belongs-to, several columns with commas
/// between them.
fn belongs_to(c: &Catalog, model: &str, name: &str) -> (String, String, String) {
    let b = field(c, model, name).belongs_to.as_ref().unwrap();
    (b.target.clone(), b.key.join(","), b.references.join(","))
}

fn joined(target: &str, key: &str, references: &str) -> (String, String, String) {
    (target.into(), key.into(), references.into())
}

/// Target and pair of a has-many.
fn has_many<'c>(c: &'c Catalog, model: &str, name: &str) -> (&'c str, &'c str) {
    let h = field(c, model, name).has_many.as_ref().unwrap();
    (&h.target, &h.pair)
}

fn has_one<'c>(c: &'c Catalog, model: &str, name: &str) -> (&'c str, &'c str) {
    let h = field(c, model, name).has_one.as_ref().unwrap();
    (&h.target, &h.pair)
}

#[test]
fn relations_become_fields_with_their_back_relation() {
    let c = catalog(json!([
        table(
            "users",
            &["id"],
            &[],
            json!([
                many("posts", "posts", "id", "authorId"),
                one("profile", "profiles", "id", "userId"),
                many("notes", "notes", "id", "userId"),
            ])
        ),
        table("profiles", &["id"], &["userId"], json!([])),
        table("posts", &["id"], &["authorId"], json!([one("author", "users", "authorId", "id")])),
        table("notes", &["id"], &["userId"], json!([])),
    ]))
    .unwrap();

    assert_eq!(belongs_to(&c, "posts", "author"), joined("users", "authorId", "id"));
    // the caller may not be allowed to read the row
    assert!(field(&c, "posts", "author").nullable);
    assert_eq!(has_many(&c, "users", "posts"), ("posts", "author"));

    // no `one` back: a hidden one
    assert_eq!(has_many(&c, "users", "notes"), ("notes", "__users_notes"));
    assert_eq!(belongs_to(&c, "notes", "__users_notes"), joined("users", "userId", "id"));

    // a `one` from a primary key to a non key
    assert_eq!(has_one(&c, "users", "profile"), ("profiles", "__users_profile"));
    assert_eq!(belongs_to(&c, "profiles", "__users_profile"), joined("users", "userId", "id"));

    assert!(c.models.iter().all(|m| m.relations.is_empty()));
    c.build().unwrap();
}

#[test]
fn building_resolves_the_relations() {
    let made = Catalog {
        scalars: Default::default(),
        fixed: Vec::new(),
        native_types: false,
        models: serde_json::from_value(json!([
            table("users", &["id"], &[], json!([many("posts", "posts", "id", "authorId")])),
            table("posts", &["id"], &["authorId"], json!([one("author", "users", "authorId", "id")])),
        ]))
        .unwrap(),
    };

    let (models, _) = made.build().unwrap();
    let mut relations: Vec<_> = (&models)
        .into_iter()
        .flat_map(|m| m.fields())
        .filter(|f| !matches!(f.ty, toasty_core::schema::app::FieldTy::Primitive(_)))
        .map(|f| f.name.app.clone().unwrap())
        .collect();

    relations.sort();
    assert_eq!(relations, ["author", "posts"]);
}

#[test]
fn a_relation_pairs_with_the_one_over_the_same_columns() {
    let c = catalog(json!([
        table("orgs", &["id"], &[], json!([])),
        table(
            "people",
            &["id"],
            &["slug", "bossId"],
            json!([
                one("boss", "people", "bossId", "id"),
                many("team", "people", "id", "bossId"),
                many("edited", "docs", "id", "editorId"),
                many("written", "docs", "id", "authorId"),
                many("again", "docs", "id", "authorId"),
                many("owned", "docs", "id", "ownerRef"),
            ])
        ),
        table(
            "docs",
            &["id"],
            &["authorId", "editorId", "ownerRef"],
            json!([
                one("author", "people", "authorId", "id"),
                one("editor", "people", "editorId", "id"),
                // the same column, to another table and to another column
                one("org", "orgs", "ownerRef", "id"),
                one("bySlug", "people", "ownerRef", "slug"),
            ])
        ),
    ]))
    .unwrap();

    let pair = |name| has_many(&c, "people", name).1;
    assert_eq!(pair("team"), "boss");
    assert_eq!(pair("edited"), "editor");
    assert_eq!(pair("written"), "author");
    assert_eq!(pair("again"), "__people_again", "`author` is taken");
    assert_eq!(pair("owned"), "__people_owned");
    c.build().unwrap();
}

#[test]
fn a_one_between_two_primary_keys_may_find_no_row() {
    let c = catalog(json!([
        table("users", &["id"], &[], json!([one("note", "notes", "id", "id")])),
        table("notes", &["id"], &[], json!([])),
    ]))
    .unwrap();

    assert_eq!(belongs_to(&c, "users", "note"), joined("notes", "id", "id"));
    assert!(field(&c, "users", "note").nullable);
}

#[test]
fn a_one_is_there_when_the_schema_says_so() {
    let profile = one("profile", "profiles", "id", "userId");
    for (relation, always) in [(profile.clone(), false), (required(profile), true)] {
        let c = catalog(json!([
            table("users", &["id"], &[], json!([relation])),
            table("profiles", &["id"], &["userId"], json!([])),
        ]))
        .unwrap();

        assert_eq!(field(&c, "users", "profile").has_one.as_ref().unwrap().required, always);
        assert_eq!(c.build().unwrap().1.required.len(), usize::from(always));
    }
}

#[test]
fn one_table_has_one_model() {
    let twice = json!([table("users", &["id"], &[], json!([])), {
        "name": "people", "table": "users", "fields": [{ "name": "id", "type": "text", "primaryKey": true }]
    }]);

    assert_eq!(
        catalog(twice.clone()).unwrap().build().unwrap_err().message(),
        "`users` and `people` are both the table \"users\"; keep one of them in your schema"
    );

    // another schema of the database has a table of its own
    let mut apart = twice;
    apart[1]["schema"] = "crm".into();
    catalog(apart).unwrap().build().unwrap();
}

#[test]
fn part_of_a_composite_key_is_no_key_of_its_own() {
    let c = catalog(json!([
        table("users", &["id"], &[], json!([one("member", "members", "id", "userId")])),
        table("members", &["userId", "team"], &[], json!([required(one("user", "users", "userId", "id"))])),
    ]))
    .unwrap();

    assert_eq!(has_one(&c, "users", "member"), ("members", "user"));
    assert!(!field(&c, "members", "user").nullable);
}

#[test]
fn relations_join_several_columns() {
    let members = |relations| table("members", &["team", "user"], &["bossTeam", "bossUser"], relations);
    let tasks = |relations| table("tasks", &["id"], &["team", "user"], relations);
    let c = catalog(json!([
        members(json!([
            // in another order than the relation back
            join("tasks", "tasks", true, &["user", "team"], &["user", "team"]),
            join("boss", "members", false, &["bossTeam", "bossUser"], &["team", "user"]),
        ])),
        tasks(json!([join("member", "members", false, &["team", "user"], &["team", "user"])])),
    ]))
    .unwrap();

    assert_eq!(belongs_to(&c, "tasks", "member"), joined("members", "team,user", "team,user"));
    assert_eq!(belongs_to(&c, "members", "boss"), joined("members", "bossTeam,bossUser", "team,user"));
    assert_eq!(has_many(&c, "members", "tasks"), ("tasks", "member"));
    c.build().unwrap();

    // from one whole key to another, each table's part of it in its own order
    let c = catalog(json!([
        members(json!([join("seat", "seats", false, &["team", "user"], &["team", "user"])])),
        table("seats", &["user", "team"], &[], json!([])),
    ]))
    .unwrap();

    assert_eq!(belongs_to(&c, "members", "seat"), joined("seats", "team,user", "team,user"));
    assert!(field(&c, "members", "seat").nullable);
    c.build().unwrap();
}

#[test]
fn relations_that_cannot_work_are_refused() {
    let message = "relation a.parent has to join at least one column, and as many in `from` as in `to`";
    for (from, to) in [(&["x", "y"][..], &["x"][..]), (&[], &[])] {
        let relations = json!([join("parent", "a", false, from, to)]);
        assert_eq!(refused(json!([table("a", &["x", "y"], &[], relations)])), message);
    }

    assert_eq!(refused(json!([table("a", &["id"], &[], json!([one("b", "zz", "id", "id")]))])), "unknown model `zz`");
}

#[test]
fn arrays_have_one_dimension() {
    let fields = json!([
        { "name": "id", "type": "text", "primaryKey": true },
        { "name": "cells", "column": "the_cells", "type": "integer[][]" },
    ]);

    let c = catalog(json!([{ "name": "grid", "table": "grid", "fields": fields }])).unwrap();
    assert_eq!(
        c.build().map(|_| ()).unwrap_err().message(),
        "column \"the_cells\" has 2 dimensions; only one is supported"
    );
}

fn with_enums(types: &[&str]) -> Result<Vec<String>, Error> {
    let fields: Vec<_> =
        types.iter().map(|ty| json!({ "name": ty, "type": ty, "enum": { "values": ["a"] } })).collect();

    let c = catalog(json!([{ "name": "t", "table": "t", "fields": fields }]))?;
    Ok(c.models[0].fields.iter().map(|f| f.enum_.as_ref().unwrap().name.clone()).collect())
}

#[test]
fn enums_are_named_after_their_type() {
    assert_eq!(
        with_enums(&["mood", "mood[]", "app.order_status"]).unwrap(),
        ["MoodEnum", "MoodEnum", "OrderStatusEnum"]
    );

    // the same name in different schemas
    assert_eq!(
        with_enums(&["level", "app.level", "app.level[]", "mood"]).unwrap(),
        ["LevelEnum", "AppLevelEnum", "AppLevelEnum", "MoodEnum"]
    );

    assert_eq!(
        with_enums(&["same_name", "sameName"]).unwrap_err().message(),
        "the enums \"same_name\" and \"sameName\" would share the GraphQL name SameNameEnum"
    );
}

#[test]
fn catalogs_refuse_what_they_cannot_build() {
    let build =
        |json: &str| Catalog::from_json(json).and_then(|c| c.build().map(|_| ())).unwrap_err().message().to_string();

    let model = |fields: &str| format!(r#"{{"models":[{{"name":"a","table":"a_rows","fields":[{fields}]}}]}}"#);
    assert!(build("{").starts_with("invalid catalog: "));
    assert!(build(r#"{"models":[{"name":"a"}]}"#).starts_with("invalid catalog: missing field"));
    assert_eq!(build(&model(r#"{"name":"id","type":"i32"}"#)), "table \"a_rows\" has no primary key");
    assert_eq!(build(&model(r#"{"name":"id","primaryKey":true}"#)), "field `id` has no type");
    assert_eq!(build(&model(r#"{"name":"id","type":"","primaryKey":true}"#)), "a.id: empty column type");
    assert_eq!(build(&model(r#"{"name":"id","type":"[]","primaryKey":true}"#)), "a.id: empty column type");

    assert_eq!(
        build(&model(
            r#"{"name":"id","type":"i32","primaryKey":true},{"name":"b","belongsTo":{"target":"zz","key":["id"],"references":["id"]}}"#
        )),
        "unknown model `zz`"
    );

    assert_eq!(
        build(&model(
            r#"{"name":"id","type":"i32","primaryKey":true},{"name":"b","belongsTo":{"target":"a","key":["nope"],"references":["id"]}}"#
        )),
        "unknown field `nope` on `a`"
    );

    assert_eq!(
        build(&model(
            r#"{"name":"id","type":"i32","primaryKey":true},{"name":"b","hasMany":{"target":"a","pair":"nope"}}"#
        )),
        "unknown field `nope` on `a`"
    );
}
