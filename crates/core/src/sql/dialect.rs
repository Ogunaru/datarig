//! Which language a tab's text is written in. The SQL tools (lexing, splitting, completion,
//! formatting, quoting, the risk classifier) pick their rules from it; an engine says which one
//! its sessions start in (`engine::EngineSpec::language`), a session which one it speaks.
//!
//! A dialect holds what each tool needs to know about it: its keywords, the search path a
//! session starts with ([`Dialect::default_path`]), the comment markers the editor writes and
//! strips and the `sqlformat` dialect it is laid out as. How a statement's plan is asked for
//! is the plan format's (`driver::ExplainFormat`), not the dialect's.
//!
//! A dialect also says how names and strings are written in its SQL ([`Dialect::quote_ident`],
//! [`Dialect::quote_literal`]) and how the server reads a name back ([`Dialect::fold`],
//! [`Dialect::unquote`]): every piece of SQL the app writes, and every name it reads out of
//! SQL text, goes through these.

use super::{ident, lexer};
use crate::engine::EngineId;

/// The SQL dialect a tab's text is in. An exhaustive `match` makes every tool decide what to do
/// with each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Dialect {
    #[default]
    Postgres,
    /// MySQL, read as a session in that sql mode reads it.
    MySql(MySqlMode),
    /// MariaDB, read as a session in that sql mode reads it. Its text is read with MySQL's
    /// rules (the same quotes, strings, keywords and comments).
    MariaDb(MySqlMode),
    /// SQLite, read as the library reads it: one way, with no mode of the session's.
    Sqlite,
    /// SQL Server (T-SQL), read as a session with the options the app sets at connect reads it
    /// (`QUOTED_IDENTIFIER ON`): one way.
    Mssql,
}

/// What of a MySQL or MariaDB session changes how its text is read and how strings are written:
/// parts of its `sql_mode`, and whether its server reads dollar quotes. Which engine the server
/// is, is the dialect's ([`Dialect::MySql`], [`Dialect::MariaDb`]). The default is a default
/// MySQL 8.0 server's: `"x"` is a string, a backslash escapes the next character in a string,
/// and `$$` is no quote.
///
/// Until a session says otherwise, text is read in the default mode. On a session whose mode
/// differs, a string the app writes ([`Dialect::quote_literal`]) is read otherwise (under
/// `NO_BACKSLASH_ESCAPES` a backslash written doubled stays doubled), and statements may be cut
/// elsewhere. So a MySQL driver must give the dialect the mode its session has before the app
/// writes or splits SQL for it, and again whenever it changes: MySQL's client reads
/// `NO_BACKSLASH_ESCAPES` from the server's status flags after every statement, as a `SET
/// sql_mode` the user runs changes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct MySqlMode {
    /// `ANSI_QUOTES`: `"x"` is a quoted name, not a string.
    pub ansi_quotes: bool,
    /// `NO_BACKSLASH_ESCAPES`: a backslash in a string is an ordinary character.
    pub no_backslash_escapes: bool,
    /// Whether the server reads dollar quotes (`$$…$$`, `$tag$…$tag$`): MySQL's client asks it
    /// with `select $$` (a syntax error there means yes: MySQL 8.4 and 9.x; 8.0 reads `$$` as a
    /// name) and then does not end a statement inside one.
    pub dollar_quotes: DollarQuotes,
    /// `IGNORE_SPACE`: blanks (not comments) may come between a built-in's name and its `(`.
    /// Without it, the server reads a call of some built-ins written so as a stored function's
    /// (`risk::mysql::MYSQL_TIGHT_CALLS`), so off (the default) is the reading that refuses more.
    pub ignore_space: bool,
    /// The session's client character set is not one in which the lexer reads the text as the
    /// server does (any set other than UTF-8, or one not known: see
    /// `risk::mysql::reads_as_lexed`). Its text is not read: every statement asks
    /// (`risk::Danger::ClientCharset`), the app repeats none, and a text is not split
    /// (`split::split_in`: all of it is one statement, which the server refuses when it holds
    /// several, as the app never asks for several statements in one).
    pub foreign_charset: bool,
}

/// Whether a MySQL session's server reads dollar quotes ([`MySqlMode::dollar_quotes`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum DollarQuotes {
    /// `$$` is no quote (MySQL before 8.1, MariaDB): the default.
    #[default]
    NotRead,
    /// `$$…$$` and `$tag$…$tag$` are quotes: a statement does not end inside one.
    Read,
    /// The server's own reports disagree on it (its greeting and its `VERSION()` line, one of
    /// a server that reads them, the other of one that does not). Text is lexed as with
    /// [`DollarQuotes::NotRead`]; the classifier reads it both ways, and the driver sends no
    /// text that could open one (`sql::lexer::mysql::has_dollar_opener`).
    NotKnown,
}

