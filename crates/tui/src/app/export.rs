//! Exporting a result to a file: `:export [format] [all|fetched|selection] [path]`, and the
//! export dialog (`results.export`, `:export` alone: [`super::export_form`]). A job writes
//! on a thread of its own ([`spawn_writer`]): the UI thread never writes the file and never
//! sees a row of an export of every row, which the tab's session streams into a bounded channel
//! (`DbCommand::Export`) the writer drains. Each job ends with exactly one terminal event
//! ([`ExportNews::Ended`]), whatever stops it.
//!
//! **Scopes**: the rows fetched so far, or the selected range, are read from the result's rows
//! (its spill file once it spilled: [`RowsSnapshot`]), with nothing sent to the server. Every row
//! of a result with more on the server runs its statement again on the tab's session (the tab
//! is busy meanwhile, and the export shows as what it runs; a cancel stops it), only when the
//! statement reads:
//!
//! * a table tab whose query is the table's own `SELECT *`, outside the user's transaction, on a
//!   table with a primary key (or a unique key of `NOT NULL` columns) is read in chunks by its
//!   key (`export::keyset`): short reads, none holding a lock for long; nothing is asked;
//! * any other statement runs once and streams. A statement on the plain-`SELECT` allowlist
//!   (`sql::risk::repeat`) runs without asking, except in a read-only or prod-like environment
//!   (`read_only`, or `confirm = "writes"`), where the question says that the statement holds its
//!   read lock and its snapshot until the last row is written (and the table's estimate when
//!   known); any other statement always asks, and says it runs again and why it is not on the
//!   allowlist. `Enter` cancels, `y` exports.
//!
//! Inside the user's transaction the export reads there (the driver's savepoint on
//! PostgreSQL), and says so. A held result's portal is closed first: the statement runs again.
//!
//! **The file**: written as `<path>.partial` (created new, never over anything), renamed to the
//! path once the export succeeded. A path that exists asks first (`Enter` keeps it, `y` replaces
//! it). A cancel or a failure leaves the `.partial` file with the rows written so far, its format
//! ended (a JSON array closed, the XML's root), and the message says where; one without any row
//! is removed. A file that failed to be written (a full disk) may end in the middle of a row.
//!
//! A server may end a slow export: MySQL's `net_write_timeout`, PostgreSQL's
//! `idle_in_transaction_session_timeout` (or a pooler's idle transaction timeout) between two
//! pages. The export then fails, keeping its partial file. A local export cannot be cancelled
//! while the tab runs another statement (the cancel is that statement's).

use super::copy::{Block, CopyWhat, Intent};
use super::tabs::TableRef;
use super::*;
use datarig_core::driver::keys::{Generated, InsertPlan, insert_source, update_source};
use datarig_core::driver::structure::TableStructure;
use datarig_core::driver::{
    Cell, ColumnMeta, DbError, ExportBatch, ExportGuard, ExportRead, ReadIn, StorageClass, ValueKind,
};
use datarig_core::engine::Fact;
use datarig_core::export::keyset::{self, Keyset};
use datarig_core::export::stream::{BadDelimited, Delimited, Quote, RowSink, TextWriter};
use datarig_core::export::{self as core_export, Kind, Refused, SqlCells};
use datarig_core::fault::Fault;
use datarig_core::results::RowsSnapshot;
use datarig_export_formats::parquet::{self, ParquetColumn, ParquetWriter};
use datarig_export_formats::xlsx::{self, XlsxWriter};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::BufWriter;
use std::sync::mpsc;

mod explorer;
mod tables;
pub use explorer::{CheckLine, Checklist, Parts, READ_AHEAD, TablesForm, TablesProgress, clock};
pub use tables::{
    TableRun, TableState, TablesConfirm, TablesEvent, TablesJob, TablesRefused, TablesRequest, TablesTarget,
};

/// Rows the driver sends in one batch, and rows read from a result's store at a time.
pub const BATCH_ROWS: usize = 2_000;

/// Batches the channel between the session and the writer holds: what an export keeps in memory
/// beyond the batch being written.
pub const CHANNEL_BATCHES: usize = 2;

/// The writer's buffer.
const BUFFER: usize = 256 * 1024;

/// How long quitting waits for the writers to end their files.
const QUIT_WAIT: Duration = Duration::from_secs(2);

/// How often the writer says how far it got, at most.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// A format of an export to a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Tsv,
    Json,
    JsonPretty,
    JsonLines,
    Markdown,
    Html,
    Xml,
    SqlInsert,
    SqlUpdate,
    /// An Excel workbook (`datarig_export_formats::xlsx`).
    Xlsx,
    /// A Parquet file (`datarig_export_formats::parquet`).
    Parquet,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 12] = [
        ExportFormat::Csv,
        ExportFormat::Tsv,
        ExportFormat::Xlsx,
        ExportFormat::Parquet,
        ExportFormat::Json,
        ExportFormat::JsonPretty,
        ExportFormat::JsonLines,
        ExportFormat::Markdown,
        ExportFormat::Html,
        ExportFormat::Xml,
        ExportFormat::SqlInsert,
        ExportFormat::SqlUpdate,
    ];

    /// Its name as `:export` takes it.
    pub fn name(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Tsv => "tsv",
            ExportFormat::Json => "json",
            ExportFormat::JsonPretty => "json_pretty",
            ExportFormat::JsonLines => "jsonl",
            ExportFormat::Markdown => "markdown",
            ExportFormat::Html => "html",
            ExportFormat::Xml => "xml",
            ExportFormat::SqlInsert => "insert",
            ExportFormat::SqlUpdate => "update",
            ExportFormat::Xlsx => "xlsx",
            ExportFormat::Parquet => "parquet",
        }
    }

    /// The format `:export` names `name` (case and `-` as `_` aside; `ndjson` is JSON Lines,
    /// `md` Markdown, `sql` INSERT statements, `excel` a workbook).
    pub fn parse(name: &str) -> Option<ExportFormat> {
        let name = name.to_ascii_lowercase().replace('-', "_");
        match name.as_str() {
            "ndjson" | "json_lines" => Some(ExportFormat::JsonLines),
            "md" => Some(ExportFormat::Markdown),
            "sql" => Some(ExportFormat::SqlInsert),
            "excel" => Some(ExportFormat::Xlsx),
            _ => ExportFormat::ALL.into_iter().find(|f| f.name() == name),
        }
    }

    /// The extension of its files.
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Tsv => "tsv",
            ExportFormat::Json | ExportFormat::JsonPretty => "json",
            ExportFormat::JsonLines => "jsonl",
            ExportFormat::Markdown => "md",
            ExportFormat::Html => "html",
            ExportFormat::Xml => "xml",
            ExportFormat::SqlInsert | ExportFormat::SqlUpdate => "sql",
            ExportFormat::Xlsx => "xlsx",
            ExportFormat::Parquet => "parquet",
        }
    }

    /// The format a file's extension names (`.sql` is INSERT statements).
    pub fn of_path(path: &Path) -> Option<ExportFormat> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "csv" => ExportFormat::Csv,
            "tsv" | "tab" => ExportFormat::Tsv,
            "json" => ExportFormat::Json,
            "jsonl" | "ndjson" => ExportFormat::JsonLines,
            "md" | "markdown" => ExportFormat::Markdown,
            "html" | "htm" => ExportFormat::Html,
            "xml" => ExportFormat::Xml,
            "sql" => ExportFormat::SqlInsert,
            "xlsx" => ExportFormat::Xlsx,
            "parquet" => ExportFormat::Parquet,
            _ => return None,
        })
    }

    /// Its name in the export dialog's list.
    pub fn dialog_label(self) -> Label {
        match self {
            ExportFormat::Tsv => Label::CopyFormatTsv,
            ExportFormat::JsonPretty => Label::ExportFormatJsonPretty,
            ExportFormat::Markdown => Label::ExportFormatMarkdown,
            ExportFormat::Html => Label::ExportFormatHtml,
            f => f.label(),
        }
    }

    /// Its name in messages.
    pub fn label(self) -> Label {
        match self {
            ExportFormat::Csv => Label::CopyFormatCsv,
            ExportFormat::Tsv => Label::CopyFormatTsvHeader,
            ExportFormat::Json => Label::CopyFormatJson,
            ExportFormat::JsonPretty => Label::CopyFormatJsonPretty,
            ExportFormat::JsonLines => Label::ExportFormatJsonLines,
            ExportFormat::Markdown => Label::CopyFormatMarkdown,
            ExportFormat::Html => Label::CopyFormatHtml,
            ExportFormat::Xml => Label::CopyFormatXml,
            ExportFormat::SqlInsert => Label::CopyFormatSql,
            ExportFormat::SqlUpdate => Label::CopyFormatUpdate,
            ExportFormat::Xlsx => Label::ExportFormatXlsx,
            ExportFormat::Parquet => Label::ExportFormatParquet,
        }
    }
}

/// What an export takes from the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportScope {
    /// Every row: those fetched, and the server's rest (the statement runs again).
    All,
    /// The rows fetched so far.
    Fetched,
    /// The selected range, else the cell under the cursor.
    Selection,
}

impl ExportScope {
    pub const ALL: [ExportScope; 3] = [ExportScope::All, ExportScope::Fetched, ExportScope::Selection];

    pub fn name(self) -> &'static str {
        match self {
            ExportScope::All => "all",
            ExportScope::Fetched => "fetched",
            ExportScope::Selection => "selection",
        }
    }

    pub fn parse(word: &str) -> Option<ExportScope> {
        ExportScope::ALL.into_iter().find(|s| s.name().eq_ignore_ascii_case(word))
    }
}

/// An export the user asked for (`:export`, the `results.export` action): what any way of asking
/// for one hands to [`App::start_export`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportRequest {
    pub scope: ExportScope,
    pub format: ExportFormat,
    /// CSV's options (and the header line of TSV).
    pub csv: Delimited,
    /// Where the file goes (absolute, `~` expanded).
    pub path: PathBuf,
    /// `path` is the default one: when its folder (`~/Downloads`) is missing it goes in the home
    /// folder instead.
    pub default_path: bool,
    /// The user said to replace a file at `path`.
    pub overwrite: bool,
}

/// What the writer reports ([`AppEvent::Export`]).
#[derive(Debug)]
pub struct ExportEvent {
    pub job: u64,
    pub tab: TabId,
    pub news: ExportNews,
}

#[derive(Debug)]
pub enum ExportNews {
    /// The `.partial` file is open: the rows may come (the file goes to `path` once done).
    Ready { path: PathBuf },
    /// Rows and bytes written so far.
    Progress { rows: u64, bytes: u64 },
    /// Every row is written: the workbook of `rows` is being made (a cancel now drops it).
    Finishing { rows: u64 },
    /// The columns of the statement a writer without its spec reads: it waits for the spec the
    /// app makes of them ([`Ctl::Spec`]).
    Columns(Vec<ColumnMeta>),
    /// The job's one terminal event.
    Ended(Outcome),
}

/// How an export ended.
#[derive(Debug)]
pub enum Outcome {
    Done {
        rows: u64,
        bytes: u64,
        path: PathBuf,
        /// Values written without the quotes they needed (CSV's quotes turned off).
        damaged: u64,
        /// The sheets of a workbook (a sheet holds 1,048,575 rows under its header); 1 for text.
        sheets: u32,
    },
    Cancelled {
        rows: u64,
        /// The partial file with the rows so far; `None` when none was written (it was removed).
        partial: Option<PathBuf>,
    },
    /// Cancelled while the workbook of `rows` was made: it was dropped, and nothing was kept.
    Dropped {
        rows: u64,
        /// What failed before (the rows had stopped for it).
        first: Option<Box<Failure>>,
    },
    Failed {
        why: Failure,
        rows: u64,
        partial: Option<PathBuf>,
    },
    /// Nothing was written: the path exists and replacing it was not confirmed. The rows of a
    /// local export come back for the next try.
    Exists {
        path: PathBuf,
        rows: Option<RowsSnapshot>,
    },
}

/// Why an export failed.
#[derive(Debug)]
pub enum Failure {
    /// Writing the file failed (the path it was at).
    Io(Fault, PathBuf),
    /// Reading the result's rows failed (its spill file).
    Read(Fault),
    /// The partial file of an earlier export is in the way.
    PartialInTheWay(PathBuf),
    /// The path names a folder or a link, not a file to write.
    NotAFile(PathBuf),
    /// A file appeared at the path while the export ran (its rows stay in the partial file).
    TargetAppeared(PathBuf),
    /// The result's columns changed (the table was altered between two chunks).
    SchemaChanged,
    /// A value of a column cannot be written as SQL whole.
    NotWhole(Refused),
    /// The tab's session ended (closed, lost, rebound).
    SessionEnded,
    /// The tab's MySQL session was lost while it streamed (a server drops a connection whose
    /// reader stays behind longer than its `net_write_timeout`).
    MySqlLost,
    /// The tab's result changed before the export could start.
    Stale,
    /// Its statement is refused now (why, in words): checked again just before it is sent (a
    /// table tab's filter, the environment turned read-only meanwhile).
    Refused(String),
    /// The statement failed (the server's error).
    Db(DbError),
    /// A key value of the last row read cannot be written for the next chunk.
    Key,
    /// A workbook's temporary file could not be written (the folder it is in).
    TempFile(Fault, PathBuf),
    /// A value is too long for a workbook's cell (its column and row).
    TooLong(xlsx::TooLong),
    /// The workbook could not be made from the rows written (the partial file is removed: a
    /// workbook reads only once it is complete); `first`: what failed before (the rows had
    /// stopped for it).
    NotSaved { fault: Fault, first: Option<Box<Failure>> },
    /// A value does not fit its Parquet column's type (its column, row and the type).
    BadValue(parquet::BadValue),
    /// The Parquet file could not be finished (the partial file is removed: a Parquet file reads
    /// only once its footer is written).
    NotFinished(Fault),
    /// The folder of an explorer export could not be made (the folder).
    Folder(Fault, PathBuf),
    /// The writer stopped without saying why (a bug).
    Internal,
}

/// The app's end of a writer's control channel (never blocks the UI thread).
type CtlSender = tokio::sync::mpsc::UnboundedSender<Ctl>;

/// What the app tells a job's writer.
enum Ctl {
    /// The rows of the next statement (or chunk), in order.
    Rows(tokio::sync::mpsc::Receiver<ExportBatch>),
    /// Every row was sent: finish the file.
    Finish,
    Cancel,
    /// Drop the workbook being made (a cancel the user gave once told it keeps nothing, or a
    /// quit): only heard while it is made, so a cancel sent before cannot drop it.
    Drop,
    Fail(Failure),
    /// How to write the columns it said ([`ExportNews::Columns`]).
    Spec(Box<Spec>),
}

