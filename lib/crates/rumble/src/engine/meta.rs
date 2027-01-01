//! What rumble needs to know about each model, read once from the Toasty
//! app schema. Works the same for `#[derive(Model)]` structs and for models
//! a host makes at runtime (see [`ModelHints`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use toasty_core::schema::app::{BelongsTo, Field, FieldId, FieldTy, Has, ModelId, ModelRoot, Schema};
use toasty_core::stmt::Expr;

mod column;
mod embedded;
mod kind;

pub use column::ColumnMeta;
pub use embedded::{EmbeddedMeta, EmbeddedShape, VariantMeta};
pub use kind::{EnumMeta, ScalarKind};

use crate::engine::Error;
use crate::engine::graphql::camel_case;
use crate::engine::types::ScalarType;
use embedded::Reader;

/// The table between the two of a relation, e.g. the likes that lead from a
/// user to posts.
#[derive(Debug, Clone)]
pub struct Junction {
    pub model: ModelId,

    /// Its fields that hold the values of the relation's `source_fields`.
    pub source_fields: Vec<usize>,

    /// Its fields that hold the values of the relation's `target_fields`.
    pub target_fields: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct RelationMeta {
    /// Index of the field in the Toasty model.
    pub index: usize,

    pub name: String,
    pub target: ModelId,
    pub many: bool,

    /// Whether the one related row may be missing.
    pub nullable: bool,

    /// Fields on this model whose values identify the related rows.
    pub source_fields: Vec<usize>,

    /// The matching fields on the target model.
    pub target_fields: Vec<usize>,

    /// Where the pairs of source and target fields are; they equal each other
    /// without. Only rows of it that the caller may read connect the two.
    pub junction: Option<Junction>,

    /// Which of those rows count as related, e.g. only published posts.
    pub filter: Option<Expr>,
}

impl RelationMeta {
    /// How many tables it adds to a query.
    pub fn tables(&self) -> usize {
        1 + usize::from(self.junction.is_some())
    }

    /// A relation whose keys are on `model`.
    fn belongs_to(model: &ModelRoot, field: &Field, relation: &BelongsTo, name: String) -> Self {
        let keys = &relation.foreign_key.fields;

        Self {
            index: field.id.index,
            name,
            target: relation.target,
            many: false,
            nullable: field.nullable || keys.iter().any(|key| model.fields[key.source.index].nullable),
            source_fields: keys.iter().map(|key| key.source.index).collect(),
            target_fields: keys.iter().map(|key| key.target.index).collect(),
            junction: None,
            filter: None,
        }
    }

    /// A relation whose keys are those of the belongs-to on the other side.
    fn has(schema: &Schema, field: &Field, relation: &Has, reader: &Reader<'_>) -> Result<Self, Error> {
        let name = reader.name(field);
        let pair = &schema.model(relation.target).fields()[relation.pair_id.index];
        let FieldTy::BelongsTo(pair) = &pair.ty else {
            return Err(Error::new(format!("the pair of `{name}` is not a belongs-to relation")));
        };

        let keys = &pair.foreign_key.fields;

        Ok(Self {
            index: field.id.index,
            name,
            target: relation.target,
            many: relation.is_many(),
            nullable: !relation.is_many() && !reader.is_required(field),
            source_fields: keys.iter().map(|key| key.target.index).collect(),
            target_fields: keys.iter().map(|key| key.source.index).collect(),
            junction: None,
            filter: None,
        })
    }

    /// [`RelationMeta::filter`], matching every row without one.
    pub fn rows(&self) -> Expr {
        self.filter.clone().unwrap_or_else(crate::engine::filter::always)
    }
}

#[derive(Debug, Clone)]
pub struct ModelMeta {
    pub id: ModelId,

    /// The name the host addresses the model by, e.g. `users`.
    pub name: String,

    pub columns: Vec<ColumnMeta>,
    pub relations: Vec<RelationMeta>,

    /// Field indices of the primary key.
    pub primary_key: Vec<usize>,

    /// Number of Toasty fields, relations included.
    pub field_count: usize,
}

impl ModelMeta {
    pub fn column(&self, name: &str) -> Option<&ColumnMeta> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn column_by_index(&self, index: usize) -> Option<&ColumnMeta> {
        self.columns.iter().find(|c| c.index == index)
    }

