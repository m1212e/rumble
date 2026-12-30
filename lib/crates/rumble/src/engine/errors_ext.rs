//! GraphQL error semantics async-graphql's dynamic schema leaves out:
//! resolver errors get their path, and a failed field nulls its parent up to
//! the nearest nullable field, as the spec requires.
//!
//! Failed fields leave a null and their error here, not in async-graphql's own
//! list: that one belongs to a whole subscription, whose events never see it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextResolve, ResolveInfo};
use async_graphql::{Name, PathSegment, QueryPathNode, QueryPathSegment, Response, ServerError, ServerResult, Value};

use crate::engine::session::Session;

#[derive(Default)]
pub(crate) struct ErrorTrace {
    /// Whether fields the caller can't read are left out instead of failing:
    /// where rumble chose the fields, nobody asked for them (see [`leave_out`]).
    pub(crate) leaves_out: bool,

    /// Return types of failed fields and of their ancestors.
    types: HashMap<String, String>,

    /// The paths above failed fields.
    above: HashSet<String>,

    errors: Vec<ServerError>,

    /// The root fields whose event has no value (see
    /// [`note_empty_event`](Self::note_empty_event)).
    empty_events: HashSet<String>,
}

impl ErrorTrace {
    pub(crate) fn new(leaves_out: bool) -> Self {
        Self { leaves_out, ..Self::default() }
    }

    /// Forgets the fields that failed, for the next event of a subscription.
    pub(crate) fn reset(&mut self) {
        // another root field may be about to send its event
        let empty_events = std::mem::take(&mut self.empty_events);
        *self = Self { empty_events, ..Self::new(self.leaves_out) };
    }

    /// Notes that the event the root field `name` sends next has no value. A
    /// subscription of async-graphql can't say so: it takes a null for an object
    /// and resolves its fields.
    pub(crate) fn note_empty_event(&mut self, name: &str) {
        self.empty_events.insert(name.to_owned());
    }
}

/// Marks the error of a field that can't be null and that the caller can't read.
pub(crate) const UNREADABLE: &str = "rumbleUnreadable";

/// Takes the fields the caller can't read, and their errors, out of the answer
/// to a selection of rumble's own, as REST, MCP and webhooks have it. One
/// hidden column would otherwise take all rows along. Elsewhere they stay
/// errors.
pub(crate) fn leave_out(trace: &Mutex<ErrorTrace>, data: &mut Value, errors: &mut Vec<ServerError>) {
    let leaves_out = trace.lock().unwrap().leaves_out;
    errors.retain_mut(|e| {
        let Some(extensions) = e.extensions.as_mut().filter(|ext| ext.get(UNREADABLE).is_some()) else { return true };
        extensions.unset(UNREADABLE);

        // a root field is what was asked for
        let is_left_out = leaves_out && e.path.len() > 1;
        if is_left_out {
            remove(data, &e.path);
        }

        !is_left_out
    });
}

/// Removes the field at `path` from its object.
fn remove(data: &mut Value, path: &[PathSegment]) {
    match (data, path) {
        (Value::Object(object), [PathSegment::Field(field)]) => {
            object.shift_remove(field.as_str());
        }
        (Value::Object(object), [PathSegment::Field(field), below @ ..]) => {
            if let Some(value) = object.get_mut(field.as_str()) {
                remove(value, below);
            }
        }
        (Value::List(items), [PathSegment::Index(i), below @ ..]) => {
            if let Some(item) = items.get_mut(*i) {
                remove(item, below);
            }
        }
        _ => {}
    }
}

/// Moves the errors of the fields that failed into the response.
pub(crate) fn collect(trace: &Mutex<ErrorTrace>, response: &mut Response) {
    response.errors.append(&mut trace.lock().unwrap().errors);
}

/// The type subscriptions select from.
pub(crate) const SUBSCRIPTION: &str = "Subscription";

pub(crate) struct ErrorPath;

impl ExtensionFactory for ErrorPath {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(ErrorPathExtension::default())
    }
}

/// Created per request.
#[derive(Default)]
struct ErrorPathExtension {
    failed: AtomicBool,
}

fn key(path: &[PathSegment]) -> String {
    serde_json::to_string(path).unwrap_or_default()
}

