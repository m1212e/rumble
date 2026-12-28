//! Models with embedded structs and enums, against Postgres: DATABASE_URL or
//! the local dev database. Toasty creates the tables itself.

use std::cell::Cell;
use std::sync::{Arc, Once};

use rumble::Rumble;
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
struct UserId(String);

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
struct Email(String);

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
struct Geo {
    lat: f64,
    lon: f64,
}

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
struct Address {
    street_name: String,
    city: Option<String>,
    geo: Geo,
}

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
enum Role {
    Member,
    TeamLead,
}

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
enum Level {
    #[column(variant = 1)]
    Low,
    #[column(variant = 7)]
    High,
}

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
enum Contact {
    None,
    Mail { address: String, verified: bool },
    Phone(String),
}

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
struct Note {
    text: String,
    stars: i64,
}

#[derive(Debug, toasty::Model)]
struct User {
    #[key]
    id: UserId,
    email: Email,
    nick: Option<Email>,
    role: Role,
    level: Option<Level>,
    home: Address,
    work: Option<Address>,
    contact: Contact,
    #[document]
    notes: Vec<Note>,
    #[has_many(pair = author)]
    posts: toasty::Deferred<Vec<Post>>,
}

#[derive(Debug, toasty::Model)]
struct Post {
    #[key]
    id: String,
    #[index]
    author_id: UserId,
    #[belongs_to(key = author_id, references = id)]
    author: toasty::Deferred<User>,
}

fn address(street: &str, city: Option<&str>, lat: f64) -> Address {
    Address { street_name: street.into(), city: city.map(Into::into), geo: Geo { lat, lon: 0.5 } }
}

fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

/// A fresh, empty database; its URL.
fn empty_database(name: &str) -> String {
    let url = database_url();
    let db = format!("rumble_rs_test_embedded_{name}");
    for sql in [format!("drop database if exists {db} with (force)"), format!("create database {db}")] {
        std::process::Command::new("psql").arg(&url).arg("-c").arg(sql).output().unwrap();
    }

    format!("{}/{db}", &url[..url.rfind('/').unwrap()])
}

/// A fresh database with three users and three posts; its URL.
async fn database(name: &str) -> String {
    let url = empty_database(name);
    let mut db =
        toasty::Db::builder().models(toasty::models!(User, Post)).build(PostgreSQL::new(&url).unwrap()).await.unwrap();

    db.push_schema().await.unwrap();

    User::create()
        .id(UserId("u1".into()))
        .email(Email("ada@example.org".into()))
        .nick(Email("ada".into()))
        .role(Role::TeamLead)
        .level(Level::High)
        .home(address("Mill Lane", Some("Bonn"), 50.7))
        .work(address("High Street", None, 51.5))
        .contact(Contact::Mail { address: "ada@work.example".into(), verified: true })
        .notes(vec![Note { text: "hi".into(), stars: 3 }])
        .exec(&mut db)
        .await
        .unwrap();

    User::create()
        .id(UserId("u2".into()))
        .email(Email("bob@example.org".into()))
        .role(Role::Member)
        .home(address("Oak Road", None, 40.0))
        .contact(Contact::Phone("123".into()))
        .notes(Vec::<Note>::new())
        .exec(&mut db)
        .await
        .unwrap();

    User::create()
        .id(UserId("u3".into()))
        .email(Email("cy@example.org".into()))
        .role(Role::Member)
        .level(Level::Low)
        .home(address("Ash Way", Some("Kyiv"), 45.0))
        .contact(Contact::None)
        .notes(Vec::<Note>::new())
        .exec(&mut db)
        .await
        .unwrap();

    for (id, author) in [("p1", "u1"), ("p2", "u1"), ("p3", "u2")] {
        Post::create().id(id).author_id(UserId(author.into())).exec(&mut db).await.unwrap();
    }

    url
}

/// The request context: who is asking.
struct Me(&'static str);

async fn connect(name: &str) -> Rumble {
    rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&database(name).await).unwrap())
        .rest(true)
        .mcp(true)
        .api_docs(true)
        .connect()
        .await
        .unwrap()
}

fn exposed(b: &Rumble) {
    b.implement_object::<User>();
    b.implement_object::<Post>();
    b.implement_query::<User>();
    b.implement_query::<Post>();
}

async fn open(name: &str) -> Rumble {
    let b = connect(name).await;
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read");
    exposed(&b);
    b
}

/// [`open`], where Toasty reads the users: they are open to all by a rule that
/// only it can ask.
async fn open_to_toasty(name: &str) -> Rumble {
    let b = connect(name).await;
    b.abilities::<Post>().allow("read");
    b.abilities::<User>().allow("read").when(|_: &Me| everyone());
    exposed(&b);
    b
}

async fn ask(b: &Rumble, query: &str) -> Json {
    b.build().unwrap();
    let res = b.execute(b.session(Arc::new(Me("u1"))), query).await;
    assert!(res.errors.is_empty(), "{query}: {:?}", res.errors);
    res.data.into_json().unwrap()
}

async fn refused(b: &Rumble, query: &str) -> String {
    b.build().unwrap();
    let res = b.execute(b.session(Arc::new(Me("u1"))), query).await;
    res.errors.first().unwrap_or_else(|| panic!("{query} was answered")).message.clone()
}

/// Counts the reads the planner gives up on.
struct Fallbacks;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Fallbacks {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _: &tracing::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if attrs.metadata().name() == "rumble.plan.fallback" {
            FALLBACKS.set(FALLBACKS.get() + 1);
        }
    }
}

