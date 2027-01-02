//! Ability rules: who may do what on which rows and columns.
//!
//! Rules are registered once at startup ([`Registry`]) and sorted by model and
//! action (`Compiled`). Per request, the rules of a model and action are
//! resolved into one [`Resolved`]: the row filter, the row limit and which
//! columns each row may show.

mod missing;
mod registry;
mod resolve;
mod rule;

pub(crate) use missing::warnings as missing_rules;
pub(crate) use registry::{AiHidden, Compiled};
pub use registry::{Registry, RuleId};
pub use resolve::{ColumnAccess, Mask, MaskGroup, Resolved};
pub(crate) use resolve::{RequestAbilities, refuse_whole_enum};
pub(crate) use rule::Placed;
pub use rule::{
    AppFilter, BoxFuture, Caller, Ctx, DynamicRule, FilterRows, Grant, JointGrants, JointRule, ListLimit, Outcome, Rule,
};
