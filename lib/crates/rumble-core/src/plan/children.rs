//! Application filters of a planned read, which run after the statement.

use std::sync::Arc;

use toasty_core::schema::app::ModelId;

use super::{Child, Layout};
use crate::Error;
use crate::loader::{Related, Row};
use crate::session::Session;

impl Session {
    /// Runs the application filters of `model`, judging the rows before their
    /// columns are masked (as the level by level read does).
    pub(crate) async fn app_filter_unmasked(
        &self,
        model: ModelId,
        action: &str,
        rows: Vec<Row>,
    ) -> Result<Vec<Row>, Error> {
        let keep = self.unmasked_keep(model, action, &rows).await?;
        Ok(rows.into_iter().zip(keep).filter_map(|(r, k)| k.then_some(r)).collect())
    }

    async fn unmasked_keep(&self, model: ModelId, action: &str, rows: &[Row]) -> Result<Vec<bool>, Error> {
        if !self.shared.filters_reads(model, action) {
            return Ok(vec![true; rows.len()]);
        }

        let unmasked: Vec<Row> = rows.iter().map(|r| Row { hidden: None, ..r.clone() }).collect();
        let keep = self.app_filter_keep(model, &self.shared.read_actions(action), &unmasked).await?;
        Ok(keep.unwrap_or_else(|| vec![true; rows.len()]))
    }

    /// Runs the application filters of related rows, one call per relation
    /// for all parents, and pages what is left.
    pub(super) async fn filter_children(&self, layout: &Layout, mut rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        for child in &layout.relations {
            if !self.is_filtered(child) {
                continue;
            }

            let (children, owners) = take_children(&mut rows, &child.key);
            let keep = self.unmasked_keep(child.relation.target, &self.shared.read_action, &children).await?;
            let (children, owners): (Vec<Row>, Vec<usize>) =
                children.into_iter().zip(owners).zip(keep).filter_map(|(pair, k)| k.then_some(pair)).unzip();

            let children = Box::pin(self.filter_children(&child.layout, children)).await?;
            put_children(&mut rows, child, children, owners);
        }

        Ok(rows)
    }

    /// Whether an application filter applies to `child` or anything below it.
    fn is_filtered(&self, child: &Child) -> bool {
        self.shared.filters_reads(child.relation.target, &self.shared.read_action)
            || child.layout.relations.iter().any(|c| self.is_filtered(c))
    }
}

/// Takes the related rows under `key` out of all `rows`, with the position of
/// the row each belongs to.
fn take_children(rows: &mut [Row], key: &str) -> (Vec<Row>, Vec<usize>) {
    let mut children = Vec::new();
    let mut owners = Vec::new();
    for (i, row) in rows.iter_mut().enumerate() {
        let related = match row.related.remove(key) {
            Some(Related::Many(list)) => list,
            Some(Related::One(one)) => one.into_iter().collect(),
            None => vec![],
        };

        for c in related {
            owners.push(i);
            children.push(Arc::unwrap_or_clone(c));
        }
    }

    (children, owners)
}

/// The reverse of [`take_children`], after paging.
fn put_children(rows: &mut [Row], child: &Child, children: Vec<Row>, owners: Vec<usize>) {
    let mut grouped: Vec<Vec<Arc<Row>>> = vec![vec![]; rows.len()];
    for (row, owner) in children.into_iter().zip(owners) {
        grouped[owner].push(Arc::new(row));
    }

    for (row, group) in rows.iter_mut().zip(grouped) {
        let mut group = group.into_iter();
        let related = match &child.page {
            _ if !child.relation.many => Related::One(group.next()),
            Some(page) => Related::Many(group.skip(page.offset).take(page.limit).collect()),
            None => Related::Many(group.collect()),
        };

        row.related.insert(child.key.clone(), related);
    }
}
