//! Connection profile form state: a large dialog with three
//! sections. **Basic**: the driver (only registered drivers can be picked), the required fields
//! first, the password storage selector whose field follows the chosen source, and a DSN
//! kept in two-way sync with the fields. **SSH**: the tunnel: none (the default), a tunnel
//! preset, or one of this profile only (its bastion's fields), which "save as tunnel preset"
//! turns into a new preset when the form is saved. **Advanced**: SSL mode and the server-side
//! statement cache (PostgreSQL), the server's public key file and key retrieval (MySQL),
//! the environment (picked from a list, like the SSH tunnel), the session preset (a list too:
//! its environment's, none, or one of its database) and its own session SQL, color, icon and
//! folder. No I/O here; `App` persists and tests.
//!
//! The same form edits a tunnel preset ([`FormKind::Tunnel`]): its name and the SSH section's
//! bastion fields, nothing else; an environment ([`FormKind::Environment`]): its name,
//! color, badge and rules; and a session preset ([`FormKind::Session`]): its name, its database
//! and its statements (one field, `;` between them).

use crate::widgets::statement_list::StatementList;
use crate::widgets::text_input::{InputResult, TextInput};
use datarig_core::engine::{self, FormFields};
use datarig_core::policy::{self, CommitRule, Confirm, Environment, EnvironmentId, PagingMode, Policy};
use datarig_core::profile::color::{self, ProfileColor};
use datarig_core::profile::dsn::{self, Dsn, DsnError, Scheme};
use datarig_core::profile::file::{self, PathProblem};
use datarig_core::profile::mongo_uri;
use datarig_core::profile::session::{self, Dbms, SessionPreset, SessionPresetId, SessionRef};
use datarig_core::profile::ssh::{SshAuth, SshSettings};
use datarig_core::profile::tunnel::{self, TunnelId, TunnelPreset};
use datarig_core::profile::{ConnectionConfig, SSL_MODES};
use datarig_core::secret::command;
use datarig_core::secret::source::valid_env_name;
use datarig_core::secret::{PasswordSource, SourceKind};
use datarig_core::tls::{TlsFile, TlsMode};
use datarig_i18n::{Label, Msg};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The drivers the form lists, in order: `(driver name, display name)`. Only the ones the
/// app has a driver for can be picked; the others are shown as not yet supported.
pub const DRIVERS: [(&str, &str); 8] = [
    ("postgres", "PostgreSQL"),
    ("mysql", "MySQL"),
    (crate::drivers::MARIADB_FORM_KEY, "MariaDB"),
    ("sqlite", "SQLite"),
    ("sqlserver", "SQL Server"),
    ("mongodb", "MongoDB"),
    ("redis", "Redis"),
    ("elasticsearch", "Elasticsearch"),
];

/// Engine `e` as the profile form names it ([`DRIVERS`]).
pub(crate) fn engine_name(e: engine::EngineId) -> &'static str {
    let key = e.spec().form_key;
    DRIVERS.iter().find(|d| d.0 == key).map_or(key, |d| d.1)
}

/// The form's sections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Basic,
    Ssh,
    Advanced,
}

impl Section {
    pub const ALL: [Section; 3] = [Section::Basic, Section::Ssh, Section::Advanced];

    pub fn label(self) -> Label {
        match self {
            Section::Basic => Label::FormSectionBasic,
            Section::Ssh => Label::FormSectionSsh,
            Section::Advanced => Label::FormSectionAdvanced,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// The driver selector (Basic, first).
    Driver,
    Name,
    /// MongoDB connection scheme toggle (`mongodb://` vs `mongodb+srv://`, Basic).
    MongoSrv,
    Host,
    Port,
    User,
    /// The password storage selector.
    Source,
    /// The password (keychain and file sources).
    Password,
    /// The command of the `command` source.
    Command,
    /// The variable name of the `env` source.
    Env,
    Database,
    /// MongoDB `appName` query parameter (Basic).
    MongoAppName,
    Dsn,
    /// The database file of a file engine (SQLite): its only Basic field after the name.
    Path,
    /// The TLS mode (both drivers, each spelling its own).
    SslMode,
    /// The TLS files (Advanced): the CA file, the client certificate and its key.
    TlsCa,
    TlsCert,
    TlsKey,
    /// MongoDB `authSource` and `replicaSet` query parameters (Advanced).
    MongoAuthSource,
    MongoReplicaSet,
    /// The server-side statement cache, on or off (Advanced).
    StatementCache,
    /// MySQL: the server's public key file (Advanced).
    ServerKey,
    /// MySQL: a direct login may ask the server for its public key, or not (Advanced).
    KeyRetrieval,
    /// The environment, picked from a list (Advanced).
    Environment,
    /// The session preset, picked from a list (Advanced; [`Field::SessionSql`] is its own
    /// statements there).
    SessionPreset,
    /// Color, icon and folder: pickers (Advanced).
    Color,
    Icon,
    Folder,
    /// The SSH tunnel: on or off, then the bastion.
    SshEnabled,
    SshHost,
    SshPort,
    SshUser,
    /// How to log in (a selector).
    SshAuth,
    SshKeyFile,
    /// Where the passphrase or password comes from (a selector).
    SshSource,
    /// The passphrase or password (keychain and file sources).
    SshSecret,
    SshCommand,
    SshEnv,
    SshKeepalive,
    SshTimeout,
    /// An environment's badge, read-only switch, which statements ask, how it commits, how long
    /// an open transaction may be idle (the app's warning, the server's limit), paging, idle
    /// timeout, spill limit, idle disconnect and lock wait limit (the environment form).
    EnvBadge,
    EnvReadOnly,
    EnvConfirm,
    EnvCommit,
    EnvTxWarning,
    EnvTxRollback,
    EnvPaging,
    EnvIdle,
    EnvSpill,
    EnvIdleDisconnect,
    EnvLockWait,
    /// The environment's session preset for each database, picked from a list.
    EnvSessionPg,
    EnvSessionMy,
    /// A session preset's database (a selector) and its statements (the session preset form).
    SessionDbms,
    SessionSql,
    Test,
    Save,
    Cancel,
}

/// The fields of each section in the order `Tab` visits them, before the ones the source hides
/// are left out ([`ProfileForm::fields`]). The buttons follow in both.
pub const BASIC: [Field; 12] = [
    Field::Driver,
    Field::Name,
    Field::MongoSrv,
    Field::Host,
    Field::Port,
    Field::User,
    Field::Source,
    Field::Password,
    Field::Command,
    Field::Env,
    Field::Database,
    Field::MongoAppName,
];
pub const ADVANCED: [Field; 15] = [
    Field::SslMode,
    Field::TlsCa,
    Field::TlsCert,
    Field::TlsKey,
    Field::MongoAuthSource,
    Field::MongoReplicaSet,
    Field::StatementCache,
    Field::ServerKey,
    Field::KeyRetrieval,
    Field::Environment,
    Field::SessionPreset,
    Field::SessionSql,
    Field::Color,
    Field::Icon,
    Field::Folder,
];
/// The Basic section of a file engine's profile (SQLite): no server to reach, no password.
pub const BASIC_FILE: [Field; 3] = [Field::Driver, Field::Name, Field::Path];
/// The Advanced fields a file engine's profile shows: no TLS, nor any server's own settings.
const ADVANCED_FILE: [Field; 6] =
    [Field::Environment, Field::SessionPreset, Field::SessionSql, Field::Color, Field::Icon, Field::Folder];
/// The environment form's fields, in order.
pub const ENVIRONMENT: [Field; 15] = [
    Field::Name,
    Field::Color,
    Field::EnvBadge,
    Field::EnvReadOnly,
    Field::EnvConfirm,
    Field::EnvCommit,
    Field::EnvTxWarning,
    Field::EnvTxRollback,
    Field::EnvPaging,
    Field::EnvIdle,
    Field::EnvSpill,
    Field::EnvIdleDisconnect,
    Field::EnvLockWait,
    Field::EnvSessionPg,
    Field::EnvSessionMy,
];
/// The session preset form's fields, in order.
pub const SESSION: [Field; 3] = [Field::Name, Field::SessionDbms, Field::SessionSql];
pub const BUTTONS: [Field; 3] = [Field::Test, Field::Save, Field::Cancel];
pub const SSH: [Field; 12] = [
    Field::SshEnabled,
    Field::SshHost,
    Field::SshPort,
    Field::SshUser,
    Field::SshAuth,
    Field::SshKeyFile,
    Field::SshSource,
    Field::SshSecret,
    Field::SshCommand,
    Field::SshEnv,
    Field::SshKeepalive,
    Field::SshTimeout,
];

/// Every field with a label, for the width of the label column.
pub const FIELDS: [Field; 29] = [
    Field::Driver,
    Field::Name,
    Field::MongoSrv,
    Field::Host,
    Field::Port,
    Field::User,
    Field::Source,
    Field::Password,
    Field::Command,
    Field::Env,
    Field::Database,
    Field::MongoAppName,
    Field::Dsn,
    Field::Path,
    Field::SslMode,
    Field::TlsCa,
    Field::TlsCert,
    Field::TlsKey,
    Field::MongoAuthSource,
    Field::MongoReplicaSet,
    Field::StatementCache,
    Field::ServerKey,
    Field::KeyRetrieval,
    Field::Environment,
    Field::SessionPreset,
    Field::SessionSql,
    Field::Color,
    Field::Icon,
    Field::Folder,
];

/// The field under the storage selector for `source` (`None` for `prompt`).
pub fn secret_field(source: SourceKind) -> Option<Field> {
    match source {
        SourceKind::Keychain | SourceKind::File => Some(Field::Password),
        SourceKind::Command => Some(Field::Command),
        SourceKind::Env => Some(Field::Env),
        SourceKind::Prompt => None,
    }
}

/// Short name of a source for the form's selector.
pub fn source_choice(kind: SourceKind) -> Label {
    match kind {
        SourceKind::Keychain => Label::FormSourceKeychain,
        SourceKind::File => Label::FormSourceFile,
        SourceKind::Command => Label::FormSourceCommand,
        SourceKind::Env => Label::FormSourceEnv,
        SourceKind::Prompt => Label::FormSourcePrompt,
    }
}

/// The name of a way to log in to the bastion, in its field.
pub fn ssh_auth_choice(a: SshAuth) -> Label {
    match a {
        SshAuth::Key => Label::FormSshAuthKey,
        SshAuth::Password => Label::FormSshAuthPassword,
        SshAuth::Agent => Label::FormSshAuthAgent,
        SshAuth::KeyboardInteractive => Label::FormSshAuthKeyboardInteractive,
    }
}

/// Name of a source in messages ("the OS keychain", "the secrets file", …).
pub fn source_name(kind: SourceKind) -> Label {
    match kind {
        SourceKind::Keychain => Label::SourceKeychain,
        SourceKind::File => Label::SourceFile,
        SourceKind::Command => Label::SourceCommand,
        SourceKind::Env => Label::SourceEnv,
        SourceKind::Prompt => Label::SourcePrompt,
    }
}

impl Field {
    pub fn label(self) -> Label {
        match self {
            Field::Driver => Label::FormFieldDriver,
            Field::Name => Label::FormFieldName,
            Field::MongoSrv => Label::FormFieldMongoSrv,
            Field::Host => Label::FormFieldHost,
            Field::Port => Label::FormFieldPort,
            Field::User => Label::FormFieldUser,
            Field::Source => Label::FormFieldSource,
            Field::Password => Label::FormFieldPassword,
            Field::Command => Label::FormFieldCommand,
            Field::Env => Label::FormFieldEnv,
            Field::Database => Label::FormFieldDatabase,
            Field::MongoAppName => Label::FormFieldMongoAppName,
            Field::SslMode => Label::FormFieldSslmode,
            Field::TlsCa => Label::FormFieldTlsCa,
            Field::TlsCert => Label::FormFieldTlsCert,
            Field::TlsKey => Label::FormFieldTlsKey,
            Field::MongoAuthSource => Label::FormFieldMongoAuthSource,
            Field::MongoReplicaSet => Label::FormFieldMongoReplicaSet,
            Field::Dsn => Label::FormFieldDsn,
            Field::Path => Label::FormFieldPath,
            Field::StatementCache => Label::FormFieldStatementCache,
            Field::ServerKey => Label::FormFieldServerKey,
            Field::KeyRetrieval => Label::FormFieldKeyRetrieval,
            Field::Environment => Label::FormFieldEnvironment,
            Field::Color => Label::FormFieldColor,
            Field::Icon => Label::FormFieldIcon,
            Field::Folder => Label::FormFieldFolder,
            Field::SshEnabled => Label::FormFieldSshEnabled,
            Field::SshHost => Label::FormFieldSshHost,
            Field::SshPort => Label::FormFieldPort,
            Field::SshUser => Label::FormFieldUser,
            Field::SshAuth => Label::FormFieldSshAuth,
            Field::SshKeyFile => Label::FormFieldSshKeyFile,
            Field::SshSource => Label::FormFieldSource,
            Field::SshSecret => Label::FormFieldSshSecret,
            Field::SshCommand => Label::FormFieldCommand,
            Field::SshEnv => Label::FormFieldEnv,
            Field::SshKeepalive => Label::FormFieldSshKeepalive,
            Field::SshTimeout => Label::FormFieldSshTimeout,
            Field::EnvBadge => Label::FormFieldBadge,
            Field::EnvReadOnly => Label::FormFieldReadOnly,
            Field::EnvConfirm => Label::FormFieldConfirm,
            Field::EnvCommit => Label::FormFieldCommit,
            Field::EnvTxWarning => Label::FormFieldTxIdleWarning,
            Field::EnvTxRollback => Label::FormFieldTxIdleRollback,
            Field::EnvPaging => Label::FormFieldPaging,
            Field::EnvIdle => Label::FormFieldIdleTimeout,
            Field::EnvSpill => Label::FormFieldSpillLimit,
            Field::EnvIdleDisconnect => Label::FormFieldIdleDisconnect,
            Field::EnvLockWait => Label::FormFieldLockWait,
            Field::SessionPreset => Label::FormFieldSessionPreset,
            Field::EnvSessionPg => Label::FormFieldEnvSessionPostgres,
            Field::EnvSessionMy => Label::FormFieldEnvSessionMysql,
            Field::SessionDbms => Label::FormFieldSessionDbms,
            Field::SessionSql => Label::FormFieldSessionSql,
            Field::Test => Label::FormButtonTest,
            Field::Save => Label::FormButtonSave,
            Field::Cancel => Label::FormButtonCancel,
        }
    }

    pub fn is_button(self) -> bool {
        matches!(self, Field::Test | Field::Save | Field::Cancel)
    }

    /// A file field the file picker fills (`form.pick_key_file`, its `[…]`): the SSH key file,
    /// the database file of a file engine and the TLS files.
    pub fn browses(self) -> bool {
        matches!(self, Field::SshKeyFile | Field::Path | Field::TlsCa | Field::TlsCert | Field::TlsKey)
    }

    /// The section the field is in (buttons: both).
    pub fn section(self) -> Option<Section> {
        if BASIC.contains(&self) || matches!(self, Field::Dsn | Field::Path) {
            Some(Section::Basic)
        } else if SSH.contains(&self) {
            Some(Section::Ssh)
        } else if ADVANCED.contains(&self) {
            Some(Section::Advanced)
        } else {
            None
        }
    }

    /// A picker field: `Enter` opens its list.
    pub fn is_picker(self) -> bool {
        matches!(self, Field::Color | Field::Icon | Field::Folder)
    }

    /// A field with a few fixed values (the driver, the SSL mode, the password's storage, the
    /// bastion login and its secret's storage): `Enter` lists them, `←`/`→` step through them.
    pub fn is_choice(self) -> bool {
        matches!(
            self,
            Field::Driver | Field::SslMode | Field::Source | Field::SshAuth | Field::SshSource | Field::SessionDbms
        )
    }

    /// `Enter` (or a click on its value) opens a list to pick from: the pickers, the fields
    /// with a few fixed values, the SSH tunnel and the environment.
    pub fn has_list(self) -> bool {
        self.is_picker()
            || self.is_choice()
            || matches!(
                self,
                Field::SshEnabled
                    | Field::Environment
                    | Field::SessionPreset
                    | Field::EnvSessionPg
                    | Field::EnvSessionMy
            )
    }
}

/// What the SSH section's picker of a profile form has picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshChoice {
    /// No tunnel: the database directly.
    Off,
    /// The tunnel preset of this name.
    Preset(String),
    /// A tunnel of this profile only (`[connections.ssh]`).
    Inline,
}

/// What the environment picker of a profile form has picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvChoice {
    /// None: the default rules.
    Default,
    /// The environment of this name (also one no environment has: the profile's own name).
    Named(String),
    /// The preset of this name ([`policy::presets`]), written with the profile when it is saved.
    Preset(String),
}

