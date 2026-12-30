//! The actions abilities grant.

/// An action abilities grant, e.g. `"read"` or a variant of your own enum.
///
/// ```ignore
/// impl rumble::Action for MyAction {
///     fn name(&self) -> &str { "publish" }
/// }
/// ```
pub trait Action {
    fn name(&self) -> &str;
}

impl Action for &str {
    fn name(&self) -> &str {
        self
    }
}

impl Action for String {
    fn name(&self) -> &str {
        self
    }
}

/// One action or several, e.g. `"read"` or `["read", "update"]`.
pub trait Actions {
    fn names(self) -> Vec<String>;
}

impl<A: Action> Actions for A {
    fn names(self) -> Vec<String> {
        vec![self.name().to_string()]
    }
}

impl<A: Action, const N: usize> Actions for [A; N] {
    fn names(self) -> Vec<String> {
        self.iter().map(|a| a.name().to_string()).collect()
    }
}

impl<A: Action> Actions for Vec<A> {
    fn names(self) -> Vec<String> {
        self.iter().map(|a| a.name().to_string()).collect()
    }
}
