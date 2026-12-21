//! Dialogs shown on top of the workspace, kept in one stack. The last entry has the keyboard
//! and is drawn last. Entries are kept in a fixed rank order (cell viewer < profile form < settings <
//! export dialog <
//! keyboard help < what's new < update notice < which-key < quick connect < tab list < filter dialog < context menu <
//! saved-queries tree < name input <
//! chooser < picker <
//! confirmation < run confirmation < transaction summary < session view < icons question < busy notice < password prompt < command line), so a dialog that opens later but ranks lower goes
//! below. A dialog that opens by itself (a password prompt raised by a connection event, say)
//! never opens over another: it waits until none is open ([`Overlays`]).
//!
//! The completion popup is not here: it belongs to the editor.

use super::chooser::{Chooser, NameInput};
use super::guide::{Help, WhichKey};
use super::menu::ContextMenu;
use super::profiles::ProfileForm;
use super::quick::QuickConnect;
use super::{CommandLine, PasswordPrompt, Viewer};
use datarig_core::profile::ProfileId;
use datarig_core::profile::folder::FolderPath;
use datarig_i18n::{Label, Localized, Msg};
use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
use ratatui::layout::{Position, Rect};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long a dialog's buttons and rows ignore presses after the dialog came on top: one that
/// appears under a clicking pointer (a question raised in the background or uncovered by a
/// dialog that closed, the second press of a double click) does not take that click.
pub const ARM_DELAY: Duration = Duration::from_millis(400);

/// What a press on a dialog armed: its buttons and list rows act as GUI buttons do, on the
/// release over the target that was pressed. The clock starts when the dialog is first drawn
/// on top; while another dialog covers it, it starts again (nothing pressed before counts).
#[derive(Clone, Debug)]
pub struct Press<T> {
    pub shown_at: Option<Instant>,
    pub armed: Option<T>,
}

impl<T> Default for Press<T> {
    fn default() -> Self {
        Press { shown_at: None, armed: None }
    }
}

impl<T: Copy + PartialEq> Press<T> {
    /// The dialog was drawn (`top`: on top, where the mouse reaches it).
    pub fn drawn(&mut self, top: bool, now: Instant) {
        if top {
            self.shown_at.get_or_insert(now);
        } else {
            *self = Press::default();
        }
    }

    /// A left press or release on `hit` at `now`: a press arms it (nothing in the first
    /// [`ARM_DELAY`] after the dialog came on top); the release over the armed target returns
    /// it, the target to act on. Anything else does nothing.
    pub fn press(&mut self, kind: MouseEventKind, hit: Option<T>, now: Instant) -> Option<T> {
        match kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let ready = self.ready(now);
                self.armed = hit.filter(|_| ready);
                None
            }
            MouseEventKind::Up(MouseButton::Left) => self.armed.take().filter(|a| hit == Some(*a)),
            _ => None,
        }
    }

    /// A press at `now` counts: the dialog has been on top for [`ARM_DELAY`].
    pub fn ready(&self, now: Instant) -> bool {
        self.shown_at.is_some_and(|t| now.saturating_duration_since(t) >= ARM_DELAY)
    }

    /// The pointer moved with no button held: a press is not in progress (its release was lost).
    pub fn disarm(&mut self) {
        self.armed = None;
    }
}

/// A dialog's buttons as last drawn (kept by the renderer, so a click hits what is on screen),
/// what a press armed and the one under the pointer. The pointer only highlights a button: the
/// focus, what `Enter` presses, stays where the keys put it.
#[derive(Clone, Debug, Default)]
pub struct Buttons {
    pub rects: Vec<Rect>,
    pub press: Press<usize>,
    pub hover: Option<usize>,
}

impl Buttons {
    /// The button at (x, y).
    pub fn at(&self, x: u16, y: u16) -> Option<usize> {
        self.rects.iter().position(|r| r.contains(Position::new(x, y)))
    }

    /// The pointer moved to (x, y): `true` when another button (or none) is under it now. A move
    /// has no button held: it drops an arm.
    pub fn hover(&mut self, x: u16, y: u16) -> bool {
        self.press.disarm();
        let h = self.at(x, y);
        std::mem::replace(&mut self.hover, h) != h
    }

    /// A left press or release at (x, y) at `now` ([`Press::press`]): the button to press.
    pub fn press(&mut self, kind: MouseEventKind, x: u16, y: u16, now: Instant) -> Option<usize> {
        let hit = self.at(x, y);
        self.press.press(kind, hit, now)
    }
}

