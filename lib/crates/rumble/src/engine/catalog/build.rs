//! Turns a [`Catalog`] into the models of Toasty.

use std::collections::HashMap;
use std::sync::Arc;

use crate::engine::meta::{EnumMeta, Junction, ModelHints, ScalarKind};
use crate::engine::types::ScalarType;
use crate::engine::{Error, scalars, sql_bridge};
use toasty::schema::generate_unique_id;
use toasty_core::schema::Name;
use toasty_core::schema::app::{
    AutoStrategy, BelongsTo, Cardinality, Field, FieldId, FieldName, FieldPrimitive, FieldTy, ForeignKey,
    ForeignKeyField, Has, Index, IndexField, IndexId, Model, ModelId, ModelRoot, ModelSet, PrimaryKey,
};
use toasty_core::schema::db::{IndexOp, IndexScope};
use toasty_core::stmt;

use super::column_type::ColumnType;
use super::{
    Catalog, CatalogBelongsTo, CatalogEnum, CatalogField, CatalogHasMany, CatalogJunction, CatalogModel, NumericMode,
};

/// Name lookups resolved once from the catalog.
#[derive(Debug, Clone, Default)]
pub(super) struct Names {
    models: HashMap<String, ModelId>,
    fields: HashMap<(ModelId, String), usize>,
}

impl Names {
    /// The names of the described models, whose ids are `ids`, and of the fixed ones.
    fn of(catalog: &Catalog, ids: &[ModelId]) -> Self {
        let mut names = Names::default();
        for (id, model) in ids.iter().zip(&catalog.models) {
            names.models.insert(model.name.clone(), *id);

            for (j, field) in model.fields.iter().enumerate() {
                names.fields.insert((*id, field.name.clone()), j);
            }
        }

        for model in &catalog.fixed {
            names.models.insert(model.name.clone(), model.id);
            names.fields.extend(model.fields.iter().map(|(field, index)| ((model.id, field.clone()), *index)));
        }

        names
    }

    pub(super) fn model(&self, name: &str) -> Result<ModelId, Error> {
        self.models.get(name).copied().ok_or_else(|| Error::new(format!("unknown model `{name}`")))
    }

    fn field(&self, model: ModelId, name: &str) -> Result<usize, Error> {
        self.fields
            .get(&(model, name.to_string()))
            .copied()
            .ok_or_else(|| Error::new(format!("unknown field `{name}` on `{}`", self.model_name(model))))
    }

    fn model_name(&self, id: ModelId) -> &str {
        self.models.iter().find(|(_, model)| **model == id).map_or("", |(name, _)| name)
    }
}

impl Catalog {
    /// Builds the Toasty models, and what their schema does not say about them.
    pub fn build(&self) -> Result<(ModelSet, ModelHints), Error> {
        let catalog = self.clone().resolved()?;
        check_tables(&catalog.models)?;

        // next to derived models, whose ids come from there as well, and never used again
        // by a later version of the schema
        let id = |index| if catalog.native_types { generate_unique_id() } else { ModelId(index) };
        let ids: Vec<ModelId> = (0..catalog.models.len()).map(id).collect();
        let names = Names::of(&catalog, &ids);
        let mut hints = ModelHints { host_named: ids.iter().copied().collect(), ..Default::default() };
        if catalog.native_types {
            let leading = |model: &CatalogModel| (0..model.fields.len()).filter(|i| model.fields[*i].leads).collect();
            hints.leading = ids.iter().zip(&catalog.models).map(|(id, model)| (*id, leading(model))).collect();
        }

        let build = |(model, id): (&CatalogModel, &ModelId)| model.build(*id, &names, &mut hints, catalog.native_types);

        let mut models = catalog.models.iter().zip(&ids).map(build).collect::<Result<Vec<_>, _>>()?;

        pair_belongs_to(&mut models);

        let mut set = ModelSet::new();
        for model in models {
            set.add(model);
        }

        hints.scalars = catalog.column_scalars(&ids)?;
        hints.names = catalog.models.iter().zip(&ids).map(|(model, id)| (*id, model.name.clone())).collect();
        Ok((set, hints))
    }

