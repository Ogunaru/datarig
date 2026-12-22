//! The lists to pick from with a typed filter ([`ListPicker`]) as dialogs, each for a field of
//! the export dialog ([`super::export_form`]) or of the profile form: the SSH tunnel, the environment and the fields with a few fixed values
//! (the driver, the SSL mode, the password's storage, the bastion login and its secret's
//! storage), each value with what it means. `Enter` on the field (or a click on its value)
//! lists what it can be. The tunnel's and the environment's lists end, when the config file can
//! be written, with an entry that makes a new one ("New SSH tunnel…", "New environment…"),
//! which opens its form over the profile form; once that is saved, the profile form comes back
//! with the new one picked (cancelled: as it was).
//!
//! The SSH tunnel's list has no tunnel, the tunnel presets and the profile's own tunnel. The
//! environment's has the default rules, each environment (its color, badge and rules), the
//! name the profile has when no environment has it, and while there is no environment the
//! presets (`dev`, `test`, `staging`, `prod`): a preset picked is written with the profile.
//!
//! A profile's session preset list has its environment's (named), none (even when its
//! environment maps one), and the presets of its database; an environment's has none and the
//! presets of that field's database. Each ends with "New session preset…", whose form comes back
//! with the new preset picked.

use super::profiles::{DRIVERS, EnvChoice, Field, FormKind, SessionChoice, SshChoice, source_choice, ssh_auth_choice};
use super::*;
use crate::theme;
use crate::widgets::list_picker::{Entry, ListPicker, Outcome};
use datarig_core::policy::{self, Environment};
use datarig_core::profile::dsn::Scheme;
use datarig_core::profile::ssh::SshAuth;
use datarig_core::secret::SourceKind;
use datarig_core::tls::TlsMode;

/// A list to pick from, by what it picks (a pick goes to the profile form of profile `form`
/// only).
pub enum Picker {
    /// The SSH tunnel.
    Tunnel { form: ProfileId, list: ListPicker<SshChoice> },
    /// The environment.
    Environment { form: ProfileId, list: ListPicker<EnvChoice> },
    /// A field with a few fixed values ([`Field::is_choice`]) of the form `form` names: the
    /// value's index.
    Choice { form: (FormKind, ProfileId), field: Field, list: ListPicker<usize> },
    /// A choice field of the export dialog: the value's index in its list.
    Export { field: super::export_form::ExportField, list: ListPicker<usize> },
    /// The connected profile a session preset's test runs on.
    SessionTest { preset: Box<datarig_core::profile::session::SessionPreset>, list: ListPicker<ProfileId> },
    /// A session preset field of the form `form` names (a profile's, an environment's).
    Session { form: (FormKind, ProfileId), field: Field, list: ListPicker<SessionChoice> },
    /// The value of cells `cells` (of one column) of result `result` in tab `tab`: an enum's
    /// labels or a boolean's values, NULL and DEFAULT when the column takes them.
    CellValue {
        tab: TabId,
        result: u64,
        cells: Vec<(super::edit::RowAt, usize)>,
        list: ListPicker<datarig_core::edit::Value>,
    },
    /// The filters table tab `tab` ran before on table `key` (`items`), by index.
    FilterHistory {
        tab: TabId,
        key: datarig_core::filter_history::TableKey,
        items: Vec<datarig_core::filter_history::Entry>,
        list: ListPicker<usize>,
    },
}

/// `$body` with the list of whichever picker `$p` is, as `$list`.
macro_rules! with_list {
    ($p:expr, $list:ident => $body:expr) => {
        match $p {
            Picker::Tunnel { $list, .. } => $body,
            Picker::Environment { $list, .. } => $body,
            Picker::Choice { $list, .. } => $body,
            Picker::Export { $list, .. } => $body,
            Picker::SessionTest { $list, .. } => $body,
            Picker::Session { $list, .. } => $body,
            Picker::CellValue { $list, .. } => $body,
            Picker::FilterHistory { $list, .. } => $body,
        }
    };
}

