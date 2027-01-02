//! Collects the rules at startup and sorts them by model and action.

use std::collections::HashMap;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use super::rule::{AppFilter, JointRule, Placed, Rule};
use crate::engine::Error;
use crate::engine::meta::{Meta, ModelMeta};

/// A model, and an action on it.
pub(crate) type Access = (ModelId, String);

/// Something registered for several actions of a model.
#[derive(Clone)]
struct Registered<T> {
    model: ModelId,
    actions: Vec<String>,
    entry: T,
}

/// What a model hides from AI callers.
#[derive(Clone, Debug)]
pub(crate) enum AiHidden<C> {
    Model,
    Columns(Vec<C>),
}

/// The one rule for several models.
#[derive(Clone)]
struct Joint {
    models: Vec<ModelId>,
    action: String,
    rule: JointRule,
}

/// Identifies a registered rule so a builder can refine it.
#[derive(Debug, Clone, Copy)]
pub struct RuleId(usize);

/// The rules and filters as hosts register them.
#[derive(Clone, Default)]
pub struct Registry {
    rules: Vec<Registered<Placed<Rule>>>,
    app_filters: Vec<Registered<AppFilter>>,
    joint: Option<Joint>,

    /// Columns by their names in the API.
    ai_hidden: Vec<(ModelId, AiHidden<String>)>,
}

impl Registry {
    pub fn allow(&mut self, model: ModelId, actions: Vec<String>) -> RuleId {
        let place = format!("ability number {}", self.rules.len() + 1).into();
        self.rules.push(Registered { model, actions, entry: Placed { place, of: Rule::Bare } });
        RuleId(self.rules.len() - 1)
    }

    pub fn set(&mut self, id: RuleId, rule: Rule) {
        self.rules[id.0].entry.of = rule;
    }

    /// Tells where in the host's code a rule is, e.g. `src/rules.ts:12:5`.
    pub fn place(&mut self, id: RuleId, place: &str) {
        self.rules[id.0].entry.place = place.into();
    }

    /// Has `rule` say who may do `action` with each of `models`, which have no
    /// other rules.
    pub fn joint(&mut self, models: Vec<ModelId>, action: &str, rule: JointRule) {
        self.joint = Some(Joint { models, action: action.to_owned(), rule });
    }

    /// Registers an application level filter for reads of `actions`.
    pub fn app_filter(&mut self, model: ModelId, actions: Vec<String>, filter: AppFilter) {
        self.app_filters.push(Registered { model, actions, entry: filter });
    }

    /// Hides `columns` of a model (or, with `None`, the whole model) from
    /// AI callers, whatever their other rules grant.
    pub fn hide_from_ai(&mut self, model: ModelId, columns: Option<Vec<String>>) {
        self.ai_hidden.push((model, columns.map_or(AiHidden::Model, AiHidden::Columns)));
    }

    /// Sorts what was registered, and refuses what contradicts itself.
    pub(crate) fn compile(&self, meta: &Meta, default_limit: Option<i64>) -> Result<Compiled, Error> {
        let access = self.compile_rules(meta)?;
        Ok(Compiled {
            app_filters: self.compile_app_filters(meta, &access)?,
            access,
            ai_hidden: self.compile_ai_hidden(meta)?,
            joint: self.joint.as_ref().map(|joint| joint.rule.clone()),
            default_limit,
        })
    }

    /// What AI callers may not see, with columns by their field index.
    fn compile_ai_hidden(&self, meta: &Meta) -> Result<HashMap<ModelId, AiHidden<usize>>, Error> {
        let mut out = HashMap::new();
        for (model, hidden) in &self.ai_hidden {
            let known = out.entry(*model).or_insert(AiHidden::Columns(vec![]));
            match hidden {
                AiHidden::Model => *known = AiHidden::Model,
                AiHidden::Columns(names) => {
                    let columns = columns_to_hide(meta.model(*model), names)?;
                    // a hidden model stays hidden
                    if let AiHidden::Columns(known) = known {
                        known.extend(columns);
                    }
                }
            }
        }

        Ok(out)
    }