/// What a session preset list picks: for a profile, its environment's preset, none, or a
/// preset; for an environment, none or a preset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionChoice {
    /// The profile's environment's preset for its database (no `session` key).
    Environment,
    /// None (a profile's `session = "none"`; an environment that maps none).
    Off,
    /// The preset of this name (also one no preset has: the name the form had).
    Named(String),
}

impl SessionChoice {
    /// A profile's `session` of this choice.
    pub fn profile_ref(&self) -> SessionRef {
        match self {
            SessionChoice::Environment => SessionRef::Inherit,
            SessionChoice::Off => SessionRef::Off,
            SessionChoice::Named(n) => SessionRef::Named(n.clone()),
        }
    }
}

/// What the form edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormKind {
    Profile,
    /// A tunnel preset with this id (a new one for a new preset or a copy); `editing`: one that
    /// exists.
    Tunnel {
        id: TunnelId,
        editing: bool,
    },
    /// An environment with this id (a new one for a new environment or a copy); `editing`: one
    /// that exists.
    Environment {
        id: EnvironmentId,
        editing: bool,
    },
    /// The default rules (`[policy.default]`): an environment's rules, without a name, a color
    /// or a badge.
    DefaultRules,
    /// A session preset with this id (a new one for a new preset or a copy); `editing`: one
    /// that exists.
    Session {
        id: SessionPresetId,
        editing: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldError {
    Required,
    Port,
    NameTaken,
    /// Not a name a tunnel preset can have (blanks around it, a control character, too long).
    TunnelName,
    /// Not an environment variable name.
    EnvName,
    /// The command cannot be split (an unclosed quote).
    CommandSyntax,
    /// Seconds: a whole number is needed.
    Seconds,
    /// A file path that has no root and does not start with `~/`.
    AbsolutePath,
    /// A database file's path that is not absolute (`~/` is not expanded either).
    FileRelative,
    /// A database file's path written as a `file:` URI name.
    FileUri,
    /// A database file's path longer than SQLite opens.
    FileTooLong,
    /// The profile's TLS mode is not one its driver knows (written by hand).
    UnknownMode,
    /// `verify-ca` without a CA file.
    NeedsCaFile,
    /// A client certificate without its key, or a key without its certificate.
    CertNeedsKey,
    KeyNeedsCert,
    /// `default`: the name of the default rules, never an environment's.
    Reserved,
    /// Not a badge ([`policy::badge_ok`]).
    Badge,
    /// Not a duration (`30s`, `5m`, `1h`, `off`).
    Duration,
    /// Not a duration of at least `policy::TX_IDLE_FLOOR`, nor `off`.
    TxIdle,
    /// Not a size (`512MB`, `2GB`, `off`).
    Size,
    /// Not an `idle_disconnect` (`policy::parse_idle_disconnect`).
    IdleDisconnect,
    /// Not a `lock_wait` (`policy::parse_lock_wait`).
    LockWait,
    /// `none`: what a profile's `session` says for no preset, never a preset's name.
    SessionReserved,
    /// A statement that cannot be a session's start-up setting (the form says which and why).
    SessionSql,
    /// A preset for another database than the profile's.
    SessionDbms,
    /// `mongodb+srv://` host does not have at least 3 dot-separated labels.
    SrvHost,
    /// `mongodb+srv://` cannot be combined with an SSH tunnel.
    SrvSsh,
    /// MongoDB `appName` exceeds the 128-byte UTF-8 protocol limit.
    AppNameTooLong,
}

impl FieldError {
    pub fn label(self) -> Label {
        match self {
            FieldError::Required => Label::ValidateRequired,
            FieldError::Port => Label::ValidatePort,
            FieldError::NameTaken => Label::ValidateNameTaken,
            FieldError::TunnelName => Label::ValidateTunnelName,
            FieldError::EnvName => Label::ValidateEnvName,
            FieldError::CommandSyntax => Label::ValidateCommandSyntax,
            FieldError::Seconds => Label::ValidateSeconds,
            FieldError::AbsolutePath => Label::ValidateServerKeyPath,
            FieldError::FileRelative => Label::ValidateFileRelative,
            FieldError::FileUri => Label::ValidateFileUri,
            FieldError::FileTooLong => Label::ValidateFileTooLong,
            FieldError::UnknownMode => Label::ValidateTlsMode,
            FieldError::NeedsCaFile => Label::ValidateTlsNeedsCa,
            FieldError::CertNeedsKey => Label::ValidateTlsCertNeedsKey,
            FieldError::KeyNeedsCert => Label::ValidateTlsKeyNeedsCert,
            FieldError::Reserved => Label::ValidateEnvironmentReserved,
            FieldError::Badge => Label::ValidateBadge,
            FieldError::Duration => Label::ValidateDuration,
            FieldError::TxIdle => Label::ValidateTxIdle,
            FieldError::Size => Label::ValidateSize,
            FieldError::IdleDisconnect => Label::ValidateIdleDisconnect,
            FieldError::LockWait => Label::ValidateLockWait,
            FieldError::SessionReserved => Label::ValidateSessionReserved,
            FieldError::SessionSql => Label::ValidateSessionSql,
            FieldError::SessionDbms => Label::ValidateSessionDbms,
            FieldError::SrvHost => Label::ValidateSrvHost,
            FieldError::SrvSsh => Label::ValidateSrvSsh,
            FieldError::AppNameTooLong => Label::ValidateAppNameTooLong,
        }
    }
}

/// Why the DSN field could not be applied to the fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DsnProblem {
    Parse(DsnError),
    Param(String),
    /// A parameter in a `mysql://` URL, which takes none.
    MySqlParam(String),
    SslMode(String),
}

impl DsnProblem {
    pub fn message(&self) -> Msg {
        match self {
            DsnProblem::Parse(e) => match e {
                DsnError::Scheme => Label::DsnErrScheme.into(),
                DsnError::Port(p) => Msg::DsnErrPort { value: p.clone() },
                DsnError::Encoding => Label::DsnErrEncoding.into(),
                DsnError::Host(h) => Msg::DsnErrHost { value: h.clone() },
            },
            DsnProblem::Param(p) => Msg::DsnErrParam { name: p.clone() },
            DsnProblem::MySqlParam(p) => Msg::DsnErrParamMysql { name: p.clone() },
            DsnProblem::SslMode(v) => Msg::DsnErrSslmode { value: v.clone() },
        }
    }
}

/// What a click on the form hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormHit {
    /// A section's tab.
    Section(Section),
    /// A field's line: the focus goes there.
    Field(Field),
    /// A text field's input: the focus, and the cursor under the pointer.
    Input(Field),
    /// One of the values a field shows side by side (driver, storage, SSH login), by index.
    Choice(Field, usize),
    /// The `‹` or `›` of a `‹ value ›` selector: the previous or the next value.
    Prev(Field),
    Next(Field),
    /// A selector's value: the next one, or the list of a picker.
    Value(Field),
    /// Test, Save or Cancel.
    Button(Field),
    /// A file field's `[…]`: the file picker for that field.
    Browse(Field),
    /// "Save as tunnel preset".
    SaveAsPreset,
    /// A statement's row of a Startup SQL list: the focus, and the cursor under the pointer.
    Statement(usize),
    /// A statement's `×`: the row goes.
    RemoveStatement(usize),
    /// "+ Add statement": an empty row at the end.
    AddStatement,
}