impl Picker {
    /// The SSH tunnel's list.
    pub fn tunnel(&self) -> Option<&ListPicker<SshChoice>> {
        match self {
            Picker::Tunnel { list, .. } => Some(list),
            _ => None,
        }
    }

    /// The environment's list.
    pub fn environment(&self) -> Option<&ListPicker<EnvChoice>> {
        match self {
            Picker::Environment { list, .. } => Some(list),
            _ => None,
        }
    }

    /// The list of a field with a few fixed values, and the field.
    pub fn choice(&self) -> Option<(Field, &ListPicker<usize>)> {
        match self {
            Picker::Choice { field, list, .. } => Some((*field, list)),
            _ => None,
        }
    }

    /// Its title.
    pub fn title(&self) -> Label {
        match self {
            Picker::Tunnel { .. } => Label::FormFieldSshEnabled,
            Picker::Environment { .. } => Label::FormFieldEnvironment,
            Picker::Choice { field, .. } => field.label(),
            Picker::Export { field, .. } => field.label(),
            Picker::SessionTest { .. } => Label::TestSessionPick,
            Picker::Session { field, .. } => field.label(),
            Picker::CellValue { .. } => Label::EditPickTitle,
            Picker::FilterHistory { .. } => Label::TableHistoryTitle,
        }
    }

    /// It came on top again ([`ListPicker::rearm`]).
    pub fn rearm(&mut self) {
        with_list!(self, list => list.rearm())
    }

    /// The pointer moved to (x, y) ([`ListPicker::pointer`]).
    fn pointer(&mut self, x: u16, y: u16) -> bool {
        with_list!(self, list => list.pointer(x, y))
    }

    /// Text pasted into its filter ([`ListPicker::paste`]).
    fn paste(&mut self, text: &str) {
        with_list!(self, list => list.paste(text))
    }

    /// Draw it ([`ListPicker::draw`]).
    pub(crate) fn draw(
        &mut self,
        area: Rect,
        buf: &mut ratatui::buffer::Buffer,
        texts: (&Localized, &Localized),
        notes: (&str, &str),
        top: bool,
        now: Instant,
    ) -> (u16, u16) {
        with_list!(self, list => list.draw(area, buf, texts, notes, top, now))
    }
}

impl App {
    /// `Enter` on the profile form's SSH tunnel: the list of what it can be, the current one
    /// selected.
    pub(super) fn open_tunnel_picker(&mut self) {
        let Some(f) = self.overlays.form().filter(|f| f.kind == FormKind::Profile) else { return };
        let i18n = &self.i18n;
        let entries = f
            .ssh_choices()
            .into_iter()
            .map(|c| {
                let (label, hint) = match &c {
                    SshChoice::Off => {
                        (i18n.label(Label::FormSshOff).to_string(), i18n.label(Label::FormSshOffHint).to_string())
                    }
                    SshChoice::Inline => {
                        let s = f.ssh_settings();
                        let hint = if s.host.trim().is_empty() { String::new() } else { Self::bastion_text(&s) };
                        (i18n.label(Label::FormSshOwn).to_string(), hint)
                    }
                    SshChoice::Preset(name) if f.new_preset.as_ref() == Some(name) => (
                        i18n.msg(&Msg::FormSshPresetNew { name: name.clone() }).to_string(),
                        Self::bastion_text(&f.ssh_settings()),
                    ),
                    SshChoice::Preset(name) => match f.presets.iter().find(|p| p.name == *name) {
                        Some(p) => (name.clone(), Self::bastion_text(&p.settings)),
                        None => {
                            (i18n.msg(&Msg::FormSshPresetMissing { name: name.clone() }).to_string(), String::new())
                        }
                    },
                };
                Entry::new(c, label, hint)
            })
            .collect();
        let new = self.config_writable().then(|| i18n.label(Label::FormSshPickerNew).to_string());
        let list = ListPicker::new(entries, new, Some(&f.ssh_choice()));
        let form = f.profile_id();
        self.overlays.push(Overlay::Picker(Picker::Tunnel { form, list }));
    }