/// What a job writes: its columns and format, and how a row of the source becomes a row of the
/// file. Owned, for the writer's thread.
#[derive(Clone, Debug)]
struct Spec {
    format: ExportFormat,
    csv: Delimited,
    /// The written columns: name and kind.
    columns: Vec<(String, Kind)>,
    /// Each written column's kind of value and type name, as the result says (Parquet's types).
    types: Vec<(ValueKind, String)>,
    /// For each column, its place in a row of the source.
    pick: Vec<usize>,
    /// How SQL formats write each picked value (MySQL's rules).
    cells: Option<SqlCells>,
    sql: Option<SqlTarget>,
    /// For each picked column, whether its values go into the SQL text (an `INSERT`'s written
    /// columns, an `UPDATE`'s set and key columns).
    written: Vec<bool>,
    /// Whether the server whose rules the SQL formats write by reads a time zone offset after a
    /// time ([`SqlCells::literal`]).
    offsets: datarig_core::engine::Support,
    /// The SQL formats write each value as the literal of its own storage class where the driver
    /// said it (SQLite: the result's classes are known), each column then taken as it is
    /// ([`Kind::Literal`]); a value whose class was not said, as its column's kind writes it.
    literals: bool,
    /// The classes the driver said of the result's rows held (for an export of them).
    held: Option<datarig_core::results::Classes>,
    /// The source's column names (every column): a stream whose columns differ is refused.
    source: Vec<String>,
    /// The source's columns' kinds and type names (every column): an SQL format, whose values
    /// were judged by them, refuses a stream whose columns differ in either.
    source_types: Vec<(ValueKind, String)>,
    /// Whether each of the source's columns (every column) is read whole only while all ASCII
    /// (its code page, [`ColumnMeta::ascii_whole_only`]) and whether a value of it may be one the
    /// driver could not decode ([`ColumnMeta::undecodable`]): a value of it with another
    /// character, or not decoded, fails the export in every format, and a stream whose columns
    /// differ in either is refused.
    source_code_page: Vec<(bool, bool)>,
    /// Whether the values of each of the source's columns (every column) may have come cut
    /// ([`ColumnMeta::may_be_cut`]): any value of it fails the export in every format, and a
    /// stream whose columns differ in it is refused.
    source_cut: Vec<bool>,
}

#[derive(Clone, Debug)]
enum SqlTarget {
    Insert {
        dialect: Dialect,
        schema: String,
        name: String,
        /// The picked columns written (their place among them) and their name in the table.
        written: Vec<(usize, String)>,
        overriding: bool,
    },
    Update {
        dialect: Dialect,
        schema: String,
        name: String,
        set: Vec<(usize, String)>,
        keys: Vec<(usize, String)>,
    },
}

/// How a job reads its rows.
#[derive(Clone, Debug)]
enum Plan {
    /// From the result's rows (fetched or selected).
    Local,
    /// The statement once, streamed.
    Stream { sql: String, guard: ExportGuard },
    /// The table by its key, a chunk at a time.
    Keyset(Keyset),
}

/// Where a job is.
#[derive(Debug, PartialEq, Eq)]
enum Stage {
    /// Waiting for the table's structure (its key): `schema.table` of profile `profile`, asked
    /// of its metadata session of generation `generation`.
    Structure { profile: ProfileId, schema: String, table: String, generation: u64 },
    /// Waiting for the user's answer.
    Asking,
    /// The writer opens the file.
    Preflight,
    /// Rows are written.
    Running,
}

/// One export (at most one per tab).
struct Job {
    id: u64,
    intent: Intent,
    request: ExportRequest,
    spec: Spec,
    plan: Plan,
    stage: Stage,
    /// Its question opens by itself (once the structure came, or without it): it waits behind
    /// any open dialog and takes no key typed as it came up ([`App::by_itself`]).
    own: bool,
    started: Instant,
    rows: u64,
    bytes: u64,
    /// How many rows there are: exact, or the server's estimate.
    total: Option<(u64, bool)>,
    path: PathBuf,
    ctl: Option<CtlSender>,
    /// Its writer's thread.
    writer: Option<std::thread::JoinHandle<()>>,
    /// Its start (and what it sends to the server) is in the run's Messages.
    noted: bool,
    /// The rows of a local export, until its writer takes them.
    snapshot: Option<RowsSnapshot>,
    /// A statement of the job runs on the tab's session.
    db: bool,
    /// The writer was told how the statements ended (finish, cancel or fail): nothing runs for
    /// the job any more.
    told: bool,
    cancelled: bool,
    /// Its rows are all written, and its workbook is being made.
    finishing: bool,
    /// It reads inside the user's transaction.
    in_block: bool,
    /// The last keyset chunk sent: the next one must differ, or the export would not move on.
    last_chunk: Option<String>,
    /// The table's estimate of its rows, for the question.
    estimate: Option<u64>,
}

/// The exports of the app: one per tab.
#[derive(Default)]
pub struct Exports {
    jobs: HashMap<TabId, Job>,
    seq: u64,
    /// The tab whose export asks (to start, or to replace the file).
    asking: Option<TabId>,
    /// Jobs the app ended itself (a cancelled one whose session closed): their writer's late
    /// terminal event says nothing more.
    quiet: std::collections::HashSet<u64>,
    /// Without the event loop's channel (headless): where the writers' events go.
    local: Option<(mpsc::Sender<AppEvent>, mpsc::Receiver<AppEvent>)>,
    /// Texts being written whole ([`App::start_text_export`]), by job id.
    texts: HashMap<u64, TextJob>,
    /// The threads writing them, and those of the explorer's export's tables that ended
    /// (quitting waits for them as for the exports' writers).
    text_writers: Vec<std::thread::JoinHandle<()>>,
    /// The text job whose file is in the way asks whether to replace it.
    asking_text: Option<u64>,
    /// The explorer's export of tables: the one running, else the last one.
    tables: Option<TablesJob>,
    /// The last answer of [`App::check_tables_targets`]: its check, and the files there.
    targets: Option<(u64, Vec<PathBuf>)>,
    /// The folder (or file) the explorer's last export writes to, as its dialog had it.
    tables_folder: String,
    /// The explorer's export ended while its view was hidden and its summary was not shown
    /// since: the explorer's export item shows it first.
    pub(in crate::app) tables_unseen: bool,
}

/// A text written to a file on a writer thread, as an export's rows are: the tab it is said
/// in, and what the message says once it is written.
pub(super) struct TextJob {
    pub tab: TabId,
    pub text: String,
    pub path: PathBuf,
    /// The home folder, when the path is the default one (its folder may be missing).
    pub fallback: Option<PathBuf>,
    /// The message once written, given the path written.
    pub done: Box<dyn Fn(String) -> Msg>,
}

/// Where a writer's events go.
#[derive(Clone)]
enum Out {
    App(tokio::sync::mpsc::UnboundedSender<AppEvent>),
    Local(mpsc::Sender<AppEvent>),
}

impl Out {
    fn send(&self, ev: AppEvent) {
        match self {
            Out::App(tx) => {
                let _ = tx.send(ev);
            }
            Out::Local(tx) => {
                let _ = tx.send(ev);
            }
        }
    }
}

/// `path` with its `.partial` suffix.
pub fn partial_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".partial");
    PathBuf::from(s)
}

/// A file name from `name`: path separators, control characters and the characters Windows
/// refuses as `_`, trimmed, at most 80 characters (`export` when nothing is left).
pub fn file_stem(name: &str) -> String {
    let cleaned: String =
        name.chars()
            .map(|c| {
                if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                    '_'
                } else {
                    c
                }
            })
            .take(80)
            .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim();
    if cleaned.is_empty() { "export".to_string() } else { cleaned.to_string() }
}

/// `typed` as a path: `~` and `~/…` in `home`, an absolute path as it is, a relative one in
/// `folder` (the default folder of exports).
pub fn expand_path(typed: &str, home: Option<&Path>, folder: &Path) -> Option<PathBuf> {
    let typed = typed.trim();
    if typed.is_empty() {
        return None;
    }
    if typed == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = typed.strip_prefix("~/").or_else(|| typed.strip_prefix("~\\")) {
        return home.map(|h| h.join(rest));
    }
    let p = PathBuf::from(typed);
    Some(if p.is_absolute() { p } else { folder.join(p) })
}

/// `:export`'s words: a format, a scope, CSV's options and a path, each optional, in that
/// order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportArgs {
    pub format: Option<ExportFormat>,
    pub scope: Option<ExportScope>,
    /// CSV's options (`delim=;`, `quote=never`, `header=off`, `null=NULL`): the defaults when
    /// none is given.
    pub csv: Delimited,
    /// The CSV options given, by key (`delim`, `quote`, `header`, `null`), whatever their value.
    pub given: Vec<&'static str>,
    pub path: Option<String>,
}

/// Why `:export`'s words were refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgsError {
    UnknownFormat(String),
    /// An option word whose value is not one (`quote=maybe`).
    BadOption(String),
}

/// CSV option `word` (`key=value`) applied to `csv`: its key, `Ok(None)` when it is not an
/// option word (a path), an error for a known key with a value it does not take.
fn csv_option(word: &str, csv: &mut Delimited) -> Result<Option<&'static str>, ArgsError> {
    let Some((key, value)) = word.split_once('=') else { return Ok(None) };
    let bad = || ArgsError::BadOption(word.to_string());
    let given = match key.to_ascii_lowercase().as_str() {
        "delim" | "delimiter" => {
            csv.delimiter = match value {
                "\\t" | "tab" => '\t',
                "comma" => ',',
                "semicolon" => ';',
                "pipe" => '|',
                v if v.chars().count() == 1 => v.chars().next().ok_or_else(bad)?,
                _ => return Err(bad()),
            };
            "delim"
        }
        "quote" => {
            csv.quote = match value.to_ascii_lowercase().replace('-', "_").as_str() {
                "necessary" => Quote::Necessary,
                "always" => Quote::Always,
                "non_numeric" => Quote::NonNumeric,
                "never" | "none" => Quote::Never,
                _ => return Err(bad()),
            };
            "quote"
        }
        "header" => {
            csv.header = match value.to_ascii_lowercase().as_str() {
                "on" | "yes" | "true" => true,
                "off" | "no" | "false" => false,
                _ => return Err(bad()),
            };
            "header"
        }
        "null" => {
            csv.null = value.to_string();
            "null"
        }
        _ => return Ok(None),
    };
    Ok(Some(given))
}

/// Read `:export [format] [all|fetched|selection] [path]`. The path is the rest (it may hold
/// spaces); a first word that is a format's name is one (a file named `csv` is written `./csv`).
pub fn parse_args(arg: &str) -> Result<ExportArgs, ArgsError> {
    let mut out = ExportArgs::default();
    let mut rest = arg.trim();
    let word = |s: &str| -> (String, String) {
        let (w, r) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
        (w.to_string(), r.trim_start().to_string())
    };
    if !rest.is_empty() {
        let (w, r) = word(rest);
        if let Some(f) = ExportFormat::parse(&w) {
            out.format = Some(f);
            rest = arg.trim()[arg.trim().len() - r.len()..].trim();
        } else if !w.contains(['/', '\\', '.', '~']) && ExportScope::parse(&w).is_none() && r.is_empty() {
            return Err(ArgsError::UnknownFormat(w));
        }
    }
    if !rest.is_empty() {
        let (w, r) = word(rest);
        if let Some(s) = ExportScope::parse(&w) {
            out.scope = Some(s);
            rest = rest[rest.len() - r.len()..].trim();
        }
    }
    while !rest.is_empty() {
        let (w, r) = word(rest);
        let Some(key) = csv_option(&w, &mut out.csv)? else { break };
        out.given.push(key);
        rest = rest[rest.len() - r.len()..].trim();
    }
    if !rest.is_empty() {
        out.path = Some(rest.to_string());
    }
    Ok(out)
}

/// Whether `rs`'s pending changes keep an export of `b` in `scope` from writing its rows as
/// read: any pending change does, but for a selection, only one of its own cells (a cell of it
/// set, a row of it marked to be deleted).
pub(super) fn pending_in(rs: &ResultSet, scope: ExportScope, b: &Block) -> bool {
    let batch = &rs.edit.batch;
    match scope {
        ExportScope::Selection => {
            batch.rows().any(|(r, e)| b.rows.contains(&r) && (e.delete || e.set.keys().any(|c| b.cols.contains(c))))
        }
        ExportScope::Fetched | ExportScope::All => !batch.is_empty(),
    }
}

impl App {
    /// What `:export [format] [all|fetched|selection] [path]` asks for: the format from the
    /// path's extension when it is not named (CSV without a path), every row by default, the
    /// path `~/Downloads/<tab>-<time>.<ext>` when none is given (a relative path goes in
    /// `~/Downloads` too).
    pub fn export_request(&self, arg: &str) -> Result<ExportRequest, Notice> {
        let args = match parse_args(arg) {
            Ok(a) => a,
            Err(ArgsError::UnknownFormat(format)) => {
                return Err(Notice::new(Msg::ExportUnknownFormat { format }, Level::Error));
            }
            Err(ArgsError::BadOption(option)) => {
                return Err(Notice::new(Msg::ExportBadOption { option }, Level::Error));
            }
        };
        let folder = self.export_folder();
        let path = match &args.path {
            Some(p) => Some(
                expand_path(p, self.home().as_deref(), &folder)
                    .ok_or_else(|| Notice::new(Label::ExportUsage, Level::Error))?,
            ),
            None => None,
        };
        let format = match (args.format, &path) {
            (Some(f), _) => f,
            (None, Some(p)) => ExportFormat::of_path(p).ok_or_else(|| {
                Notice::new(Msg::ExportUnknownExtension { path: p.display().to_string() }, Level::Error)
            })?,
            (None, None) => ExportFormat::Csv,
        };
        // CSV's options are CSV's; TSV takes its header line only, Excel the NULL text only.
        let ignored = match format {
            ExportFormat::Csv => false,
            ExportFormat::Tsv => args.given.iter().any(|k| *k != "header"),
            ExportFormat::Xlsx => args.given.iter().any(|k| *k != "null"),
            _ => !args.given.is_empty(),
        };
        if ignored {
            return Err(Notice::new(Label::ExportCsvOptionsOnly, Level::Error));
        }
        let default_path = path.is_none();
        let path = path.unwrap_or_else(|| self.default_export_path(format));
        Ok(ExportRequest {
            scope: args.scope.unwrap_or(ExportScope::All),
            format,
            csv: args.csv,
            path,
            default_path,
            overwrite: false,
        })
    }

    /// The `results.export` action (`:export` alone too): with the explorer focused, its
    /// export of tables (the progress view while one runs); else the export dialog on the
    /// active tab's result, or, without rows to export, the explorer's export's view while
    /// there is one.
    pub(super) fn export_action(&mut self) {
        if self.focus == Focus::Tree {
            return self.explorer_export();
        }
        if !super::action::has_rows(self) && self.tables_export().is_some() {
            return self.show_tables_export();
        }
        self.open_export_dialog();
    }