impl Dialect {
    /// Whether the session's client character set is one the app does not read as the server
    /// does ([`MySqlMode::foreign_charset`]); never in a dialect without one of its own.
    pub fn foreign_charset(self) -> bool {
        match self {
            Self::MySql(m) | Self::MariaDb(m) => m.foreign_charset,
            Self::Postgres | Self::Sqlite | Self::Mssql => false,
        }
    }

    /// The engine whose text this is.
    pub fn engine(self) -> EngineId {
        match self {
            Self::Postgres => EngineId::Postgres,
            Self::MySql(_) => EngineId::MySql,
            Self::MariaDb(_) => EngineId::MariaDb,
            Self::Sqlite => EngineId::Sqlite,
            Self::Mssql => EngineId::SqlServer,
        }
    }

    /// The character the app quotes an identifier with (PostgreSQL: `"`). Inside a quoted name
    /// it is written twice (SQL Server: `[`, closed by `]`, which is written twice).
    pub fn ident_quote(self) -> char {
        match self {
            Self::Postgres | Self::Sqlite => '"',
            Self::MySql(_) | Self::MariaDb(_) => '`',
            Self::Mssql => '[',
        }
    }

    /// Every character an identifier may be quoted with when it is read (PostgreSQL: `"` only;
    /// MySQL: `` ` ``, and `"` under `ANSI_QUOTES`; a dialect may accept more than the one it
    /// writes with, [`Dialect::ident_quote`]; SQLite: `"`, `` ` `` and `[`, closed by `]`; SQL
    /// Server: `[`, closed by `]`, and `"` under `QUOTED_IDENTIFIER ON`, which the app sets).
    pub fn ident_quotes(self) -> &'static [char] {
        match self {
            Self::Postgres => &['"'],
            Self::Sqlite => &['"', '`', '['],
            Self::Mssql => &['[', '"'],
            Self::MySql(m) | Self::MariaDb(m) if m.ansi_quotes => &['`', '"'],
            Self::MySql(_) | Self::MariaDb(_) => &['`'],
        }
    }

    /// The quote character `token` opens with, if it opens a quoted identifier
    /// ([`Dialect::ident_quotes`]).
    pub fn opening_quote(self, token: &str) -> Option<char> {
        token.chars().next().filter(|c| self.ident_quotes().contains(c))
    }

    /// Whether `name` must be quoted to be read back as that same name: it is not what the
    /// server folds a bare name to, or it is a keyword that cannot stand bare
    /// (PostgreSQL: [`ident::needs_quotes`]; MySQL: [`ident::mysql::needs_quotes`]). SQLite:
    /// always, as a bare keyword may be read as the keyword ([`ident::sqlite`]); SQL Server too,
    /// in brackets ([`ident::mssql`]).
    pub fn needs_quotes(self, name: &str) -> bool {
        match self {
            Self::Postgres => ident::needs_quotes(name),
            Self::MySql(_) | Self::MariaDb(_) => ident::mysql::needs_quotes(name),
            Self::Sqlite | Self::Mssql => true,
        }
    }

    /// `name` as SQL: bare when that reads back as the same name ([`Dialect::needs_quotes`]),
    /// else quoted ([`Dialect::force_quote_ident`]): `Mixed Col` → `"Mixed Col"`.
    pub fn quote_ident(self, name: &str) -> String {
        if self.needs_quotes(name) { self.force_quote_ident(name) } else { name.to_string() }
    }

    /// `name` as SQL, always quoted (any name, any case, keywords), the quote character
    /// doubled inside: `Order "Items"` → `"Order ""Items"""` (MySQL: `` `Order "Items"` ``).
    pub fn force_quote_ident(self, name: &str) -> String {
        match self {
            Self::Postgres => format!("\"{}\"", name.replace('"', "\"\"")),
            Self::MySql(_) | Self::MariaDb(_) => format!("`{}`", name.replace('`', "``")),
            Self::Sqlite => ident::sqlite::quote_ident(name),
            Self::Mssql => ident::mssql::quote_ident(name),
        }
    }

    /// `s` as a string literal. PostgreSQL: `'…'` with `'` doubled, or, when `s` holds a
    /// backslash, `E'…'` with `'` and the backslash doubled, so that it reads the same whatever
    /// `standard_conforming_strings` is (a plain string reads a backslash as an escape when it is
    /// off). MySQL: `'` doubled, and (unless `NO_BACKSLASH_ESCAPES`, see [`MySqlMode`]) a
    /// backslash doubled and a NUL written `\0`, as the server reads a backslash as an escape.
    /// SQL Server: `N'…'`, `'` doubled, so that no character is lost to a code page.
    pub fn quote_literal(self, s: &str) -> String {
        match self {
            Self::Postgres if s.contains('\\') => {
                return format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''"));
            }
            Self::Mssql => return ident::mssql::quote_literal(s),
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite => {}
        }
        let open = LiteralOpen { prefix: 0, quote: '\'', backslash: self.backslash_strings() };
        format!("'{}'", self.literal_body(s, open))
    }

    /// A backslash escapes the next character in a plain `'…'` string (MySQL unless
    /// `NO_BACKSLASH_ESCAPES`; in PostgreSQL only with `standard_conforming_strings = off`,
    /// which [`Dialect::quote_literal`] writes around; never in SQLite and SQL Server).
    fn backslash_strings(self) -> bool {
        match self {
            Self::Postgres | Self::Sqlite | Self::Mssql => false,
            Self::MySql(m) | Self::MariaDb(m) => !m.no_backslash_escapes,
        }
    }

    /// The characters a string literal may be quoted with (PostgreSQL: `'`; MySQL: `'`, and
    /// `"` unless `ANSI_QUOTES` makes it a name's quote; SQLite and SQL Server: `'`).
    pub fn string_quotes(self) -> &'static [char] {
        match self {
            Self::Postgres | Self::Sqlite | Self::Mssql => &['\''],
            Self::MySql(m) | Self::MariaDb(m) if m.ansi_quotes => &['\''],
            Self::MySql(_) | Self::MariaDb(_) => &['\'', '"'],
        }
    }

    /// How string literal `token` (a lexer's string token) opens, when it holds a plain value:
    /// its prefix, its quote and whether a backslash escapes in it. `before` is the text right
    /// before the token. `None` for the strings that hold no such value: bit and hex strings
    /// (`B'…'`, `X'…'`), PostgreSQL's Unicode escapes (`U&'…'`), dollar quotes, and anything
    /// that is not a string. PostgreSQL: `'…'` and `N'…'` (no backslash escapes), `E'…'`
    /// (backslash escapes). MySQL: `'…'`, `"…"` (without `ANSI_QUOTES`) and `N'…'`, a backslash
    /// escaping unless `NO_BACKSLASH_ESCAPES`. SQLite: `'…'` only, without backslash escapes.
    /// SQL Server: `'…'` and `N'…'`, without backslash escapes.
    pub fn literal_open(self, before: &str, token: &str) -> Option<LiteralOpen> {
        let mut chars = token.chars();
        let first = chars.next()?;
        let (prefix, quote) = if self.string_quotes().contains(&first) {
            (0, first)
        } else {
            (first.len_utf8(), chars.next().filter(|&q| q == '\'')?)
        };
        let backslash = match (prefix, first.to_ascii_uppercase()) {
            (0, _) => self.backslash_strings(),
            (_, 'N') => match self {
                Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Mssql => self.backslash_strings(),
                Self::Sqlite => return None,
            },
            (_, 'E') => match self {
                Self::Postgres => true,
                Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => return None,
            },
            _ => return None,
        };
        // PostgreSQL's `U&'…'` is `U`, `&` and a string to the lexer.
        let postgres = match self {
            Self::Postgres => true,
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => false,
        };
        if postgres
            && prefix == 0
            && let Some(rest) = before.strip_suffix('&')
            && rest.ends_with(['U', 'u'])
            && !rest[..rest.len() - 1].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            return None;
        }
        Some(LiteralOpen { prefix, quote, backslash })
    }

    /// `s` written inside a string literal that opens as `open` (without its quotes): its
    /// quote doubled, and with backslash escapes a backslash doubled and a NUL written `\0`.
    /// [`Dialect::quote_literal`] is a plain literal's.
    pub fn literal_body(self, s: &str, open: LiteralOpen) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                c if c == open.quote => {
                    out.push(c);
                    out.push(c);
                }
                '\\' if open.backslash => out.push_str("\\\\"),
                '\0' if open.backslash => out.push_str("\\0"),
                c => out.push(c),
            }
        }
        out
    }

    /// The value the text `body` between the quotes of a literal that opens as `open` stands
    /// for: a doubled quote is one, and with backslash escapes each escape is its character
    /// (PostgreSQL's `E'…'`: `\n`, `\t`, octal, `\x`, `\u` and the others; MySQL's: `\0`, `\n`,
    /// `\Z`, … and `\%`, `\_` kept as written). Lenient: an escape cut short (a literal being
    /// typed) is kept as written.
    pub fn unescape_literal_body(self, body: &str, open: LiteralOpen) -> String {
        let mut out = String::with_capacity(body.len());
        let mut chars = body.chars().peekable();
        while let Some(c) = chars.next() {
            if c == open.quote {
                out.push(c);
                if chars.peek() == Some(&c) {
                    chars.next();
                }
            } else if c == '\\' && open.backslash {
                let Some(e) = chars.next() else {
                    out.push(c);
                    break;
                };
                match self {
                    Self::Postgres => unescape_pg(e, &mut chars, &mut out),
                    Self::MySql(_) | Self::MariaDb(_) => match e {
                        '0' => out.push('\0'),
                        'b' => out.push('\x08'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'Z' => out.push('\x1a'),
                        '%' | '_' => {
                            out.push('\\');
                            out.push(e);
                        }
                        e => out.push(e),
                    },
                    // No backslash escapes: never asked.
                    Self::Sqlite | Self::Mssql => {
                        out.push(c);
                        out.push(e);
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// The value string literal `token` holds ([`Dialect::literal_open`], with nothing before
    /// it), `None` unless it is such a literal and closed.
    pub fn unquote_literal(self, token: &str) -> Option<String> {
        let open = self.literal_open("", token)?;
        let body = token.get(open.prefix + open.quote.len_utf8()..)?.strip_suffix(open.quote)?;
        // The last quote must close it: not one half of a doubled quote, nor escaped.
        let lexed = super::lexer::lex_in(&format!("{token} "), self);
        lexed.first().filter(|t| t.end == token.len())?;
        Some(self.unescape_literal_body(body, open))
    }

    /// The dialect of the SQL a server shows of its own (a check's condition, a column's
    /// type): MySQL writes it as its default mode reads it (a quote in a string escaped `\'`,
    /// names in backticks), whatever the session's mode.
    pub fn printed(self) -> Self {
        match self {
            Self::Postgres => Self::Postgres,
            Self::MySql(_) => Self::MySql(MySqlMode::default()),
            Self::MariaDb(_) => Self::MariaDb(MySqlMode::default()),
            Self::Sqlite => Self::Sqlite,
            Self::Mssql => Self::Mssql,
        }
    }

    /// The dialect a column default `sql` the driver wrote in this dialect is read in: MySQL's
    /// and MariaDB's expression default (the driver puts it in parentheses) is the server's own
    /// text, in its default mode ([`Dialect::printed`]); a literal one the driver wrote in the
    /// session's mode. PostgreSQL's, SQLite's and SQL Server's are read as they are.
    pub fn default_reading(self, sql: &str) -> Self {
        match self {
            Self::Postgres | Self::Sqlite | Self::Mssql => self,
            Self::MySql(_) | Self::MariaDb(_) if sql.trim_start().starts_with('(') => self.printed(),
            Self::MySql(_) | Self::MariaDb(_) => self,
        }
    }

    /// The same engine's dialect read in sql mode `mode` (PostgreSQL, SQLite and SQL Server have
    /// no such mode: itself).
    pub fn with_mode(self, mode: MySqlMode) -> Self {
        match self {
            Self::Postgres => Self::Postgres,
            Self::Sqlite => Self::Sqlite,
            Self::Mssql => Self::Mssql,
            Self::MySql(_) => Self::MySql(mode),
            Self::MariaDb(_) => Self::MariaDb(mode),
        }
    }

    /// Every way a session in this dialect may read filter text `text`, the session's own
    /// first: PostgreSQL's plain strings with a backslash also as `standard_conforming_strings
    /// = off` reads them; MySQL's and MariaDB's text also in each other sql mode that reads it
    /// differently (`risk::mysql::other_readings`). SQLite and SQL Server read text one way
    /// only.
    pub fn filter_readings(self, text: &str) -> Vec<lexer::Lexing> {
        let mut out = vec![lexer::Lexing::In(self)];
        match self {
            Self::Postgres => {
                if text.contains('\\') {
                    out.push(lexer::Lexing::BackslashStrings);
                }
            }
            Self::MySql(mode) | Self::MariaDb(mode) => {
                let others = super::risk::mysql::other_readings(text, mode);
                out.extend(others.into_iter().map(|m| lexer::Lexing::In(self.with_mode(m))));
            }
            Self::Sqlite | Self::Mssql => {}
        }
        out
    }

    /// Whether two names as the server reads them (unquoted, bare ones folded by [`Self::fold`])
    /// are one name: exactly in PostgreSQL, whose quoted names keep their case; elsewhere
    /// whatever their ASCII case, as the default collations and alias rules take them.
    pub fn same_name(self, a: &str, b: &str) -> bool {
        match self {
            Self::Postgres => a == b,
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => a.eq_ignore_ascii_case(b),
        }
    }

    /// The schema of a database file's own tables, where the engine names one (SQLite's `main`).
    pub fn file_schema(self) -> Option<&'static str> {
        match self {
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Mssql => None,
            Self::Sqlite => Some("main"),
        }
    }

    /// The schema temporary tables live in, where they have one of their own (SQLite's `temp`).
    pub fn temp_schema(self) -> Option<&'static str> {
        match self {
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Mssql => None,
            Self::Sqlite => Some("temp"),
        }
    }

    /// What a temporary table's name starts with, where it says so (SQL Server's `#`).
    pub fn temp_name_prefix(self) -> Option<char> {
        match self {
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite => None,
            Self::Mssql => Some('#'),
        }
    }

    /// The most parts a table's name may have in a statement: `schema.table`, with
    /// `database.schema.table` (PostgreSQL: the session's own database only) and SQL Server's
    /// `server.database.schema.table`. In MySQL and MariaDB the database is the schema.
    pub fn table_name_parts(self) -> usize {
        match self {
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite => 2,
            Self::Postgres => 3,
            Self::Mssql => 4,
        }
    }

    /// Whether a statement may name another database's tables (`db.schema.table`) and a linked
    /// server's: SQL Server.
    pub fn names_other_databases(self) -> bool {
        match self {
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite => false,
            Self::Mssql => true,
        }
    }

    /// Whether names that differ only in case are one name unless the catalogue says otherwise:
    /// SQL Server, whose default collations ignore case (a database or table of a
    /// case-sensitive collation keeps its case, so a match ignoring case is taken only when it
    /// is the only one).
    pub fn names_ignore_case(self) -> bool {
        match self {
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite => false,
            Self::Mssql => true,
        }
    }

    /// Whether table hints may follow a table name in parentheses without `WITH`
    /// (`FROM orders (NOLOCK)`), so a name followed by `(` in a FROM list is not always a call:
    /// SQL Server's older form.
    pub fn bare_table_hints(self) -> bool {
        match self {
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite => false,
            Self::Mssql => true,
        }
    }

    /// Whether a string has no backslash escapes in this dialect: a backslash in it is an
    /// ordinary character (MySQL and MariaDB under `NO_BACKSLASH_ESCAPES`, SQLite and SQL Server
    /// always).
    pub fn raw_strings(self) -> bool {
        match self {
            Self::Postgres => false,
            Self::Sqlite | Self::Mssql => true,
            Self::MySql(mode) | Self::MariaDb(mode) => mode.no_backslash_escapes,
        }
    }

    /// The name an unquoted identifier stands for: PostgreSQL folds ASCII letters to lower
    /// case (`Shop` is `shop`; other letters stay as written). MySQL keeps it as written
    /// (whether names that differ in case are the same table is the server's
    /// `lower_case_table_names`). SQLite keeps it as written and matches names without ASCII
    /// case. SQL Server keeps it as written (whether names that differ in case are the same is
    /// the collation's).
    pub fn fold(self, name: &str) -> String {
        match self {
            Self::Postgres => name.to_ascii_lowercase(),
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => name.to_string(),
        }
    }

    /// The name a quoted identifier `token` stands for (`"Mixed ""Q"""` → `Mixed "Q"`): the text
    /// between its first and last character, each doubled quote one. `None` unless `token` is at
    /// least two characters long and starts and ends with the same quote character (no closing
    /// one, as while it is being typed). What lies between is not checked: `"a""` (whose last
    /// quote is escaped, so it is not closed) is read as `a"`.
    pub fn unquote(self, token: &str) -> Option<String> {
        let q = self.opening_quote(token)?;
        match self {
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) => {}
            // `[x]` closes with `]`.
            Self::Sqlite => return ident::sqlite::unquote(token),
            Self::Mssql => return ident::mssql::unquote(token),
        }
        let closed = token.len() >= 2 && token.ends_with(q);
        closed.then(|| self.unescape_ident(q, &token[q.len_utf8()..token.len() - q.len_utf8()]))
    }

    /// The parts of a dotted name as SQL writes it (`shop."Order Items"`, `` `a.b`.c ``,
    /// `[x].y`): each quoted part unquoted ([`Dialect::unquote`]), each bare one as written
    /// (spaces around it trimmed; how it compares is the caller's rule). A dot inside quotes is
    /// a part of the name. `None` when a part is empty, a quote is not closed, or something
    /// other than a dot follows a quoted part.
    pub fn name_parts(self, text: &str) -> Option<Vec<String>> {
        let mut parts = Vec::new();
        let mut rest = text.trim();
        loop {
            let q = self.opening_quote(rest);
            let (part, after) = match q {
                Some(q) => {
                    let close = if q == '[' { ']' } else { q };
                    // The closing quote: one that is not doubled.
                    let mut end = None;
                    let mut chars = rest.char_indices().skip(1).peekable();
                    while let Some((i, c)) = chars.next() {
                        if c == close {
                            if chars.peek().is_some_and(|(_, n)| *n == close) {
                                chars.next();
                                continue;
                            }
                            end = Some(i + c.len_utf8());
                            break;
                        }
                    }
                    let end = end?;
                    (self.unquote(&rest[..end])?, rest[end..].trim_start())
                }
                None => {
                    let end = rest.find('.').unwrap_or(rest.len());
                    let bare = rest[..end].trim();
                    if bare.is_empty() {
                        return None;
                    }
                    (bare.to_string(), &rest[end..])
                }
            };
            parts.push(part);
            match after.strip_prefix('.') {
                Some(next) => rest = next.trim_start(),
                None if after.is_empty() => return Some(parts),
                None => return None,
            }
        }
    }

    /// [`Dialect::unquote`] that takes what it gets: the opening quote character is dropped at
    /// either end, however many times it is there (a name being typed has no closing one yet);
    /// another quote character the dialect reads stays (`` `say "hi"` `` is `say "hi"`).
    pub fn unquote_lenient(self, token: &str) -> String {
        let q = self.opening_quote(token).unwrap_or(self.ident_quote());
        if q == '[' {
            return match self {
                // `]` doubled inside: the one at the end closes it.
                Self::Mssql => {
                    let inner = token.strip_prefix('[').unwrap_or(token);
                    inner.strip_suffix(']').unwrap_or(inner).replace("]]", "]")
                }
                Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite => {
                    token.trim_start_matches('[').trim_end_matches(']').to_string()
                }
            };
        }
        self.unescape_ident(q, token.trim_matches(q))
    }

    /// The text inside identifier quotes `quote` as the name it stands for: each doubled quote
    /// character is one.
    pub fn unescape_ident(self, quote: char, inner: &str) -> String {
        inner.replace(&format!("{quote}{quote}"), &quote.to_string())
    }

    /// The words the lexer reads as keywords (the highlighter shows them, completion offers
    /// them): sorted, upper case. PostgreSQL: [`lexer::KEYWORDS`]; MySQL:
    /// [`lexer::mysql::KEYWORDS`]; SQLite: [`lexer::sqlite::KEYWORDS`]; SQL Server:
    /// [`lexer::mssql::KEYWORDS`].
    pub fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Postgres => lexer::KEYWORDS,
            Self::MySql(_) | Self::MariaDb(_) => lexer::mysql::KEYWORDS,
            Self::Sqlite => lexer::sqlite::KEYWORDS,
            Self::Mssql => lexer::mssql::KEYWORDS,
        }
    }

    /// Whether `word` is one of [`Dialect::keywords`], whatever its case.
    pub fn is_keyword(self, word: &str) -> bool {
        let upper = word.to_ascii_uppercase();
        self.keywords().binary_search(&upper.as_str()).is_ok()
    }

    /// The schemas an unqualified name is looked up in, in order, for a session in `schema`
    /// (`None`: the server's default). PostgreSQL: the search path, `public` (its default
    /// without the `$user` schema) after the session's schema, as an extension's objects there
    /// resolve unqualified; `pg_catalog` is implicitly first on the server and is not listed.
    /// MySQL: the session's database (a database is the schema), none without one. SQLite: the
    /// session's schema (`main`). SQL Server: the session's schema (its user's default, `dbo`
    /// for most), none without one.
    pub fn default_path(self, schema: Option<&str>) -> Vec<String> {
        match self {
            Self::Postgres => {
                let mut path: Vec<String> = schema.into_iter().map(str::to_string).collect();
                if schema != Some("public") {
                    path.push("public".to_string());
                }
                path
            }
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => {
                schema.into_iter().map(str::to_string).collect()
            }
        }
    }

    /// What starts a line comment the editor writes: `--` (followed by a blank, or the end of
    /// the line, which MySQL needs).
    pub fn comment_marker(self) -> &'static str {
        match self {
            Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => "--",
        }
    }

    /// The line comment marker `text` starts with, when a line comment starts there: what the
    /// editor strips to uncomment a line. PostgreSQL, SQLite and SQL Server: `--`. MySQL: `#`, or `--`
    /// followed by a blank, a control character or the end (`--1` is code: minus minus one).
    pub fn line_comment_at(self, text: &str) -> Option<&'static str> {
        match self {
            Self::Postgres | Self::Sqlite | Self::Mssql => text.starts_with("--").then_some("--"),
            Self::MySql(_) | Self::MariaDb(_) if text.starts_with('#') => Some("#"),
            Self::MySql(_) | Self::MariaDb(_) => text
                .strip_prefix("--")
                .is_some_and(|rest| rest.chars().next().is_none_or(|c| c <= ' ' || c == '\x7f'))
                .then_some("--"),
        }
    }

    /// The dialect `sqlformat` lays text of this dialect out as (MySQL: the generic one; it has
    /// none of MySQL's own; SQLite too). SQL Server: its own, which reads `[x]` and `@x`.
    pub fn sqlformat_dialect(self) -> sqlformat::Dialect {
        match self {
            Self::Postgres => sqlformat::Dialect::PostgreSql,
            Self::Mssql => sqlformat::Dialect::SQLServer,
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite => sqlformat::Dialect::Generic,
        }
    }
}

