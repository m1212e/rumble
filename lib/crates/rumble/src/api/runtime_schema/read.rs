//! Reads the tables of a Postgres schema, and describes them as models.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use toasty_core::schema::Name;
use toasty_core::schema::app::{Cardinality, Field, FieldId, FieldName, FieldTy, Has, Model, ModelSet};
use toasty_core::stmt::Type;

use crate::api::Error;
use crate::engine::catalog::{
    CatalogBelongsTo, CatalogEnum, CatalogField, CatalogHasMany, CatalogModel, FixedModel, unsupported_type,
};
use crate::engine::graphql::{camel_case, is_name};
use crate::engine::sql_bridge::{split_table_name, unescaped};

/// Every table of the schema `$1` with its columns, key and references.
/// Ordered, so that the text only changes when the tables do.
pub(super) const TABLES: &str = "
    select coalesce(jsonb_agg(jsonb_build_object(
        'name', c.relname,
        'columns', (
            select coalesce(jsonb_agg(jsonb_build_object(
                'name', a.attname,
                'type', format_type(coalesce(nullif(t.typbasetype, 0), t.oid), null),
                'nullable', not a.attnotnull,
                'values', (
                    select jsonb_agg(e.enumlabel order by e.enumsortorder)
                    from pg_enum e where e.enumtypid = coalesce(nullif(t.typelem, 0), t.oid)
                )) order by a.attnum), '[]')
            from pg_attribute a join pg_type t on t.oid = a.atttypid
            where a.attrelid = c.oid and a.attnum > 0 and not a.attisdropped
        ),
        'key', (
            select coalesce(jsonb_agg(a.attname order by a.attnum), '[]')
            from pg_index i join pg_attribute a on a.attrelid = c.oid and a.attnum = any(i.indkey)
            where i.indrelid = c.oid and i.indisprimary
        ),
        'references', (
            select coalesce(jsonb_agg(jsonb_build_object(
                'schema', tn.nspname, 'table', target.relname,
                'from', (
                    select jsonb_agg(a.attname order by k.place)
                    from unnest(r.conkey) with ordinality k (num, place)
                    join pg_attribute a on a.attrelid = c.oid and a.attnum = k.num
                ),
                'to', (
                    select jsonb_agg(a.attname order by k.place)
                    from unnest(r.confkey) with ordinality k (num, place)
                    join pg_attribute a on a.attrelid = target.oid and a.attnum = k.num
                )) order by r.conname), '[]')
            from pg_constraint r
            join pg_class target on target.oid = r.confrelid
            join pg_namespace tn on tn.oid = target.relnamespace
            where r.conrelid = c.oid and r.contype = 'f'
        )) order by c.relname), '[]')::text
    from pg_class c join pg_namespace n on n.oid = c.relnamespace
    where n.nspname = $1 and c.relkind in ('r', 'p') and not c.relispartition";

#[derive(Debug, Deserialize)]
struct Found {
    name: String,
    columns: Vec<FoundColumn>,
    key: Vec<String>,
    references: Vec<Reference>,
}

#[derive(Debug, Deserialize)]
struct FoundColumn {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    nullable: bool,
    values: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
struct Reference {
    schema: String,
    table: String,
    from: Vec<String>,
    to: Vec<String>,
}

/// A table that can be a model.
#[derive(Debug)]
pub(super) struct Table {
    /// Its name in the database.
    pub name: String,

    /// Its name in the API.
    pub model: String,

    fields: Vec<CatalogField>,
}

impl Table {
    pub fn described(&self, schema: &str) -> CatalogModel {
        CatalogModel {
            name: self.model.clone(),
            table: self.name.clone(),
            schema: Some(schema.to_owned()),
            fields: self.fields.clone(),
            relations: vec![],
        }
    }

    /// The fields of its columns, or why there can't be a model.
    fn of(found: &Found) -> Result<Self, String> {
        let problem = |what: String| format!("\"{}\" is left out: {what}", found.name);
        let model = camel_case(&found.name);
        if !is_name(&model) {
            return Err(problem("its name is none GraphQL can have".into()));
        }

        if found.key.is_empty() {
            return Err(problem("it has no primary key".into()));
        }

        let mut names = HashSet::new();
        let mut fields = Vec::new();
        for column in &found.columns {
            let name = camel_case(&column.name);
            if !is_name(&name) || !names.insert(name.clone()) {
                return Err(problem(format!("the column \"{}\" has no name of its own in GraphQL", column.name)));
            }

            let values = column.values.clone().map(|values| CatalogEnum { name: String::new(), values });
            if let Some(e) = unsupported_type(&column.ty, values.as_ref()) {
                return Err(problem(format!("column \"{}\": {}", column.name, e.message())));
            }

            fields.push(CatalogField {
                name,
                column: Some(column.name.clone()),
                ty: Some(column.ty.clone()),
                enum_: values,
                nullable: column.nullable,
                primary_key: found.key.contains(&column.name),
                ..Default::default()
            });
        }

        Ok(Self { name: found.name.clone(), model, fields })
    }

    fn has(&self, field: &str) -> bool {
        self.fields.iter().any(|f| f.name == field)
    }