    /// Where exports go by default: `~/Downloads` (the writer falls back to the home folder
    /// when it is missing).
    pub(super) fn export_folder(&self) -> PathBuf {
        self.home().map(|h| h.join("Downloads")).unwrap_or_default()
    }

    /// `~/Downloads/<name>-<YYYYMMDD-HHMMSS>.<ext>`: the table's name for a table tab, else the
    /// tab's.
    pub(super) fn default_export_path(&self, format: ExportFormat) -> PathBuf {
        let stamp = datarig_core::local_time::file_stamp(std::time::SystemTime::now());
        self.export_folder().join(format!("{}-{stamp}.{}", self.export_stem(), format.extension()))
    }

    /// The name of the active tab's exports: its table's for a table tab, else the tab's.
    pub(super) fn export_stem(&self) -> String {
        let t = self.tab();
        let name = match &t.doc.table {
            Some(table) => table.name.clone(),
            None => crate::widgets::tabbar::document_name(self, t),
        };
        file_stem(&name)
    }

    /// Whether tab `id` has an export (asking, opening its file, or writing).
    pub fn exporting(&self, id: TabId) -> bool {
        self.exports.jobs.contains_key(&id) || self.exports.texts.values().any(|t| t.tab == id)
    }

    /// Start `req` on the active tab's result (one export per tab).
    pub fn start_export(&mut self, req: ExportRequest) {
        // Key columns a lock kept from being read: read again for this export (said below).
        self.keys_read_again_now();
        let id = self.tab().id;
        if self.exports.jobs.contains_key(&id) {
            return self.flash(Notice::new(Label::ExportBusyTab, Level::Warning));
        }
        if let ExportFormat::Csv = req.format
            && let Err(e) = req.csv.check()
        {
            let label = match e {
                BadDelimited::Delimiter => Label::ExportBadDelimiter,
                BadDelimited::Null => Label::ExportBadNull,
            };
            return self.flash(Notice::new(label, Level::Warning));
        }
        let what = match req.scope {
            ExportScope::Selection => CopyWhat::Cell,
            ExportScope::Fetched | ExportScope::All => CopyWhat::Every,
        };
        let Some(b) = self.export_block(what) else {
            return self.flash(Notice::new(Label::ExportNothing, Level::Warning));
        };
        // Every row of a result fetched to its end is the rows fetched.
        let db = req.scope == ExportScope::All && b.partial;
        let (intent, read_in, snapshot, pending) = {
            let t = self.tab();
            let Results::Rows(rs) = &t.results else { return };
            // The rows held are written as read, not as the grid shows them over pending or
            // applied changes: refused. Every row read again holds the applied ones.
            if !db && pending_in(rs, req.scope, &b) {
                return self.flash(Notice::new(Label::ExportEditedPending, Level::Warning));
            }
            if !db && rs.edit.applied.is_some() {
                return self.flash(Notice::new(Label::ExportEdited, Level::Warning));
            }
            let pending = !rs.edit.batch.is_empty();
            let read_in = if db { ReadIn::first(t.exec.values.as_ref()) } else { rs.read_in.clone() };
            let snapshot = if db { None } else { Some(rs.rows.snapshot(b.rows.clone())) };
            (Intent::of(t), read_in, snapshot, pending)
        };
        let spec = match self.export_spec(&b.cols, &req, &read_in, db) {
            Ok(s) => s,
            Err(n) => return self.flash(n),
        };
        let snapshot = match snapshot {
            Some(Ok(s)) => Some(s),
            Some(Err(fault)) => {
                let reason = self.fault_text("export.read_failed", &fault);
                return self.flash(Notice::new(Msg::ExportFailedEmpty { reason }, Level::Error));
            }
            None => None,
        };
        if db && let Err(n) = self.export_db_checks(id) {
            return self.tab_status(id, n);
        }
        if db && pending {
            self.flash(Notice::new(Label::ExportPendingLeftOut, Level::Warning));
        }
        self.exports.seq += 1;
        let total = snapshot.as_ref().map(|s| (s.len() as u64, true));
        let (in_block, sql) = (self.tab().exec.in_block, self.export_sql(id));
        let job = Job {
            id: self.exports.seq,
            intent,
            request: req.clone(),
            spec,
            plan: Plan::Local,
            stage: Stage::Preflight,
            own: false,
            started: self.now(),
            rows: 0,
            bytes: 0,
            total,
            path: req.path.clone(),
            ctl: None,
            writer: None,
            noted: false,
            snapshot,
            db,
            told: false,
            cancelled: false,
            finishing: false,
            in_block,
            last_chunk: None,
            estimate: None,
        };
        self.exports.jobs.insert(id, job);
        if !db {
            return self.export_launch(id);
        }
        // Every row: the statement runs again on the tab's session; a table tab's own query
        // outside the user's block is read by the table's key, once its structure says it.
        match self.export_keyset_table(id) {
            Some((pid, table)) => {
                let generation = self.conns.get(pid).map_or(0, |c| c.generation);
                if let Some(j) = self.exports.jobs.get_mut(&id) {
                    let (schema, name) = (table.schema.clone(), table.name.clone());
                    j.stage = Stage::Structure { profile: pid, schema, table: name, generation };
                }
                self.tab_status(id, Notice::new(Label::ExportReadingKey, Level::Info));
                self.send_meta(pid, DbCommand::LoadStructure { schema: table.schema, table: table.name });
            }
            None => self.export_stream(id, sql, None),
        }
    }

    /// The statement every row of tab `id`'s result is read again with: a table tab's query
    /// with its cap written when it has one (its rows stop there), else the statement the rows
    /// came from.
    pub(super) fn export_sql(&self, id: TabId) -> String {
        match self.table_capped_sql(id) {
            Some(sql) => sql,
            None => self.tabs.get(id).map(|t| t.shown_sql().trim().to_string()).unwrap_or_default(),
        }
    }

    /// The table of table tab `id` when every row of its result may be read by the table's key:
    /// its query is the table's own (no filter, no order, no cap), outside the user's block, in
    /// the profile's own database, with a metadata session to read the key on (without one,
    /// nothing would answer). Filtered rows are read by running their statement again.
    pub(super) fn export_keyset_table(&self, id: TabId) -> Option<(ProfileId, TableRef)> {
        let t = self.tabs.get(id)?;
        let table = t.doc.table.clone()?;
        let pid = t.profile?;
        let shown = t.doc.table_query.as_ref().and_then(|q| q.shown.as_ref());
        let plain = match shown {
            Some(shown) => self
                .table_name(id)
                .is_some_and(|name| super::table_query::same_query(shown, &datarig_core::query::Query::table(name))),
            None => true,
        };
        // With its invisible columns chosen, the table's own read names them after `*`.
        let d = self.tab_dialect(id)?;
        let own_sql = match shown.map(|q| q.with_invisible.as_slice()).filter(|n| !n.is_empty()) {
            Some(names) => datarig_core::query::select_from(d, &table.schema, &table.name, names),
            None => table.query(d),
        };
        let own = plain && t.shown_sql().trim() == own_sql;
        let meta = self.structure_on(pid) && self.conns.get(pid).is_some_and(|c| c.meta.is_some());
        (own && !t.exec.in_block && t.context.database.is_none() && meta).then_some((pid, table))
    }

    /// How tab `id`'s result is read by the key of its table `schema.table`, whose structure is
    /// `s`: `None` when it has no key that fits, or the result is not the table's columns.
    pub(super) fn export_keyset(&self, id: TabId, schema: &str, table: &str, s: &TableStructure) -> Option<Keyset> {
        let t = self.tabs.get(id)?;
        let d = self.tab_dialect(id)?;
        let Fact::Known(rules) = d.engine().spec().export else { return None };
        let text_ok = rules.text_read_whole(t.exec.values.as_ref());
        let Results::Rows(rs) = &t.results else { return None };
        let metas: Vec<ColumnMeta> = rs.columns.iter().map(|c| c.meta.clone()).collect();
        // The table's columns `SELECT *` reads (none the structure says is invisible), then the
        // invisible ones the tab's read names (each one the structure says is invisible).
        let names = t.doc.table_query.as_ref().and_then(|q| q.shown.as_ref()).map(|q| q.with_invisible.clone());
        let names = names.unwrap_or_default();
        if !names.iter().all(|n| s.columns.iter().any(|c| c.name == *n && c.invisible)) {
            return None;
        }
        let visible = s.columns.iter().filter(|c| !c.invisible).map(|c| c.name.clone());
        let table_columns: Vec<String> = visible.chain(names.iter().cloned()).collect();
        keyset::table_key(s)
            .and_then(|key| Keyset::new(d, schema, table, &key, &metas, &table_columns, text_ok))
            .ok()
            .map(|k| k.with_invisible(names))
    }

    /// Why every row of tab `id`'s result cannot be read again for an export now.
    pub(super) fn export_db_checks(&self, id: TabId) -> Result<(), Notice> {
        let t = self.tabs.get(id).ok_or_else(|| Notice::new(Label::ExportNothing, Level::Warning))?;
        if t.exec.running.is_some() || self.is_queued(id) {
            let key = self.key_for(Action::CancelQuery, Ctx::Nav);
            return Err(Notice::new(Msg::QueryBusy { key }, Level::Warning));
        }
        let pid = t.profile.ok_or_else(|| Notice::new(Label::ExportStale, Level::Warning))?;
        if !self.profile_capabilities(Some(pid)).is_some_and(|c| c.export) {
            return Err(Notice::new(Label::ExportUnsupportedDriver, Level::Warning));
        }
        if !(self.answer_here() || self.kept_answer_here()) {
            return Err(Notice::new(Label::ExportStale, Level::Warning));
        }
        if t.exec.in_block && t.exec.tx_aborted {
            return Err(Notice::new(Label::ExportTxAborted, Level::Warning));
        }
        let sql = self.export_sql(id);
        let statements = vec![sql.clone()];
        if let Some(refused) =
            self.unsupported(id, &statements).or_else(|| self.read_only_refusal(id, pid, &statements))
        {
            return Err(refused);
        }
        let risk = t.exec.prepared.fresh().classify(&sql);
        if risk.class != datarig_core::sql::risk::Class::Read || risk.writes {
            let sql = super::runlog::excerpt(&sql, 60);
            return Err(Notice::new(Msg::ExportNotARead { sql }, Level::Warning));
        }
        Ok(())
    }

