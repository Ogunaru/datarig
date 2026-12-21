//! Where the columns of a result come from: the table and column of each, which the wire does not
//! say. Before a run's last statement, when it reads one table ([`single_table`]), the server
//! describes its result (`sys.dm_exec_describe_first_result_set` in browse mode: the statement
//! is compiled, never run), and each column it names in a table of the profile's database
//! (`ORIGINAL_DB_NAME()`, the one the key metadata is read in) has that origin. A column the
//! description does not name (an expression, a table of another database or server), or a
//! description that does not match the result as it comes (another count or name of columns),
//! has none: its rows are not edited.

use crate::connect::Conn;
use crate::meta::{flag, int, name, text};
use crate::query::Read;
use crate::session::{Io, Watched};
use datarig_core::driver::keys::single_table;
use datarig_core::driver::{ColumnMeta, ColumnOrigin};
use tiberius::Row;

/// The description of a result: its columns' names, each with its origin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Described {
    columns: Vec<(String, Option<ColumnOrigin>)>,
}

/// The server's description of `@P1`'s first result, its columns in order: the ones browse mode
/// adds (a key the statement does not read) are hidden. One row with an error number when the
/// server cannot describe it.
const DESCRIBE: &str = "SELECT CAST(d.is_hidden AS int), d.name, d.source_schema, d.source_table, d.source_column, \
         CAST(CASE WHEN d.source_server IS NULL AND DB_ID(d.source_database) = DB_ID(ORIGINAL_DB_NAME()) \
             THEN 1 ELSE 0 END AS int), d.error_number \
     FROM sys.dm_exec_describe_first_result_set(@P1, NULL, 1) AS d ORDER BY d.column_ordinal";

/// Whether the columns of `sql`'s result are described before it runs: it reads one table.
pub(crate) fn wanted(sql: &str) -> bool {
    single_table(crate::engine::spec().language.sql_dialect().expect("SQL Server language is SQL"), sql).is_ok()
}

/// `sql`'s description, unless the run is stopped first. A description the server refuses (an
/// error of its own) is none: the statement still runs.
pub(crate) async fn described(conn: &mut Conn, io: &Io, sql: &str) -> Read<Option<Described>> {
    let read = async {
        let stream = conn.query(DESCRIBE, &[&sql]).await?;
        stream.into_first_result().await
    };
    match io.watched(read).await {
        Watched::Done(Ok(rows)) => Read::Got(of_rows(&rows)),
        Watched::Done(Err(tiberius::error::Error::Server(_))) => Read::Got(None),
        Watched::Done(Err(e)) => Read::Failed(e),
        Watched::Stopped => Read::Stopped,
    }
}

/// The description in `rows` ([`DESCRIBE`]); none when the server could not describe the
/// statement.
fn of_rows(rows: &[Row]) -> Option<Described> {
    if rows.is_empty() || rows.iter().any(|r| r.try_get::<i32, _>(6).ok().flatten().is_some()) {
        return None;
    }
    let columns = rows
        .iter()
        .filter(|r| !flag(r, 0))
        .map(|r| {
            let origin = match (int(r, 5), text(r, 2), text(r, 3), text(r, 4)) {
                (1, Some(schema), Some(table), Some(column)) => Some(ColumnOrigin::Named { schema, table, column }),
                _ => None,
            };
            (name(r, 1), origin)
        })
        .collect();
    Some(Described { columns })
}

impl Described {
    /// Gives `columns` (a result as it came) their origins, when they are the columns described,
    /// by count and name.
    pub(crate) fn attach(&self, columns: &mut [ColumnMeta]) {
        let same = self.columns.len() == columns.len()
            && self.columns.iter().zip(columns.iter()).all(|((n, _), c)| *n == c.name);
        if !same {
            return;
        }
        for ((_, origin), c) in self.columns.iter().zip(columns.iter_mut()) {
            c.origin = origin.clone();
        }
    }
}

#[cfg(test)]
mod tests;