thread_local! {
    /// The reads the planner gave up on, on this thread: a test has one of its own.
    static FALLBACKS: Cell<usize> = const { Cell::new(0) };
}

/// Counts from here on. One subscriber serves every test: `tracing` caches for
/// the whole process whether anyone listens to a span, so with one per test,
/// those that run at the same time lose spans.
fn count_fallbacks() {
    use tracing_subscriber::layer::SubscriberExt;

    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Fallbacks)).unwrap();
    });
    FALLBACKS.set(0);
}

const NEVER: &str = "{ home: { isNull: true } }";

/// The ids of the users matching a `where`, read with one statement and then
/// level by level (a list of documents is something the planner can't read).
async fn matching(b: &Rumble, filter: &str) -> Vec<String> {
    read(b, filter, true).await
}

/// [`matching`], where the planner takes the first of the reads or not.
async fn read(b: &Rumble, filter: &str, is_planned: bool) -> Vec<String> {
    count_fallbacks();
    let ids = |out: Json| -> Vec<String> {
        out["users"].as_array().unwrap().iter().map(|u| u["id"].as_str().unwrap().to_string()).collect()
    };

    let planned = ids(ask(b, &format!("{{ users(where: {filter}, orderBy: {{ id: asc }}) {{ id }} }}")).await);
    let given_up = usize::from(!is_planned && filter != NEVER);
    assert_eq!(FALLBACKS.get(), given_up, "{filter}: planned is not {is_planned}");

    let by_level =
        ids(ask(b, &format!("{{ users(where: {filter}, orderBy: {{ id: asc }}) {{ id notes {{ text }} }} }}")).await);

    // a filter that holds for no row needs no read
    assert_eq!(FALLBACKS.get(), given_up + usize::from(filter != NEVER), "{filter} was planned");

    assert_eq!(planned, by_level, "{filter}");
    planned
}

const EVERYTHING: &str = "id email nick role level
    home { streetName city geo { lat lon } }
    work { streetName city geo { lat } }
    contact { variant mail { address verified } phone { value } }";

fn everything() -> Json {
    json!([
        {
            "id": "u1", "email": "ada@example.org", "nick": "ada", "role": "TEAM_LEAD", "level": "HIGH",
            "home": { "streetName": "Mill Lane", "city": "Bonn", "geo": { "lat": 50.7, "lon": 0.5 } },
            "work": { "streetName": "High Street", "city": null, "geo": { "lat": 51.5 } },
            "contact": { "variant": "MAIL", "mail": { "address": "ada@work.example", "verified": true }, "phone": null },
        },
        {
            "id": "u2", "email": "bob@example.org", "nick": null, "role": "MEMBER", "level": null,
            "home": { "streetName": "Oak Road", "city": null, "geo": { "lat": 40.0, "lon": 0.5 } },
            "work": null,
            "contact": { "variant": "PHONE", "mail": null, "phone": { "value": "123" } },
        },
        {
            "id": "u3", "email": "cy@example.org", "nick": null, "role": "MEMBER", "level": "LOW",
            "home": { "streetName": "Ash Way", "city": "Kyiv", "geo": { "lat": 45.0, "lon": 0.5 } },
            "work": null,
            "contact": { "variant": "NONE", "mail": null, "phone": null },
        },
    ])
}

#[tokio::test]
async fn embedded_values_are_read_with_one_statement_and_level_by_level() {
    let b = open("read").await;
    let planned = ask(&b, &format!("{{ users(orderBy: {{ id: asc }}) {{ {EVERYTHING} }} }}")).await;
    assert_eq!(planned["users"], everything());

    let mut by_level =
        ask(&b, &format!("{{ users(orderBy: {{ id: asc }}) {{ {EVERYTHING} notes {{ text stars }} }} }}")).await;
    let users = by_level["users"].as_array_mut().unwrap();
    let notes: Vec<Json> = users.iter_mut().map(|u| u.as_object_mut().unwrap().remove("notes").unwrap()).collect();
    assert_eq!(by_level["users"], everything());
    assert_eq!(notes, [json!([{ "text": "hi", "stars": 3 }]), json!([]), json!([])]);
}