/// What a yes/no confirmation does on "yes".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    /// Quit although a query is running or a transaction is open.
    Quit,
    /// Save the profile form although its stored password moves or is removed.
    ChangeSource,
    /// Close a tab although a query runs or a transaction is open in it.
    CloseTab(super::TabId),
    /// Disconnect profile `id` (and connect again with `reconnect`) although a query runs or a
    /// transaction is open in one of its tabs.
    Disconnect { id: ProfileId, reconnect: bool },
    /// Delete profile `id` (its open tabs close).
    DeleteProfile(ProfileId),
    /// Delete an empty folder.
    DeleteFolder,
    /// Pick another connection for tab `tab` although a query runs or a transaction is open.
    SetConnection(super::TabId),
    /// Move tab `tab` to another database or schema although a query runs or a transaction is
    /// open: to `App::pending_context` when one was named (`:use`), else pick one.
    SetContext(super::TabId),
    /// Delete the saved query `Confirm::path` (its open tab closes).
    DeleteScript,
    /// Delete the empty folder `Confirm::path` of the saved queries.
    DeleteScriptFolder,
    /// The saved query of tab `tab` changed or went away on disk: `r` reloads it, `o`
    /// overwrites it with the tab's text, `Esc` decides later (nothing is written meanwhile).
    ScriptConflict(super::TabId),
    /// Closing a file tab whose text is not in its file: `s` save and close, `d` close and
    /// drop the changes, `Enter`/`Esc` keep it.
    CloseFile(super::TabId),
    /// Save a tab as a file over another file that is there (the path is the confirm's).
    ReplaceFile(super::TabId),
    /// Read a tab's file (or saved query) again, dropping its changes (`:e!`).
    ReloadFile(super::TabId),
    /// Copy many rows (the request waits in `App::pending_copy`).
    Copy,
    /// Fetch the rest of the active tab's rows, then copy them all.
    FetchThenCopy,
    /// Replace the saved query `Confirm::path` with the tab's text (the tree dialog of "save
    /// as"). Cancel is the default.
    OverwriteScript,
    /// Trust the host key an SSH tunnel asks about; written to datarig's
    /// known_hosts only. Cancel is the default.
    TrustHostKey,
    /// Delete this tunnel preset (and its saved secret).
    DeleteTunnel(datarig_core::profile::tunnel::TunnelId),
    /// Save the open environment form although profiles that already name it (while no
    /// environment had that name) take its rules. Cancel is the default.
    AdoptEnvironment,
    /// Add the environment presets although profiles that already name some of them (while no
    /// environment had those names) take their rules. Cancel is the default.
    AdoptPresets,
    /// Delete this environment.
    DeleteEnvironment(datarig_core::policy::EnvironmentId),
    /// Delete this session preset.
    DeleteSession(datarig_core::profile::session::SessionPresetId),
    /// Run an `EXPLAIN ANALYZE` again to view its text plan as a plan (the statement waits in
    /// `App::pending_as_plan`). Cancel is the default.
    ExplainAgain,
    /// Reach the macOS keychain through `/usr/bin/security`
    /// (`[secrets] macos_keychain_access = "security_tool"`): any program running as the user can
    /// then read the passwords through it. Cancel is the default.
    KeychainSecurityTool,
    /// The one-time offer to stop the macOS keychain prompts after updates by switching to
    /// `/usr/bin/security` (`App::keychain_offer_key`): `y` switches, `n` declines for good,
    /// `Esc`/`Enter` decide later.
    KeychainOffer,
    /// Close the open form although it has changes that are not saved (its `Esc` or Cancel).
    /// Keeping on editing is the default.
    DiscardForm,
    /// Quit although the open form (or one waiting under it) has changes that are not saved:
    /// `y` throws them away and the quit goes on. Keeping on editing is the default.
    DiscardFormQuit,
    /// Drop the pending changes of tab `tab`'s result `result`. Keeping them is the default.
    DiscardEdits { tab: super::TabId, result: u64 },
    /// Go on with `Leave`, which drops the pending changes it would leave. Keeping them is the
    /// default.
    LeaveEdits(super::edit::Leave),
    /// Start an export that runs its statement again (or reads in a prod-like environment):
    /// the tab's export waits for the answer. Cancel is the default.
    ExportStart,
    /// Replace the file an export would write. Keeping it is the default.
    ExportReplace,
    /// Replace the files of the explorer's export already there (its dialog keeps the
    /// request). Keeping them is the default.
    TablesReplace,
    /// Start the explorer's export although it reads views or reads in one statement in a
    /// read-only or prod-like environment. Cancel is the default.
    TablesStart,
    /// Stop the explorer's export. Keeping it going is the default.
    TablesStop,
    /// Send `kind` on the session Monitor tab `tab` asked about (it keeps what was asked).
    /// Keeping the session as it is is the default.
    MonitorAction { tab: super::TabId, kind: datarig_core::monitor::ActionKind },
    /// Run the filter of table tab `tab` although it calls functions whose effects are not
    /// known (the query waits in the tab's state). Cancel is the default.
    FilterCalls(super::TabId),
    /// Run the query of table tab `tab` although reads in its session lock rows (MySQL's
    /// SERIALIZABLE, or a level not known, without autocommit or in a transaction): the query
    /// waits in the tab's state. Cancel is the default.
    TableReadLocks(super::TabId),
    /// Forget the filter history of a table (`all`: of every table); the table is the one
    /// asked about, kept with the history. Cancel is the default.
    FilterHistoryClear { all: bool },
}

/// A yes/no question: `y` yes, `n`/`Esc` no; `Enter` no when the answer would lose something
/// (quit, delete, disconnect, close, switch, replace), yes to a copy.
pub struct Confirm {
    pub title: Label,
    pub text: Msg,
    /// More lines under the question, one message each (what else the answer does, per tab).
    pub details: Vec<Msg>,
    pub keys: Label,
    pub action: ConfirmAction,
    /// The folder `ConfirmAction::DeleteFolder` deletes.
    pub folder: Option<FolderPath>,
    /// The saved query or folder the action is about.
    pub path: Option<String>,
    /// The answer ends open transactions that can be ended first: `r` rolls them back, `c`
    /// commits them, then the answer goes on (only once the server confirmed each).
    pub tx: Option<TxChoices>,
    /// The statement the answer sends, shown whole under the question.
    pub statement: Option<ConfirmStatement>,
    pub buttons: Buttons,
}

/// The statement a question's answer sends, shown whole ([`crate::text::statement_rows`]) after
/// its text; the question's body scrolls when it does not fit.
pub struct ConfirmStatement {
    pub sql: String,
    pub body: Body,
}

impl ConfirmStatement {
    pub fn new(sql: String) -> Self {
        ConfirmStatement { sql, body: Body::default() }
    }
}

/// The body of a question that shows statements whole, scrolled when it does not fit: the row
/// on top, the last row that can be on top and how many rows show at once (as last drawn), and
/// the rows of its statements, which do not change while it is open, for the width they were
/// laid out at.
#[derive(Default)]
pub struct Body {
    pub scroll: usize,
    pub max_scroll: usize,
    pub page: usize,
    rows: Option<(usize, Vec<StatementRows>)>,
}

/// The rows of a statement shown whole, each with the columns it is indented by
/// ([`crate::text::statement_rows`]).
pub type StatementRows = Vec<(usize, String)>;

impl Body {
    /// `j`/`k` and `Down`/`Up` scroll by a row, `PgDn`/`PgUp` by what shows at once, `Home`/`End`
    /// to either end; `false` for another key.
    pub fn scroll_key(&mut self, code: KeyCode) -> bool {
        let to = match code {
            KeyCode::Char('j') | KeyCode::Down => self.scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => self.scroll.saturating_sub(1),
            KeyCode::PageDown => self.scroll.saturating_add(self.page.max(1)),
            KeyCode::PageUp => self.scroll.saturating_sub(self.page.max(1)),
            KeyCode::Home => 0,
            KeyCode::End => self.max_scroll,
            _ => return false,
        };
        self.scroll = to.min(self.max_scroll);
        true
    }

