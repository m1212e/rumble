//! What can be read. Each model gets a list (`posts`) and a single row
//! (`post(id: …)`), both also as subscriptions that send the result again
//! whenever it changes.

use rumble::types::{ObjectType, TypedName};
use rumble::{Error, Raw, Resolve, Rumble};
use serde_json::json;

use crate::context::Caller;
use crate::models::{Comment, Post, User};
use crate::scalars::Slug;

/// How a user's posts do.
#[derive(rumble::Output)]
struct Statistics {
    published: i32,
    drafts: i32,
    mood: Mood,
}

#[derive(rumble::Args)]
struct Linked {
    slug: Slug,
}

#[derive(rumble::Enum)]
enum Mood {
    Quiet,
    Busy,
}

pub fn expose(r: &Rumble) {
    r.implement_query::<User>();
    r.implement_query::<Post>();
    // other names than `comments` and `comment`. `list_action` and `read_action`
    // check another action than `read`
    r.implement_query::<Comment>().list_name("discussion").single_name("remark");

    // `postsCount`
    r.implement_count::<Post>();
    // counts include the rows that a filter on app level would drop, so tables with
    // one need `is_allowed`, which decides who may count at all
    r.implement_count::<Comment>()
        .name("numberOfRemarks")
        .is_allowed(|caller: &Caller, is_ai: bool| caller.user_id.is_some() && !is_ai);

    rows(r);
    own_types(r);
    described_types(r, &[("code", "String!"), ("weight", "Float"), ("courier", "Courier")]);
}

/// Queries of your own that return rows. `guarded` reads through the caller's
/// abilities.
fn rows(r: &Rumble) {
    r.query_field("myPosts").resolve(|r: Resolve<Caller>| async move {
        r.guarded.find_many(Post::filter_by_author_id(r.context.signed_in()?)).await
    });

    // NOT_FOUND if there is none, `find_first` returns an `Option` instead
    r.query_field("me").resolve(|r: Resolve<Caller>| async move {
        r.guarded.find_first_or_throw(User::filter_by_id(r.context.signed_in()?)).await
    });

    // a Toasty query of your own checks no abilities. `guarded.filter` gives you the
    // rows the caller may read as a condition
    r.query_field("titles").resolve(|r: Resolve<Caller>| async move {
        r.transaction(|mut tx| async move {
            let readable = tx.guarded.filter::<Post>("read").await?;
            let titles = Post::filter(readable).select(Post::fields().title());
            Ok(titles.exec(&mut tx.toasty).await?)
        })
        .await
    });
}

/// Queries that return types of your own instead of a model.
fn own_types(r: &Rumble) {
    // `linkTo(slug: "Hello World")` answers "/posts/hello-world"
    r.query_field("linkTo")
        .resolve(|r: Resolve<Caller, Linked>| async move { Ok::<_, Error>(format!("/posts/{}", r.args.slug)) });

    r.query_field("myStatistics").resolve(|r: Resolve<Caller>| async move {
        let author_id = r.context.signed_in()?;
        let mine = || Post::filter_by_author_id(author_id);
        let all = r.guarded.count(mine()).await? as i32;
        let published = r.guarded.count(mine().filter(Post::fields().published().eq(true))).await? as i32;
        let mood = if all > 2 { Mood::Busy } else { Mood::Quiet };
        Ok(Statistics { published, drafts: all - published, mood })
    });

    // without Rust types: name the GraphQL types yourself and work with JSON
    r.query_field("echo")
        .description("Returns what it gets")
        .arg("times", "Int!")
        .arg("value", "JSON")
        .returns("JSON!")
        .resolve(|r: Resolve<Caller, Raw>| async move { Ok(Raw(json!({ "received": r.args.0 }))) });
}

/// What customers may ask about deliveries. `columns` stands for what an app reads
/// from a file or another service when it starts, so there are no Rust types for it.
fn described_types(r: &Rumble, columns: &[(&str, &str)]) {
    let fields = columns.iter().map(|(name, ty)| TypedName::new(*name, *ty)).collect();
    r.object_type(ObjectType { name: "Delivery".into(), description: Some("A parcel on its way.".into()), fields });
    r.object_type(ObjectType {
        name: "Courier".into(),
        description: None,
        fields: vec![TypedName::new("name", "String!"), TypedName::new("phone", "String")],
    });

    // `r.input_type` and `r.enum_type` do the same for arguments and enums
    r.query_field("deliveries").returns("[Delivery!]!").resolve(|r: Resolve<Caller>| async move {
        let mut delivery = json!({ "code": "R-1", "weight": 2.5 });
        // the courier costs another request, so only who asks for one waits for it
        if r.selection.has("courier") {
            delivery["courier"] = json!({ "name": "Ada", "phone": null });
        }

        Ok(Raw(json!([delivery])))
    });
}