    /// Keys of a list to pick from (`overlay.picker`, text input).
    pub(super) fn picker_key(&mut self, key: KeyEvent, repeat: bool) {
        match self.overlays.picker_mut() {
            Some(&mut Picker::Tunnel { form, ref mut list }) => {
                let out = list.key(&key, repeat);
                self.tunnel_picked(form, out);
            }
            Some(&mut Picker::Environment { form, ref mut list }) => {
                let out = list.key(&key, repeat);
                self.environment_picked(form, out);
            }
            Some(&mut Picker::Choice { form, field, ref mut list }) => {
                let out = list.key(&key, repeat);
                self.choice_picked(form, field, out);
            }
            Some(&mut Picker::Export { field, ref mut list }) => {
                let out = list.key(&key, repeat);
                self.export_choice_picked(field, out);
            }
            Some(Picker::SessionTest { list, .. }) => {
                let out = list.key(&key, repeat);
                self.session_test_picked(out);
            }
            Some(&mut Picker::Session { form, field, ref mut list }) => {
                let out = list.key(&key, repeat);
                self.session_picked(form, field, out);
            }
            Some(Picker::CellValue { list, .. }) => {
                let out = list.key(&key, repeat);
                self.cell_value_picked(out);
            }
            Some(Picker::FilterHistory { list, .. }) => {
                let out = list.key(&key, repeat);
                self.filter_history_picked(out);
            }
            None => {}
        }
    }

    /// Text pasted while a list to pick from has the keyboard: into its filter.
    pub(super) fn picker_paste(&mut self, text: &str) {
        if let Some(p) = self.overlays.picker_mut() {
            p.paste(text);
        }
    }

    /// The mouse on a list to pick from: a row is picked on the release over the row pressed.
    pub(super) fn picker_mouse(&mut self, m: MouseEvent) {
        let now = self.now();
        match self.overlays.picker_mut() {
            Some(&mut Picker::Tunnel { form, ref mut list }) => {
                let out = list.mouse(&m, now);
                self.tunnel_picked(form, out);
            }
            Some(&mut Picker::Environment { form, ref mut list }) => {
                let out = list.mouse(&m, now);
                self.environment_picked(form, out);
            }
            Some(&mut Picker::Choice { form, field, ref mut list }) => {
                let out = list.mouse(&m, now);
                self.choice_picked(form, field, out);
            }
            Some(&mut Picker::Export { field, ref mut list }) => {
                let out = list.mouse(&m, now);
                self.export_choice_picked(field, out);
            }
            Some(Picker::SessionTest { list, .. }) => {
                let out = list.mouse(&m, now);
                self.session_test_picked(out);
            }
            Some(&mut Picker::Session { form, field, ref mut list }) => {
                let out = list.mouse(&m, now);
                self.session_picked(form, field, out);
            }
            Some(Picker::CellValue { list, .. }) => {
                let out = list.mouse(&m, now);
                self.cell_value_picked(out);
            }
            Some(Picker::FilterHistory { list, .. }) => {
                let out = list.mouse(&m, now);
                self.filter_history_picked(out);
            }
            None => {}
        }
    }