    /// [`column_by_index`](Self::column_by_index), an error for a relation.
    pub(crate) fn column_at(&self, index: usize) -> Result<&ColumnMeta, Error> {
        self.column_by_index(index)
            .ok_or_else(|| Error::new(format!("field {index} of `{}` is not a column", self.name)))
    }

    /// The columns of the primary key.
    pub fn key_columns(&self) -> impl Iterator<Item = &ColumnMeta> {
        self.primary_key.iter().filter_map(|index| self.column_by_index(*index))
    }

    pub fn relation(&self, name: &str) -> Option<&RelationMeta> {
        self.relations.iter().find(|r| r.name == name)
    }

    pub(crate) fn relation_by_index(&self, index: usize) -> Option<&RelationMeta> {
        self.relations.iter().find(|r| r.index == index)
    }
}

/// All models, addressable by name and id.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    models: Vec<ModelMeta>,

    /// Where each model is in `models`: embedded types have ids, too.
    positions: HashMap<ModelId, usize>,

    by_name: HashMap<String, ModelId>,
    pub enums: Vec<EnumMeta>,
    pub embedded: Vec<EmbeddedMeta>,
}

/// What the Toasty schema does not say about the models.
#[derive(Debug, Clone, Default)]
pub struct ModelHints {
    /// The name each model is addressed by, e.g. `blogPosts`; the model's name
    /// in camel case without.
    pub names: HashMap<ModelId, String>,

    /// The kinds of fields where the Toasty type says another one.
    pub kinds: HashMap<FieldId, ScalarKind>,

    /// The host's scalars of fields, see [`ColumnMeta::scalar`]. That of the
    /// field in a newtype is for all columns of the newtype.
    pub scalars: HashMap<FieldId, Arc<ScalarType>>,

    /// Columns of times that end at the millisecond or before; others hold
    /// microseconds unless their Toasty type says how much.
    pub milliseconds: HashSet<FieldId>,

    /// Relations of one row that the host says is always there.
    pub required: HashSet<FieldId>,

    /// The tables that relations lead through.
    pub junctions: HashMap<FieldId, Junction>,

    /// The models whose fields keep their names, as the host chose them. Those
    /// of others are names of Rust fields, and become camel case.
    pub host_named: HashSet<ModelId>,

    /// Single fields of others that keep theirs as well: relations to tables made
    /// at runtime.
    pub kept_names: HashSet<FieldId>,

    /// The columns that lead to other tables, of models whose relations don't tell:
    /// those tables may be missing here.
    pub leading: HashMap<ModelId, Vec<usize>>,

    /// The enums that `kinds` refers to.
    pub enums: Vec<EnumMeta>,
}

impl ModelHints {
    /// Adds what is known about other models.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn join(&mut self, other: Self) {
        self.names.extend(other.names);
        self.kinds.extend(other.kinds);
        self.scalars.extend(other.scalars);
        self.milliseconds.extend(other.milliseconds);
        self.required.extend(other.required);
        self.junctions.extend(other.junctions);
        self.host_named.extend(other.host_named);
        self.kept_names.extend(other.kept_names);
        self.leading.extend(other.leading);

        // `kinds` has the places of its own enums only
        debug_assert!(self.enums.is_empty() || other.enums.is_empty());
        self.enums.extend(other.enums);
    }
}

impl ModelMeta {
    fn read(schema: &Schema, root: &ModelRoot, name: String, reader: &mut Reader<'_>) -> Result<Self, Error> {
        let mut columns = Vec::new();
        let mut relations = Vec::new();
        for field in &root.fields {
            match &field.ty {
                FieldTy::BelongsTo(relation) => {
                    relations.push(RelationMeta::belongs_to(root, field, relation, reader.name(field)));
                }
                FieldTy::Has(relation) => {
                    relations.push(RelationMeta::has(schema, field, relation, reader)?);
                }
                _ => columns.extend(reader.column(field)?),
            }
        }

        for relation in &mut relations {
            relation.junction = reader.junction(root.id.field(relation.index));
        }

        mark_keys(&mut columns, &reader.leading(root.id, &relations));

        Ok(Self {
            id: root.id,
            name,
            columns,
            relations,
            primary_key: root.primary_key_fields().map(|f| f.id.index).collect(),
            field_count: root.fields.len(),
        })
    }
}