    /// The filters per model and action. One that could never run is an error:
    /// whoever wrote it expects it to hide rows.
    fn compile_app_filters(
        &self,
        meta: &Meta,
        access: &HashMap<Access, AccessRules>,
    ) -> Result<HashMap<Access, Vec<AppFilter>>, Error> {
        let mut out: HashMap<Access, Vec<AppFilter>> = HashMap::new();
        for Registered { model, actions, entry: filter } in &self.app_filters {
            let name = &meta.model(*model).name;
            if actions.is_empty() {
                return Err(Error::new(format!("a filter of `{name}` needs an action")));
            }

            for action in actions {
                let of = (*model, action.clone());
                // without any rule, there are no rows to hide
                let has_rules = access.keys().any(|(allowed, _)| allowed == model);
                if has_rules && !access.contains_key(&of) {
                    let message = format!("a filter of `{name}` for \"{action}\" never runs: no ability allows that");
                    return Err(Error::new(message));
                }

                out.entry(of).or_default().push(filter.clone());
            }
        }

        Ok(out)
    }

    /// Whether everyone may do something with all rows of a model.
    #[cfg(feature = "runtime-schema")]
    pub(crate) fn is_open(&self, model: ModelId) -> bool {
        let of_model = self.rules.iter().filter(|rule| rule.model == model);
        of_model.map(|rule| &rule.entry.of).any(|rule| match rule {
            Rule::Bare => true,
            Rule::Static(grant) => grant.filter.is_none(),
            Rule::Dynamic(_) => false,
        })
    }

    /// The rules per model and action. An `allow` without conditions grants
    /// everything, so conditional rules next to it are an error: they would
    /// restrict nothing.
    fn compile_rules(&self, meta: &Meta) -> Result<HashMap<Access, AccessRules>, Error> {
        let mut out = HashMap::new();
        if let Some(Joint { models, action, .. }) = &self.joint {
            out.extend(models.iter().map(|model| ((*model, action.clone()), AccessRules::Joint)));
        }

        for Registered { model, actions, entry: rule } in &self.rules {
            for action in actions {
                let access = out.entry((*model, action.clone())).or_insert_with(|| match rule.of {
                    Rule::Bare => AccessRules::Unrestricted,
                    _ => AccessRules::Conditional(vec![]),
                });

                match (access, &rule.of) {
                    (AccessRules::Unrestricted, Rule::Bare) => {}
                    (AccessRules::Conditional(rules), Rule::Static(_) | Rule::Dynamic(_)) => rules.push(rule.clone()),
                    _ => return Err(conflicting_rules(&meta.model(*model).name, action)),
                }
            }
        }

        Ok(out)
    }
}

/// The field indices of the columns `names` hide from AI callers.
fn columns_to_hide(m: &ModelMeta, names: &[String]) -> Result<Vec<usize>, Error> {
    let to_hide = |name: &String| {
        let unknown = || Error::new(format!("unknown column `{name}` hidden from AI on `{}`", m.name));
        let column = m.column(name).ok_or_else(unknown)?;
        if m.primary_key.contains(&column.index) {
            return Err(Error::new(format!(
                "`{name}` is the primary key of `{}`: hide the whole model from AI instead",
                m.name
            )));
        }

        Ok(column.index)
    };

    names.iter().map(to_hide).collect()
}

fn conflicting_rules(model: &str, action: &str) -> Error {
    Error::new(format!(
        "`{model}` allows `{action}` both without and with conditions: the rule without conditions grants \
         everything, so the others have no effect. Remove one of them."
    ))
}

/// The registered rules and filters, sorted by model and action.
pub(crate) struct Compiled {
    pub access: HashMap<Access, AccessRules>,
    pub app_filters: HashMap<Access, Vec<AppFilter>>,
    pub ai_hidden: HashMap<ModelId, AiHidden<usize>>,

    /// Asked where the access is [`AccessRules::Joint`].
    pub joint: Option<JointRule>,

    /// What [`ListLimit::Default`](super::ListLimit::Default) stands for.
    pub default_limit: Option<i64>,
}

impl Compiled {
    /// The conditions known before any request: the model, where the rule is and
    /// which rows it grants.
    pub fn known_filters(&self) -> impl Iterator<Item = (ModelId, &str, &Expr)> {
        let conditional = self.access.iter().filter_map(|((model, _), access)| match access {
            AccessRules::Conditional(rules) => Some((*model, rules)),
            AccessRules::Unrestricted | AccessRules::Joint => None,
        });

        conditional.flat_map(|(model, rules)| {
            rules.iter().filter_map(move |rule| match &rule.of {
                Rule::Static(grant) => Some((model, &*rule.place, grant.filter.as_ref()?)),
                _ => None,
            })
        })
    }
}

/// The rules of a model and action.
#[derive(Clone)]
pub(crate) enum AccessRules {
    Unrestricted,
    Conditional(Vec<Placed<Rule>>),

    /// The one rule for several models says it.
    Joint,
}