    /// The rows of each of `statements` in `w` columns ([`crate::text::statement_rows`]), laid
    /// out again only for another width.
    pub fn lay_out<'a>(&mut self, statements: impl Iterator<Item = &'a str>, w: usize) -> &[StatementRows] {
        if self.rows.as_ref().is_none_or(|(at, _)| *at != w) {
            self.rows = Some((w, statements.map(|s| crate::text::statement_rows(s, w)).collect()));
        }
        self.rows()
    }

    /// The rows of each statement as last laid out.
    pub fn rows(&self) -> &[StatementRows] {
        self.rows.as_ref().map_or(&[], |(_, r)| r)
    }
}

/// What a question whose answer ends open transactions offers besides yes and no
/// ([`Confirm::tx`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxChoices {
    /// `c` too: one of them has not failed (a failed one can only be rolled back).
    pub commit: bool,
    /// The tabs whose transaction had failed when it was asked: `c` rolls those back (even if
    /// one recovered meanwhile, a `ROLLBACK TO SAVEPOINT`), and commits the others.
    pub failed: Vec<super::TabId>,
    /// The transactions it offers to end: each tab and its transaction (`tx_epoch`). One that
    /// ended meanwhile (its session closed for being idle, the server ended it) stops the
    /// answer: nothing is said to be committed or rolled back that was not.
    pub ends: Vec<(super::TabId, u64)>,
}

impl Confirm {
    /// The buttons, the safe one first: each one's label and the key it presses, and the one
    /// `Enter` presses (none for the conflict question, where `Enter` does nothing).
    pub fn buttons(&self) -> (Vec<(Label, KeyCode)>, Option<usize>) {
        let (no, yes) = match self.action {
            ConfirmAction::ScriptConflict(_) if self.keys == Label::ScriptsConflictMissingKeys => {
                return (
                    vec![(Label::DialogButtonLater, KeyCode::Esc), (Label::DialogButtonSaveAgain, KeyCode::Char('o'))],
                    None,
                );
            }
            ConfirmAction::KeychainOffer => {
                let buttons = vec![
                    (Label::DialogButtonKeepAsking, KeyCode::Char('n')),
                    (Label::DialogButtonYesSwitch, KeyCode::Char('y')),
                ];
                return (buttons, None);
            }
            ConfirmAction::ScriptConflict(_) => {
                let buttons = vec![
                    (Label::DialogButtonLater, KeyCode::Esc),
                    (Label::DialogButtonReload, KeyCode::Char('r')),
                    (Label::DialogButtonOverwrite, KeyCode::Char('o')),
                ];
                return (buttons, None);
            }
            ConfirmAction::CloseFile(_) => {
                let buttons = vec![
                    (Label::DialogButtonKeep, KeyCode::Esc),
                    (Label::DialogButtonDiscard, KeyCode::Char('d')),
                    (Label::DialogButtonSave, KeyCode::Char('s')),
                ];
                return (buttons, Some(0));
            }
            ConfirmAction::ReplaceFile(_) => (Label::DialogButtonKeep, Label::DialogButtonReplace),
            ConfirmAction::ReloadFile(_) => (Label::DialogButtonKeep, Label::DialogButtonReload),
            ConfirmAction::Quit => (Label::DialogButtonStay, Label::DialogButtonQuit),
            ConfirmAction::ChangeSource => (Label::DialogButtonCancel, Label::DialogButtonContinue),
            ConfirmAction::CloseTab(_) => (Label::DialogButtonKeep, Label::DialogButtonClose),
            ConfirmAction::Disconnect { .. } => (Label::DialogButtonStay, Label::DialogButtonDisconnect),
            ConfirmAction::DeleteProfile(_)
            | ConfirmAction::DeleteFolder
            | ConfirmAction::DeleteScript
            | ConfirmAction::DeleteScriptFolder
            | ConfirmAction::DeleteTunnel(_)
            | ConfirmAction::DeleteEnvironment(_)
            | ConfirmAction::DeleteSession(_) => (Label::DialogButtonCancel, Label::DialogButtonDelete),
            ConfirmAction::FilterHistoryClear { .. } => (Label::DialogButtonCancel, Label::DialogButtonClear),
            ConfirmAction::AdoptEnvironment => (Label::DialogButtonCancel, Label::DialogButtonSave),
            ConfirmAction::AdoptPresets => (Label::DialogButtonCancel, Label::DialogButtonContinue),
            ConfirmAction::SetConnection(_) | ConfirmAction::SetContext(_) => {
                (Label::DialogButtonKeep, Label::DialogButtonSwitch)
            }
            ConfirmAction::OverwriteScript => (Label::DialogButtonKeep, Label::DialogButtonReplace),
            ConfirmAction::Copy => (Label::DialogButtonCancel, Label::DialogButtonCopy),
            ConfirmAction::FetchThenCopy => (Label::DialogButtonCancel, Label::DialogButtonFetchCopy),
            ConfirmAction::TrustHostKey => (Label::DialogButtonCancel, Label::DialogButtonTrust),
            ConfirmAction::ExplainAgain | ConfirmAction::FilterCalls(_) | ConfirmAction::TableReadLocks(_) => {
                (Label::DialogButtonCancel, Label::SafetyConfirmRun)
            }
            ConfirmAction::KeychainSecurityTool => (Label::DialogButtonCancel, Label::DialogButtonTurnOn),
            ConfirmAction::ExportStart => (Label::DialogButtonCancel, Label::DialogButtonExport),
            ConfirmAction::ExportReplace | ConfirmAction::TablesReplace => {
                (Label::DialogButtonKeep, Label::DialogButtonReplace)
            }
            ConfirmAction::TablesStart => (Label::DialogButtonCancel, Label::DialogButtonExport),
            ConfirmAction::TablesStop => (Label::DialogButtonKeepGoing, Label::DialogButtonStop),
            ConfirmAction::MonitorAction { kind, .. } => match kind {
                datarig_core::monitor::ActionKind::Cancel => {
                    (Label::DialogButtonKeep, Label::DialogButtonCancelStatement)
                }
                datarig_core::monitor::ActionKind::Terminate => {
                    (Label::DialogButtonKeep, Label::DialogButtonEndSession)
                }
            },
            ConfirmAction::DiscardForm | ConfirmAction::DiscardFormQuit => {
                (Label::DialogButtonKeepEditing, Label::DialogButtonDiscard)
            }
            ConfirmAction::DiscardEdits { .. } | ConfirmAction::LeaveEdits(_) => {
                (Label::DialogButtonKeep, Label::DialogButtonDiscard)
            }
        };
        // Roll back first, commit first, then go on anyway (the server rolls back); Enter stays.
        if let Some(tx) = &self.tx {
            let mut b = vec![(no, KeyCode::Char('n')), (Label::TxButtonRollback, KeyCode::Char('r'))];
            if tx.commit {
                b.push((Label::TxButtonCommit, KeyCode::Char('c')));
            }
            b.push((yes, KeyCode::Char('y')));
            return (b, Some(0));
        }
        // `Enter` says yes only to a copy (see `App::confirm_key`).
        let enter = if matches!(self.action, ConfirmAction::Copy | ConfirmAction::FetchThenCopy) { 1 } else { 0 };
        (vec![(no, KeyCode::Char('n')), (yes, KeyCode::Char('y'))], Some(enter))
    }
}

