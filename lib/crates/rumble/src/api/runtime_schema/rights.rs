//! Turns what the rule grants by names into what the engine enforces.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use toasty_core::schema::app::{FieldTy, Model, ModelId, Schema};
use toasty_core::stmt::{Expr, Path};

use super::condition::{Condition, check, compares};
use super::grants::{Granted, TableGrant};
use crate::api::{Error, Grant, Json};
use crate::engine::async_graphql::Value as Gql;
use crate::engine::meta::{ColumnMeta, Meta, RelationMeta};
use crate::engine::sql_bridge::unescaped;
use crate::engine::where_input::column_filter;
use crate::engine::{JointGrants, filter};

/// The tables of a small API by their names in the database. Comments don't count
/// here: whoever renames a column would give away another one with it.
pub(super) struct Rights {
    meta: Arc<Meta>,

    /// Those that clients can read.
    readable: BTreeMap<String, ModelId>,

    /// All of them. The other models are the app's own.
    tables: HashMap<ModelId, String>,

    /// Of every model, its columns.
    columns: HashMap<ModelId, HashMap<String, usize>>,

    /// What the log has of columns that grants name and no table has.
    told: Mutex<HashSet<String>>,
}

/// What a name in a condition means.
enum Named<'m> {
    Column(&'m ColumnMeta),
    Relation(&'m RelationMeta),
}

impl Rights {
    /// `tables` are all of the API, `is_readable` says of which clients may read.
    pub fn new(
        meta: Arc<Meta>,
        schema: &Schema,
        tables: HashMap<ModelId, String>,
        is_readable: impl Fn(&String) -> bool,
    ) -> Self {
        let readable = tables.iter().filter(|(_, table)| is_readable(table));
        Self {
            meta,
            readable: readable.map(|(model, table)| (table.clone(), *model)).collect(),
            columns: schema.models().map(|model| (model.id(), columns(model))).collect(),
            tables,
            told: Mutex::default(),
        }
    }

    /// The names of the tables in the database.
    pub fn tables(&self) -> Vec<String> {
        self.readable.keys().cloned().collect()
    }

    pub fn models(&self) -> impl Iterator<Item = ModelId> {
        self.readable.values().copied()
    }

    /// What is wrong with a grant only fails reads of its table. That is for the
    /// app to know: it may tell of columns that the caller can't see.
    pub fn of(&self, granted: &Granted) -> JointGrants {
        let known = granted.iter().filter_map(|(table, grants)| Some((table, self.readable.get(table)?, grants)));
        known
            .map(|(table, model, grants)| {
                let grants = grants.iter().filter_map(|grant| self.grant(*model, grant).transpose()).collect();
                let grants: Result<Vec<Grant>, Error> = grants;
                let named = |e: Error| Error::internal(format!("a rule of \"{table}\" {}", e.message()));
                (*model, grants.map_err(named))
            })
            .collect()
    }

    /// What is wrong with a grant that someone is about to store.
    pub fn problem(&self, grant: &TableGrant) -> Option<Error> {
        let model = *self.readable.get(&grant.table)?;
        let lacking = grant.columns.iter().flatten().find(|name| self.column(model, name).is_none());
        lacking.map(|name| self.unknown(model, name)).or_else(|| self.grant(model, grant).err())
    }

    /// `None` when the table has none of its columns any more. Without a deleted one
    /// it only grants less, but a condition that loses a part would grant more.
    fn grant(&self, model: ModelId, grant: &TableGrant) -> Result<Option<Grant>, Error> {
        let condition = |condition: &Condition| {
            check(condition.json())?;
            self.conditions(model, condition.json())
        };

        let conditions = grant.conditions.iter().map(condition).collect::<Result<Vec<_>, _>>()?;
        let granted = if conditions.is_empty() { Grant::all() } else { Grant::filter(filter::and(conditions)) };

        let Some(names) = &grant.columns else { return Ok(Some(granted)) };
        let column = |name: &String| {
            let column = self.column(model, name);
            if column.is_none() {
                self.tell(&self.unknown(model, name));
            }

            column.map(|column| column.name.clone())
        };

        let columns: Vec<_> = names.iter().filter_map(column).collect();
        Ok((!columns.is_empty()).then(|| Grant { columns: Some(columns), ..granted }))
    }

    /// Once, as the rule is asked at every request.
    fn tell(&self, problem: &Error) {
        if self.told.lock().unwrap().insert(problem.message().to_owned()) {
            tracing::warn!("runtime schema: a grant {}", problem.message());
        }
    }

    /// A column by its name in the database.
    fn column(&self, model: ModelId, name: &str) -> Option<&ColumnMeta> {
        self.meta.model(model).column_by_index(*self.columns.get(&model)?.get(name)?)
    }

    /// What a condition is about: a column, the row that it leads to, or the rows of
    /// another table that lead here, by the name of that table.
    fn named(&self, model: ModelId, name: &str, value: &Json) -> Result<Named<'_>, Error> {
        let m = self.meta.model(model);
        let mut column = self.column(model, name);
        let mut relations: Vec<&RelationMeta> =
            m.relations.iter().filter(|r| r.many && self.is_table(r, name)).collect();
        if !self.tables.contains_key(&model) {
            // the names in the code of the app stay what they are
            column = column.or_else(|| m.column(name));
            relations.extend(m.relation(name).filter(|relation| !self.tables.contains_key(&relation.target)));
        } else if let Some(column) = column.filter(|_| !compares(value)) {
            let leads =
                |relation: &&RelationMeta| !relation.many && relation.source_fields.first() == Some(&column.index);
            relations.extend(m.relations.iter().filter(leads));
            return one(relations, name).map(Named::Relation);
        }

        match (column, &relations[..]) {
            (Some(column), []) => Ok(Named::Column(column)),
            (None, []) => Err(self.unknown(model, name)),
            (None, _) => one(relations, name).map(Named::Relation),
            (Some(_), _) => Err(ambiguous(name)),
        }
    }

    /// Whether a relation leads to the table with this name.
    fn is_table(&self, relation: &RelationMeta, name: &str) -> bool {
        self.tables.get(&relation.target).is_some_and(|table| table == name)
    }

    fn unknown(&self, model: ModelId, name: &str) -> Error {
        let table = self.tables.get(&model).unwrap_or(&self.meta.model(model).name);
        Error::new(format!("names \"{name}\", which `{table}` does not have in the database"))
    }

    /// What [`check`] has let through.
    fn conditions(&self, model: ModelId, conditions: &Json) -> Result<Expr, Error> {
        let all = conditions.as_object().into_iter().flatten().map(|(name, value)| match name.as_str() {
            "AND" => self.each(model, value).map(filter::and),
            "OR" => self.each(model, value).map(filter::or),
            "NOT" => self.conditions(model, value).map(filter::not),
            name => self.condition(model, name, value),
        });

        Ok(filter::and(all.collect::<Result<_, _>>()?))
    }

    fn each(&self, model: ModelId, conditions: &Json) -> Result<Vec<Expr>, Error> {
        conditions.as_array().into_iter().flatten().map(|one| self.conditions(model, one)).collect()
    }

    fn condition(&self, model: ModelId, name: &str, value: &Json) -> Result<Expr, Error> {
        match self.named(model, name, value)? {
            Named::Column(column) => {
                let value = Gql::from_json(value.clone()).map_err(|e| Error::new(e.to_string()))?;
                let condition = column_filter(&self.meta, &column.path(model), column, &value);
                let condition =
                    condition.map_err(|e| Error::new(format!("is wrong about \"{name}\": {}", e.message())))?;
                condition.ok_or_else(|| Error::new(format!("says nothing about \"{name}\"")))
            }
            Named::Relation(relation) if relation.junction.is_some() => {
                Err(Error::new(format!("follows \"{name}\" through a table between the two, which it can't")))
            }
            // the rows there need no right of their own: the app decides by them
            Named::Relation(relation) => {
                let rows = filter::and(vec![relation.rows(), self.conditions(relation.target, value)?]);
                Ok(filter::any(Path::field(model, relation.index), relation.target, rows))
            }
        }
    }
}

/// The only one of these `relations`, as another one could grant too much.
fn one<'m>(relations: Vec<&'m RelationMeta>, name: &str) -> Result<&'m RelationMeta, Error> {
    match relations[..] {
        [relation] => Ok(relation),
        [] => Err(Error::new(format!("asks for a row behind \"{name}\", which leads to none"))),
        _ => Err(ambiguous(name)),
    }
}

fn ambiguous(name: &str) -> Error {
    Error::new(format!("names \"{name}\", which can mean several things"))
}

fn columns(model: &Model) -> HashMap<String, usize> {
    let fields = model.as_root().into_iter().flat_map(|root| &root.fields);
    let columns = fields.filter(|field| matches!(field.ty, FieldTy::Primitive(_)));
    let named = columns.filter_map(|field| {
        let stored = field.name.storage.as_deref().map(|name| unescaped(name).into_owned());
        Some((stored.or_else(|| field.name.app.clone())?, field.id.index))
    });

    named.collect()
}
