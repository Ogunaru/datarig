//! An object's DDL: a view's, a procedure's, a function's and a trigger's text as the server
//! keeps it (`OBJECT_DEFINITION`), and a table's statements written from the catalogue's parts
//! ([`table_script`]). Each statement is followed by a `GO` line: a `CREATE TRIGGER` (or
//! `VIEW`, `PROCEDURE`, `FUNCTION`) must be the first statement of its batch.
//!
//! The server gives no text for a module made `WITH ENCRYPTION`, nor to a user without `VIEW
//! DEFINITION` on it: that is said ([`DbError::DefinitionNotGiven`]), never an empty text. A
//! table of a kind the writer does not know (memory-optimised, a graph's node or edge, a
//! FileTable), or with an index of a kind it does not write (XML, spatial, JSON), is refused with
//! its kind ([`DbError::KindUnsupported`]) rather than written as a table it is not; so is a
//! table with a foreign key to a table the user may not see ([`DbError::ReferenceHidden`]): the
//! server lists the key without what it references.

use super::structure::{self, Column, IndexRow, Object, checks, foreign_keys, indexes};
use super::{flag, int, name, rows, text};
use crate::connect::Conn;
use datarig_core::driver::DbError;
use datarig_core::driver::ddl::{DdlObject, DdlSource, ObjectKind, RoutineKind};
use datarig_core::driver::structure::{CheckConstraint, ForeignKey};
use datarig_core::sql::dialect::Dialect;
use datarig_core::sql::ident::mssql::quote_ident;
use datarig_core::sql::lexer::{Tok, Token, lex_in};

/// The first lines of a table's DDL.
pub(crate) const TABLE_HEADER: &str = "-- Written by datarig from the catalogue\n\
     -- Not included: rows, permissions, storage (filegroups, partitions, compression, fill factor), \
     statistics, extended properties";

/// The kinds of index (`sys.indexes.type_desc`) a table's DDL writes.
const WRITTEN_INDEXES: &[&str] = &["CLUSTERED", "NONCLUSTERED", "CLUSTERED COLUMNSTORE", "NONCLUSTERED COLUMNSTORE"];

/// The batch separator after each statement.
const GO: &str = "GO";

/// What a DDL view shows of `object`, in database `home`.
pub(crate) async fn ddl(conn: &mut Conn, home: &str, object: &DdlObject) -> Result<DdlSource, DbError> {
    match object {
        DdlObject::Relation { schema, name } => {
            let o = structure::object(conn, schema, name).await?;
            relation(conn, home, schema, name, o).await
        }
        DdlObject::Index { schema, name } => index_ddl(conn, home, schema, name).await,
        DdlObject::Trigger { schema, name, .. } => {
            let found = named_objects(conn, schema, name, &["TR"]).await?;
            let (id, ..) = found.first().ok_or(DbError::NotFound)?;
            module(conn, home, schema, name, *id).await
        }
        // A trigger runs statements of its own: it calls no function.
        DdlObject::TriggerFunction { .. } => Err(DbError::NotSupported),
        DdlObject::Routine { schema, name, kind, .. } => {
            let wanted = match kind {
                RoutineKind::Procedure => Wanted::Procedure,
                RoutineKind::Function => Wanted::Function,
            };
            let found = named_objects(conn, schema, name, types_of(Some(wanted))).await?;
            let (id, ..) = found.first().ok_or(DbError::NotFound)?;
            module(conn, home, schema, name, *id).await
        }
        DdlObject::Named { name, schema } => named(conn, home, name, schema.as_deref()).await,
    }
}

/// A table's statements, or a view's text.
async fn relation(conn: &mut Conn, home: &str, schema: &str, name: &str, o: Object) -> Result<DdlSource, DbError> {
    if o.view {
        return module(conn, home, schema, name, o.id).await;
    }
    let text = table_script(conn, schema, name, &o).await?;
    Ok(verbatim(home, schema, name, text))
}

