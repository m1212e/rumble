//! What rumble needs to know about each model, read once from the Toasty
//! app schema. Works the same for `#[derive(Model)]` structs and for models
//! described at runtime by a [`Catalog`](crate::Catalog).

use std::collections::HashMap;

use toasty_core::schema::app::{FieldTy, ModelId, ModelRoot, Schema};
use toasty_core::stmt::{Expr, Type};

use crate::Error;
use crate::graphql::camel_case;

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
    /// The type of the column, or of its items when it holds a list.
    pub fn item_type(&self) -> &Type {
        match &self.ty {
            Type::List(item) => item,
            ty => ty,
        }
    }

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

    /// Which of those rows count as related, e.g. only published posts.
    pub filter: Option<Expr>,
}

impl RelationMeta {
    /// [`RelationMeta::filter`], matching every row without one.
    pub(crate) fn rows(&self) -> Expr {
        self.filter.clone().unwrap_or_else(crate::filter::always)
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
    by_name: HashMap<String, ModelId>,
    pub enums: Vec<EnumMeta>,
}

/// What the Toasty schema does not say about a column, from a catalog.
#[derive(Debug, Clone, Default)]
pub struct ColumnHints {
    /// Kind per (model, field index), when it differs from the Toasty type.
    pub kinds: HashMap<(ModelId, usize), ScalarKind>,

    /// Whether fields keep their names, as the host chose them. Otherwise
    /// they are names of Rust fields, and become camel case.
    pub host_names: bool,

    pub enums: Vec<EnumMeta>,
}

impl ModelMeta {
    fn read(schema: &Schema, root: &ModelRoot, name: String, hints: &ColumnHints) -> Result<Self, Error> {
        let id = root.id;
        let fields = &root.fields;
        let mut columns = Vec::new();
        let mut relations = Vec::new();
        for (index, field) in fields.iter().enumerate() {
            let name = field.name.app.clone().unwrap_or_else(|| format!("field{index}"));
            let name = if hints.host_names { name } else { camel_case(&name) };
            match &field.ty {
                FieldTy::Primitive(p) => {
                    let kind = hints.kinds.get(&(id, index)).copied().unwrap_or_else(|| ScalarKind::from_type(&p.ty));

                    columns.push(ColumnMeta {
                        index,
                        name,
                        kind,
                        list: matches!(p.ty, Type::List(_)),
                        text: p.ty == Type::String && kind == ScalarKind::String && p.storage_ty.is_none(),
                        ty: p.ty.clone(),
                        nullable: field.nullable,
                        primary_key: field.primary_key,
                    })
                }
                FieldTy::BelongsTo(bt) => {
                    let keys = &bt.foreign_key.fields;

                    relations.push(RelationMeta {
                        index,
                        name,
                        target: bt.target,
                        many: false,
                        nullable: field.nullable || keys.iter().any(|f| fields[f.source.index].nullable),
                        source_fields: keys.iter().map(|f| f.source.index).collect(),
                        target_fields: keys.iter().map(|f| f.target.index).collect(),
                        filter: None,
                    })
                }
                FieldTy::Has(has) => {
                    // the keys are those of the belongs-to on the other side
                    let pair = &schema.model(has.target).fields()[has.pair_id.index];
                    let FieldTy::BelongsTo(bt) = &pair.ty else {
                        return Err(Error::new(format!("the pair of `{name}` is not a belongs-to relation")));
                    };

                    let keys = &bt.foreign_key.fields;

                    relations.push(RelationMeta {
                        index,
                        name,
                        target: has.target,
                        many: has.is_many(),
                        nullable: !has.is_many(),
                        source_fields: keys.iter().map(|f| f.target.index).collect(),
                        target_fields: keys.iter().map(|f| f.source.index).collect(),
                        filter: None,
                    })
                }
                #[allow(unreachable_patterns)]
                _ => {}
            }
        }

        mark_keys(&mut columns, &relations);

        Ok(Self {
            id,
            name,
            columns,
            relations,
            primary_key: root.primary_key_fields().map(|f| f.id.index).collect(),
            field_count: fields.len(),
        })
    }
}

impl Meta {
    /// Reads the models of `schema`. `names` overrides the name a model is
    /// addressed by (a host may keep its own, e.g. `blogPosts`);
    /// otherwise it is the model's name in camel case.
    pub fn from_schema(schema: &Schema, names: &HashMap<ModelId, String>, hints: &ColumnHints) -> Result<Self, Error> {
        let mut models = Vec::new();
        for model in schema.models() {
            let Some(root) = model.as_root() else { continue };
            let name = names.get(&model.id()).cloned().unwrap_or_else(|| camel_case(&model.name().snake_case()));
            models.push(ModelMeta::read(schema, root, name, hints)?);
        }

        models.sort_by_key(|m| m.id.0);

        if models.iter().enumerate().any(|(i, m)| m.id.0 != i) {
            return Err(Error::new("embedded models are not supported yet"));
        }

        let by_name = models.iter().map(|m| (m.name.clone(), m.id)).collect();
        Ok(Self { models, by_name, enums: hints.enums.clone() })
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
        self.by_name.get(name).map(|id| self.model(*id)).ok_or_else(|| Error::new(format!("unknown model `{name}`")))
    }

    /// Limits a relation to the related rows `filter` matches.
    pub(crate) fn filter_relation(&mut self, model: ModelId, name: &str, filter: Expr) -> Result<(), Error> {
        let m = &mut self.models[model.0];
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
}

/// Primary and foreign keys of plain string or integer type become `ID`.
fn mark_keys(columns: &mut [ColumnMeta], relations: &[RelationMeta]) {
    let foreign: Vec<usize> = relations.iter().flat_map(|r| r.source_fields.iter().copied()).collect();
    for c in columns {
        let key = c.primary_key || foreign.contains(&c.index);
        if key && !c.list && matches!(c.kind, ScalarKind::String | ScalarKind::Int | ScalarKind::BigInt) {
            c.kind = ScalarKind::Id;
        }
    }
}