/// The question whether the terminal shows the Nerd Font icons, with a preview
/// of a few glyphs: asked once when the config has not decided (`icons = auto` or no key), or
/// again from the settings. **No has the focus**: `Enter` says yes only once "Yes" has it.
#[derive(Default)]
pub struct IconsAsk {
    /// "Yes" has the focus (it starts on "No").
    pub yes_focused: bool,
    pub buttons: Buttons,
}

/// The question before statements that may do harm run: every
/// such statement of the run is listed whole, and nothing runs until the user says so. **Cancel
/// has the focus**: `Enter` runs only once "Run" has it; `y` runs, `n`/`Esc` cancel; the list
/// scrolls when it does not fit.
pub struct RunConfirm {
    /// The tab, profile and tab generation the run was asked for: it runs only if they are
    /// still the same when confirmed.
    pub tab: super::TabId,
    pub profile: ProfileId,
    pub binding: u64,
    pub statements: Vec<String>,
    /// The language the statements were read in.
    pub read_in: datarig_core::sql::dialect::Language,
    /// The statements that ask, in order.
    pub items: Vec<super::safety::Dangerous>,
    /// "Run" has the focus (it starts on "Cancel").
    pub run_focused: bool,
    /// The statements run as they are, outside any transaction (a procedure that commits by
    /// itself): only on the tab's session `generation`, still open.
    pub as_is: bool,
    pub generation: u64,
    /// What a yes approves: what it shows, and for a statement offered to run as it is, what
    /// the user said yes to for it before.
    pub approved: Vec<super::safety::Dangerous>,
    /// The list of the statements, scrolled.
    pub body: Body,
    pub buttons: Buttons,
}

/// What tab `tab`'s open transaction did (`Space x s`, `:tx`): its statements that may have
/// written, oldest first, with their rows and time, how long it has been open and idle. `c`
/// commits, `r` rolls back, `Esc` (or `q`, `Enter`) closes; `j`/`k` scroll.
pub struct TxSummary {
    pub tab: super::TabId,
    /// The first line of the list on screen.
    pub scroll: usize,
    pub buttons: Buttons,
}

/// What a profile's query sessions start with and where each item comes from (`:session`, or
/// the profile form's key for its unsaved values), as it was when it opened: it does not follow
/// later changes. `Esc` (or `q`, `Enter`) closes; `j`/`k` scroll.
pub struct SessionView {
    pub title: Localized,
    /// The profile, its database and environment, whether that one is read-only.
    pub head: Vec<SessionLine>,
    /// The items of its plan, in order (or why it has none).
    pub lines: Vec<SessionLine>,
    pub foot: SessionLine,
    /// The first line of the list on screen, and the last first line it can be (as drawn).
    pub scroll: usize,
    pub max_scroll: usize,
    pub buttons: Buttons,
}

/// A line of the session view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionLine {
    /// Words of their own (wrapped), in a tone.
    Text(String, Tone),
    /// An app limit: its name, its value and where it comes from.
    Intent { what: String, value: String, source: String },
    /// Where the statements below come from.
    Source(String),
    /// A statement, sent as written.
    Statement(String),
    /// How the statement above goes behind a pooler in transaction mode.
    Pooled(datarig_core::profile::session::OnPooler),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Strong,
    Muted,
    Warning,
    Error,
}

/// A notice that waits for background work (moving passwords to the keychain). It has no keys
/// of its own: only the `root` keys work while it is shown.
pub struct Busy {
    pub title: Label,
    pub text: Label,
}