/// How a string literal opens ([`Dialect::literal_open`]): the bytes of its prefix before the
/// quote (`E'…'`: 1), its quote character, and whether a backslash escapes in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiteralOpen {
    pub prefix: usize,
    pub quote: char,
    pub backslash: bool,
}

/// PostgreSQL's escape `\e` in an `E'…'` string (the backslash read), the characters after it
/// taken from `chars` as it needs them.
fn unescape_pg(e: char, chars: &mut std::iter::Peekable<std::str::Chars>, out: &mut String) {
    let mut digits = |radix: u32, max: usize| {
        let mut n = 0u32;
        let mut read = String::new();
        while read.len() < max
            && let Some(d) = chars.peek().and_then(|c| c.to_digit(radix))
        {
            n = n * radix + d;
            read.push(chars.next().unwrap_or_default());
        }
        (n, read)
    };
    match e {
        'b' => out.push('\x08'),
        'f' => out.push('\x0c'),
        'n' => out.push('\n'),
        'r' => out.push('\r'),
        't' => out.push('\t'),
        '0'..='7' => {
            let (n, read) = digits(8, 2);
            let n = (e.to_digit(8).unwrap_or(0) << (3 * read.len() as u32)) + n;
            out.extend(char::from_u32(n));
        }
        'x' | 'u' | 'U' => {
            let max = match e {
                'x' => 2,
                'u' => 4,
                _ => 8,
            };
            match digits(16, max) {
                (_, read) if read.is_empty() => out.push(e),
                (n, read) => match char::from_u32(n) {
                    Some(c) => out.push(c),
                    None => {
                        out.push('\\');
                        out.push(e);
                        out.push_str(&read);
                    }
                },
            }
        }
        e => out.push(e),
    }
}