impl FormHit {
    /// A button: drawn highlighted under the pointer.
    pub fn is_button(self) -> bool {
        matches!(
            self,
            FormHit::Button(_)
                | FormHit::Browse(_)
                | FormHit::SaveAsPreset
                | FormHit::RemoveStatement(_)
                | FormHit::AddStatement
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormOutcome {
    None,
    Save,
    Test,
    Cancel,
    /// Open the list of a field (color, icon, folder, a field with a few fixed values, the SSH
    /// tunnel, the environment).
    Choose(Field),
}

/// MongoDB URI parts that the single-host form fields do not represent directly:
/// `mongodb+srv://`, additional seedlist hosts beyond the first, and query parameters
/// (`authSource`, `replicaSet`, `directConnection`, `loadBalanced`, `tls`, `ssl`, etc.).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MongoUriExtras {
    srv: bool,
    extra_hosts: Vec<mongo_uri::MongoHost>,
    params: Vec<(String, String)>,
}

impl MongoUriExtras {
    fn is_empty(&self) -> bool {
        !self.srv && self.extra_hosts.is_empty() && self.params.is_empty()
    }
}

pub struct ProfileForm {
    /// A profile, or a tunnel preset.
    pub kind: FormKind,
    /// Index in the profile list being edited; `None` for a new or duplicated profile.
    pub editing: Option<usize>,
    /// Name before editing (the form's title).
    pub original_name: Option<String>,
    /// The profile the form started from: its id, driver, display attributes (folder, color,
    /// icon) and file origin, which the form keeps as they are.
    base: ConnectionConfig,
    pub name: TextInput,
    pub host: TextInput,
    pub port: TextInput,
    pub user: TextInput,
    pub password: TextInput,
    pub database: TextInput,
    /// MongoDB `appName` (`?appName=...`), `authSource` (`?authSource=...`), and `replicaSet`
    /// (`?replicaSet=...`) inputs kept in two-way sync with [`Self::mongo_uri`].
    pub mongo_app_name: TextInput,
    pub mongo_auth_source: TextInput,
    pub mongo_replica_set: TextInput,
    pub dsn: TextInput,
    /// MongoDB URI extras (`mongodb+srv://`, additional hosts, query parameters) preserved
    /// across field edits and saved in `ConnectionConfig::dsn`.
    mongo_uri: MongoUriExtras,
    /// The database file of a file engine (SQLite).
    pub path: TextInput,
    /// The TLS mode, an index into [`TlsMode::ALL`].
    pub sslmode: usize,
    /// The profile's mode as written when its driver does not know it: shown as an error until
    /// a mode is picked (saving would replace it).
    pub unknown_sslmode: Option<String>,
    /// A mode was picked in the form (or its URL). Until then a profile that had none shows the
    /// mode it connects with, which follows the driver and the server key file, and keeps none.
    sslmode_picked: bool,
    /// The TLS files (empty: none): the CA file, the client certificate and its key.
    pub tls_ca: TextInput,
    pub tls_cert: TextInput,
    pub tls_key: TextInput,
    /// Keep prepared statements on the server between transactions (off behind a pooler in
    /// transaction mode without prepared statement support).
    pub statement_cache: bool,
    /// MySQL: the server's public key file (empty: none).
    pub server_key: TextInput,
    /// MySQL: a direct login to another machine may ask the server for its public key.
    pub key_retrieval: bool,
    /// Index into [`DRIVERS`].
    pub driver: usize,
    /// Which [`DRIVERS`] can be picked (the app has a driver for them).
    pub drivers_enabled: [bool; DRIVERS.len()],
    pub section: Section,
    /// The environment picked (its name); `None`: the default rules.
    pub environment: Option<String>,
    /// The environments the picker offers.
    pub environments: Vec<Environment>,
    /// A preset picked while there was no environment: written with the profile when it is
    /// saved (when it is still the one picked).
    pub env_preset: Option<Environment>,
    /// The environment form: the badge, read-only, which statements ask, paging, the idle
    /// timeout (empty: the default) and the spill limit (empty: the config's).
    pub env_badge: TextInput,
    pub env_read_only: bool,
    pub env_confirm: Confirm,
    pub env_commit: CommitRule,
    pub env_tx_warning: TextInput,
    pub env_tx_rollback: TextInput,
    pub env_paging: PagingMode,
    pub env_idle: TextInput,
    pub env_spill: TextInput,
    /// `idle_disconnect` and `lock_wait` (empty: the config's).
    pub env_idle_disconnect: TextInput,
    pub env_lock_wait: TextInput,
    /// The session preset of each database the environment's profiles start with.
    pub env_session: policy::SessionMap,
    /// `read_only_functions` and `read_only_extensions`: set in the config file only, kept as
    /// they are when the form is saved.
    pub env_read_only_calls: (Vec<policy::AllowedFunction>, Vec<String>),
    /// The Startup SQL form: the preset's database and its statements, one per row; a profile
    /// form's own startup SQL is `session_sql` too.
    pub session_dbms: Dbms,
    pub session_sql: StatementList,
    /// The profile's session preset (its `session`).
    pub session_ref: SessionRef,
    /// The saved session presets the pickers offer.
    pub session_presets: Vec<SessionPreset>,
    /// Put aside under a new session preset's form: the field of this form whose list made it,
    /// which picks it once it is saved.
    pub session_new_for: Option<Field>,
    /// The color set (`None`: automatic from the name).
    pub color: Option<String>,
    /// The icon set (`None`: the driver's).
    pub icon: Option<String>,
    /// The folder (`None`: the top level).
    pub folder: Option<String>,
    /// Every folder there is, for the folder picker.
    pub folders: Vec<String>,
    /// Where the password comes from (the storage selector).
    pub source: SourceKind,
    /// The command of the `command` source.
    pub command: TextInput,
    /// The variable name of the `env` source.
    pub env: TextInput,
    /// The keychain works; otherwise the selector skips it and says why.
    pub keychain_ok: bool,
    /// The stored password could not be read when the form opened (e.g. an insecure secrets
    /// file): an empty password field then keeps the stored one instead of removing it.
    pub password_unread: bool,
    /// The keychain is being read for this profile's password: the field is
    /// filled when it answers.
    pub reading: Option<datarig_core::profile::ProfileId>,
    /// A keychain write of the save is running: the form waits for it (at most the keychain's
    /// time limit).
    pub saving: bool,
    /// The SSH tunnel. `ssh_enabled`: the profile's own (the bastion fields below);
    /// `ssh_had`: the profile (or preset) has saved settings of its own (kept when turned off
    /// or when a preset is picked); a profile that never had any gets none until they are
    /// turned on.
    pub ssh_enabled: bool,
    ssh_had: bool,
    /// The tunnel preset picked (its name); `None`: none. Never together with `ssh_enabled`.
    pub ssh_preset: Option<String>,
    /// The saved presets the picker offers.
    pub presets: Vec<TunnelPreset>,
    /// "Save as tunnel preset": a new preset of this name made of the bastion fields when the
    /// form is saved (the profile then names it, and its own settings move into it).
    pub new_preset: Option<String>,
    /// The profile named a preset and had its own tunnel on (an error of the profile): the form
    /// shows the preset picked, its own tunnel off, and says so; saving keeps what is picked.
    pub ssh_both: bool,
    pub ssh_host: TextInput,
    pub ssh_port: TextInput,
    pub ssh_user: TextInput,
    pub ssh_auth: SshAuth,
    pub ssh_key: TextInput,
    pub ssh_source: SourceKind,
    /// A passphrase or password typed here (empty: keep what is stored).
    pub ssh_secret: TextInput,
    pub ssh_command: TextInput,
    pub ssh_env: TextInput,
    pub ssh_keepalive: TextInput,
    pub ssh_timeout: TextInput,
    /// What the key file picker said about the file it picked: others may read
    /// it, a PuTTY key, no file there. Editing the field clears it.
    pub ssh_key_note: Option<Msg>,
    /// The check of the key file picked, on the disk worker: its read's number and the field's
    /// text it is for (its answer is dropped once the field says something else).
    pub ssh_key_wait: Option<(u64, String)>,
    /// What was drawn where (mouse), kept by the renderer; a later entry lies on an earlier one.
    pub hits: Vec<(ratatui::layout::Rect, FormHit)>,
    /// The button under the pointer (drawn highlighted; the focus does not move to it).
    pub hover: Option<FormHit>,
    /// The button a press armed (it acts on the release).
    pub press: super::overlay::Press<FormHit>,
    pub focus: Field,
    pub dsn_problem: Option<DsnProblem>,
    /// Save was attempted: "required" errors are shown from now on.
    pub attempted: bool,
    /// A tunnel form opened from a profile form's SSH tunnel list: that profile form, as it
    /// was, to come back when this one closes.
    pub back_to: Option<Box<ProfileForm>>,
    /// Put aside under a tunnel form: the test it showed (stopped if it still ran), shown again
    /// when it comes back.
    pub parked_test: Option<super::ConnTest>,
    /// The values as they were when the form opened ([`Self::mark_opened`]): `Esc` asks before
    /// it throws away changes made since.
    opened: Option<Box<FormValues>>,
}

/// What the user can change in a form, as it is now ([`ProfileForm::edited`]): every value it
/// saves, picked or typed (a field added to the form belongs here too).
#[derive(Clone, PartialEq, Eq)]
struct FormValues {
    texts: Vec<String>,
    mongo_uri: MongoUriExtras,
    sslmode: usize,
    unknown_sslmode: Option<String>,
    sslmode_picked: bool,
    statement_cache: bool,
    key_retrieval: bool,
    driver: usize,
    environment: Option<String>,
    env_preset: Option<Environment>,
    env_read_only: bool,
    env_confirm: Confirm,
    env_commit: CommitRule,
    env_paging: PagingMode,
    env_session: policy::SessionMap,
    session_dbms: Dbms,
    statements: Vec<String>,
    session_ref: SessionRef,
    color: Option<String>,
    icon: Option<String>,
    folder: Option<String>,
    source: SourceKind,
    ssh_enabled: bool,
    ssh_preset: Option<String>,
    new_preset: Option<String>,
    ssh_auth: SshAuth,
    ssh_source: SourceKind,
}

impl ProfileForm {
    pub fn new_profile() -> Self {
        let sslmode = TlsMode::Prefer.name(engine::expected(DRIVERS[0].0).form_scheme()).into();
        let c = ConnectionConfig { host: "localhost".into(), sslmode, ..ConnectionConfig::default() };
        Self::from_profile(&c, String::new(), None)
    }

    /// The id of the profile the form edits (a new one for a new profile or a copy).
    pub fn profile_id(&self) -> datarig_core::profile::ProfileId {
        self.base.id
    }

    /// The values the user can change, as they are now.
    fn values(&self) -> FormValues {
        let texts = [
            &self.name,
            &self.host,
            &self.port,
            &self.user,
            &self.password,
            &self.database,
            &self.mongo_app_name,
            &self.mongo_auth_source,
            &self.mongo_replica_set,
            &self.dsn,
            &self.path,
            &self.tls_ca,
            &self.tls_cert,
            &self.tls_key,
            &self.server_key,
            &self.env_badge,
            &self.env_tx_warning,
            &self.env_tx_rollback,
            &self.env_idle,
            &self.env_spill,
            &self.env_idle_disconnect,
            &self.env_lock_wait,
            &self.command,
            &self.env,
            &self.ssh_host,
            &self.ssh_port,
            &self.ssh_user,
            &self.ssh_key,
            &self.ssh_secret,
            &self.ssh_command,
            &self.ssh_env,
            &self.ssh_keepalive,
            &self.ssh_timeout,
        ];
        FormValues {
            texts: texts.iter().map(|t| t.text().to_string()).collect(),
            mongo_uri: self.mongo_uri.clone(),
            sslmode: self.sslmode,
            unknown_sslmode: self.unknown_sslmode.clone(),
            sslmode_picked: self.sslmode_picked,
            statement_cache: self.statement_cache,
            key_retrieval: self.key_retrieval,
            driver: self.driver,
            environment: self.environment.clone(),
            env_preset: self.env_preset.clone(),
            env_read_only: self.env_read_only,
            env_confirm: self.env_confirm,
            env_commit: self.env_commit,
            env_paging: self.env_paging,
            env_session: self.env_session.clone(),
            session_dbms: self.session_dbms,
            statements: self.session_sql.statements(),
            session_ref: self.session_ref.clone(),
            color: self.color.clone(),
            icon: self.icon.clone(),
            folder: self.folder.clone(),
            source: self.source,
            ssh_enabled: self.ssh_enabled,
            ssh_preset: self.ssh_preset.clone(),
            new_preset: self.new_preset.clone(),
            ssh_auth: self.ssh_auth,
            ssh_source: self.ssh_source,
        }
    }

    /// The form is shown: what it holds now is what `Esc` compares with (once; a form that
    /// comes back from under another keeps what it opened with).
    pub fn mark_opened(&mut self) {
        if self.opened.is_none() {
            self.opened = Some(Box::new(self.values()));
        }
    }

    /// Something was changed since the form opened (changed back: nothing was).
    pub fn edited(&self) -> bool {
        self.opened.as_deref().is_some_and(|o| *o != self.values())
    }

    /// A change the app makes by itself (the keychain's password filled in, a storage that
    /// stopped working): a form nobody edited stays unedited.
    pub fn settle<R>(&mut self, change: impl FnOnce(&mut Self) -> R) -> R {
        let edited = self.edited();
        let r = change(self);
        if !edited && self.opened.is_some() {
            self.opened = Some(Box::new(self.values()));
        }
        r
    }

    /// A new profile whose storage selector starts on `source`; `keychain_ok` says whether
    /// the keychain can be picked.
    pub fn new_with_source(source: SourceKind, keychain_ok: bool) -> Self {
        let mut f = Self::new_profile();
        f.source = source;
        f.keychain_ok = keychain_ok;
        f.default_ssh_source(source);
        f
    }

    /// Start the bastion secret's storage selector on `source` (where a new profile's password
    /// goes) when no saved tunnel setting fills it.
    pub fn default_ssh_source(&mut self, source: SourceKind) {
        if !self.ssh_had {
            self.ssh_source = source;
        }
    }

    /// The keychain is known to work (`ok`) or not. When it stops working, a storage selector
    /// on it moves to `default` (where a new profile's password goes) unless a saved setting
    /// put it there. What moves: the password of a new profile or a copy; the bastion secret
    /// of a new preset or a copy, or one with no saved tunnel setting. Nothing moves back when
    /// it works again.
    pub fn follow_keychain(&mut self, ok: bool, default: SourceKind) {
        if std::mem::replace(&mut self.keychain_ok, ok) == ok || ok {
            return;
        }
        self.settle(|f| f.keychain_stopped(default));
    }

    /// The keychain stopped working: see [`Self::follow_keychain`].
    fn keychain_stopped(&mut self, default: SourceKind) {
        let unsaved = match self.kind {
            FormKind::Profile => self.editing.is_none(),
            FormKind::Tunnel { editing, .. }
            | FormKind::Environment { editing, .. }
            | FormKind::Session { editing, .. } => !editing,
            FormKind::DefaultRules => false,
        };
        if unsaved && self.source == SourceKind::Keychain {
            self.source = default;
        }
        if self.ssh_source == SourceKind::Keychain && (unsaved || !self.ssh_had) {
            self.ssh_source = default;
        }
    }

    /// A form for `c` (`editing`: its index in the list; `None` for a new profile or a copy,
    /// which must come with its own id).
    pub fn from_profile(c: &ConnectionConfig, password: String, editing: Option<usize>) -> Self {
        let mut base = c.clone();
        base.password.clear();
        if editing.is_none() {
            base.origin = None;
        }
        let mut f = Self {
            kind: FormKind::Profile,
            editing,
            original_name: editing.map(|_| c.name.clone()),
            base,
            name: TextInput::new(&c.name),
            host: TextInput::new(&c.host),
            port: TextInput::new(&c.port.to_string()),
            user: TextInput::new(&c.user),
            password: TextInput::new(&password),
            database: TextInput::new(&c.database),
            mongo_app_name: TextInput::default(),
            mongo_auth_source: TextInput::default(),
            mongo_replica_set: TextInput::default(),
            dsn: TextInput::new(""),
            mongo_uri: MongoUriExtras::default(),
            path: TextInput::new(c.path.as_deref().unwrap_or("")),
            sslmode: form_mode(c).0,
            unknown_sslmode: form_mode(c).1,
            sslmode_picked: false,
            tls_ca: TextInput::new(c.sslrootcert.as_deref().unwrap_or("")),
            tls_cert: TextInput::new(c.sslcert.as_deref().unwrap_or("")),
            tls_key: TextInput::new(c.sslkey.as_deref().unwrap_or("")),
            statement_cache: c.statement_cache,
            server_key: TextInput::new(c.server_public_key_file.as_deref().unwrap_or("")),
            key_retrieval: c.allow_public_key_retrieval,
            driver: driver_index(&c.driver),
            drivers_enabled: std::array::from_fn(|i| i == 0),
            section: Section::Basic,
            environment: c.policy.clone(),
            environments: Vec::new(),
            env_preset: None,
            env_badge: TextInput::default(),
            env_read_only: false,
            env_confirm: Confirm::Destructive,
            env_commit: CommitRule::Auto,
            env_tx_warning: TextInput::new(&policy::format_timeout(Some(policy::TX_IDLE_WARNING))),
            env_tx_rollback: TextInput::new(&policy::format_timeout(Some(policy::TX_IDLE_ROLLBACK))),
            env_paging: PagingMode::NoHold,
            env_idle: TextInput::new(&policy::format_timeout(policy::PAGING_IDLE_TIMEOUT.into())),
            env_spill: TextInput::default(),
            env_idle_disconnect: TextInput::default(),
            env_lock_wait: TextInput::default(),
            env_session: policy::SessionMap::default(),
            env_read_only_calls: Default::default(),
            session_dbms: Dbms::Postgres,
            session_sql: StatementList::new(c.dbms(), &c.session_sql),
            session_ref: c.session.clone(),
            session_presets: Vec::new(),
            session_new_for: None,
            color: c.color.clone(),
            icon: c.icon.clone(),
            folder: c.folder.clone(),
            folders: Vec::new(),
            source: c.source().kind(),
            command: TextInput::new(c.password_command.as_deref().unwrap_or("")),
            env: TextInput::new(c.password_env.as_deref().unwrap_or("")),
            keychain_ok: true,
            password_unread: false,
            reading: None,
            saving: false,
            ssh_enabled: c.ssh.as_ref().is_some_and(|s| s.enabled),
            ssh_had: c.ssh.is_some(),
            ssh_preset: c.tunnel.clone(),
            presets: Vec::new(),
            new_preset: None,
            ssh_both: false,
            ssh_host: TextInput::new(c.ssh.as_ref().map_or("", |s| s.host.as_str())),
            ssh_port: TextInput::new(&c.ssh.as_ref().map_or(22, |s| s.port).to_string()),
            ssh_user: TextInput::new(c.ssh.as_ref().map_or("", |s| s.user.as_str())),
            ssh_auth: c.ssh.as_ref().map_or(SshAuth::Key, |s| s.auth),
            ssh_key: TextInput::new(c.ssh.as_ref().and_then(|s| s.key_file.as_deref()).unwrap_or("")),
            ssh_source: c.ssh.as_ref().map_or(SourceKind::Keychain, |s| s.source().kind()),
            ssh_secret: TextInput::default(),
            ssh_command: TextInput::new(c.ssh.as_ref().and_then(|s| s.secret_command.as_deref()).unwrap_or("")),
            ssh_env: TextInput::new(c.ssh.as_ref().and_then(|s| s.secret_env.as_deref()).unwrap_or("")),
            ssh_keepalive: TextInput::new(
                &c.ssh.as_ref().and_then(|s| s.keepalive).map(|k| k.to_string()).unwrap_or_default(),
            ),
            ssh_timeout: TextInput::new(
                &c.ssh.as_ref().and_then(|s| s.timeout).map(|k| k.to_string()).unwrap_or_default(),
            ),
            ssh_key_note: None,
            ssh_key_wait: None,
            hits: Vec::new(),
            hover: None,
            press: Default::default(),
            focus: Field::Name,
            dsn_problem: None,
            attempted: false,
            back_to: None,
            parked_test: None,
            opened: None,
        };
        if c.tunnel.is_some() && f.ssh_enabled {
            f.ssh_enabled = false;
            f.ssh_both = true;
        }
        match &c.dsn {
            // A DSN that could not be converted at load time: show it and its problem.
            Some(raw) => {
                f.dsn.set(raw);
                f.sync_fields();
            }
            None => f.sync_dsn(),
        }
        f
    }

    /// A form for tunnel preset `p` (`None`: a new one; `copy`: a new one with `p`'s settings
    /// and `name`).
    pub fn for_tunnel(p: Option<&TunnelPreset>, copy: Option<String>) -> Self {
        let settings =
            p.map(|p| p.settings.clone()).unwrap_or_else(|| SshSettings { enabled: true, ..SshSettings::default() });
        let name = copy.clone().or_else(|| p.map(|p| p.name.clone())).unwrap_or_default();
        let c = ConnectionConfig {
            name,
            ssh: Some(SshSettings { enabled: true, ..settings }),
            ..ConnectionConfig::default()
        };
        let editing = p.is_some() && copy.is_none();
        let mut f = Self::from_profile(&c, String::new(), None);
        // A new preset has no saved settings (a copy has its original's).
        f.ssh_had = p.is_some();
        f.kind = FormKind::Tunnel { id: p.filter(|_| editing).map_or_else(TunnelId::new, |p| p.id), editing };
        f.original_name = p.filter(|_| editing).map(|p| p.name.clone());
        f.section = Section::Ssh;
        f.focus = Field::Name;
        f
    }

    /// A form for environment `e` (`None`: a new one; `copy`: a new one with `e`'s settings and
    /// `name`).
    pub fn for_environment(e: Option<&Environment>, copy: Option<String>) -> Self {
        let name = copy.clone().or_else(|| e.map(|e| e.name.clone())).unwrap_or_default();
        let c = ConnectionConfig { name, ..ConnectionConfig::default() };
        let editing = e.is_some() && copy.is_none();
        let mut f = Self::from_profile(&c, String::new(), None);
        f.kind = FormKind::Environment { id: e.filter(|_| editing).map_or_else(EnvironmentId::new, |e| e.id), editing };
        f.original_name = e.filter(|_| editing).map(|e| e.name.clone());
        let rules = e.map(|e| e.policy.clone()).unwrap_or_default();
        f.color = e.and_then(|e| e.color.clone());
        f.env_badge = TextInput::new(e.and_then(|e| e.badge.as_deref()).unwrap_or(""));
        f.env_read_only = rules.read_only;
        f.env_confirm = rules.confirm;
        f.set_commit_rules(&rules);
        f.env_paging = rules.paging;
        f.env_idle = TextInput::new(&policy::format_timeout(rules.paging_idle_timeout));
        f.env_spill = TextInput::new(&rules.spill_limit.map(policy::format_size).unwrap_or_default());
        f.set_session_limits(&rules);
        f.env_session = rules.session.clone();
        f.env_read_only_calls = (rules.read_only_functions.clone(), rules.read_only_extensions.clone());
        f.section = Section::Advanced;
        f.focus = Field::Name;
        f
    }

    /// A form for session preset `p` (`None`: a new one; `copy`: a new one with `p`'s settings
    /// and `name`).
    pub fn for_session(p: Option<&SessionPreset>, copy: Option<String>) -> Self {
        let name = copy.clone().or_else(|| p.map(|p| p.name.clone())).unwrap_or_default();
        let c = ConnectionConfig { name, ..ConnectionConfig::default() };
        let editing = p.is_some() && copy.is_none();
        let mut f = Self::from_profile(&c, String::new(), None);
        f.kind = FormKind::Session { id: p.filter(|_| editing).map_or_else(SessionPresetId::new, |p| p.id), editing };
        f.original_name = p.filter(|_| editing).map(|p| p.name.clone());
        f.session_dbms = p.map_or(Dbms::Postgres, |p| p.dbms);
        f.session_sql = StatementList::new(Some(f.session_dbms), p.map_or(&[][..], |p| &p.sql));
        f.section = Section::Advanced;
        f.focus = Field::Name;
        f
    }

    /// The form edits a session preset.
    pub fn is_session(&self) -> bool {
        matches!(self.kind, FormKind::Session { .. })
    }

    /// The statements of the session preset form, one per item.
    pub fn session_statements(&self) -> Vec<String> {
        self.session_sql.statements()
    }

    /// The preset the session preset form describes.
    pub fn to_session_preset(&self) -> Option<SessionPreset> {
        let FormKind::Session { id, .. } = self.kind else { return None };
        Some(SessionPreset {
            id,
            name: self.name.text().to_string(),
            dbms: self.session_dbms,
            sql: self.session_statements(),
            origin: self.original_name.clone(),
        })
    }

    /// A form for the default rules `p`.
    pub fn for_default_rules(p: &Policy) -> Self {
        let mut f = Self::for_environment(None, None);
        f.kind = FormKind::DefaultRules;
        f.env_read_only = p.read_only;
        f.env_confirm = p.confirm;
        f.set_commit_rules(p);
        f.env_paging = p.paging;
        f.env_idle = TextInput::new(&policy::format_timeout(p.paging_idle_timeout));
        f.env_spill = TextInput::new(&p.spill_limit.map(policy::format_size).unwrap_or_default());
        f.set_session_limits(p);
        f.env_session = p.session.clone();
        f.env_read_only_calls = (p.read_only_functions.clone(), p.read_only_extensions.clone());
        f.focus = Field::EnvReadOnly;
        f
    }

    /// The commit rule and the idle times of `p` into the form.
    fn set_commit_rules(&mut self, p: &Policy) {
        self.env_commit = p.commit;
        self.env_tx_warning = TextInput::new(&policy::format_timeout(p.tx_idle_warning));
        self.env_tx_rollback = TextInput::new(&policy::format_timeout(p.tx_idle_rollback));
    }

    /// The idle disconnect and the lock wait limit of `p` into the form (empty: the config's).
    fn set_session_limits(&mut self, p: &Policy) {
        let shown = |v: Option<Option<std::time::Duration>>| v.map(policy::format_timeout).unwrap_or_default();
        self.env_idle_disconnect = TextInput::new(&shown(p.idle_disconnect));
        self.env_lock_wait = TextInput::new(&shown(p.lock_wait));
    }

    /// The idle disconnect and the lock wait limit typed in the environment form (`None`: not
    /// valid; `Some(None)`: empty, the config's).
    #[allow(clippy::type_complexity)]
    fn session_limits(
        &self,
    ) -> (Option<Option<Option<std::time::Duration>>>, Option<Option<Option<std::time::Duration>>>) {
        let read = |input: &TextInput, parse: fn(&str) -> Result<Option<std::time::Duration>, String>| match input
            .text()
            .trim()
        {
            "" => Some(None),
            t => parse(t).ok().map(Some),
        };
        (
            read(&self.env_idle_disconnect, policy::parse_idle_disconnect_text),
            read(&self.env_lock_wait, policy::parse_lock_wait_text),
        )
    }

    /// The form edits an environment's rules (an environment, or the default rules).
    pub fn is_environment(&self) -> bool {
        matches!(self.kind, FormKind::Environment { .. } | FormKind::DefaultRules)
    }

    /// The form edits the default rules.
    pub fn is_default_rules(&self) -> bool {
        self.kind == FormKind::DefaultRules
    }

    /// The rules the form describes (`None`: a value that is not valid).
    pub fn to_rules(&self) -> Option<Policy> {
        let (Some(idle), Some(spill)) = self.env_values() else { return None };
        let (Some(tx_idle_warning), Some(tx_idle_rollback)) = self.tx_idle_values() else { return None };
        let (Some(idle_disconnect), Some(lock_wait)) = self.session_limits() else { return None };
        Some(Policy {
            paging: self.env_paging,
            paging_idle_timeout: idle,
            spill_limit: spill,
            read_only: self.env_read_only,
            confirm: self.env_confirm,
            commit: self.env_commit,
            tx_idle_warning,
            tx_idle_rollback,
            idle_disconnect,
            lock_wait,
            session: self.env_session.clone(),
            read_only_functions: self.env_read_only_calls.0.clone(),
            read_only_extensions: self.env_read_only_calls.1.clone(),
        })
    }

    /// The idle warning and the idle rollback typed in the environment form (`None`: not valid;
    /// empty: the default).
    fn tx_idle_values(&self) -> (Option<Option<std::time::Duration>>, Option<Option<std::time::Duration>>) {
        let read = |input: &TextInput, default| match input.text().trim() {
            "" => Some(Some(default)),
            t => policy::parse_tx_idle_text(t).ok(),
        };
        (read(&self.env_tx_warning, policy::TX_IDLE_WARNING), read(&self.env_tx_rollback, policy::TX_IDLE_ROLLBACK))
    }

    /// The idle timeout and the spill limit typed in the environment form (`None`: not valid).
    fn env_values(&self) -> (Option<Option<std::time::Duration>>, Option<Option<policy::SpillLimit>>) {
        let idle = match self.env_idle.text().trim() {
            "" => Some(Some(policy::PAGING_IDLE_TIMEOUT)),
            t => policy::parse_timeout_text(t).ok(),
        };
        let spill = match self.env_spill.text().trim() {
            "" => Some(None),
            t => policy::parse_size_text(t).ok().map(Some),
        };
        (idle, spill)
    }

    /// The environment the environment form describes (`None`: another form, or a value that
    /// is not valid).
    pub fn to_environment(&self) -> Option<Environment> {
        let FormKind::Environment { id, .. } = self.kind else { return None };
        let policy = self.to_rules()?;
        let badge = self.env_badge.text().trim();
        Some(Environment {
            id,
            name: self.name.text().to_string(),
            policy,
            color: self.color.clone(),
            badge: (!badge.is_empty()).then(|| badge.to_string()),
            origin: self.original_name.clone(),
        })
    }

    /// What the environment picker offers before the presets and "New environment…": the
    /// default rules, each environment, and the name the profile has when no environment has
    /// it (kept: the profile shows it as missing).
    pub fn env_choices(&self) -> Vec<EnvChoice> {
        let mut out = vec![EnvChoice::Default];
        out.extend(self.environments.iter().map(|e| EnvChoice::Named(e.name.clone())));
        if let Some(n) = self.base.policy.clone().filter(|n| n != policy::DEFAULT)
            && !self.environments.iter().any(|e| e.name == n)
        {
            out.push(EnvChoice::Named(n));
        }
        out
    }

    /// The environment picker's choice.
    pub fn env_choice(&self) -> EnvChoice {
        match self.environment.as_deref() {
            None | Some(policy::DEFAULT) => EnvChoice::Default,
            Some(n) if self.made_environment().is_some() => EnvChoice::Preset(n.to_string()),
            Some(n) => EnvChoice::Named(n.to_string()),
        }
    }

    /// Pick `c` in the environment picker; a preset is written with the profile.
    pub fn set_env_choice(&mut self, c: EnvChoice) {
        match c {
            // The default rules: a profile that said `default` keeps saying it.
            EnvChoice::Default if self.environment.as_deref() == Some(policy::DEFAULT) => {}
            EnvChoice::Default => self.environment = None,
            EnvChoice::Named(n) => self.environment = Some(n),
            EnvChoice::Preset(n) => {
                self.env_preset = policy::presets().into_iter().find(|p| p.name == n);
                self.environment = Some(n);
            }
        }
    }

    /// The environment picked, when it is one there is.
    pub fn picked_environment(&self) -> Option<&Environment> {
        let name = self.environment.as_deref()?;
        self.environments.iter().find(|e| e.name == name).or(self.made_environment())
    }

    /// The preset this form writes when it is saved: the one picked, while no environment of
    /// its name is there.
    pub fn made_environment(&self) -> Option<&Environment> {
        let p = self.env_preset.as_ref()?;
        (self.environment.as_deref() == Some(p.name.as_str()) && !self.environments.iter().any(|e| e.name == p.name))
            .then_some(p)
    }

    /// The preset the profile form waiting under this tunnel form makes when it is saved
    /// ("save as tunnel preset").
    pub fn parked_preset(&self) -> Option<&str> {
        self.back_to.as_ref().and_then(|f| f.new_preset.as_deref())
    }

    /// The form edits a tunnel preset.
    pub fn is_tunnel(&self) -> bool {
        matches!(self.kind, FormKind::Tunnel { .. })
    }

    /// The preset the tunnel form describes (its typed secret aside).
    pub fn to_preset(&self) -> Option<TunnelPreset> {
        let FormKind::Tunnel { id, .. } = self.kind else { return None };
        let name = self.name.text().trim().to_string();
        let origin = self.original_name.clone();
        Some(TunnelPreset { id, name, settings: SshSettings { enabled: true, ..self.ssh_settings() }, origin })
    }

    /// What the SSH section's picker offers, in order: none, each preset (the one the profile
    /// names stays there even when no preset has that name, and a preset this form makes is
    /// there too), then the profile's own tunnel.
    pub fn ssh_choices(&self) -> Vec<SshChoice> {
        let mut names: Vec<String> = self.presets.iter().map(|p| p.name.clone()).collect();
        for extra in [self.base.tunnel.clone(), self.new_preset.clone()].into_iter().flatten() {
            if !names.contains(&extra) {
                names.push(extra);
            }
        }
        let mut out = vec![SshChoice::Off];
        out.extend(names.into_iter().map(SshChoice::Preset));
        out.push(SshChoice::Inline);
        out
    }

    /// The picker's choice.
    pub fn ssh_choice(&self) -> SshChoice {
        match (&self.ssh_preset, self.ssh_enabled) {
            (Some(p), _) => SshChoice::Preset(p.clone()),
            (None, true) => SshChoice::Inline,
            (None, false) => SshChoice::Off,
        }
    }

    pub fn set_ssh_choice(&mut self, c: SshChoice) {
        // Picked here: no longer both.
        self.ssh_both = false;
        match c {
            SshChoice::Off => (self.ssh_preset, self.ssh_enabled) = (None, false),
            SshChoice::Preset(p) => (self.ssh_preset, self.ssh_enabled) = (Some(p), false),
            SshChoice::Inline => (self.ssh_preset, self.ssh_enabled) = (None, true),
        }
    }

    /// The preset picked, when it is a saved one.
    pub fn picked_preset(&self) -> Option<&TunnelPreset> {
        let name = self.ssh_preset.as_deref()?;
        self.presets.iter().find(|p| p.name == name)
    }

    /// The preset picked is the one this form makes ("save as tunnel preset").
    pub fn new_preset_picked(&self) -> bool {
        self.new_preset.is_some() && self.new_preset == self.ssh_preset
    }

    /// "Save as tunnel preset" named `name`: the picker shows the preset the save makes of the
    /// bastion fields.
    pub fn save_as_preset(&mut self, name: &str) {
        self.new_preset = Some(name.to_string());
        self.set_ssh_choice(SshChoice::Preset(name.to_string()));
    }

    /// The file field `form.pick_key_file` (`Ctrl+O`) browses for: the focused field when it is
    /// a file field the form shows, else in the SSH section its key file field wherever the focus
    /// is (as it always was).
    pub fn browse_field(&self) -> Option<Field> {
        if self.focus.browses() && self.fields().contains(&self.focus) {
            return Some(self.focus);
        }
        (self.section == Section::Ssh && self.ssh_fields().contains(&Field::SshKeyFile)).then_some(Field::SshKeyFile)
    }

    /// Put `text`, picked in the file picker, in file field `field`, focused; what follows the
    /// field (the URL) follows it.
    pub fn set_picked(&mut self, field: Field, text: &str) {
        if let Some(input) = self.input_mut(field) {
            input.set(text);
        }
        self.focus_field(field);
        self.after_edit(field);
    }

    /// Put the focus on field `f`, in its section.
    pub fn focus_field(&mut self, f: Field) {
        if let Some(s) = f.section() {
            self.section = s;
        }
        self.focus = f;
        if f == Field::SessionSql {
            self.session_sql.focus_problem();
        }
    }

    /// A new profile from a pasted connection URL: the fields, the password (out of
    /// the DSN) and a name from the database or the host that `taken` does not use.
    pub fn set_dsn(&mut self, text: &str, taken: impl Fn(&str) -> bool) {
        self.dsn.set(text.trim());
        self.sync_fields();
        let base = [self.database.text(), self.host.text()].into_iter().find(|t| !t.trim().is_empty()).unwrap_or("db");
        let base = base.trim().to_string();
        let name = if taken(&base) { copy_name(&base, &taken) } else { base };
        self.name.set(&name);
    }

    fn port_value(&self) -> Option<u16> {
        self.port.text().trim().parse::<u16>().ok().filter(|p| *p > 0)
    }

    /// The URL scheme of the driver picked: what the DSN field is written in.
    pub fn scheme(&self) -> Scheme {
        engine::expected(DRIVERS[self.driver].0).form_scheme()
    }

    /// The engine-only fields of the driver picked: whether the statement cache is shown, and
    /// the server key file and key retrieval.
    pub fn form_fields(&self) -> FormFields {
        engine::expected(DRIVERS[self.driver].0).form_fields()
    }

    /// The driver picked opens a database file (SQLite): the form asks for its path, and has
    /// no server's fields, no password and no SSH section.
    pub fn opens_file(&self) -> bool {
        self.kind == FormKind::Profile && engine::expected(DRIVERS[self.driver].0).opens_file()
    }

    /// The sections of a profile form: a file engine's has no SSH section.
    pub fn sections(&self) -> &'static [Section] {
        match self.opens_file() {
            true => &[Section::Basic, Section::Advanced],
            false => &Section::ALL,
        }
    }

    /// The profile would connect to a server on another machine directly, with TLS off (see
    /// `ConnectionConfig::unencrypted`).
    pub fn unencrypted(&self) -> bool {
        !self.is_tunnel() && self.to_profile().unencrypted()
    }

    /// The TLS mode picked.
    pub fn tls_mode(&self) -> TlsMode {
        TlsMode::ALL[self.sslmode.min(TlsMode::ALL.len() - 1)]
    }

    /// The TLS mode as the profile writes it: none when it had none and the mode it connects
    /// with without one is still picked (the file stays as it was), else the driver's name.
    fn sslmode_text(&self) -> String {
        match self.sslmode_unset() {
            true => String::new(),
            false => self.tls_mode().name(self.scheme()).to_string(),
        }
    }

    /// The profile had no mode (for MySQL: a PostgreSQL value it never read), and none was
    /// picked since.
    fn sslmode_unset(&self) -> bool {
        let raw = self.base.sslmode.trim();
        let legacy = self.base.scheme() == Scheme::MySql
            && matches!(TlsMode::parse(Scheme::Postgres, raw), Some(TlsMode::Disable | TlsMode::Prefer));
        !self.sslmode_picked && self.unknown_sslmode.is_none() && (raw.is_empty() || legacy)
    }

    /// While no mode is set, show the one the profile connects with: it follows the driver and
    /// (MySQL) the server key file.
    fn follow_default_mode(&mut self) {
        if self.sslmode_unset() {
            let scheme = self.scheme();
            let pinned = scheme == Scheme::MySql && !self.server_key.text().trim().is_empty();
            self.sslmode = TlsMode::default_for(scheme, pinned).index();
        }
    }

    /// The TLS input of `file`.
    fn tls_input(&self, file: TlsFile) -> &TextInput {
        match file {
            TlsFile::Ca => &self.tls_ca,
            TlsFile::Cert => &self.tls_cert,
            TlsFile::Key => &self.tls_key,
        }
    }

    /// The text of a TLS file field, trimmed; `None` when blank.
    fn tls_file(&self, file: TlsFile) -> Option<String> {
        Some(self.tls_input(file).text().trim().to_string()).filter(|t| !t.is_empty())
    }

    /// Pick driver `i`: a port still at the old driver's default moves to the new one's, and
    /// the DSN is written in the new driver's scheme.
    fn set_driver(&mut self, i: usize) {
        let before = self.scheme();
        self.driver = i;
        let after = self.scheme();
        if after != Scheme::MongoDb {
            self.mongo_uri = MongoUriExtras::default();
            self.mongo_app_name.set("");
            self.mongo_auth_source.set("");
            self.mongo_replica_set.set("");
        }
        if before != after
            && (self.port_value() == Some(before.default_port()) || self.port.text().trim().is_empty())
        {
            self.port.set(&after.default_port().to_string());
        }
        self.follow_default_mode();
        if after == Scheme::MongoDb && self.tls_mode() == TlsMode::Prefer {
            self.sslmode = TlsMode::default_for(Scheme::MongoDb, false).index();
            self.unknown_sslmode = None;
        }
        self.sync_dsn();
        self.session_sql.set_dbms(self.profile_dbms());
    }

    /// Whether the MongoDB profile uses DNS SRV seedlist discovery (`mongodb+srv://`, Atlas).
    pub fn mongo_srv(&self) -> bool {
        self.mongo_uri.srv
    }

    /// Switch MongoDB connection mode between Standard (`mongodb://`) and Atlas / SRV
    /// (`mongodb+srv://`), keeping port, TLS default, and DSN in sync.
    fn toggle_mongo_srv(&mut self) {
        if !self.form_fields().mongo_uri {
            return;
        }
        self.mongo_uri.srv = !self.mongo_uri.srv;
        if self.mongo_uri.srv {
            self.port.set("");
            self.mongo_uri.extra_hosts.clear();
            // Atlas / SRV defaults TLS to verify-full; clear any explicit tls=false/ssl=false so
            // toggling SRV on never leaves TLS silently disabled.
            self.mongo_uri.params.retain(|(k, v)| {
                !((k.eq_ignore_ascii_case("tls") || k.eq_ignore_ascii_case("ssl"))
                    && v.eq_ignore_ascii_case("false"))
            });
            if self.sslmode_unset() || self.tls_mode() == TlsMode::Disable || self.tls_mode() == TlsMode::Prefer {
                self.sslmode = TlsMode::VerifyFull.index();
                self.unknown_sslmode = None;
            }
        } else {
            if self.port.text().trim().is_empty() {
                self.port.set(&Scheme::MongoDb.default_port().to_string());
            }
            if !self.sslmode_picked {
                self.sslmode = TlsMode::default_for(Scheme::MongoDb, false).index();
                self.unknown_sslmode = None;
            }
        }
        self.sync_dsn();
    }

    /// Update or remove a single MongoDB URI query parameter (case-insensitively), keeping its
    /// existing position when already present.
    fn set_mongo_param(&mut self, key: &str, value: &str) {
        let value = value.trim();
        let first = self.mongo_uri.params.iter().position(|(k, _)| k.eq_ignore_ascii_case(key));
        if value.is_empty() {
            self.mongo_uri.params.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
            return;
        }
        if let Some(idx) = first {
            self.mongo_uri.params[idx].1 = value.to_string();
            let mut i = idx + 1;
            while i < self.mongo_uri.params.len() {
                if self.mongo_uri.params[i].0.eq_ignore_ascii_case(key) {
                    self.mongo_uri.params.remove(i);
                } else {
                    i += 1;
                }
            }
        } else {
            self.mongo_uri.params.push((key.to_string(), value.to_string()));
        }
    }

    /// Format a password-free MongoDB URI from the current form fields and preserved URI extras.
    fn format_mongo_uri(&self) -> String {
        let mut s = String::from(if self.mongo_uri.srv { "mongodb+srv://" } else { "mongodb://" });
        let user = self.user.text();
        if !user.is_empty() {
            s.push_str(&encode_uri_component(user));
            s.push('@');
        }
        let host = self.host.text().trim();
        let write_host = |out: &mut String, h: &str, p: Option<u16>| {
            if h.contains(':') && !(h.starts_with('[') && h.ends_with(']')) {
                out.push('[');
                out.push_str(h);
                out.push(']');
            } else {
                out.push_str(h);
            }
            if let Some(port) = p {
                out.push_str(&format!(":{port}"));
            }
        };
        write_host(&mut s, host, if self.mongo_uri.srv { None } else { self.port_value() });
        if !self.mongo_uri.srv {
            for extra in &self.mongo_uri.extra_hosts {
                s.push(',');
                write_host(&mut s, &extra.host, extra.port);
            }
        }
        let visible_params: Vec<&(String, String)> = self
            .mongo_uri
            .params
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("tlsCertificateKeyFilePassword"))
            .collect();
        let db = self.database.text();
        if !db.is_empty() || !visible_params.is_empty() {
            s.push('/');
            s.push_str(&encode_uri_component(db));
        }
        for (i, (k, v)) in visible_params.iter().enumerate() {
            s.push(if i == 0 { '?' } else { '&' });
            s.push_str(&encode_uri_component(k));
            s.push('=');
            s.push_str(&encode_uri_component(v));
        }
        s
    }

