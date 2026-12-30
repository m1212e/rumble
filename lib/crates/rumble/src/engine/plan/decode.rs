//! Reads the JSON document a planned statement returns into rows.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value as Json;
use toasty_core::stmt::Value;

use super::{Layout, PlanError, Result};
use crate::engine::Error;
use crate::engine::abilities::Mask;
use crate::engine::loader::{Related, Row};
use crate::engine::meta::Meta;

/// The rows of the text the statement returned, read straight into rows
/// (no JSON tree in between).
pub(super) fn decode(meta: &Meta, layout: &Layout, text: &str) -> Result<Vec<Row>> {
    decode_rows(meta, layout, text).map_err(|e| PlanError::Unsupported(format!("decoding the planned result: {e}")))
}

/// [`decode`] of rows without relations, which nothing else reads instead.
pub(super) fn decode_flat(meta: &Meta, layout: &Layout, text: &str) -> Result<Vec<Row>> {
    decode_rows(meta, layout, text).map_err(|e| PlanError::Failed(Error::internal(format!("decoding a row: {e}"))))
}

fn decode_rows(meta: &Meta, layout: &Layout, text: &str) -> serde_json::Result<Vec<Row>> {
    use serde::de::DeserializeSeed;

    let mut de = serde_json::Deserializer::from_str(text);
    let rows = Rows { meta, layout }.deserialize(&mut de)?;
    de.end()?;
    Ok(rows)
}

/// One row of a statement without relations.
pub(super) fn decode_row(meta: &Meta, layout: &Layout, text: &str) -> Result<Row> {
    use serde::de::DeserializeSeed;

    OneRow { meta, layout }
        .deserialize(&mut serde_json::Deserializer::from_str(text))
        .map_err(|e| PlanError::Failed(Error::internal(format!("decoding a row: {e}"))))
}

struct Rows<'a> {
    meta: &'a Meta,
    layout: &'a Layout,
}

impl<'de> serde::de::DeserializeSeed<'de> for Rows<'_> {
    type Value = Vec<Row>;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<Vec<Row>, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Rows<'_> {
    type Value = Vec<Row>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a list of rows")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Vec<Row>, A::Error> {
        let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(row) = seq.next_element_seed(OneRow { meta: self.meta, layout: self.layout })? {
            rows.push(row);
        }

        Ok(rows)
    }
}

/// A to-one relation: a row or null.
struct MaybeRow<'a>(OneRow<'a>);

impl<'de> serde::de::DeserializeSeed<'de> for MaybeRow<'_> {
    type Value = Option<Row>;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<Option<Row>, D::Error> {
        d.deserialize_option(self)
    }
}

impl<'de> serde::de::Visitor<'de> for MaybeRow<'_> {
    type Value = Option<Row>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a row or null")
    }

    fn visit_none<E>(self) -> std::result::Result<Option<Row>, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> std::result::Result<Option<Row>, E> {
        Ok(None)
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<Option<Row>, D::Error> {
        use serde::de::DeserializeSeed;

        self.0.deserialize(d).map(Some)
    }
}

struct OneRow<'a> {
    meta: &'a Meta,
    layout: &'a Layout,
}

impl<'de> serde::de::DeserializeSeed<'de> for OneRow<'_> {
    type Value = Row;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<Row, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for OneRow<'_> {
    type Value = Row;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a row")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Row, A::Error> {
        use serde::de::Error as _;

        let layout = self.layout;
        let m = self.meta.model(layout.model);
        let mut values = vec![Value::Null; m.field_count];
        for index in &layout.columns {
            let c = m.column_by_index(*index).expect("a column");
            let json: Json = seq.next_element()?.unwrap_or(Json::Null);
            values[*index] = c
                .read_planned(self.meta, json)
                .map_err(|e| A::Error::custom(format!("`{}`: {}", c.name, e.message())))?;
        }

        let hidden = layout.mask.as_ref().map(|mask| read_hidden(&mut seq, mask)).transpose()?;
        let mut related = HashMap::with_capacity(layout.relations.len());
        for child in &layout.relations {
            let value = if child.relation.many {
                let rows = seq.next_element_seed(Rows { meta: self.meta, layout: &child.layout })?.unwrap_or_default();
                Related::Many(rows.into_iter().map(Arc::new).collect())
            } else {
                let row = seq.next_element_seed(MaybeRow(OneRow { meta: self.meta, layout: &child.layout }))?.flatten();
                Related::One(row.map(Arc::new))
            };

            related.insert(child.key.clone(), value);
        }

        // nothing else is expected; drain anything left to stay in sync
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(Row { model: layout.model, values, hidden, related })
    }
}

/// The columns the row hides, from whether it matched each group of `mask`.
fn read_hidden<'de, A: serde::de::SeqAccess<'de>>(
    seq: &mut A,
    mask: &Mask,
) -> std::result::Result<Vec<bool>, A::Error> {
    let mut hidden = mask.hidden_outside_groups();
    for group in &mask.groups {
        if seq.next_element::<Option<bool>>()?.flatten() == Some(true) {
            group.uncover(&mut hidden);
        }
    }

    Ok(hidden)
}
