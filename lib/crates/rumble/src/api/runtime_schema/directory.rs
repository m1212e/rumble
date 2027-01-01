//! Which tables there are. Of each it keeps just enough to find those a request
//! needs and to notice that one changed: there may be a hundred thousand.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Deserialize;

use crate::api::Error;
use crate::engine::graphql::{camel_case, is_name, lower_first};
use crate::engine::text_rows;

/// The tables of the schema `$1` says; `{only}` is where a choice of names goes.
const LISTED: &str = "
    with tables as materialized (
        select c.oid, c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace
        where n.nspname = $1::jsonb->>'schema' and c.relkind in ('r', 'p') and not c.relispartition {only}),
    labels as materialized (
        select enumtypid, sum(hashtextextended(enumlabel || enumsortorder, 0)) as hash from pg_enum group by 1),
    columns as (
        select attrelid, sum(hashtextextended(
            concat_ws(',', attnum, attname, atttypid, attnotnull, labels.hash), 0))::text as hash
        from tables join pg_attribute on attrelid = tables.oid
        left join pg_type t on t.oid = atttypid
        left join labels on enumtypid = coalesce(nullif(typelem, 0), t.oid)
        where attnum > 0 and not attisdropped group by 1),
    keys as (
        select conrelid, bool_or(contype = 'p') as has_key,
            sum(hashtextextended(concat_ws(',', conname, conkey::text, confrelid, confkey::text), 0))::text as hash,
            jsonb_agg(jsonb_build_object(
                'schema', nspname, 'table', target.relname, 'column', attname, 'single', cardinality(conkey) = 1)
                order by conname) filter (where contype = 'f') as leads
        from tables join pg_constraint r on conrelid = tables.oid and contype in ('p', 'f')
        left join pg_class target on target.oid = confrelid
        left join pg_namespace tn on tn.oid = target.relnamespace
        left join pg_attribute a on a.attrelid = conrelid and a.attnum = conkey[1]
        group by 1)
    select coalesce(jsonb_agg(jsonb_build_object(
        'name', relname, 'has_key', coalesce(has_key, false), 'hash', concat(columns.hash, '/', keys.hash),
        'references', coalesce(leads, '[]')) order by relname), '[]')::text
    from tables left join columns on attrelid = tables.oid left join keys on conrelid = tables.oid";

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(super) struct Listed {
    /// As Postgres calls it.
    pub name: String,
    has_key: bool,

    /// Of its columns, key and references: another one means that it changed.
    hash: String,
    references: Vec<Lead>,
}

/// A foreign key.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Lead {
    schema: String,
    table: String,

    /// The first column of the key.
    column: String,

    /// It is the only one.
    single: bool,
}

impl Lead {
    /// What the API may call the field. Which of them depends on the columns.
    fn names(&self) -> [Option<String>; 3] {
        let stem = self.column.strip_suffix("_id").filter(|_| self.single).map(camel_case);
        [stem, Some(camel_case(&self.table)), Some(format!("{}Row", camel_case(&self.column)))]
    }
}

/// The tables by their name in the API.
#[derive(Default)]
pub(super) struct Directory {
    tables: HashMap<String, Listed>,
}

/// What a look at the tables found.
#[derive(Default)]
pub(super) struct Changes {
    /// The names in the API of the tables that came, went or changed.
    pub tables: HashSet<String>,

    /// Why some are left out.
    pub skipped: Vec<String>,
}

/// Asks Postgres for the tables with these `names`, or for all.
pub(super) async fn read(db: &toasty::Db, schema: &str, names: Option<&[String]>) -> Result<Vec<Listed>, Error> {
    let only = "and c.relname in (select jsonb_array_elements_text($1::jsonb->'names'))";
    let sql = LISTED.replace("{only}", if names.is_some() { only } else { "" });
    let asked = serde_json::json!({ "schema": schema, "names": names }).to_string();
    let text = text_rows::one_for(&mut db.clone(), &sql, &asked).await?;
    serde_json::from_str(&text).map_err(|e| Error::new(e.to_string()))
}

impl Directory {
    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn get(&self, name: &str) -> Option<&Listed> {
        self.tables.get(name)
    }

