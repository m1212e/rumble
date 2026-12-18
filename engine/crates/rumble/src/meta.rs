//! What rumble needs to know about each model, read once from the Toasty
//! app schema. Works the same for `#[derive(Model)]` structs and for models
//! described at runtime by a [`Catalog`](crate::Catalog).

use std::collections::HashMap;

use toasty_core::schema::app::{FieldTy, ModelId, Schema};
use toasty_core::stmt::Type;

use crate::Error;

/// The scalar kinds rumble maps to GraphQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScalarKind {
    String,
    Int,
    /// 64 bit integers, the `BigInt` scalar.
    BigInt,
    Float,
    Boolean,
    Json,
    /// A point in time, ISO 8601 text.
    DateTime,
    /// A calendar date, `YYYY-MM-DD`.
    Date,
    /// One of [`Meta::enums`], by index.
    Enum(usize),
    /// A primary or foreign key: `ID`, sent as a string whatever the
    /// column's type.
    Id,
}

impl ScalarKind {
    pub(crate) fn from_type(ty: &Type) -> Self {
        match ty {
            Type::List(inner) => Self::from_type(inner),
            Type::String | Type::Uuid => ScalarKind::String,
            Type::I8 | Type::I16 | Type::I32 | Type::U8 | Type::U16 | Type::U32 => ScalarKind::Int,
            Type::I64 | Type::U64 => ScalarKind::BigInt,
            Type::F32 | Type::F64 => ScalarKind::Float,
            Type::Bool => ScalarKind::Boolean,
            // behind Toasty features (jiff, rust_decimal, bigdecimal)
            other => match format!("{other:?}").as_str() {
                "Timestamp" | "Zoned" | "DateTime" => ScalarKind::DateTime,
                "Date" => ScalarKind::Date,
                "Time" => ScalarKind::String,
                "Decimal" | "BigDecimal" => ScalarKind::Float,
                _ => ScalarKind::Json,
            },
        }
    }

    /// Kinds with a fixed GraphQL scalar, in registration order.
    pub(crate) const BUILT_IN: [ScalarKind; 8] = [
        ScalarKind::String,
        ScalarKind::Int,
        ScalarKind::BigInt,
        ScalarKind::Float,
        ScalarKind::Boolean,
        ScalarKind::Json,
        ScalarKind::DateTime,
        ScalarKind::Date,
    ];

    /// Supports `gt`, `lt` and friends.
    pub(crate) fn ordered(self) -> bool {
        !matches!(self, ScalarKind::Boolean | ScalarKind::Json | ScalarKind::Enum(_) | ScalarKind::Id)
    }
}

/// A database enum, exposed as a GraphQL enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumMeta {
    /// The GraphQL type name, e.g. `MoodEnum`.
    pub name: String,
    pub values: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ColumnMeta {
    /// Index of the field in the Toasty model.
    pub index: usize,
    pub name: String,
    pub ty: Type,
    pub kind: ScalarKind,
    /// Holds an array of `kind`.
    pub list: bool,
    /// Plain text that fuzzy search can look at.
    pub text: bool,
    pub nullable: bool,
    pub primary_key: bool,
}

impl ColumnMeta {
    /// The value as JSON: JSON documents parsed, everything else as is.
    pub fn to_json(&self, value: &toasty_core::stmt::Value) -> serde_json::Value {
        crate::value::to_json_as(value, self.kind)
    }

    /// A JSON value as a value of this column.
    pub fn from_json(&self, json: &serde_json::Value) -> Result<toasty_core::stmt::Value, Error> {
        crate::value::from_json_as(&self.ty, self.kind, json)
    }
}

#[derive(Debug, Clone)]
pub struct RelationMeta {
    pub index: usize,
    pub name: String,
    pub target: ModelId,
    pub many: bool,
    pub nullable: bool,
    /// Fields on this model whose values identify the related rows.
    pub source_fields: Vec<usize>,
    /// The matching fields on the target model.
    pub target_fields: Vec<usize>,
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

    pub fn relation(&self, name: &str) -> Option<&RelationMeta> {
        self.relations.iter().find(|r| r.name == name)
    }
}

/// All models, addressable by name and id.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    models: Vec<ModelMeta>,
    by_name: HashMap<String, ModelId>,
    pub enums: Vec<EnumMeta>,
}

/// What the Toasty schema does not say about a column, from a catalog.
#[derive(Debug, Clone, Default)]
pub struct ColumnHints {
    /// Kind per (model, field index), when it differs from the Toasty type.
    pub kinds: HashMap<(ModelId, usize), ScalarKind>,
    pub enums: Vec<EnumMeta>,
}

