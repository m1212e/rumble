//! What the routes show of the schema.

use std::collections::{HashMap, HashSet};

use async_graphql::registry::{MetaField, MetaType, MetaTypeName, Registry};
use serde_json::Value as Json;

use crate::engine::graphql::ObjectConfig;
use crate::engine::meta::Meta;

/// Fields left out of generated selections and descriptions: those of hidden
/// types, and single fields by `(type, field)`. Used for AI callers.
#[derive(Default, Debug)]
pub(crate) struct Hide {
    /// Object types by their GraphQL names.
    pub(crate) types: HashSet<String>,

    /// The type and the name of each field.
    pub(crate) fields: HashSet<(String, String)>,

    /// Count queries of hidden models.
    pub(crate) counts: HashSet<String>,
}

impl Hide {
    /// Whether to leave out a member of `parent` by its name.
    fn member(&self, parent: &str, name: &str) -> bool {
        self.fields.contains(&(parent.to_string(), name.to_string()))
    }
}

/// The primary key fields per object type.
pub type Keys = HashMap<String, Vec<String>>;

/// The primary keys of the exposed models, by the names of their types.
pub(crate) fn keys(meta: &Meta, objects: &[ObjectConfig]) -> Keys {
    let key = |object: &ObjectConfig| meta.model(object.model).key_columns().map(|c| c.name.clone()).collect();

    objects.iter().map(|object| (object.type_name.clone(), key(object))).collect()
}

/// The JSON Schema of each of the host's scalars that has one.
pub(crate) type ScalarSchemas = HashMap<String, Json>;

/// What routes show of the schema.
#[derive(Clone, Copy)]
pub(crate) struct View<'a> {
    pub(crate) registry: &'a Registry,
    pub(crate) scalars: &'a ScalarSchemas,
    pub(crate) keys: &'a Keys,

    /// Levels of relations shown in full before related rows are their keys.
    pub(crate) relation_depth: usize,

    /// What to leave out.
    pub(crate) hide: Option<&'a Hide>,
}

/// Where an object sits below the one a route returns.
#[derive(Clone, Copy)]
pub(super) struct Nesting {
    depth: usize,

    /// Levels of relations still shown in full.
    relations: usize,
}

/// How a route shows a field of an object type.
pub(super) enum Shape<'a> {
    Leaf,

    /// An embedded object, or a relation still within the relation depth.
    Expand(Nesting),

    /// A relation past the relation depth: the related rows' keys.
    Keys(&'a [String]),

    Skip,
}

impl<'a> View<'a> {
    /// The object a route returns.
    pub(super) fn top(self) -> Nesting {
        Nesting { depth: 0, relations: self.relation_depth }
    }

    /// Whether to leave out the field `name` of the type `parent`.
    pub(super) fn hides_field(self, parent: &str, name: &str, ty: &str) -> bool {
        self.hide
            .is_some_and(|hide| hide.types.contains(MetaTypeName::concrete_typename(ty)) || hide.member(parent, name))
    }

    /// Whether to leave out a value of an enum.
    pub(super) fn hides_value(self, type_name: &str, value: &str) -> bool {
        self.hide.is_some_and(|hide| hide.member(type_name, value))
    }

    /// How to show the field `f` of an object at `at`.
    pub(super) fn shape(self, f: &MetaField, at: Nesting) -> Shape<'a> {
        if f.name.starts_with("__") || f.args.values().any(|a| a.ty.ends_with('!')) {
            return Shape::Skip;
        }

        let depth = at.depth + 1;
        match self.registry.types.get(MetaTypeName::concrete_typename(&f.ty)) {
            Some(MetaType::Scalar { .. } | MetaType::Enum { .. }) => Shape::Leaf,
            Some(MetaType::Object { .. }) => match self.keys.get(MetaTypeName::concrete_typename(&f.ty)) {
                Some(_) if at.relations > 0 => Shape::Expand(Nesting { depth, relations: at.relations - 1 }),
                Some(key) => Shape::Keys(key),
                None if f.args.is_empty() && at.depth < 3 => Shape::Expand(Nesting { depth, ..at }),
                None => Shape::Skip,
            },
            _ => Shape::Skip,
        }
    }

    /// What a route selects of a type (see the module docs).
    pub(super) fn selection(self, ty: &str, at: Nesting) -> String {
        let Some(MetaType::Object { fields, .. }) = self.registry.types.get(MetaTypeName::concrete_typename(ty)) else {
            return String::new();
        };

        let mut out = Vec::new();
        for f in fields.values().filter(|f| !self.hides_field(MetaTypeName::concrete_typename(ty), &f.name, &f.ty)) {
            match self.shape(f, at) {
                Shape::Leaf => out.push(f.name.clone()),
                Shape::Keys(key) => out.push(format!("{} {{ {} }}", f.name, key.join(" "))),
                Shape::Expand(below) => {
                    let inner = self.selection(&f.ty, below);
                    if !inner.is_empty() {
                        out.push(format!("{} {inner}", f.name));
                    }
                }
                Shape::Skip => {}
            }
        }

        if out.is_empty() { String::new() } else { format!("{{ {} }}", out.join(" ")) }
    }
}