    /// `Enter` on a session preset field (a profile's, an environment's): the list of what it can
    /// be, the current one selected.
    pub(super) fn open_session_picker(&mut self, field: Field) {
        let Some(f) = self.overlays.form() else { return };
        let i18n = &self.i18n;
        let dbms = f.session_field_dbms(field);
        // What the profile's environment maps for its database (the one picked in the form).
        let mapped = || {
            let rules = match f.picked_environment() {
                Some(e) => e.policy.session.clone(),
                None => self.policies.default_rules().session.clone(),
            };
            dbms.and_then(|d| rules.get(d).map(str::to_string))
        };
        let statements = |n: usize| match n {
            0 => i18n.label(Label::ExplorerSessionNone).to_string(),
            n => i18n.msg(&Msg::ExplorerSessionStatements { count: n as u64 }).to_string(),
        };
        let entries = f
            .session_choices(field)
            .into_iter()
            .map(|c| {
                let (label, hint) = match &c {
                    SessionChoice::Environment => {
                        let label = match mapped() {
                            Some(name) => i18n.msg(&Msg::PickerSessionEnvironment { name }).to_string(),
                            None => i18n.label(Label::PickerSessionEnvironmentNone).to_string(),
                        };
                        (label, i18n.label(Label::PickerSessionEnvironmentHint).to_string())
                    }
                    SessionChoice::Off => {
                        let hint = match field {
                            Field::EnvSessionPg | Field::EnvSessionMy => Label::PickerSessionEnvNoneHint,
                            _ => Label::PickerSessionNoneHint,
                        };
                        (i18n.label(Label::PickerSessionNone).to_string(), i18n.label(hint).to_string())
                    }
                    SessionChoice::Named(name) => match f.session_presets.iter().find(|p| p.name == *name) {
                        Some(p) => (name.clone(), statements(p.sql.len())),
                        None => (i18n.msg(&Msg::FormSessionMissing { name: name.clone() }).to_string(), String::new()),
                    },
                };
                Entry::new(c, label, hint)
            })
            .collect();
        let current = match field {
            Field::EnvSessionPg | Field::EnvSessionMy => dbms.map(|d| f.env_session_choice(d)),
            _ => Some(f.session_choice()),
        };
        let new = self.config_writable().then(|| i18n.label(Label::PickerSessionNew).to_string());
        // Wide enough for "Environment's (<name>)" next to its hint.
        let list = ListPicker::new(entries, new, current.as_ref()).with_max_width(72);
        let form = (f.kind, f.profile_id());
        self.overlays.push(Overlay::Picker(Picker::Session { form, field, list }));
    }

    /// What the session preset list of `field` of the form `form` names did: a pick sets that
    /// field; "New session preset…" puts the form aside under a new preset's form (for that
    /// field's database), which picks the preset once it is saved. Either only while that form is
    /// the dialog on top once the list closed.
    fn session_picked(&mut self, form: (FormKind, ProfileId), field: Field, out: Outcome<SessionChoice>) {
        if out == Outcome::Pending {
            return;
        }
        self.overlays.close(OverlayKind::Picker);
        let on_top = matches!(self.overlays.top(), Some(Overlay::ProfileForm(f)) if (f.kind, f.profile_id()) == form);
        if !on_top {
            return;
        }
        match out {
            Outcome::Picked(c) => {
                if let Some(f) = self.overlays.form_mut() {
                    f.set_session_choice(field, c);
                }
            }
            Outcome::New => {
                let Some(mut back) = self.overlays.take_form() else { return };
                self.cancel_test();
                back.parked_test = self.conn_test.take();
                back.session_new_for = Some(field);
                let dbms = back.session_field_dbms(field);
                self.open_session_form(None, false);
                if let Some(f) = self.overlays.form_mut() {
                    // The database the list was for: where the new preset starts, not a change.
                    if let Some(d) = dbms {
                        f.settle(|f| {
                            f.session_dbms = d;
                            f.session_sql.set_dbms(Some(d));
                        });
                    }
                    f.back_to = Some(back);
                }
            }
            _ => {}
        }
    }

    /// What the list of a session preset's test did: a pick runs the test on that profile.
    fn session_test_picked(&mut self, out: Outcome<ProfileId>) {
        if out == Outcome::Pending {
            return;
        }
        let preset = match self.overlays.picker_mut() {
            Some(Picker::SessionTest { preset, .. }) => (**preset).clone(),
            _ => return,
        };
        self.overlays.close(OverlayKind::Picker);
        if let Outcome::Picked(pid) = out {
            self.run_session_test(preset, pid);
        }
    }

    /// The pointer over a list to pick from: `true` when the row highlighted changed.
    pub(super) fn picker_hover(&mut self, m: MouseEvent) -> bool {
        self.overlays.picker_mut().is_some_and(|p| p.pointer(m.column, m.row))
    }