    /// The table's structure came for an export waiting for its key: read by its key when it
    /// has one that fits, else with one statement. `Some` for a structure an export waited for.
    pub(super) fn export_structure_came(
        &mut self,
        profile: ProfileId,
        schema: &str,
        table: &str,
        result: Result<&TableStructure, &DbError>,
    ) {
        let waiting: Vec<TabId> = self
            .exports
            .jobs
            .iter()
            .filter(|(_, j)| {
                matches!(&j.stage, Stage::Structure { profile: p, schema: s, table: t, .. }
                    if *p == profile && s == schema && t == table)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in waiting {
            if !self.exports.jobs.get(&id).is_some_and(|j| j.intent.holds(self)) {
                self.drop_export(id, Notice::new(Label::ExportStale, Level::Warning));
                continue;
            }
            let Some(t) = self.tabs.get(id) else { continue };
            let sql = t.shown_sql().trim().to_string();
            let Ok(s) = result else {
                // No structure, no key: one statement.
                self.export_stream(id, sql, None);
                continue;
            };
            if !matches!(t.results, Results::Rows(_)) {
                continue;
            }
            let keyset = self.export_keyset(id, schema, table, s);
            let estimate = s.estimated_rows;
            if let Some(j) = self.exports.jobs.get_mut(&id) {
                j.estimate = estimate;
                j.own = true;
            }
            match keyset {
                Some(k) => {
                    if let Some(j) = self.exports.jobs.get_mut(&id) {
                        j.total = estimate.map(|e| (e, false));
                        j.plan = Plan::Keyset(k);
                    }
                    self.export_launch(id);
                }
                None => self.export_stream(id, sql, estimate),
            }
        }
    }

    /// Every row of tab `id`'s result with its statement `sql` once, streamed: asked first when
    /// it is not on the allowlist, or in a read-only or prod-like environment.
    /// Why every row of tab `id`'s result read with `sql` once is asked first: the statement
    /// is not on the allowlist (why, in words), and the profile's environment is read-only or
    /// prod-like (its name). Neither: it is not asked. The dialog's note says the same.
    pub(super) fn export_asks(&self, id: TabId, sql: &str) -> (Option<String>, Option<String>) {
        let Some(t) = self.tabs.get(id) else { return (None, None) };
        let rerun =
            t.exec.prepared.repeatable(sql).err().map(|why| self.i18n.msg(&super::pages::why(&why)).to_string());
        let environment = t.profile.filter(|pid| {
            let rules = self.rules_of(*pid);
            rules.read_only || rules.confirm.writes()
        });
        let environment = environment
            .map(|pid| self.environment_name(pid).unwrap_or_else(|| datarig_core::policy::DEFAULT.to_string()));
        (rerun, environment)
    }

    fn export_stream(&mut self, id: TabId, sql: String, estimate: Option<u64>) {
        if self.tabs.get(id).and_then(|t| t.profile).is_none() {
            return;
        }
        let (rerun, environment) = self.export_asks(id, &sql);
        let guard = if rerun.is_none() { ExportGuard::Repeatable } else { ExportGuard::Confirmed };
        let Some(j) = self.exports.jobs.get_mut(&id) else { return };
        j.plan = Plan::Stream { sql: sql.clone(), guard };
        j.estimate = j.estimate.or(estimate);
        j.total = j.estimate.map(|e| (e, false));
        if rerun.is_none() && environment.is_none() {
            return self.export_launch(id);
        }
        // Another question is open, or (when this one opens by itself, once the table's
        // structure came) any dialog: not asked over it.
        let own = self.overlays.in_background() || self.exports.jobs.get(&id).is_some_and(|j| j.own);
        if self.overlays.confirm().is_some() || (own && !self.may_open_by_itself(false)) {
            return self.drop_export(id, Notice::new(Label::ExportQuestionBusy, Level::Warning));
        }
        let Some(j) = self.exports.jobs.get_mut(&id) else { return };
        // Ask: what it does to the server while it runs, and why it runs again.
        j.stage = Stage::Asking;
        let (in_block, estimate) = (j.in_block, j.estimate);
        let mut details = Vec::new();
        if let Some(why) = rerun {
            details.push(Msg::ExportConfirmRerun { why });
        }
        details.push(Msg::Label(Label::ExportConfirmLock));
        if let Some(count) = estimate {
            details.push(Msg::ExportConfirmEstimate { count });
        }
        if in_block {
            details.push(Msg::Label(Label::ExportConfirmInTx));
        }
        if let Some(environment) = environment {
            details.push(Msg::ExportConfirmEnvironment { environment });
        }
        let format = self.exports.jobs.get(&id).map(|j| self.i18n.label(j.request.format.label()).to_string());
        let path = self.exports.jobs.get(&id).map(|j| j.request.path.display().to_string());
        self.exports.asking = Some(id);
        let ask = |app: &mut Self| {
            app.confirm(
                Label::ExportConfirmTitle,
                Label::ExportConfirmTitle,
                Label::ExportConfirmKeys,
                ConfirmAction::ExportStart,
            )
        };
        match own {
            true => self.by_itself(ask),
            false => ask(self),
        }
        if let Some(c) = self.overlays.pushed_confirm_mut().filter(|c| c.action == ConfirmAction::ExportStart) {
            c.text = Msg::ExportConfirmText { format: format.unwrap_or_default(), path: path.unwrap_or_default() };
            c.details = details;
            c.statement = Some(super::overlay::ConfirmStatement::new(sql));
        }
    }

    /// The question about starting (or about the file in the way) was answered.
    pub(super) fn export_answered(&mut self, yes: bool, replace: bool) {
        if let Some(job) = self.exports.asking_text.take() {
            let Some(t) = self.exports.texts.remove(&job) else { return };
            if !yes {
                return self.export_said(t.tab, Notice::new(Label::ExportKept, Level::Info));
            }
            return self.start_text_export(t, true);
        }
        let Some(id) = self.exports.asking.take() else { return };
        if !yes {
            let label = if replace { Label::ExportKept } else { Label::ExportDeclined };
            return self.drop_export(id, Notice::new(label, Level::Info));
        }
        if !self.exports.jobs.get(&id).is_some_and(|j| j.intent.holds(self)) {
            return self.drop_export(id, Notice::new(Label::ExportStale, Level::Warning));
        }
        if let Some(j) = self.exports.jobs.get_mut(&id)
            && replace
        {
            j.request.overwrite = true;
        }
        self.export_launch(id);
    }

    /// Forget tab `id`'s export before its writer started, saying `why`.
    fn drop_export(&mut self, id: TabId, why: Notice) {
        if let Some(j) = self.exports.jobs.remove(&id)
            && let Some(ctl) = j.ctl
        {
            let _ = ctl.send(Ctl::Fail(Failure::Stale));
        }
        self.export_said(id, why);
    }

    /// Start tab `id`'s job's writer: it opens the file and says so ([`ExportNews::Ready`]).
    fn export_launch(&mut self, id: TabId) {
        let out = self.export_out();
        let home = self.home();
        let Some(j) = self.exports.jobs.get_mut(&id) else { return };
        j.stage = Stage::Preflight;
        let source = match j.snapshot.take() {
            Some(s) => Source::Local(s),
            None => Source::Db(None),
        };
        let fallback = if j.request.default_path { home } else { None };
        let (ctl, writer) = spawn_writer(
            j.id,
            To::Tab(id),
            Some(j.spec.clone()),
            j.request.path.clone(),
            j.request.overwrite,
            fallback,
            source,
            out,
        );
        j.ctl = Some(ctl);
        j.writer = writer;
        let format = self.i18n.label(j.request.format.label()).to_string();
        let path = j.request.path.display().to_string();
        let m = match &j.plan {
            Plan::Keyset(k) => Msg::ExportStartedKeyset { format, path, table: format!("{}.{}", k.schema, k.table) },
            Plan::Stream { .. } if j.in_block => Msg::ExportStartedInTx { format, path },
            _ => Msg::ExportStarted { format, path },
        };
        // The run's Messages get it once the export really starts ([`App::export_noted`]).
        self.tab_status(id, Notice::new(m, Level::Info));
    }

    fn export_out(&mut self) -> Out {
        match &self.tx {
            Some(tx) => Out::App(tx.clone()),
            None => Out::Local(self.exports.local.get_or_insert_with(mpsc::channel).0.clone()),
        }
    }

    /// Headless (without the event loop's channel): hand the export writers' events to the app,
    /// waiting up to `wait` for the first one. How many came.
    pub fn pump_exports(&mut self, wait: Duration) -> usize {
        let mut evs = Vec::new();
        if let Some((_, rx)) = &self.exports.local {
            if let Ok(ev) = rx.recv_timeout(wait) {
                evs.push(ev);
            }
            while let Ok(ev) = rx.try_recv() {
                evs.push(ev);
            }
        }
        let n = evs.len();
        for ev in evs {
            self.on_app_event(ev);
        }
        n
    }

    /// Write `t`'s text to its file on a writer thread (`overwrite`: replacing the file there
    /// was confirmed); its one message comes when it ends ([`App::on_export_event`]).
    pub(super) fn start_text_export(&mut self, t: TextJob, overwrite: bool) {
        self.exports.seq += 1;
        let (job, tab, out) = (self.exports.seq, t.tab, self.export_out());
        let (text, path, fallback) = (t.text.clone(), t.path.clone(), t.fallback.clone());
        self.exports.texts.insert(job, t);
        let thread_out = out.clone();
        let spawned = std::thread::Builder::new().name("datarig-export".into()).spawn(move || {
            let mut end = EndGuard { out: thread_out, job, to: To::Tab(tab), sent: false, partial: Default::default() };
            let outcome = write_text(&end, &text, path, overwrite, fallback);
            end.send(ExportNews::Ended(outcome));
            end.sent = true;
        });
        match spawned {
            Ok(writer) => self.keep_writer(Some(writer)),
            Err(_) => {
                let news = ExportNews::Ended(Outcome::Failed { why: Failure::Internal, rows: 0, partial: None });
                out.send(AppEvent::Export(ExportEvent { job, tab, news }));
            }
        }
    }

    /// A writer thread quitting waits for (a text's, an explorer export's table's).
    fn keep_writer(&mut self, writer: Option<std::thread::JoinHandle<()>>) {
        self.exports.text_writers.retain(|w| !w.is_finished());
        self.exports.text_writers.extend(writer);
    }

    /// Text job `job` ended: asked when its file is in the way, else its one message.
    fn text_export_ended(&mut self, job: u64, outcome: Outcome) {
        let Some(t) = self.exports.texts.get(&job) else { return };
        let tab = t.tab;
        let notice = match outcome {
            Outcome::Exists { .. } if !self.may_open_by_itself(false) => {
                self.exports.texts.remove(&job);
                Notice::new(Label::ExportQuestionBusy, Level::Warning)
            }
            Outcome::Exists { path, .. } => {
                self.exports.asking_text = Some(job);
                self.by_itself(|app| {
                    app.confirm(
                        Label::ExportReplaceTitle,
                        Label::ExportReplaceTitle,
                        Label::ExportReplaceKeys,
                        ConfirmAction::ExportReplace,
                    )
                });
                if let Some(c) = self.overlays.pushed_confirm_mut().filter(|c| c.action == ConfirmAction::ExportReplace)
                {
                    c.text = Msg::ExportReplaceText { path: path.display().to_string() };
                }
                return;
            }
            Outcome::Done { path, .. } => {
                let done = self.exports.texts.remove(&job).map(|t| t.done);
                let Some(done) = done else { return };
                Notice::new(done(path.display().to_string()), Level::Success)
            }
            Outcome::Failed { why, .. } => {
                self.exports.texts.remove(&job);
                Notice::new(Msg::ExportFailedEmpty { reason: self.export_failure_text(&why) }, Level::Error)
            }
            // A text is written whole: it is never cancelled or dropped.
            Outcome::Cancelled { .. } | Outcome::Dropped { .. } => {
                self.exports.texts.remove(&job);
                Notice::new(Label::ExportCancelledEmpty, Level::Warning)
            }
        };
        self.export_said(tab, notice);
    }

    /// An event of an export's writer.
    pub(super) fn on_export_event(&mut self, ev: ExportEvent) {
        let ExportEvent { job, tab, news } = ev;
        if self.exports.texts.contains_key(&job) {
            if let ExportNews::Ended(outcome) = news {
                self.text_export_ended(job, outcome);
            }
            return;
        }
        let ours = self.exports.jobs.get(&tab).is_some_and(|j| j.id == job);
        match news {
            ExportNews::Ready { path } => {
                if !ours {
                    return;
                }
                if let Some(j) = self.exports.jobs.get_mut(&tab) {
                    j.path = path;
                    j.stage = Stage::Running;
                }
                if self.exports.jobs.get(&tab).is_some_and(|j| j.db) {
                    self.export_first_statement(tab);
                } else {
                    self.export_noted(tab);
                }
            }
            ExportNews::Progress { rows, bytes } => {
                if !ours {
                    return;
                }
                if let Some(j) = self.exports.jobs.get_mut(&tab) {
                    j.rows = rows;
                    j.bytes = bytes;
                }
                let progress = self.export_progress(tab);
                if let (Some(m), false) = (progress, self.exports.jobs.get(&tab).is_some_and(|j| j.db)) {
                    self.tab_status(tab, Notice::new(m, Level::Info));
                }
            }
            ExportNews::Finishing { rows } => {
                if !ours {
                    return;
                }
                if let Some(j) = self.exports.jobs.get_mut(&tab) {
                    j.rows = rows;
                    j.finishing = true;
                }
                // No statement runs any more: said whatever the rows came from.
                if let Some(m) = self.export_progress(tab) {
                    self.tab_status(tab, Notice::new(m, Level::Info));
                }
            }
            ExportNews::Ended(outcome) => self.export_ended(tab, job, ours, outcome),
            // A tab's writer always has its spec.
            ExportNews::Columns(_) => {}
        }
    }

    /// The writer opened the file: the first statement of tab `id`'s export goes to its session,
    /// while the tab still shows the result it was asked from.
    fn export_first_statement(&mut self, id: TabId) {
        let holds = self.exports.jobs.get(&id).is_some_and(|j| j.intent.holds(self));
        let busy = self.tabs.get(id).is_none_or(|t| t.exec.running.is_some() || t.exec.session.is_none());
        let Some(j) = self.exports.jobs.get_mut(&id) else { return };
        // Cancelled while the file opened: the writer stops (it may have the cancel already).
        if j.cancelled {
            j.told = true;
            if let Some(ctl) = &j.ctl {
                let _ = ctl.send(Ctl::Cancel);
            }
            return;
        }
        if !holds || busy {
            j.told = true;
            if let Some(ctl) = &j.ctl {
                let _ = ctl.send(Ctl::Fail(Failure::Stale));
            }
            return;
        }
        let Some(j) = self.exports.jobs.get(&id) else { return };
        let (sql, guard) = match &j.plan {
            Plan::Stream { sql, guard } => (sql.clone(), *guard),
            Plan::Keyset(k) => (k.first(), ExportGuard::Keyset),
            Plan::Local => return,
        };
        // Checked as the policy is now before anything changes: a refused export leaves a held
        // portal open and is not said to start.
        if let Some(why) = self.export_refused_now(id, &sql) {
            if let Some(j) = self.exports.jobs.get_mut(&id) {
                j.told = true;
                if let Some(ctl) = &j.ctl {
                    let _ = ctl.send(Ctl::Fail(Failure::Refused(why)));
                }
            }
            return;
        }
        let now = self.now();
        let Some(t) = self.tabs.get_mut(id) else { return };
        // A held portal is closed first (its rows stay): the statement runs again.
        let qid = t.exec.query_id;
        if matches!(t.exec.paging, Paging::Open { .. }) {
            t.exec.paging = Paging::Replaced;
            t.exec.rerun_ok = t.exec.prepared.repeatable(t.answer_sql()).is_ok();
            self.send_tab(id, DbCommand::ClosePortal { id: qid });
        }
        let Some(t) = self.tabs.get_mut(id) else { return };
        t.exec.running = Some(Running {
            id: qid,
            started: now,
            fetch: false,
            count: false,
            estimate: false,
            cancelling: None,
            stopping: false,
            refused: false,
            export: true,
            apply: false,
            peek: false,
        });
        self.export_noted(id);
        self.export_send(id, sql, guard);
    }

    /// Tab `id`'s export starts for real (its file is open, its statement is being sent): said
    /// in the run's Messages, once, with what is sent to the server for the user.
    fn export_noted(&mut self, id: TabId) {
        let Some(j) = self.exports.jobs.get_mut(&id).filter(|j| !j.noted) else { return };
        j.noted = true;
        let format = self.i18n.label(j.request.format.label()).to_string();
        let path = j.path.display().to_string();
        let started = match &j.plan {
            Plan::Keyset(k) => Msg::ExportStartedKeyset { format, path, table: format!("{}.{}", k.schema, k.table) },
            Plan::Stream { .. } if j.in_block => Msg::ExportStartedInTx { format, path },
            _ => Msg::ExportStarted { format, path },
        };
        let sent = match &j.plan {
            Plan::Stream { sql, .. } => Some(Msg::ExportRunsAgain { sql: super::runlog::excerpt(sql, 120) }),
            Plan::Keyset(k) => Some(Msg::ExportRunsInChunks { sql: super::runlog::excerpt(&k.first(), 120) }),
            Plan::Local => None,
        };
        if let Some(t) = self.tabs.get_mut(id) {
            t.exec.run.notes.push(Notice::new(started, Level::Info));
            if let Some(sent) = sent {
                t.exec.run.notes.push(Notice::new(sent, Level::Info));
            }
        }
    }

    /// Send statement `sql` of tab `id`'s export with a channel of its own, handed to the writer.
    /// Checked again first, as the policy is now: a table tab's shown filter and the read-only
    /// rule (the environment may have changed while the dialog or the file waited); refused,
    /// nothing is sent and the export ends saying why.
    fn export_send(&mut self, id: TabId, sql: String, guard: ExportGuard) {
        if let Some(why) = self.export_refused_now(id, &sql) {
            if let Some(t) = self.tabs.get_mut(id) {
                t.exec.running = None;
            }
            if let Some(j) = self.exports.jobs.get_mut(&id) {
                j.told = true;
                if let Some(ctl) = &j.ctl {
                    let _ = ctl.send(Ctl::Fail(Failure::Refused(why)));
                }
            }
            return;
        }
        let Some(j) = self.exports.jobs.get(&id) else { return };
        let Some(ctl) = j.ctl.as_ref() else { return };
        let (sink, rx) = tokio::sync::mpsc::channel(CHANNEL_BATCHES);
        let _ = ctl.send(Ctl::Rows(rx));
        let qid = self.tabs.get(id).map_or(0, |t| t.exec.query_id);
        self.send_tab(id, DbCommand::Export { id: qid, sql, guard, sink, batch: BATCH_ROWS });
    }

    /// Why statement `sql` of tab `id`'s export may not be sent now, in words.
    fn export_refused_now(&self, id: TabId, sql: &str) -> Option<String> {
        if let Err(why) = self.table_recheck(id) {
            return Some(self.i18n.msg(&Msg::TableFilterRefused { why }).to_string());
        }
        let pid = self.tabs.get(id)?.profile?;
        let refused = self.read_only_refusal(id, pid, &[sql.to_string()])?;
        Some(refused.render(&self.i18n).to_string())
    }

    /// The session answered a statement of tab `id`'s export: the next chunk, or the end.
    pub(super) fn on_exported(&mut self, id: TabId, qid: u64, result: Result<ExportRead, DbError>, cancelled: bool) {
        let Some(t) = self.tabs.get_mut(id) else { return };
        if t.exec.query_id != qid || !t.exec.running.is_some_and(|r| r.export) {
            return;
        }
        let Some(j) = self.exports.jobs.get_mut(&id) else {
            t.exec.running = None;
            return;
        };
        let next = match (&result, &j.plan) {
            (Ok(read), Plan::Keyset(k)) if !j.cancelled && read.complete && read.rows == k.chunk => {
                // A chunk that would read the same rows again ends it (no key literal may repeat).
                Some(
                    read.last
                        .as_deref()
                        .and_then(|last| k.after(last))
                        .filter(|sql| j.last_chunk.as_ref() != Some(sql)),
                )
            }
            _ => None,
        };
        if let Some(Some(sql)) = &next {
            j.last_chunk = Some(sql.clone());
        }
        match next {
            Some(Some(sql)) => return self.export_send(id, sql, ExportGuard::Keyset),
            Some(None) => {
                t.exec.running = None;
                j.told = true;
                if let Some(ctl) = &j.ctl {
                    let _ = ctl.send(Ctl::Fail(Failure::Key));
                }
                return;
            }
            None => {}
        }
        t.exec.running = None;
        j.told = true;
        let msg = match result {
            _ if j.cancelled || cancelled => Ctl::Cancel,
            Ok(read) if read.complete => Ctl::Finish,
            // The writer stopped reading (it failed): it says why itself.
            Ok(_) => return,
            Err(e) => Ctl::Fail(Failure::Db(e)),
        };
        if let Some(ctl) = &j.ctl {
            let _ = ctl.send(msg);
        }
    }

    /// Stop tab `id`'s export (the user's cancel): a statement it runs is cancelled with the
    /// tab's (the caller's); rows it writes from the result stop at the next chunk. Whether one
    /// ran.
    pub(super) fn stop_export(&mut self, id: TabId) -> bool {
        let Some(j) = self.exports.jobs.get_mut(&id) else { return false };
        j.cancelled = true;
        match j.stage {
            Stage::Structure { .. } | Stage::Asking => {
                if self.exports.asking == Some(id) {
                    self.exports.asking = None;
                    self.overlays.close(OverlayKind::Confirm);
                }
                self.drop_export(id, Notice::new(Label::ExportDeclined, Level::Warning));
            }
            Stage::Preflight | Stage::Running => {
                // Without a statement running, the writer stops on its own.
                let db_running = self.tabs.get(id).is_some_and(|t| t.exec.running.is_some_and(|r| r.export));
                if !db_running && let Some(ctl) = &j.ctl {
                    // Its workbook being made (the status said a cancel keeps nothing): dropped.
                    let _ = ctl.send(if j.finishing { Ctl::Drop } else { Ctl::Cancel });
                }
            }
        }
        true
    }

    /// The exports whose tab's statement ended without its answer (the session closed, was
    /// lost or rebound, the tab closed): their writer finishes with what it has, and says so.
    /// One waiting for its table's key whose metadata session is gone reads with one statement;
    /// one not started whose result changed ends, with a word.
    pub(super) fn sweep_exports(&mut self) {
        self.sweep_export_dialog();
        self.sweep_tables_export();
        self.follow_tables_stop();
        let mut ended = Vec::new();
        let mut no_key = Vec::new();
        for (id, j) in &self.exports.jobs {
            let tab = self.tabs.get(*id);
            match &j.stage {
                // Before anything ran: its tab, its result or (to run every row) its session went.
                Stage::Structure { .. } | Stage::Asking
                    if tab.is_none_or(|t| j.db && t.exec.session.is_none()) || !j.intent.holds(self) =>
                {
                    ended.push(*id)
                }
                // No metadata session, or another one than the key was asked of (its answer
                // will not come): one statement.
                Stage::Structure { profile, generation, .. }
                    if self.conns.get(*profile).is_none_or(|c| c.meta.is_none() || c.generation != *generation) =>
                {
                    no_key.push(*id)
                }
                Stage::Structure { .. } | Stage::Asking => {}
                // A local export goes on without its tab (its rows are its own).
                Stage::Preflight if j.db && tab.is_none() => ended.push(*id),
                Stage::Preflight => {}
                Stage::Running => {
                    if j.db
                        && !j.told
                        && j.ctl.is_some()
                        && tab.is_none_or(|t| !t.exec.running.is_some_and(|r| r.export))
                    {
                        ended.push(*id);
                    }
                }
            }
        }
        for id in no_key {
            // A question it opens comes by itself: a key typed as it comes up does not answer it.
            if let Some(j) = self.exports.jobs.get_mut(&id) {
                j.own = true;
            }
            let sql = self.tabs.get(id).map(|t| t.shown_sql().trim().to_string()).unwrap_or_default();
            self.export_stream(id, sql, None);
        }
        for id in ended {
            let Some(j) = self.exports.jobs.get(&id) else { continue };
            match j.stage {
                Stage::Structure { .. } | Stage::Asking => {
                    // Its question closes by itself: its `y` may be on its way.
                    if self.exports.asking == Some(id) {
                        self.exports.asking = None;
                        self.overlays.close(OverlayKind::Confirm);
                        self.guard_answers(Label::ExportStale);
                    }
                    self.forget_export(id, Notice::new(Label::ExportStale, Level::Warning));
                }
                // Cancelled, and its session closed under it: cancelled, said now (a writer that
                // waits on its file would say it late, or never).
                _ if j.cancelled => {
                    let partial = partial_path(&j.path).display().to_string();
                    if let Some(j) = self.exports.jobs.remove(&id) {
                        if let Some(ctl) = &j.ctl {
                            let _ = ctl.send(Ctl::Cancel);
                        }
                        self.exports.quiet.insert(j.id);
                    }
                    self.export_said(id, Notice::new(Msg::ExportCancelledClosed { path: partial }, Level::Warning));
                }
                _ => {
                    let lost = self.tabs.get(id).is_some_and(|t| t.exec.state == SessionState::Lost);
                    let drops = match self.tab_prepared_language(id).engine().spec().export {
                        Fact::Known(rules) => rules.drops_slow_readers(),
                        Fact::No(_) | Fact::Unknown(_) => false,
                    };
                    let why = if lost && drops { Failure::MySqlLost } else { Failure::SessionEnded };
                    let Some(j) = self.exports.jobs.get_mut(&id) else { continue };
                    if let Some(ctl) = j.ctl.take() {
                        let _ = ctl.send(Ctl::Fail(why));
                    }
                }
            }
        }
    }

    /// Forget tab `id`'s export that never started (its writer did not run), saying `why` once:
    /// in the tab's status, or the status bar when the tab is gone.
    fn forget_export(&mut self, id: TabId, why: Notice) {
        self.exports.jobs.remove(&id);
        self.export_said(id, why);
    }

    /// The one message of an export of tab `tab`: in its Messages and status, and said at once
    /// (the status bar when the tab is gone).
    fn export_said(&mut self, tab: TabId, notice: Notice) {
        if let Some(t) = self.tabs.get_mut(tab) {
            t.exec.run.notes.push(notice.clone());
        }
        if self.tabs.get(tab).is_some() {
            self.tab_status(tab, notice.clone());
        } else {
            self.show_status(notice.clone());
        }
        if self.tab().id == tab || self.tabs.get(tab).is_none() {
            self.flash(notice);
        }
    }

    /// Quitting: every export stops and ends its file (a partial file whose format is ended; a
    /// workbook is dropped, its partial file removed), waiting a moment for the writers, those
    /// of the texts written whole too (they end by themselves).
    pub(super) fn end_exports_for_quit(&mut self) {
        let jobs: Vec<Job> = self.exports.jobs.drain().map(|(_, j)| j).collect();
        self.exports.texts.clear();
        let table = self.end_tables_export_for_quit();
        let mut writers = std::mem::take(&mut self.exports.text_writers);
        writers.extend(table);
        for j in jobs {
            if let Some(ctl) = &j.ctl {
                // The rows stop; a workbook still being made when the app exits would be part of a
                // ZIP, so it is dropped (its partial file removed) rather than left half written.
                let _ = ctl.send(Ctl::Cancel);
                let _ = ctl.send(Ctl::Drop);
            }
            writers.extend(j.writer);
        }
        let deadline = Instant::now() + QUIT_WAIT;
        while writers.iter().any(|w| !w.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Tab `tab`'s export ended (`ours`: the job the tab has): the one message about it.
    fn export_ended(&mut self, tab: TabId, job_id: u64, ours: bool, outcome: Outcome) {
        let job = if ours { self.exports.jobs.remove(&tab) } else { None };
        // A late word of a job the app ended itself (its message said so already).
        if !ours && self.exports.quiet.remove(&job_id) {
            return;
        }
        // A statement still running for it needs no cancel: with nobody reading its channel the
        // session stops it at its next batch (a cancel sent now could reach the next statement).
        // The question opens by itself: never over another dialog.
        let free = self.may_open_by_itself(false);
        let notice = match outcome {
            // Cancelled before anything was written: nothing to ask.
            Outcome::Exists { .. } if job.as_ref().is_some_and(|j| j.cancelled) => {
                Notice::new(Label::ExportCancelledEmpty, Level::Warning)
            }
            // Another dialog is open: not asked over it.
            Outcome::Exists { .. } if ours && !free => Notice::new(Label::ExportQuestionBusy, Level::Warning),
            Outcome::Exists { path, rows } if ours => {
                // Asked (it opens by itself): replace it, or keep it.
                if let Some(j) = job {
                    let job = Job { ctl: None, writer: None, stage: Stage::Asking, own: true, snapshot: rows, ..j };
                    self.exports.jobs.insert(tab, job);
                    self.exports.asking = Some(tab);
                    self.by_itself(|app| {
                        app.confirm(
                            Label::ExportReplaceTitle,
                            Label::ExportReplaceTitle,
                            Label::ExportReplaceKeys,
                            ConfirmAction::ExportReplace,
                        )
                    });
                    if let Some(c) =
                        self.overlays.pushed_confirm_mut().filter(|c| c.action == ConfirmAction::ExportReplace)
                    {
                        c.text = Msg::ExportReplaceText { path: path.display().to_string() };
                    }
                }
                return;
            }
            Outcome::Exists { .. } => return,
            Outcome::Done { rows, bytes, path, damaged, sheets } => {
                let path = path.display().to_string();
                let size = crate::text::human_bytes(bytes);
                let m = if damaged > 0 {
                    Msg::ExportDoneDamaged { count: rows, path, size, damaged: damaged.to_string() }
                } else if sheets > 1 {
                    Msg::ExportDoneSheets { count: rows, path, size, sheets: sheets.to_string() }
                } else {
                    Msg::ExportDone { count: rows, path, size }
                };
                Notice::new(m, Level::Success)
            }
            Outcome::Cancelled { rows, partial: Some(p) } => {
                Notice::new(Msg::ExportCancelled { count: rows, path: p.display().to_string() }, Level::Warning)
            }
            Outcome::Cancelled { partial: None, .. } => Notice::new(Label::ExportCancelledEmpty, Level::Warning),
            Outcome::Dropped { rows, first: None } => Notice::new(Msg::ExportDropped { count: rows }, Level::Warning),
            Outcome::Dropped { rows, first: Some(why) } => {
                let reason = self.export_first_text(&why);
                Notice::new(Msg::ExportDroppedAfter { count: rows, reason }, Level::Warning)
            }
            Outcome::Failed { why, rows, partial } => {
                let reason = self.export_failure_text(&why);
                let m = match partial {
                    Some(p) => Msg::ExportFailed { count: rows, reason, path: p.display().to_string() },
                    None => Msg::ExportFailedEmpty { reason },
                };
                Notice::new(m, Level::Error)
            }
        };
        self.export_said(tab, notice);
    }

    /// Why an export failed, in words.
    fn export_failure_text(&self, why: &Failure) -> String {
        match why {
            Failure::Io(fault, path) => {
                let error = self.fault_text("export.write_failed", fault);
                self.i18n.msg(&Msg::ExportWhyIo { path: path.display().to_string(), error }).to_string()
            }
            Failure::Read(fault) => {
                let error = self.fault_text("export.read_failed", fault);
                self.i18n.msg(&Msg::ExportWhyRead { error }).to_string()
            }
            Failure::NotAFile(p) => {
                self.i18n.msg(&Msg::ExportWhyNotAFile { path: p.display().to_string() }).to_string()
            }
            Failure::PartialInTheWay(p) => {
                self.i18n.msg(&Msg::ExportWhyPartialInTheWay { path: p.display().to_string() }).to_string()
            }
            Failure::TargetAppeared(p) => {
                self.i18n.msg(&Msg::ExportWhyTargetAppeared { path: p.display().to_string() }).to_string()
            }
            Failure::SchemaChanged => self.i18n.label(Label::ExportWhySchemaChanged).to_string(),
            Failure::NotWhole(r) => self.i18n.msg(&self.export_why_not_whole(r)).to_string(),
            Failure::SessionEnded => self.i18n.label(Label::ExportWhySessionEnded).to_string(),
            Failure::MySqlLost => self.i18n.label(Label::ExportWhyMysqlLost).to_string(),
            Failure::Stale => self.i18n.label(Label::ExportStale).to_string(),
            Failure::Refused(why) => why.clone(),
            Failure::Db(DbError::NotRepeatable(r)) => self.i18n.msg(&super::pages::why(r)).to_string(),
            Failure::Db(DbError::NotSupported) => self.i18n.label(Label::ExportWhyNotSupported).to_string(),
            Failure::Db(e) => self.db_error_text(e),
            Failure::Key => self.i18n.label(Label::ExportWhyKey).to_string(),
            Failure::TempFile(fault, folder) => {
                let error = self.fault_text("export.temp_failed", fault);
                self.i18n.msg(&Msg::ExportWhyTempFile { folder: folder.display().to_string(), error }).to_string()
            }
            // The rows before it are kept (row 1: there are none).
            Failure::TooLong(t) => {
                let (column, row, length) = (t.column.clone(), t.row.to_string(), t.chars.to_string());
                let m = if t.row > 1 {
                    Msg::ExportWhyTooLongKept { column, row, length }
                } else {
                    Msg::ExportWhyTooLongFirst { column, length }
                };
                self.i18n.msg(&m).to_string()
            }
            Failure::NotSaved { fault, first } => {
                let error = self.fault_text("export.xlsx_not_saved", fault);
                match first {
                    Some(first) => {
                        let first = self.export_first_text(first);
                        self.i18n.msg(&Msg::ExportWhyNotSavedAfter { first, error }).to_string()
                    }
                    None => self.i18n.msg(&Msg::ExportWhyNotSaved { error }).to_string(),
                }
            }
            Failure::BadValue(b) => self
                .i18n
                .msg(&Msg::ExportWhyBadValue {
                    column: b.column.clone(),
                    row: b.row.to_string(),
                    value: b.value.clone(),
                    parquet_type: b.parquet_type.to_string(),
                })
                .to_string(),
            Failure::NotFinished(fault) => {
                let error = self.fault_text("export.parquet_not_finished", fault);
                self.i18n.msg(&Msg::ExportWhyNotFinished { error }).to_string()
            }
            Failure::Folder(fault, folder) => {
                let error = self.fault_text("export.folder_failed", fault);
                self.i18n.msg(&Msg::ExportWhyFolder { path: folder.display().to_string(), error }).to_string()
            }
            Failure::Internal => self.i18n.label(Label::ExportWhyInternal).to_string(),
        }
    }

    /// What failed first in an export whose workbook was then not kept: nothing said of the rows
    /// kept.
    fn export_first_text(&self, why: &Failure) -> String {
        match why {
            Failure::TooLong(t) => self
                .i18n
                .msg(&Msg::ExportWhyTooLong {
                    column: t.column.clone(),
                    row: t.row.to_string(),
                    length: t.chars.to_string(),
                })
                .to_string(),
            why => self.export_failure_text(why),
        }
    }

    /// What tab `id`'s export has done so far, for its status: rows, size, time, and how far
    /// when the total is known (`~` for an estimate, never 100% before the end).
    pub(super) fn export_progress(&self, id: TabId) -> Option<Msg> {
        let j = self.exports.jobs.get(&id)?;
        let file = j.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let secs = self.now().saturating_duration_since(j.started).as_secs();
        let time = format!("{}:{:02}", secs / 60, secs % 60);
        if j.finishing {
            return Some(Msg::ExportFinishing { count: j.rows, file });
        }
        let size = crate::text::human_bytes(j.bytes);
        Some(match j.total {
            Some((total, exact)) if total > 0 => {
                let p = (j.rows.saturating_mul(100) / total).min(99);
                let percent = if exact { format!("{p}%") } else { format!("~{p}%") };
                Msg::ExportProgressPercent { count: j.rows, file, size, time, percent }
            }
            _ => Msg::ExportProgress { count: j.rows, file, size, time },
        })
    }

    /// How the SQL formats, and every format, write the columns `cols` of the active tab's
    /// result; why not, as a notice.
    /// Why `req` cannot write the columns `cols` of the active tab's result read as `read_in`
    /// (`db`: read again) ([`App::export_spec`]'s refusal).
    pub(super) fn export_refused(
        &self,
        cols: &[usize],
        req: &ExportRequest,
        read_in: &ReadIn,
        db: bool,
    ) -> Option<Notice> {
        self.export_spec(cols, req, read_in, db).err()
    }

    /// Why an INSERT export was refused ([`App::why`]), in the words of an export.
    fn export_why(&self, why: &datarig_core::driver::keys::NotInsertable) -> String {
        let reason = self.why(why);
        if reason == self.i18n.label(Label::CopyInsertWhyKeysReadingAgain).to_string() {
            return self.i18n.label(Label::ExportInsertWhyKeysReadingAgain).to_string();
        }
        reason
    }

    /// Why a value is not written whole ([`App::not_whole_reason`]), in the words of an export:
    /// what it says to do names exporting, not copying.
    fn export_not_whole_reason(&self, why: &core_export::NotWhole) -> String {
        use core_export::NotWhole as N;
        match why {
            N::Charset(charset) => self.i18n.msg(&Msg::ExportSqlWhyCharset { charset: charset.clone() }).to_string(),
            N::TimeZone(zone) => self.i18n.msg(&Msg::ExportSqlWhyTimeZone { zone: zone.clone() }).to_string(),
            N::BinaryResults => self.i18n.label(Label::ExportSqlWhyBinaryResults).to_string(),
            N::SessionChanged => self.i18n.label(Label::ExportSqlWhySessionChanged).to_string(),
            other => self.not_whole_reason(other),
        }
    }

    /// Why an SQL export refuses a column of the result, as a notice: the words of an export.
    fn export_not_whole(&self, r: &Refused) -> Notice {
        let (column, reason) = (r.column.clone(), self.export_not_whole_reason(&r.why));
        let msg = match r.why {
            core_export::NotWhole::NoOffsetLiteral(_) => Msg::ExportSqlNoOffset { column, reason },
            core_export::NotWhole::ReadElsewhere => {
                Msg::ExportSqlRefused { reason: self.i18n.label(Label::ExportWhyReadElsewhere).to_string() }
            }
            _ => Msg::ExportSqlNotWhole { column, reason },
        };
        Notice::new(msg, Level::Warning)
    }

    /// Why an SQL export stopped at a value, as the reason of its failure.
    fn export_why_not_whole(&self, r: &Refused) -> Msg {
        let (column, reason) = (r.column.clone(), self.export_not_whole_reason(&r.why));
        match r.why {
            core_export::NotWhole::NoOffsetLiteral(_) => Msg::ExportWhyNoOffset { column, reason },
            core_export::NotWhole::ReadElsewhere => Msg::Label(Label::ExportWhyReadElsewhere),
            _ => Msg::ExportWhyNotWhole { column, reason },
        }
    }

    /// `db`: the rows are read again on the tab's session, in its dialect and by what its server
    /// reads now; else the rows held are written by the rules of the engine that read them, and
    /// refused for SQL once the tab is on another engine.
    fn export_spec(&self, cols: &[usize], req: &ExportRequest, read_in: &ReadIn, db: bool) -> Result<Spec, Notice> {
        let t = self.tab();
        let Results::Rows(rs) = &t.results else { return Err(Notice::new(Label::ExportNothing, Level::Warning)) };
        if req.format == ExportFormat::Xlsx && cols.len() > xlsx::MAX_COLUMNS {
            return Err(Notice::new(Msg::ExportTooWide { count: cols.len() as u64 }, Level::Warning));
        }
        let Some(d) = self.tab_dialect(t.id) else {
            let reason = self.i18n.label(Label::ExportWhyReadElsewhere).to_string();
            return Err(Notice::new(Msg::ExportSqlRefused { reason }, Level::Warning));
        };
        let as_sql = matches!(req.format, ExportFormat::SqlInsert | ExportFormat::SqlUpdate);
        if as_sql && !db && rs.read_as.engine() != d.engine() {
            let reason = self.i18n.label(Label::ExportWhyReadElsewhere).to_string();
            return Err(Notice::new(Msg::ExportSqlRefused { reason }, Level::Warning));
        }
        let offsets = match (db, t.exec.current_facts()) {
            (false, _) => rs.offsets.clone(),
            (true, Some(f)) => d.engine().spec().values.zoned_literal(f),
            (true, None) => Fact::Unknown(datarig_core::engine::Why::NotChecked),
        };
        let source: Vec<&ColumnMeta> = rs.columns.iter().map(|c| &c.meta).collect();
        self.spec_from(SpecFrom {
            format: req.format,
            csv: &req.csv,
            source: &source,
            pick: cols,
            dialect: d,
            judged: if db { d } else { rs.read_as },
            offsets,
            keys: self.tab_keys(t).catalog(),
            sql: t.shown_sql(),
            read_in,
            literals: rs.classes.is_some(),
            held: if db { None } else { rs.classes.clone() },
        })
    }

    /// How the columns `f.pick` of a source whose columns are `f.source` are written (a tab's
    /// result, or a table an explorer export reads); why not, as a notice.
    fn spec_from(&self, f: SpecFrom<'_>) -> Result<Spec, Notice> {
        let SpecFrom {
            format,
            csv,
            source,
            pick: cols,
            dialect: d,
            judged,
            offsets,
            keys,
            sql,
            read_in,
            literals,
            held,
        } = f;
        let metas: Vec<&ColumnMeta> = cols.iter().map(|&c| source[c]).collect();
        let columns: Vec<(String, Kind)> = metas.iter().map(|m| (m.name.clone(), Kind::of_column(m))).collect();
        let sql_cells = |insert: bool| {
            let cs: Vec<core_export::SqlColumn> = metas
                .iter()
                .map(|m| {
                    let auto = keys.and_then(|k| m.origin.as_ref().and_then(|o| k.column(o)));
                    core_export::SqlColumn {
                        name: &m.name,
                        type_name: &m.type_name,
                        kind: m.kind,
                        auto_increment: insert && auto.is_some_and(|c| c.generated == Generated::AutoIncrement),
                        ascii_whole_only: m.ascii_whole_only,
                        undecodable: m.undecodable,
                        may_be_cut: m.may_be_cut,
                    }
                })
                .collect();
            core_export::sql_cells(judged, &cs, read_in, keys.and_then(|k| k.server_zone()))
        };
        let origins: Vec<_> = metas.iter().map(|m| m.origin.clone()).collect();
        let names: Vec<&str> = metas.iter().map(|m| m.name.as_str()).collect();
        let (cells, sql) = match format {
            ExportFormat::SqlInsert => {
                let plan = insert_source(d, keys, &origins, &names, sql).map_err(|why| {
                    Notice::new(Msg::ExportInsertRefused { reason: self.export_why(&why) }, Level::Warning)
                })?;
                let InsertPlan { table, columns: written, overriding, .. } = plan;
                let cells = sql_cells(true).map_err(|r| self.export_not_whole(&r))?;
                let target = SqlTarget::Insert {
                    dialect: d,
                    schema: table.schema.clone(),
                    name: table.name.clone(),
                    written: written.iter().map(|(i, n)| (*i, n.to_string())).collect(),
                    overriding,
                };
                (Some(cells), Some(target))
            }
            ExportFormat::SqlUpdate => {
                let plan = update_source(d, keys, &origins, &names, sql).map_err(|why| {
                    Notice::new(Msg::ExportUpdateRefused { reason: self.why_not_update(&why) }, Level::Warning)
                })?;
                let cells = sql_cells(false).map_err(|r| self.export_not_whole(&r))?;
                let own = |v: &[(usize, &str)]| v.iter().map(|(i, n)| (*i, n.to_string())).collect();
                let target = SqlTarget::Update {
                    dialect: d,
                    schema: plan.table.schema.clone(),
                    name: plan.table.name.clone(),
                    set: own(&plan.set),
                    keys: own(&plan.keys),
                };
                (Some(cells), Some(target))
            }
            _ => (None, None),
        };
        let mut written = vec![false; cols.len()];
        let into_sql: Vec<usize> = match &sql {
            Some(SqlTarget::Insert { written, .. }) => written.iter().map(|w| w.0).collect(),
            Some(SqlTarget::Update { set, keys, .. }) => set.iter().chain(keys).map(|c| c.0).collect(),
            None => Vec::new(),
        };
        for i in into_sql {
            if let Some(w) = written.get_mut(i) {
                *w = true;
            }
        }
        Ok(Spec {
            format,
            csv: csv.clone(),
            columns,
            types: metas.iter().map(|m| (m.kind, m.type_name.clone())).collect(),
            pick: cols.to_vec(),
            cells,
            sql,
            written,
            offsets,
            literals,
            held,
            source: source.iter().map(|c| c.name.clone()).collect(),
            source_types: source.iter().map(|c| (c.kind, c.type_name.clone())).collect(),
            source_code_page: source.iter().map(|c| (c.ascii_whole_only, c.undecodable)).collect(),
            source_cut: source.iter().map(|c| c.may_be_cut).collect(),
        })
    }
}

/// What a writer's [`Spec`] is made from ([`App::spec_from`]).
struct SpecFrom<'a> {
    format: ExportFormat,
    csv: &'a Delimited,
    /// Every column of the source, in its order.
    source: &'a [&'a ColumnMeta],
    /// The columns written: their places in `source`.
    pick: &'a [usize],
    /// The dialect the rows are read (and the SQL formats written) in.
    dialect: Dialect,
    /// The dialect whose rules judge the SQL formats' values (the one that read rows held).
    judged: Dialect,
    /// Whether the server reads a time zone offset after a time ([`Spec::offsets`]).
    offsets: datarig_core::engine::Support,
    keys: Option<&'a datarig_core::driver::KeyCatalog>,
    /// The statement the rows come from (the SQL formats' table is found in it).
    sql: &'a str,
    read_in: &'a ReadIn,
    literals: bool,
    held: Option<datarig_core::results::Classes>,
}

/// The first statement of a writer that took its columns ([`spec_of_stream`]): its channel, and
/// a word of the app that came before the spec.
type Taken = (tokio::sync::mpsc::Receiver<ExportBatch>, Option<Ctl>);

/// Where a writer's rows come from.
enum Source {
    Local(RowsSnapshot),
    /// Statements of a session, a channel each ([`Ctl::Rows`]); the first one's when its columns
    /// were taken already ([`spec_of_stream`]).
    Db(Option<Taken>),
}

/// Start the writer of job `job` (whose events go `to` its owner): it opens `path` + `.partial`
/// (in `fallback`, the home folder, when the default folder is missing), writes the rows
/// `source` gives as `spec` says (`None`: as the app says once the first statement's columns
/// came, [`spec_of_stream`]), and ends with exactly one [`ExportNews::Ended`].
#[allow(clippy::too_many_arguments)]
fn spawn_writer(
    job: u64,
    to: To,
    spec: Option<Spec>,
    path: PathBuf,
    overwrite: bool,
    fallback: Option<PathBuf>,
    source: Source,
    out: Out,
) -> (CtlSender, Option<std::thread::JoinHandle<()>>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let thread_out = out.clone();
    let spawned = std::thread::Builder::new().name("datarig-export".into()).spawn(move || {
        let mut end = EndGuard { out: thread_out, job, to, sent: false, partial: Default::default() };
        let outcome = write(&end, spec, path, overwrite, fallback, source, &mut rx);
        end.send(ExportNews::Ended(outcome));
        end.sent = true;
    });
    match spawned {
        Ok(handle) => (tx, Some(handle)),
        Err(_) => {
            to.send(&out, job, ExportNews::Ended(Outcome::Failed { why: Failure::Internal, rows: 0, partial: None }));
            (tx, None)
        }
    }
}

/// Whose a writer's events are.
#[derive(Clone, Copy, Debug)]
enum To {
    /// A tab's export (or text).
    Tab(TabId),
    /// A table of the explorer's export ([`tables`]).
    Tables,
}

impl To {
    fn send(self, out: &Out, job: u64, news: ExportNews) {
        out.send(match self {
            To::Tab(tab) => AppEvent::Export(ExportEvent { job, tab, news }),
            To::Tables => AppEvent::Tables(TablesEvent::Writer { writer: job, news }),
        });
    }
}

/// Sends the writer's events, and its terminal one when the thread ends without it (a panic).
struct EndGuard {
    out: Out,
    job: u64,
    to: To,
    sent: bool,
    /// The partial file, once it was made: a writer that stops without its terminal event says
    /// where it is.
    partial: std::cell::RefCell<Option<PathBuf>>,
}

impl EndGuard {
    fn send(&self, news: ExportNews) {
        self.to.send(&self.out, self.job, news);
    }
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        if !self.sent {
            let partial = self.partial.borrow_mut().take().filter(|p| p.exists());
            self.send(ExportNews::Ended(Outcome::Failed { why: Failure::Internal, rows: 0, partial }));
        }
    }
}

/// The file being written, counting what went in.
struct Progress<'a> {
    end: &'a EndGuard,
    last: Instant,
}

