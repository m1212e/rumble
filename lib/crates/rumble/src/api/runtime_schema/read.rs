//! Reads the tables of a Postgres schema, and the app's models next to them.

use std::collections::HashMap;

use serde::Deserialize;
use toasty_core::schema::Name;
use toasty_core::schema::app::{Cardinality, Field, FieldId, FieldName, FieldTy, Has, Model, ModelSet};
use toasty_core::stmt::Type;

use crate::api::Error;
use crate::engine::catalog::FixedModel;
use crate::engine::sql_bridge::{split_table_name, unescaped};
use crate::engine::text_rows;

/// The tables `$1` names, with their columns, key and references.
const TABLES: &str = "
    select coalesce(jsonb_agg(jsonb_build_object(
        'name', c.relname,
        'columns', (
            select coalesce(jsonb_agg(jsonb_build_object(
                'name', a.attname,
                'type', coalesce(
                    -- the catalog quotes the names of enums
                    (select concat(en.nspname, '.', e.typname, case when e.oid = t.typelem then '[]' end)
                        from pg_type e join pg_namespace en on en.oid = e.typnamespace
                        where e.oid = coalesce(nullif(t.typelem, 0), t.oid) and e.typtype = 'e'),
                    format_type(coalesce(nullif(t.typbasetype, 0), t.oid), null)),
                'nullable', not a.attnotnull,
                'comment', col_description(c.oid, a.attnum),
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
    pub name: String,
    pub columns: Vec<FoundColumn>,
    pub key: Vec<String>,
    pub references: Vec<Reference>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FoundColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub nullable: bool,
    pub comment: Option<String>,

    /// Those of its enum.
    pub values: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Reference {
    pub schema: String,
    pub table: String,
    pub from: Vec<String>,

    /// The columns there; the primary key for a comment, which names none.
    pub to: Option<Vec<String>>,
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
            key: columns.clone().filter(|field| field.primary_key).filter_map(column).collect(),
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