    /// Fields -> DSN (never includes the password).
    fn sync_dsn(&mut self) {
        let scheme = self.scheme();
        if scheme == Scheme::MongoDb {
            let formatted = self.format_mongo_uri();
            self.dsn.set(&formatted);
            self.dsn_problem = None;
            return;
        }
        let d = Dsn {
            scheme,
            user: self.user.text().to_string(),
            password: None,
            host: self.host.text().trim().to_string(),
            port: self.port_value(),
            database: self.database.text().to_string(),
            // A mysql:// or sqlserver:// URL takes no parameters: their TLS settings are fields
            // only.
            params: match scheme {
                Scheme::Postgres => {
                    let mut params = vec![("sslmode".to_string(), self.tls_mode().name(scheme).to_string())];
                    for file in [TlsFile::Ca, TlsFile::Cert, TlsFile::Key] {
                        params.extend(self.tls_file(file).map(|v| (file.key().to_string(), v)));
                    }
                    params
                }
                Scheme::MySql | Scheme::SqlServer | Scheme::MongoDb => Vec::new(),
            },
        };
        self.dsn.set(&dsn::format(&d));
        self.dsn_problem = None;
    }

    /// DSN -> fields. On error the fields are left untouched and the problem is shown.
    fn sync_fields(&mut self) {
        if is_mongo_dsn(self.dsn.text()) {
            self.sync_mongo_fields();
            return;
        }
        let d = match dsn::parse(self.dsn.text()) {
            Ok(d) => d,
            Err(e) => {
                self.dsn_problem = Some(DsnProblem::Parse(e));
                return;
            }
        };
        // The URL's parameters first: one the fields cannot hold leaves everything as it is
        // (the driver too).
        if d.scheme == Scheme::MySql
            && let Some((k, _)) = d.params.first()
        {
            self.dsn_problem = Some(DsnProblem::MySqlParam(k.clone()));
            return;
        }
        let mut sslmode = None;
        let mut files: [Option<&str>; 3] = [None; 3];
        for (k, v) in &d.params {
            match k.as_str() {
                "sslmode" => match SSL_MODES.iter().position(|m| m == v) {
                    Some(i) => sslmode = Some(i),
                    None => {
                        self.dsn_problem = Some(DsnProblem::SslMode(v.clone()));
                        return;
                    }
                },
                "sslrootcert" => files[0] = Some(v),
                "sslcert" => files[1] = Some(v),
                "sslkey" => files[2] = Some(v),
                _ => {
                    self.dsn_problem = Some(DsnProblem::Param(k.clone()));
                    return;
                }
            }
        }
        // A URL of the other database picks its driver, when the app has one.
        if d.scheme != self.scheme() {
            let name = match d.scheme {
                Scheme::Postgres => "postgres",
                Scheme::MySql => "mysql",
                Scheme::SqlServer => "sqlserver",
                Scheme::MongoDb => "mongodb",
            };
            match DRIVERS.iter().position(|x| x.0 == name).filter(|i| self.drivers_enabled[*i]) {
                Some(i) => {
                    self.driver = i;
                    self.session_sql.set_dbms(self.profile_dbms());
                }
                None => {
                    self.dsn_problem = Some(DsnProblem::Parse(DsnError::Scheme));
                    return;
                }
            }
        }
        self.mongo_uri = MongoUriExtras::default();
        self.mongo_app_name.set("");
        self.mongo_auth_source.set("");
        self.mongo_replica_set.set("");
        self.dsn_problem = None;
        self.host.set(&d.host);
        self.port.set(&d.port.unwrap_or(d.scheme.default_port()).to_string());
        self.user.set(&d.user);
        self.database.set(&d.database);
        if let Some(i) = sslmode {
            self.sslmode = i;
            self.unknown_sslmode = None;
            self.sslmode_picked = true;
        }
        // The URL names every TLS file the profile has: one it leaves out is none.
        for (input, value) in [&mut self.tls_ca, &mut self.tls_cert, &mut self.tls_key].into_iter().zip(files) {
            input.set(value.unwrap_or(""));
        }
        if let Some(pw) = &d.password {
            // Move a pasted password into the password field and out of the DSN text.
            self.password.set(pw);
            self.dsn.set(&dsn::format(&Dsn { password: None, ..d }));
        }
    }

