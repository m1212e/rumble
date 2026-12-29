//! What can be written. `guarded` checks every write against the caller's
//! abilities, and tells the subscriptions about it.

use rumble::{Error, Resolve, Rumble};

use crate::context::Caller;
use crate::models::Post;

#[derive(rumble::Args)]
struct NewPost {
    title: String,
}

#[derive(rumble::Args)]
struct PublishPost {
    post_id: i32,
}

pub fn expose(r: &Rumble) {
    r.mutation_field("createPost").resolve(|r: Resolve<Caller, NewPost>| async move {
        let author_id = r.context.signed_in()?;
        r.guarded.insert(Post::create().title(r.args.title).published(false).author_id(author_id)).await
    });

    // NOT_FOUND for a post that is missing or not the caller's; `mcp` offers the
    // mutation to AI agents
    r.mutation_field("publishPost").mcp().resolve(|r: Resolve<Caller, PublishPost>| async move {
        r.guarded.update_one(Post::filter_by_id(r.args.post_id), |post| post.published(true)).await
    });

    // for many rows: only returns how many there were, without loading them
    r.mutation_field("publishAllMyPosts").resolve(|r: Resolve<Caller>| async move {
        let mine = Post::filter_by_author_id(r.context.signed_in()?);
        let published = r.guarded.update_count(mine, |post| post.published(true)).await?;
        Ok::<_, Error>(published as i32)
    });

    // several writes that succeed or fail together: `tx.guarded` and your own
    // Toasty queries on `tx.toasty` share the transaction, an `Err` rolls back
    r.mutation_field("deleteMyDrafts").resolve(|r: Resolve<Caller>| async move {
        r.transaction(|tx| async move {
            let drafts =
                Post::filter_by_author_id(tx.context.signed_in()?).filter(Post::fields().published().eq(false));
            let deleted = tx.guarded.delete(drafts).await?;
            let mut toasty = tx.toasty.clone();
            if Post::filter_by_author_id(tx.context.signed_in()?).count().exec(&mut toasty).await? == 0 {
                return Err(Error::bad_request("Publish a post before you delete the drafts."));
            }

            Ok(deleted.len() as i32)
        })
        .await
    });
}
