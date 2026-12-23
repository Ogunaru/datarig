use super::*;

fn key(c: KeyCode) -> KeyEvent {
    KeyEvent::new(c, KeyModifiers::NONE)
}

fn typ(f: &mut ProfileForm, s: &str) {
    for c in s.chars() {
        f.key(&key(KeyCode::Char(c)));
    }
}

/// Tab to `target`, or switch to its section first.
fn focus(f: &mut ProfileForm, target: Field) {
    if target.section().is_some_and(|s| s != f.section) {
        f.focus_field(target);
    }
    while f.focus != target {
        f.key(&key(KeyCode::Tab));
    }
}

fn clear(f: &mut ProfileForm) {
    f.key(&KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    f.key(&KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
}

#[test]
fn fields_update_dsn_without_password() {
    let mut f = ProfileForm::from_profile(&ConnectionConfig::test_db(), "datarig".into(), Some(0));
    assert_eq!(f.dsn.text(), "postgres://datarig@127.0.0.1:55432/datarig?sslmode=disable");
    focus(&mut f, Field::Host);
    clear(&mut f);
    typ(&mut f, "::1");
    assert_eq!(f.dsn.text(), "postgres://datarig@[::1]:55432/datarig?sslmode=disable");
    focus(&mut f, Field::SslMode);
    f.key(&key(KeyCode::Right));
    assert!(f.dsn.text().ends_with("sslmode=prefer"));
    assert!(!f.dsn.text().contains("datarig:"), "password never in the DSN");
}

#[test]
fn dsn_updates_fields_and_moves_password() {
    let mut f = ProfileForm::new_profile();
    focus(&mut f, Field::Dsn);
    clear(&mut f);
    f.paste("postgresql://app%40corp:p%40ss@db.internal:6543/sales?sslmode=require");
    assert_eq!(f.dsn_problem, None);
    assert_eq!(f.host.text(), "db.internal");
    assert_eq!(f.port.text(), "6543");
    assert_eq!(f.user.text(), "app@corp");
    assert_eq!(f.database.text(), "sales");
    assert_eq!(SSL_MODES[f.sslmode], "require");
    assert_eq!(f.password.text(), "p@ss");
    assert_eq!(f.dsn.text(), "postgres://app%40corp@db.internal:6543/sales?sslmode=require");
}

#[test]
fn invalid_dsn_keeps_fields() {
    let mut f = ProfileForm::from_profile(&ConnectionConfig::test_db(), String::new(), Some(0));
    focus(&mut f, Field::Dsn);
    typ(&mut f, "x"); // ...?sslmode=disablex
    assert_eq!(f.dsn_problem, Some(DsnProblem::SslMode("disablex".into())));
    assert_eq!(f.port.text(), "55432");
    clear(&mut f);
    typ(&mut f, "mysql://h/db");
    assert_eq!(f.dsn_problem, Some(DsnProblem::Parse(DsnError::Scheme)));
    assert_eq!(f.host.text(), "127.0.0.1", "fields untouched on error");
    clear(&mut f);
    typ(&mut f, "postgres://h:99999/db");
    assert!(matches!(f.dsn_problem, Some(DsnProblem::Parse(DsnError::Port(_)))));
    clear(&mut f);
    typ(&mut f, "postgres://h/db?application_name=x");
    assert_eq!(f.dsn_problem, Some(DsnProblem::Param("application_name".into())));
    // While typing, every prefix that parses (`postgres://h/db`) already synced the fields.
    assert_eq!((f.host.text(), f.database.text(), f.user.text()), ("h", "db", ""));
    // Editing a field regenerates a valid DSN and clears the problem.
    focus(&mut f, Field::Database);
    typ(&mut f, "2");
    assert_eq!(f.dsn_problem, None);
    assert_eq!(f.dsn.text(), "postgres://h:5432/db2?sslmode=disable");
}

#[test]
fn validation() {
    let mut f = ProfileForm::new_profile();
    assert!(f.errors(|_| false).is_empty(), "no required errors before saving");
    assert_eq!(f.key(&KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)), FormOutcome::Save);
    f.attempted = true;
    let errs = f.errors(|_| false);
    assert!(errs.contains(&(Field::Name, FieldError::Required)));
    assert!(errs.contains(&(Field::User, FieldError::Required)));
    assert!(!errs.iter().any(|(f, _)| *f == Field::Host), "host has a default");
    typ(&mut f, "prod");
    assert!(f.errors(|n| n == "prod").contains(&(Field::Name, FieldError::NameTaken)));
    focus(&mut f, Field::Port);
    clear(&mut f);
    typ(&mut f, "70000");
    assert!(f.errors(|_| false).contains(&(Field::Port, FieldError::Port)));
    clear(&mut f);
    typ(&mut f, "0");
    assert!(f.errors(|_| false).contains(&(Field::Port, FieldError::Port)));
    clear(&mut f);
    assert!(f.errors(|_| false).contains(&(Field::Port, FieldError::Required)));
}

#[test]
fn buttons_and_cjk_input() {
    let mut f = ProfileForm::new_profile();
    typ(&mut f, "本番DB🐘");
    f.key(&key(KeyCode::Backspace));
    assert_eq!(f.name.text(), "本番DB");
    focus(&mut f, Field::Test);
    assert_eq!(f.key(&key(KeyCode::Enter)), FormOutcome::Test);
    f.key(&key(KeyCode::Right));
    assert_eq!(f.focus, Field::Save);
    assert_eq!(f.key(&key(KeyCode::Enter)), FormOutcome::Save);
    assert_eq!(f.key(&key(KeyCode::Esc)), FormOutcome::Cancel);
    assert_eq!(f.to_profile().name, "本番DB");
}

#[test]
fn copy_names() {
    assert_eq!(copy_name("a", |_| false), "a-copy");
    assert_eq!(copy_name("a", |n| n == "a-copy"), "a-copy2");
}

#[test]
fn a_pasted_url_fills_a_new_profile_and_names_it() {
    let mut f = ProfileForm::new_profile();
    f.set_dsn("  postgres://report:p%40ss@warehouse.internal:6432/sales?sslmode=require\n", |n| n == "sales");
    assert_eq!(f.name.text(), "sales-copy", "the database name, made unique");
    assert_eq!((f.host.text(), f.port.text(), f.user.text()), ("warehouse.internal", "6432", "report"));
    assert_eq!((f.password.text(), SSL_MODES[f.sslmode]), ("p@ss", "require"));
    assert!(!f.dsn.text().contains("p%40ss"), "the password leaves the DSN");
    // No database: the host names it.
    let mut f = ProfileForm::new_profile();
    f.set_dsn("postgresql://me@db.local", |_| false);
    assert_eq!(f.name.text(), "db.local");
}

#[test]
fn sections_split_the_fields_and_pickers_cycle() {
    let mut f = ProfileForm::from_profile(&ConnectionConfig::test_db(), String::new(), Some(0));
    assert_eq!(f.section, Section::Basic);
    assert!(f.fields().starts_with(&[Field::Driver, Field::Name]) && f.fields().contains(&Field::Dsn));
    assert!(!f.fields().contains(&Field::SslMode));
    f.key(&KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!((f.section, f.focus), (Section::Ssh, Field::SshEnabled));
    f.key(&KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!((f.section, f.focus), (Section::Advanced, Field::SslMode));
    // MySQL's and MongoDB's own are not shown for PostgreSQL.
    let pg: Vec<Field> = ADVANCED
        .into_iter()
        .filter(|f| !matches!(f, Field::ServerKey | Field::KeyRetrieval | Field::MongoAuthSource | Field::MongoReplicaSet))
        .collect();
    assert_eq!(&f.fields()[..pg.len()], &pg[..]);
    // Color: auto, then the named colors in order; Left wraps back to auto.
    focus(&mut f, Field::Color);
    f.key(&key(KeyCode::Right));
    assert_eq!(f.color.as_deref(), Some("red"));
    f.key(&key(KeyCode::Left));
    f.key(&key(KeyCode::Left));
    assert_eq!(f.color.as_deref(), Some("gray"));
    assert_eq!(f.key(&key(KeyCode::Enter)), FormOutcome::Choose(Field::Color));
    // Folder: the known folders.
    f.folders = vec!["work".into(), "work/prod".into()];
    focus(&mut f, Field::Folder);
    f.key(&key(KeyCode::Right));
    f.key(&key(KeyCode::Right));
    assert_eq!(f.folder.as_deref(), Some("work/prod"));
    let p = f.to_profile();
    assert_eq!((p.color.as_deref(), p.folder.as_deref()), (Some("gray"), Some("work/prod")));
    // The driver: only enabled ones can be picked; the profile's own spelling stays.
    let mut c = ConnectionConfig::test_db();
    c.driver = "pg".into();
    let mut f = ProfileForm::from_profile(&c, String::new(), Some(0));
    focus(&mut f, Field::Driver);
    f.key(&key(KeyCode::Right));
    assert_eq!(f.driver, 0);
    assert_eq!(f.to_profile().driver, "pg");
    f.drivers_enabled[1] = true;
    f.key(&key(KeyCode::Right));
    assert_eq!(f.to_profile().driver, "mysql");
}

/// The server-side statement cache (Advanced): the profile's value, toggled with
/// ←/→ or Space, and saved with the profile; nothing else of the profile changes.
#[test]
fn statement_cache_toggles_and_is_saved() {
    let c = ConnectionConfig { statement_cache: false, ..ConnectionConfig::test_db() };
    let mut f = ProfileForm::from_profile(&c, String::new(), Some(0));
    assert!(!f.statement_cache);
    assert!(f.fields().iter().all(|x| *x != Field::StatementCache), "Basic does not show it");
    focus(&mut f, Field::StatementCache);
    assert_eq!(f.section, Section::Advanced);
    f.key(&key(KeyCode::Right));
    assert!(f.to_profile().statement_cache);
    f.key(&key(KeyCode::Char(' ')));
    assert!(!f.to_profile().statement_cache);
    f.key(&key(KeyCode::Left));
    let saved = f.to_profile();
    assert!(saved.statement_cache);
    assert_eq!((saved.host.as_str(), saved.port, saved.sslmode.as_str()), ("127.0.0.1", 55432, "disable"));
    assert!(ProfileForm::new_profile().statement_cache, "on for a new profile");
}

/// MySQL's server key file and key retrieval (Advanced, MySQL only): the profile's values,
/// edited and saved; an empty key file is none. A PostgreSQL profile does not show them.
#[test]
fn mysql_key_options_are_edited_and_saved() {
    let my = ConnectionConfig {
        driver: "mysql".into(),
        port: 3306,
        server_public_key_file: Some("~/db.pem".into()),
        ..ConnectionConfig::test_db()
    };
    let mut f = ProfileForm::from_profile(&my, String::new(), Some(0));
    f.open_section(Section::Advanced);
    // After the TLS settings, which both drivers have.
    assert_eq!(
        f.fields()[..6],
        [Field::SslMode, Field::TlsCa, Field::TlsCert, Field::TlsKey, Field::ServerKey, Field::KeyRetrieval]
    );
    assert_eq!(f.server_key.text(), "~/db.pem");
    focus(&mut f, Field::ServerKey);
    clear(&mut f);
    typ(&mut f, " /keys/prod.pem ");
    focus(&mut f, Field::KeyRetrieval);
    f.key(&key(KeyCode::Right));
    assert!(f.to_profile().allow_public_key_retrieval);
    f.key(&key(KeyCode::Char(' ')));
    assert!(!f.to_profile().allow_public_key_retrieval);
    f.key(&key(KeyCode::Left));
    let saved = f.to_profile();
    assert_eq!(
        (saved.server_public_key_file.as_deref(), saved.allow_public_key_retrieval),
        (Some("/keys/prod.pem"), true)
    );
    focus(&mut f, Field::ServerKey);
    clear(&mut f);
    assert_eq!(f.to_profile().server_public_key_file, None);
    let mut pg = ProfileForm::from_profile(&ConnectionConfig::test_db(), String::new(), Some(0));
    pg.open_section(Section::Advanced);
    assert!(pg.fields().iter().all(|f| !matches!(f, Field::ServerKey | Field::KeyRetrieval)));
    let new = ProfileForm::new_profile().to_profile();
    assert_eq!((new.server_public_key_file, new.allow_public_key_retrieval), (None, false));
}

/// The server key file must be absolute or under `~/` (a relative one would depend on the
/// directory datarig was started in): another path is an error at once, next to the field.
#[test]
fn the_server_key_file_must_be_absolute_or_under_home() {
    let my = ConnectionConfig { driver: "mysql".into(), port: 3306, ..ConnectionConfig::test_db() };
    let mut f = ProfileForm::from_profile(&my, String::new(), Some(0));
    focus(&mut f, Field::ServerKey);
    let key_errors = |f: &ProfileForm| -> Vec<FieldError> {
        f.errors(|_| false).into_iter().filter(|(field, _)| *field == Field::ServerKey).map(|(_, e)| e).collect()
    };
    for (path, ok) in
        [("keys/x.pem", false), ("./k.pem", false), ("~k.pem", false), ("/k.pem", true), ("~/k.pem", true)]
    {
        clear(&mut f);
        typ(&mut f, path);
        let expected = if ok { vec![] } else { vec![FieldError::AbsolutePath] };
        assert_eq!(key_errors(&f), expected, "{path}");
    }
    clear(&mut f);
    assert!(key_errors(&f).is_empty(), "none is fine");
}

/// The SSH section: off shows the switch only; on, the fields follow the way
/// to log in and the secret's source; a profile gets tunnel settings only once turned on, and
/// keeps them when turned off again.
#[test]
fn the_ssh_section_follows_the_tunnel_settings() {
    let mut f = ProfileForm::from_profile(&ConnectionConfig::test_db(), String::new(), Some(0));
    focus(&mut f, Field::SshEnabled);
    assert_eq!(f.section, Section::Ssh);
    assert_eq!(f.fields(), [&[Field::SshEnabled][..], &BUTTONS].concat());
    assert_eq!(f.to_profile().ssh, None, "never set up");
    // A list to pick from: `Enter` asks for it; the arrows and Space do not step the value.
    assert_eq!(f.key(&key(KeyCode::Enter)), FormOutcome::Choose(Field::SshEnabled));
    for code in [KeyCode::Right, KeyCode::Left, KeyCode::Char(' ')] {
        f.key(&key(code));
        assert_eq!(f.ssh_choice(), SshChoice::Off, "{code:?}");
    }
    f.set_ssh_choice(SshChoice::Inline);
    assert!(f.ssh_enabled);
    let with = |f: &ProfileForm| f.ssh_fields();
    assert_eq!(
        with(&f),
        [
            Field::SshEnabled,
            Field::SshHost,
            Field::SshPort,
            Field::SshUser,
            Field::SshAuth,
            Field::SshKeyFile,
            Field::SshSource,
            Field::SshSecret,
            Field::SshKeepalive,
            Field::SshTimeout
        ]
    );
    // The agent has no secret and no key file.
    focus(&mut f, Field::SshAuth);
    f.key(&key(KeyCode::Right));
    f.key(&key(KeyCode::Right));
    assert_eq!(f.ssh_auth, SshAuth::Agent);
    assert!(!with(&f).contains(&Field::SshKeyFile) && !with(&f).contains(&Field::SshSource));
    // A password from a command.
    f.key(&key(KeyCode::Left));
    assert_eq!(f.ssh_auth, SshAuth::Password);
    focus(&mut f, Field::SshSource);
    f.key(&key(KeyCode::Right));
    f.key(&key(KeyCode::Right));
    assert_eq!(f.ssh_source, SourceKind::Command);
    assert!(with(&f).contains(&Field::SshCommand) && !with(&f).contains(&Field::SshSecret));
    // Required once saving was tried; bad numbers at once.
    f.attempted = true;
    let errors = f.errors(|_| false);
    for field in [Field::SshHost, Field::SshUser, Field::SshCommand] {
        assert!(errors.contains(&(field, FieldError::Required)), "{field:?}: {errors:?}");
    }
    focus(&mut f, Field::SshTimeout);
    typ(&mut f, "ten");
    assert!(f.errors(|_| false).contains(&(Field::SshTimeout, FieldError::Seconds)));
    clear(&mut f);
    focus(&mut f, Field::SshHost);
    typ(&mut f, "bastion.example.com");
    focus(&mut f, Field::SshUser);
    typ(&mut f, "ec2-user");
    focus(&mut f, Field::SshCommand);
    typ(&mut f, "pass show bastion");
    assert!(f.errors(|_| false).is_empty(), "{:?}", f.errors(|_| false));
    let ssh = f.to_profile().ssh.expect("on");
    assert_eq!((ssh.host.as_str(), ssh.user.as_str(), ssh.port), ("bastion.example.com", "ec2-user", 22));
    assert_eq!(ssh.source(), PasswordSource::Command("pass show bastion".into()));
    // Saved, then turned off in the form: kept, off. (Turned on and off before a save: none.)
    let saved = f.to_profile();
    f.set_ssh_choice(SshChoice::Off);
    assert_eq!(f.to_profile().ssh, None);
    let mut again = ProfileForm::from_profile(&saved, String::new(), Some(0));
    again.set_ssh_choice(SshChoice::Off);
    let off = again.to_profile().ssh.expect("kept");
    assert!(!off.enabled && off.host == "bastion.example.com");
}

/// A secret typed in the SSH section is only for a source that stores it.
#[test]
fn only_a_storing_source_takes_a_typed_tunnel_secret() {
    let c = ConnectionConfig {
        ssh: Some(datarig_core::profile::ssh::SshSettings {
            enabled: true,
            host: "b".into(),
            user: "u".into(),
            key_file: Some("~/.ssh/k.pem".into()),
            ..Default::default()
        }),
        ..ConnectionConfig::test_db()
    };
    let mut f = ProfileForm::from_profile(&c, String::new(), Some(0));
    assert_eq!(f.ssh_typed_secret(), None);
    focus(&mut f, Field::SshSecret);
    typ(&mut f, "passphrase");
    assert_eq!(f.ssh_typed_secret().as_deref(), Some("passphrase"));
    focus(&mut f, Field::SshSource);
    for _ in 0..4 {
        f.key(&key(KeyCode::Right));
    }
    assert_eq!(f.ssh_source, SourceKind::Prompt);
    assert_eq!(f.ssh_typed_secret(), None);
}

/// A profile without a TLS mode shows the mode it connects with, which follows the server key
/// file (a MySQL profile that pins one stays unencrypted), and keeps no mode when saved; a mode
/// picked is kept as picked. A MySQL profile with a stricter libpq spelling shows, and saves, the
/// MySQL mode it means.
#[test]
fn a_profile_without_a_tls_mode_shows_and_keeps_the_one_it_connects_with() {
    use datarig_core::tls::TlsMode;
    let my = ConnectionConfig { driver: "mysql".into(), port: 3306, ..ConnectionConfig::default() };
    let mut f = ProfileForm::from_profile(&my, String::new(), Some(0));
    assert_eq!(f.tls_mode(), TlsMode::Prefer);
    focus(&mut f, Field::ServerKey);
    typ(&mut f, "/keys/db.pem");
    assert_eq!(f.tls_mode(), TlsMode::Disable, "a pinned key keeps its unencrypted login");
    assert_eq!(f.to_profile().sslmode, "", "still no mode");
    clear(&mut f);
    assert_eq!(f.tls_mode(), TlsMode::Prefer);
    f.pick(Field::SslMode, TlsMode::Require.index());
    focus(&mut f, Field::ServerKey);
    typ(&mut f, "/keys/db.pem");
    assert_eq!((f.tls_mode(), f.to_profile().sslmode.as_str()), (TlsMode::Require, "REQUIRED"));
    for (written, shown, saved) in
        [("verify-full", TlsMode::VerifyFull, "VERIFY_IDENTITY"), ("require", TlsMode::Require, "REQUIRED")]
    {
        let c = ConnectionConfig { sslmode: written.into(), ..my.clone() };
        let f = ProfileForm::from_profile(&c, String::new(), Some(0));
        assert_eq!((f.tls_mode(), f.to_profile().sslmode.as_str()), (shown, saved), "{written}");
    }
    // The legacy `prefer` a MySQL profile carries is no mode: saved as none.
    let legacy = ConnectionConfig { sslmode: "prefer".into(), ..my.clone() };
    let f = ProfileForm::from_profile(&legacy, String::new(), Some(0));
    assert_eq!((f.tls_mode(), f.to_profile().sslmode.as_str()), (TlsMode::Prefer, ""));
}

/// The fields each driver row shows in the Basic and Advanced sections, and those of a name no
/// engine serves (it opens on the first row).
#[test]
fn the_form_shows_each_engines_fields() {
    use std::fmt::Write as _;
    let mut got = String::new();
    for name in DRIVERS.iter().map(|d| d.0) {
        let c = ConnectionConfig { driver: name.into(), ..ConnectionConfig::test_db() };
        let mut f = ProfileForm::from_profile(&c, String::new(), None);
        for section in [Section::Basic, Section::Advanced] {
            f.section = section;
            let _ = writeln!(got, "{name} {section:?}: {:?}", f.fields());
        }
    }
    let basic = "[Driver, Name, Host, Port, User, Source, Password, Database, Dsn, Test, Save, Cancel]";
    let pg = "[SslMode, TlsCa, TlsCert, TlsKey, StatementCache, Environment, SessionPreset, SessionSql, Color, Icon, \
              Folder, Test, Save, Cancel]";
    let my = "[SslMode, TlsCa, TlsCert, TlsKey, ServerKey, KeyRetrieval, Environment, SessionPreset, SessionSql, Color, \
              Icon, Folder, Test, Save, Cancel]";
    let server = |name: &str, advanced: &str| format!("{name} Basic: {basic}\n{name} Advanced: {advanced}\n");
    let want: String = [
        server("postgres", pg),
        server("mysql", my),
        server("mariadb", my),
        "sqlite Basic: [Driver, Name, Path, Test, Save, Cancel]\n".to_string(),
        "sqlite Advanced: [Environment, SessionPreset, SessionSql, Color, Icon, Folder, Test, Save, Cancel]\n"
            .to_string(),
        server(
            "sqlserver",
            "[SslMode, TlsCa, TlsCert, TlsKey, Environment, SessionPreset, SessionSql, Color, Icon, Folder, Test, \
             Save, Cancel]",
        ),
        "mongodb Basic: [Driver, Name, MongoSrv, Host, Port, User, Source, Password, Database, MongoAppName, Dsn, Test, \
         Save, Cancel]\n"
            .to_string(),
        "mongodb Advanced: [SslMode, TlsCa, TlsCert, TlsKey, MongoAuthSource, MongoReplicaSet, Environment, Color, \
         Icon, Folder, Test, Save, Cancel]\n"
            .to_string(),
        server("redis", pg),
        server("elasticsearch", pg),
    ]
    .concat();
    assert_eq!(got, want);
}

/// A new profile starts on the first driver row, the only one enabled before the app says which
/// it has, with TLS preferred.
#[test]
fn a_new_profile_starts_in_prefer() {
    let f = ProfileForm::new_profile();
    assert_eq!(f.driver, 0);
    assert_eq!(f.drivers_enabled, [true, false, false, false, false, false, false, false]);
    assert_eq!(f.tls_mode(), TlsMode::Prefer);
    assert_eq!(f.to_profile().sslmode, "prefer");
}

/// A `mariadb` profile opens on a MariaDB row of its own, with MariaDB's icon, and is saved
/// with its key.
#[test]
fn the_form_shows_a_mariadb_row_and_keeps_the_key() {
    for key in ["mariadb", "MariaDB"] {
        let c = ConnectionConfig { driver: key.into(), ..ConnectionConfig::test_db() };
        let f = ProfileForm::from_profile(&c, String::new(), None);
        assert_eq!(DRIVERS[f.driver], ("mariadb", "MariaDB"), "{key}");
        assert_eq!(f.to_profile().driver, key);
    }
    assert_eq!(crate::icons::for_driver("mariadb"), "\u{e828}", "nf-dev-mariadb");
}

/// A SQLite profile names its file: the form shows it, has no SSH section (`Ctrl+N` goes from
/// Basic to Advanced and back), and saves the path with nothing of a server.
#[test]
fn a_sqlite_form_has_its_file_and_no_ssh_section() {
    let c =
        ConnectionConfig { driver: "sqlite".into(), path: Some("/data/shop.db".into()), ..ConnectionConfig::test_db() };
    let mut f = ProfileForm::from_profile(&c, String::new(), Some(0));
    assert_eq!(DRIVERS[f.driver], ("sqlite", "SQLite"));
    assert_eq!(f.path.text(), "/data/shop.db");
    assert_eq!(f.sections(), [Section::Basic, Section::Advanced]);
    f.key(&KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(f.section, Section::Advanced);
    f.key(&KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(f.section, Section::Basic);
    f.open_section(Section::Ssh);
    assert_eq!(f.section, Section::Basic, "no SSH section to open");
    let saved = f.to_profile();
    assert_eq!(saved.path.as_deref(), Some("/data/shop.db"));
    assert_eq!((saved.host.as_str(), saved.user.as_str(), saved.database.as_str()), ("", "", ""));
    assert_eq!((saved.sslmode.as_str(), saved.ssh.is_none(), saved.tunnel.is_none()), ("", true, true));
    assert_eq!(saved.password_source, None);
    assert!(!f.unencrypted());
    // A server's profile never keeps a path.
    let pg = ConnectionConfig { driver: "postgres".into(), ..c };
    assert_eq!(ProfileForm::from_profile(&pg, String::new(), Some(0)).to_profile().path, None);
}

/// The file's path is required, absolute, not a `file:` URI and not longer than SQLite opens
/// (Unix), each said on the field; blanks around it are trimmed.
#[test]
fn a_sqlite_path_is_checked_on_the_form() {
    let c = ConnectionConfig { name: "f".into(), driver: "sqlite".into(), ..ConnectionConfig::default() };
    let mut f = ProfileForm::from_profile(&c, String::new(), None);
    let path_error = |f: &ProfileForm| f.errors(|_| false).into_iter().find(|(field, _)| *field == Field::Path);
    assert_eq!(path_error(&f), None, "not yet attempted");
    f.attempted = true;
    assert_eq!(path_error(&f), Some((Field::Path, FieldError::Required)));
    for (text, want) in [
        ("shop.db", Some(FieldError::FileRelative)),
        ("~/shop.db", Some(FieldError::FileRelative)),
        ("file:/data/shop.db", Some(FieldError::FileUri)),
    ] {
        f.path.set(text);
        assert_eq!(path_error(&f), want.map(|e| (Field::Path, e)), "{text}");
    }
    #[cfg(unix)]
    {
        let max = datarig_core::profile::file::MAX_PATH_BYTES;
        f.path.set(&format!("/{}", "d".repeat(max - 1)));
        assert_eq!(path_error(&f), None);
        f.path.set(&format!("/{}", "d".repeat(max)));
        assert_eq!(path_error(&f), Some((Field::Path, FieldError::FileTooLong)));
        f.path.set("  /data/shop.db ");
    }
    #[cfg(windows)]
    f.path.set(r"  C:\data\shop.db ");
    assert_eq!(f.errors(|_| false), Vec::new());
    assert!(f.to_profile().path.is_some_and(|p| p.ends_with("shop.db") && !p.starts_with(' ')));
}

/// A SQL Server profile: its form row (for both its names), its URL read both ways (`mssql://`
/// as `sqlserver://`), the TLS mode it connects with when none is set, and its icon.
#[test]
fn the_form_shows_a_sql_server_row_and_reads_its_url() {
    for key in ["sqlserver", "mssql"] {
        let c = ConnectionConfig { driver: key.into(), ..ConnectionConfig::test_db() };
        let f = ProfileForm::from_profile(&c, String::new(), None);
        assert_eq!(DRIVERS[f.driver], ("sqlserver", "SQL Server"), "{key}");
        assert_eq!(f.to_profile().driver, key);
    }
    let mut f = ProfileForm::new_profile();
    // The app has every driver of the list's first six rows (the form is told which).
    f.drivers_enabled = std::array::from_fn(|i| i < 6);
    f.set_dsn("mssql://sa@db.example:1444/shop", |_| false);
    assert_eq!(DRIVERS[f.driver].0, "sqlserver");
    assert_eq!((f.host.text(), f.port.text(), f.database.text(), f.user.text()), ("db.example", "1444", "shop", "sa"));
    // A field changed writes the URL again, in the engine's own scheme and with no parameters
    // (TLS is a field).
    focus(&mut f, Field::Port);
    clear(&mut f);
    typ(&mut f, "1445");
    assert_eq!(f.dsn.text(), "sqlserver://sa@db.example:1445/shop");
    assert_eq!(f.tls_mode(), TlsMode::Prefer, "the login encrypted whatever the server answers");
    let p = f.to_profile();
    assert_eq!(
        (p.driver.as_str(), p.host.as_str(), p.port, p.database.as_str()),
        ("sqlserver", "db.example", 1445, "shop")
    );
    assert_eq!(crate::icons::for_driver("sqlserver"), "\u{e82e}", "nf-dev-microsoftsqlserver");
    assert_eq!(crate::icons::for_driver("mssql"), "\u{e82e}");
}

/// A MongoDB profile: row selection, hidden Startup SQL fields, `Prefer` rejected in TLS cycling
/// and direct picks, blank user allowed for unauthenticated replica sets, and icon.
#[test]
fn the_form_handles_mongodb_tls_startup_sql_and_blank_user() {
    for key in ["mongodb", "mongo"] {
        let c = ConnectionConfig { driver: key.into(), ..ConnectionConfig::default() };
        let f = ProfileForm::from_profile(&c, String::new(), None);
        assert_eq!(DRIVERS[f.driver], ("mongodb", "MongoDB"), "{key}");
        assert_eq!(f.to_profile().driver, key);
    }
    // Switching a new profile (which starts in Postgres `prefer`) to MongoDB drops `prefer`.
    let mut f = ProfileForm::new_profile();
    f.drivers_enabled = std::array::from_fn(|i| i < 6);
    f.pick(Field::Driver, 5);
    assert_eq!(DRIVERS[f.driver].0, "mongodb");
    assert_eq!(f.port.text(), "27017");
    assert_eq!(f.tls_mode(), TlsMode::Disable, "MongoDB never keeps Postgres prefer");

    // Startup SQL fields are hidden on MongoDB.
    f.section = Section::Advanced;
    let adv = f.fields();
    assert!(!adv.contains(&Field::SessionPreset));
    assert!(!adv.contains(&Field::SessionSql));

    // Cycling SSL mode skips `Prefer`, and `pick(SslMode, Prefer)` is ignored.
    f.pick(Field::SslMode, TlsMode::Prefer.index());
    assert_eq!(f.tls_mode(), TlsMode::Disable);
    focus(&mut f, Field::SslMode);
    f.key(&KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(f.tls_mode(), TlsMode::Require);
    f.key(&KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(f.tls_mode(), TlsMode::Disable);

    // Unauthenticated local replica set: blank User is allowed on MongoDB.
    f.name.set("local-rs");
    f.host.set("127.0.0.1");
    f.port.set("57019");
    f.user.set("");
    f.attempted = true;
    assert_eq!(f.errors(|_| false), Vec::new());
    assert_eq!(crate::icons::for_driver("mongodb"), "\u{e7a4}", "nf-dev-mongodb");
    assert_eq!(crate::icons::for_driver("mongo"), "\u{e7a4}");
}

/// MongoDB `mongodb+srv://`, multi-host seedlists, and query parameters (`authSource`,
/// `replicaSet`, `directConnection`, `loadBalanced`, `tls`) survive form round-trips without
/// leaking passwords into `dsn`.
#[test]
fn mongodb_uris_preserve_srv_multihost_and_params_round_trip() {
    // 1. Atlas mongodb+srv:// URI: blank port allowed, defaults TLS to verify-full, strips password.
    let mut f = ProfileForm::new_profile();
    f.drivers_enabled = std::array::from_fn(|i| i < 6);
    f.set_dsn(
        "mongodb+srv://atlas_user:s3cr3t@cluster0.example.mongodb.net/shop?authSource=admin&retryWrites=true",
        |_| false,
    );
    assert_eq!(f.dsn_problem, None);
    assert_eq!(DRIVERS[f.driver].0, "mongodb");
    assert_eq!(f.host.text(), "cluster0.example.mongodb.net");
    assert_eq!(f.port.text(), "", "SRV URIs forbid ports");
    assert_eq!(f.user.text(), "atlas_user");
    assert_eq!(f.password.text(), "s3cr3t");
    assert_eq!(f.database.text(), "shop");
    assert_eq!(f.tls_mode(), TlsMode::VerifyFull);
    assert!(!f.dsn.text().contains("s3cr3t"), "password stripped from DSN");
    assert_eq!(
        f.dsn.text(),
        "mongodb+srv://atlas_user@cluster0.example.mongodb.net/shop?authSource=admin&retryWrites=true"
    );
    f.attempted = true;
    assert_eq!(f.errors(|_| false), Vec::new(), "blank port is valid for mongodb+srv://");

    let saved = f.to_profile();
    assert_eq!(
        saved.dsn.as_deref(),
        Some("mongodb+srv://atlas_user@cluster0.example.mongodb.net/shop?authSource=admin&retryWrites=true")
    );
    assert_eq!(saved.tls().unwrap().mode, TlsMode::VerifyFull);

    // Reopen saved profile: edited() stays false and round-trip is identical.
    let mut reopened = ProfileForm::from_profile(&saved, "s3cr3t".into(), Some(0));
    reopened.mark_opened();
    assert!(!reopened.edited());
    assert_eq!(reopened.port.text(), "");
    assert_eq!(reopened.tls_mode(), TlsMode::VerifyFull);
    assert_eq!(reopened.to_profile().dsn, saved.dsn);

    // 2. Multi-host replica set URI with query params.
    let mut f2 = ProfileForm::new_profile();
    f2.drivers_enabled = std::array::from_fn(|i| i < 6);
    f2.set_dsn(
        "mongodb://app:pw@h1.example:27017,h2.example:27018/shop?replicaSet=rs0&authSource=admin&tls=true",
        |_| false,
    );
    assert_eq!(f2.dsn_problem, None);
    assert_eq!(f2.host.text(), "h1.example");
    assert_eq!(f2.port.text(), "27017");
    assert_eq!(f2.password.text(), "pw");
    assert_eq!(f2.tls_mode(), TlsMode::VerifyFull);
    assert_eq!(
        f2.dsn.text(),
        "mongodb://app@h1.example:27017,h2.example:27018/shop?replicaSet=rs0&authSource=admin&tls=true"
    );

    // Editing database keeps multi-host and query params intact.
    focus(&mut f2, Field::Database);
    clear(&mut f2);
    typ(&mut f2, "analytics");
    assert_eq!(
        f2.dsn.text(),
        "mongodb://app@h1.example:27017,h2.example:27018/analytics?replicaSet=rs0&authSource=admin&tls=true"
    );
    let saved2 = f2.to_profile();
    assert_eq!(
        saved2.dsn.as_deref(),
        Some("mongodb://app@h1.example:27017,h2.example:27018/analytics?replicaSet=rs0&authSource=admin&tls=true")
    );
    assert_eq!(saved2.tls().unwrap().mode, TlsMode::VerifyFull);

    // Changing SSL mode to disable strips conflicting `tls=true` so `ConnectionConfig::tls()` agrees.
    f2.pick(Field::SslMode, TlsMode::Disable.index());
    let saved3 = f2.to_profile();
    assert_eq!(
        saved3.dsn.as_deref(),
        Some("mongodb://app@h1.example:27017,h2.example:27018/analytics?replicaSet=rs0&authSource=admin")
    );
    assert_eq!(saved3.tls().unwrap().mode, TlsMode::Disable);
}

/// Registering a MongoDB Atlas connection purely via form controls: toggling `Connection` to
/// `Atlas / SRV` hides `Port`, enables `verify-full` TLS, and keeps `App name`, `Auth source`,
/// and `Replica set` in two-way sync with `mongodb+srv://...` DSNs.
#[test]
fn mongodb_atlas_srv_toggle_and_uri_fields_work_end_to_end() {
    let mut f = ProfileForm::new_profile();
    f.drivers_enabled = std::array::from_fn(|i| i < 6);
    f.pick(Field::Driver, 5);
    assert!(!f.mongo_srv());
    assert!(f.fields().contains(&Field::Port));
    assert!(f.fields().contains(&Field::MongoSrv));
    assert!(f.fields().contains(&Field::MongoAppName));

    // Toggle Connection to Atlas / SRV: Port hides, TLS switches to verify-full, DSN uses mongodb+srv://.
    focus(&mut f, Field::MongoSrv);
    f.key(&key(KeyCode::Right));
    assert!(f.mongo_srv());
    assert!(!f.fields().contains(&Field::Port), "Port must be hidden in Atlas / SRV mode");
    assert_eq!(f.port.text(), "");
    assert_eq!(f.tls_mode(), TlsMode::VerifyFull);

    // Fill Atlas fields: mongodb+srv://{user}:{pw}@{host}/{db}?appName={app}
    focus(&mut f, Field::Name);
    typ(&mut f, "prod-atlas");
    focus(&mut f, Field::Host);
    clear(&mut f);
    typ(&mut f, "cluster0.abcde.mongodb.net");
    focus(&mut f, Field::User);
    typ(&mut f, "app_user");
    focus(&mut f, Field::Password);
    typ(&mut f, "s3cr3t");
    focus(&mut f, Field::Database);
    typ(&mut f, "prod_db");
    focus(&mut f, Field::MongoAppName);
    typ(&mut f, "MyProdApp");

    assert_eq!(f.dsn.text(), "mongodb+srv://app_user@cluster0.abcde.mongodb.net/prod_db?appName=MyProdApp");
    f.attempted = true;
    assert_eq!(f.errors(|_| false), Vec::new());

    // Advanced MongoDB fields sync into the same URI.
    focus(&mut f, Field::MongoAuthSource);
    typ(&mut f, "admin");
    focus(&mut f, Field::MongoReplicaSet);
    typ(&mut f, "atlas-123-shard-0");
    assert_eq!(
        f.dsn.text(),
        "mongodb+srv://app_user@cluster0.abcde.mongodb.net/prod_db?appName=MyProdApp&authSource=admin&replicaSet=atlas-123-shard-0"
    );

    // Save & reopen round-trip.
    let saved = f.to_profile();
    assert_eq!(saved.tls().unwrap().mode, TlsMode::VerifyFull);
    assert_eq!(
        saved.dsn.as_deref(),
        Some(
            "mongodb+srv://app_user@cluster0.abcde.mongodb.net/prod_db?appName=MyProdApp&authSource=admin&replicaSet=atlas-123-shard-0"
        )
    );
    let mut reopened = ProfileForm::from_profile(&saved, "s3cr3t".into(), Some(0));
    reopened.mark_opened();
    assert!(!reopened.edited());
    assert!(reopened.mongo_srv());
    assert_eq!(reopened.mongo_app_name.text(), "MyProdApp");
    assert_eq!(reopened.mongo_auth_source.text(), "admin");
    assert_eq!(reopened.mongo_replica_set.text(), "atlas-123-shard-0");
    assert!(!reopened.fields().contains(&Field::Port));

    // Toggle back to Standard: Port returns to 27017 and scheme becomes mongodb://.
    focus(&mut reopened, Field::MongoSrv);
    reopened.key(&key(KeyCode::Char(' ')));
    assert!(!reopened.mongo_srv());
    assert!(reopened.fields().contains(&Field::Port));
    assert_eq!(reopened.port.text(), "27017");
    assert!(reopened.dsn.text().starts_with("mongodb://app_user@cluster0.abcde.mongodb.net:27017/prod_db"));
}

/// Pasting a full `mongodb+srv://` URL into the pre-filled DSN or Host field replaces the default
/// URL cleanly instead of appending onto it, and inline SRV / appName validation catches bad inputs.
#[test]
fn pasting_atlas_url_into_dsn_or_host_replaces_and_validates() {
    for target_field in [Field::Dsn, Field::Host] {
        let mut f = ProfileForm::new_profile();
        f.drivers_enabled = std::array::from_fn(|i| i < 6);
        assert!(f.dsn.text().starts_with("postgres://"), "pre-filled default DSN");
        focus(&mut f, target_field);
        f.paste("mongodb+srv://alice:p%40ss@cluster0.xyz.mongodb.net/orders?appName=WebApi");
        assert_eq!(f.dsn_problem, None, "field={target_field:?}");
        assert_eq!(DRIVERS[f.driver].0, "mongodb");
        assert!(f.mongo_srv());
        assert_eq!(f.host.text(), "cluster0.xyz.mongodb.net");
        assert_eq!(f.port.text(), "");
        assert_eq!(f.user.text(), "alice");
        assert_eq!(f.password.text(), "p@ss");
        assert_eq!(f.database.text(), "orders");
        assert_eq!(f.mongo_app_name.text(), "WebApi");
        assert_eq!(f.tls_mode(), TlsMode::VerifyFull);
        assert_eq!(f.dsn.text(), "mongodb+srv://alice@cluster0.xyz.mongodb.net/orders?appName=WebApi");
    }

    // Inline validation: invalid SRV host (< 3 labels), SSH+SRV conflict, and >128-byte appName.
    let mut f = ProfileForm::new_profile();
    f.drivers_enabled = std::array::from_fn(|i| i < 6);
    f.pick(Field::Driver, 5);
    f.name.set("bad-atlas");
    focus(&mut f, Field::MongoSrv);
    f.key(&key(KeyCode::Right));
    f.host.set("localhost");
    f.ssh_enabled = true;
    f.mongo_app_name.set(&"a".repeat(129));
    let errs = f.errors(|_| false);
    assert!(errs.contains(&(Field::Host, FieldError::SrvHost)), "{errs:?}");
    assert!(errs.contains(&(Field::MongoSrv, FieldError::SrvSsh)), "{errs:?}");
    assert!(errs.contains(&(Field::MongoAppName, FieldError::AppNameTooLong)), "{errs:?}");
}
