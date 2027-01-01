//! Turns what the rule grants by names into what the engine enforces.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use toasty_core::schema::app::{FieldTy, Model, ModelId, Schema};
use toasty_core::stmt::{Expr, Path};

use super::grants::{Granted, TableGrant};
use super::table::Table;
use crate::api::{Error, Grant, Json};
use crate::engine::async_graphql::Value as Gql;
use crate::engine::meta::{ColumnMeta, Meta, ModelMeta, RelationMeta};
use crate::engine::where_input::column_filter;
use crate::engine::{JointGrants, filter};

/// The names of a small API and its tables.
pub(super) struct Rights {
    meta: Arc<Meta>,

    /// The tables that clients can read, by their names in the database.
    tables: BTreeMap<String, ModelId>,

    /// Of every model, its columns by their names in the database.
    columns: HashMap<ModelId, HashMap<String, usize>>,

    /// Of the tables, the columns of each reference, by what the API calls it where
    /// it has both tables.
    references: HashMap<ModelId, HashMap<String, Vec<String>>>,
}

/// What a name in a condition means.
enum Named<'m> {
    Column(&'m ColumnMeta),
    Relation(&'m RelationMeta),
}

impl Rights {
    pub fn new(meta: Arc<Meta>, schema: &Schema, readable: Vec<(ModelId, &Table)>) -> Self {
        Self {
            meta,
            columns: schema.models().map(|model| (model.id(), columns(model))).collect(),
            tables: readable.iter().map(|(model, table)| (table.name.clone(), *model)).collect(),
            references: readable.into_iter().map(|(model, table)| (model, table.references.clone())).collect(),
        }
    }

    /// The names of the tables in the database.
    pub fn tables(&self) -> Vec<String> {
        self.tables.keys().cloned().collect()
    }

    pub fn models(&self) -> impl Iterator<Item = ModelId> {
        self.tables.values().copied()
    }

    /// What is wrong with a grant only fails reads of its table. That is for the
    /// app to know: it may tell of columns that the caller can't see.
    pub fn of(&self, granted: &Granted) -> JointGrants {
        let known = granted.iter().filter_map(|(table, grants)| Some((table, self.tables.get(table)?, grants)));
        known
            .map(|(table, model, grants)| {
                let grants = grants.iter().map(|grant| self.grant(*model, grant)).collect::<Result<_, _>>();
                let named = |e: Error| Error::internal(format!("a rule of \"{table}\" {}", e.message()));
                (*model, grants.map_err(named))
            })
            .collect()
    }

    fn grant(&self, model: ModelId, grant: &TableGrant) -> Result<Grant, Error> {
        let granted = match &grant.rows {
            None => Grant::all(),
            Some(rows) if is_blank(rows) => return Err(says_nothing(rows)),
            Some(rows) => Grant::filter(self.conditions(model, rows)?.ok_or_else(|| says_nothing(rows))?),
        };

        let Some(names) = &grant.columns else { return Ok(granted) };
        let mut columns = Vec::new();
        for name in names {
            columns.extend(self.columns_of(model, name)?);
        }

        Ok(Grant { columns: Some(columns), ..granted })
    }

    /// The column with this name, or those of a reference.
    fn columns_of(&self, model: ModelId, name: &str) -> Result<Vec<String>, Error> {
        let stored = self.columns.get(&model).and_then(|columns| columns.get(name));
        if let Some(own) = self.references.get(&model).and_then(|references| references.get(name)) {
            let m = self.meta.model(model);
            let own: Vec<_> = own.iter().filter_map(|column| self.columns.get(&model)?.get(column)).collect();
            if stored.is_some_and(|stored| !own.contains(&stored)) {
                return Err(ambiguous(name));
            }

            return Ok(own.iter().filter_map(|index| Some(m.column_by_index(**index)?.name.clone())).collect());
        }

        match self.named(model, name)? {
            Named::Column(column) => Ok(vec![column.name.clone()]),
            Named::Relation(_) => {
                Err(Error::new(format!("grants \"{name}\", which is no column but rows of another table")))
            }
        }
    }

    /// A column or relation by its name in the API, or a column by the one in the
    /// database. Two with the same are refused, as the wrong one could grant too
    /// much.
    fn named(&self, model: ModelId, name: &str) -> Result<Named<'_>, Error> {
        let m = self.meta.model(model);
        let hidden = format!("__{name}");
        let column = m.column(name).or_else(|| m.column(&hidden));
        let relation = m.relation(name).or_else(|| m.relation(&hidden));
        let stored = self.columns.get(&model).and_then(|columns| columns.get(name));
        let stored = stored.and_then(|index| m.column_by_index(*index));
        match (column, relation, stored) {
            (Some(column), None, Some(other)) if column.index != other.index => Err(ambiguous(name)),
            // `region` of the column "region", which the API calls `regionId`
            (None, Some(relation), Some(other)) if !relation.source_fields.contains(&other.index) => Err(Error::new(
                format!("names \"{name}\", which is a relation in the API and a column in the database"),
            )),
            (_, Some(relation), _) => Ok(Named::Relation(relation)),
            (Some(column), ..) | (_, _, Some(column)) => Ok(Named::Column(column)),
            (None, None, None) => Err(unknown(m, name)),
        }
    }

    /// `None` when they say nothing.
    fn conditions(&self, model: ModelId, conditions: &Json) -> Result<Option<Expr>, Error> {
        let Json::Object(fields) = conditions else {
            return Err(Error::new(format!("has no conditions but {conditions}")));
        };

        let mut all = Vec::new();
        for (name, value) in fields {
            let condition = match name.as_str() {
                "AND" => self.each(model, value)?.map(filter::and),
                "OR" => self.each(model, value)?.map(filter::or),
                "NOT" => self.conditions(model, value)?.map(filter::not),
                name => self.condition(model, name, value)?,
            };

            all.push(condition.ok_or_else(|| says_nothing(&serde_json::json!({ name.as_str(): value })))?);
        }

        Ok((!all.is_empty()).then(|| filter::and(all)))
    }

    fn each(&self, model: ModelId, conditions: &Json) -> Result<Option<Vec<Expr>>, Error> {
        let Json::Array(all) = conditions else {
            return Err(Error::new("needs a list for AND and OR"));
        };

        all.iter().map(|one| self.conditions(model, one)).collect()
    }

    fn condition(&self, model: ModelId, name: &str, value: &Json) -> Result<Option<Expr>, Error> {
        match self.named(model, name)? {
            Named::Column(column) => {
                let value = Gql::from_json(value.clone()).map_err(|e| Error::new(e.to_string()))?;
                let condition = column_filter(&self.meta, &column.path(model), column, &value);
                condition.map_err(|e| Error::new(format!("is wrong about \"{name}\": {}", e.message())))
            }
            Named::Relation(relation) if relation.junction.is_some() => {
                Err(Error::new(format!("follows \"{name}\" through a table between the two, which it can't")))
            }
            // the rows there need no right of their own: the app decides by them
            Named::Relation(relation) => Ok(self.conditions(relation.target, value)?.map(|there| {
                let rows = filter::and(vec![relation.rows(), there]);
                filter::any(Path::field(model, relation.index), relation.target, rows)
            })),
        }
    }
}