impl Progress<'_> {
    fn tick(&mut self, rows: u64, bytes: u64, force: bool) {
        if force || self.last.elapsed() >= PROGRESS_EVERY {
            self.last = Instant::now();
            self.end.send(ExportNews::Progress { rows, bytes });
        }
    }
}

/// How a writer's rows stopped.
#[derive(Debug)]
enum Stopped {
    Done,
    Cancelled,
    Failed(Failure),
}

/// The writer's work ([`spawn_writer`]).
#[allow(clippy::too_many_arguments)]
fn write(
    end: &EndGuard,
    spec: Option<Spec>,
    path: PathBuf,
    overwrite: bool,
    fallback: Option<PathBuf>,
    source: Source,
    ctl: &mut tokio::sync::mpsc::UnboundedReceiver<Ctl>,
) -> Outcome {
    let exists_path = target_path(&path, fallback.as_deref());
    let (path, partial, file) = match open_partial(path, overwrite, fallback) {
        Ok(opened) => opened,
        Err(None) => {
            let rows = match source {
                Source::Local(s) => Some(s),
                Source::Db(_) => None,
            };
            return Outcome::Exists { path: exists_path, rows };
        }
        Err(Some(why)) => return failed(why, 0, None),
    };
    *end.partial.borrow_mut() = Some(partial.clone());
    end.send(ExportNews::Ready { path: path.clone() });
    let (spec, source) = match spec {
        Some(spec) => (spec, source),
        None => match spec_of_stream(end, ctl) {
            Ok((spec, rows, early)) => (spec, Source::Db(Some((rows, early)))),
            // Nothing was written: no file is kept.
            Err(stopped) => {
                drop(file);
                let _ = std::fs::remove_file(&partial);
                return match stopped {
                    Stopped::Cancelled => Outcome::Cancelled { rows: 0, partial: None },
                    Stopped::Failed(why) => failed(why, 0, None),
                    Stopped::Done => failed(Failure::Internal, 0, None),
                };
            }
        },
    };
    let spec = &spec;
    let columns: Vec<core_export::Column> =
        spec.columns.iter().map(|(name, kind)| core_export::Column { name, kind: *kind }).collect();
    // Each value of an SQL format written as a literal already: its columns taken as they are.
    let literals = spec.literals && spec.sql.is_some();
    let written: Vec<core_export::Column> = match &spec.sql {
        Some(SqlTarget::Insert { written, .. }) => {
            written.iter().map(|(i, _)| super::copy::as_written(columns[*i], literals)).collect()
        }
        Some(SqlTarget::Update { .. }) => columns.iter().map(|c| super::copy::as_written(*c, literals)).collect(),
        None => columns.clone(),
    };
    let format = match (&spec.format, &spec.sql) {
        // Not text: its own writer below.
        (ExportFormat::Xlsx | ExportFormat::Parquet, _) => None,
        (ExportFormat::Csv, _) => Some(core_export::Format::Delimited(spec.csv.clone())),
        (ExportFormat::Tsv, _) => Some(core_export::Format::Tsv { header: spec.csv.header }),
        (ExportFormat::Json, _) => Some(core_export::Format::Json),
        (ExportFormat::JsonPretty, _) => Some(core_export::Format::JsonPretty),
        (ExportFormat::JsonLines, _) => Some(core_export::Format::JsonLines),
        (ExportFormat::Markdown, _) => Some(core_export::Format::Markdown),
        (ExportFormat::Html, _) => Some(core_export::Format::Html),
        (ExportFormat::Xml, _) => Some(core_export::Format::Xml),
        (_, Some(SqlTarget::Insert { dialect, schema, name, written, overriding })) => Some(core_export::Format::Sql(
            *dialect,
            core_export::Target::Table {
                schema,
                name,
                columns: written.iter().map(|(_, n)| n.as_str()).collect(),
                overriding: *overriding,
            },
        )),
        (_, Some(SqlTarget::Update { dialect, schema, name, set, keys })) => Some(core_export::Format::Update(
            *dialect,
            core_export::UpdateTarget {
                schema,
                name,
                set: set.iter().map(|(i, n)| (*i, n.as_str())).collect(),
                keys: keys.iter().map(|(i, n)| (*i, n.as_str())).collect(),
            },
        )),
        (ExportFormat::SqlInsert | ExportFormat::SqlUpdate, None) => {
            drop(file);
            let _ = std::fs::remove_file(&partial);
            return failed(Failure::Internal, 0, None);
        }
    };
    let mut progress = Progress { end, last: Instant::now() };
    let io = |e: std::io::Error| match parquet::BadValue::of(&e) {
        Some(b) => Failure::BadValue(b.clone()),
        None => Failure::Io(Fault::io_at(&e, &partial), partial.clone()),
    };
    let out = BufWriter::with_capacity(BUFFER, file);
    let (stopped, rows, ended, bytes, damaged, sheets) = match format {
        Some(format) => {
            let mut w = TextWriter::new(format, &written, out).trailing_newline(true);
            let stopped = fill(&mut w, spec, source, ctl, &mut progress, &io);
            let rows = w.rows_written();
            // The format is ended whatever stopped it: the rows so far make a file that reads.
            let ended = w.end().map_err(io);
            let (bytes, damaged) = (w.bytes(), w.damaged());
            let ended = ended.and_then(|()| {
                let file = w.into_inner().into_inner().map_err(|e| io(e.into_error()))?;
                file.sync_all().map_err(io)
            });
            (stopped, rows, ended, bytes, damaged, 1)
        }
        None if spec.format == ExportFormat::Parquet => {
            let columns: Vec<ParquetColumn> = (spec.columns.iter().zip(&spec.types))
                .map(|((name, _), (kind, type_name))| ParquetColumn { name, kind: *kind, type_name })
                .collect();
            let mut w = match ParquetWriter::new(&columns, out) {
                Ok(w) => w,
                Err(e) => {
                    let _ = std::fs::remove_file(&partial);
                    return failed(Failure::NotFinished(Fault::io_at(&e, &partial)), 0, None);
                }
            };
            let stopped = fill(&mut w, spec, source, ctl, &mut progress, &io);
            let rows = w.rows_written();
            // The row groups so far and the footer are written whatever stopped the rows.
            let finish = |file: std::fs::File| {
                file.sync_all()?;
                Ok(file.metadata()?.len())
            };
            let size = match end_parquet(w, &partial, finish) {
                Ok(size) => size,
                Err(f) => {
                    progress.tick(rows, 0, true);
                    return failed(f, rows, None);
                }
            };
            (stopped, rows, Ok(()), size, 0, 1)
        }
        None => {
            let Ok(w) = XlsxWriter::new(&written, out) else {
                // Too many columns: refused before the export started (`export_spec`).
                let _ = std::fs::remove_file(&partial);
                return failed(Failure::Internal, 0, None);
            };
            let mut w = if spec.csv.null.is_empty() { w } else { w.null_text(&spec.csv.null) };
            // Before the end nothing is written to the partial file: the rows go to the workbook's
            // temporary files.
            let stopped = fill(&mut w, spec, source, ctl, &mut progress, &workbook_failure);
            let (rows, sheets) = (w.rows_written(), w.sheets());
            progress.tick(rows, w.bytes(), true);
            // Zipping many rows takes a while: the app says so, and a cancel meanwhile drops it.
            // Without a row there is nothing to wait for.
            if rows > 0 {
                end.send(ExportNews::Finishing { rows });
            }
            let made = make_workbook(w, stopped, ctl, &partial, |file: std::fs::File| {
                file.sync_all()?;
                Ok(file.metadata()?.len())
            });
            match made {
                Ok((size, stopped)) => (stopped, rows, Ok(()), size, 0, sheets),
                Err(outcome) => {
                    let _ = std::fs::remove_file(&partial);
                    return *outcome;
                }
            }
        }
    };
    progress.tick(rows, bytes, true);
    let stopped = match (stopped, ended) {
        (Stopped::Done, Err(f)) => Stopped::Failed(f),
        (s, _) => s,
    };
    // Nothing to keep without a row.
    let keep = |rows: u64| -> Option<PathBuf> {
        if rows > 0 {
            Some(partial.clone())
        } else {
            let _ = std::fs::remove_file(&partial);
            None
        }
    };
    match stopped {
        Stopped::Done => match place(&partial, &path, overwrite) {
            Ok(()) => Outcome::Done { rows, bytes, path, damaged, sheets },
            Err(why) => failed(why, rows, Some(partial.clone())),
        },
        Stopped::Cancelled => Outcome::Cancelled { rows, partial: keep(rows) },
        Stopped::Failed(why) => failed(why, rows, keep(rows)),
    }
}

