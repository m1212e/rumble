//! The built engine, sessions, transactions and running subscriptions.

use wasm_bindgen_futures::JsFuture;

use super::*;

#[wasm_bindgen]
pub struct Engine {
    pub(crate) inner: rumble::Engine,
    pub(crate) pubsub: Option<Arc<pubsub::JsPubSub>>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        tracing_js::unregister(self.inner.instance());
    }
}

#[wasm_bindgen]
impl Engine {
    pub fn sdl(&self) -> String {
        self.inner.sdl()
    }

    /// Whether a browser at `origin` may open a WebSocket (see the Rust docs).
    #[wasm_bindgen(js_name = websocketOriginAllowed)]
    pub fn websocket_origin_allowed(&self, origin: Option<String>, host: Option<String>) -> bool {
        self.inner.websocket_origin_allowed(origin.as_deref(), host.as_deref())
    }

    /// Whether a URL addresses the MCP endpoint.
    #[wasm_bindgen(js_name = isMcpUrl)]
    pub fn is_mcp_url(&self, url: &str) -> bool {
        self.inner.http_config().mcp.as_ref().is_some_and(|m| rumble::mcp::is_mcp_path(m, url))
    }

    /// Starts a request for the caller described by `ctx`.
    pub fn session(&self, ctx: JsValue) -> Session {
        let ctx: rumble::Ctx = Arc::new(SendWrapper::new(ctx));
        Session { inner: self.inner.session(ctx) }
    }

    /// Answers a GraphQL over HTTP request; resolves to `{ status, headers, body }`.
    /// `context()` builds the request context, it may return a promise.
    pub fn handle(&self, request: web_sys::Request, context: Function) -> Promise {
        let engine = self.inner.clone();
        let max_body = engine.limits().max_body_bytes;

        let answer = |request| {
            runtime::spawn(async move {
                let context = Arc::new(SendWrapper::new(context));
                let response = engine
                    .handle(request, move |_| {
                        let context = context.clone();

                        SendWrapper::new(async move {
                            let value = context.call0(&JsValue::NULL).map_err(js_error)?;
                            let value = match value.dyn_into::<Promise>() {
                                Ok(p) => runtime::await_js(p).await.map_err(js_error)?,
                                Err(v) => v,
                            };

                            Ok(Arc::new(SendWrapper::new(value)) as rumble::Ctx)
                        })
                    })
                    .await;

                let out = js_sys::Object::new();
                Reflect::set(&out, &"status".into(), &JsValue::from(response.status))?;

                let headers = Array::new();
                for (k, v) in response.headers {
                    headers.push(&Array::of2(&k.into(), &v.into()));
                }

                Reflect::set(&out, &"headers".into(), &headers)?;

                match response.body {
                    rumble::Body::Bytes(bytes) => {
                        Reflect::set(&out, &"body".into(), &js_sys::Uint8Array::from(&bytes[..]).into())?;
                    }
                    rumble::Body::Stream(events) => {
                        let events = events.map(|chunk| String::from_utf8_lossy(&chunk).into_owned()).boxed();
                        Reflect::set(&out, &"events".into(), &Listener::new(events).into())?;
                    }
                }

                Ok(out.into())
            })
        };

        // the client may send slowly: the runtime starts once the body is
        // here, as it would busy-wait for it
        wasm_bindgen_futures::future_to_promise(async move {
            let request = http_request(&request, max_body).await?;
            JsFuture::from(answer(request)).await
        })
    }

    /// An OpenAPI 3 description of the REST routes, as JSON.
    pub fn openapi(&self) -> String {
        self.inner.openapi().to_string()
    }

    /// Announces that rows of `table` changed outside the engine, so query
    /// subscriptions reading it run again. Forwarded like the engine's own writes.
    pub fn changed(&self, table: &str) {
        self.inner.changed(table);
        runtime::pump();
    }