    /// The scalar per (model, field index).
    fn column_scalars(&self, ids: &[ModelId]) -> Result<HashMap<FieldId, Arc<ScalarType>>, Error> {
        let known: HashMap<String, Arc<ScalarType>> = scalars::built_in()
            .chain(self.scalars.values().cloned())
            .map(|scalar| (scalar.name.clone(), Arc::new(scalar)))
            .collect();

        let mut found = HashMap::new();
        for (model, id) in self.models.iter().zip(ids) {
            for (index, field) in model.fields.iter().enumerate() {
                let Some(name) = &field.scalar else { continue };
                let scalar = known.get(name).ok_or_else(|| {
                    Error::new(format!("{}.{}: there is no scalar called `{name}`", model.name, field.name))
                })?;

                found.insert(id.field(index), scalar.clone());
            }
        }

        Ok(found)
    }
}

impl CatalogModel {
    fn build(&self, id: ModelId, names: &Names, hints: &mut ModelHints, native_types: bool) -> Result<Model, Error> {
        let fields = self
            .fields
            .iter()
            .enumerate()
            .map(|(index, field)| self.field(FieldId { model: id, index }, field, names, hints, native_types))
            .collect::<Result<Vec<_>, _>>()?;

        let primary_key: Vec<FieldId> = fields.iter().filter(|f| f.primary_key).map(|f| f.id).collect();
        if primary_key.is_empty() {
            return Err(Error::new(format!("table \"{}\" has no primary key", self.table)));
        }

        let foreign_keys = fields.iter().filter_map(|field| match &field.ty {
            FieldTy::BelongsTo(relation) => Some(relation.foreign_key.fields.iter().map(|f| f.source).collect()),
            _ => None,
        });

        Ok(Model::Root(ModelRoot {
            id,
            name: Name::new(&self.name),
            comment: None,
            indices: indices(id, primary_key.clone(), foreign_keys.collect()),
            primary_key: PrimaryKey { fields: primary_key, index: IndexId { model: id, index: 0 } },
            fields,
            table_name: sql_bridge::table_name(self.schema.as_deref(), &self.table),
            version_field: None,
        }))
    }

    fn field(
        &self,
        id: FieldId,
        field: &CatalogField,
        names: &Names,
        hints: &mut ModelHints,
        native_types: bool,
    ) -> Result<Field, Error> {
        let ty = if let Some(relation) = &field.belongs_to {
            belongs_to(id.model, relation, names)?
        } else if let Some(relation) = &field.has_many {
            has_relation(relation, true, names)?
        } else if let Some(relation) = &field.has_one {
            if relation.required {
                hints.required.insert(id);
            }

            has_relation(relation, false, names)?
        } else {
            FieldTy::Primitive(self.column(id, field, hints, native_types)?)
        };

        if let Some(through) = &field.through {
            hints.junctions.insert(id, junction(through, names)?);
        }

        Ok(Field {
            id,
            name: FieldName {
                app: Some(field.name.clone()),
                storage: Some(sql_bridge::escaped(field.column.as_ref().unwrap_or(&field.name))),
            },
            comment: None,
            deferred: !matches!(ty, FieldTy::Primitive(_)),
            ty,
            nullable: field.nullable,
            primary_key: field.primary_key,
            auto: field.auto.then_some(AutoStrategy::Increment),
            versionable: false,
            constraints: vec![],
            variant: None,
            shared: None,
        })
    }

    /// The type of a plain column. Its GraphQL kind goes into `hints`.
    fn column(
        &self,
        id: FieldId,
        field: &CatalogField,
        hints: &mut ModelHints,
        native_types: bool,
    ) -> Result<FieldPrimitive, Error> {
        let ty = field.ty.as_deref().ok_or_else(|| Error::new(format!("field `{}` has no type", field.name)))?;
        let dimensions = ty.matches("[]").count();
        if dimensions > 1 {
            let column = field.column.as_ref().unwrap_or(&field.name);
            return Err(Error::new(format!("column \"{column}\" has {dimensions} dimensions; only one is supported")));
        }

        let enum_kind = field.enum_.as_ref().map(|e| ScalarKind::Enum(enum_index(&mut hints.enums, e)));
        let column = match native_types {
            true => ColumnType::native(ty, field.enum_.as_ref().zip(enum_kind)),
            false => ColumnType::of(ty, enum_kind),
        };

        let column = column.map_err(|e| Error::new(format!("{}.{}: {}", self.name, field.name, e.message())))?;

        let kind = match field.mode {
            Some(NumericMode::Number) => ScalarKind::Float,
            Some(NumericMode::Bigint) => ScalarKind::BigInt,
            None => column.kind,
        };

        if field.precision.is_some_and(|digits| digits <= 3) {
            hints.milliseconds.insert(id);
        }

        hints.kinds.insert(id, kind);
        Ok(FieldPrimitive { ty: column.ty, storage_ty: column.storage, serialize: None })
    }
}