/// Where a file of `path` goes: the home folder (`fallback`) when the default folder is missing.
fn target_path(path: &Path, fallback: Option<&Path>) -> PathBuf {
    match (fallback, path.parent(), path.file_name()) {
        (Some(home), Some(dir), Some(name)) if !dir.is_dir() => home.join(name),
        _ => path.to_path_buf(),
    }
}

/// The file to write at `path` (in `fallback` when the default folder is missing): its path,
/// and its `.partial` file made new and open. `Err(None)`: a file is there and replacing it was
/// not confirmed; `Err(Some(_))`: why it cannot be written.
fn open_partial(
    path: PathBuf,
    overwrite: bool,
    fallback: Option<PathBuf>,
) -> Result<(PathBuf, PathBuf, std::fs::File), Option<Failure>> {
    let path = target_path(&path, fallback.as_deref());
    match std::fs::symlink_metadata(&path) {
        // A folder or a link is never replaced (renaming over it would fail, or replace the
        // link rather than what it names).
        Ok(m) if !m.is_file() => return Err(Some(Failure::NotAFile(path))),
        Ok(_) if !overwrite => return Err(None),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Some(Failure::Io(Fault::io_at(&e, &path), path.clone()))),
    }
    let partial = partial_path(&path);
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&partial) {
        Ok(f) => Ok((path, partial, f)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(Some(Failure::PartialInTheWay(partial))),
        Err(e) => Err(Some(Failure::Io(Fault::io_at(&e, &partial), partial.clone()))),
    }
}