    /// The list closed with `out`: whether profile `form`'s form is the dialog on top again (a
    /// pick goes there only).
    fn picker_closed<T: PartialEq>(&mut self, form: ProfileId, out: &Outcome<T>) -> Option<bool> {
        if *out == Outcome::Pending {
            return None;
        }
        self.overlays.close(OverlayKind::Picker);
        Some(matches!(
            self.overlays.top(),
            Some(Overlay::ProfileForm(f)) if f.kind == FormKind::Profile && f.profile_id() == form
        ))
    }

    /// What the tunnel's list of profile `form`'s form did: a pick sets that form's tunnel;
    /// "New SSH tunnel…" puts that form aside under a new tunnel form. Either only while that
    /// form is the dialog on top once the list closed.
    fn tunnel_picked(&mut self, form: ProfileId, out: Outcome<SshChoice>) {
        let Some(on_top) = self.picker_closed(form, &out) else { return };
        match out {
            Outcome::Picked(c) if on_top => {
                if let Some(f) = self.overlays.form_mut() {
                    f.set_ssh_choice(c);
                }
            }
            Outcome::New if on_top => {
                let Some(mut back) = self.overlays.take_form() else { return };
                // A running test would ask its questions over the tunnel form: it stops.
                self.cancel_test();
                back.parked_test = self.conn_test.take();
                self.open_tunnel_form(None, false);
                if let Some(f) = self.overlays.form_mut() {
                    f.back_to = Some(back);
                }
            }
            _ => {}
        }
    }

    /// `Enter` on the profile form's environment: the list of what it can be, the current one
    /// selected.
    pub(super) fn open_environment_picker(&mut self) {
        let Some(f) = self.overlays.form().filter(|f| f.kind == FormKind::Profile) else { return };
        // The marks and badges are made here, outside a frame: in the app's theme.
        let _theme = theme::scope(self.theme.clone());
        let i18n = &self.i18n;
        let icons = self.icons_on();
        let tones = |prefix: Option<Label>, p: &datarig_core::policy::Policy| {
            let mut out: Vec<(String, super::environments::RuleTone)> = prefix
                .map(|l| (format!("{} · ", i18n.label(l)), super::environments::RuleTone::Dim))
                .into_iter()
                .collect();
            out.extend(super::environments::rules_tones(i18n, p, icons));
            out
        };
        let entry = |c: EnvChoice, e: Option<&Environment>, label: String, hint: String| {
            let mut out = Entry::new(c, label, hint);
            // The environment's chip in its color (circles with icons off).
            let (on, off) =
                if icons { (crate::icons::ENVIRONMENT_CHIP, crate::icons::ENVIRONMENT_CHIP) } else { ("●", "○") };
            out.mark = Some(match e.and_then(Environment::display_color) {
                Some(pc) => (format!("{on} "), theme::profile_color(pc)),
                None => (format!("{off} "), theme::cur().fg_muted),
            });
            out.badge = e.and_then(Self::badge_chip);
            out
        };
        let mut entries: Vec<Entry<EnvChoice>> = f
            .env_choices()
            .into_iter()
            .filter_map(|c| {
                Some(match &c {
                    EnvChoice::Default => {
                        let label = i18n.label(Label::EnvPickerDefault).to_string();
                        let hint = self.rules_hint(self.policies.default_rules());
                        let mut e = entry(c, None, label, hint);
                        e.hint_tones = tones(None, self.policies.default_rules());
                        e
                    }
                    EnvChoice::Named(name) => match f.environments.iter().find(|e| e.name == *name) {
                        Some(e) => {
                            let mut out = entry(c.clone(), Some(e), name.clone(), self.rules_hint(&e.policy));
                            out.hint_tones = tones(None, &e.policy);
                            out
                        }
                        None => {
                            let label = i18n.msg(&Msg::FormEnvMissing { name: name.clone() }).to_string();
                            let mut e = entry(c, None, label, i18n.label(Label::FormEnvMissingHint).to_string());
                            e.mark = Some(("✕ ".to_string(), theme::cur().error));
                            e
                        }
                    },
                    // Listed below, while there is no environment.
                    EnvChoice::Preset(_) => return None,
                })
            })
            .collect();
        // No environment yet: the presets, each written with the profile once it is saved.
        if f.environments.is_empty() && self.config_writable() {
            for p in policy::presets() {
                let hint = format!("{} · {}", i18n.label(Label::EnvPickerPreset), self.rules_hint(&p.policy));
                let mut e = entry(EnvChoice::Preset(p.name.clone()), Some(&p), p.name.clone(), hint);
                e.hint_tones = tones(Some(Label::EnvPickerPreset), &p.policy);
                entries.push(e);
            }
        } else if let Some(p) = f.made_environment() {
            // A preset picked before an environment was made here: still the one picked, and
            // still written with the profile.
            let hint = format!("{} · {}", i18n.label(Label::EnvPickerPreset), self.rules_hint(&p.policy));
            let label = i18n.msg(&Msg::FormEnvPresetNew { name: p.name.clone() }).to_string();
            let mut e = entry(EnvChoice::Preset(p.name.clone()), Some(p), label, hint);
            e.hint_tones = tones(Some(Label::EnvPickerPreset), &p.policy);
            entries.push(e);
        }
        let new = self.config_writable().then(|| i18n.label(Label::EnvPickerNew).to_string());
        // Wide enough for a preset's whole rules ("preset · asks before every write · manual
        // commit") after the longest label.
        let list = ListPicker::new(entries, new, Some(&f.env_choice())).with_max_width(80);
        let form = f.profile_id();
        self.overlays.push(Overlay::Picker(Picker::Environment { form, list }));
    }