#[tokio::test]
async fn newtype_keys_find_rows_and_join() {
    let b = open("keys").await;
    let one =
        ask(&b, r#"{ user(id: "u1") { email posts(orderBy: { id: asc }) { id authorId author { id } } } }"#).await;
    let post = |id| json!({ "id": id, "authorId": "u1", "author": { "id": "u1" } });
    assert_eq!(one["user"], json!({ "email": "ada@example.org", "posts": [post("p1"), post("p2")] }));

    // level by level
    let one =
        ask(&b, r#"{ user(id: "u1") { notes { stars } posts(orderBy: { id: asc }) { id author { id } } } }"#).await;
    assert_eq!(one["user"]["posts"][1], json!({ "id": "p2", "author": { "id": "u1" } }));

    let filtered = ask(&b, r#"{ posts(where: { author: { home: { city: { isNull: true } } } }) { id } }"#).await;
    assert_eq!(filtered["posts"], json!([{ "id": "p3" }]));

    for filter in [
        "{ contact: { variant: { eq: PHONE } } }",
        "{ contact: { variant: { ne: MAIL } } }",
        r#"{ home: { geo: { lat: { lt: 45 } } }, role: { eq: MEMBER } }"#,
        r#"{ work: { isNull: true } }"#,
        r#"{ NOT: { nick: { isNotNull: true } } }"#,
    ] {
        for more in ["", "author { notes { text } }"] {
            let query = format!("{{ posts(where: {{ author: {filter} }}) {{ id {more} }} }}");
            let posts = &ask(&b, &query).await["posts"];
            assert_eq!((posts.as_array().unwrap().len(), &posts[0]["id"]), (1, &json!("p3")), "{query}");
        }
    }

    let filtered = ask(&b, r#"{ posts(where: { authorId: { in: ["u2"] } }) { id author { notes { text } } } }"#).await;
    assert_eq!(filtered["posts"], json!([{ "id": "p3", "author": { "notes": [] } }]));
}

#[tokio::test]
async fn clients_filter_by_embedded_values() {
    let b = open("filters").await;
    let by_toasty = open_to_toasty("filters_toasty").await;

    for (filter, ids) in [
        (r#"{ email: { like: "%ada%" } }"#, &["u1"][..]),
        (r#"{ email: { in: ["bob@example.org", "cy@example.org"] } }"#, &["u2", "u3"]),
        ("{ nick: { isNull: true } }", &["u2", "u3"]),
        ("{ role: { eq: TEAM_LEAD } }", &["u1"]),
        ("{ role: { notIn: [TEAM_LEAD] } }", &["u2", "u3"]),
        ("{ level: { in: [HIGH, LOW] } }", &["u1", "u3"]),
        ("{ level: { isNull: true } }", &["u2"]),
        (r#"{ home: { city: { eq: "Bonn" } } }"#, &["u1"]),
        ("{ home: { city: { isNull: true } } }", &["u2"]),
        ("{ home: { geo: { lat: { gt: 42 } }, NOT: { city: { eq: \"Kyiv\" } } } }", &["u1"]),
        (r#"{ home: { OR: [{ city: { eq: "Kyiv" } }, { streetName: { like: "Oak%" } }] } }"#, &["u2", "u3"]),
        (NEVER, &[]),
        ("{ home: { isNotNull: true } }", &["u1", "u2", "u3"]),
        ("{ work: { isNull: true } }", &["u2", "u3"]),
        ("{ work: { isNotNull: true } }", &["u1"]),
        ("{ work: { geo: { isNull: true } } }", &["u2", "u3"]),
        ("{ work: { geo: { lat: { gt: 1 } } } }", &["u1"]),
        // there is no city without an address
        ("{ work: { city: { isNull: true } } }", &["u1", "u2", "u3"]),
        ("{ work: { isNotNull: true, city: { isNull: true } } }", &["u1"]),
        // as for any null in SQL
        (r#"{ NOT: { work: { streetName: { eq: "Oak Road" } } } }"#, &["u1"]),
        (r#"{ nick: { like: "a%" } }"#, &["u1"]),
        ("{ contact: { variant: { eq: MAIL } } }", &["u1"]),
        ("{ contact: { variant: { in: [NONE, PHONE] } } }", &["u2", "u3"]),
        ("{ contact: { variant: { ne: NONE } } }", &["u1", "u2"]),
    ] {
        assert_eq!(matching(&b, filter).await, ids, "{filter}");
        assert_eq!(read(&by_toasty, filter, false).await, ids, "{filter}, read by Toasty");
    }
}

#[tokio::test]
async fn clients_filter_by_embedded_values_of_related_rows() {
    let b = open("related_filters").await;
    let by_toasty = connect("related_filters_toasty").await;
    by_toasty.abilities::<User>().allow("read");
    by_toasty
        .abilities::<Post>()
        .allow("read")
        .when(|_: &Me| Post::fields().author().home().ne(address("Nowhere", None, 0.0)));
    exposed(&by_toasty);

    for (filter, ids) in [
        ("{ contact: { variant: { eq: MAIL } } }", &["p1", "p2"][..]),
        ("{ contact: { variant: { ne: MAIL } } }", &["p3"]),
        ("{ NOT: { contact: { variant: { eq: MAIL } } } }", &["p3"]),
        ("{ contact: { variant: { in: [PHONE, NONE] } } }", &["p3"]),
        ("{ work: { isNull: true } }", &["p3"]),
        ("{ work: { geo: { isNull: true } } }", &["p3"]),
        ("{ work: { geo: { isNotNull: true } } }", &["p1", "p2"]),
        ("{ work: { isNotNull: true, city: { isNull: true } } }", &["p1", "p2"]),
        (r#"{ work: { streetName: { eq: "High Street" } } }"#, &["p1", "p2"]),
        ("{ home: { geo: { lat: { lt: 42 } } } }", &["p3"]),
        (r#"{ nick: { like: "a%" } }"#, &["p1", "p2"]),
    ] {
        for (how, b) in [("planned", &b), ("by Toasty", &by_toasty)] {
            let out =
                ask(b, &format!("{{ posts(where: {{ author: {filter} }}, orderBy: {{ id: asc }}) {{ id }} }}")).await;
            let got: Vec<_> = out["posts"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
            assert_eq!(got, ids, "{filter}, {how}");
        }
    }
}

#[tokio::test]
async fn clients_sort_by_embedded_values() {
    let b = open("order").await;
    let by_toasty = open_to_toasty("order_toasty").await;
    for (b, more) in [(&b, ""), (&b, "notes { text }"), (&by_toasty, "")] {
        for (order, ids) in [
            ("{ email: desc }", ["u3", "u2", "u1"]),
            ("{ home: { streetName: asc } }", ["u3", "u1", "u2"]),
            ("{ home: { geo: { lat: desc } } }", ["u1", "u3", "u2"]),
            ("{ role: desc, id: desc }", ["u1", "u3", "u2"]),
            ("{ nick: asc, id: desc }", ["u1", "u3", "u2"]),
            ("{ work: { geo: { lat: asc } }, id: desc }", ["u1", "u3", "u2"]),
            ("{ role: desc, THEN: { id: desc } }", ["u1", "u3", "u2"]),
            ("{ home: { THEN: { streetName: asc } } }", ["u3", "u1", "u2"]),
            ("{ THEN: { id: asc }, home: { geo: { THEN: { lat: desc } } } }", ["u1", "u3", "u2"]),
        ] {
            let out = ask(b, &format!("{{ users(orderBy: {order}) {{ id {more} }} }}")).await;
            let got: Vec<_> = out["users"].as_array().unwrap().iter().map(|u| u["id"].as_str().unwrap()).collect();
            assert_eq!(got, ids, "{order} {more}");
        }
    }

    assert!(refused(&b, "{ users(orderBy: { contact: asc }) { id } }").await.contains("contact"));
}

#[tokio::test]
async fn rules_read_embedded_values_and_hide_them() {
    let b = connect("rules").await;
    b.abilities::<Post>().allow("read");
    b.abilities::<User>()
        .allow("read")
        .columns(|u| (rumble::column(u.id()), rumble::column(u.email()), rumble::column(u.role())));
    // the city is null on some rows
    b.abilities::<User>()
        .allow("read")
        .columns(|u| (rumble::column(u.home()), rumble::column(u.work())))
        .when(|_: &Me| User::fields().home().city().eq("Bonn"));

    exposed(&b);

    let work = "{ users(orderBy: { id: asc }) { id role work { streetName } } }";
    assert_eq!(
        ask(&b, work).await["users"],
        json!([
            { "id": "u1", "role": "TEAM_LEAD", "work": { "streetName": "High Street" } },
            { "id": "u2", "role": "MEMBER", "work": null },
            { "id": "u3", "role": "MEMBER", "work": null },
        ])
    );

    assert!(refused(&b, r#"{ user(id: "u2") { home { city } } }"#).await.contains("Not allowed to read `home`"));

    // a filter doesn't tell what a hidden column holds
    for (filter, ids) in [
        (r#"{ home: { streetName: { like: "%" } } }"#, json!([{ "id": "u1" }])),
        (
            r#"{ NOT: { home: { streetName: { eq: "Oak Road" } } } }"#,
            json!([{ "id": "u1" }, { "id": "u2" }, { "id": "u3" }]),
        ),
        (
            r#"{ NOT: { home: { streetName: { eq: "nowhere" } } } }"#,
            json!([{ "id": "u1" }, { "id": "u2" }, { "id": "u3" }]),
        ),
        (r#"{ NOT: { home: { streetName: { eq: "Mill Lane" } } } }"#, json!([{ "id": "u2" }, { "id": "u3" }])),
    ] {
        let out = ask(&b, &format!("{{ users(where: {filter}, orderBy: {{ id: asc }}) {{ id }} }}")).await;
        assert_eq!(out["users"], ids, "{filter}");
    }

    assert!(refused(&b, "{ users(orderBy: { home: { city: asc } }) { id } }").await.contains("readable on some rows"));
}

#[tokio::test]
async fn guarded_writes_and_reads_typed_rows() {
    let b = connect("writes").await;
    b.abilities::<Post>().allow("read");
    b.abilities::<User>().allow(["read", "create", "delete"]);
    b.abilities::<User>().allow("update").when(|me: &Me| User::fields().id().eq(UserId(me.0.into())));
    exposed(&b);

    b.mutation_field("exercise").returns("JSON").resolve(|r: rumble::Resolve<Me>| async move {
        let g = &r.guarded;
        let ada = g.find_first_or_throw(User::filter_by_id(UserId("u1".into()))).await?;
        assert_eq!(ada.contact, Contact::Mail { address: "ada@work.example".into(), verified: true });
        assert_eq!((ada.role, ada.level, ada.work.unwrap().geo.lat), (Role::TeamLead, Some(Level::High), 51.5));

        let leads = g.find_many(User::filter(User::fields().role().is_team_lead())).await?;
        assert_eq!(leads.len(), 1);

        let created = User::create()
            .id(UserId("u4".into()))
            .email(Email("di@example.org".into()))
            .role(Role::Member)
            .home(address("Elm Close", None, 1.0))
            .contact(Contact::Phone("9".into()))
            .notes(vec![Note { text: "new".into(), stars: 1 }]);

        let created = g.insert(created).await?.unwrap();
        assert_eq!((created.contact, created.work, created.notes.len()), (Contact::Phone("9".into()), None, 1));

        let updated = g
            .update_one(User::filter_by_id(UserId("u1".into())), |u| {
                u.contact(Contact::None).work(None::<Address>).home(address("New Street", Some("Rome"), 2.0))
            })
            .await?;

        assert_eq!((updated.contact, updated.work), (Contact::None, None));
        assert_eq!(updated.home, address("New Street", Some("Rome"), 2.0));

        let theirs = g.update_one(User::filter_by_id(UserId("u2".into())), |u| u.role(Role::TeamLead)).await;
        assert!(theirs.is_err());

        g.delete_one(User::filter_by_id(UserId("u4".into()))).await?;
        Ok(rumble::Raw(json!(g.count(User::all()).await?)))
    });

    // typed rows of a custom field are read again by their newtype key
    b.query_field("lead").resolve(|r: rumble::Resolve<Me>| async move {
        r.guarded.find_first_or_throw(User::filter_by_id(UserId("u1".into()))).await
    });

    assert_eq!(ask(&b, "mutation { exercise }").await["exercise"], 3);
    assert_eq!(
        ask(&b, "{ lead { id home { city } } }").await["lead"],
        json!({ "id": "u1", "home": { "city": "Rome" } })
    );
}

#[derive(rumble::Args)]
struct Whom {
    id: String,
}

/// Rows are counted, updated and deleted by a rule only Toasty can ask, too.
#[tokio::test]
async fn guarded_writes_follow_rules_only_toasty_can_ask() {
    let not_ada = || User::fields().contact().is_mail().not().and(everyone());
    let b = connect("toasty_writes").await;
    b.abilities::<User>().allow(["read", "update", "delete"]).when(move |_: &Me| not_ada());
    exposed(&b);
    b.implement_count::<User>();

    b.mutation_field("promote").returns("Boolean").resolve(|r: rumble::Resolve<Me, Whom>| async move {
        let user = User::filter_by_id(UserId(r.args.id));
        r.guarded.update_one(user, |u| u.role(Role::TeamLead)).await?;
        Ok(rumble::Raw(json!(true)))
    });
    b.mutation_field("remove").returns("Boolean").resolve(|r: rumble::Resolve<Me, Whom>| async move {
        r.guarded.delete_one(User::filter_by_id(UserId(r.args.id))).await?;
        Ok(rumble::Raw(json!(true)))
    });

    assert_eq!(ask(&b, "{ usersCount }").await["usersCount"], 2);
    for (change, verb) in [("promote", "update"), ("remove", "delete")] {
        let refusal = refused(&b, &format!(r#"mutation {{ {change}(id: "u1") }}"#)).await;
        assert_eq!(refusal, format!("No matching `user` row to {verb}."));
    }

    ask(&b, r#"mutation { promote(id: "u3") }"#).await;
    let users = ask(&b, "{ users(orderBy: { id: asc }) { id role } }").await["users"].take();
    assert_eq!(users, json!([{ "id": "u2", "role": "MEMBER" }, { "id": "u3", "role": "TEAM_LEAD" }]));

    ask(&b, r#"mutation { remove(id: "u3") }"#).await;
    assert_eq!(ask(&b, "{ usersCount }").await["usersCount"], 1);
}

/// Optional, nested and repeated: the shapes `User` has none of.
#[derive(Debug, Clone, PartialEq, toasty::Embed)]
struct Contacts {
    first: Contact,
    second: Option<Contact>,
}

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
enum Place {
    Online,
    Shop { at: Address, floor: Option<i64> },
}

#[derive(Debug, Clone, PartialEq, toasty::Embed)]
struct Code(i64);

#[derive(Debug, toasty::Model)]
struct Shop {
    #[key]
    id: Code,
    contacts: Contacts,
    place: Place,
    roles: Vec<Role>,
    #[document]
    main: Note,
}

#[tokio::test]
async fn enums_hold_structs_and_structs_enums() {
    let url = empty_database("nested");
    let driver = || PostgreSQL::new(&url).unwrap();
    let mut db = toasty::Db::builder().models(toasty::models!(Shop)).build(driver()).await.unwrap();
    db.push_schema().await.unwrap();

    Shop::create()
        .id(Code(1))
        .contacts(Contacts { first: Contact::None, second: Some(Contact::Phone("1".into())) })
        .place(Place::Shop { at: address("Mill Lane", None, 1.0), floor: Some(2) })
        .roles(vec![Role::Member, Role::TeamLead])
        .main(Note { text: "a".into(), stars: 1 })
        .exec(&mut db)
        .await
        .unwrap();

    Shop::create()
        .id(Code(2))
        .contacts(Contacts { first: Contact::Mail { address: "m".into(), verified: false }, second: None })
        .place(Place::Online)
        .roles(Vec::<Role>::new())
        .main(Note { text: "b".into(), stars: 2 })
        .exec(&mut db)
        .await
        .unwrap();

    let b = rumble::rumble().models(toasty::models!(Shop)).driver(driver()).connect().await.unwrap();
    b.abilities::<Shop>().allow("read");
    b.implement_object::<Shop>();
    b.implement_query::<Shop>();

    let fields = "id contacts { first { variant mail { address verified } } second { variant phone { value } } }
        place { variant shop { floor at { streetName city geo { lat } } } } roles";

    let shops = [
        json!({
            "id": "1", "roles": ["member", "team_lead"],
            "contacts": { "first": { "variant": "NONE", "mail": null }, "second": { "variant": "PHONE", "phone": { "value": "1" } } },
            "place": {
                "variant": "SHOP",
                "shop": { "floor": 2, "at": { "streetName": "Mill Lane", "city": null, "geo": { "lat": 1.0 } } },
            },
        }),
        json!({
            "id": "2", "roles": [],
            "contacts": { "first": { "variant": "MAIL", "mail": { "address": "m", "verified": false } }, "second": null },
            "place": { "variant": "ONLINE", "shop": null },
        }),
    ];

    let planned = ask(&b, &format!("{{ shops(orderBy: {{ id: asc }}) {{ {fields} }} }}")).await;
    assert_eq!(planned["shops"], json!(shops));

    let by_level = ask(&b, &format!("{{ shops(orderBy: {{ id: asc }}) {{ {fields} main {{ text }} }} }}")).await;
    for ((read, shop), main) in
        by_level["shops"].as_array().unwrap().iter().zip(&shops).zip([json!({ "text": "a" }), json!({ "text": "b" })])
    {
        let mut shop = shop.clone();
        shop["main"] = main;
        assert_eq!(*read, shop);
    }

    for (filter, id) in [
        ("{ contacts: { first: { variant: { eq: MAIL } } } }", "2"),
        ("{ contacts: { second: { isNull: true } } }", "2"),
        ("{ contacts: { second: { variant: { eq: PHONE } } } }", "1"),
        ("{ place: { variant: { ne: ONLINE } } }", "1"),
    ] {
        for more in ["", "main { text }"] {
            let out = ask(&b, &format!("{{ shops(where: {filter}) {{ id {more} }} }}")).await;
            assert_eq!(
                (out["shops"].as_array().unwrap().len(), &out["shops"][0]["id"]),
                (1, &json!(id)),
                "{filter} {more}"
            );
        }
    }

    // a struct in a JSON column
    let out = ask(&b, r#"{ shops(where: { main: { text: { eq: "b" } } }) { id main { stars } } }"#).await;
    assert_eq!(out["shops"], json!([{ "id": "2", "main": { "stars": 2 } }]));
    let out = ask(&b, "{ shops(orderBy: { main: { stars: desc } }) { id } }").await;
    assert_eq!(out["shops"], json!([{ "id": "2" }, { "id": "1" }]));

    let one = ask(&b, "{ shop(id: \"2\") { place { variant } } }").await;
    assert_eq!(one["shop"]["place"]["variant"], "ONLINE");

    let shop = Shop::fields;
    let first = Contact::Mail { address: "m".into(), verified: false };
    let rules: Vec<(&str, toasty::stmt::Expr<bool>, Option<&str>)> = vec![
        ("enum in a struct", shop().contacts().first().mail().address().eq("m"), Some("2")),
        ("optional enum in a struct", shop().contacts().second().is_some(), Some("1")),
        ("in a variant", shop().place().shop().floor().eq(2), Some("1")),
        ("in a variant, not", shop().place().shop().floor().eq(2).not(), Some("2")),
        ("struct in a variant", shop().place().shop().at().street_name().eq("Mill Lane"), Some("1")),
        ("null in a variant", shop().place().shop().at().city().is_none(), Some("1")),
        ("whole enum in a struct", shop().contacts().first().eq(first.clone()), None),
        ("struct with an enum", shop().contacts().eq(Contacts { first, second: None }), None),
    ];

    for (what, rule, id) in rules {
        let b = rumble::rumble().models(toasty::models!(Shop)).driver(driver()).connect().await.unwrap();
        b.abilities::<Shop>().allow("read").when(move |_: &Me| rule.clone());
        b.implement_object::<Shop>();
        b.implement_query::<Shop>();

        for more in ["", "main { text }"] {
            let res = b.execute(b.session(Arc::new(Me("u1"))), &format!("{{ shops {{ id {more} }} }}")).await;
            let Some(id) = id else {
                assert_eq!(res.errors.len(), 1, "{what} is refused");
                continue;
            };

            assert!(res.errors.is_empty(), "{what}: {:?}", res.errors);
            let shops = res.data.into_json().unwrap()["shops"].clone();
            assert_eq!((shops.as_array().unwrap().len(), &shops[0]["id"]), (1, &json!(id)), "{what} {more}");
        }
    }
}

#[tokio::test]
async fn rules_with_nulls_inside_of_embedded_values_hide_columns() {
    let b = connect("nulls").await;
    b.abilities::<Post>().allow("read");
    b.abilities::<User>().allow("read").columns(|u| (rumble::column(u.id()), u.notes()));
    // null for `u2` and `u3`, who have no nick
    b.abilities::<User>()
        .allow("read")
        .columns(|u| (rumble::column(u.email()), rumble::column(u.contact())))
        .when(|_: &Me| User::fields().nick().eq(Email("ada".into())));

    exposed(&b);

    for (filter, ids) in [
        (r#"{ email: { like: "%" } }"#, &["u1"][..]),
        (r#"{ NOT: { email: { eq: "bob@example.org" } } }"#, &["u1", "u2", "u3"]),
        (r#"{ NOT: { email: { eq: "nobody" } } }"#, &["u1", "u2", "u3"]),
        ("{ contact: { variant: { in: [MAIL, PHONE, NONE] } } }", &["u1"]),
        ("{ NOT: { contact: { variant: { eq: PHONE } } } }", &["u1", "u2", "u3"]),
    ] {
        assert_eq!(matching(&b, filter).await, ids, "{filter}");
    }

    let own = "{ users(orderBy: { id: asc }) { id contact { variant } } }";
    assert_eq!(refused(&b, own).await, "Not allowed to read `contact` of this User");
}

/// Holds for every user, and only Toasty can ask it.
fn everyone() -> toasty::stmt::Expr<bool> {
    User::fields().home().ne(address("Nowhere", None, 0.0))
}

/// Every way to compare embedded values in Rust, as a rule: which rows it
/// grants, read both ways, and that a negated filter on what it hides tells
/// nothing about the other rows.
#[tokio::test]
async fn rules_compare_embedded_values_like_toasty() {
    let u = User::fields;
    let work = "ada@work.example";
    let mail = |verified| {
        let mail = u().contact().mail();
        mail.address().eq(work).and(mail.verified().eq(verified))
    };

    let rules: Vec<(&str, toasty::stmt::Expr<bool>, &[&str])> = vec![
        ("newtype", u().email().eq(Email("ada@example.org".into())), &["u1"]),
        ("optional newtype", u().nick().eq(Email("ada".into())), &["u1"]),
        ("optional newtype, not", u().nick().ne(Email("bob".into())), &["u1"]),
        ("newtype list", rumble::column(u().email()).in_list([Email("bob@example.org".into())]), &["u2"]),
        ("variant", u().role().is_member(), &["u2", "u3"]),
        ("variant, not", u().role().is_member().not(), &["u1"]),
        ("optional variant", u().level().eq(Level::Low), &["u3"]),
        ("whole struct", u().home().eq(address("Ash Way", Some("Kyiv"), 45.0)), &["u3"]),
        ("whole struct with a null", u().home().eq(address("Oak Road", None, 40.0)), &["u2"]),
        ("whole struct, unequal", u().home().ne(address("Oak Road", None, 40.0)), &["u1", "u3"]),
        ("whole struct, optional", u().work().eq(address("High Street", None, 51.5)), &["u1"]),
        ("optional struct, null", u().work().is_none(), &["u2", "u3"]),
        ("in a struct", u().home().geo().lat().gt(42.0), &["u1", "u3"]),
        ("data variant", u().contact().is_phone(), &["u2"]),
        ("data variant, not", u().contact().is_mail().not(), &["u2", "u3"]),
        ("in a variant", u().contact().mail().verified().eq(true), &["u1"]),
        ("in a variant, not", u().contact().mail().verified().eq(true).not(), &["u2", "u3"]),
        ("in a variant, unequal", u().contact().mail().verified().ne(false), &["u1"]),
        ("in a variant, like", u().contact().mail().address().like("%@work.example"), &["u1"]),
        ("in a variant, list", rumble::column(u().contact().mail().address()).in_list([work.to_string()]), &["u1"]),
        ("every field of a variant", mail(true), &["u1"]),
        ("other data in a variant", mail(false), &[]),
        ("every field of a variant, not", mail(true).not(), &["u2", "u3"]),
        ("a variant without data", u().contact().is_none(), &["u3"]),
        ("a variant without data, not", u().contact().is_none().not(), &["u1", "u2"]),
    ];

    let url = database("compare").await;
    let models = || toasty::models!(User, Post);
    let mut db = toasty::Db::builder().models(models()).build(PostgreSQL::new(&url).unwrap()).await.unwrap();

    // the planner has no comparison of several columns at once, so next to one
    // Toasty reads by every rule
    let by_toasty = rules.iter().map(|(what, rule, ids)| (*what, rule.clone().and(everyone()), *ids, false));
    let is_planned = |what: &str| !what.starts_with("whole struct");
    let rules: Vec<_> =
        rules.iter().map(|(what, rule, ids)| (*what, rule.clone(), *ids, is_planned(what))).chain(by_toasty).collect();

    for (what, rule, ids, is_planned) in rules {
        let mut rows = User::filter(rule.clone()).exec(&mut db).await.unwrap();
        rows.sort_by(|a, b| a.id.0.cmp(&b.id.0));
        assert_eq!(rows.iter().map(|u| u.id.0.as_str()).collect::<Vec<_>>(), ids, "{what}, read by Toasty");

        let setup = rumble::rumble().models(models()).driver(PostgreSQL::new(&url).unwrap());
        let b = setup.connect().await.unwrap();
        b.abilities::<Post>().allow("read");
        b.abilities::<User>().allow("read").columns(|u| (rumble::column(u.id()), u.notes()));
        b.abilities::<User>().allow("read").columns(|u| rumble::column(u.email())).when(move |_: &Me| rule.clone());
        exposed(&b);

        // the email shows on the rows of the rule only
        assert_eq!(read(&b, r#"{ email: { like: "%" } }"#, is_planned).await, ids, "{what}");

        for id in ["ada", "bob", "cy"] {
            let not = format!(r#"{{ NOT: {{ email: {{ eq: "{id}@example.org" }} }} }}"#);
            let hidden: Vec<_> = [("u1", "ada"), ("u2", "bob"), ("u3", "cy")]
                .into_iter()
                .filter(|(user, email)| *email != id || !ids.contains(user))
                .map(|(user, _)| user)
                .collect();

            assert_eq!(read(&b, &not, is_planned).await, hidden, "{what}: {not}");
        }
    }
}

/// Toasty 0.12 fails to compare an enum with data as a whole, or answers
/// wrong: every row is `!= Contact::None`. Such a rule grants nothing.
#[tokio::test]
async fn rules_refuse_whole_enums_with_data() {
    let contact = || User::fields().contact();
    let mail = || Contact::Mail { address: "ada@work.example".into(), verified: true };
    let b = connect("whole_enums").await;
    exposed(&b);
    b.abilities::<Post>().allow("read").when(move |_: &Me| Post::fields().author().contact().ne(Contact::None));
    b.abilities::<User>().allow("read").when(move |me: &Me| match me.0 {
        "eq" => contact().eq(mail()),
        "ne" => contact().ne(Contact::None),
        "not" => contact().eq(Contact::None).not(),
        "subquery" => User::fields().posts().any(Post::fields().author().contact().ne(Contact::None)),
        _ => rumble::column(contact()).in_list([mail()]),
    });

    for (who, query) in [
        ("eq", "{ users { id } }"),
        ("ne", "{ users { id } }"),
        ("not", "{ users { id } }"),
        ("list", "{ users { id } }"),
        ("subquery", "{ users { id } }"),
        ("related", "{ posts { id } }"),
    ] {
        let res = b.execute(b.session(Arc::new(Me(who))), query).await;
        assert_eq!(res.errors.len(), 1, "{who}: {res:?}");
        assert_eq!(res.data, rumble::async_graphql::Value::Null, "{who}");
    }
}

#[tokio::test]
async fn rules_reach_embedded_values_of_related_rows() {
    let rules: Vec<(&str, toasty::stmt::Expr<bool>, &[&str])> = vec![
        ("newtype", Post::fields().author().nick().eq(Email("ada".into())), &["p1", "p2"]),
        ("variant", Post::fields().author().contact().is_phone(), &["p3"]),
        ("in a struct", Post::fields().author().home().street_name().eq("Oak Road"), &["p3"]),
        ("struct", Post::fields().author().home().eq(address("Oak Road", None, 40.0)), &["p3"]),
        ("optional struct", Post::fields().author().work().is_none(), &["p3"]),
        ("in a variant", Post::fields().author().contact().mail().verified().eq(true), &["p1", "p2"]),
        ("variant, not", Post::fields().author().contact().is_phone().not(), &["p1", "p2"]),
        ("struct, unequal", Post::fields().author().home().ne(address("Nowhere", None, 0.0)), &["p1", "p2", "p3"]),
    ];

    // next to a comparison of a whole struct Toasty reads by every rule
    let by_toasty = rules.iter().map(|(what, rule, ids)| {
        let everywhere = Post::fields().author().home().ne(address("Nowhere", None, 0.0));
        (*what, rule.clone().and(everywhere), *ids)
    });
    let rules: Vec<_> = rules.iter().cloned().chain(by_toasty).collect();

    for (what, rule, ids) in rules {
        let b = connect("related").await;
        b.abilities::<User>().allow("read");
        b.abilities::<Post>().allow("read").when(move |_: &Me| rule.clone());
        exposed(&b);

        for more in ["", "author { notes { text } }"] {
            let out = ask(&b, &format!("{{ posts(orderBy: {{ id: asc }}) {{ id {more} }} }}")).await;
            let got: Vec<_> = out["posts"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
            assert_eq!(got, ids, "{what} {more}");
        }
    }
}

/// The status and body a request over HTTP is answered with.
#[cfg(feature = "tower")]
async fn http(b: &Rumble, req: http::request::Builder, body: Json) -> (u16, Json) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let body = if body.is_null() { String::new() } else { body.to_string() };
    let req = req.header("content-type", "application/json").body(http_body_util::Full::new(bytes::Bytes::from(body)));
    let res = rumble::tower::service(b.clone()).oneshot(req.unwrap()).await.unwrap();
    let status = res.status().as_u16();
    (status, serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap_or_default())
}

#[cfg(feature = "tower")]
#[tokio::test]
async fn rest_and_mcp_serve_embedded_values() {
    let b = open("http").await;
    b.build().unwrap();

    let (status, user) = http(&b, http::Request::get("/api/user/u1"), Json::Null).await;
    assert_eq!(
        (status, &user["home"]["geo"]["lat"], &user["role"]),
        (200, &json!(50.7), &json!("TEAM_LEAD")),
        "{user}"
    );
    assert_eq!(user["contact"]["mail"]["verified"], true, "{user}");
    assert_eq!(user["notes"], json!([{ "text": "hi", "stars": 3 }]));

    let (_, docs) = http(&b, http::Request::get("/api/openapi.json"), Json::Null).await;
    let schemas = &docs["components"]["schemas"];
    assert!(docs.to_string().contains("streetName"), "{docs}");
    assert!(schemas["AddressWhereInputArgument"].is_object(), "{schemas}");

    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "users", "arguments": { "where": { "home": { "city": { "eq": "Bonn" } } } } },
    });

    let (status, answer) =
        http(&b, http::Request::post("/mcp").header("accept", "application/json, text/event-stream"), call).await;
    assert!(status == 200 && answer.to_string().contains("Mill Lane"), "{status} {answer}");
}

#[tokio::test]
async fn subscriptions_follow_rows_with_newtype_keys() {
    use futures_util::StreamExt;

    let b = connect("live").await;
    b.abilities::<Post>().allow("read");
    b.abilities::<User>().allow(["read", "update"]);
    exposed(&b);
    b.mutation_field("promote").returns("Boolean").resolve(|r: rumble::Resolve<Me>| async move {
        r.guarded.update_one(User::filter_by_id(UserId("u2".into())), |u| u.role(Role::TeamLead)).await?;
        Ok(true)
    });

    b.build().unwrap();
    let live = |query: &str| b.execute_stream(b.session(Arc::new(Me("u1"))), query);
    let mut one = Box::pin(live(r#"subscription { user(id: "u2") { role } }"#));
    let mut leads =
        Box::pin(live("subscription { users(where: { role: { eq: TEAM_LEAD } }, orderBy: { id: asc }) { id } }"));

    let first = one.next().await.unwrap().data.into_json().unwrap();
    assert_eq!(first, json!({ "user": { "role": "MEMBER" } }));
    let first = leads.next().await.unwrap().data.into_json().unwrap();
    assert_eq!(first, json!({ "users": [{ "id": "u1" }] }));

    ask(&b, "mutation { promote }").await;
    let wait = std::time::Duration::from_secs(5);
    let next = tokio::time::timeout(wait, one.next()).await.unwrap().unwrap().data.into_json().unwrap();
    assert_eq!(next, json!({ "user": { "role": "TEAM_LEAD" } }));
    let next = tokio::time::timeout(wait, leads.next()).await.unwrap().unwrap().data.into_json().unwrap();
    assert_eq!(next, json!({ "users": [{ "id": "u1" }, { "id": "u2" }] }));
}

#[tokio::test]
async fn types_that_share_a_name_are_refused() {
    let b = connect("names").await;
    b.implement_object::<User>();
    b.implement_object::<Post>().name("Address");
    b.implement_query::<User>();

    assert_eq!(
        b.build().unwrap_err().message(),
        "the embedded type `Address` has the GraphQL name of another type; rename one of them"
    );
}