/// The finished `partial` file becomes `path`: replacing a file only when that was confirmed
/// (`overwrite`), else never (a file that appeared meanwhile stays).
fn place(partial: &Path, path: &Path, overwrite: bool) -> Result<(), Failure> {
    let renamed = if overwrite {
        std::fs::rename(partial, path).inspect(|()| {
            if let Some(dir) = path.parent() {
                datarig_core::fsutil::sync_dir(dir);
            }
        })
    } else {
        datarig_core::fsutil::rename_new(partial, path)
    };
    renamed.map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => Failure::TargetAppeared(path.to_path_buf()),
        _ => Failure::Io(Fault::io_at(&e, path), path.to_path_buf()),
    })
}

/// A text written whole, as an export's file is: a new `.partial` file, then its name
/// (`fallback` and `overwrite` as [`write`] takes them). Its size is the outcome's `bytes`.
fn write_text(end: &EndGuard, text: &str, path: PathBuf, overwrite: bool, fallback: Option<PathBuf>) -> Outcome {
    let exists_path = target_path(&path, fallback.as_deref());
    let (path, partial, mut file) = match open_partial(path, overwrite, fallback) {
        Ok(opened) => opened,
        Err(None) => return Outcome::Exists { path: exists_path, rows: None },
        Err(Some(why)) => return failed(why, 0, None),
    };
    *end.partial.borrow_mut() = Some(partial.clone());
    let written = std::io::Write::write_all(&mut file, text.as_bytes()).and_then(|()| file.sync_all());
    drop(file);
    let placed = written.map_err(|e| Failure::Io(Fault::io_at(&e, &partial), partial.clone()));
    match placed.and_then(|()| place(&partial, &path, overwrite)) {
        Ok(()) => Outcome::Done { rows: 0, bytes: text.len() as u64, path, damaged: 0, sheets: 1 },
        Err(why) => {
            let _ = std::fs::remove_file(&partial);
            failed(why, 0, None)
        }
    }
}

/// Why writing a row into a workbook failed: a value too long for a cell, or its temporary file
/// (in the system's temporary folder) could not be written.
fn workbook_failure(e: std::io::Error) -> Failure {
    match xlsx::TooLong::of(&e) {
        Some(t) => Failure::TooLong(t.clone()),
        None => {
            let folder = std::env::temp_dir();
            Failure::TempFile(Fault::io_at(&e, &folder), folder)
        }
    }
}

/// Make the workbook of the rows `w` took (`stopped`: what stopped them) into its output, then
/// `finish` that (its size). The workbook is made whatever stopped the rows, but a cancel from
/// the app while it is made drops it. A workbook dropped or not made leaves nothing that reads:
/// the error is then the export's outcome (nothing kept, with what failed first, if anything).
fn make_workbook<W: std::io::Write + Send>(
    mut w: XlsxWriter<'_, BufWriter<W>>,
    stopped: Stopped,
    ctl: &mut tokio::sync::mpsc::UnboundedReceiver<Ctl>,
    partial: &Path,
    finish: impl FnOnce(W) -> std::io::Result<u64>,
) -> Result<(u64, Stopped), Box<Outcome>> {
    let rows = w.rows_written();
    // Only a drop matters now (every row is in): a cancel still queued was sent before the app
    // said what a cancel does now, so it keeps the workbook.
    let mut cancelled = || matches!(ctl.try_recv(), Ok(Ctl::Drop));
    let made = w.end_unless(&mut cancelled).and_then(|()| {
        let out = w.into_inner().ok_or_else(|| std::io::Error::other("no output"))?;
        finish(out.into_inner().map_err(|e| e.into_error())?)
    });
    let e = match made {
        Ok(size) => return Ok((size, stopped)),
        Err(e) => e,
    };
    let first = match stopped {
        Stopped::Failed(f) => Some(Box::new(f)),
        Stopped::Done | Stopped::Cancelled => None,
    };
    if xlsx::Dropped::of(&e) {
        return Err(Box::new(Outcome::Dropped { rows, first }));
    }
    Err(Box::new(failed(Failure::NotSaved { fault: Fault::io_at(&e, partial), first }, rows, None)))
}