pub enum Overlay {
    /// Long cell text of the result grid.
    CellViewer(Viewer),
    /// The connection profile form.
    ProfileForm(Box<ProfileForm>),
    /// The settings screen.
    Settings(super::settings::SettingsScreen),
    /// The export dialog.
    Export(Box<super::export_form::ExportForm>),
    /// Keyboard help (`Space ?`, `F1`).
    Help(Help),
    /// The release notes this build carries (`:whatsnew`, or once after an update).
    WhatsNew(super::whats_new::WhatsNewView),
    /// A newer release is out (at launch, or `:update`).
    UpdateNotice(super::updates::UpdateNotice),
    /// Keys that may follow an unfinished leader sequence.
    WhichKey(WhichKey),
    /// Fuzzy profile switcher (`Ctrl+O`).
    QuickConnect(QuickConnect),
    /// The open and recently closed tabs (`Space t t`, `:tabs`).
    TabList(super::tab_list::TabList),
    /// A table tab's filter and sort dialog (`f`): the pickers, questions and the command
    /// line it leads to open above it.
    FilterDialog(Box<super::filter_dialog::FilterDialog>),
    /// A right-click menu: the explorer's actions for a node, or the result grid's.
    ContextMenu(ContextMenu),
    /// The folder tree of the saved queries: "save as" and "open".
    ScriptTree(super::script_tree::ScriptTree),
    /// A name to type (a new or renamed folder).
    NameInput(NameInput),
    /// A list to pick from (a profile's color, icon or folder).
    Chooser(Chooser),
    /// A list to pick from with a typed filter (the profile form's SSH tunnel).
    Picker(super::picker::Picker),
    /// A yes/no question.
    Confirm(Confirm),
    /// Run statements that may do harm?
    RunConfirm(RunConfirm),
    /// What the open transaction did.
    TxSummary(TxSummary),
    /// A result's pending changes and the statements that apply them.
    EditPreview(Box<super::edit::EditPreview>),
    /// What a profile's sessions start with.
    SessionView(SessionView),
    /// Do the Nerd Font icons show correctly? (asked once)
    IconsAsk(IconsAsk),
    /// Background work the user waits for.
    Busy(Busy),
    /// Password asked at connect time.
    Password(PasswordPrompt),
    /// The `:` command line.
    Commands(CommandLine),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverlayKind {
    CellViewer,
    ProfileForm,
    Settings,
    Export,
    Help,
    WhatsNew,
    UpdateNotice,
    WhichKey,
    QuickConnect,
    TabList,
    FilterDialog,
    ContextMenu,
    ScriptTree,
    NameInput,
    Chooser,
    Picker,
    Confirm,
    RunConfirm,
    TxSummary,
    EditPreview,
    SessionView,
    IconsAsk,
    Busy,
    Password,
    Commands,
}

impl OverlayKind {
    /// A dialog of this kind asks something or tells something the user did not ask for (a
    /// question, a prompt, a notice to read): raised by a background event, it opens by itself
    /// ([`Overlays`]). A list, a form or the command line a background event opens or fills
    /// again goes on with what the user asked for: it opens as theirs.
    pub fn asks(self) -> bool {
        matches!(
            self,
            OverlayKind::Confirm
                | OverlayKind::RunConfirm
                | OverlayKind::TxSummary
                | OverlayKind::EditPreview
                | OverlayKind::SessionView
                | OverlayKind::IconsAsk
                | OverlayKind::Password
                | OverlayKind::UpdateNotice
                | OverlayKind::WhatsNew
        )
    }
}

impl Overlay {
    pub fn kind(&self) -> OverlayKind {
        match self {
            Overlay::CellViewer(_) => OverlayKind::CellViewer,
            Overlay::ProfileForm(_) => OverlayKind::ProfileForm,
            Overlay::Settings(_) => OverlayKind::Settings,
            Overlay::Export(_) => OverlayKind::Export,
            Overlay::Help(_) => OverlayKind::Help,
            Overlay::WhatsNew(_) => OverlayKind::WhatsNew,
            Overlay::UpdateNotice(_) => OverlayKind::UpdateNotice,
            Overlay::WhichKey(_) => OverlayKind::WhichKey,
            Overlay::QuickConnect(_) => OverlayKind::QuickConnect,
            Overlay::TabList(_) => OverlayKind::TabList,
            Overlay::FilterDialog(_) => OverlayKind::FilterDialog,
            Overlay::ContextMenu(_) => OverlayKind::ContextMenu,
            Overlay::ScriptTree(_) => OverlayKind::ScriptTree,
            Overlay::NameInput(_) => OverlayKind::NameInput,
            Overlay::Chooser(_) => OverlayKind::Chooser,
            Overlay::Picker(_) => OverlayKind::Picker,
            Overlay::Confirm(_) => OverlayKind::Confirm,
            Overlay::RunConfirm(_) => OverlayKind::RunConfirm,
            Overlay::TxSummary(_) => OverlayKind::TxSummary,
            Overlay::EditPreview(_) => OverlayKind::EditPreview,
            Overlay::SessionView(_) => OverlayKind::SessionView,
            Overlay::IconsAsk(_) => OverlayKind::IconsAsk,
            Overlay::Busy(_) => OverlayKind::Busy,
            Overlay::Password(_) => OverlayKind::Password,
            Overlay::Commands(_) => OverlayKind::Commands,
        }
    }
}

/// The open dialogs, bottom to top, and the ones waiting to open.
///
/// A dialog that asks ([`OverlayKind::asks`]) opens by itself (`own`) when no key of the user's
/// opened it: something in the background raised it (a connection's question, a reply of the
/// server, a timer, the launch), or it waited behind another one that closed. Such a dialog
/// - never takes the place of an open dialog, nor opens over one or over a question the status
///   bar asks (`held`): it waits (`waiting`, in the order they came) and opens, one at a time,
///   once nothing is open (but the profile form, for one that may open over it);
/// - takes no key while it is on top until it has been on screen for [`ARM_DELAY`], as long as a
///   click waits: `top_since` is when the dialog on top was first drawn there, started over by
///   every key that comes before then, so a key typed or held as it came up never answers it.
#[derive(Default)]
pub struct Overlays {
    stack: Vec<Overlay>,
    own: Vec<OverlayKind>,
    top_since: Option<Instant>,
    /// A background event is being handled: what opens now opens by itself.
    background: bool,
    /// The status bar asks a question, or an Apply waits for its counts.
    held: bool,
    /// Dialogs that opened by themselves and wait; `true` with one that may open over the
    /// profile form.
    waiting: VecDeque<(Overlay, bool)>,
    /// Where the dialog pushed last went (its kind when it opened), for what finishes building
    /// it ([`Overlays::pushed_confirm_mut`]).
    last: Option<Pushed>,
}

/// Where a pushed dialog went.
#[derive(Clone, Copy)]
enum Pushed {
    Open(OverlayKind),
    Waiting,
}

/// `a` and `b` ask the same: the later one replaces the earlier while they wait, as it would
/// an open one (a run confirmation each for its own run, a yes/no question by what it does).
fn same_question(a: &Overlay, b: &Overlay) -> bool {
    match (a, b) {
        (Overlay::Confirm(x), Overlay::Confirm(y)) => x.action == y.action,
        (Overlay::RunConfirm(_), _) => false,
        _ => a.kind() == b.kind(),
    }
}

impl Overlays {
    /// Open `o`, replacing an open overlay of the same kind. One that asks
    /// ([`OverlayKind::asks`]), opened while a background event is handled, opens by itself
    /// ([`Overlays::push_own`]).
    pub fn push(&mut self, o: Overlay) {
        if self.background && o.kind().asks() {
            return self.push_own(o, false);
        }
        self.push_user(o);
    }

