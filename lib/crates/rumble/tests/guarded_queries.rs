//! The guarded API next to the same queries written by hand. Plain Toasty and
//! plain SQL with the caller's rule added to the condition have to give the
//! same rows, counts and changes. Against Postgres: DATABASE_URL or the local
//! dev database.

mod support;

use std::sync::Arc;

use rumble::{Error, Raw, Resolve, Rumble, Tx};
use serde_json::{Value as Json, json};
use support::{Database, Random, data, json_lines};
use toasty_core::stmt::{OrderBy, OrderByExpr};
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug, toasty::Model)]
#[table = "authors"]
struct Author {
    #[key]
    id: i64,
    name: String,
    team: Option<String>,
    #[has_many(pair = author)]
    books: toasty::Deferred<Vec<Book>>,
}

#[derive(Debug, toasty::Model)]
#[table = "books"]
struct Book {
    #[key]
    id: i64,
    title: String,
    pages: i64,
    genre: Option<String>,
    published: bool,
    #[index]
    author_id: Option<i64>,
    #[belongs_to(key = author_id, references = id)]
    author: toasty::Deferred<Option<Author>>,
}

/// The request context: the author who is asking.
struct Me {
    id: i64,
}

const TITLES: [&str; 5] = ["Ash", "Birch", "Cedar", "ash", "Elm 100%"];
const GENRES: [&str; 3] = ["crime", "poetry", "travel"];
const AUTHORS: &str = "insert into authors values
    (1, 'Ada', 'red'), (2, 'Bob', null), (3, 'Cleo', 'blue'), (4, 'Dan', 'red');";

/// The columns of a book, in SQL and from the model.
const BOOK: &str = "json_build_array(id, title, pages, genre, published, author_id)";

fn book(b: &Book) -> Json {
    json!([b.id, b.title, b.pages, b.genre, b.published, b.author_id])
}

fn books(found: &[Book]) -> Json {
    found.iter().map(book).collect()
}

/// What the first author may do, in SQL: a different part of the books per
/// action. In Toasty: [`readable`], [`updatable`] and [`deletable`].
const READ: &str = "(published or author_id = 1)";
const UPDATE: &str = "(genre is null or genre <> 'crime')";
const DELETE: &str = "(not published)";

fn readable(me: i64) -> toasty::stmt::Expr<bool> {
    Book::fields().published().eq(true).or(Book::fields().author_id().eq(me))
}

fn updatable() -> toasty::stmt::Expr<bool> {
    Book::fields().genre().is_none().or(Book::fields().genre().ne("crime".to_string()))
}

fn deletable() -> toasty::stmt::Expr<bool> {
    Book::fields().published().eq(false)
}

/// 40 random books, as SQL.
fn random_books(random: &mut Random) -> String {
    let quoted = |value: Option<String>| value.map_or("null".into(), |v| format!("'{v}'"));
    let books: Vec<String> = (1..=40)
        .map(|id| {
            let title = random.pick(&TITLES);
            let pages = random.below(6) * 100;
            let genre = random.chance(75).then(|| random.pick(&GENRES).to_string());
            let published = random.chance(50);
            let author = random.chance(80).then(|| (random.below(4) + 1).to_string());
            format!("({id}, '{title}', {pages}, {}, {published}, {})", quoted(genre), quoted(author))
        })
        .collect();

    books.join(", ")
}

/// The authors, `books` (id, title, pages, genre, published, author), and
/// the rules of each action.
async fn connect(name: &str, books: &str) -> (Database, Rumble) {
    let database = Database::new(
        &format!("guarded_{name}"),
        &format!(
            "create table authors (id bigint primary key, name text not null, team text);
             create table books (id bigint primary key, title text not null, pages bigint not null, genre text,
                published bool not null, author_id bigint references authors);
             {AUTHORS}
             insert into books values {books};"
        ),
    );

    let r = rumble::rumble()
        .models(toasty::models!(Author, Book))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .connect()
        .await
        .unwrap();

    r.abilities::<Author>().allow("read");
    r.abilities::<Book>().allow("read").when(|me: &Me| readable(me.id));
    r.abilities::<Book>().allow("update").when(updatable());
    r.abilities::<Book>().allow("delete").when(deletable());
    r.implement_object::<Author>();
    r.implement_object::<Book>();
    r.implement_query::<Book>();
    (database, r)
}