    /// Puts what was `read` in place of what it knew of these `names`, or of all.
    /// `taken` are the names the models of the app have.
    pub fn update(&mut self, read: Vec<Listed>, names: Option<&[String]>, taken: &HashSet<String>) -> Changes {
        let mut changes = Changes::default();
        let mut found = HashMap::with_capacity(read.len());
        for table in read {
            let name = camel_case(&table.name);
            let has_other = |other: &Listed| other.name != table.name;
            let is_taken = taken.contains(&name)
                || found.get(&name).is_some_and(has_other)
                || names.is_some() && self.tables.get(&name).is_some_and(has_other);
            let problem = match () {
                () if !is_name(&name) => "its name is none GraphQL can have",
                () if !table.has_key => "it has no primary key",
                () if is_taken => "another model has its name",
                () => {
                    found.insert(name, table);
                    continue;
                }
            };

            changes.skipped.push(format!("\"{}\" is left out: {problem}", table.name));
        }

        let asked = |table: &Listed| names.is_none_or(|names| names.contains(&table.name));
        let gone = self.tables.iter().filter(|(name, table)| asked(table) && !found.contains_key(*name));
        changes.tables = gone.map(|(name, _)| name.clone()).collect();
        changes.tables.iter().for_each(|name| drop(self.tables.remove(name)));
        for (name, table) in found {
            if self.tables.get(&name) != Some(&table) {
                changes.tables.insert(name.clone());
                self.tables.insert(name, table);
            }
        }

        changes
    }

    /// The tables of the schema `schema` that a request with these `words` may
    /// need: those it names, and those the fields it names lead to. May be more
    /// than it needs, never less.
    /// The second are the fields of them that it may name.
    pub fn named(&self, schema: &str, words: &HashSet<String>) -> (BTreeSet<String>, BTreeSet<String>) {
        let (mut found, mut fields) = (BTreeSet::new(), BTreeSet::new());
        let mut waiting: Vec<String> = words.iter().filter_map(|word| self.by_field(word)).collect();
        while let Some(name) = waiting.pop() {
            let Some(table) = self.tables.get(&name) else { continue };
            if !found.insert(name) {
                continue;
            }

            for lead in &table.references {
                let named: Vec<_> = lead.names().into_iter().flatten().filter(|name| words.contains(name)).collect();
                if !named.is_empty() && lead.schema == schema {
                    waiting.push(camel_case(&lead.table));
                }

                fields.extend(named);
            }
        }

        (found, fields)
    }

    /// The table a field or type with this name is made of.
    fn by_field(&self, word: &str) -> Option<String> {
        // a type begins with a capital
        let word = lower_first(word);
        let known = |name: &str| self.tables.contains_key(name).then(|| name.to_owned());
        let suffixed = || ["ByKey", "Count"].iter().find_map(|suffix| known(word.strip_suffix(suffix)?));

        // the way back of one of several references: `salesByAuthor`
        let back = || word.match_indices("By").find_map(|(at, _)| known(&word[..at]));
        known(&word).or_else(suffixed).or_else(back)
    }

    /// The tables behind `after` whose name has `text` in it, by name.
    pub fn search(&self, text: &str, after: &str) -> Vec<(&String, &Listed)> {
        let text = text.to_lowercase();
        let has = |name: &str| name.to_lowercase().contains(&text);
        let mut found: Vec<_> = self
            .tables
            .iter()
            .filter(|(name, table)| name.as_str() > after && (has(name) || has(&table.name)))
            .collect();
        found.sort_unstable_by_key(|(name, _)| *name);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::runtime_schema::words::add;

    fn listed(name: &str, references: &[(&str, &str)]) -> Listed {
        let lead = |(column, table): &(&str, &str)| Lead {
            schema: "reports".into(),
            table: (*table).into(),
            column: (*column).into(),
            single: true,
        };

        Listed {
            name: name.into(),
            has_key: true,
            hash: String::new(),
            references: references.iter().map(lead).collect(),
        }
    }

    #[test]
    fn finds_the_tables_of_a_request() {
        let mut directory = Directory::default();
        let tables = vec![
            listed("sales_q1", &[("region_id", "regions"), ("previous_id", "sales_q1")]),
            listed("regions", &[("country_id", "countries")]),
            listed("countries", &[]),
            listed("stock", &[]),
        ];
        directory.update(tables, None, &HashSet::new());

        let named = |text: &str| {
            let mut words = HashSet::new();
            add(text, &mut words);
            directory.named("reports", &words).0.into_iter().collect::<Vec<_>>().join(" ")
        };
        assert_eq!(named("{ users { name } }"), "");
        assert_eq!(named("{ salesQ1 { id } }"), "salesQ1");
        assert_eq!(named("{ salesQ1Count stockByKey(id: 1) { id } }"), "salesQ1 stock");
        assert_eq!(named("{ salesQ1 { region { country { id } } } }"), "countries regions salesQ1");
        // a field of this name on something else
        assert_eq!(named("{ users { region { id } } }"), "");
        assert_eq!(named("{ users { salesQ1ByPrevious { id } } }"), "salesQ1");
        assert_eq!(named(r#"{ __type(name: "SalesQ1") { name } }"#), "salesQ1");
        assert_eq!(named(r#"query ($w: JSON) { a(where: $w) } {"w":{"stock":{"id":1}}}"#), "stock");
    }
}
