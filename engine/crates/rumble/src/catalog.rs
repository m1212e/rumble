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
use toasty_core::schema::db::{self, IndexOp, IndexScope};
use toasty_core::stmt;

use crate::meta::{ColumnHints, EnumMeta, ScalarKind};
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
    /// Postgres schema of the table; the connection's `search_path` without.
    #[serde(default)]
    pub schema: Option<String>,
    pub fields: Vec<CatalogField>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogField {
    pub name: String,
    /// Column name, when it differs from `name`.
    #[serde(default)]
    pub column: Option<String>,
    /// Column type: `bool`, `i16`, `i32`, `i64`, `f32`, `f64`, `string`,
    /// `uuid`, `json`, `jsonb`, `timestamp`, `timestamptz`, `date`,
    /// `numeric`, or any other Postgres type name (read and written as
    /// text). A `[]` suffix makes it an array.
    #[serde(default, rename = "type")]
    pub ty: Option<String>,
    /// A database enum; `type` names the enum type in the database.
    #[serde(default, rename = "enum")]
    pub enum_: Option<CatalogEnum>,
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
pub struct CatalogEnum {
    /// The GraphQL type name.
    pub name: String,
    pub values: Vec<String>,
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

/// The Toasty type, storage type and GraphQL kind of a catalog column type.
fn column_type(ty: &str, enum_kind: Option<ScalarKind>) -> Result<(stmt::Type, Option<db::Type>, ScalarKind), Error> {
    if let Some(inner) = ty.strip_suffix("[]") {
        let (t, storage, kind) = column_type(inner, enum_kind)?;
        let storage = storage.unwrap_or_else(|| default_storage(&t));
        return Ok((stmt::Type::List(Box::new(t)), Some(db::Type::List(Box::new(storage))), kind));
    }
    let custom = |kind| (stmt::Type::String, Some(db::Type::Custom(ty.to_string())), kind);
    if let Some(kind) = enum_kind {
        // `schema.name`, each part quoted
        let quoted = ty
            .split('.')
            .map(|p| format!("\"{}\"", p.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(".");
        return Ok((stmt::Type::String, Some(db::Type::Custom(quoted)), kind));
    }
    Ok(match ty {
        "bool" => (stmt::Type::Bool, None, ScalarKind::Boolean),
        "i16" => (stmt::Type::I16, None, ScalarKind::Int),
        "i32" => (stmt::Type::I32, None, ScalarKind::Int),
        "i64" => (stmt::Type::I64, None, ScalarKind::BigInt),
        "f32" => (stmt::Type::F32, None, ScalarKind::Float),
        "f64" => (stmt::Type::F64, None, ScalarKind::Float),
        "string" => (stmt::Type::String, None, ScalarKind::String),
        "json" | "jsonb" => custom(ScalarKind::Json),
        "timestamp" | "timestamptz" => custom(ScalarKind::DateTime),
        "date" => custom(ScalarKind::Date),
        "numeric" => custom(ScalarKind::Float),
        "point" | "line" | "lseg" | "box" | "path" | "polygon" | "circle" | "geometry" => custom(ScalarKind::Json),
        "" => return Err(Error::new("empty column type")),
        _ => custom(ScalarKind::String),
    })
}

fn default_storage(ty: &stmt::Type) -> db::Type {
    match ty {
        stmt::Type::Bool => db::Type::Boolean,
        stmt::Type::I16 => db::Type::Integer(2),
        stmt::Type::I32 => db::Type::Integer(4),
        stmt::Type::I64 => db::Type::Integer(8),
        stmt::Type::F32 => db::Type::Float(4),
        stmt::Type::F64 => db::Type::Float(8),
        _ => db::Type::Text,
    }
}

impl Catalog {
    pub fn from_json(json: &str) -> Result<Self, Error> {
        serde_json::from_str(json).map_err(|e| Error::new(format!("invalid catalog: {e}")))
    }

    /// Builds the Toasty models, the host name of each and what the Toasty
    /// types do not tell about the columns.
    pub fn build(&self) -> Result<(ModelSet, HashMap<ModelId, String>, ColumnHints), Error> {
        let mut hints = ColumnHints::default();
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
                    let enum_kind = f.enum_.as_ref().map(|e| {
                        let meta = EnumMeta { name: e.name.clone(), values: e.values.clone() };
                        let index = match hints.enums.iter().position(|x| x.name == meta.name) {
                            Some(i) => i,
                            None => {
                                hints.enums.push(meta);
                                hints.enums.len() - 1
                            }
                        };
                        ScalarKind::Enum(index)
                    });
                    let (ty, storage_ty, kind) = column_type(ty, enum_kind)
                        .map_err(|e| Error::new(format!("{}.{}: {}", model.name, f.name, e.message())))?;
                    hints.kinds.insert((id, j), kind);
                    (
                        FieldTy::Primitive(FieldPrimitive { ty, storage_ty, serialize: None }),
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
                table_name: crate::sql_bridge::table_name(model.schema.as_deref(), &model.table),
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
        Ok((set, names, hints))
    }
}
