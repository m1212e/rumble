//! Embedded structs in conditions: those of several columns, compared as one
//! value, and the fields of those in a JSON column.

use toasty_core::driver::Capability;
use toasty_core::schema::{db, mapping};
use toasty_core::stmt::{Expr, Type, Value};

use super::paths::{column_in, field_in, scope_at};
use super::types::{is_json, literal, type_name};
use super::{Compiler, Part, Scope};
use crate::engine::Error;
use crate::engine::filter::FieldPath;
use crate::engine::plan::{Result, unsupported};

/// How a struct is compared.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Compare {
    Equal,
    Unequal,
}

impl Compiler<'_> {
    /// The struct at the end of `path` compared with a value, field by field.
    /// `None` when `path` leads to something else.
    pub(super) fn compare_struct(
        &mut self,
        path: &Expr,
        compare: Compare,
        value: &Value,
        scopes: &[Scope],
    ) -> Result<Option<String>> {
        let Some(FieldPath { nesting, steps }) = FieldPath::to_value(path) else { return Ok(None) };
        let model = scope_at(scopes, nesting)?.model;
        let (relations, column) = self.meta.split_path(model, &steps);
        let owner = relations.last().map_or(model, |r| r.target);
        let [index, inside @ ..] = column else { return Ok(None) };

        let field = &self.schema.mapping_for(owner).fields[*index];
        let Some((mapping::Field::Struct(compared), [])) = field_in(field, inside) else { return Ok(None) };
        if column_in(field, inside, Part::Value).is_some() {
            return Ok(None);
        }

        let row = self.reach(nesting, &steps, scopes)?;
        let condition = self.struct_condition(&row.scope, compared, compare, value)?;
        Ok(Some(row.asked(condition)))
    }

    /// Null where there is no struct, like a comparison of a column that is null.
    fn struct_condition(
        &mut self,
        scope: &Scope,
        compared: &mapping::FieldStruct,
        compare: Compare,
        value: &Value,
    ) -> Result<String> {
        let Value::Record(record) = value else { return unsupported("a struct compared with something else") };
        let fields = compared.fields.iter().zip(&record.fields).filter(|(field, _)| !field.is_relation());
        let parts = fields.map(|(field, value)| self.field_condition(scope, field, compare, value));
        let parts = parts.collect::<Result<Vec<_>>>()?;
        let condition = match compare {
            Compare::Equal if parts.is_empty() => "TRUE".into(),
            Compare::Unequal if parts.is_empty() => "FALSE".into(),
            Compare::Equal => format!("({})", parts.join(" AND ")),
            Compare::Unequal => format!("({})", parts.join(" OR ")),
        };

        Ok(match compared.presence {
            Some(presence) => {
                let presence = self.named(scope, self.schema.db.column(presence));
                format!("(CASE WHEN {presence} IS NOT NULL THEN {condition} END)")
            }
            None => condition,
        })
    }

    /// The condition on one field of a struct, where null equals null.
    fn field_condition(
        &mut self,
        scope: &Scope,
        field: &mapping::Field,
        compare: Compare,
        value: &Value,
    ) -> Result<String> {
        if value.is_null() {
            let Some(column) = column_in(field, &[], Part::Presence) else {
                return unsupported("a struct that is never null compared with null");
            };

            let column = self.named(scope, self.schema.db.column(column));
            return Ok(format!("{column} IS {}NULL", if compare == Compare::Equal { "" } else { "NOT " }));
        }

        let Some(column) = column_in(field, &[], Part::Value) else {
            return match field {
                mapping::Field::Struct(inner) => self.struct_condition(scope, inner, compare, value),
                _ => unsupported("an enum with data compared as a whole"),
            };
        };

        let column = self.schema.db.column(column);
        let cast = if is_json(&column.storage_ty) { "::jsonb" } else { "" };
        let value = self.param(value.clone(), Some(&column.storage_ty))?;
        let op = if compare == Compare::Equal { "=" } else { "<>" };
        Ok(format!("{}{cast} {op} {value}{cast}", self.named(scope, column)))
    }

    /// The field at the end of `steps` in a JSON column, `(main->'geo'->>'lat')`,
    /// and its type in SQL. `None` when `field` is no such column.
    pub(super) fn in_document(
        &self,
        scope: &Scope,
        field: &mapping::Field,
        steps: &[usize],
        part: Part,
    ) -> Result<Option<(String, db::Type)>> {
        let Some((mapping::Field::Primitive(column), inside @ [_, ..])) = field_in(field, steps) else {
            return Ok(None);
        };

        let Some(Type::Model(embedded)) = self.schema.mapping.document_column_ty(column.column) else {
            return Ok(None);
        };

        let fields: Vec<_> = self.schema.app.project_fields(*embedded, inside).collect();
        let keys: Vec<_> = fields.iter().filter_map(|f| f.name.app.as_deref()).map(literal).collect();
        let (Some(field), Some((last, before)), true) = (fields.last(), keys.split_last(), keys.len() == inside.len())
        else {
            return unsupported("a path that leads out of a JSON column");
        };

        let mut sql = self.named(scope, self.schema.db.column(column.column));
        before.iter().for_each(|key| sql.push_str(&format!("->{key}")));
        sql.push_str(&format!("->>{last}"));

        // null in JSON is null here as well
        if matches!(part, Part::Presence) {
            return Ok(Some((format!("({sql})"), db::Type::Text)));
        }

        let ty =
            db::Type::from_app(field.expr_ty(), None, &Capability::POSTGRESQL.storage_types).map_err(Error::from)?;
        let (false, Some(name)) = (matches!(ty, db::Type::List(_)), type_name(&ty)) else {
            return unsupported("a list or a struct in a JSON column, compared as a whole");
        };

        Ok(Some((format!("({sql})::{name}"), ty)))
    }
}