impl Meta {
    /// Reads the models of `schema`.
    pub fn from_schema(schema: &Schema, hints: &ModelHints) -> Result<Self, Error> {
        let mut reader = Reader::new(schema, hints);
        let mut models = Vec::new();
        for root in schema.models().filter_map(|model| model.as_root()) {
            let name = hints.names.get(&root.id).cloned().unwrap_or_else(|| camel_case(&root.name.snake_case()));
            models.push(ModelMeta::read(schema, root, name, &mut reader)?);
        }

        models.sort_by_key(|m| m.id.0);

        let positions = models.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
        let by_name = models.iter().map(|m| (m.name.clone(), m.id)).collect();
        let Reader { enums, embedded, .. } = reader;
        Ok(Self { models, positions, by_name, enums, embedded })
    }

    /// The GraphQL type name of a scalar kind.
    pub fn type_name(&self, kind: ScalarKind) -> &str {
        match kind {
            ScalarKind::String => "String",
            ScalarKind::Int => "Int",
            ScalarKind::BigInt => "BigInt",
            ScalarKind::Float => "Float",
            ScalarKind::Decimal => "Decimal",
            ScalarKind::Boolean => "Boolean",
            ScalarKind::Json => "JSON",
            ScalarKind::DateTime => "DateTime",
            ScalarKind::Date => "Date",
            ScalarKind::Enum(i) => &self.enums[i].name,
            ScalarKind::Embedded(i) => &self.embedded[i].name,
            ScalarKind::Id => "ID",
        }
    }

    pub fn model(&self, id: ModelId) -> &ModelMeta {
        &self.models[self.positions[&id]]
    }

    pub fn by_name(&self, name: &str) -> Result<&ModelMeta, Error> {
        self.by_name.get(name).map(|id| self.model(*id)).ok_or_else(|| Error::new(format!("unknown model `{name}`")))
    }

    /// Limits a relation to the related rows `filter` matches.
    pub(crate) fn filter_relation(&mut self, model: ModelId, name: &str, filter: Expr) -> Result<(), Error> {
        let m = &mut self.models[self.positions[&model]];
        let relation = m
            .relations
            .iter_mut()
            .find(|r| r.name == name)
            .ok_or_else(|| Error::new(format!("unknown relation `{name}` on `{}`", m.name)))?;

        // the row a key points at may not match
        relation.nullable = !relation.many;
        relation.filter = Some(filter);
        Ok(())
    }

    pub fn models(&self) -> impl Iterator<Item = &ModelMeta> {
        self.models.iter()
    }

    /// The GraphQL names of the embedded types.
    pub(crate) fn embedded_names(&self) -> impl Iterator<Item = &str> {
        let objects = self.embedded.iter().flat_map(|e| e.type_names());
        let enums = self.enums.iter().filter(|e| !e.stored.is_empty()).map(|e| e.name.as_str());
        objects.chain(enums)
    }

    /// Splits the fields a path leads through from `model` on: the relations
    /// it follows, and the column after them with its way into that column.
    pub(crate) fn split_path<'s>(&self, model: ModelId, steps: &'s [usize]) -> (Vec<&RelationMeta>, &'s [usize]) {
        let mut model = model;
        let mut relations = Vec::new();
        for step in steps {
            let Some(relation) = self.model(model).relation_by_index(*step) else { break };
            model = relation.target;
            relations.push(relation);
        }

        let column = &steps[relations.len()..];
        (relations, column)
    }
}

/// The kinds a key shows as `ID`.
const KEYS: [ScalarKind; 5] =
    [ScalarKind::String, ScalarKind::Int, ScalarKind::BigInt, ScalarKind::Float, ScalarKind::Decimal];

/// Primary and foreign keys of plain string or number type become `ID`,
/// whatever scalar they have.
fn mark_keys(columns: &mut [ColumnMeta], foreign: &[usize]) {
    for c in columns {
        let key = c.primary_key || foreign.contains(&c.index);
        if key && !c.list && KEYS.contains(&c.kind) {
            c.kind = ScalarKind::Id;
            c.scalar = None;
        }
    }
}