/// The DDL of index `name` of a table of `schema`: its table's, which writes it.
async fn index_ddl(conn: &mut Conn, home: &str, schema: &str, name: &str) -> Result<DdlSource, DbError> {
    let sql = "SELECT o.object_id, o.name FROM sys.indexes i JOIN sys.objects o ON o.object_id = i.object_id \
         JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE s.name = @P1 AND i.name = @P2 AND o.type IN ('U', 'V') AND o.is_ms_shipped = 0";
    let found = rows(conn, sql, &[&schema, &name]).await?;
    match found.as_slice() {
        [] => Err(DbError::NotFound),
        [r] => {
            let table = super::name(r, 1);
            let o = structure::object(conn, schema, &table).await?;
            relation(conn, home, schema, &table, o).await
        }
        // Index names are a table's own: tables of one schema may share one.
        _ => Err(DbError::Ambiguous(vec![ObjectKind::Table])),
    }
}

/// The objects of `schema` named `name` of the `sys.objects` types `types`, with their types and
/// when each was last changed (as [`Object::modified`]).
async fn named_objects(
    conn: &mut Conn,
    schema: &str,
    name: &str,
    types: &[&str],
) -> Result<Vec<(i32, String, String)>, DbError> {
    let list = types.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ");
    let sql = format!(
        "SELECT o.object_id, RTRIM(o.type), CONVERT(nvarchar(30), o.modify_date, 126) \
         FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE s.name = @P1 AND o.name = @P2 AND o.type IN ({list}) AND o.is_ms_shipped = 0 ORDER BY o.type"
    );
    Ok(rows(conn, &sql, &[&schema, &name])
        .await?
        .iter()
        .map(|r| (int(r, 0), super::name(r, 1), super::name(r, 2)))
        .collect())
}

/// A module's text as the server keeps it. `OBJECT_DEFINITION` gives a numbered procedure's
/// (`p;1`, `p;2`) number 1 alone: the others follow, each with its `GO`, as they run and are
/// dropped with it. One whose text is not given fails the whole, as a table's trigger does. The
/// server keeps no settings of theirs to read: where number 1 has a note of its own, theirs says
/// that they are not known.
async fn module(conn: &mut Conn, home: &str, schema: &str, name: &str, id: i32) -> Result<DdlSource, DbError> {
    let sql = "SELECT OBJECT_DEFINITION(@P1), CAST(m.uses_ansi_nulls AS int), CAST(m.uses_quoted_identifier AS int) \
         FROM sys.objects o LEFT JOIN sys.sql_modules m ON m.object_id = o.object_id WHERE o.object_id = @P1";
    let found = rows(conn, sql, &[&id]).await?;
    let r = found.first().ok_or(DbError::NotFound)?;
    let body = text(r, 0).ok_or(DbError::DefinitionNotGiven)?;
    let (ansi_nulls, quoted_identifier) = (flag(r, 1), flag(r, 2));
    let mut out = module_text(&body, ansi_nulls, quoted_identifier);
    let sql = "SELECT n.definition FROM sys.numbered_procedures n WHERE n.object_id = @P1 ORDER BY n.procedure_number";
    for r in &rows(conn, sql, &[&id]).await? {
        let body = text(r, 0).ok_or(DbError::DefinitionNotGiven)?;
        if !(ansi_nulls && quoted_identifier) {
            out.push_str("-- The server does not say under which settings this number was made\n");
        }
        out.push_str(&module_text(&body, true, true));
    }
    Ok(verbatim(home, schema, name, out))
}

/// A module's text `body` (the blank lines around it left out: a script run again keeps the
/// blank line after a `GO` in the text) with its `GO`, after a note of the settings it was made under that
/// differ from a session of the app's (which runs with both `ON`): they decide how its text
/// reads (`"x"` a string under `QUOTED_IDENTIFIER OFF`) and how it compares with `NULL`.
pub(crate) fn module_text(body: &str, ansi_nulls: bool, quoted_identifier: bool) -> String {
    let mut out = String::new();
    if !ansi_nulls {
        out.push_str("-- Made under SET ANSI_NULLS OFF\n");
    }
    if !quoted_identifier {
        out.push_str("-- Made under SET QUOTED_IDENTIFIER OFF: its double-quoted text is strings\n");
    }
    out.push_str(body.trim());
    out.push('\n');
    out.push_str(GO);
    out.push('\n');
    out
}

/// The dialect SQL Server's text is read and written in.
fn dialect() -> Dialect {
    crate::engine::spec().language.sql_dialect().expect("SQL Server language is SQL")
}

fn verbatim(home: &str, schema: &str, name: &str, text: String) -> DdlSource {
    DdlSource::Verbatim {
        name: format!("{schema}.{name}"),
        text,
        database: (!home.is_empty()).then(|| home.to_string()),
        written_in: Some(dialect()),
    }
}

