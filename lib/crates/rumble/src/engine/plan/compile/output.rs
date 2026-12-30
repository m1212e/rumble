//! The columns of a statement, as text the engine reads back exactly.

use toasty_core::schema::db;
use toasty_core::schema::mapping;
use toasty_core::stmt::{Type, Value};

use super::paths::{Part, column_in};
use super::types::literal;
use super::{Compiler, Scope};
use crate::engine::meta::{ColumnMeta, EmbeddedMeta, EmbeddedShape, ScalarKind};
use crate::engine::plan::{Result, unsupported};
use crate::engine::value::text::TextType;

impl Compiler<'_> {
    /// The SQL of a column value as the engine reads it (see
    /// [`ColumnMeta::read_planned`]).
    pub(in crate::engine::plan) fn output(&self, scope: &Scope, c: &ColumnMeta) -> Result<String> {
        self.output_of(scope, &self.schema.mapping_for(scope.model).fields[c.index], c)
    }

    /// [`output`](Self::output) of a column or a field of an embedded struct,
    /// kept as `field` says.
    fn output_of(&self, scope: &Scope, field: &mapping::Field, c: &ColumnMeta) -> Result<String> {
        if let ScalarKind::Embedded(i) = c.kind {
            let field = (0..c.wrapped).try_fold(field, |field, _| field.as_struct()?.fields.first());
            return self.output_embedded(scope, field, &self.meta.embedded[i]);
        }

        let Some(column) = column_in(field, &[], Part::Value) else {
            return unsupported("a field that is not one column");
        };

        let column = self.schema.db.column(column);
        let sql = self.named(scope, column);
        if !decodable(&c.ty) {
            return unsupported(format!("column type {:?}", c.ty));
        }

        let or_null = |f: String, x: &str| format!("CASE WHEN {x} IS NULL THEN NULL ELSE {f} END");

        Ok(match &column.storage_ty {
            db::Type::List(item) => match as_text(item, "x")? {
                Some(f) => {
                    let item = or_null(f, "x");
                    let items =
                        format!("ARRAY(SELECT {item} FROM unnest({sql}) WITH ORDINALITY AS u(x, o) ORDER BY o)");

                    or_null(items, &sql)
                }
                None => sql,
            },
            storage => match as_text(storage, &sql)? {
                Some(f) => or_null(f, &sql),
                None => sql,
            },
        })
    }

    /// The fields of an embedded struct as an array. For an enum with data, the
    /// variant and then its fields, or the variant alone when it has none.
    fn output_embedded(
        &self,
        scope: &Scope,
        field: Option<&mapping::Field>,
        embedded: &EmbeddedMeta,
    ) -> Result<String> {
        let named = |id| self.named(scope, self.schema.db.column(id));
        let outputs = |fields: &[mapping::Field], columns: &[ColumnMeta]| {
            columns.iter().map(|c| self.output_of(scope, &fields[c.index], c)).collect::<Result<Vec<_>>>()
        };

        match (field, &embedded.shape) {
            (Some(mapping::Field::Struct(s)), EmbeddedShape::Struct(columns)) => {
                let fields = json_array(&outputs(&s.fields, columns)?);

                Ok(match s.presence {
                    Some(presence) => format!("CASE WHEN {} IS NULL THEN NULL ELSE {fields} END", named(presence)),
                    None => fields,
                })
            }
            (Some(mapping::Field::Enum(e)), EmbeddedShape::Enum { variants, .. }) => {
                let stored = named(e.discriminant.column);
                let mut cases = String::new();
                for v in variants {
                    let Some(mapped) = e.variants.iter().find(|m| m.discriminant == v.stored) else {
                        return unsupported("a variant without columns");
                    };

                    let items = [vec![stored.clone()], outputs(&mapped.fields, &v.fields)?].concat();
                    cases.push_str(&format!(
                        " WHEN {stored} = {} THEN {}",
                        stored_literal(&v.stored)?,
                        json_array(&items)
                    ));
                }

                Ok(format!("CASE{cases} ELSE to_json({stored}) END"))
            }
            // in a JSON column, as Toasty wrote it
            (Some(mapping::Field::Primitive(p)), EmbeddedShape::Struct(_)) => Ok(named(p.column)),
            _ => unsupported(format!("the embedded type `{}`", embedded.name)),
        }
    }
}

