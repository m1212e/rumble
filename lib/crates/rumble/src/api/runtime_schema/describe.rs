//! Finds the entities that a request needs: asks the app to describe those it names,
//! then those that their relations lead to.

use std::collections::{BTreeMap, BTreeSet};

use super::entity::{Entities, Entity};
use super::names::{Extent, Names};
use super::runtime::{MOST_TABLES, Runtime, refuse_more};
use super::{entity_types, grants::Granted, taken::SUFFIXES};
use crate::api::Error;
use crate::engine::Caller;
use crate::engine::graphql::{is_internal, lower_first, upper_first};

/// How many relations of entities can lead on from one another in a request. The app is
/// asked again at each.
const MOST_LEVELS: usize = 10;

/// The described ones by the names of their queries.
type Found = BTreeMap<String, Entity>;

impl Runtime {
    /// The entities that a request with these `names` needs, as its caller may see them.
    /// Tables are `granted` to the caller, whose names no entity takes.
    pub(super) async fn described(
        &self,
        names: &Names,
        granted: &Granted,
        caller: &Caller,
    ) -> Result<Vec<Entity>, Error> {
        let Some(app) = &self.schema.entities else { return Ok(vec![]) };
        let tables = self.names_of(granted);
        let (mut found, mut asked) = (Found::new(), BTreeSet::new());
        let mut next = self.may_be_entities(names, granted);
        for level in 0.. {
            if next.is_empty() {
                break;
            }

            refuse_more(MOST_TABLES, asked.len() + next.len())?;
            if level > MOST_LEVELS {
                return Err(Error::bad_request(format!("a request can follow {MOST_LEVELS} relations in a row")));
            }

            found.extend(self.ask_for(app, &next, caller).await?);
            asked.append(&mut next);

            let leads = |name: &String| match names.extent {
                // a word can lead on from every entity to the next, but no deeper than the request
                _ if names.all.contains(name) && level + 2 < names.depth => true,
                Extent::Named => false,
                Extent::Related(levels) => level < levels,
                // it has what was asked for
                Extent::Whole => false,
            };
            let relations = found.values().flat_map(|entity| &entity.relations).filter(|one| leads(&one.name));
            let targets = relations.map(|one| lower_first(&one.target));
            next = targets.filter(|name| !asked.contains(name) && !self.is_taken(name, &tables)).collect();
        }

        self.leave_out_clashes(&mut found, &tables);
        let there: BTreeSet<String> = found.keys().cloned().collect();
        let mut found: Vec<Entity> = found.into_values().collect();
        found.iter_mut().for_each(|one| one.relations.retain(|to| there.contains(&lower_first(&to.target))));
        Ok(found)
    }

    /// The root fields that are none of the app and of no table, and can so be those of
    /// an entity.
    pub(super) fn may_be_entities(&self, names: &Names, granted: &Granted) -> BTreeSet<String> {
        if self.schema.entities.is_none() {
            return BTreeSet::new();
        }

        let tables = self.names_of(granted);
        let unknown = names.roots.iter().filter(|name| !self.is_taken(name, &tables));
        // a field can be the count of one, or be called like it
        let both = unknown.flat_map(|name| [Some(name.as_str()), name.strip_suffix("Count")]);
        both.flatten().filter(|name| !name.is_empty()).map(lower_first).collect()
    }

    fn names_of(&self, granted: &Granted) -> BTreeSet<String> {
        granted.keys().filter_map(|table| self.name_of(table)).collect()
    }

    /// Whether a query of this name is one of rumble, of the app or of these `tables`.
    fn is_taken(&self, name: &str, tables: &BTreeSet<String>) -> bool {
        let stems = SUFFIXES.iter().filter_map(|suffix| name.strip_suffix(suffix));
        is_internal(name)
            || self.app.get().is_some_and(|app| app.outline.has_field(name))
            || stems.chain([name]).any(|name| tables.contains(name))
    }

    /// Those of these names that the app describes, without what the API can't have.
    async fn ask_for(&self, app: &Entities, names: &BTreeSet<String>, caller: &Caller) -> Result<Found, Error> {
        let spelled = names.iter().flat_map(|name| [name.clone(), upper_first(name)]).collect();
        let mut found = Found::new();
        for entity in app.describe(caller, spelled).await? {
            let name = lower_first(&entity.name);
            if !names.contains(&name) {
                continue;
            }

            match self.problem_of(&entity) {
                Some(problem) => self.tell(&[format!("the entity `{}` is left out: {problem}", entity.name)]),
                None => drop(found.insert(name, entity)),
            }
        }

        Ok(found)
    }

    /// The count of one entity can be called like another one, or like one of the
    /// `tables`. Tables come first, then the one with the count.
    fn leave_out_clashes(&self, found: &mut Found, tables: &BTreeSet<String>) {
        let counts: BTreeSet<String> = found.keys().map(|name| format!("{name}Count")).collect();
        let clashes = |name: &String| counts.contains(name) || tables.contains(&format!("{name}Count"));
        for (_, entity) in found.extract_if(.., |name, _| clashes(name)) {
            self.tell(&[format!(
                "the entity `{}` is left out: a query has its name or that of its count",
                entity.name
            )]);
        }
    }

    fn problem_of(&self, entity: &Entity) -> Option<String> {
        let owner = self.directory.read().unwrap().owner(&lower_first(&entity.name));
        owner.map(|owner| format!("{owner} has its name already")).or_else(|| entity_types::problem(entity))
    }
}