    /// Open `o` as the user's, replacing an open overlay of the same kind. A form shown for the
    /// first time keeps its values to tell later whether it was edited.
    fn push_user(&mut self, mut o: Overlay) {
        if let Overlay::ProfileForm(f) = &mut o {
            f.mark_opened();
        }
        let kind = o.kind();
        self.close(kind);
        let at = self.stack.iter().position(|x| x.kind() > kind).unwrap_or(self.stack.len());
        self.stack.insert(at, o);
        if at + 1 == self.stack.len() {
            self.top_since = None;
        }
        self.last = Some(Pushed::Open(kind));
    }

    /// Open `o` now over the dialog it answers, though no key opened it (a worker's answer the
    /// user waits for): like a dialog that opens by itself, it takes keys only once it has been
    /// on screen for [`ARM_DELAY`].
    pub fn push_armed(&mut self, o: Overlay) {
        let kind = o.kind();
        self.push_user(o);
        self.own.push(kind);
    }

    /// Open `o`, a dialog that opens by itself ([`Overlays`]): now when the way is clear
    /// ([`Overlays::free_for_own`]), else it waits. `over_form`: it may open over the profile form
    /// (a question of the test the form runs, or what the launch shows over the new-profile form
    /// it opens).
    pub fn push_own(&mut self, o: Overlay, over_form: bool) {
        if !self.free_for_own(over_form) {
            self.waiting.retain(|w| !same_question(&w.0, &o));
            self.waiting.push_back((o, over_form));
            self.last = Some(Pushed::Waiting);
            return;
        }
        let kind = o.kind();
        self.push_user(o);
        self.own.push(kind);
    }

    /// Nothing stands in the way of a dialog that opens by itself: the status bar asks nothing
    /// and no dialog is open (`over_form`: but the profile form).
    fn way_clear(&self, over_form: bool) -> bool {
        !self.held && self.stack.iter().all(|o| over_form && o.kind() == OverlayKind::ProfileForm)
    }

    /// A dialog that opens by itself may open now: its way is clear, and none that waits could
    /// open before it.
    pub fn free_for_own(&self, over_form: bool) -> bool {
        self.way_clear(over_form) && !self.waiting.iter().any(|w| self.way_clear(w.1))
    }

    /// The first dialog waiting whose way is clear opens; whether one did.
    pub fn release(&mut self) -> bool {
        let Some(i) = self.waiting.iter().position(|w| self.way_clear(w.1)) else { return false };
        let Some((o, _)) = self.waiting.remove(i) else { return false };
        let kind = o.kind();
        self.push_user(o);
        self.own.push(kind);
        true
    }

    /// A dialog of `kind` is open or waits to open.
    pub fn asked(&self, kind: OverlayKind) -> bool {
        self.is_open(kind) || self.waiting.iter().any(|w| w.0.kind() == kind)
    }

    /// The dialog pushed last, open or waiting: what finishes building it right after its push
    /// reaches it, never another open dialog of its kind.
    fn pushed_mut(&mut self) -> Option<&mut Overlay> {
        match self.last? {
            Pushed::Open(kind) => self.stack.iter_mut().find(|o| o.kind() == kind),
            Pushed::Waiting => self.waiting.back_mut().map(|w| &mut w.0),
        }
    }

    /// [`Overlays::pushed_mut`], a yes/no question.
    pub fn pushed_confirm(&mut self) -> Option<&Confirm> {
        self.pushed_confirm_mut().map(|c| &*c)
    }

    /// [`Overlays::pushed_mut`], a yes/no question.
    pub fn pushed_confirm_mut(&mut self) -> Option<&mut Confirm> {
        if let Some(Overlay::Confirm(c)) = self.pushed_mut() { Some(c) } else { None }
    }

    /// [`Overlays::pushed_mut`], a run confirmation.
    pub fn pushed_run_confirm_mut(&mut self) -> Option<&mut RunConfirm> {
        if let Some(Overlay::RunConfirm(c)) = self.pushed_mut() { Some(c) } else { None }
    }

    /// From now on (`on`) what opens opens by itself, or no longer; whether it did before.
    pub fn set_background(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.background, on)
    }

    /// A background event is being handled.
    pub fn in_background(&self) -> bool {
        self.background
    }

    /// The status bar asks a question, or an Apply waits for its counts (`held`): nothing opens
    /// by itself over it.
    pub fn set_held(&mut self, held: bool) {
        self.held = held;
    }

    pub fn close(&mut self, kind: OverlayKind) {
        let top = self.stack.last().is_some_and(|o| o.kind() == kind);
        let before = self.stack.len();
        self.stack.retain(|o| o.kind() != kind);
        if self.stack.len() != before {
            self.closed(kind, top);
        }
    }

    /// A dialog of `kind` went (`top`: it was the one on top).
    fn closed(&mut self, kind: OverlayKind, top: bool) {
        self.own.retain(|k| *k != kind);
        if top {
            self.top_since = None;
        }
    }

    /// Remove the dialog of `kind` and hand it over.
    fn take(&mut self, kind: OverlayKind) -> Option<Overlay> {
        let i = self.stack.iter().position(|o| o.kind() == kind)?;
        let top = i + 1 == self.stack.len();
        let o = self.stack.remove(i);
        self.closed(kind, top);
        Some(o)
    }

    /// The dialog on top opened by itself and has not been on screen for [`ARM_DELAY`] at `now`
    /// (or not been drawn yet): it takes no key.
    pub fn top_unarmed(&self, now: Instant) -> bool {
        let own = self.stack.last().is_some_and(|o| self.own.contains(&o.kind()));
        own && self.top_since.is_none_or(|t| now.saturating_duration_since(t) < ARM_DELAY)
    }

    /// The dialog on top was drawn at `now`: its clock starts, unless it runs already.
    pub fn top_drawn(&mut self, now: Instant) {
        if !self.stack.is_empty() {
            self.top_since.get_or_insert(now);
        }
    }

    /// A key came at `now` before the dialog on top took keys: its clock starts over.
    pub fn top_too_soon(&mut self, now: Instant) {
        if let Some(t) = self.top_since.as_mut() {
            *t = now;
        }
    }

    pub fn is_open(&self, kind: OverlayKind) -> bool {
        self.stack.iter().any(|o| o.kind() == kind)
    }

    /// The overlay that has the keyboard.
    pub fn top(&self) -> Option<&Overlay> {
        self.stack.last()
    }