    /// Announces a change of these rows of `table` (`kind`: insert, update
    /// or delete; `keys`: primary keys, arrays for composite ones).
    #[wasm_bindgen(js_name = changedRows)]
    pub fn changed_rows(&self, table: &str, kind: &str, keys: JsValue) -> Result<(), JsValue> {
        let kind = match kind {
            "insert" => rumble::pubsub::ChangeKind::Insert,
            "update" => rumble::pubsub::ChangeKind::Update,
            "delete" => rumble::pubsub::ChangeKind::Delete,
            other => return Err(err(format!("unknown change `{other}`"))),
        };

        let keys = match js_to_json(&keys)? {
            serde_json::Value::Array(keys) => keys,
            single => vec![single],
        };

        self.inner.changed_rows(table, kind, keys);
        runtime::pump();
        Ok(())
    }

    /// Subscriptions running now, e.g. to watch for leaks.
    #[wasm_bindgen(js_name = activeSubscriptions)]
    pub fn active_subscriptions(&self) -> usize {
        self.inner.active_subscriptions()
    }

    /// Groups of equal query subscriptions sharing their runs now.
    #[wasm_bindgen(js_name = sharedSubscriptionGroups)]
    pub fn shared_subscription_groups(&self) -> usize {
        self.inner.shared_subscription_groups()
    }

    /// Stops listening to the pubsub.
    #[wasm_bindgen(unchecked_return_type = "Promise<void>")]
    pub fn close(&self) -> Promise {
        self.pubsub.as_ref().map_or_else(|| Promise::resolve(&JsValue::UNDEFINED), |p| p.close())
    }

    /// Executes a request that may be a subscription; `start` the returned
    /// listener to receive each JSON response.
    pub fn subscribe(
        &self,
        session: &Session,
        query: String,
        variables: Option<String>,
        operation_name: Option<String>,
    ) -> Result<Listener, JsValue> {
        let request = request(query, variables, operation_name)?;
        let responses = self
            .inner
            .execute_stream(session.inner.clone(), request)
            .map(|r| serde_json::to_string(&r).unwrap_or_default())
            .boxed();

        Ok(Listener::new(responses))
    }

    /// Serves one WebSocket connection (protocol `graphql-transport-ws`).
    /// `context(payload)` builds the request context from the client's
    /// `connection_init` payload and may throw to refuse it; `send(text)` and
    /// `close(code, reason)` act on the socket.
    pub fn websocket(&self, context: Function, send: Function, close: Function) -> WsConnection {
        let (tx, rx) = futures_channel::mpsc::unbounded::<String>();
        let context = Arc::new(SendWrapper::new(context));
        let out = self.inner.websocket(rx, move |payload| {
            let context = context.clone();

            SendWrapper::new(async move {
                let payload = js_sys::JSON::parse(&payload.to_string()).unwrap_or(JsValue::NULL);
                let value = context.call1(&JsValue::NULL, &payload).map_err(js_error)?;
                let value = match value.dyn_into::<Promise>() {
                    Ok(p) => runtime::await_js(p).await.map_err(js_error)?,
                    Err(v) => v,
                };

                Ok(Arc::new(SendWrapper::new(value)) as rumble::Ctx)
            })
        });

        let (abort, registration) = futures_util::future::AbortHandle::new_pair();
        let mut out = futures_util::stream::Abortable::new(out, registration);
        runtime::spawn_detached(async move {
            while let Some(message) = out.next().await {
                match message {
                    rumble::WsOutput::Text(text) => {
                        let _ = send.call1(&JsValue::NULL, &JsValue::from_str(&text));
                    }
                    rumble::WsOutput::Close(code, reason) => {
                        let _ = close.call2(&JsValue::NULL, &JsValue::from(code), &JsValue::from_str(&reason));
                    }
                }
            }
        });

        WsConnection { tx, abort }
    }

    /// Executes a GraphQL request; resolves to the JSON response.
    pub fn execute(
        &self,
        session: &Session,
        query: String,
        variables: Option<String>,
        operation_name: Option<String>,
    ) -> Promise {
        let engine = self.inner.clone();
        let session = session.inner.clone();

        runtime::spawn(async move {
            let request = request(query, variables, operation_name)?;
            let response = engine.execute(session, request).await;
            Ok(JsValue::from_str(&serde_json::to_string(&response).map_err(err)?))
        })
    }
}

/// A request, handed to custom resolvers to read and write through the
/// caller's abilities.
#[wasm_bindgen]
pub struct Session {
    pub(crate) inner: Arc<rumble::Session>,
}

fn model_id(s: &rumble::Session, model: &str) -> Result<toasty_core::schema::app::ModelId, JsValue> {
    Ok(s.meta().by_name(model).map_err(err)?.id)
}