/// What a table is beyond its columns and constraints.
#[derive(Clone, Debug, Default)]
pub(crate) struct TableKind {
    /// A kind the writer does not write, by its words.
    pub(crate) refused: Option<&'static str>,
    /// A system-versioned temporal table's history table.
    pub(crate) history: Option<(String, String)>,
}

async fn table_kind(conn: &mut Conn, id: i32) -> Result<TableKind, DbError> {
    let sql = "SELECT CAST(t.is_memory_optimized AS int), CAST(t.is_node AS int), CAST(t.is_edge AS int), \
             CAST(t.is_filetable AS int), CAST(t.temporal_type AS int), \
             OBJECT_SCHEMA_NAME(t.history_table_id), OBJECT_NAME(t.history_table_id) \
         FROM sys.tables t WHERE t.object_id = @P1";
    let found = rows(conn, sql, &[&id]).await?;
    let r = found.first().ok_or(DbError::NotFound)?;
    let refused = if flag(r, 0) {
        Some("MEMORY_OPTIMIZED table")
    } else if flag(r, 1) {
        Some("graph NODE table")
    } else if flag(r, 2) {
        Some("graph EDGE table")
    } else if flag(r, 3) {
        Some("FileTable")
    } else {
        None
    };
    let history = (int(r, 4) == 2).then(|| (name(r, 5), name(r, 6)));
    Ok(TableKind { refused, history })
}

/// The parts of a table its DDL is written from.
#[derive(Clone, Debug, Default)]
pub(crate) struct TableParts {
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) kind: TableKind,
    pub(crate) columns: Vec<Column>,
    pub(crate) indexes: Vec<IndexRow>,
    pub(crate) checks: Vec<CheckConstraint>,
    pub(crate) foreign_keys: Vec<ForeignKey>,
    /// The names of its disabled foreign keys (`NOCHECK CONSTRAINT`).
    pub(crate) disabled_foreign_keys: Vec<String>,
    /// Its triggers: name, text (`None` when the server gives none), whether it is enabled.
    pub(crate) triggers: Vec<(String, Option<String>, bool)>,
}

async fn table_script(conn: &mut Conn, schema: &str, name: &str, o: &Object) -> Result<String, DbError> {
    let id = o.id;
    let kind = table_kind(conn, id).await?;
    if let Some(word) = kind.refused {
        return Err(DbError::KindUnsupported(word.to_string()));
    }
    let fks = foreign_keys(conn, id).await?;
    if !fks.unseen.is_empty() {
        return Err(DbError::ReferenceHidden);
    }
    let columns = structure::columns(conn, id).await?;
    let parts = TableParts {
        schema: schema.to_string(),
        name: name.to_string(),
        kind,
        indexes: indexes(conn, id).await?,
        checks: checks(conn, id, &columns).await?,
        foreign_keys: fks.keys,
        disabled_foreign_keys: fks.disabled,
        triggers: structure::triggers(conn, id).await?.into_iter().map(|(t, text)| (t.name, text, t.enabled)).collect(),
        columns,
    };
    structure::unchanged(conn, schema, name, o).await?;
    write_table(&parts)
}