    /// MongoDB URI (`mongodb://` or `mongodb+srv://`) -> fields, preserving SRV, multi-host
    /// seedlist, and query parameters (`authSource`, `replicaSet`, `directConnection`,
    /// `loadBalanced`, `tls`, etc.).
    fn sync_mongo_fields(&mut self) {
        let m = match mongo_uri::parse(self.dsn.text()) {
            Ok(m) => m,
            Err(e) => {
                self.dsn_problem = Some(mongo_uri_problem(e));
                return;
            }
        };
        let mut switched_driver = false;
        if self.scheme() != Scheme::MongoDb {
            match DRIVERS.iter().position(|x| x.0 == "mongodb").filter(|i| self.drivers_enabled[*i]) {
                Some(i) => {
                    self.driver = i;
                    self.session_sql.set_dbms(self.profile_dbms());
                    switched_driver = true;
                }
                None => {
                    self.dsn_problem = Some(DsnProblem::Parse(DsnError::Scheme));
                    return;
                }
            }
        }
        self.dsn_problem = None;
        let first = &m.hosts[0];
        self.host.set(&first.host);
        if m.srv {
            self.port.set("");
        } else {
            self.port.set(&first.port.unwrap_or(Scheme::MongoDb.default_port()).to_string());
        }
        self.user.set(&m.user);
        self.database.set(&m.database);
        self.mongo_app_name.set(m.param("appName").unwrap_or(""));
        self.mongo_auth_source.set(m.param("authSource").unwrap_or(""));
        self.mongo_replica_set.set(m.param("replicaSet").unwrap_or(""));
        let had_key_pw = m.params.iter().any(|(k, _)| k.eq_ignore_ascii_case("tlsCertificateKeyFilePassword"));
        self.mongo_uri = MongoUriExtras {
            srv: m.srv,
            extra_hosts: m.hosts[1..].to_vec(),
            params: m
                .params
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("tlsCertificateKeyFilePassword"))
                .cloned()
                .collect(),
        };
        if let Some(ca) = m.param("tlsCAFile").filter(|s| !s.trim().is_empty()) {
            self.tls_ca.set(ca);
        }
        if let Some(ck) = m.param("tlsCertificateKeyFile").filter(|s| !s.trim().is_empty()) {
            self.tls_cert.set(ck);
            self.tls_key.set(ck);
        }
        let has_tls_param = m.param("tls").is_some() || m.param("ssl").is_some();
        let insecure = m.param("tlsInsecure").is_some_and(|v| v.eq_ignore_ascii_case("true"))
            || m.param("tlsAllowInvalidCertificates").is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let allow_invalid_hostnames =
            m.param("tlsAllowInvalidHostnames").is_some_and(|v| v.eq_ignore_ascii_case("true"));
        if has_tls_param || insecure || allow_invalid_hostnames {
            let mode = if !m.effective_tls() {
                TlsMode::Disable
            } else if insecure {
                TlsMode::Require
            } else if allow_invalid_hostnames {
                TlsMode::VerifyCa
            } else {
                TlsMode::VerifyFull
            };
            self.sslmode = mode.index();
            self.unknown_sslmode = None;
            self.sslmode_picked = true;
        } else if m.srv {
            if switched_driver || self.sslmode_unset() || self.tls_mode() == TlsMode::Prefer {
                self.sslmode = TlsMode::VerifyFull.index();
                self.unknown_sslmode = None;
                if switched_driver {
                    self.sslmode_picked = true;
                }
            }
        } else if self.tls_mode() == TlsMode::Prefer {
            self.sslmode = TlsMode::Disable.index();
            self.unknown_sslmode = None;
        }
        if let Some(pw) = &m.password {
            self.password.set(pw);
        }
        if m.password.is_some() || had_key_pw {
            let clean = self.format_mongo_uri();
            self.dsn.set(&clean);
        }
    }

    pub fn input_mut(&mut self, f: Field) -> Option<&mut TextInput> {
        Some(match f {
            Field::EnvBadge => &mut self.env_badge,
            Field::EnvIdle => &mut self.env_idle,
            Field::EnvSpill => &mut self.env_spill,
            Field::EnvIdleDisconnect => &mut self.env_idle_disconnect,
            Field::EnvLockWait => &mut self.env_lock_wait,
            Field::SessionSql => self.session_sql.current_mut(),
            Field::EnvTxWarning => &mut self.env_tx_warning,
            Field::EnvTxRollback => &mut self.env_tx_rollback,
            Field::Name => &mut self.name,
            Field::Host => &mut self.host,
            Field::Port => &mut self.port,
            Field::User => &mut self.user,
            Field::Password => &mut self.password,
            Field::Command => &mut self.command,
            Field::Env => &mut self.env,
            Field::Database => &mut self.database,
            Field::MongoAppName => &mut self.mongo_app_name,
            Field::MongoAuthSource => &mut self.mongo_auth_source,
            Field::MongoReplicaSet => &mut self.mongo_replica_set,
            Field::Dsn => &mut self.dsn,
            Field::Path => &mut self.path,
            Field::ServerKey => &mut self.server_key,
            Field::TlsCa => &mut self.tls_ca,
            Field::TlsCert => &mut self.tls_cert,
            Field::TlsKey => &mut self.tls_key,
            Field::SshHost => &mut self.ssh_host,
            Field::SshPort => &mut self.ssh_port,
            Field::SshUser => &mut self.ssh_user,
            Field::SshKeyFile => &mut self.ssh_key,
            Field::SshSecret => &mut self.ssh_secret,
            Field::SshCommand => &mut self.ssh_command,
            Field::SshEnv => &mut self.ssh_env,
            Field::SshKeepalive => &mut self.ssh_keepalive,
            Field::SshTimeout => &mut self.ssh_timeout,
            _ => return None,
        })
    }

    /// The fields `Tab` visits in the current section, then the buttons: the storage
    /// selector shows only the field of its source.
    pub fn fields(&self) -> Vec<Field> {
        if self.is_environment() {
            let mut out = ENVIRONMENT.to_vec();
            // The default rules have no name, color or badge.
            if self.is_default_rules() {
                out.retain(|f| !matches!(f, Field::Name | Field::Color | Field::EnvBadge));
            }
            out.extend([Field::Save, Field::Cancel]);
            return out;
        }
        if self.is_tunnel() {
            let mut out = vec![Field::Name];
            out.extend(self.ssh_fields());
            out.extend(BUTTONS);
            return out;
        }
        if self.is_session() {
            let mut out = SESSION.to_vec();
            out.extend(BUTTONS);
            return out;
        }
        if self.opens_file() {
            let mut out = match self.section {
                Section::Basic => BASIC_FILE.to_vec(),
                Section::Advanced | Section::Ssh => ADVANCED_FILE.to_vec(),
            };
            out.extend(BUTTONS);
            return out;
        }
        if self.section == Section::Ssh {
            let mut out = self.ssh_fields();
            out.extend(BUTTONS);
            return out;
        }
        let shown = secret_field(self.source);
        let section: &[Field] = match self.section {
            Section::Basic => &BASIC,
            Section::Advanced | Section::Ssh => &ADVANCED,
        };
        let form = self.form_fields();
        let hide_port = form.mongo_uri && self.mongo_uri.srv;
        let mut out: Vec<Field> = section
            .iter()
            .copied()
            .filter(|f| !matches!(f, Field::Password | Field::Command | Field::Env) || Some(*f) == shown)
            .filter(|f| !hide_port || *f != Field::Port)
            .filter(|f| {
                form.mongo_uri
                    || !matches!(
                        f,
                        Field::MongoSrv | Field::MongoAppName | Field::MongoAuthSource | Field::MongoReplicaSet
                    )
            })
            .filter(|f| form.statement_cache || *f != Field::StatementCache)
            .filter(|f| form.server_key || !matches!(f, Field::ServerKey | Field::KeyRetrieval))
            .filter(|f| form.startup_sql || !matches!(f, Field::SessionPreset | Field::SessionSql))
            .collect();
        if self.section == Section::Basic {
            out.push(Field::Dsn);
        }
        out.extend(BUTTONS);
        out
    }

    /// The SSH section's fields as the tunnel is set up: the picker alone while there is none
    /// or a preset is picked; the key file only for a key, the secret's source and field only
    /// for a key or a password. A tunnel form has no picker.
    pub fn ssh_fields(&self) -> Vec<Field> {
        if !self.ssh_enabled {
            return vec![Field::SshEnabled];
        }
        if self.is_tunnel() {
            let mut out = self.inline_fields();
            out.retain(|f| *f != Field::SshEnabled);
            return out;
        }
        self.inline_fields()
    }

    /// The SSH section's fields of a tunnel of its own (the picker first).
    fn inline_fields(&self) -> Vec<Field> {
        let secret = self.ssh_auth.has_secret();
        let shown = match self.ssh_source {
            SourceKind::Keychain | SourceKind::File => Some(Field::SshSecret),
            SourceKind::Command => Some(Field::SshCommand),
            SourceKind::Env => Some(Field::SshEnv),
            SourceKind::Prompt => None,
        };
        SSH.iter()
            .copied()
            .filter(|f| match f {
                Field::SshKeyFile => self.ssh_auth == SshAuth::Key,
                Field::SshSource => secret,
                Field::SshSecret | Field::SshCommand | Field::SshEnv => secret && shown == Some(*f),
                _ => true,
            })
            .collect()
    }

    /// The tunnel settings the SSH section describes (typed secrets excluded).
    pub fn ssh_settings(&self) -> SshSettings {
        let secs = |t: &TextInput| t.text().trim().parse::<u64>().ok();
        let mut s = SshSettings {
            enabled: self.ssh_enabled,
            host: self.ssh_host.text().trim().to_string(),
            port: self.ssh_port.text().trim().parse().unwrap_or(0),
            user: self.ssh_user.text().trim().to_string(),
            auth: self.ssh_auth,
            key_file: Some(self.ssh_key.text().trim().to_string()).filter(|k| !k.is_empty()),
            keepalive: secs(&self.ssh_keepalive),
            timeout: secs(&self.ssh_timeout),
            ..SshSettings::default()
        };
        s.set_source(match self.ssh_source {
            SourceKind::Keychain => PasswordSource::Keychain,
            SourceKind::File => PasswordSource::File,
            SourceKind::Command => PasswordSource::Command(self.ssh_command.text().trim().to_string()),
            SourceKind::Env => PasswordSource::Env(self.ssh_env.text().trim().to_string()),
            SourceKind::Prompt => PasswordSource::Prompt,
        });
        s
    }

    /// The passphrase or password typed in the SSH section for a source that stores it, while
    /// the bastion fields are the profile's own tunnel.
    pub fn ssh_typed_secret(&self) -> Option<String> {
        self.typed_bastion_secret().filter(|_| self.ssh_enabled)
    }

    /// The passphrase or password typed for the bastion fields, for a source that stores it
    /// (also once they became a preset this form makes).
    pub fn typed_bastion_secret(&self) -> Option<String> {
        let stores = matches!(self.ssh_source, SourceKind::Keychain | SourceKind::File);
        (self.ssh_auth.has_secret() && stores && !self.ssh_secret.text().is_empty())
            .then(|| self.ssh_secret.text().to_string())
    }

    fn cycle_ssh_auth(&mut self, d: isize) {
        let all = SshAuth::ALL;
        let i = all.iter().position(|a| *a == self.ssh_auth).unwrap_or(0) as isize;
        self.ssh_auth = all[(i + d).rem_euclid(all.len() as isize) as usize];
    }

    fn cycle_ssh_source(&mut self, d: isize) {
        let all = SourceKind::ALL;
        let n = all.len() as isize;
        let mut i = all.iter().position(|k| *k == self.ssh_source).unwrap_or(0) as isize;
        for _ in 0..n {
            i = (i + d).rem_euclid(n);
            if all[i as usize] != SourceKind::Keychain || self.keychain_ok {
                break;
            }
        }
        self.ssh_source = all[i as usize];
    }

    /// Next / previous section (`Ctrl+N` / `Ctrl+P`); the focus goes to its first field. A
    /// tunnel form has one section.
    fn cycle_section(&mut self, d: isize) {
        if self.is_tunnel() || self.is_environment() {
            return;
        }
        let sections = self.sections();
        let n = sections.len() as isize;
        let i = sections.iter().position(|s| *s == self.section).unwrap_or(0) as isize;
        self.open_section(sections[(i + d).rem_euclid(n) as usize]);
    }

    /// Show section `s` (a click on its tab); the focus goes to its first field.
    pub fn open_section(&mut self, s: Section) {
        if self.is_tunnel() || self.is_environment() || s == self.section || !self.sections().contains(&s) {
            return;
        }
        self.section = s;
        self.focus = self.fields()[usize::from(self.section == Section::Basic)];
    }

    /// What was drawn at (x, y), the topmost first.
    pub fn hit_at(&self, x: u16, y: u16) -> Option<FormHit> {
        let at = ratatui::layout::Position::new(x, y);
        self.hits.iter().rev().find(|(r, _)| r.contains(at)).map(|(_, h)| *h)
    }

    /// Value `i` of field `f` among those it shows side by side or lists, as the arrows would
    /// pick it (a driver the app has no driver for and the keychain while it does not work are
    /// not).
    pub fn pick(&mut self, f: Field, i: usize) {
        let keychain = |k: SourceKind| k != SourceKind::Keychain || self.keychain_ok;
        match f {
            Field::Driver if self.drivers_enabled.get(i) == Some(&true) => self.set_driver(i),
            Field::SslMode if i < TlsMode::ALL.len() => {
                if self.scheme() == Scheme::MongoDb && TlsMode::ALL[i] == TlsMode::Prefer {
                    return;
                }
                self.sslmode = i;
                self.unknown_sslmode = None;
                self.sslmode_picked = true;
                if self.scheme() == Scheme::MongoDb {
                    strip_mongo_tls_mode_params(&mut self.mongo_uri.params);
                }
                self.sync_dsn();
            }
            Field::Source => {
                if let Some(&k) = SourceKind::ALL.get(i).filter(|k| keychain(**k)) {
                    self.source = k;
                }
            }
            Field::SshAuth => {
                if let Some(&a) = SshAuth::ALL.get(i) {
                    self.ssh_auth = a;
                }
            }
            Field::SshSource => {
                if let Some(&k) = SourceKind::ALL.get(i).filter(|k| keychain(**k)) {
                    self.ssh_source = k;
                }
            }
            Field::EnvConfirm => {
                if let Some(&c) = CONFIRMS.get(i) {
                    self.env_confirm = c;
                }
            }
            Field::EnvPaging => {
                if let Some(&p) = PAGINGS.get(i) {
                    self.env_paging = p;
                }
            }
            Field::EnvCommit => {
                if let Some(&c) = COMMITS.get(i) {
                    self.env_commit = c;
                }
            }
            Field::SessionDbms => {
                if let Some(&d) = Dbms::ALL.get(i) {
                    self.session_dbms = d;
                    self.session_sql.set_dbms(Some(d));
                }
            }
            _ => {}
        }
    }

    /// The choices of a picker field, in order: `None` (automatic / driver / top level) first.
    pub fn choices(&self, f: Field) -> Vec<Option<String>> {
        let mut v: Vec<Option<String>> = vec![None];
        match f {
            Field::Color => {
                v.extend(color::NAMES.iter().map(|n| Some(n.to_string())));
                // A hex color from the file stays a choice.
                if let Some(c) = self.color.as_ref().filter(|c| !color::NAMES.contains(&c.as_str())) {
                    v.push(Some(c.clone()));
                }
            }
            Field::Icon => v.extend(crate::icons::CURATED.iter().map(|c| Some(c.0.to_string()))),
            Field::Folder => v.extend(self.folders.iter().cloned().map(Some)),
            _ => {}
        }
        v
    }

    /// The value of a picker field.
    pub fn choice(&self, f: Field) -> Option<String> {
        match f {
            Field::Color => self.color.clone(),
            Field::Icon => self.icon.clone(),
            Field::Folder => self.folder.clone(),
            _ => None,
        }
    }

    /// Set a picker field.
    pub fn set_choice(&mut self, f: Field, v: Option<String>) {
        match f {
            Field::Color => self.color = v,
            Field::Icon => self.icon = v,
            Field::Folder => self.folder = v,
            _ => {}
        }
    }

    fn cycle_choice(&mut self, f: Field, d: isize) {
        let choices = self.choices(f);
        let cur = self.choice(f);
        let i = choices.iter().position(|c| *c == cur).unwrap_or(0) as isize;
        let n = choices.len() as isize;
        self.set_choice(f, choices[(i + d).rem_euclid(n) as usize].clone());
    }

    /// Next / previous driver that can be picked.
    fn cycle_driver(&mut self, d: isize) {
        let n = DRIVERS.len() as isize;
        let mut i = self.driver as isize;
        for _ in 0..n {
            i = (i + d).rem_euclid(n);
            if self.drivers_enabled[i as usize] {
                break;
            }
        }
        self.set_driver(i as usize);
    }

    /// The color the profile gets with the current choice and name.
    pub fn display_color(&self) -> ProfileColor {
        self.color
            .as_deref()
            .and_then(ProfileColor::parse)
            .unwrap_or_else(|| ProfileColor::auto(self.name.text().trim()))
    }

    /// The source described by the selector and its field.
    pub fn password_source(&self) -> PasswordSource {
        match self.source {
            SourceKind::Keychain => PasswordSource::Keychain,
            SourceKind::File => PasswordSource::File,
            SourceKind::Command => PasswordSource::Command(self.command.text().trim().to_string()),
            SourceKind::Env => PasswordSource::Env(self.env.text().trim().to_string()),
            SourceKind::Prompt => PasswordSource::Prompt,
        }
    }

    /// Next / previous source; the keychain is skipped when it does not work.
    fn cycle_source(&mut self, d: isize) {
        let all = SourceKind::ALL;
        let n = all.len() as isize;
        let mut i = all.iter().position(|k| *k == self.source).unwrap_or(0) as isize;
        for _ in 0..n {
            i = (i + d).rem_euclid(n);
            if all[i as usize] != SourceKind::Keychain || self.keychain_ok {
                break;
            }
        }
        self.source = all[i as usize];
    }

    /// This form, or one waiting under it ([`ProfileForm::back_to`]), that waits for the check
    /// of its key file by read `id`.
    pub(crate) fn waiting_key(&mut self, id: u64) -> Option<&mut ProfileForm> {
        if self.ssh_key_wait.as_ref().is_some_and(|(w, _)| *w == id) {
            return Some(self);
        }
        self.back_to.as_deref_mut()?.waiting_key(id)
    }

    fn after_edit(&mut self, f: Field) {
        match f {
            Field::Dsn => self.sync_fields(),
            Field::Host | Field::Port | Field::User | Field::Database => self.sync_dsn(),
            Field::MongoAppName => {
                let val = self.mongo_app_name.text().to_string();
                self.set_mongo_param("appName", &val);
                self.sync_dsn();
            }
            Field::MongoAuthSource => {
                let val = self.mongo_auth_source.text().to_string();
                self.set_mongo_param("authSource", &val);
                self.sync_dsn();
            }
            Field::MongoReplicaSet => {
                let val = self.mongo_replica_set.text().to_string();
                self.set_mongo_param("replicaSet", &val);
                self.sync_dsn();
            }
            Field::TlsCa => {
                if self.scheme() == Scheme::MongoDb {
                    self.mongo_uri.params.retain(|(k, _)| !k.eq_ignore_ascii_case("tlsCAFile"));
                }
                self.sync_dsn();
            }
            Field::TlsCert | Field::TlsKey => {
                if self.scheme() == Scheme::MongoDb {
                    self.mongo_uri.params.retain(|(k, _)| !k.eq_ignore_ascii_case("tlsCertificateKeyFile"));
                }
                self.sync_dsn();
            }
            Field::ServerKey => self.follow_default_mode(),
            Field::SshKeyFile => {
                self.ssh_key_note = None;
                self.ssh_key_wait = None;
            }
            Field::SessionSql => self.session_sql.edited(),
            _ => {}
        }
    }

    fn move_focus(&mut self, d: isize) {
        let fields = self.fields();
        let i = fields.iter().position(|f| *f == self.focus).unwrap_or(0) as isize;
        self.focus = fields[(i + d).rem_euclid(fields.len() as isize) as usize];
        if self.focus == Field::SessionSql {
            self.session_sql.enter(d > 0);
        }
    }

    fn cycle_sslmode(&mut self, d: isize) {
        let n = TlsMode::ALL.len() as isize;
        let scheme = self.scheme();
        let mut i = self.sslmode as isize;
        for _ in 0..n {
            i = (i + d).rem_euclid(n);
            if scheme != Scheme::MongoDb || TlsMode::ALL[i as usize] != TlsMode::Prefer {
                break;
            }
        }
        self.sslmode = i as usize;
        self.unknown_sslmode = None;
        self.sslmode_picked = true;
        if scheme == Scheme::MongoDb {
            strip_mongo_tls_mode_params(&mut self.mongo_uri.params);
        }
        self.sync_dsn();
    }

    pub fn paste(&mut self, text: &str) {
        let f = self.focus;
        if f == Field::SessionSql {
            return self.session_sql.paste(text);
        }
        let trimmed = text.trim();
        if matches!(f, Field::Dsn | Field::Host) && dsn::is_url(trimmed) {
            self.dsn.set(trimmed);
            self.after_edit(Field::Dsn);
            return;
        }
        if let Some(inp) = self.input_mut(f) {
            inp.insert_str(text);
            self.after_edit(f);
        }
    }

    pub fn key(&mut self, k: &KeyEvent) -> FormOutcome {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if self.focus == Field::SessionSql && self.statement_key(k) {
            return FormOutcome::None;
        }
        match k.code {
            KeyCode::Char('s') if ctrl => return FormOutcome::Save,
            KeyCode::Char('t') if ctrl && !self.is_environment() => return FormOutcome::Test,
            KeyCode::Char('n') if ctrl => self.cycle_section(1),
            KeyCode::Char('p') if ctrl => self.cycle_section(-1),
            KeyCode::Esc => return FormOutcome::Cancel,
            KeyCode::Tab | KeyCode::Down => self.move_focus(1),
            KeyCode::BackTab | KeyCode::Up => self.move_focus(-1),
            KeyCode::Enter => match self.focus {
                Field::Test => return FormOutcome::Test,
                Field::Save => return FormOutcome::Save,
                Field::Cancel => return FormOutcome::Cancel,
                f if f.has_list() => return FormOutcome::Choose(f),
                _ => self.move_focus(1),
            },
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus.is_picker() => {
                let f = self.focus;
                self.cycle_choice(f, if k.code == KeyCode::Left { -1 } else { 1 })
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::Driver => {
                self.cycle_driver(if k.code == KeyCode::Left { -1 } else { 1 })
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::MongoSrv => {
                self.toggle_mongo_srv()
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::SslMode => {
                self.cycle_sslmode(if k.code == KeyCode::Left { -1 } else { 1 })
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::StatementCache => {
                self.statement_cache = !self.statement_cache
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::KeyRetrieval => {
                self.key_retrieval = !self.key_retrieval
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::SessionDbms => {
                let n = Dbms::ALL.len();
                let at = Dbms::ALL.iter().position(|d| *d == self.session_dbms).unwrap_or(0);
                let next = if k.code == KeyCode::Left { at + n - 1 } else { at + 1 };
                self.session_dbms = Dbms::ALL[next % n];
                self.session_sql.set_dbms(Some(self.session_dbms));
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::EnvReadOnly => {
                self.env_read_only = !self.env_read_only
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::EnvConfirm => {
                self.env_confirm = if self.env_confirm.writes() { Confirm::Destructive } else { Confirm::Writes }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::EnvCommit => {
                self.env_commit = if self.env_commit.manual() { CommitRule::Auto } else { CommitRule::Manual }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::EnvPaging => {
                self.env_paging = match self.env_paging {
                    PagingMode::Hold => PagingMode::NoHold,
                    PagingMode::NoHold => PagingMode::Hold,
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::SshAuth => {
                self.cycle_ssh_auth(if k.code == KeyCode::Left { -1 } else { 1 })
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::SshSource => {
                self.cycle_ssh_source(if k.code == KeyCode::Left { -1 } else { 1 })
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::Source => {
                self.cycle_source(if k.code == KeyCode::Left { -1 } else { 1 })
            }
            KeyCode::Left if self.focus.is_button() && self.focus != Field::Test => self.move_focus(-1),
            KeyCode::Right if self.focus.is_button() && self.focus != Field::Cancel => self.move_focus(1),
            _ => {
                let f = self.focus;
                if let Some(inp) = self.input_mut(f)
                    && inp.handle_key(k) == InputResult::Changed
                {
                    self.after_edit(f);
                }
            }
        }
        FormOutcome::None
    }

    /// The keys of a Startup SQL list that are its own (`false`: the form's, or its row's
    /// input's): `Enter` adds a row below a filled one, and on an empty one removes it and moves
    /// on; `↑`/`↓` move between the rows and leave the list at its ends; `Backspace` on an empty
    /// row removes it; `Ctrl+D` removes the focused row.
    fn statement_key(&mut self, k: &KeyEvent) -> bool {
        let plain = k.modifiers.difference(KeyModifiers::SHIFT).is_empty();
        let list = &mut self.session_sql;
        match k.code {
            KeyCode::Enter if plain => {
                if !list.enter_key() {
                    self.move_focus(1);
                }
            }
            KeyCode::Down if plain => {
                if !list.step(true) {
                    self.move_focus(1);
                }
            }
            KeyCode::Up if plain => {
                if !list.step(false) {
                    self.move_focus(-1);
                }
            }
            KeyCode::Backspace if plain => return list.backspace_empty(),
            KeyCode::Char('d') if k.modifiers == KeyModifiers::CONTROL => {
                let row = list.row;
                list.remove(row);
            }
            _ => return false,
        }
        true
    }

    /// Field errors. `taken(name)` says whether another profile already uses `name`.
    /// "Required" errors appear only after a save attempt; format errors appear at once.
    pub fn errors(&self, taken: impl Fn(&str) -> bool) -> Vec<(Field, FieldError)> {
        let mut out = Vec::new();
        if self.is_environment() {
            // Written as typed, as a tunnel preset's name; `default` is the default rules'.
            let name = self.name.text();
            match tunnel::name_problem(name) {
                _ if self.is_default_rules() => {}
                Some(tunnel::NameProblem::Empty) if self.attempted => out.push((Field::Name, FieldError::Required)),
                Some(tunnel::NameProblem::Empty) => {}
                Some(_) => out.push((Field::Name, FieldError::TunnelName)),
                None if tunnel::same_name(name, policy::DEFAULT) => out.push((Field::Name, FieldError::Reserved)),
                None if taken(name) => out.push((Field::Name, FieldError::NameTaken)),
                None => {}
            }
            let badge = self.env_badge.text().trim();
            if !badge.is_empty() && !policy::badge_ok(badge) {
                out.push((Field::EnvBadge, FieldError::Badge));
            }
            let (idle, spill) = self.env_values();
            if idle.is_none() {
                out.push((Field::EnvIdle, FieldError::Duration));
            }
            if spill.is_none() {
                out.push((Field::EnvSpill, FieldError::Size));
            }
            let (warning, timeout) = self.tx_idle_values();
            if warning.is_none() {
                out.push((Field::EnvTxWarning, FieldError::TxIdle));
            }
            if timeout.is_none() {
                out.push((Field::EnvTxRollback, FieldError::TxIdle));
            }
            let (idle, lock) = self.session_limits();
            if idle.is_none() {
                out.push((Field::EnvIdleDisconnect, FieldError::IdleDisconnect));
            }
            if lock.is_none() {
                out.push((Field::EnvLockWait, FieldError::LockWait));
            }
            return out;
        }
        if self.is_session() {
            // Written as typed, as a tunnel preset's name; `none` is no preset.
            let name = self.name.text();
            match session::name_problem(name) {
                Some(session::NameProblem::Empty) if self.attempted => out.push((Field::Name, FieldError::Required)),
                Some(session::NameProblem::Empty) => {}
                Some(_) => out.push((Field::Name, FieldError::TunnelName)),
                None if session::same_name(name, session::NONE) => out.push((Field::Name, FieldError::SessionReserved)),
                None if taken(name) => out.push((Field::Name, FieldError::NameTaken)),
                None => {}
            }
            if self.session_problem().is_some() {
                out.push((Field::SessionSql, FieldError::SessionSql));
            }
            return out;
        }
        if self.is_tunnel() {
            // A preset's name is written as typed (blanks around it are an error, not trimmed).
            let name = self.name.text();
            match tunnel::name_problem(name) {
                Some(tunnel::NameProblem::Empty) if self.attempted => out.push((Field::Name, FieldError::Required)),
                Some(tunnel::NameProblem::Empty) => {}
                Some(_) => out.push((Field::Name, FieldError::TunnelName)),
                None if taken(name) => out.push((Field::Name, FieldError::NameTaken)),
                None => {}
            }
            out.extend(self.ssh_errors());
            return out;
        }
        let name = self.name.text().trim();
        if name.is_empty() {
            if self.attempted {
                out.push((Field::Name, FieldError::Required));
            }
        } else if taken(name) {
            out.push((Field::Name, FieldError::NameTaken));
        }
        if self.opens_file() {
            match file::path_problem(self.path.text().trim()) {
                Some(PathProblem::Empty) if self.attempted => out.push((Field::Path, FieldError::Required)),
                Some(PathProblem::Empty) | None => {}
                Some(PathProblem::Relative) => out.push((Field::Path, FieldError::FileRelative)),
                Some(PathProblem::Uri) => out.push((Field::Path, FieldError::FileUri)),
                Some(PathProblem::TooLong) => out.push((Field::Path, FieldError::FileTooLong)),
            }
            out.extend(self.preset_errors());
            return out;
        }
        let srv_mongo = self.form_fields().mongo_uri && self.mongo_uri.srv;
        let host = self.host.text().trim();
        if host.is_empty() {
            if self.attempted {
                out.push((Field::Host, FieldError::Required));
            }
        } else if srv_mongo && mongo_uri::validate_srv_host(host).is_err() {
            out.push((Field::Host, FieldError::SrvHost));
        }
        if srv_mongo && (self.ssh_enabled || self.ssh_preset.is_some()) {
            out.push((Field::MongoSrv, FieldError::SrvSsh));
        }
        if self.attempted && self.scheme() != Scheme::MongoDb && self.user.text().trim().is_empty() {
            out.push((Field::User, FieldError::Required));
        }
        if self.port.text().trim().is_empty() {
            if self.attempted && !srv_mongo {
                out.push((Field::Port, FieldError::Required));
            }
        } else if !srv_mongo && self.port_value().is_none() {
            out.push((Field::Port, FieldError::Port));
        }
        if self.form_fields().mongo_uri && self.mongo_app_name.text().trim().len() > 128 {
            out.push((Field::MongoAppName, FieldError::AppNameTooLong));
        }
        match self.source {
            SourceKind::Command => match command::split(self.command.text()) {
                Err(command::CommandError::Empty) if self.attempted => out.push((Field::Command, FieldError::Required)),
                Err(command::CommandError::Parse) => out.push((Field::Command, FieldError::CommandSyntax)),
                _ => {}
            },
            SourceKind::Env => {
                let name = self.env.text().trim();
                if name.is_empty() {
                    if self.attempted {
                        out.push((Field::Env, FieldError::Required));
                    }
                } else if !valid_env_name(name) {
                    out.push((Field::Env, FieldError::EnvName));
                }
            }
            _ => {}
        }
        // The server key file is read wherever datarig runs: absolute or under `~/` (the
        // driver refuses any other path too).
        let relative = |p: &str| !p.is_empty() && !p.starts_with("~/") && !std::path::Path::new(p).has_root();
        let key = self.server_key.text().trim();
        if self.form_fields().server_key && relative(key) {
            out.push((Field::ServerKey, FieldError::AbsolutePath));
        }
        out.extend(self.tls_errors(relative));
        out.extend(self.preset_errors());
        out.extend(self.ssh_errors());
        out
    }

    /// A profile's session preset must be one of its database's (a name no preset has is shown
    /// as such, and kept), and its own statements settings.
    fn preset_errors(&self) -> Vec<(Field, FieldError)> {
        let mut out = Vec::new();
        if !self.form_fields().startup_sql {
            return out;
        }
        if let SessionRef::Named(n) = &self.session_ref
            && let Some(p) = self.session_presets.iter().find(|p| p.name == *n)
            && Some(p.dbms) != self.profile_dbms()
        {
            out.push((Field::SessionPreset, FieldError::SessionDbms));
        }
        if self.session_problem().is_some() {
            out.push((Field::SessionSql, FieldError::SessionSql));
        }
        out
    }

    /// The first statement of the session preset form (or of a profile form's own session SQL)
    /// that cannot be a start-up setting, and why (`index` from 1).
    pub fn session_problem(&self) -> Option<(usize, datarig_core::sql::risk::SetProblem)> {
        if self.kind == FormKind::Profile {
            self.profile_dbms()?;
        }
        self.session_sql.problem()
    }

    /// The database of the profile's driver, which its session presets are for.
    pub fn profile_dbms(&self) -> Option<Dbms> {
        engine::expected(DRIVERS[self.driver].0).preset()
    }

    /// The profile form's session preset choice.
    pub fn session_choice(&self) -> SessionChoice {
        match &self.session_ref {
            SessionRef::Inherit => SessionChoice::Environment,
            SessionRef::Off => SessionChoice::Off,
            SessionRef::Named(n) => SessionChoice::Named(n.clone()),
        }
    }

    /// An environment form's preset for `dbms`.
    pub fn env_session_choice(&self, dbms: Dbms) -> SessionChoice {
        match self.env_session.get(dbms) {
            Some(n) => SessionChoice::Named(n.to_string()),
            None => SessionChoice::Off,
        }
    }

    /// The database of a session preset list `f` of this form: the profile's, or the
    /// environment field's.
    pub fn session_field_dbms(&self, f: Field) -> Option<Dbms> {
        match f {
            Field::EnvSessionPg => Some(Dbms::Postgres),
            Field::EnvSessionMy => Some(Dbms::MySql),
            _ => self.profile_dbms(),
        }
    }

    /// Pick `c` in the session preset list of field `f`.
    pub fn set_session_choice(&mut self, f: Field, c: SessionChoice) {
        match f {
            Field::EnvSessionPg | Field::EnvSessionMy => {
                let Some(dbms) = self.session_field_dbms(f) else { return };
                let name = match c {
                    SessionChoice::Named(n) => Some(n),
                    _ => None,
                };
                self.env_session.set(dbms, name);
            }
            _ => self.session_ref = c.profile_ref(),
        }
    }

    /// What the session preset list of field `f` offers before "New session preset…": a
    /// profile's environment's and none, an environment's none; then the presets of its
    /// database, and the name it has when no preset has it.
    pub fn session_choices(&self, f: Field) -> Vec<SessionChoice> {
        let dbms = self.session_field_dbms(f);
        let mut out = match f {
            Field::EnvSessionPg | Field::EnvSessionMy => vec![SessionChoice::Off],
            _ => vec![SessionChoice::Environment, SessionChoice::Off],
        };
        out.extend(
            self.session_presets.iter().filter(|p| Some(p.dbms) == dbms).map(|p| SessionChoice::Named(p.name.clone())),
        );
        let current = match f {
            Field::EnvSessionPg | Field::EnvSessionMy => dbms.map(|d| self.env_session_choice(d)),
            _ => Some(self.session_choice()),
        };
        if let Some(c @ SessionChoice::Named(_)) = current
            && !out.contains(&c)
        {
            out.push(c);
        }
        out
    }

    /// The first statement of the session preset form a read-only environment would refuse.
    pub fn session_read_only_refused(&self) -> Option<(usize, datarig_core::sql::risk::ReadOnlyBlock)> {
        self.session_sql.read_only_refused()
    }

    /// Errors of the TLS settings: a mode the driver does not know, files that are not
    /// absolute (they are read wherever datarig runs), and what a mode with TLS needs: a CA file
    /// for `verify-ca`, a client certificate and its key together.
    fn tls_errors(&self, relative: impl Fn(&str) -> bool) -> Vec<(Field, FieldError)> {
        let mut out = Vec::new();
        if self.unknown_sslmode.is_some() {
            out.push((Field::SslMode, FieldError::UnknownMode));
        }
        // With TLS off the files are not used.
        if self.tls_mode() == TlsMode::Disable {
            return out;
        }
        let fields = [(Field::TlsCa, TlsFile::Ca), (Field::TlsCert, TlsFile::Cert), (Field::TlsKey, TlsFile::Key)];
        for (field, file) in fields {
            let text = self.tls_input(file).text().trim();
            if relative(text) && !(file == TlsFile::Ca && text == datarig_core::tls::SYSTEM_CA) {
                out.push((field, FieldError::AbsolutePath));
            }
        }
        let (ca, cert, key) = (self.tls_file(TlsFile::Ca), self.tls_file(TlsFile::Cert), self.tls_file(TlsFile::Key));
        if self.tls_mode() == TlsMode::VerifyCa && ca.is_none() {
            out.push((Field::TlsCa, FieldError::NeedsCaFile));
        }
        match (cert, key) {
            (Some(_), None) => out.push((Field::TlsKey, FieldError::CertNeedsKey)),
            (None, Some(_)) => out.push((Field::TlsCert, FieldError::KeyNeedsCert)),
            _ => {}
        }
        out
    }

    /// Errors of the SSH section, when the tunnel is on: every field that needs one.
    pub fn ssh_errors(&self) -> Vec<(Field, FieldError)> {
        let mut out = Vec::new();
        if !self.ssh_enabled {
            return out;
        }
        let blank = |t: &TextInput| t.text().trim().is_empty();
        let port = self.ssh_port.text().trim();
        if !port.is_empty() && port.parse::<u16>().ok().filter(|p| *p > 0).is_none() {
            out.push((Field::SshPort, FieldError::Port));
        }
        let secret = self.ssh_auth.has_secret();
        let required = [
            (Field::SshHost, blank(&self.ssh_host)),
            (Field::SshPort, port.is_empty()),
            (Field::SshUser, blank(&self.ssh_user)),
            (Field::SshKeyFile, self.ssh_auth == SshAuth::Key && blank(&self.ssh_key)),
            (Field::SshCommand, secret && self.ssh_source == SourceKind::Command && blank(&self.ssh_command)),
            (Field::SshEnv, secret && self.ssh_source == SourceKind::Env && blank(&self.ssh_env)),
        ];
        if self.attempted {
            out.extend(required.iter().filter(|(_, missing)| *missing).map(|(f, _)| (*f, FieldError::Required)));
        }
        if secret
            && self.ssh_source == SourceKind::Env
            && !blank(&self.ssh_env)
            && !valid_env_name(self.ssh_env.text().trim())
        {
            out.push((Field::SshEnv, FieldError::EnvName));
        }
        for (f, t) in [(Field::SshKeepalive, &self.ssh_keepalive), (Field::SshTimeout, &self.ssh_timeout)] {
            if !blank(t) && t.text().trim().parse::<u64>().is_err() {
                out.push((f, FieldError::Seconds));
            }
        }
        if secret
            && self.ssh_source == SourceKind::Command
            && matches!(command::split(self.ssh_command.text()), Err(command::CommandError::Parse))
        {
            out.push((Field::SshCommand, FieldError::CommandSyntax));
        }
        // Whatever else the settings cannot be used for (the loader's own check).
        if out.is_empty() && self.attempted && self.ssh_settings().problem().is_some() {
            out.push((Field::SshEnabled, FieldError::Required));
        }
        out
    }

    /// The profile described by the fields (password excluded; it goes to its store).
    pub fn to_profile(&self) -> ConnectionConfig {
        let mut c = ConnectionConfig {
            // The profile's own spelling (`pg`) stays when the driver did not change.
            driver: if driver_index(&self.base.driver) == self.driver {
                self.base.driver.clone()
            } else {
                DRIVERS[self.driver].0.to_string()
            },
            folder: self.folder.clone(),
            color: self.color.clone(),
            icon: self.icon.clone(),
            policy: self.environment.clone(),
            name: self.name.text().trim().to_string(),
            host: self.host.text().trim().to_string(),
            port: self.port_value().unwrap_or(self.scheme().default_port()),
            user: self.user.text().to_string(),
            password: String::new(),
            database: self.database.text().to_string(),
            sslmode: self.sslmode_text(),
            sslrootcert: self.tls_file(TlsFile::Ca),
            sslcert: self.tls_file(TlsFile::Cert),
            sslkey: self.tls_file(TlsFile::Key),
            statement_cache: self.statement_cache,
            server_public_key_file: Some(self.server_key.text().trim().to_string()).filter(|k| !k.is_empty()),
            allow_public_key_retrieval: self.key_retrieval,
            // Kept when it existed (also off or with a preset picked); new only once turned on;
            // moved into the preset this form makes, when that one is picked.
            ssh: (!self.new_preset_picked() && (self.ssh_had || self.ssh_enabled)).then(|| self.ssh_settings()),
            tunnel: self.ssh_preset.clone(),
            session: self.session_ref.clone(),
            session_sql: self.session_sql.statements(),
            dsn: (self.scheme() == Scheme::MongoDb && !self.mongo_uri.is_empty()).then(|| self.format_mongo_uri()),
            ..self.base.clone()
        };
        c.set_source(self.password_source());
        if self.opens_file() {
            // A file: its path, and nothing of a server (no password, TLS or tunnel either).
            c = ConnectionConfig {
                path: Some(self.path.text().trim().to_string()).filter(|p| !p.is_empty()),
                host: String::new(),
                user: String::new(),
                database: String::new(),
                sslmode: String::new(),
                sslrootcert: None,
                sslcert: None,
                sslkey: None,
                server_public_key_file: None,
                allow_public_key_retrieval: false,
                ssh: None,
                tunnel: None,
                ..c
            };
            c.set_source(PasswordSource::Keychain);
        } else {
            // `path` is a file engine's only.
            c.path = None;
        }
        c
    }

    /// The profile a test connection of the form tries: [`Self::to_profile`], but with the
    /// preset this form makes still the profile's own tunnel (it is not saved yet).
    pub fn to_test_profile(&self) -> ConnectionConfig {
        let mut c = self.to_profile();
        if self.new_preset_picked() {
            c.tunnel = None;
            c.ssh = Some(SshSettings { enabled: true, ..self.ssh_settings() });
        }
        c
    }

    /// The preset "save as tunnel preset" makes when the form is saved, when it is picked.
    pub fn made_preset(&self) -> Option<TunnelPreset> {
        let name = self.new_preset.as_deref().filter(|_| self.new_preset_picked())?;
        Some(TunnelPreset::new(name, SshSettings { enabled: true, ..self.ssh_settings() }))
    }

    /// The folder a new profile goes to (the explorer's folder when it was opened there).
    pub fn set_folder(&mut self, folder: Option<String>) {
        self.folder = folder;
    }

    /// The source the edited profile had when the form opened (`None` for a new profile).
    pub fn original_source(&self) -> Option<SourceKind> {
        self.editing.map(|_| self.base.source().kind())
    }
}

/// The values of the environment form's "Confirm" and "Paging", in the order they are shown.
pub const CONFIRMS: [Confirm; 2] = [Confirm::Destructive, Confirm::Writes];
pub const PAGINGS: [PagingMode; 2] = [PagingMode::NoHold, PagingMode::Hold];
pub const COMMITS: [CommitRule; 2] = [CommitRule::Auto, CommitRule::Manual];

/// Whether `s` begins with a MongoDB URI scheme (`mongodb://` or `mongodb+srv://`).
fn is_mongo_dsn(s: &str) -> bool {
    let s = s.trim();
    (s.len() >= 10 && s.is_char_boundary(10) && s[..10].eq_ignore_ascii_case("mongodb://"))
        || (s.len() >= 14 && s.is_char_boundary(14) && s[..14].eq_ignore_ascii_case("mongodb+srv://"))
}

/// Map a MongoDB URI parse error onto [`DsnProblem`] for display under the DSN field.
fn mongo_uri_problem(e: mongo_uri::MongoUriError) -> DsnProblem {
    match e {
        mongo_uri::MongoUriError::Scheme => DsnProblem::Parse(DsnError::Scheme),
        mongo_uri::MongoUriError::Port(p) => DsnProblem::Parse(DsnError::Port(p)),
        mongo_uri::MongoUriError::Encoding => DsnProblem::Parse(DsnError::Encoding),
        mongo_uri::MongoUriError::Host(h) | mongo_uri::MongoUriError::SrvInvalidHost(h) => {
            DsnProblem::Parse(DsnError::Host(h))
        }
        mongo_uri::MongoUriError::SrvPortNotAllowed => DsnProblem::Parse(DsnError::Port("mongodb+srv".into())),
        mongo_uri::MongoUriError::SrvMultipleHosts => DsnProblem::Parse(DsnError::Host("mongodb+srv".into())),
        _ => DsnProblem::Parse(DsnError::Scheme),
    }
}

/// Remove MongoDB TLS-mode URI query parameters when the user explicitly picks `Field::SslMode`.
fn strip_mongo_tls_mode_params(params: &mut Vec<(String, String)>) {
    params.retain(|(k, _)| {
        !k.eq_ignore_ascii_case("tls")
            && !k.eq_ignore_ascii_case("ssl")
            && !k.eq_ignore_ascii_case("tlsInsecure")
            && !k.eq_ignore_ascii_case("tlsAllowInvalidCertificates")
            && !k.eq_ignore_ascii_case("tlsAllowInvalidHostnames")
    });
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The TLS mode a form shows for profile `c` ([`TlsMode::ALL`] index) and, when the profile's
/// mode is one its driver does not know, that mode as written. A profile with no mode (or, for
/// MySQL, the `prefer`/`disable` it never read) shows the mode it connects with; a MySQL profile
/// with a stricter libpq spelling shows the MySQL mode it means (as `TlsSettings::new` reads it).
fn form_mode(c: &ConnectionConfig) -> (usize, Option<String>) {
    let scheme = c.scheme();
    let raw = c.sslmode.trim();
    let pinned = c.server_public_key_file.as_deref().is_some_and(|k| !k.trim().is_empty());
    let mut default = TlsMode::default_for(scheme, pinned);
    if scheme == Scheme::MongoDb
        && let Some(dsn) = c.dsn.as_deref()
        && let Ok(m) = mongo_uri::parse(dsn)
        && m.effective_tls()
    {
        let insecure = m.param("tlsInsecure").is_some_and(|v| v.eq_ignore_ascii_case("true"))
            || m.param("tlsAllowInvalidCertificates").is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let allow_invalid_hostnames =
            m.param("tlsAllowInvalidHostnames").is_some_and(|v| v.eq_ignore_ascii_case("true"));
        default = if insecure {
            TlsMode::Require
        } else if allow_invalid_hostnames {
            TlsMode::VerifyCa
        } else {
            TlsMode::VerifyFull
        };
    }
    let mode = match TlsMode::parse(scheme, raw) {
        _ if raw.is_empty() => Some(default),
        Some(m) => Some(m),
        None if scheme == Scheme::MySql => match TlsMode::parse(Scheme::Postgres, raw) {
            Some(TlsMode::Disable | TlsMode::Prefer) => Some(default),
            other => other,
        },
        None => None,
    };
    match mode {
        Some(m) => (m.index(), None),
        None => (default.index(), Some(raw.to_string())),
    }
}

/// Index of a profile's driver in [`DRIVERS`]: its engine's row (`pg` is `postgres`), else the
/// row of the name in lower case, else the first.
fn driver_index(driver: &str) -> usize {
    let d = engine::expected(driver).form_key().map_or_else(|| driver.to_ascii_lowercase(), str::to_string);
    DRIVERS.iter().position(|x| x.0 == d).unwrap_or(0)
}

/// `name`, `name-copy`, `name-copy2`, … whichever is free.
pub fn copy_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let base = format!("{name}-copy");
    if !taken(&base) {
        return base;
    }
    (2..).map(|i| format!("{base}{i}")).find(|n| !taken(n)).unwrap_or(base)
}

#[cfg(test)]
mod tests;
