//! The options of webhook subscriptions, and how JS delivers the messages.

use std::net::IpAddr;
use std::time::Duration;

use js_sys::{Array, Function, Object, Promise, Reflect};
use rumble::engine::{BoxFuture, Error, WebhookConfig};
use serde::Deserialize;
use tsify::Tsify;
use wasm_bindgen::prelude::*;
use web_sys::{AbortSignal, Headers, RequestInit, RequestRedirect, Response};

use super::data::duration;
use crate::call::{boxed, call_js};
use crate::errors::js_error;
use crate::js::{self, Js};
use crate::{host, runtime};

/// Configures webhook subscriptions (`rest: { webhooks: { ... } }`).
#[derive(Default, Deserialize, Tsify)]
#[serde(rename_all = "camelCase")]
pub struct WebhookOptions {
    /// Also sends to `http:` URLs and to private addresses, which only this
    /// server can reach (`localhost`, your network). The URL comes from the
    /// caller, so leave it off in production.
    ///
    /// @default true with `NODE_ENV=development`, else false
    #[tsify(optional)]
    pub allow_any_target: Option<bool>,

    /// Asks a target first whether it wants the messages, by the endpoint
    /// verification of Standard Webhooks. The caller has to bring a `secret`
    /// then that the target knows.
    ///
    /// @default false
    #[tsify(optional)]
    pub verify_targets: Option<bool>,

    /// How many seconds to wait before each further try of a message that
    /// failed. The subscription ends when the last one fails; `[]` tries once.
    ///
    /// @default [1, 5, 15, 30, 60]
    #[tsify(optional)]
    pub retry_waits_seconds: Option<Vec<f64>>,

    /// Ends each webhook subscription after this many seconds.
    #[tsify(optional, type = "number")]
    pub max_subscription_webhook_lifetime_seconds: Option<f64>,

    /// How many webhook subscriptions may run at once, for all callers
    /// together. More are refused with status 429.
    ///
    /// @default 1000
    #[tsify(optional, type = "number")]
    pub max_active: Option<f64>,

    /// Sends a message, e.g. through a proxy. `body` is the exact text that
    /// `headers` sign. Return the target's `Response`, or nothing if the message
    /// arrived; throw to have it sent again. Follow no redirects.
    ///
    /// @default a `POST` with `fetch` that ends after 30 seconds
    #[tsify(
        optional,
        type = "(url: string, body: string, headers: Record<string, string>) => Promise<Response | void> | void"
    )]
    pub send: Option<Js<Function>>,
}

impl WebhookOptions {
    pub(super) fn config(self) -> WebhookConfig {
        let mut config = match self.send {
            Some(send) => WebhookConfig::new(move |url, body, headers| custom_send(send.clone(), url, body, headers)),
            None => WebhookConfig::new(|url, body, headers| boxed(async move { post(&url, &body, &headers).await })),
        };

        config = config.resolve(|host| boxed(async move { lookup(&host).await.map_err(js_error) }));
        config.any_target = self.allow_any_target.unwrap_or_else(super::in_development);
        config.verify_targets = self.verify_targets == Some(true);
        config.max_lifetime = self.max_subscription_webhook_lifetime_seconds.and_then(duration);
        if let Some(waits) = self.retry_waits_seconds {
            config.retry_waits = waits.into_iter().map(|wait| duration(wait).unwrap_or(Duration::ZERO)).collect();
        }

        if let Some(count) = self.max_active {
            config.max_active = Some(count as usize);
        }

        config
    }
}

type Answer = Result<http::Response<()>, Error>;

fn custom_send(send: Js<Function>, url: String, body: String, headers: http::HeaderMap) -> BoxFuture<Answer> {
    boxed(async move {
        let record = Object::new();
        for (name, value) in texts(&headers) {
            Reflect::set(&record, &name.into(), &value.into()).map_err(js_error)?;
        }

        let answer = call_js(&send, &Array::of3(&url.into(), &body.into(), &record)).await.map_err(js_error)?;
        match answer.dyn_ref::<Response>() {
            Some(response) => read(response),
            None => Ok(http::Response::new(())),
        }
    })
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch)]
    fn fetch(url: &str, init: &RequestInit) -> Result<Promise, JsValue>;
}

/// How long a target may take to answer, in milliseconds.
const DELIVERY_TIMEOUT: u32 = 30_000;

/// Sends a message with `fetch`. A redirect is an answer like any other:
/// whoever gave the address could send the server elsewhere with it.
async fn post(url: &str, body: &str, headers: &http::HeaderMap) -> Answer {
    let send = async {
        let sent = Headers::new()?;
        for (name, value) in texts(headers) {
            sent.set(name, value)?;
        }

        let init = RequestInit::new();
        init.set_method("POST");
        init.set_headers(&sent);
        init.set_body(&JsValue::from_str(body));
        init.set_redirect(RequestRedirect::Manual);
        init.set_signal(Some(&AbortSignal::timeout_with_u32(DELIVERY_TIMEOUT)));

        let response: Response = runtime::await_js(fetch(url, &init)?).await?.dyn_into()?;
        if let Some(body) = response.body() {
            runtime::await_js(body.cancel()).await?;
        }

        Ok(response)
    };

    read(&send.await.map_err(js_error)?)
}

fn texts(headers: &http::HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    headers.iter().filter_map(|(name, value)| Some((name.as_str(), value.to_str().ok()?)))
}

/// What the engine needs of an answer.
fn read(response: &Response) -> Answer {
    let mut answer = http::Response::builder().status(response.status());
    for entry in js_sys::try_iter(&response.headers()).ok().flatten().into_iter().flatten().flatten() {
        let entry = Array::from(&entry);
        if let (Some(name), Some(value)) = (entry.get(0).as_string(), entry.get(1).as_string()) {
            answer = answer.header(name, value);
        }
    }

    answer.body(()).map_err(|e| Error::new(e.to_string()))
}

/// The addresses of a host, from the runtime's `node:dns`. Those without it can't
/// tell where a name leads and refuse it.
async fn lookup(host: &str) -> Result<Vec<IpAddr>, JsValue> {
    let missing = || js_sys::Error::new("this server can't look up the address of `url`");
    let dns = host::node_module("node:dns/promises").ok_or_else(missing)?;
    let lookup = js::method(&dns, "lookup").ok_or_else(missing)?;

    let options = Object::new();
    Reflect::set(&options, &"all".into(), &true.into())?;
    let found = call_js(&lookup, &Array::of2(&host.into(), &options)).await?;
    let address = |found: JsValue| js::text(&found, "address").ok()??.parse().ok();
    Array::from(&found).iter().map(address).collect::<Option<_>>().ok_or_else(|| missing().into())
}