/// The stored value of an enum variant.
fn stored_literal(value: &Value) -> Result<String> {
    match value {
        Value::I64(n) => Ok(n.to_string()),
        Value::String(s) => Ok(literal(s)),
        other => unsupported(format!("the enum variant {other:?}")),
    }
}

/// The SQL reading `x`, a value of a type JSON has no form of its own for, as
/// text. `None` for types that go into JSON as they are.
fn as_text(storage: &db::Type, x: &str) -> Result<Option<String>> {
    let name = match storage {
        db::Type::Custom(name) => name.as_str(),
        db::Type::Numeric(_) | db::Type::Json | db::Type::Jsonb | db::Type::Document { .. } => "",
        // Postgres breaks base64 into lines
        db::Type::Blob | db::Type::Binary(_) => {
            return Ok(Some(format!("translate(encode({x}, 'base64'), E'\\n', '')")));
        }
        _ => return Ok(None),
    };

    Ok(Some(match name {
        "timestamp" => iso(x),
        "timestamptz" => iso(&format!("({x} AT TIME ZONE 'UTC')")),
        // as pg-types reads them
        "point" => format!("jsonb_build_object('x', ({x})[0], 'y', ({x})[1])::text"),
        "circle" => {
            format!("jsonb_build_object('x', (center({x}))[0], 'y', (center({x}))[1], 'radius', radius({x}))::text")
        }
        "bytea" => return unsupported("column type bytea"),
        // json, dates, times, enums, inet...: their text as the wire protocol
        // sends it (`::text` differs, e.g. for inet)
        _ => format!("format('%s', {x})"),
    }))
}

/// The SQL of a timestamp (without time zone) as ISO 8601 text, like the JS
/// driver reads it: years outside 1 to 9999 with a sign and six digits, and
/// `infinity` as it is. Microseconds only when there are some.
fn iso(x: &str) -> String {
    let rest = r#"-MM-DD"T"HH24:MI:SS.US"Z""#;
    format!(
        "CASE WHEN {x} >= '0001-01-01' AND {x} < '10000-01-01' \
         THEN replace(to_char({x}, 'YYYY{rest}'), '000Z', 'Z') \
         WHEN isfinite({x}) THEN to_char(extract(year FROM {x}) + ({x} < '0001-01-01')::int, 'FMSG000000') \
         || replace(to_char({x}, '{rest}'), '000Z', 'Z') ELSE {x}::text END"
    )
}

/// Column types read back from JSON exactly.
fn decodable(ty: &Type) -> bool {
    match ty {
        Type::List(inner) => decodable(inner),
        Type::String
        | Type::Bool
        | Type::I8
        | Type::I16
        | Type::I32
        | Type::I64
        | Type::U8
        | Type::U16
        | Type::U32
        | Type::U64
        | Type::F32
        | Type::F64 => true,
        ty => TextType::of(ty).is_some(),
    }
}

/// `json_build_array` takes at most 100 arguments: longer rows are built
/// from pieces.
pub(in crate::engine::plan) fn json_array(items: &[String]) -> String {
    if items.is_empty() {
        return "'[]'::json".into();
    }

    // json, not jsonb: Postgres builds json as text, several times faster
    if items.len() <= 90 {
        return format!("json_build_array({})", items.join(", "));
    }

    let parts =
        items.chunks(90).map(|c| format!("jsonb_build_array({})", c.join(", "))).collect::<Vec<_>>().join(" || ");

    format!("({parts})::json")
}