/// A table's DDL: its `CREATE TABLE` with its columns and constraints, its disabled checks and
/// foreign keys disabled, its other indexes, then its triggers' text (a disabled one disabled);
/// each statement followed by `GO`. A trigger whose text the server does not give fails the
/// whole ([`DbError::DefinitionNotGiven`]): a table's DDL without one of its triggers would be
/// another table.
pub(crate) fn write_table(t: &TableParts) -> Result<String, DbError> {
    // An index of another kind (XML, spatial, a memory-optimised table's hash, JSON) is written
    // otherwise: refused rather than written as one it is not.
    if let Some(ix) = t.indexes.iter().find(|i| !WRITTEN_INDEXES.contains(&i.kind.as_str())) {
        return Err(DbError::KindUnsupported(format!("{} index", ix.kind)));
    }
    let mut items: Vec<String> = t.columns.iter().map(column_line).collect();
    let period = |start: bool| t.columns.iter().find(|c| c.period == Some(start)).map(|c| quote_ident(&c.name));
    if let (Some(start), Some(end)) = (period(true), period(false)) {
        items.push(format!("PERIOD FOR SYSTEM_TIME ({start}, {end})"));
    }
    for ix in t.indexes.iter().filter(|i| i.primary) {
        items.extend(ix.constraint().map(|c| format!("CONSTRAINT {} {c}", quote_ident(&ix.name))));
    }
    for ix in t.indexes.iter().filter(|i| !i.primary && i.unique_constraint) {
        items.extend(ix.constraint().map(|c| format!("CONSTRAINT {} {c}", quote_ident(&ix.name))));
    }
    for c in &t.checks {
        let definition = c.definition.strip_suffix(CheckConstraint::MSSQL_DISABLED).unwrap_or(&c.definition);
        items.push(format!("CONSTRAINT {} {}", quote_ident(&c.name), definition.trim_end()));
    }
    for fk in &t.foreign_keys {
        items.push(format!("CONSTRAINT {} {}", quote_ident(&fk.name), fk.definition));
    }
    let table = format!("{}.{}", quote_ident(&t.schema), quote_ident(&t.name));
    let mut create = format!("CREATE TABLE {table} (\n    {}\n)", items.join(",\n    "));
    if let Some((schema, name)) = &t.kind.history {
        create.push_str(&format!(
            " WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = {}.{}))",
            quote_ident(schema),
            quote_ident(name)
        ));
    }
    let mut statements = vec![format!("{create};")];
    // A disabled check is kept, and not checked.
    let disabled = t.checks.iter().filter(|c| !c.enforced()).map(|c| &c.name).chain(&t.disabled_foreign_keys);
    for name in disabled {
        statements.push(format!("ALTER TABLE {table} NOCHECK CONSTRAINT {};", quote_ident(name)));
    }
    for ix in t.indexes.iter().filter(|i| !i.primary && !i.unique_constraint) {
        statements.push(format!("{};", ix.statement(&t.schema, &t.name)));
        if ix.disabled {
            statements.push(format!("ALTER INDEX {} ON {table} DISABLE;", quote_ident(&ix.name)));
        }
    }
    for (name, text, enabled) in &t.triggers {
        statements.push(text.as_deref().ok_or(DbError::DefinitionNotGiven)?.trim().to_string());
        if !enabled {
            // A trigger is enabled when it is made.
            let trigger = format!("{}.{}", quote_ident(&t.schema), quote_ident(name));
            statements.push(format!("DISABLE TRIGGER {trigger} ON {table};"));
        }
    }
    let mut out = format!("{TABLE_HEADER}\n");
    for s in statements {
        out.push('\n');
        out.push_str(&s);
        out.push('\n');
        out.push_str(GO);
        out.push('\n');
    }
    Ok(out)
}

/// A column's definition in a `CREATE TABLE`.
fn column_line(c: &Column) -> String {
    let mut out = quote_ident(&c.name);
    if let Some((expression, persisted)) = &c.computed {
        out.push_str(&format!(" AS {expression}"));
        if *persisted {
            out.push_str(" PERSISTED");
            if !c.nullable {
                out.push_str(" NOT NULL");
            }
        }
        return out;
    }
    out.push(' ');
    out.push_str(&c.type_name);
    if let Some(collation) = &c.collation {
        out.push_str(&format!(" COLLATE {collation}"));
    }
    if c.sparse {
        out.push_str(" SPARSE");
    }
    if let Some((seed, increment)) = &c.identity {
        out.push_str(&format!(" IDENTITY({seed}, {increment})"));
    }
    if c.rowguidcol {
        out.push_str(" ROWGUIDCOL");
    }
    if let Some(start) = c.period {
        out.push_str(if start { " GENERATED ALWAYS AS ROW START" } else { " GENERATED ALWAYS AS ROW END" });
        if c.hidden {
            out.push_str(" HIDDEN");
        }
    }
    out.push_str(if c.nullable { " NULL" } else { " NOT NULL" });
    if let Some((default, name)) = &c.default {
        out.push_str(&format!(" CONSTRAINT {} DEFAULT {default}", quote_ident(name)));
    }
    out
}

/// The kinds a word before a typed name asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wanted {
    Relation,
    Procedure,
    Function,
    Trigger,
}

/// The `sys.objects` types of each kind.
fn types_of(w: Option<Wanted>) -> &'static [&'static str] {
    match w {
        Some(Wanted::Relation) => &["U", "V"],
        Some(Wanted::Procedure) => &["P"],
        Some(Wanted::Function) => &["FN", "IF", "TF"],
        Some(Wanted::Trigger) => &["TR"],
        None => &["U", "V", "P", "FN", "IF", "TF", "TR"],
    }
}