/// Whether a part of the conditions says nothing. Clients may leave such parts
/// in, but a rule that loses one grants more than it was meant to.
fn is_blank(conditions: &Json) -> bool {
    match conditions {
        Json::Null => true,
        Json::Object(fields) => {
            let is_empty = |(name, value): (&String, &Json)| {
                ["AND", "OR"].contains(&&**name) && value.as_array().is_some_and(Vec::is_empty)
            };
            fields.is_empty() || fields.iter().any(|field| is_empty(field) || is_blank(field.1))
        }
        Json::Array(items) => items.iter().any(is_blank),
        _ => false,
    }
}

fn ambiguous(name: &str) -> Error {
    Error::new(format!("names \"{name}\", which is one thing in the API and another column in the database"))
}

fn says_nothing(conditions: &Json) -> Error {
    Error::new(format!("has a condition that says nothing: {conditions}"))
}

fn unknown(model: &ModelMeta, name: &str) -> Error {
    Error::new(format!("names \"{name}\", which `{}` does not have", model.name))
}

fn columns(model: &Model) -> HashMap<String, usize> {
    let fields = model.as_root().into_iter().flat_map(|root| &root.fields);
    let columns = fields.filter(|field| matches!(field.ty, FieldTy::Primitive(_)));
    columns
        .filter_map(|field| Some((field.name.storage.clone().or_else(|| field.name.app.clone())?, field.id.index)))
        .collect()
}
