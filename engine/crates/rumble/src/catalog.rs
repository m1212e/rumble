//! A runtime description of the database models.
//!
//! Rust users get their models from `#[derive(toasty::Model)]`; hosts without
//! Rust structs (the TypeScript package) describe them with a [`Catalog`],
//! which is turned into the same Toasty app schema at startup.

use std::collections::HashMap;

use serde::Deserialize;
use toasty_core::schema::Name;
use toasty_core::schema::app::{
    AutoStrategy, BelongsTo, Cardinality, Field, FieldId, FieldName, FieldPrimitive, FieldTy,
    ForeignKey, ForeignKeyField, Has, Index, IndexField, IndexId, Model, ModelId, ModelRoot,
    ModelSet, PrimaryKey,
};
use toasty_core::schema::db::{IndexOp, IndexScope};
use toasty_core::stmt;

use crate::Error;

#[derive(Debug, Clone, Deserialize)]
pub struct Catalog {
    pub models: Vec<CatalogModel>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogModel {
    /// Name used to address the model from the host, e.g. `post`.
    pub name: String,
    /// Database table, e.g. `posts`.
    pub table: String,
    pub fields: Vec<CatalogField>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogField {
    pub name: String,
    /// Column name, when it differs from `name`.
    #[serde(default)]
    pub column: Option<String>,
    /// Scalar type: `i32`, `i64`, `string`, `bool`, `f64`.
    #[serde(default, rename = "type")]
    pub ty: Option<String>,
    #[serde(default)]
    pub nullable: bool,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub auto: bool,
    #[serde(default)]
    pub belongs_to: Option<CatalogBelongsTo>,
    #[serde(default)]
    pub has_many: Option<CatalogHasMany>,
    #[serde(default)]
    pub has_one: Option<CatalogHasMany>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogBelongsTo {
    pub target: String,
    /// Field on this model holding the foreign key.
    pub key: String,
    /// Field on the target model the key references.
    pub references: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogHasMany {
    pub target: String,
    /// The `belongsTo` field on the target model that points back here.
    pub pair: String,
}

/// Name lookups resolved once from the catalog.
#[derive(Debug, Clone, Default)]
struct Names {
    models: HashMap<String, ModelId>,
    fields: HashMap<(ModelId, String), usize>,
}

impl Names {
    pub fn model(&self, name: &str) -> Result<ModelId, Error> {
        self.models
            .get(name)
            .copied()
            .ok_or_else(|| Error::new(format!("unknown model `{name}`")))
    }

    pub fn field(&self, model: ModelId, name: &str) -> Result<usize, Error> {
        self.fields
            .get(&(model, name.to_string()))
            .copied()
            .ok_or_else(|| Error::new(format!("unknown field `{name}` on model {}", model.0)))
    }
}

fn scalar_type(ty: &str) -> Result<stmt::Type, Error> {
    Ok(match ty {
        "i16" => stmt::Type::I16,
        "i32" => stmt::Type::I32,
        "f32" => stmt::Type::F32,
        "i64" => stmt::Type::I64,
        "string" => stmt::Type::String,
        "bool" => stmt::Type::Bool,
        "f64" => stmt::Type::F64,
        other => return Err(Error::new(format!("unsupported scalar type `{other}`"))),
    })
}

impl Catalog {
    pub fn from_json(json: &str) -> Result<Self, Error> {
        serde_json::from_str(json).map_err(|e| Error::new(format!("invalid catalog: {e}")))
    }

    /// Builds the Toasty models and the host name of each.
    pub fn build(&self) -> Result<(ModelSet, HashMap<ModelId, String>), Error> {
        let mut names = Names::default();
        for (i, model) in self.models.iter().enumerate() {
            let id = ModelId(i);
            names.models.insert(model.name.clone(), id);
            for (j, field) in model.fields.iter().enumerate() {
                names.fields.insert((id, field.name.clone()), j);
            }
        }

        let mut models: Vec<Model> = Vec::new();
        for (i, model) in self.models.iter().enumerate() {
            let id = ModelId(i);
            let mut fields = Vec::new();
            let mut pk = Vec::new();
            // Toasty only queries a has-many through an index on the foreign
            // key. The index is app-level metadata here (rumble never pushes
            // the schema), so every belongs-to key gets one.
            let mut fk_fields = Vec::new();

            for (j, f) in model.fields.iter().enumerate() {
                let field_id = FieldId {
                    model: id,
                    index: j,
                };
                let (ty, deferred) = if let Some(bt) = &f.belongs_to {
                    let target = names.model(&bt.target)?;
                    let source = names.field(id, &bt.key)?;
                    fk_fields.push(FieldId {
                        model: id,
                        index: source,
                    });
                    let target_field = names.field(target, &bt.references)?;
                    (
                        FieldTy::BelongsTo(BelongsTo {
                            target,
                            expr_ty: stmt::Type::Model(target),
                            pair: None,
                            foreign_key: ForeignKey {
                                fields: vec![ForeignKeyField {
                                    source: FieldId {
                                        model: id,
                                        index: source,
                                    },
                                    target: FieldId {
                                        model: target,
                                        index: target_field,
                                    },
                                }],
                            },
                        }),
                        true,
                    )
                } else if let Some(hm) = f.has_many.as_ref().or(f.has_one.as_ref()) {
                    let target = names.model(&hm.target)?;
                    let pair = names.field(target, &hm.pair)?;
                    let many = f.has_many.is_some();
                    (
                        FieldTy::Has(Has {
                            target,
                            expr_ty: if many {
                                stmt::Type::List(Box::new(stmt::Type::Model(target)))
                            } else {
                                stmt::Type::Model(target)
                            },
                            cardinality: if many {
                                Cardinality::Many {
                                    singular: Name::new(&hm.target),
                                }
                            } else {
                                Cardinality::One
                            },
                            pair_id: FieldId {
                                model: target,
                                index: pair,
                            },
                        }),
                        true,
                    )
                } else {
                    let ty =
                        f.ty.as_deref()
                            .ok_or_else(|| Error::new(format!("field `{}` has no type", f.name)))?;
                    (
                        FieldTy::Primitive(FieldPrimitive {
                            ty: scalar_type(ty)?,
                            storage_ty: None,
                            serialize: None,
                        }),
                        false,
                    )
                };

                if f.primary_key {
                    pk.push(field_id);
                }

                fields.push(Field {
                    id: field_id,
                    name: FieldName {
                        app: Some(f.name.clone()),
                        storage: f.column.clone(),
                    },
                    comment: None,
                    ty,
                    nullable: f.nullable,
                    primary_key: f.primary_key,
                    auto: f.auto.then_some(AutoStrategy::Increment),
                    versionable: false,
                    deferred,
                    constraints: vec![],
                    variant: None,
                    shared: None,
                });
            }

            if pk.is_empty() {
                return Err(Error::new(format!(
                    "model `{}` has no primary key",
                    model.name
                )));
            }

            let pk_index = Index {
                id: IndexId {
                    model: id,
                    index: 0,
                },
                name: None,
                fields: pk
                    .iter()
                    .map(|field| IndexField {
                        field: *field,
                        op: IndexOp::Eq,
                        scope: IndexScope::Partition,
                    })
                    .collect(),
                unique: true,
                primary_key: true,
            };

            let mut indices = vec![pk_index];
            for field in fk_fields {
                indices.push(Index {
                    id: IndexId {
                        model: id,
                        index: indices.len(),
                    },
                    name: None,
                    fields: vec![IndexField {
                        field,
                        op: IndexOp::Eq,
                        scope: IndexScope::Partition,
                    }],
                    unique: false,
                    primary_key: false,
                });
            }

            models.push(Model::Root(ModelRoot {
                id,
                name: Name::new(&model.name),
                comment: None,
                fields,
                primary_key: PrimaryKey {
                    fields: pk,
                    index: IndexId {
                        model: id,
                        index: 0,
                    },
                },
                table_name: model.table.clone(),
                indices,
                version_field: None,
            }));
        }

        // Point every belongs-to at the has-many that names it as its pair.
        let pairs: Vec<(FieldId, FieldId)> = models
            .iter()
            .flat_map(|m| m.fields().iter())
            .filter_map(|f| match &f.ty {
                FieldTy::Has(has) => Some((has.pair_id, f.id)),
                _ => None,
            })
            .collect();
        for (belongs_to, has) in pairs {
            let model = &mut models[belongs_to.model.0];
            if let FieldTy::BelongsTo(bt) =
                &mut model.as_root_mut_unwrap().fields[belongs_to.index].ty
            {
                bt.pair = Some(has);
            }
        }
        let mut set = ModelSet::new();
        for model in models {
            set.add(model);
        }

        let names = names.models.into_iter().map(|(name, id)| (id, name)).collect();
        Ok((set, names))
    }
}