/// A constant a server printed as a column's default ([`Dialect::constant`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Constant {
    /// `NULL`.
    Null,
    /// A string's value (unquoted), a number, `true` or `false`, as written.
    Value(String),
}

impl Dialect {
    /// `sql` without the parentheses around the whole of it (`((1))` is `1`; `(a) + (b)` keeps
    /// them), trimmed.
    pub fn unparenthesized(self, sql: &str) -> &str {
        let mut s = sql.trim();
        loop {
            let toks: Vec<lexer::Token> = lexer::lex_in(s, self).into_iter().filter(|t| !t.is_trivia()).collect();
            let (Some(first), Some(last)) = (toks.first(), toks.last()) else { return s };
            if toks.len() < 2 || first.kind != lexer::Tok::LParen || last.kind != lexer::Tok::RParen {
                return s;
            }
            // The first parenthesis must close at the very end.
            let mut depth = 0usize;
            for (i, t) in toks.iter().enumerate() {
                match t.kind {
                    lexer::Tok::LParen => depth += 1,
                    lexer::Tok::RParen => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 && i + 1 < toks.len() {
                            return s;
                        }
                    }
                    _ => {}
                }
            }
            s = s[first.end..last.start].trim();
        }
    }

    /// The constant a column default is, read as SQL of this dialect: a string literal (in
    /// MySQL also after its character set's introducer, `_utf8mb4'x'`), a number (with its
    /// sign), `true`, `false` or `NULL`, in parentheses or not; in PostgreSQL also with casts
    /// after it (`'x'::character varying`, `'{}'::jsonb`, `NULL::text`), the constant in
    /// parentheses too (`(0)::numeric`). `None` for anything else, such as a call (`now()`,
    /// `CURRENT_TIMESTAMP`) or an operator, and for a PostgreSQL string cast to a type other
    /// than text that is one of the special date and time inputs (`'now'::date`,
    /// `('now'::text)::date`): those are read when a row is inserted, not when the default was
    /// set.
    pub fn constant(self, sql: &str) -> Option<Constant> {
        use lexer::Tok;
        let sql = self.unparenthesized(sql);
        let toks: Vec<lexer::Token> = lexer::lex_in(sql, self).into_iter().filter(|t| !t.is_trivia()).collect();
        let text = |t: &lexer::Token| t.text(sql);
        let word =
            |t: &lexer::Token, w: &str| matches!(t.kind, Tok::Keyword | Tok::Ident) && text(t).eq_ignore_ascii_case(w);
        // MySQL: a string's character set introducer (`_utf8mb4'x'`) goes.
        let introducers = match self {
            Self::Postgres | Self::Sqlite | Self::Mssql => false,
            Self::MySql(_) | Self::MariaDb(_) => true,
        };
        let introducer = |i: &lexer::Token, s: &lexer::Token| {
            introducers && i.kind == Tok::Ident && text(i).starts_with('_') && i.end == s.start
        };
        let (value, rest) = match toks.as_slice() {
            // A constant in parentheses with a cast after them (PostgreSQL prints `0::numeric`
            // as `(0)::numeric`).
            [open, ..] if open.kind == Tok::LParen => {
                let mut depth = 0usize;
                let close = toks.iter().position(|t| {
                    match t.kind {
                        Tok::LParen => depth += 1,
                        Tok::RParen => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    t.kind == Tok::RParen && depth == 0
                })?;
                (self.constant(&sql[open.end..toks[close].start])?, &toks[close + 1..])
            }
            [i, s, rest @ ..] if s.kind == Tok::Str && introducer(i, s) => {
                (Constant::Value(self.unquote_literal(text(s))?), rest)
            }
            [s, rest @ ..] if s.kind == Tok::Str => {
                let t = text(s);
                // An introducer the lexer took into the string's token.
                let t = match self {
                    Self::MySql(_) | Self::MariaDb(_) if t.starts_with('_') => &t[t.find(self.string_quotes())?..],
                    Self::Postgres | Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => t,
                };
                (Constant::Value(self.unquote_literal(t)?), rest)
            }
            [sign, n, rest @ ..]
                if sign.kind == Tok::Op && matches!(text(sign), "-" | "+") && n.kind == Tok::Number =>
            {
                let sign = if text(sign) == "-" { "-" } else { "" };
                (Constant::Value(format!("{sign}{}", text(n))), rest)
            }
            [n, rest @ ..] if n.kind == Tok::Number => (Constant::Value(text(n).to_string()), rest),
            [b, rest @ ..] if word(b, "true") || word(b, "false") => {
                (Constant::Value(text(b).to_ascii_lowercase()), rest)
            }
            [n, rest @ ..] if word(n, "null") => (Constant::Null, rest),
            _ => return None,
        };
        let cast = |rest: &[lexer::Token]| {
            let starts = rest.len() >= 2 && rest[..2].iter().all(|t| t.kind == Tok::Op && text(t) == ":");
            starts
                && rest.iter().all(|t| match t.kind {
                    Tok::Op => matches!(text(t), ":" | "[" | "]"),
                    Tok::Ident | Tok::Keyword | Tok::QuotedIdent | Tok::Number => true,
                    Tok::LParen | Tok::RParen | Tok::Comma | Tok::Dot => true,
                    _ => false,
                })
        };
        let whole = match self {
            Self::Postgres => rest.is_empty() || cast(rest),
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => rest.is_empty(),
        };
        // `'now'::date` is the time of the insert: no constant (fail-safe: any type but text).
        let special = |v: &str| {
            let v = v.trim().to_ascii_lowercase();
            ["now", "today", "tomorrow", "yesterday", "epoch", "infinity", "-infinity", "allballs"]
                .contains(&v.as_str())
        };
        let text_types = ["text", "character", "varying", "varchar", "char", "bpchar", "name"];
        let to_other = rest.iter().any(|t| {
            matches!(t.kind, Tok::Ident | Tok::Keyword | Tok::QuotedIdent)
                && !text_types.contains(&t.text(sql).to_ascii_lowercase().as_str())
        });
        let postgres = match self {
            Self::Postgres => true,
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => false,
        };
        if postgres && to_other && matches!(&value, Constant::Value(v) if special(v)) {
            return None;
        }
        whole.then_some(value)
    }

    /// Whether a column default the server printed draws the next number of a sequence
    /// (PostgreSQL: `nextval(…)`, a `serial` column's). MySQL's `AUTO_INCREMENT` is no default.
    pub fn draws_number(self, default: &str) -> bool {
        match self {
            Self::Postgres => {
                let toks: Vec<lexer::Token> =
                    lexer::lex_in(default, self).into_iter().filter(|t| !t.is_trivia()).collect();
                matches!(toks.as_slice(), [f, p, ..] if f.text(default).eq_ignore_ascii_case("nextval") && p.kind == lexer::Tok::LParen)
            }
            Self::MySql(_) | Self::MariaDb(_) | Self::Sqlite | Self::Mssql => false,
        }
    }

    /// Of a column default as the app reads it from the structure, what a new row takes: in
    /// MySQL without what an `UPDATE` sets (`CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP`).
    pub fn insert_default(self, default: &str) -> &str {
        match self {
            Self::Postgres | Self::Sqlite | Self::Mssql => default,
            Self::MySql(_) | Self::MariaDb(_) => {
                // `ON UPDATE` as words, not inside a string.
                let toks: Vec<lexer::Token> =
                    lexer::lex_in(default, self).into_iter().filter(|t| !t.is_trivia()).collect();
                let at = toks.windows(2).find(|w| {
                    w[0].text(default).eq_ignore_ascii_case("on") && w[1].text(default).eq_ignore_ascii_case("update")
                });
                at.map_or(default, |w| default[..w[0].start].trim_end())
            }
        }
    }
}

/// The language of an editor's text: SQL of some dialect, or MongoDB JSON command documents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Sql(Dialect),
    Mongo,
}

impl Default for Language {
    /// PostgreSQL SQL: what a tab without a profile (or with one whose driver is unknown) is
    /// written in.
    fn default() -> Self {
        Self::Sql(Dialect::default())
    }
}

impl Language {
    /// The engine whose text this is.
    pub fn engine(self) -> EngineId {
        match self {
            Self::Sql(d) => d.engine(),
            Self::Mongo => EngineId::MongoDb,
        }
    }

    /// The SQL dialect of the text, or `None` for non-SQL languages.
    pub fn sql_dialect(self) -> Option<Dialect> {
        match self {
            Self::Sql(d) => Some(d),
            Self::Mongo => None,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mysql_tests;