/// End the Parquet file `w` wrote into `partial` (its last row group and its footer), then
/// `finish` its output (its size). A file that cannot be finished does not read: `partial` is
/// removed, and the failure is the first error writing it (a full disk, not what that left).
fn end_parquet<W: std::io::Write + Send>(
    mut w: ParquetWriter<'_, BufWriter<W>>,
    partial: &Path,
    finish: impl FnOnce(W) -> std::io::Result<u64>,
) -> Result<u64, Failure> {
    let ended = w.end().and_then(|()| {
        let out = w.into_inner().ok_or_else(|| std::io::Error::other("no output"))?;
        finish(out.into_inner().map_err(|e| e.into_error())?)
    });
    ended.map_err(|e| {
        let _ = std::fs::remove_file(partial);
        Failure::NotFinished(Fault::io_at(&e, partial))
    })
}

/// Begin the file and write the rows of `source` into it.
fn fill<S: RowSink>(
    w: &mut S,
    spec: &Spec,
    source: Source,
    ctl: &mut tokio::sync::mpsc::UnboundedReceiver<Ctl>,
    progress: &mut Progress<'_>,
    io: &dyn Fn(std::io::Error) -> Failure,
) -> Stopped {
    match w.begin().map_err(io) {
        Err(f) => Stopped::Failed(f),
        Ok(()) => match source {
            Source::Local(snap) => local_rows(w, spec, &snap, ctl, progress, io),
            Source::Db(first) => db_rows(w, spec, first, ctl, progress, io),
        },
    }
}

fn failed(why: Failure, rows: u64, partial: Option<PathBuf>) -> Outcome {
    Outcome::Failed { why, rows, partial }
}

/// The rows of `snap`, a chunk at a time; a cancel stops them before the next chunk.
fn local_rows<S: RowSink>(
    w: &mut S,
    spec: &Spec,
    snap: &RowsSnapshot,
    ctl: &mut tokio::sync::mpsc::UnboundedReceiver<Ctl>,
    progress: &mut Progress<'_>,
    io: &dyn Fn(std::io::Error) -> Failure,
) -> Stopped {
    let mut stopped = Stopped::Done;
    let mut at = snap.first();
    let read = snap.for_each_chunk(BATCH_ROWS, |rows| {
        match ctl.try_recv() {
            Ok(Ctl::Cancel | Ctl::Drop) => {
                stopped = Stopped::Cancelled;
                return false;
            }
            Ok(Ctl::Fail(why)) => {
                stopped = Stopped::Failed(why);
                return false;
            }
            Ok(Ctl::Rows(_) | Ctl::Finish | Ctl::Spec(_)) | Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
            // The app is gone: what was written is kept.
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                stopped = Stopped::Failed(Failure::SessionEnded);
                return false;
            }
        }
        let held = |k: usize, c: usize, v: &str| spec.held.as_ref().map(|h| h.of(at + k, c, v));
        if let Err(f) = write_rows(w, spec, rows, io, &held) {
            stopped = Stopped::Failed(f);
            return false;
        }
        at += rows.len();
        progress.tick(w.rows_written(), w.bytes(), false);
        true
    });
    match read {
        Err(fault) => Stopped::Failed(Failure::Read(fault)),
        Ok(()) => stopped,
    }
}

/// What the writer waits for next while a statement's rows come: a batch, or word from the app.
enum Next {
    Batch(Option<ExportBatch>),
    Ctl(Option<Ctl>),
}

/// The rows of the statements the app hands over, until it says the export is over. While a
/// statement's rows come, word from the app is heard too: a session that never closes its end of
/// the channel (a wedged driver, closed by the app) cannot keep the writer waiting.
fn db_rows<S: RowSink>(
    w: &mut S,
    spec: &Spec,
    first: Option<Taken>,
    ctl: &mut tokio::sync::mpsc::UnboundedReceiver<Ctl>,
    progress: &mut Progress<'_>,
    io: &dyn Fn(std::io::Error) -> Failure,
) -> Stopped {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().build() else {
        return Stopped::Failed(Failure::Internal);
    };
    // The rows of the statement being read, then those of the next one the app handed over.
    let (first, early) = first.map_or((None, None), |(rows, early)| (Some(rows), early));
    let mut rows: Option<tokio::sync::mpsc::Receiver<ExportBatch>> = first;
    let mut queued: std::collections::VecDeque<tokio::sync::mpsc::Receiver<ExportBatch>> = Default::default();
    // The app's word taken between two batches (or before the spec came).
    let mut said: Option<Next> = early.map(|c| Next::Ctl(Some(c)));
    // The storage classes the driver said of the next batch's values (`ExportBatch::Classes`).
    let mut classes: Option<datarig_core::results::Classes> = None;
    loop {
        if rows.is_none() {
            rows = queued.pop_front();
        }
        let next = match (said.take(), rows.as_mut()) {
            (Some(n), _) => n,
            // Rows first: what the session sent before it answered is written before the app's
            // word that followed its answer.
            (None, Some(rx)) => rt.block_on(async {
                tokio::select! {
                    biased;
                    b = rx.recv() => Next::Batch(b),
                    c = ctl.recv() => Next::Ctl(c),
                }
            }),
            (None, None) => Next::Ctl(rt.block_on(ctl.recv())),
        };
        match next {
            Next::Batch(Some(ExportBatch::Columns(cols))) => {
                if !same_columns(spec, &cols) {
                    // Dropping the receiver stops the statement.
                    return Stopped::Failed(Failure::SchemaChanged);
                }
            }
            Next::Batch(Some(ExportBatch::Classes(page))) => classes = Some(datarig_core::results::Classes::new(&page)),
            Next::Batch(Some(ExportBatch::Rows(batch))) => {
                let batch_classes = classes.take();
                let of_batch = |k: usize, c: usize, v: &str| batch_classes.as_ref().map(|b| b.of(k, c, v));
                if let Err(f) = write_rows(w, spec, &batch, io, &of_batch) {
                    return Stopped::Failed(f);
                }
                progress.tick(w.rows_written(), w.bytes(), false);
                // A session that always has rows ready would keep the app's word (a cancel, a
                // quit) waiting: it is looked at after every batch.
                said = match ctl.try_recv() {
                    Ok(c) => Some(Next::Ctl(Some(c))),
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => Some(Next::Ctl(None)),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => None,
                };
            }
            // That statement's rows are all here.
            Next::Batch(None) => rows = None,
            Next::Ctl(Some(Ctl::Rows(rx))) => queued.push_back(rx),
            Next::Ctl(Some(Ctl::Finish)) => {
                // Sent once the session answered: whatever it still has in the channel first.
                while let Some(rx) = rows.as_mut().or(queued.front_mut()) {
                    match rt.block_on(rx.recv()) {
                        Some(ExportBatch::Classes(page)) => classes = Some(datarig_core::results::Classes::new(&page)),
                        Some(ExportBatch::Rows(batch)) => {
                            let batch_classes = classes.take();
                            let of_batch = |k: usize, c: usize, v: &str| batch_classes.as_ref().map(|b| b.of(k, c, v));
                            if let Err(f) = write_rows(w, spec, &batch, io, &of_batch) {
                                return Stopped::Failed(f);
                            }
                        }
                        // An SQL format's values were judged by the columns' types: a change of
                        // them stops it here too; the other formats write what is left.
                        Some(ExportBatch::Columns(cols)) => {
                            if spec.sql.is_some() && !same_columns(spec, &cols) {
                                return Stopped::Failed(Failure::SchemaChanged);
                            }
                        }
                        None if rows.is_some() => rows = None,
                        None => {
                            queued.pop_front();
                        }
                    }
                }
                return Stopped::Done;
            }
            Next::Ctl(Some(Ctl::Cancel | Ctl::Drop)) => return Stopped::Cancelled,
            // Only a writer without its spec is sent one, before its rows.
            Next::Ctl(Some(Ctl::Spec(_))) => return Stopped::Failed(Failure::Internal),
            Next::Ctl(Some(Ctl::Fail(why))) => return Stopped::Failed(why),
            // The app forgot the job (its tab, its session): what was written is kept.
            Next::Ctl(None) => return Stopped::Failed(Failure::SessionEnded),
        }
    }
}

/// The spec of a writer started without one: the first statement's columns (its first batch)
/// are said to the app ([`ExportNews::Columns`]), which answers with the spec made of them
/// ([`Ctl::Spec`]). With it, that statement's channel (its columns taken), and a word of the
/// app that came before the spec (its `Finish`, when the statement ended first). Without:
/// how it stopped before any row was written.
#[allow(clippy::type_complexity)]
fn spec_of_stream(
    end: &EndGuard,
    ctl: &mut tokio::sync::mpsc::UnboundedReceiver<Ctl>,
) -> Result<(Spec, tokio::sync::mpsc::Receiver<ExportBatch>, Option<Ctl>), Stopped> {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().build() else {
        return Err(Stopped::Failed(Failure::Internal));
    };
    let stopped = |c: Option<Ctl>| match c {
        Some(Ctl::Cancel | Ctl::Drop) => Stopped::Cancelled,
        Some(Ctl::Fail(why)) => Stopped::Failed(why),
        // The app forgot the job.
        None => Stopped::Failed(Failure::SessionEnded),
        Some(Ctl::Rows(_) | Ctl::Finish | Ctl::Spec(_)) => Stopped::Failed(Failure::Internal),
    };
    let mut rx = match rt.block_on(ctl.recv()) {
        Some(Ctl::Rows(rx)) => rx,
        c => return Err(stopped(c)),
    };
    let next = rt.block_on(async {
        tokio::select! {
            biased;
            b = rx.recv() => Next::Batch(b),
            c = ctl.recv() => Next::Ctl(c),
        }
    });
    match next {
        Next::Batch(Some(ExportBatch::Columns(cols))) => end.send(ExportNews::Columns(cols)),
        // No columns: the statement failed, and the app says why next.
        Next::Batch(_) => {
            return Err(match rt.block_on(ctl.recv()) {
                Some(Ctl::Finish) => Stopped::Failed(Failure::Internal),
                c => stopped(c),
            });
        }
        Next::Ctl(c) => return Err(stopped(c)),
    }
    let mut early = None;
    loop {
        match rt.block_on(ctl.recv()) {
            Some(Ctl::Spec(spec)) => return Ok((*spec, rx, early)),
            Some(Ctl::Finish) if early.is_none() => early = Some(Ctl::Finish),
            c => return Err(stopped(c)),
        }
    }
}

/// Whether the columns `cols` of a statement read again are the source's: the same names, code
/// page marks ([`Spec::source_code_page`]) and cut marks ([`Spec::source_cut`]), and for an SQL
/// format the same kinds and type names too.
fn same_columns(spec: &Spec, cols: &[ColumnMeta]) -> bool {
    let names = cols.len() == spec.source.len()
        && cols.iter().zip(&spec.source).all(|(c, n)| c.name == *n)
        && cols.iter().zip(&spec.source_code_page).all(|(c, m)| (c.ascii_whole_only, c.undecodable) == *m)
        && cols.iter().zip(&spec.source_cut).all(|(c, cut)| c.may_be_cut == *cut);
    names
        && (spec.sql.is_none()
            || cols.iter().zip(&spec.source_types).all(|(c, (kind, ty))| c.kind == *kind && c.type_name == *ty))
}

/// Write `rows` of the source as `spec` says: the picked columns, SQL's values as its rules
/// write them (a value that is not written whole fails the export, with its column; a value
/// written into the SQL text as what the server reads, [`SqlCells::literal`]; with
/// [`Spec::literals`], each as the literal of its own storage class where `classes` says it, by
/// its row in `rows` and its column in the source, [`SqlCells::class_literal`]). In every
/// format, a value its code page does not let be read whole, that the driver could not decode,
/// or that may have come cut, fails the export too ([`core_export::code_page_refused`],
/// [`core_export::cut_refused`]).
fn write_rows<S: RowSink>(
    w: &mut S,
    spec: &Spec,
    rows: &[Vec<Cell>],
    io: &dyn Fn(std::io::Error) -> Failure,
    classes: &dyn Fn(usize, usize, &str) -> Option<StorageClass>,
) -> Result<(), Failure> {
    let dialect = match &spec.sql {
        Some(SqlTarget::Insert { dialect, .. } | SqlTarget::Update { dialect, .. }) if spec.literals => Some(*dialect),
        _ => None,
    };
    // A row at a time: what is formatted and held beside the batch is one row's text, however
    // wide the rows.
    for (k, r) in rows.iter().enumerate() {
        let picked =
            spec.pick
                .iter()
                .enumerate()
                .map(|(i, &c)| {
                    let v = r.get(c).and_then(|v| v.as_deref());
                    let (ascii, undecodable) = spec.source_code_page.get(c).copied().unwrap_or((false, false));
                    let cut = spec.source_cut.get(c).copied().unwrap_or(false);
                    let name = spec.source.get(c).map_or("", String::as_str);
                    if let Some(refused) = v.and_then(|v| {
                        core_export::code_page_refused(name, ascii, undecodable, v)
                            .or_else(|| core_export::cut_refused(name, cut))
                    }) {
                        return Err(refused);
                    }
                    let taken = |cells: &SqlCells, v| match spec.written.get(i).copied().unwrap_or(false) {
                        true => cells.literal(i, v, &spec.offsets),
                        false => cells.cell(i, v),
                    };
                    match (&spec.cells, v, dialect) {
                        (Some(cells), Some(v), Some(d)) => match classes(k, c, v) {
                            Some(class) => cells.class_literal(d, i, v, class).map(|l| Some(Cow::Owned(l))),
                            None => taken(cells, v)
                                .map(|t| Some(core_export::sql_value(d, spec.columns[i].1, Some(&t)).into())),
                        },
                        (Some(cells), Some(v), None) => taken(cells, v).map(Some),
                        (_, v, _) => Ok(v.map(Cow::Borrowed)),
                    }
                })
                .collect::<Result<Vec<Option<Cow<str>>>, Refused>>()
                .map_err(Failure::NotWhole)?;
        let out: core_export::Row = match &spec.sql {
            Some(SqlTarget::Insert { written, .. }) => written.iter().map(|(i, _)| picked[*i].as_deref()).collect(),
            _ => picked.iter().map(|v| v.as_deref()).collect(),
        };
        w.rows(&[out]).map_err(io)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