fn kind_of(t: &str) -> Option<ObjectKind> {
    match t {
        "U" => Some(ObjectKind::Table),
        "V" => Some(ObjectKind::View),
        "P" => Some(ObjectKind::Procedure),
        "FN" | "IF" | "TF" => Some(ObjectKind::Function),
        "TR" => Some(ObjectKind::Trigger),
        _ => None,
    }
}

/// A name the user typed (`:ddl [kind] name`: `name`, `schema.name` or `db.schema.name` of the
/// session's database, each part bare, `[quoted]` or `"quoted"`), looked up as the server
/// resolves a name: in `schema` (the user's default schema when `None`), then `dbo`. A name of
/// more than one object is [`DbError::Ambiguous`] unless a kind word picks one.
async fn named(conn: &mut Conn, home: &str, typed: &str, schema: Option<&str>) -> Result<DdlSource, DbError> {
    let (wanted, parts) = typed_name(typed)?;
    let (schemas, name): (Vec<String>, &String) = match parts.as_slice() {
        [name] => {
            let first = match schema {
                Some(s) => s.to_string(),
                None => {
                    let r = rows(conn, "SELECT SCHEMA_NAME()", &[]).await?;
                    r.first().map(|r| super::name(r, 0)).unwrap_or_else(|| "dbo".to_string())
                }
            };
            let mut list = vec![first];
            if list[0] != "dbo" {
                list.push("dbo".to_string());
            }
            (list, name)
        }
        [schema, name] => (vec![schema.clone()], name),
        [database, schema, name] if !home.is_empty() && database.eq_ignore_ascii_case(home) => {
            (vec![schema.clone()], name)
        }
        // Another database's: read on a session of that database (the app opens one).
        [_, _, _] => return Err(DbError::NotFound),
        _ => return Err(DbError::NotAName),
    };
    for schema in schemas {
        let found = named_objects(conn, &schema, name, types_of(wanted)).await?;
        match found.as_slice() {
            [] => continue,
            [(id, t, modified)] => {
                return match t.as_str() {
                    "U" | "V" => {
                        let o = Object { id: *id, view: t == "V", modified: modified.clone() };
                        relation(conn, home, &schema, name, o).await
                    }
                    _ => module(conn, home, &schema, name, *id).await,
                };
            }
            many => {
                let mut kinds: Vec<ObjectKind> = many.iter().filter_map(|(_, t, _)| kind_of(t)).collect();
                kinds.sort();
                kinds.dedup();
                return Err(DbError::Ambiguous(kinds));
            }
        }
    }
    Err(DbError::NotFound)
}

/// A typed name's kind word and its parts, each as the name it stands for.
fn typed_name(typed: &str) -> Result<(Option<Wanted>, Vec<String>), DbError> {
    let d = dialect();
    let tokens: Vec<Token> = lex_in(typed, d).into_iter().filter(|t| !t.is_trivia()).collect();
    let word = |t: &Token| t.text(typed).to_ascii_lowercase();
    let (wanted, rest) = match tokens.first().map(word).as_deref() {
        Some("table" | "view") if tokens.len() > 1 => (Some(Wanted::Relation), &tokens[1..]),
        Some("procedure" | "proc") if tokens.len() > 1 => (Some(Wanted::Procedure), &tokens[1..]),
        Some("function") if tokens.len() > 1 => (Some(Wanted::Function), &tokens[1..]),
        Some("trigger") if tokens.len() > 1 => (Some(Wanted::Trigger), &tokens[1..]),
        _ => (None, &tokens[..]),
    };
    let mut parts = Vec::new();
    for (i, t) in rest.iter().enumerate() {
        match (i % 2 == 0, t.kind) {
            (true, Tok::Ident | Tok::Keyword) => parts.push(t.text(typed).to_string()),
            (true, Tok::QuotedIdent) => parts.push(d.unquote(t.text(typed)).ok_or(DbError::NotAName)?),
            (false, Tok::Dot) => {}
            _ => return Err(DbError::NotAName),
        }
    }
    if parts.is_empty() || rest.len() % 2 == 0 {
        return Err(DbError::NotAName);
    }
    Ok((wanted, parts))
}

#[cfg(test)]
mod tests;