    /// What the environment's list of profile `form`'s form did: a pick sets that form's
    /// environment; "New environment…" puts that form aside under a new environment form.
    /// Either only while that form is the dialog on top once the list closed.
    fn environment_picked(&mut self, form: ProfileId, out: Outcome<EnvChoice>) {
        let Some(on_top) = self.picker_closed(form, &out) else { return };
        match out {
            Outcome::Picked(c) if on_top => {
                if let Some(f) = self.overlays.form_mut() {
                    f.set_env_choice(c);
                }
            }
            Outcome::New if on_top => {
                let Some(mut back) = self.overlays.take_form() else { return };
                // As for a new tunnel: a running test stops, its result waits with the form.
                self.cancel_test();
                back.parked_test = self.conn_test.take();
                self.open_environment_form(None, false);
                if let Some(f) = self.overlays.form_mut() {
                    f.back_to = Some(back);
                }
            }
            _ => {}
        }
    }

    /// `Enter` on a field of the form with a few fixed values: the list of them, each with
    /// what it means (one that cannot be picked struck through, with why), the current one
    /// selected.
    pub(super) fn open_choice_picker(&mut self, field: Field) {
        let Some(f) = self.overlays.form() else { return };
        let i18n = &self.i18n;
        let entry = |i: usize, name: String, hint: Option<Label>, ok: bool| {
            let mut e = Entry::new(i, name, hint.map(|h| i18n.label(h).to_string()).unwrap_or_default());
            e.disabled = !ok;
            e
        };
        let sources = |current: SourceKind| {
            let entries = SourceKind::ALL
                .into_iter()
                .enumerate()
                .map(|(i, k)| {
                    let ok = k != SourceKind::Keychain || f.keychain_ok;
                    let hint = match k {
                        SourceKind::Keychain if !ok => Label::FormSourceKeychainOff,
                        SourceKind::Keychain => Label::FormPasswordKeychain,
                        SourceKind::File => Label::FormPasswordFile,
                        SourceKind::Command => Label::FormSourceCommandHint,
                        SourceKind::Env => Label::FormSourceEnvHint,
                        SourceKind::Prompt => Label::FormPromptHint,
                    };
                    entry(i, i18n.label(source_choice(k)).to_string(), Some(hint), ok)
                })
                .collect();
            (entries, SourceKind::ALL.iter().position(|k| *k == current))
        };
        let (entries, current): (Vec<Entry<usize>>, Option<usize>) = match field {
            Field::Driver => {
                let entries = DRIVERS
                    .iter()
                    .enumerate()
                    .map(|(i, (_, name))| {
                        let ok = f.drivers_enabled[i];
                        entry(i, name.to_string(), (!ok).then_some(Label::FormDriverUnsupported), ok)
                    })
                    .collect();
                (entries, Some(f.driver))
            }
            Field::SslMode => {
                let scheme = f.scheme();
                // SQL Server's clients name no such modes: what each one is in their words
                // (`Encrypt`, `TrustServerCertificate`). MongoDB speaks TLS from byte 0 and
                // omits `prefer`.
                let hints = match scheme {
                    Scheme::Postgres | Scheme::MySql => [
                        Label::FormSslmodeDisable,
                        Label::FormSslmodePrefer,
                        Label::FormSslmodeRequire,
                        Label::FormSslmodeVerifyCa,
                        Label::FormSslmodeVerifyFull,
                    ],
                    Scheme::SqlServer => [
                        Label::FormSslmodeMssqlDisable,
                        Label::FormSslmodeMssqlPrefer,
                        Label::FormSslmodeMssqlRequire,
                        Label::FormSslmodeVerifyCa,
                        Label::FormSslmodeMssqlVerifyFull,
                    ],
                    Scheme::MongoDb => [
                        Label::FormSslmodeMongoDisable,
                        Label::FormSslmodePrefer,
                        Label::FormSslmodeMongoRequire,
                        Label::FormSslmodeVerifyCa,
                        Label::FormSslmodeMongoVerifyFull,
                    ],
                };
                let entries = TlsMode::ALL
                    .iter()
                    .zip(hints)
                    .enumerate()
                    .filter(|(_, (m, _))| scheme != Scheme::MongoDb || **m != TlsMode::Prefer)
                    .map(|(i, (m, h))| entry(i, m.name(scheme).to_string(), Some(h), true))
                    .collect();
                (entries, Some(f.sslmode))
            }
            Field::Source => sources(f.source),
            Field::SshSource => sources(f.ssh_source),
            Field::SshAuth => {
                let entries = SshAuth::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let hint = match a {
                            SshAuth::Key => Label::FormSshAuthKeyHint,
                            SshAuth::Password => Label::FormSshAuthPasswordHint,
                            SshAuth::Agent => Label::FormSshAuthAgentHint,
                            SshAuth::KeyboardInteractive => Label::FormSshAuthKeyboardInteractiveHint,
                        };
                        entry(i, i18n.label(ssh_auth_choice(a)).to_string(), Some(hint), true)
                    })
                    .collect();
                (entries, SshAuth::ALL.iter().position(|a| *a == f.ssh_auth))
            }
            Field::SessionDbms => {
                use datarig_core::profile::session::Dbms;
                let entries =
                    Dbms::ALL.iter().enumerate().map(|(i, d)| entry(i, d.display().to_string(), None, true)).collect();
                (entries, Dbms::ALL.iter().position(|d| *d == f.session_dbms))
            }
            _ => return,
        };
        let list = ListPicker::new(entries, None, current.as_ref());
        let form = (f.kind, f.profile_id());
        self.overlays.push(Overlay::Picker(Picker::Choice { form, field, list }));
    }

    /// What the list of `field` of the form `form` names did: a pick sets that field, only
    /// while that form is the dialog on top once the list closed.
    fn choice_picked(&mut self, form: (FormKind, ProfileId), field: Field, out: Outcome<usize>) {
        if out == Outcome::Pending {
            return;
        }
        self.overlays.close(OverlayKind::Picker);
        let on_top = matches!(self.overlays.top(), Some(Overlay::ProfileForm(f)) if (f.kind, f.profile_id()) == form);
        if let (Outcome::Picked(i), true) = (out, on_top)
            && let Some(f) = self.overlays.form_mut()
        {
            f.pick(field, i);
        }
    }
}