/// Refuses two models of one table: which of them would a change concern?
fn check_tables(models: &[CatalogModel]) -> Result<(), Error> {
    let mut tables = HashMap::new();
    for model in models {
        if let Some(other) = tables.insert((&model.schema, &model.table), &model.name) {
            return Err(Error::new(format!(
                "`{other}` and `{}` are both the table \"{}\"; keep one of them in your schema",
                model.name, model.table
            )));
        }
    }

    Ok(())
}

/// The index of the enum in `enums`, added on first use.
fn enum_index(enums: &mut Vec<EnumMeta>, e: &CatalogEnum) -> usize {
    if let Some(i) = enums.iter().position(|x| x.name == e.name) {
        return i;
    }

    enums.push(EnumMeta { name: e.name.clone(), values: e.values.clone(), stored: vec![] });
    enums.len() - 1
}

fn belongs_to(model: ModelId, bt: &CatalogBelongsTo, names: &Names) -> Result<FieldTy, Error> {
    let target = names.model(&bt.target)?;
    let field = |model, name| Ok::<_, Error>(FieldId { model, index: names.field(model, name)? });
    let fields = bt
        .key
        .iter()
        .zip(&bt.references)
        .map(|(key, reference)| Ok(ForeignKeyField { source: field(model, key)?, target: field(target, reference)? }))
        .collect::<Result<_, Error>>()?;

    Ok(FieldTy::BelongsTo(BelongsTo {
        target,
        expr_ty: stmt::Type::Model(target),
        pair: None,
        foreign_key: ForeignKey { fields },
    }))
}

fn junction(through: &CatalogJunction, names: &Names) -> Result<Junction, Error> {
    let model = names.model(&through.model)?;
    let fields = |of: &[String]| of.iter().map(|name| names.field(model, name)).collect::<Result<_, _>>();
    Ok(Junction { model, source_fields: fields(&through.from)?, target_fields: fields(&through.to)? })
}

fn has_relation(has: &CatalogHasMany, many: bool, names: &Names) -> Result<FieldTy, Error> {
    let target = names.model(&has.target)?;
    let pair_id = FieldId { model: target, index: names.field(target, &has.pair)? };
    let (expr_ty, cardinality) = if many {
        let singular = Name::new(&has.target);
        (stmt::Type::List(Box::new(stmt::Type::Model(target))), Cardinality::Many { singular })
    } else {
        (stmt::Type::Model(target), Cardinality::One)
    };

    Ok(FieldTy::Has(Has { target, expr_ty, cardinality, pair_id }))
}

/// The primary key index, then one per foreign key: Toasty only queries a
/// has-many through an index on the foreign key. The index is app-level
/// metadata here (rumble never pushes the schema), so every belongs-to key
/// gets one, unless the primary key has the same columns.
fn indices(model: ModelId, pk: Vec<FieldId>, foreign_keys: Vec<Vec<FieldId>>) -> Vec<Index> {
    let index = |index: usize, fields: Vec<FieldId>, primary_key: bool| Index {
        id: IndexId { model, index },
        name: None,
        fields: fields
            .into_iter()
            .map(|field| IndexField { field, op: IndexOp::Eq, scope: IndexScope::Partition })
            .collect(),
        unique: primary_key,
        primary_key,
    };

    let mut indexed = vec![pk];
    for fields in foreign_keys {
        if !indexed.contains(&fields) {
            indexed.push(fields);
        }
    }

    indexed.into_iter().enumerate().map(|(i, fields)| index(i, fields, i == 0)).collect()
}

/// Points every belongs-to at the has-many that names it as its pair.
fn pair_belongs_to(models: &mut [Model]) {
    let pairs: Vec<(FieldId, FieldId)> = models
        .iter()
        .flat_map(|m| m.fields().iter())
        .filter_map(|f| match &f.ty {
            FieldTy::Has(has) => Some((has.pair_id, f.id)),
            _ => None,
        })
        .collect();

    for (belongs_to, has) in pairs {
        // the pair of a relation from a fixed model
        let Some(model) = models.iter_mut().find(|model| model.id() == belongs_to.model) else { continue };
        if let FieldTy::BelongsTo(bt) = &mut model.as_root_mut_unwrap().fields[belongs_to.index].ty {
            bt.pair = Some(has);
        }
    }
}
