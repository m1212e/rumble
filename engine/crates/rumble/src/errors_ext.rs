//! GraphQL error semantics async-graphql's dynamic schema leaves out:
//! resolver errors get their path, and a failed field nulls its parent up to
//! the nearest nullable field, as the spec requires.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextResolve, ResolveInfo};
use async_graphql::{Name, PathSegment, QueryPathNode, QueryPathSegment, ServerResult, Value};

use crate::session::Session;

#[derive(Default)]
pub(crate) struct ErrorTrace {
    /// Return types of failed fields and of their ancestors.
    types: HashMap<String, String>,
    failed: Vec<Vec<PathSegment>>,
}

pub(crate) struct ErrorPath;

impl ExtensionFactory for ErrorPath {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(ErrorPathExtension)
    }
}

struct ErrorPathExtension;

fn key(path: &[PathSegment]) -> String {
    serde_json::to_string(path).unwrap_or_default()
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

#[async_trait::async_trait]
impl Extension for ErrorPathExtension {
    async fn resolve(
        &self,
        ctx: &ExtensionContext<'_>,
        info: ResolveInfo<'_>,
        next: NextResolve<'_>,
    ) -> ServerResult<Option<Value>> {
        let node = info.path_node;
        let return_type = info.return_type.to_string();
        let trace = ctx.data_opt::<Arc<Session>>().map(|s| s.errors.clone());
        let result = next.run(ctx, info).await;
        let Some(trace) = trace else { return result };
        match result {
            Err(mut e) => {
                let path = path_of(node);
                if e.path.is_empty() {
                    e.path = path.clone();
                }
                let mut t = trace.lock().unwrap();
                t.types.insert(key(&path), return_type);
                t.failed.push(path);
                Err(e)
            }
            Ok(v) => {
                let mut t = trace.lock().unwrap();
                if !t.failed.is_empty() {
                    let path = path_of(node);
                    if t.failed.iter().any(|f| f.len() > path.len() && f.starts_with(&path)) {
                        t.types.insert(key(&path), return_type);
                    }
                }
                Ok(v)
            }
        }
    }
}

fn get_mut<'a>(value: &'a mut Value, segment: &PathSegment) -> Option<&'a mut Value> {
    match (value, segment) {
        (Value::Object(o), PathSegment::Field(f)) => Some(o.entry(Name::new(f)).or_insert(Value::Null)),
        (Value::List(l), PathSegment::Index(i)) => l.get_mut(*i),
        _ => None,
    }
}

fn set_null(data: &mut Value, path: &[PathSegment]) {
    let mut current = data;
    for (i, segment) in path.iter().enumerate() {
        if i + 1 == path.len() {
            match (current, segment) {
                (Value::Object(o), PathSegment::Field(f)) => {
                    o.insert(Name::new(f), Value::Null);
                }
                (Value::List(l), PathSegment::Index(i)) => {
                    if let Some(v) = l.get_mut(*i) {
                        *v = Value::Null;
                    }
                }
                _ => {}
            }
            return;
        }
        match get_mut(current, segment) {
            Some(next) if !matches!(next, Value::Null) => current = next,
            _ => return,
        }
    }
}

/// Nulls failed fields and propagates through non-null parents.
pub(crate) fn propagate(trace: &Mutex<ErrorTrace>, data: &mut Value) {
    let t = trace.lock().unwrap();
    for failed in &t.failed {
        let mut len = failed.len();
        loop {
            let path = &failed[..len];
            let non_null = t.types.get(&key(path)).is_some_and(|ty| ty.ends_with('!'));
            set_null(data, path);
            if !non_null {
                break;
            }
            len -= 1;
            if len == 0 {
                *data = Value::Null;
                break;
            }
        }
    }
}