#[wasm_bindgen]
impl Session {
    /// The filter of the caller's ability on `model` for `action`.
    pub fn filter(&self, model: String, action: String) -> Promise {
        let s = self.inner.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let ability = s.ability(id, &action).await.map_err(rumble_err)?;
            Ok(Filter { expr: ability.filter.clone() }.into())
        })
    }

    /// The caller's `action` ability on `model` as SQL for the host's own
    /// queries: the arguments of a template tag like Drizzle's `sql`. An
    /// `undefined` value stands for the host's table.
    #[wasm_bindgen(
        js_name = abilitySql,
        unchecked_return_type = "Promise<{ strings: string[]; values: unknown[] }>"
    )]
    pub fn ability_sql(&self, model: String, action: String) -> Promise {
        let s = self.inner.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let (sql, params) = s.ability_sql(id, &action, TABLE_MARKER).await.map_err(rumble_err)?;
            let sql = format!("({})", driver::cast_params(&sql, &params));
            let (strings, holes) = template(&sql);
            let strings: Array = strings.into_iter().map(JsValue::from).collect();
            let values: Array = holes
                .into_iter()
                .map(|hole| hole.map_or(JsValue::UNDEFINED, |n| driver::param(&params[n - 1].value)))
                .collect();

            let out = js_sys::Object::new();
            Reflect::set(&out, &"strings".into(), &strings)?;
            Reflect::set(&out, &"values".into(), &values)?;
            Ok(out.into())
        })
    }

    /// Joins the transaction open on `client`, a node-postgres connection: the
    /// session's statements run there.
    pub fn join(&self, client: JsValue) -> Promise {
        let s = self.inner.clone();
        let client = driver::Client::Connection(client.unchecked_into());

        runtime::spawn(async move {
            let tx = s.join(driver::JsDriver::new(client)).await.map_err(rumble_err)?;
            Ok(Transaction { inner: Some(tx) }.into())
        })
    }

    /// Reads rows the caller may `action`, as a JSON string.
    pub fn find(
        &self,
        model: String,
        filter: Option<Filter>,
        limit: Option<f64>,
        offset: Option<f64>,
        action: String,
    ) -> Promise {
        let s = self.inner.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let rows = s
                .find(
                    id,
                    rumble::loader::ListArgs {
                        filter: filter.map(|f| f.expr),
                        limit: limit.map(|l| l as i64),
                        offset: offset.map(|o| o as i64),
                        ..Default::default()
                    },
                    &action,
                )
                .await
                .map_err(rumble_err)?;

            Ok(JsValue::from_str(&serde_json::Value::Array(rows).to_string()))
        })
    }

    pub fn count(&self, model: String, filter: Option<Filter>) -> Promise {
        let s = self.inner.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let n = s.count(id, filter.map(|f| f.expr), None).await.map_err(rumble_err)?;
            Ok(JsValue::from_f64(n as f64))
        })
    }

    /// Updates the rows matching `filter` the caller may `action`; resolves
    /// to the updated rows as a JSON string.
    /// `defaults` are values the app fills in, which the caller needs no right to set.
    pub fn update(
        &self,
        model: String,
        filter: Option<Filter>,
        set: String,
        defaults: String,
        action: String,
    ) -> Promise {
        let s = self.inner.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let filter = write_filter(filter, &model, "update")?;
            let set: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&set).map_err(err)?;
            let defaults = serde_json::from_str(&defaults).map_err(err)?;
            let rows = s.update_with_defaults(id, filter, &set, &defaults, &action).await.map_err(rumble_err)?;
            Ok(JsValue::from_str(&serde_json::Value::Array(rows).to_string()))
        })
    }

    /// Inserts rows (a JSON array of objects); resolves to them as the caller may read them.
    /// `defaults` are values the app fills in per row, which the caller needs no right to set.
    pub fn insert(&self, model: String, rows: String, defaults: String, action: String) -> Promise {
        let s = self.inner.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let rows: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_str(&rows).map_err(err)?;
            let defaults: Vec<_> = serde_json::from_str(&defaults).map_err(err)?;
            let rows = s.insert_with_defaults(id, &rows, &defaults, &action).await.map_err(rumble_err)?;
            Ok(JsValue::from_str(&serde_json::Value::Array(rows).to_string()))
        })
    }

    /// Deletes the matching rows the caller may `action`; resolves to them as they were.
    pub fn delete(&self, model: String, filter: Option<Filter>, action: String) -> Promise {
        let s = self.inner.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let filter = write_filter(filter, &model, "delete")?;
            let rows = s.delete(id, filter, &action).await.map_err(rumble_err)?;
            Ok(JsValue::from_str(&serde_json::Value::Array(rows).to_string()))
        })
    }
}

