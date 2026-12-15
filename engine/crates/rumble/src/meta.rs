//! What rumble needs to know about each model, read once from the Toasty
//! app schema. Works the same for `#[derive(Model)]` structs and for models
//! described at runtime by a [`Catalog`](crate::Catalog).

use std::collections::HashMap;

use toasty_core::schema::app::{FieldTy, ModelId, Schema};
use toasty_core::stmt::Type;

use crate::Error;

/// The scalar kinds rumble maps to GraphQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarKind {
    String,
    Int,
    BigInt,
    Float,
    Boolean,
    Json,
    DateTime,
}

impl ScalarKind {
    pub(crate) fn from_type(ty: &Type) -> Self {
        match ty {
            Type::String | Type::Uuid => ScalarKind::String,
            Type::I8 | Type::I16 | Type::I32 | Type::U8 | Type::U16 | Type::U32 => ScalarKind::Int,
            Type::I64 | Type::U64 => ScalarKind::BigInt,
            Type::F32 | Type::F64 => ScalarKind::Float,
            Type::Bool => ScalarKind::Boolean,
            #[allow(unreachable_patterns)]
            _ if format!("{ty:?}").contains("Timestamp") => ScalarKind::DateTime,
            _ => ScalarKind::Json,
        }
    }

    pub(crate) fn graphql_name(self) -> &'static str {
        match self {
            ScalarKind::String => "String",
            ScalarKind::Int => "Int",
            // GraphQL Int is 32 bit; 64 bit columns are exposed as Int as
            // long as the values fit, matching the TS package.
            ScalarKind::BigInt => "Int",
            ScalarKind::Float => "Float",
            ScalarKind::Boolean => "Boolean",
            ScalarKind::Json => "JSON",
            ScalarKind::DateTime => "DateTime",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ColumnMeta {
    /// Index of the field in the Toasty model.
    pub index: usize,
    pub name: String,
    pub ty: Type,
    pub kind: ScalarKind,
    pub nullable: bool,
    pub primary_key: bool,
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
}

impl Meta {
    /// Reads the models of `schema`. `names` overrides the name a model is
    /// addressed by (the TS host keeps its table keys, e.g. `blogPosts`);
    /// otherwise it is the snake case model name.
    pub fn from_schema(schema: &Schema, names: &HashMap<ModelId, String>) -> Result<Self, Error> {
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
                    FieldTy::Primitive(p) => columns.push(ColumnMeta {
                        index,
                        name: fname,
                        kind: ScalarKind::from_type(&p.ty),
                        ty: p.ty.clone(),
                        nullable: field.nullable,
                        primary_key: field.primary_key,
                    }),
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
        Ok(Self { models, by_name })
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
