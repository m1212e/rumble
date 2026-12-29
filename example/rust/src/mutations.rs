//! What can be written. `guarded` checks every write against the caller's
//! abilities, and tells the subscriptions about it.
//!
//! Updates and deletes come in four variants:
//!
//! - `update` returns the changed rows, which may be none
//! - `update_or_throw` fails with `NOT_FOUND` if there are none
//! - `update_one` changes exactly one row and returns it, or fails as well
//! - `update_count` only returns how many there were. Use it for many rows
//!
//! Queries through a relation (`user.posts()`) don't work with `guarded`, use
//! the foreign key instead.

use rumble::{Error, ErrorCode, Resolve, Rumble};

use crate::abilities::Moderate;
use crate::context::Caller;
use crate::models::{Comment, Post};

#[derive(rumble::Args)]
struct NewPost {
    title: String,
}

#[derive(rumble::Args)]
struct NewPosts {
    posts: Vec<PostInput>,
}

/// An input object, for arguments with several fields.
#[derive(rumble::Input)]
struct PostInput {
    title: String,
    published: Option<bool>,
}

#[derive(rumble::Args)]
struct ById {
    id: i32,
}

#[derive(rumble::Args)]
struct RenamePost {
    id: i32,
    title: String,
}

pub fn expose(r: &Rumble) {
    create(r);
    update(r);
    delete(r);
}

fn create(r: &Rumble) {
    r.mutation_field("createPost").resolve(|r: Resolve<Caller, NewPost>| async move {
        let author_id = r.context.signed_in()?;
        r.guarded.insert(Post::create().title(r.args.title).published(false).author_id(author_id)).await
    });

    // several rows at once: all of them or none
    r.mutation_field("createPosts").resolve(|r: Resolve<Caller, NewPosts>| async move {
        let author_id = r.context.signed_in()?;
        let row = |post: PostInput| {
            Post::create().title(post.title).published(post.published.unwrap_or(false)).author_id(author_id)
        };
        r.guarded.insert_many(r.args.posts.into_iter().map(row)).await
    });
}

fn update(r: &Rumble) {
    // `mcp` offers the mutation to AI agents
    r.mutation_field("publishPost").mcp().resolve(|r: Resolve<Caller, ById>| async move {
        r.guarded.update_one(Post::filter_by_id(r.args.id), |post| post.published(true)).await
    });

    // clients get to read the message of your errors, and their code:
    // UNAUTHENTICATED, FORBIDDEN, NOT_FOUND or BAD_REQUEST. Other codes go with
    // `with_code`. Errors of the database stay internal
    r.mutation_field("renamePost").resolve(|r: Resolve<Caller, RenamePost>| async move {
        if r.is_ai() {
            return Err(Error::forbidden("Ask a person to do this."));
        }

        let title = r.args.title;
        if r.guarded.count(Post::filter(Post::fields().title().eq(&title))).await? > 0 {
            return Err(Error::new("There is a post with this title already.").with_code(ErrorCode::Conflict));
        }

        r.guarded.update_one(Post::filter_by_id(r.args.id), |post| post.title(title)).await
    });

    r.mutation_field("publishAllMyPosts").resolve(|r: Resolve<Caller>| async move {
        let mine = Post::filter_by_author_id(r.context.signed_in()?);
        let published = r.guarded.update_count(mine, |post| post.published(true)).await?;
        Ok::<_, Error>(published as i32)
    });
}

fn delete(r: &Rumble) {
    r.mutation_field("deletePost")
        .resolve(|r: Resolve<Caller, ById>| async move { r.guarded.delete_one(Post::filter_by_id(r.args.id)).await });

    // checks an action of our own instead of `delete`, see `abilities`
    r.mutation_field("removeComment").resolve(|r: Resolve<Caller, ById>| async move {
        let removed = r.guarded.delete_count(Comment::filter_by_id(r.args.id)).action(Moderate).await?;
        Ok::<_, Error>(removed == 1)
    });

    // several writes that succeed or fail together: `tx.guarded` and your own
    // Toasty queries on `tx.toasty` share the transaction, an `Err` rolls back
    r.mutation_field("deleteMyDrafts").resolve(|r: Resolve<Caller>| async move {
        r.transaction(|mut tx| async move {
            let mine = Post::filter_by_author_id(tx.context.signed_in()?);
            let drafts = mine.clone().filter(Post::fields().published().eq(false));
            let deleted = tx.guarded.delete(drafts).await?;
            if mine.count().exec(&mut tx.toasty).await? == 0 {
                return Err(Error::bad_request("Publish a post before you delete the drafts."));
            }

            Ok(deleted.len() as i32)
        })
        .await
    });
}
