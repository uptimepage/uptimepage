//! Public-status page assembly + cache.
//!
//! Pure status-mapping rules + a single-flight cache + a live aggregator that
//! builds the page payload from PostgreSQL and ClickHouse.

pub mod access;
pub mod aggregator;
pub mod badge;
pub mod cache;
pub mod credit;
pub mod curation;
pub mod custom_domain_ask;
pub mod history;
pub mod incident_writer;
pub mod logo_storage;
pub mod outages;
pub mod overall_status;
pub mod publishing;
pub mod roster;
mod section_card;
pub mod source;
pub mod subscriber_dispatch;
pub mod subscriber_notice;
pub mod subscriber_planner;
pub mod subscriber_retry;
pub mod urls;
pub mod xml;

pub use aggregator::{AggregatorConfig, OrgAggregator};
pub use cache::{HistoryMarker, MarkerKind, PageCache, PageCacheError};

pub use incident_writer::{
    Closed, InMemoryIncidentStore, IncidentStore, IncidentWriter, IncidentWriterConfig,
    NewOpenIncident, OpenIncident, PgIncidentStore,
};
pub use logo_storage::LogoMime;
pub use source::{
    IncidentListQuery, MaintenanceListQuery, NoopPublicSource, OrgPublicSource, PublicSource,
};

use crate::i18n::Tr;

/// `"{name} Status"` in the page's language, unless the name already ends in
/// that word or in the English one.
pub fn status_title(name: &str, tr: Tr) -> String {
    let name = name.trim();
    let word = tr.t("status-word");
    if name.is_empty() {
        word
    } else if ends_in_word(name, &word) || ends_in_word(name, "status") {
        name.to_owned()
    } else {
        tr.t_args("status-title", [("name", name.into())])
    }
}

/// A word in a script written without spaces, as Chinese is, ends a name
/// whatever stands before it; a Latin one only after a non-letter.
fn ends_in_word(name: &str, word: &str) -> bool {
    let name = name
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    let word = word.to_lowercase();
    name.strip_suffix(&word).is_some_and(|before| {
        !before.ends_with(char::is_alphanumeric)
            || !word.starts_with(|c: char| c.is_ascii_alphanumeric())
    })
}

#[cfg(test)]
mod tests {
    use super::status_title;
    use crate::domain::Locale;
    use crate::i18n::Tr;

    #[test]
    fn status_title_does_not_repeat_a_trailing_status() {
        let title = |name| status_title(name, Tr::default());
        assert_eq!(title("Acme"), "Acme Status");
        assert_eq!(title(""), "Status");
        assert_eq!(title("  "), "Status");
        assert_eq!(title("Acme status"), "Acme status");
        assert_eq!(title("ACME STATUS "), "ACME STATUS");
        assert_eq!(title("Acme · Status"), "Acme · Status");
        assert_eq!(title("Acme Status."), "Acme Status.");
        assert_eq!(title("Acme (Status)"), "Acme (Status)");
        assert_eq!(title("Statuspage"), "Statuspage Status");
        assert_eq!(title("AcmeStatus"), "AcmeStatus Status");
    }

    #[test]
    fn a_chinese_title_takes_the_chinese_word_with_or_without_a_space() {
        let title = |name| status_title(name, Tr::new(Locale::ZhCn));
        assert_eq!(title("Acme"), "Acme 状态");
        assert_eq!(title(""), "状态");
        assert_eq!(title("阿克米状态"), "阿克米状态");
        assert_eq!(title("Acme 状态"), "Acme 状态");
        assert_eq!(title("Acme Status"), "Acme Status");
    }
}
