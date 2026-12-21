//! The rules a tab's text and statements are judged by, as far as the app knows its server:
//! [`Rules`], one answer per question whatever the engine.

use super::{Expected, ServerFacts};
use crate::driver::ExplainFormat;
use crate::sql::dialect::{Dialect, Language};
use crate::sql::risk::Classifier;
use crate::sql::risk::mysql::Judged;
use std::sync::Arc;

/// The language of a tab bound to no profile: PostgreSQL's, for highlighting only (nothing runs
/// without a profile).
pub const UNBOUND_TAB_DIALECT: Dialect = Dialect::Postgres;

/// The plan format of a tab bound to no profile: PostgreSQL's, as its language
/// ([`UNBOUND_TAB_DIALECT`]); a plan asked for asks for a connection first.
pub const UNBOUND_TAB_PLAN: ExplainFormat = ExplainFormat::PostgresJson;

/// What the app knows of the server a tab's text is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rules {
    /// The tab is bound to no profile (or to one that is not there any more).
    Unbound,
    /// The profile is known, but no session of it said what its server is. Text is judged by
    /// the pre-connect judge: in `last`, the language a session of the profile last said (the
    /// tab's own, else the profile's), when it is of an engine the profile `expected`, else in
    /// `driver`, the language the profile's driver offers before any server answered.
    Expected { expected: Expected, last: Option<Language>, driver: Language },
    /// A session of the profile said what its server is (`facts`, of the session that is open
    /// now), and the text is read in `language`, chosen as before the server answered.
    Server { facts: Arc<ServerFacts>, language: Language },
}

/// Whether two sessions of a profile that expects `expected`, judged on `judged`, may judge
/// statement `sql` differently: what it risks, where it runs on a session that commits by hand,
/// or whether it is refused for MariaDB's own executable comments. Only a family's sessions may
/// (one reaches MySQL, another MariaDB, or they start in another sql mode); every other engine
/// reads its text one way.
pub fn sessions_may_differ(expected: &Expected, judged: Judged, sql: &str) -> bool {
    let Expected::Family { family, .. } = expected else { return false };
    let m_bang = crate::sql::lexer::mysql::has_m_bang(sql);
    let mut verdicts = family.iter().flat_map(|e| {
        let risk = e.spec().risk;
        e.spec().language.sql_dialect().into_iter().flat_map(super::mysql_family::session_readings).map(move |d| {
            let mut c = risk.new_classifier(Language::Sql(d), judged);
            (c.classify(sql), c.tx_step(sql), m_bang && risk.refuses_m_bang(judged))
        })
    });
    let Some(first) = verdicts.next() else { return false };
    verdicts.any(|v| v != first)
}

impl Rules {
    /// The language the tab's text is read in.
    pub fn language(&self) -> Language {
        match self {
            Rules::Unbound => Language::Sql(UNBOUND_TAB_DIALECT),
            Rules::Expected { expected, last, driver } => {
                last.filter(|l| expected.admits(l.engine())).unwrap_or(*driver)
            }
            Rules::Server { language, .. } => *language,
        }
    }

    /// A fresh classifier of the tab's text ([`Rules::language`]), with nothing prepared, judged
    /// on the engines [`Rules::judged`] says.
    pub fn classifier(&self) -> Classifier {
        let lang = self.language();
        lang.engine().spec().risk.new_classifier(lang, self.judged())
    }

    /// [`Rules::classifier`], judged on both engines of the family when `at_least` says so
    /// even if the facts it has do not (what another session of the same connection found).
    pub fn classifier_at_least(&self, at_least: Judged) -> Classifier {
        let lang = self.language();
        let judged = match (self.judged(), at_least) {
            (Judged::Own, Judged::Own) => Judged::Own,
            (Judged::WithSibling, _) | (_, Judged::WithSibling) => Judged::WithSibling,
        };
        lang.engine().spec().risk.new_classifier(lang, judged)
    }

    /// On which engines' rules the tab's text is judged: both of the family when the server's
    /// reports name two engines ([`ServerFacts::judged`]), else its own (also before any server
    /// said what it is).
    pub fn judged(&self) -> Judged {
        match self {
            Rules::Server { facts, .. } => facts.judged(),
            Rules::Unbound | Rules::Expected { .. } => Judged::Own,
        }
    }
}
