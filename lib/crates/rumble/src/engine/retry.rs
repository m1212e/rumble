//! Background work that goes on after a failure.

use std::time::Duration;

use crate::engine::{Error, ErrorReport};

/// The waits before trying again; each doubles the last.
const FIRST_WAIT: Duration = Duration::from_millis(250);
const LAST_WAIT: Duration = Duration::from_secs(30);

/// Waits longer after each failure in a row, and reports the same error of
/// every attempt once.
pub(crate) struct Retry {
    /// Names the work in the log.
    task: &'static str,

    report: Option<ErrorReport>,
    wait: Duration,

    /// What failed since the work last succeeded.
    failure: Option<String>,
}

impl Retry {
    pub fn new(task: &'static str, report: Option<ErrorReport>) -> Self {
        Self { task, report, wait: FIRST_WAIT, failure: None }
    }

    /// Whether this success follows a failure.
    pub fn succeeded(&mut self) -> bool {
        self.wait = FIRST_WAIT;
        self.failure.take().is_some()
    }

    /// Reports the failure; the time to wait before trying again.
    pub fn failed(&mut self, e: &Error) -> Duration {
        tracing::error!(error = %e, "{} failed", self.task);

        if self.failure.as_deref() != Some(e.message()) {
            if let Some(report) = &self.report {
                report(e);
            }

            self.failure = Some(e.message().to_owned());
        }

        let wait = self.wait;
        self.wait = (wait * 2).min(LAST_WAIT);
        wait
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn waits_longer_and_reports_an_error_once() {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let seen = reports.clone();
        let mut retry =
            Retry::new("feed", Some(Arc::new(move |e: &Error| seen.lock().unwrap().push(e.message().to_owned()))));

        assert!(!retry.succeeded());
        let waits: Vec<_> = (0..9).map(|_| retry.failed(&Error::new("down")).as_millis()).collect();
        assert_eq!(waits, [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]);

        assert!(retry.succeeded() && !retry.succeeded());
        assert_eq!(retry.failed(&Error::new("down")).as_millis(), 250);
        assert_eq!(*reports.lock().unwrap(), ["down", "down"]);
    }
}
