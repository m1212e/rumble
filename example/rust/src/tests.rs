//! `execute` runs a query without a server, which is handy for tests. Needs the
//! database.

use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::json;

use crate::context::Caller;
use crate::{api, database, database_url};

const ADA: Caller = Caller { user_id: Some(1), is_bot: false };
const NOBODY: Caller = Caller { user_id: None, is_bot: false };
const BOT: Caller = Caller { user_id: Some(1), is_bot: true };

#[tokio::test]
async fn callers_only_see_what_they_may() {
    let url = database_url();
    database::prepare(&url).await.unwrap();
    let rumble = api(&url).await.unwrap();

    let ask = async |caller: Caller, query: &str| {
        let response = rumble.execute(rumble.session(Arc::new(caller)), query).await;
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        response.data.into_json().unwrap()
    };

    let email = "{ user(id: 1) { name email } }";
    assert_eq!(ask(ADA, email).await["user"], json!({ "name": "Ada", "email": "ada@example.com" }));
    assert_eq!(ask(NOBODY, email).await["user"], json!({ "name": "Ada", "email": null }));
    assert_eq!(ask(BOT, email).await["user"], json!({ "name": "Ada", "email": null }));

    // the courier is only loaded for who asks
    let deliveries = ask(NOBODY, "{ deliveries { code courier { name } } }").await["deliveries"].clone();
    assert_eq!(deliveries, json!([{ "code": "R-1", "courier": { "name": "Ada" } }]));

    // subscriptions send the current result first, and then one for every change
    let mut live = rumble.execute_stream(rumble.session(Arc::new(NOBODY)), "subscription { user(id: 2) { name } }");
    let first = live.next().await.unwrap().data.into_json().unwrap();
    assert_eq!(first["user"]["name"], "Bob");
}