    /// The field that leads to the row a foreign key names: `author` for
    /// `author_id`.
    fn reference(&self, reference: &Reference, target: &str) -> Option<CatalogField> {
        let stem = match &reference.from[..] {
            [column] => column.strip_suffix("_id").map(camel_case),
            _ => None,
        };

        let name = [stem, Some(target.to_owned()), Some(format!("{}Row", camel_case(&reference.from[0])))]
            .into_iter()
            .flatten()
            .find(|name| !self.has(name))?;

        Some(CatalogField {
            name,
            // the row may be hidden from the caller
            nullable: true,
            belongs_to: Some(CatalogBelongsTo {
                target: target.to_owned(),
                key: reference.from.iter().map(|column| camel_case(column)).collect(),
                references: reference.to.clone(),
            }),
            ..Default::default()
        })
    }
}

/// The models for the tables in `text`, which [`TABLES`] returned, and what is
/// left out of them. `taken` are the names of the derived models.
pub(super) fn tables(text: &str, taken: &[String]) -> Result<(Vec<Table>, Vec<String>), Error> {
    let found: Vec<Found> = serde_json::from_str(text).map_err(|e| Error::new(e.to_string()))?;
    let mut skipped = Vec::new();
    let mut tables: Vec<Table> = Vec::new();
    let mut references = Vec::new();
    for found in found {
        match Table::of(&found) {
            Ok(table) => {
                let is_taken =
                    |name: &String| unqualified(name) == table.name || camel_case(unqualified(name)) == table.model;
                if taken.iter().any(is_taken) || tables.iter().any(|other| other.model == table.model) {
                    skipped.push(format!("\"{}\" is left out: another model has its name", table.name));
                    continue;
                }

                references.push(found.references);
                tables.push(table);
            }
            Err(problem) => skipped.push(problem),
        }
    }

    for (i, references) in references.iter().enumerate() {
        for reference in references {
            relate(&mut tables, i, reference, taken);
        }
    }

    Ok((tables, skipped))
}

/// Adds the fields of a foreign key, on both sides of it. That of a derived
/// model is added to the model itself.
fn relate(tables: &mut [Table], from: usize, reference: &Reference, taken: &[String]) {
    let qualified = format!("{}.{}", reference.schema, reference.table);
    let here = tables.iter().position(|table| table.name == reference.table);
    match here {
        Some(target) => {
            let to = tables[target].model.clone();
            let columns: Vec<String> = reference.to.iter().map(|column| camel_case(column)).collect();
            let reference = Reference { to: columns, ..reference.clone() };
            let Some(field) = tables[from].reference(&reference, &to) else { return };
            let back = CatalogHasMany { target: tables[from].model.clone(), pair: field.name.clone(), required: false };
            tables[from].fields.push(field);

            let name =
                [back.target.clone(), format!("{}By{}", back.target, crate::engine::graphql::upper_first(&back.pair))];
            if let Some(name) = name.into_iter().find(|name| !tables[target].has(name)) {
                tables[target].fields.push(CatalogField { name, has_many: Some(back), ..Default::default() });
            }
        }
        None if taken.contains(&qualified) => {
            if let Some(mut field) = tables[from].reference(reference, &camel_case(&reference.table)) {
                if let Some(belongs_to) = &mut field.belongs_to {
                    belongs_to.target = qualified;
                }

                tables[from].fields.push(field);
            }
        }
        None => tracing::debug!("runtime schema: the API has no \"{qualified}\", so no relation leads there"),
    }
}

fn unqualified(name: &str) -> &str {
    name.split_once('.').map_or(name, |(_, table)| table)
}

/// The derived models by their tables, as `public.users`.
pub(super) fn fixed(models: &ModelSet) -> Vec<FixedModel> {
    let roots = models.into_iter().filter_map(Model::as_root);
    let all = roots.map(|root| {
        let (schema, table) = split_table_name(&root.table_name);
        let columns = root.fields.iter().filter(|field| matches!(field.ty, FieldTy::Primitive(_)));
        let column = |field: &Field| field.name.storage.clone().or_else(|| field.name.app.clone());
        FixedModel {
            name: format!("{}.{}", schema.map_or("public".into(), unescaped), unescaped(table)),
            id: root.id,
            fields: columns.filter_map(|field| Some((column(field)?, field.id.index))).collect::<HashMap<_, _>>(),
        }
    });

    all.collect()
}

/// A field of a derived model for the rows whose belongs-to `pair` names it.
pub(super) fn back_relation(id: FieldId, pair: FieldId, name: &str) -> Field {
    Field {
        id,
        name: FieldName { app: Some(name.to_owned()), storage: None },
        comment: None,
        ty: FieldTy::Has(Has {
            target: pair.model,
            expr_ty: Type::List(Box::new(Type::Model(pair.model))),
            cardinality: Cardinality::Many { singular: Name::new(name) },
            pair_id: pair,
        }),
        nullable: false,
        primary_key: false,
        auto: None,
        versionable: false,
        deferred: true,
        constraints: vec![],
        variant: None,
        shared: None,
    }
}