/// Reads a fetch `Request`. Of a body larger than `max` it reads only enough
/// for the engine to refuse it, so a huge upload doesn't fill the memory.
async fn http_request(request: &web_sys::Request, max: Option<usize>) -> Result<rumble::HttpRequest, JsValue> {
    let headers = Array::from(&request.headers())
        .iter()
        .map(|pair| {
            let pair: Array = pair.unchecked_into();
            (pair.get(0).as_string().unwrap_or_default(), pair.get(1).as_string().unwrap_or_default())
        })
        .collect();

    let mut out = rumble::HttpRequest { method: request.method(), url: request.url(), headers, body: vec![] };

    let max = max.unwrap_or(usize::MAX);
    let declared = out.header("content-length").and_then(|l| l.trim().parse::<usize>().ok());
    if matches!(out.method.as_str(), "GET" | "HEAD") || declared.is_some_and(|l| l > max) {
        return Ok(out);
    }

    if let Some(stream) = request.body() {
        let reader: web_sys::ReadableStreamDefaultReader = stream.get_reader().unchecked_into();

        loop {
            let chunk = JsFuture::from(reader.read()).await?;
            if Reflect::get(&chunk, &"done".into())?.is_truthy() {
                break;
            }

            let chunk: js_sys::Uint8Array = Reflect::get(&chunk, &"value".into())?.dyn_into()?;
            out.body.extend(chunk.to_vec());

            if out.body.len() > max {
                let _ = JsFuture::from(reader.cancel()).await;
                break;
            }
        }
    }

    // some clients send a byte order mark, which JSON doesn't allow
    if out.body.starts_with(b"\xEF\xBB\xBF") {
        out.body.drain(..3);
    }

    Ok(out)
}

/// The filter of a write. It is required, so a forgotten one can't change
/// every row; `Filter.always()` opts into that.
fn write_filter(filter: Option<Filter>, table: &str, write: &str) -> Result<Expr, JsValue> {
    filter.map(|f| f.expr).ok_or_else(|| {
        rumble_err(rumble::Error::bad_request(format!(
            "{write} on `{table}` needs `where` (`where: Filter.always()` for every row the caller may {write})"
        )))
    })
}

/// Where [`Session::ability_sql`] leaves the table for the host.
const TABLE_MARKER: &str = "__rumble_table__";

/// Cuts `sql` at its parameters and table markers: the text around them, and
/// for each cut the number of the parameter, or nothing for the table.
fn template(sql: &str) -> (Vec<&str>, Vec<Option<usize>>) {
    let (mut strings, mut holes) = (vec![], vec![]);
    let (mut at, mut start, mut quote) = (0, 0, None);
    while let Some(c) = sql[at..].chars().next() {
        let rest = &sql[at..];
        let hole = if quote.is_some() {
            None
        } else if rest.starts_with(TABLE_MARKER) {
            Some((TABLE_MARKER.len(), None))
        } else {
            rest.strip_prefix('$').and_then(|n| {
                let digits = n.len() - n.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                Some((1 + digits, Some(n[..digits].parse().ok()?)))
            })
        };

        if let Some((length, value)) = hole {
            strings.push(&sql[start..at]);
            holes.push(value);
            at += length;
            start = at;
            continue;
        }

        // names and strings may contain what looks like a parameter
        if matches!(c, '"' | '\'') && quote.is_none_or(|q| q == c) {
            quote = if quote.is_none() { Some(c) } else { None };
        }

        at += c.len_utf8();
    }

    strings.push(&sql[start..]);
    (strings, holes)
}

/// A transaction the host opened, joined by the engine.
#[wasm_bindgen]
pub struct Transaction {
    inner: Option<rumble::Transaction>,
}

