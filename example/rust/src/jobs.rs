//! Work outside of a request.

use std::time::Duration;

use rumble::Rumble;
use toasty::Db;

use crate::AnyError;
use crate::models::Comment;

/// Deletes blocked comments every minute.
pub async fn clean_up(rumble: Rumble, mut db: Db) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        if let Err(e) = delete_spam(&rumble, &mut db).await {
            eprintln!("Cleaning up failed: {e}");
        }

        println!("{} subscriptions are running", rumble.active_subscriptions());
    }
}

/// If you change data without `guarded`, you need to notify the subscriptions
/// yourself. There are also `inserted` and `updated`, and `changed(table)` in case
/// you do not know the ids.
async fn delete_spam(rumble: &Rumble, db: &mut Db) -> Result<(), AnyError> {
    let spam = Comment::filter(Comment::fields().text().like("%spam%"));
    let ids: Vec<i32> = spam.select(Comment::fields().id()).exec(db).await?;
    Comment::filter(Comment::fields().id().in_list(ids.clone())).delete().exec(db).await?;
    rumble.deleted("rust_example_comments", ids);
    Ok(())
}
