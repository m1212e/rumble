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
use crate::engine::graphql::{camel_case, is_name, upper_first};
use crate::engine::sql_bridge::{split_table_name, unescaped};
use crate::engine::text_rows;

/// The tables `$1` names, with their columns, key and references.
const TABLES: &str = "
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
    where n.nspname = $1::jsonb->>'schema' and c.relkind in ('r', 'p') and not c.relispartition
        and c.relname in (select jsonb_array_elements_text($1::jsonb->'names'))";

/// Asks Postgres for the tables with these `names`.
pub(super) async fn read(db: &toasty::Db, schema: &str, names: &[String]) -> Result<Vec<Found>, Error> {
    let asked = serde_json::json!({ "schema": schema, "names": names }).to_string();
    let text = text_rows::one_for(&mut db.clone(), TABLES, &asked).await?;
    serde_json::from_str(&text).map_err(|e| Error::new(e.to_string()))
}

#[derive(Debug, Deserialize)]
pub(super) struct Found {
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

    /// The names of the references that lead to no table of this API. They stay
    /// free, so that no name depends on which tables an API has.
    reserved: HashSet<String>,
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

        Ok(Self { name: found.name.clone(), model, fields, reserved: HashSet::new() })
    }

    fn has(&self, field: &str) -> bool {
        self.reserved.contains(field) || self.fields.iter().any(|f| f.name == field)
    }

    /// What the field is called that leads to the row a foreign key names:
    /// `author` for `author_id`.
    fn reference_name(&self, reference: &Reference) -> Option<String> {
        let stem = match &reference.from[..] {
            [column] => column.strip_suffix("_id").map(camel_case),
            _ => None,
        };

        let others = [camel_case(&reference.table), format!("{}Row", camel_case(&reference.from[0]))];
        stem.into_iter().chain(others).find(|name| !self.has(name))
    }

    /// Adds the field for a foreign key. `target` is the model it leads to, if
    /// this API has it, and the names of the columns there.
    fn refer(&mut self, reference: &Reference, target: Option<(String, Vec<String>)>) -> Option<String> {
        let name = self.reference_name(reference)?;
        let Some((target, references)) = target else {
            self.reserved.insert(name);
            return None;
        };

        let key = reference.from.iter().map(|column| camel_case(column)).collect();
        self.fields.push(CatalogField {
            name: name.clone(),
            // the row may be hidden from the caller
            nullable: true,
            belongs_to: Some(CatalogBelongsTo { target, key, references }),
            ..Default::default()
        });

        Some(name)
    }
}

/// The models for the tables that were `found` in `schema`, and why others are
/// left out. `fixed` are the tables of the app's models.
pub(super) fn tables(found: Vec<Found>, schema: &str, fixed: &[String]) -> (Vec<Table>, Vec<String>) {
    let mut skipped = Vec::new();
    let mut tables: Vec<Table> = Vec::new();
    let mut references = Vec::new();
    for found in found {
        match Table::of(&found) {
            Ok(table) => {
                references.push(found.references);
                tables.push(table);
            }
            Err(problem) => skipped.push(problem),
        }
    }

    // first those of every table: their names come before those of the ways back
    let mut back = Vec::new();
    for (from, references) in references.iter().enumerate() {
        for reference in references {
            let here = |table: &Table| reference.schema == schema && reference.table == table.name;
            let here = tables.iter().position(here);
            let qualified = format!("{}.{}", reference.schema, reference.table);
            let target = match here {
                Some(target) => {
                    Some((tables[target].model.clone(), reference.to.iter().map(|column| camel_case(column)).collect()))
                }
                None => fixed.contains(&qualified).then(|| (qualified, reference.to.clone())),
            };

            if let (Some(pair), Some(target)) = (tables[from].refer(reference, target), here) {
                back.push((target, tables[from].model.clone(), pair));
            }
        }
    }

    back.into_iter().for_each(|(target, source, pair)| tables[target].lead_back(source, pair));
    (tables, skipped)
}

impl Table {
    /// Adds the field for the rows of `source` whose field `pair` leads here.
    fn lead_back(&mut self, source: String, pair: String) {
        let names = [source.clone(), format!("{source}By{}", upper_first(&pair))];
        if let Some(name) = names.into_iter().find(|name| !self.has(name)) {
            let has_many = Some(CatalogHasMany { target: source, pair, required: false });
            self.fields.push(CatalogField { name, has_many, ..Default::default() });
        }
    }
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
