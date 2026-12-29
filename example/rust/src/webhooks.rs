//! Webhooks: rumble can send the results of a subscription to a url. Name the
//! subscription you want:
//!
//! ```http
//! POST /api/webhook
//! { "subscription": "posts", "variables": { "limit": 10 }, "url": "http://localhost:3000/target" }
//! ```
//!
//! The answer contains an `id` and a `secret`. `DELETE /api/webhook/{id}` stops
//! it.

use axum::Json;
use axum::http::{HeaderMap, Response, StatusCode};
use reqwest::redirect;
use rumble::{Error, WebhookConfig};

pub fn config() -> WebhookConfig {
    // Without `any_target`, only public https urls are possible. It is on for this
    // example, since our target is on localhost. Do not use it in production, callers
    // could reach your internal network with it. If your server can reach one, it is
    // safest to send through a proxy that only allows public addresses
    WebhookConfig::new(send).any_target()
    // ask a target first if it wants the messages
    // .verify_targets()
    //
    // how many can run at the same time
    // .max_active(1000)
    //
    // stops each of them after a day
    // .max_lifetime(Duration::from_secs(24 * 60 * 60))
}

/// Sends a message with the HTTP client of your choice. It must not follow
/// redirects.
async fn send(url: String, body: String, headers: HeaderMap) -> Result<Response<()>, Error> {
    let failed = |e: reqwest::Error| Error::new(e.to_string());
    let client = reqwest::Client::builder().redirect(redirect::Policy::none()).build().map_err(failed)?;
    let answer = client.post(url).headers(headers).body(body).send().await.map_err(failed)?;

    let mut response = Response::new(());
    *response.status_mut() = answer.status();
    *response.headers_mut() = answer.headers().clone();
    Ok(response)
}

/// The receiving side. All messages are signed, so check them with a library of
/// <https://www.standardwebhooks.com>.
///
/// Answer with a 2xx status within 30 seconds, otherwise the message is sent
/// again a few times. A message might arrive twice, it has the same `webhook-id`
/// header then. Answer with 404 or 410 if you do not want any more.
pub async fn receive(Json(message): Json<serde_json::Value>) -> StatusCode {
    // `action` is "next" for each result, and "complete" at the end
    println!("Webhook: {message}");
    StatusCode::NO_CONTENT
}