#[async_trait::async_trait]
impl Extension for ErrorPathExtension {
    async fn resolve(
        &self,
        ctx: &ExtensionContext<'_>,
        info: ResolveInfo<'_>,
        next: NextResolve<'_>,
    ) -> ServerResult<Option<Value>> {
        let node = info.path_node;
        let return_type = info.return_type;
        // ends the subscription, so async-graphql has to see it
        let ends_subscription = node.parent.is_none() && info.parent_type == SUBSCRIPTION;
        let result = match ends_subscription && takes_empty_event(ctx, node) {
            true => Ok(None),
            false => next.run(ctx, info).await,
        };

        // hot path: nothing failed so far, nothing to record
        if result.is_ok() && !self.failed.load(Ordering::Relaxed) {
            return result;
        }

        let Some(trace) = ctx.data_opt::<Arc<Session>>().map(|s| s.errors.clone()) else { return result };
        match result {
            Err(mut e) => {
                let path = path_of(node);
                if e.path.is_empty() {
                    e.path = path.clone();
                }

                let mut t = trace.lock().unwrap();
                t.types.insert(key(&path), return_type.to_string());
                let above = (1..path.len()).rev().map(|len| key(&path[..len]));
                for path in above {
                    // so are those above it
                    if !t.above.insert(path) {
                        break;
                    }
                }

                self.failed.store(true, Ordering::Relaxed);

                if ends_subscription {
                    return Err(e);
                }

                t.errors.push(e);
                Ok(None)
            }
            Ok(v) => {
                let mut t = trace.lock().unwrap();
                if !t.above.is_empty() {
                    let path = key(&path_of(node));
                    if t.above.contains(&path) {
                        t.types.insert(path, return_type.to_string());
                    }
                }

                Ok(v)
            }
        }
    }
}

/// Whether the event that the root field `node` sends has no value.
fn takes_empty_event(ctx: &ExtensionContext<'_>, node: &QueryPathNode<'_>) -> bool {
    let QueryPathSegment::Name(name) = node.segment else { return false };
    let session = ctx.data_opt::<Arc<Session>>();
    session.is_some_and(|session| session.errors.lock().unwrap().empty_events.remove(name))
}

/// A null on the way is an object of which every field failed: what an error
/// nulled takes the errors below it along (see [`propagate`]).
fn get_mut<'a>(value: &'a mut Value, segment: &PathSegment) -> Option<&'a mut Value> {
    if matches!((&*value, segment), (Value::Null, PathSegment::Field(_))) {
        *value = Value::Object(Default::default());
    }

    match (value, segment) {
        (Value::Object(o), PathSegment::Field(f)) => Some(o.entry(Name::new(f)).or_insert(Value::Null)),
        (Value::List(l), PathSegment::Index(i)) => l.get_mut(*i),
        _ => None,
    }
}

fn path_of(node: &QueryPathNode<'_>) -> Vec<PathSegment> {
    let mut path = Vec::new();
    let mut current = Some(node);
    while let Some(n) = current {
        path.push(match n.segment {
            QueryPathSegment::Name(name) => PathSegment::Field(name.to_string()),
            QueryPathSegment::Index(i) => PathSegment::Index(i),
        });

        current = n.parent;
    }

    path.reverse();
    path
}

fn set_null(data: &mut Value, path: &[PathSegment]) {
    if let Some(value) = path.iter().try_fold(data, get_mut) {
        *value = Value::Null;
    }
}

/// Paths in the order of the answer's lists, so those below the same field are
/// neighbors.
fn cmp_path(a: &[PathSegment], b: &[PathSegment]) -> std::cmp::Ordering {
    fn rank(segment: &PathSegment) -> (bool, usize, &str) {
        match segment {
            PathSegment::Index(i) => (false, *i, ""),
            PathSegment::Field(name) => (true, 0, name),
        }
    }

    a.iter().map(rank).cmp(b.iter().map(rank))
}

/// Nulls failed fields and propagates through non-null parents. Errors
/// below a field another error already nulled are dropped, as graphql-js
/// does, so each nulled subtree reports one error.
pub(crate) fn propagate(trace: &Mutex<ErrorTrace>, data: &mut Value, errors: &mut Vec<ServerError>) {
    let t = trace.lock().unwrap();
    // e.g. the result of a group, which went through this already
    if t.types.is_empty() {
        return;
    }

    errors.sort_by(|a, b| cmp_path(&a.path, &b.path));

    // the last one: in this order, errors below the same field are neighbors
    let mut nulled: Option<Vec<PathSegment>> = None;
    errors.retain(|e| {
        if e.path.is_empty() {
            return true;
        }

        if nulled.as_ref().is_some_and(|n| e.path.starts_with(n)) {
            return false;
        }

        // up to the nearest field that may be null, or the whole answer
        let is_required = |path: &[PathSegment]| t.types.get(&key(path)).is_some_and(|ty| ty.ends_with('!'));
        let len = (1..=e.path.len()).rev().find(|len| !is_required(&e.path[..*len])).unwrap_or(0);
        set_null(data, &e.path[..len]);
        nulled = Some(e.path[..len].to_vec());
        true
    });
}