impl Meta {
    /// Reads the models of `schema`. `names` overrides the name a model is
    /// addressed by (the TS host keeps its table keys, e.g. `blogPosts`);
    /// otherwise it is the snake case model name.
    pub fn from_schema(
        schema: &Schema,
        names: &HashMap<ModelId, String>,
        hints: &ColumnHints,
    ) -> Result<Self, Error> {
        let mut models = Vec::new();
        let mut by_name = HashMap::new();
        for model in schema.models() {
            let Some(root) = model.as_root() else { continue };
            let id = model.id();
            let name = names
                .get(&id)
                .cloned()
                .unwrap_or_else(|| model.name().snake_case());
            let fields = model.fields();
            let mut columns = Vec::new();
            let mut relations = Vec::new();
            for (index, field) in fields.iter().enumerate() {
                let fname = field
                    .name
                    .app
                    .clone()
                    .unwrap_or_else(|| format!("field{index}"));
                match &field.ty {
                    FieldTy::Primitive(p) => {
                        let hinted = hints.kinds.get(&(id, index)).copied();
                        let kind = hinted.unwrap_or_else(|| ScalarKind::from_type(&p.ty));
                        columns.push(ColumnMeta {
                            index,
                            name: fname,
                            kind,
                            list: matches!(p.ty, Type::List(_)),
                            text: p.ty == Type::String && kind == ScalarKind::String && p.storage_ty.is_none(),
                            ty: p.ty.clone(),
                            nullable: field.nullable,
                            primary_key: field.primary_key,
                        })
                    }
                    FieldTy::BelongsTo(bt) => {
                        let nullable = field.nullable
                            || bt
                                .foreign_key
                                .fields
                                .iter()
                                .any(|f| fields[f.source.index].nullable);
                        relations.push(RelationMeta {
                            index,
                            name: fname,
                            target: bt.target,
                            many: false,
                            nullable,
                            source_fields: bt
                                .foreign_key
                                .fields
                                .iter()
                                .map(|f| f.source.index)
                                .collect(),
                            target_fields: bt
                                .foreign_key
                                .fields
                                .iter()
                                .map(|f| f.target.index)
                                .collect(),
                        })
                    }
                    FieldTy::Has(has) => {
                        let pair = schema.model(has.target).fields()[has.pair_id.index].clone();
                        let FieldTy::BelongsTo(bt) = &pair.ty else {
                            return Err(Error::new(format!(
                                "the pair of `{fname}` is not a belongs-to relation"
                            )));
                        };
                        let many = has.is_many();
                        relations.push(RelationMeta {
                            index,
                            name: fname,
                            target: has.target,
                            many,
                            nullable: !many,
                            source_fields: bt
                                .foreign_key
                                .fields
                                .iter()
                                .map(|f| f.target.index)
                                .collect(),
                            target_fields: bt
                                .foreign_key
                                .fields
                                .iter()
                                .map(|f| f.source.index)
                                .collect(),
                        })
                    }
                    #[allow(unreachable_patterns)]
                    _ => {}
                }
            }
            let primary_key = root
                .primary_key_fields()
                .map(|f| f.id.index)
                .collect::<Vec<_>>();
            by_name.insert(name.clone(), id);
            mark_keys(&mut columns, &relations);
            models.push(ModelMeta {
                id,
                name,
                columns,
                relations,
                primary_key,
                field_count: fields.len(),
            });
        }
        models.sort_by_key(|m| m.id.0);
        if models.iter().enumerate().any(|(i, m)| m.id.0 != i) {
            return Err(Error::new("embedded models are not supported yet"));
        }
        Ok(Self {
            models,
            by_name,
            enums: hints.enums.clone(),
        })
    }

    /// The GraphQL type name of a scalar kind.
    pub fn type_name(&self, kind: ScalarKind) -> &str {
        match kind {
            ScalarKind::String => "String",
            ScalarKind::Int => "Int",
            ScalarKind::BigInt => "BigInt",
            ScalarKind::Float => "Float",
            ScalarKind::Boolean => "Boolean",
            ScalarKind::Json => "JSON",
            ScalarKind::DateTime => "DateTime",
            ScalarKind::Date => "Date",
            ScalarKind::Enum(i) => &self.enums[i].name,
            ScalarKind::Id => "ID",
        }
    }

    pub fn model(&self, id: ModelId) -> &ModelMeta {
        &self.models[id.0]
    }

    pub fn by_name(&self, name: &str) -> Result<&ModelMeta, Error> {
        self.by_name
            .get(name)
            .map(|id| self.model(*id))
            .ok_or_else(|| Error::new(format!("unknown model `{name}`")))
    }

    pub fn models(&self) -> impl Iterator<Item = &ModelMeta> {
        self.models.iter()
    }
}

/// Primary and foreign keys of plain string or integer type become `ID`.
fn mark_keys(columns: &mut [ColumnMeta], relations: &[RelationMeta]) {
    let foreign: Vec<usize> = relations
        .iter()
        .flat_map(|r| r.source_fields.iter().copied())
        .collect();
    for c in columns {
        let key = c.primary_key || foreign.contains(&c.index);
        if key && !c.list && matches!(c.kind, ScalarKind::String | ScalarKind::Int | ScalarKind::BigInt) {
            c.kind = ScalarKind::Id;
        }
    }
}