    /// Bottom to top (drawing order).
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Overlay> {
        self.stack.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    /// The top dialog's arming clock and arm start over (it just came on top).
    pub fn rearm_top(&mut self) {
        match self.stack.last_mut() {
            Some(Overlay::Confirm(c)) => c.buttons.press = Press::default(),
            Some(Overlay::RunConfirm(c)) => c.buttons.press = Press::default(),
            Some(Overlay::TxSummary(s)) => s.buttons.press = Press::default(),
            Some(Overlay::EditPreview(p)) => p.buttons.press = Press::default(),
            Some(Overlay::SessionView(s)) => s.buttons.press = Press::default(),
            Some(Overlay::IconsAsk(q)) => q.buttons.press = Press::default(),
            Some(Overlay::Password(p)) => p.buttons.press = Press::default(),
            Some(Overlay::NameInput(n)) => n.buttons.press = Press::default(),
            Some(Overlay::ProfileForm(f)) => f.press = Press::default(),
            Some(Overlay::Export(f)) => f.buttons.press = Press::default(),
            Some(Overlay::Chooser(c)) => c.press = Press::default(),
            Some(Overlay::Picker(p)) => p.rearm(),
            Some(Overlay::QuickConnect(q)) => q.press = Press::default(),
            Some(Overlay::TabList(l)) => l.press = Press::default(),
            Some(Overlay::Commands(c)) => c.press = Press::default(),
            Some(Overlay::FilterDialog(d)) => d.press = Press::default(),
            _ => {}
        }
    }

    /// A dialog that blocks the screen below it (everything but the cell viewer).
    pub fn modal(&self) -> bool {
        self.stack.iter().any(|o| o.kind() != OverlayKind::CellViewer)
    }

    pub fn command_line(&self) -> Option<&CommandLine> {
        self.stack.iter().find_map(|o| if let Overlay::Commands(p) = o { Some(p) } else { None })
    }

    pub fn command_line_mut(&mut self) -> Option<&mut CommandLine> {
        self.stack.iter_mut().find_map(|o| if let Overlay::Commands(p) = o { Some(p) } else { None })
    }

    pub fn form(&self) -> Option<&ProfileForm> {
        self.stack.iter().find_map(|o| if let Overlay::ProfileForm(f) = o { Some(&**f) } else { None })
    }

    pub fn form_mut(&mut self) -> Option<&mut ProfileForm> {
        self.stack.iter_mut().find_map(|o| if let Overlay::ProfileForm(f) = o { Some(&mut **f) } else { None })
    }

    /// The profile form: the open form, or the one waiting under it (a tunnel form opened from
    /// its SSH tunnel list).
    pub fn profile_form_mut(&mut self) -> Option<&mut ProfileForm> {
        let f = self.form_mut()?;
        if f.back_to.is_some() { f.back_to.as_deref_mut() } else { Some(f) }
    }

    /// Close the profile form and hand it over.
    pub fn take_form(&mut self) -> Option<Box<ProfileForm>> {
        match self.take(OverlayKind::ProfileForm)? {
            Overlay::ProfileForm(f) => Some(f),
            _ => None,
        }
    }

    pub fn settings(&self) -> Option<&super::settings::SettingsScreen> {
        self.stack.iter().find_map(|o| if let Overlay::Settings(s) = o { Some(s) } else { None })
    }

    pub fn export_form(&self) -> Option<&super::export_form::ExportForm> {
        self.stack.iter().find_map(|o| if let Overlay::Export(f) = o { Some(&**f) } else { None })
    }

    pub fn export_form_mut(&mut self) -> Option<&mut super::export_form::ExportForm> {
        self.stack.iter_mut().find_map(|o| if let Overlay::Export(f) = o { Some(&mut **f) } else { None })
    }

    pub fn settings_mut(&mut self) -> Option<&mut super::settings::SettingsScreen> {
        self.stack.iter_mut().find_map(|o| if let Overlay::Settings(s) = o { Some(s) } else { None })
    }

    pub fn menu(&self) -> Option<&ContextMenu> {
        self.stack.iter().find_map(|o| if let Overlay::ContextMenu(m) = o { Some(m) } else { None })
    }

    pub fn menu_mut(&mut self) -> Option<&mut ContextMenu> {
        self.stack.iter_mut().find_map(|o| if let Overlay::ContextMenu(m) = o { Some(m) } else { None })
    }

    pub fn chooser(&self) -> Option<&Chooser> {
        self.stack.iter().find_map(|o| if let Overlay::Chooser(c) = o { Some(c) } else { None })
    }

    pub fn chooser_mut(&mut self) -> Option<&mut Chooser> {
        self.stack.iter_mut().find_map(|o| if let Overlay::Chooser(c) = o { Some(c) } else { None })
    }

    pub fn picker(&self) -> Option<&super::picker::Picker> {
        self.stack.iter().find_map(|o| if let Overlay::Picker(p) = o { Some(p) } else { None })
    }

    pub fn picker_mut(&mut self) -> Option<&mut super::picker::Picker> {
        self.stack.iter_mut().find_map(|o| if let Overlay::Picker(p) = o { Some(p) } else { None })
    }

    pub fn script_tree(&self) -> Option<&super::script_tree::ScriptTree> {
        self.stack.iter().find_map(|o| if let Overlay::ScriptTree(t) = o { Some(t) } else { None })
    }

    pub fn script_tree_mut(&mut self) -> Option<&mut super::script_tree::ScriptTree> {
        self.stack.iter_mut().find_map(|o| if let Overlay::ScriptTree(t) = o { Some(t) } else { None })
    }

    pub fn name_input(&self) -> Option<&NameInput> {
        self.stack.iter().find_map(|o| if let Overlay::NameInput(n) = o { Some(n) } else { None })
    }

    pub fn name_input_mut(&mut self) -> Option<&mut NameInput> {
        self.stack.iter_mut().find_map(|o| if let Overlay::NameInput(n) = o { Some(n) } else { None })
    }

    pub fn quick(&self) -> Option<&QuickConnect> {
        self.stack.iter().find_map(|o| if let Overlay::QuickConnect(q) = o { Some(q) } else { None })
    }

    pub fn quick_mut(&mut self) -> Option<&mut QuickConnect> {
        self.stack.iter_mut().find_map(|o| if let Overlay::QuickConnect(q) = o { Some(q) } else { None })
    }

    pub fn filter_dialog_mut(&mut self) -> Option<&mut super::filter_dialog::FilterDialog> {
        self.stack.iter_mut().find_map(|o| if let Overlay::FilterDialog(d) = o { Some(&mut **d) } else { None })
    }

    pub fn tab_list(&self) -> Option<&super::tab_list::TabList> {
        self.stack.iter().find_map(|o| if let Overlay::TabList(l) = o { Some(l) } else { None })
    }

    pub fn tab_list_mut(&mut self) -> Option<&mut super::tab_list::TabList> {
        self.stack.iter_mut().find_map(|o| if let Overlay::TabList(l) = o { Some(l) } else { None })
    }

    pub fn prompt(&self) -> Option<&PasswordPrompt> {
        self.stack.iter().find_map(|o| if let Overlay::Password(p) = o { Some(p) } else { None })
    }

    /// Close the password prompt and hand it over.
    pub fn take_prompt(&mut self) -> Option<PasswordPrompt> {
        match self.take(OverlayKind::Password)? {
            Overlay::Password(p) => Some(p),
            _ => None,
        }
    }

    pub fn prompt_mut(&mut self) -> Option<&mut PasswordPrompt> {
        self.stack.iter_mut().find_map(|o| if let Overlay::Password(p) = o { Some(p) } else { None })
    }

    pub fn help(&self) -> Option<&Help> {
        self.stack.iter().find_map(|o| if let Overlay::Help(h) = o { Some(h) } else { None })
    }

    pub fn help_mut(&mut self) -> Option<&mut Help> {
        self.stack.iter_mut().find_map(|o| if let Overlay::Help(h) = o { Some(h) } else { None })
    }

    pub fn which_key(&self) -> Option<&WhichKey> {
        self.stack.iter().find_map(|o| if let Overlay::WhichKey(w) = o { Some(w) } else { None })
    }

    pub fn which_key_mut(&mut self) -> Option<&mut WhichKey> {
        self.stack.iter_mut().find_map(|o| if let Overlay::WhichKey(w) = o { Some(w) } else { None })
    }

    pub fn confirm(&self) -> Option<&Confirm> {
        self.stack.iter().find_map(|o| if let Overlay::Confirm(c) = o { Some(c) } else { None })
    }

    pub fn confirm_mut(&mut self) -> Option<&mut Confirm> {
        self.stack.iter_mut().find_map(|o| if let Overlay::Confirm(c) = o { Some(c) } else { None })
    }

    pub fn run_confirm(&self) -> Option<&RunConfirm> {
        self.stack.iter().find_map(|o| if let Overlay::RunConfirm(c) = o { Some(c) } else { None })
    }

    /// Close the run confirmation and hand it over.
    pub fn take_run_confirm(&mut self) -> Option<RunConfirm> {
        match self.take(OverlayKind::RunConfirm)? {
            Overlay::RunConfirm(c) => Some(c),
            _ => None,
        }
    }

    pub fn icons_ask(&self) -> Option<&IconsAsk> {
        self.stack.iter().find_map(|o| if let Overlay::IconsAsk(c) = o { Some(c) } else { None })
    }

    pub fn icons_ask_mut(&mut self) -> Option<&mut IconsAsk> {
        self.stack.iter_mut().find_map(|o| if let Overlay::IconsAsk(c) = o { Some(c) } else { None })
    }

    pub fn run_confirm_mut(&mut self) -> Option<&mut RunConfirm> {
        self.stack.iter_mut().find_map(|o| if let Overlay::RunConfirm(c) = o { Some(c) } else { None })
    }

    pub fn edit_preview(&self) -> Option<&super::edit::EditPreview> {
        self.stack.iter().find_map(|o| if let Overlay::EditPreview(p) = o { Some(&**p) } else { None })
    }

    pub fn edit_preview_mut(&mut self) -> Option<&mut super::edit::EditPreview> {
        self.stack.iter_mut().find_map(|o| if let Overlay::EditPreview(p) = o { Some(&mut **p) } else { None })
    }

    pub fn tx_summary(&self) -> Option<&TxSummary> {
        self.stack.iter().find_map(|o| if let Overlay::TxSummary(s) = o { Some(s) } else { None })
    }

    pub fn tx_summary_mut(&mut self) -> Option<&mut TxSummary> {
        self.stack.iter_mut().find_map(|o| if let Overlay::TxSummary(s) = o { Some(s) } else { None })
    }

    pub fn whats_new(&self) -> Option<&super::whats_new::WhatsNewView> {
        self.stack.iter().find_map(|o| if let Overlay::WhatsNew(w) = o { Some(w) } else { None })
    }

    pub fn whats_new_mut(&mut self) -> Option<&mut super::whats_new::WhatsNewView> {
        self.stack.iter_mut().find_map(|o| if let Overlay::WhatsNew(w) = o { Some(w) } else { None })
    }

    pub fn update_notice(&self) -> Option<&super::updates::UpdateNotice> {
        self.stack.iter().find_map(|o| if let Overlay::UpdateNotice(n) = o { Some(n) } else { None })
    }

    pub fn update_notice_mut(&mut self) -> Option<&mut super::updates::UpdateNotice> {
        self.stack.iter_mut().find_map(|o| if let Overlay::UpdateNotice(n) = o { Some(n) } else { None })
    }

    pub fn session_view(&self) -> Option<&SessionView> {
        self.stack.iter().find_map(|o| if let Overlay::SessionView(s) = o { Some(s) } else { None })
    }

    pub fn session_view_mut(&mut self) -> Option<&mut SessionView> {
        self.stack.iter_mut().find_map(|o| if let Overlay::SessionView(s) = o { Some(s) } else { None })
    }

    pub fn viewer(&self) -> Option<&Viewer> {
        self.stack.iter().find_map(|o| if let Overlay::CellViewer(v) = o { Some(v) } else { None })
    }

    pub fn viewer_mut(&mut self) -> Option<&mut Viewer> {
        self.stack.iter_mut().find_map(|o| if let Overlay::CellViewer(v) = o { Some(v) } else { None })
    }
}

#[cfg(test)]
mod tests;