/// A condition on books, to write in Toasty and in SQL.
#[derive(Clone, Debug)]
enum Condition {
    Title(&'static str),
    TitleStarts(&'static str),
    PagesBelow(i64),
    PagesFrom(i64),
    PagesNot(i64),
    PagesIn(Vec<i64>),
    Genre(&'static str),
    GenreNot(&'static str),
    GenreMissing(bool),
    Published(bool),
    WrittenBy(i64),
    AuthorMissing(bool),
    AuthorNamed(&'static str),
    AuthorTeam(&'static str),
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
}

use Condition::*;

impl Condition {
    fn random(random: &mut Random, depth: usize) -> Self {
        let pages = |random: &mut Random| random.below(6) as i64 * 100;
        let inner = |random: &mut Random| Box::new(Self::random(random, depth - 1));

        match random.below(if depth == 0 { 14 } else { 20 }) {
            0 => Title(random.pick(&TITLES)),
            1 => TitleStarts(random.pick(&["A", "B", "Elm 100%", "x"])),
            2 => PagesBelow(pages(random)),
            3 => PagesFrom(pages(random)),
            4 => PagesNot(pages(random)),
            5 => PagesIn((0..random.below(4)).map(|_| pages(random)).collect()),
            6 => Genre(random.pick(&GENRES)),
            7 => GenreNot(random.pick(&GENRES)),
            8 => GenreMissing(random.chance(50)),
            9 => Published(random.chance(50)),
            10 => WrittenBy(random.below(4) as i64 + 1),
            11 => AuthorMissing(random.chance(50)),
            12 => AuthorNamed(random.pick(&["Ada", "Bob", "Cleo", "Dan"])),
            13 => AuthorTeam(random.pick(&["red", "blue"])),
            14..=15 => And(inner(random), inner(random)),
            16..=17 => Or(inner(random), inner(random)),
            _ => Not(inner(random)),
        }
    }

    fn toasty(&self) -> toasty::stmt::Expr<bool> {
        let b = Book::fields;
        match self {
            Title(title) => b().title().eq(*title),
            TitleStarts(prefix) => b().title().starts_with(*prefix),
            PagesBelow(n) => b().pages().lt(*n),
            PagesFrom(n) => b().pages().ge(*n),
            PagesNot(n) => b().pages().ne(*n),
            PagesIn(list) => b().pages().in_list(list.clone()),
            Genre(genre) => b().genre().eq(genre.to_string()),
            GenreNot(genre) => b().genre().ne(genre.to_string()),
            GenreMissing(true) => b().genre().is_none(),
            GenreMissing(false) => b().genre().is_some(),
            Published(published) => b().published().eq(*published),
            WrittenBy(author) => b().author_id().eq(*author),
            AuthorMissing(true) => b().author_id().is_none(),
            AuthorMissing(false) => b().author_id().is_some(),
            AuthorNamed(name) => b().author().name().eq(*name),
            AuthorTeam(team) => b().author().team().eq(team.to_string()),
            And(one, other) => one.toasty().and(other.toasty()),
            Or(one, other) => one.toasty().or(other.toasty()),
            Not(one) => one.toasty().not(),
        }
    }

    fn sql(&self) -> String {
        match self {
            Title(title) => format!("title = '{title}'"),
            TitleStarts(prefix) => format!("starts_with(title, '{prefix}')"),
            PagesBelow(n) => format!("pages < {n}"),
            PagesFrom(n) => format!("pages >= {n}"),
            PagesNot(n) => format!("pages <> {n}"),
            PagesIn(list) => {
                format!("pages = any('{{{}}}')", list.iter().map(i64::to_string).collect::<Vec<_>>().join(","))
            }
            Genre(genre) => format!("genre = '{genre}'"),
            GenreNot(genre) => format!("genre <> '{genre}'"),
            GenreMissing(missing) => format!("(genre is null) = {missing}"),
            Published(published) => format!("published = {published}"),
            WrittenBy(author) => format!("author_id = {author}"),
            AuthorMissing(missing) => format!("(author_id is null) = {missing}"),
            AuthorNamed(name) => format!("exists (select from authors a where a.id = author_id and a.name = '{name}')"),
            AuthorTeam(team) => format!("exists (select from authors a where a.id = author_id and a.team = '{team}')"),
            And(one, other) => format!("({} and {})", one.sql(), other.sql()),
            Or(one, other) => format!("({} or {})", one.sql(), other.sql()),
            Not(one) => format!("not ({})", one.sql()),
        }
    }
}

/// A list of books: a condition, an order that leaves no ties, and a page.
#[derive(Clone, Debug)]
struct List {
    condition: Condition,
    /// Columns and whether they go down; the id comes last.
    order: Vec<(&'static str, bool)>,
    limit: Option<usize>,
    offset: Option<usize>,
}

impl List {
    fn random(random: &mut Random) -> Self {
        let mut order: Vec<_> = (0..random.below(3))
            .map(|_| (random.pick(&["title", "pages", "genre", "published"]), random.chance(50)))
            .collect();

        order.push(("id", random.chance(50)));

        // Toasty takes an offset only next to a limit
        let limit = random.chance(60).then(|| random.below(12));
        let offset = limit.filter(|_| random.chance(60)).map(|_| random.below(10));
        Self { condition: Self::condition(random), order, limit, offset }
    }

    fn condition(random: &mut Random) -> Condition {
        Condition::random(random, 2)
    }

    fn order(&self) -> OrderBy {
        let exprs = self.order.iter().map(|(column, down)| -> OrderByExpr {
            let b = Book::fields();
            match (*column, *down) {
                ("title", true) => b.title().desc(),
                ("title", false) => b.title().asc(),
                ("pages", true) => b.pages().desc(),
                ("pages", false) => b.pages().asc(),
                ("genre", true) => b.genre().desc(),
                ("genre", false) => b.genre().asc(),
                ("published", true) => b.published().desc(),
                ("published", false) => b.published().asc(),
                (_, true) => b.id().desc(),
                (_, false) => b.id().asc(),
            }
        });

        OrderBy { exprs: exprs.collect() }
    }

    /// The query on the books that match `filter` too.
    fn toasty(&self, filter: Option<toasty::stmt::Expr<bool>>) -> toasty::stmt::Query<toasty::stmt::List<Book>> {
        use toasty::stmt::IntoStatement;

        let condition = match filter {
            Some(filter) => filter.and(self.condition.toasty()),
            None => self.condition.toasty(),
        };

        let query = Book::filter(condition).order_by(self.order());
        let query = match self.limit {
            Some(limit) => query.limit(limit),
            None => query,
        };

        let query = match self.offset {
            Some(offset) => query.offset(offset),
            None => query,
        };

        query.into_statement().into_query().unwrap()
    }

    fn sql(&self, columns: &str, rule: &str) -> String {
        let order: Vec<_> =
            self.order.iter().map(|(column, down)| format!("{column}{}", if *down { " desc" } else { "" })).collect();

        let limit = self.limit.map_or(String::new(), |n| format!(" limit {n}"));
        let offset = self.offset.map_or(String::new(), |n| format!(" offset {n}"));
        format!(
            "select {columns} as row from books where ({}) and {rule} order by {}{limit}{offset}",
            self.condition.sql(),
            order.join(", ")
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_are_the_ones_toasty_and_sql_give_with_the_rule_added() {
    let mut random = Random::seeded();
    let (database, r) = connect("lists", &random_books(&mut random)).await;
    let lists: Arc<Vec<List>> = Arc::new((0..150).map(|_| List::random(&mut random)).collect());

    let asked = lists.clone();
    r.query_field("run").returns("JSON").resolve(move |r: Resolve<Me, Raw>| {
        let lists = asked.clone();

        async move {
            let mut out = Vec::new();
            for list in lists.iter() {
                let guarded = r.guarded.find_many(list.toasty(None)).await?;
                let first = r.guarded.find_first(list.toasty(None)).await?;
                let filter = r.guarded.filter::<Book>("read").await?;
                let (by_filter, by_hand) = r
                    .transaction(|mut tx| async move {
                        let by_filter = list.toasty(Some(filter)).exec(&mut tx.toasty).await?;
                        let by_hand = list.toasty(Some(readable(tx.context.id))).exec(&mut tx.toasty).await?;
                        Ok((by_filter, by_hand))
                    })
                    .await?;

                out.push(json!({
                    "find_many": books(&guarded),
                    "find_first": first.as_ref().map(book),
                    "filter": books(&by_filter),
                    "toasty": books(&by_hand),
                }));
            }

            Ok(Raw(json!(out)))
        }
    });

    let out = data(&r, Arc::new(Me { id: 1 }), "{ run }").await["run"].take();
    let sql: Vec<String> = lists
        .iter()
        .map(|list| format!("select coalesce(json_agg(row), '[]') from ({}) t;", list.sql(BOOK, READ)))
        .collect();

    let expected = json_lines(&database.url, &sql.join("\n"));
    let mut partial = 0;
    for ((list, out), expected) in lists.iter().zip(out.as_array().unwrap()).zip(&expected) {
        let seed = random.seed;
        for way in ["toasty", "filter", "find_many"] {
            assert_eq!(&out[way], expected, "{way}, seed {seed}: {list:?}");
        }

        // `find_first` reads the first row whatever the limit says
        if list.limit != Some(0) {
            assert_eq!(out["find_first"], expected[0], "find_first, seed {seed}: {list:?}");
        }

        partial += usize::from((1..20).contains(&expected.as_array().unwrap().len()));
    }

    assert!(partial > 60, "only {partial} lists return some of the books, seed {}", random.seed);
}

/// Runs `write`, reads the whole table, and rolls back.
async fn undone<F, Fut>(r: &Resolve<Me, Raw>, write: F) -> Result<Json, Error>
where
    F: FnOnce(Tx<Me>) -> Fut,
    Fut: Future<Output = Result<Json, Error>>,
{
    let mut out = Json::Null;
    let result = r
        .transaction(|tx| {
            let out = &mut out;

            async move {
                let mut db = tx.toasty.clone();
                let written = write(tx).await?;
                let table = Book::all().order_by(Book::fields().id().asc()).exec(&mut db).await?;
                *out = json!({ "returned": written, "table": books(&table) });
                Err::<(), _>(Error::new("undo"))
            }
        })
        .await;

    match result {
        Err(e) if e.message() == "undo" => Ok(out),
        Err(e) => Err(e),
        Ok(()) => unreachable!(),
    }
}

/// The books, ordered by their ids.
fn sorted(mut found: Vec<Book>) -> Json {
    found.sort_by_key(|b| b.id);
    books(&found)
}

#[tokio::test(flavor = "multi_thread")]
async fn counts_and_writes_concern_the_rows_toasty_and_sql_pick_with_the_rule_added() {
    let mut random = Random::seeded();
    let (database, r) = connect("writes", &random_books(&mut random)).await;
    let conditions: Arc<Vec<Condition>> = Arc::new((0..60).map(|_| Condition::random(&mut random, 2)).collect());

    let asked = conditions.clone();
    r.mutation_field("run").returns("JSON").resolve(move |r: Resolve<Me, Raw>| {
        let conditions = asked.clone();

        async move {
            let mut out = Vec::new();
            for condition in conditions.iter() {
                let query = || Book::filter(condition.toasty());
                let restricted = |rule: toasty::stmt::Expr<bool>| Book::filter(rule.and(condition.toasty()));

                out.push(json!({
                    "count": r.guarded.count(query()).await?,
                    "update": undone(&r, |tx| async move {
                        let updated = tx.guarded.update(query(), |b| b.title("changed").pages(1)).await?;
                        Ok(sorted(updated))
                    }).await?,
                    "delete": undone(&r, |tx| async move { Ok(sorted(tx.guarded.delete(query()).await?)) }).await?,
                    "toasty": {
                        "update": undone(&r, |mut tx| async move {
                            restricted(updatable()).update().title("changed").pages(1).exec(&mut tx.toasty).await?;
                            Ok(Json::Null)
                        }).await?,
                        "delete": undone(&r, |mut tx| async move {
                            restricted(deletable()).delete().exec(&mut tx.toasty).await?;
                            Ok(Json::Null)
                        }).await?,
                    },
                }));
            }

            Ok(Raw(json!(out)))
        }
    });

    let out = data(&r, Arc::new(Me { id: 1 }), "mutation { run }").await["run"].take();
    let table = format!("select coalesce(json_agg({BOOK} order by id), '[]') from books");
    let sql: Vec<String> = conditions
        .iter()
        .map(|condition| {
            let condition = condition.sql();
            let update = format!("update books set title = 'changed', pages = 1 where ({condition}) and {UPDATE}");
            let delete = format!("delete from books where ({condition}) and {DELETE}");
            format!(
                "select count(*) from books where ({condition}) and {READ};
                 begin; {update}; {table} where title = 'changed' and {READ}; {table}; rollback;
                 {table} where ({condition}) and {DELETE} and {READ};
                 begin; {delete}; {table}; rollback;"
            )
        })
        .collect();

    let expected = json_lines(&database.url, &sql.join("\n"));
    let mut partial = 0;
    for ((condition, out), expected) in conditions.iter().zip(out.as_array().unwrap()).zip(expected.chunks(5)) {
        let [count, updated, after_update, deleted, after_delete] = expected else { unreachable!() };
        let seed = random.seed;
        assert_eq!(&out["toasty"]["update"]["table"], after_update, "toasty, update, seed {seed}: {condition:?}");
        assert_eq!(&out["toasty"]["delete"]["table"], after_delete, "toasty, delete, seed {seed}: {condition:?}");
        assert_eq!(&out["count"], count, "count, seed {seed}: {condition:?}");
        assert_eq!(&out["update"]["table"], after_update, "after update, seed {seed}: {condition:?}");
        assert_eq!(&out["update"]["returned"], updated, "update returns, seed {seed}: {condition:?}");
        assert_eq!(&out["delete"]["table"], after_delete, "after delete, seed {seed}: {condition:?}");
        assert_eq!(&out["delete"]["returned"], deleted, "delete returns, seed {seed}: {condition:?}");

        partial += usize::from((1..20).contains(&deleted.as_array().unwrap().len()));
    }

    assert!(partial > 20, "only {partial} conditions pick some of the books, seed {}", random.seed);
}

/// Six unpublished books of three authors. Nothing hides them from the first
/// author, who wrote half of them.
const DRAFTS: &str = "(1, 'one', 100, null, false, 1), (2, 'two', 600, null, false, 1),
    (3, 'three', 300, null, false, 1), (4, 'four', 500, null, false, 2),
    (5, 'five', 200, null, false, 2), (6, 'six', 400, null, false, 3)";

/// Runs a mutation of the first author on [`DRAFTS`]; what it answers.
async fn run<F, Fut>(name: &str, write: F) -> Json
where
    F: Fn(Resolve<Me, Raw>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Raw, Error>> + Send + 'static,
{
    let (_database, r) = connect(name, DRAFTS).await;
    r.mutation_field("run").returns("JSON").resolve(write);
    data(&r, Arc::new(Me { id: 1 }), "mutation { run }").await["run"].take()
}

/// The ids in what [`undone`] says is left of the table.
fn ids(rows: &Json) -> Vec<i64> {
    rows.as_array().unwrap().iter().map(|row| row[0].as_i64().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_takes_the_first_rows_of_an_ordered_and_limited_query() {
    let out = run("bounded_delete", |r| async move {
        let longest = || Book::all().order_by(Book::fields().pages().desc()).limit(2);

        Ok(Raw(json!({
            "toasty": undone(&r, |mut tx| async move {
                longest().delete().exec(&mut tx.toasty).await?;
                Ok(Json::Null)
            })
            .await?,
            "guarded": undone(&r, |tx| async move { Ok(sorted(tx.guarded.delete(longest()).await?)) }).await?,
        })))
    })
    .await;

    assert_eq!(ids(&out["toasty"]["table"]), [1, 3, 5, 6], "toasty");
    assert_eq!(ids(&out["guarded"]["table"]), [1, 3, 5, 6], "the delete ignored the limit");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_changes_the_page_of_its_query() {
    let out = run("bounded_update", |r| async move {
        let second = || Book::all().order_by(Book::fields().pages().desc()).limit(1).offset(1);

        Ok(Raw(json!({
            "read": books(&r.guarded.find_many(second()).action("update").await?),
            "guarded": undone(&r, |tx| async move {
                Ok(sorted(tx.guarded.update(second(), |b| b.title("changed")).await?))
            })
            .await?,
        })))
    })
    .await;

    assert_eq!(ids(&out["read"]), [4], "the page");

    let table = out["guarded"]["table"].as_array().unwrap().iter();
    let changed: Json = table.filter(|row| row[1] == "changed").cloned().collect();
    assert_eq!(ids(&changed), [4], "the update ignored the page");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_guarded_cant_run_is_refused_before_it_touches_a_row() {
    let out = run("refused", |r| async move {
        let ada = r.guarded.find_first_or_throw(Author::filter_by_id(1)).await?;
        let g = &r.guarded;
        let refused = [
            g.find_many(ada.books()).await.map(|_| ()),
            g.count(ada.books()).await.map(|_| ()),
            g.update(ada.books(), |b| b.title("changed")).await.map(|_| ()),
            g.delete(ada.books()).await.map(|_| ()),
        ];

        let mine = g.find_many(Book::filter_by_author_id(1).order_by(Book::fields().id().asc())).await?;
        let all = Book::all().order_by(Book::fields().id().asc());

        Ok(Raw(json!({
            "refused": refused.map(|r| r.map_err(|e| e.message().to_string()).unwrap_err()),
            "by the foreign key": books(&mine),
            "table": r.transaction(|mut tx| async move { Ok(books(&all.exec(&mut tx.toasty).await?)) }).await?,
        })))
    })
    .await;

    let message = "`guarded` can't run queries through a relation; filter by the foreign key instead";
    assert_eq!(out["refused"], json!([message, message, message, message]));
    assert_eq!(ids(&out["by the foreign key"]), [1, 2, 3]);
    assert_eq!(out["table"][0], json!([1, "one", 100, null, false, 1]));
    assert_eq!(ids(&out["table"]), [1, 2, 3, 4, 5, 6]);
}

#[tokio::test(flavor = "multi_thread")]
// the rule leaves three of the books
async fn a_count_stays_within_the_page_of_its_query() {
    let out = run("count_page", |r| async move {
        let g = &r.guarded;
        Ok(Raw(json!([
            g.count(Book::all()).await?,
            g.count(Book::all().limit(2)).await?,
            g.count(Book::all().limit(100)).await?,
            g.count(Book::all().limit(100).offset(2)).await?,
            g.count(Book::all().limit(1).offset(1)).await?,
            g.count(Book::all().limit(3).offset(100)).await?,
        ])))
    })
    .await;

    assert_eq!(out, json!([3, 2, 3, 1, 1, 0]));
}

#[tokio::test(flavor = "multi_thread")]
async fn related_rows_are_not_left_out_silently() {
    let out = run("include", |r| async move {
        let found = r.guarded.find_many(Author::all().include(Author::fields().books())).await;
        let book = Book::create().id(9).title("nine").pages(9).published(true);
        let added = r.guarded.insert(Author::create().id(9).name("Eve").books([book])).await;
        let refused = [found.map(|_| ()), added.map(|_| ())];
        Ok(Raw(json!(refused.map(|r| r.map_err(|e| e.message().to_string()).unwrap_err()))))
    })
    .await;

    assert_eq!(
        out,
        json!([
            "`guarded` can't run `include`; read the related rows with a call of their own",
            "`guarded` inserts one model at a time: insert the related rows of `author` on their own",
        ])
    );
}