#[wasm_bindgen]
impl Transaction {
    /// The caller's session inside the transaction.
    pub fn session(&self) -> Result<Session, JsValue> {
        let tx = self.inner.as_ref().ok_or_else(|| err("the transaction is over"))?;
        Ok(Session { inner: tx.session().clone() })
    }

    /// The host committed: announce the writes to query subscriptions.
    pub fn committed(&mut self) -> Promise {
        let tx = self.inner.take();

        runtime::spawn(async move {
            if let Some(tx) = tx {
                tx.commit().await.map_err(rumble_err)?;
            }

            Ok(JsValue::UNDEFINED)
        })
    }
}

fn request(
    query: String,
    variables: Option<String>,
    operation_name: Option<String>,
) -> Result<async_graphql::Request, JsValue> {
    let mut request = async_graphql::Request::new(query);
    if let Some(v) = variables {
        let v: serde_json::Value = serde_json::from_str(&v).map_err(err)?;
        request = request.variables(async_graphql::Variables::from_json(v));
    }

    if let Some(op) = operation_name {
        request = request.operation_name(op);
    }

    Ok(request)
}

/// A stream of results (query subscription responses or server-sent events), pushed
/// to JS once started.
#[wasm_bindgen]
pub struct Listener {
    stream: RefCell<Option<futures_util::stream::BoxStream<'static, String>>>,
    abort: RefCell<Option<futures_util::future::AbortHandle>>,
}

impl Listener {
    fn new(stream: futures_util::stream::BoxStream<'static, String>) -> Self {
        Self { stream: RefCell::new(Some(stream)), abort: RefCell::new(None) }
    }
}

#[wasm_bindgen]
impl Listener {
    /// Calls `next(item)` for each item and `done()` once the stream ends
    /// (not after `close`).
    pub fn start(&self, next: Function, done: Function) -> Result<(), JsValue> {
        let stream = self.stream.borrow_mut().take().ok_or_else(|| err("the listener already started"))?;
        let (abort, registration) = futures_util::future::AbortHandle::new_pair();
        *self.abort.borrow_mut() = Some(abort);

        let mut stream = futures_util::stream::Abortable::new(stream, registration);
        runtime::spawn_detached(async move {
            while let Some(item) = stream.next().await {
                let _ = next.call1(&JsValue::NULL, &JsValue::from_str(&item));
            }

            if !stream.is_aborted() {
                let _ = done.call0(&JsValue::NULL);
            }
        });

        Ok(())
    }

    /// Stops the stream.
    pub fn close(&self) {
        self.stream.borrow_mut().take();

        if let Some(abort) = self.abort.borrow_mut().take() {
            abort.abort();
            runtime::pump();
        }
    }
}

impl Drop for Listener {
    /// A listener JS let go of (garbage collected) stops its stream.
    fn drop(&mut self) {
        if let Some(abort) = self.abort.get_mut().take() {
            abort.abort();
            runtime::pump();
        }
    }
}

impl Drop for WsConnection {
    fn drop(&mut self) {
        self.tx.close_channel();
        self.abort.abort();
        runtime::pump();
    }
}

/// One WebSocket connection.
#[wasm_bindgen]
pub struct WsConnection {
    tx: futures_channel::mpsc::UnboundedSender<String>,
    abort: futures_util::future::AbortHandle,
}

#[wasm_bindgen]
impl WsConnection {
    /// A text message from the client.
    pub fn receive(&self, message: String) {
        let _ = self.tx.unbounded_send(message);
        runtime::pump();
    }

    /// The socket closed.
    pub fn close(&self) {
        self.tx.close_channel();
        self.abort.abort();
        runtime::pump();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_is_cut_at_parameters_and_tables() {
        assert_eq!(
            template(r#"(__rumble_table__."a" = $1::int4 AND $12)"#),
            (vec!["(", r#"."a" = "#, "::int4 AND ", ")"], vec![None, Some(1), Some(12)])
        );

        assert_eq!(template("(FALSE)"), (vec!["(FALSE)"], vec![]));

        // inside quotes
        assert_eq!(
            template(r#"__rumble_table__."it's $1" = 'say "$2" ö' || $3"#),
            (vec!["", r#"."it's $1" = 'say "$2" ö' || "#, ""], vec![None, Some(3)])
        );
    }
}
