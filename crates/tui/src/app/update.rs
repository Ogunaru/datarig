//! Input handling: terminal events (keys, paste, mouse) routed to the focused pane, dialog or
//! screen, plus background [`AppEvent`]s.

use super::explorer::RowKind;
use super::*;
use crate::widgets::editor::{MarkNotice, RegProblem, SearchNotice};
use crate::widgets::grid::{SIDE_STEP, Shape};
use crate::widgets::tree::Reveal;

impl App {
    pub fn handle_event(&mut self, ev: Event) {
        // What sat idle past its limit (the machine slept: no timer fired) closes before the
        // input acts, so a run after waking connects again instead of using a closed session.
        let now = self.now();
        self.tx_idle_tick(now);
        self.idle_tick(now);
        if matches!(ev, Event::Key(_) | Event::Mouse(_) | Event::Paste(_)) {
            self.input_came();
        }
        // A key or the wheel acts on the focus or moves the view under a resting pointer, and a
        // resize moves everything: the Relations view previews nothing until the pointer moves.
        let wheel = |k: MouseEventKind| {
            use MouseEventKind as K;
            matches!(k, K::ScrollUp | K::ScrollDown | K::ScrollLeft | K::ScrollRight)
        };
        if matches!(ev, Event::Key(_) | Event::Resize(..)) || matches!(ev, Event::Mouse(m) if wheel(m.kind)) {
            self.drop_relations_hover();
        }
        // The query bar's keys leave with what they were for (another tab, the focus elsewhere,
        // a field over the grid), whatever event moved it.
        self.bar_settle();
        self.handle_event_here(ev);
        self.bar_settle();
        self.tips_follow();
        self.sweep_cell_edit();
        self.sweep_as_plan();
        self.sweep_exports();
        self.keychain_offer_check();
        self.forms_follow_keychain();
        self.show_waiting();
    }

    fn handle_event_here(&mut self, ev: Event) {
        // A mouse move that is not a drag (the terminal reports every motion while the mouse is
        // captured) only selects the item under the pointer in an open menu or the help, or
        // highlights a dialog's button or row or a small target of the workspace (a tab's `×`);
        // any other move, and one that stays on the same item, changes nothing on screen: the
        // event loop draws no frame for it.
        if let Event::Mouse(m) = ev
            && m.kind == MouseEventKind::Moved
        {
            // A move has no button held: a tab dragged lost its release (let go outside the
            // window), so it stays where it was.
            // (A tab moved by keys stays: only a press ends that.)
            let dropped = !self.pointer.tab_drag.as_ref().is_some_and(|d| d.keys) && self.end_tab_drag();
            let hovered = if self.modal_open() {
                // Under a dialog the workspace draws no highlight (`App::pointer_hover`); it is
                // dropped so none comes back where the pointer no longer is.
                self.pointer_on = None;
                self.overlay_hover(m)
            } else {
                self.workspace_hover(m)
            };
            self.idle_event = !hovered && !dropped;
            return;
        }
        // A press starts afresh, whatever takes it (a dialog, the menu, the pane): a drag whose
        // release never came (let go outside the window) is over, and so is an inspector entry
        // armed by a press whose release never came.
        if let Event::Mouse(m) = ev
            && m.kind == MouseEventKind::Down(MouseButton::Left)
        {
            self.pointer.drag = None;
            self.pointer.drag_at = None;
            self.pointer.detail_press.disarm();
            self.qbar.press.disarm();
        }
        // A press of any button ends a tab's drag (it stays where it was).
        if let Event::Mouse(m) = ev
            && matches!(m.kind, MouseEventKind::Down(_))
        {
            self.end_tab_drag();
        }
        // A dialog that opened by itself takes no key and no paste until it has been on screen
        // a moment (a click waits as long): one typed or held as it came up was meant for what
        // was there before.
        if matches!(ev, Event::Key(_) | Event::Paste(_)) && self.overlays.top_unarmed(self.now()) {
            self.too_soon(&ev);
            return self.after_input();
        }
        // The status bar's question takes the press, the click and the paste: only `y` does
        // it, anything else cancels it, and nothing goes on to what is under it. So does an
        // Apply waiting for its counts, which any of them stops: none can be taken by the
        // question or the dialog the answers bring.
        let asked = self.ask.is_some();
        if (asked || self.apply_wait.is_some()) && !self.modal_open() {
            match ev {
                Event::Key(k) => {
                    let k = keyboard::normalize(k);
                    match keyboard::key_use(&k) {
                        KeyUse::Ignore => {}
                        // One that opened by itself takes no key yet.
                        _ if asked && self.status_ask_too_soon() => {}
                        u if asked => self.status_ask_key(k, u == KeyUse::Repeat),
                        _ => self.apply_wait_cancel(),
                    }
                }
                Event::Mouse(m) if !matches!(m.kind, MouseEventKind::Up(_) | MouseEventKind::Drag(_)) => {
                    if asked {
                        self.status_ask_cancel()
                    } else {
                        self.apply_wait_cancel()
                    }
                }
                Event::Paste(_) if asked => self.status_ask_cancel(),
                Event::Paste(_) => self.apply_wait_cancel(),
                _ => {}
            }
            return self.after_input();
        }
        // A key that answers questions, right after one ended without its answer: ignored.
        if let Event::Key(k) = ev
            && !self.modal_open()
            && keyboard::key_use(&keyboard::normalize(k)) != KeyUse::Ignore
            && self.answer_swallowed(&keyboard::normalize(k))
        {
            return self.after_input();
        }
        match ev {
            Event::Key(k) => {
                let k = keyboard::normalize(k);
                match keyboard::key_use(&k) {
                    KeyUse::Ignore => {}
                    // `Esc` while a tab is dragged only puts it back.
                    KeyUse::Press if k.code == KeyCode::Esc && !self.modal_open() && self.cancel_tab_drag() => {}
                    // A tab moved by keys takes its keys.
                    KeyUse::Press | KeyUse::Repeat if !self.modal_open() && self.tab_grab_key(&k) => {}
                    u => self.handle_key(k, u == KeyUse::Repeat),
                }
            }
            Event::Mouse(m) if self.modal_open() => {
                self.end_tab_drag();
                self.header_press_drop();
                self.overlay_mouse(m)
            }
            Event::Mouse(m) => self.handle_mouse(m),
            Event::Paste(text) => {
                // A paste ends a tab moved by keys as any other key does.
                if self.pointer.tab_drag.as_ref().is_some_and(|d| d.keys) {
                    self.end_tab_drag();
                }
                self.paste(&text)
            }
            _ => {}
        }
        // A dialog on top ends a tab's drag: it stays where it was (its `Esc` is the dialog's).
        // So do other tabs or another order (a key opened, closed or moved one).
        // A tab moved by keys ends as well when another tab became the active one.
        let other_tab = self
            .pointer
            .tab_drag
            .as_ref()
            .is_some_and(|d| d.keys && self.tabs.position(d.tab) != Some(self.tabs.active_index()));
        if self.modal_open()
            || other_tab
            || (self.pointer.tab_drag.as_ref().is_some_and(|d| d.lifted) && self.tab_drag_live().is_none())
        {
            self.end_tab_drag();
        }
        self.after_input();
    }

    /// A key or a paste came before the dialog on top, one that opened by itself, takes them
    /// ([`overlay::Overlays::top_unarmed`]): it does nothing, a key says so, and the dialog waits
    /// its moment again from now (so a held key never answers it). A key's release is no input.
    /// A password prompt's keys are not named: they may be the start of the password.
    fn too_soon(&mut self, ev: &Event) {
        let secret = self.overlays.top().is_some_and(|o| o.kind() == OverlayKind::Password);
        let key = match ev {
            Event::Key(k) if keyboard::key_use(k) == KeyUse::Ignore => return,
            Event::Key(k) if !secret => Some(KeyChord::from_event(&keyboard::normalize(*k)).label()),
            _ => None,
        };
        self.overlays.top_too_soon(self.now());
        if let Some(key) = key {
            let said = self.i18n.label(Label::DialogJustOpened).to_string();
            self.flash(Notice::new(Msg::EditAskIgnored { said, key }, Level::Info));
        }
    }

    /// The last input event changed nothing (a mouse move): no frame is needed for it.
    pub fn take_idle_event(&mut self) -> bool {
        std::mem::take(&mut self.idle_event)
    }

    /// Whether the input events handled together changed nothing (the event loop draws
    /// several pointer motions as one frame).
    pub fn set_idle_event(&mut self, idle: bool) {
        self.idle_event = idle;
    }

    /// A background event: what it opens opens by itself ([`App::by_itself`]).
    pub fn on_app_event(&mut self, ev: AppEvent) {
        self.by_itself(|app| {
            app.on_app_event_here(ev);
            app.tips_follow();
            app.sweep_grid_search();
            app.sync_grid_summary();
            app.sweep_cell_edit();
            app.sweep_as_plan();
            app.sweep_exports();
            app.keychain_offer_check();
            app.forms_follow_keychain();
        });
        self.show_waiting();
    }

    fn on_app_event_here(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Db { target, generation, ev } if self.is_current(target, generation) => {
                self.on_target_event(target, ev)
            }
            AppEvent::Db { .. } => {}
            AppEvent::Ping { seq, result } => self.on_ping(seq, result),
            AppEvent::Migrated(report) => self.on_migrated(report),
            AppEvent::Resolved { profile, generation, result } if self.conns.is_current(profile, generation) => {
                self.on_resolved(profile, result)
            }
            AppEvent::Resolved { .. } => {}
            AppEvent::TestSource { seq, error } => self.on_test_source(seq, error),
            AppEvent::KeychainProbed(r) => self.on_keychain_probed(r),
            AppEvent::Keychain(done) => self.on_keychain_done(done),
            AppEvent::Tunnel { profile, generation, ev } => self.on_tunnel_event(profile, generation, ev),
            AppEvent::TestTunnel { seq, ev } => self.on_test_tunnel_event(seq, ev),
            AppEvent::SharedTunnel { serial, ev } => self.on_shared_event(serial, ev),
            AppEvent::TestProbe { seq, probes } => self.on_test_probe(seq, probes),
            AppEvent::Export(ev) => self.on_export_event(ev),
            AppEvent::Tables(ev) => self.on_tables_event(ev),
            AppEvent::Folder(a) => self.on_folder_answer(a),
            AppEvent::GridSearch(a) => self.on_grid_search_answer(a),
            AppEvent::GridSummary(a) => self.on_grid_summary(a),
            AppEvent::Clipboard(a) => self.on_clipboard_answer(a),
            AppEvent::UpdateChecked(a) => self.update_answered(a),
            AppEvent::FilterHistory(s) => self.on_filter_history_saved(s),
            AppEvent::TableView(s) => self.on_table_view_saved(s),
        }
        // What an open quick connect list waits for may have arrived.
        if self.overlays.quick().is_some() {
            self.refresh_quick();
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.overlays.top().is_some_and(|o| {
            matches!(
                o.kind(),
                OverlayKind::Busy
                    | OverlayKind::Confirm
                    | OverlayKind::RunConfirm
                    | OverlayKind::TxSummary
                    | OverlayKind::EditPreview
                    | OverlayKind::SessionView
                    | OverlayKind::IconsAsk
            )
        }) {
            return;
        }
        if let Some(c) = self.overlays.command_line_mut() {
            c.input.insert_str(text);
            self.refresh_commands();
        } else if let Some(h) = self.overlays.help_mut().filter(|h| h.filtering) {
            h.filter.insert_str(text);
            self.help_select_first_entry();
        } else if self.overlays.top().is_some_and(|o| o.kind() == OverlayKind::ContextMenu) {
            self.menu_paste(text);
        } else if self.overlays.top().is_some_and(|o| o.kind() == OverlayKind::TabList) {
            self.tab_list_paste(text);
        } else if let Some(p) = self.overlays.prompt_mut() {
            if !p.save_focus {
                p.input.insert_str(text);
            }
        } else if let Some(q) = self.overlays.quick_mut() {
            q.input.insert_str(text);
            q.selected = 0;
            q.items.clear();
            self.refresh_quick();
        } else if let Some(t) = self.overlays.script_tree_mut().filter(|t| t.focus == script_tree::TreeFocus::Name) {
            t.input.insert_str(text);
            t.error = None;
        } else if let Some(n) = self.overlays.name_input_mut() {
            n.input.insert_str(text);
            n.error = None;
        } else if let Some(c) = self.overlays.chooser_mut().filter(|c| c.filtering) {
            c.filter.insert_str(text);
            c.selected = 0;
        } else if self.overlays.is_open(OverlayKind::Chooser) {
            // A list, not text: nothing to paste into.
        } else if self.overlays.is_open(OverlayKind::Picker) {
            self.picker_paste(text);
        } else if self.overlays.top().is_some_and(|o| o.kind() == OverlayKind::Export) {
            self.export_form_paste(text);
        } else if self.overlays.top().is_some_and(|o| o.kind() == OverlayKind::FilterDialog) {
            self.filter_dialog_paste(text);
        } else if let Some(f) = self.overlays.form_mut() {
            f.paste(text);
        } else if self.focus == Focus::Tree && self.explorer.filtering && self.overlays.is_empty() {
            self.explorer.filter.insert_str(text);
        } else if self.overlays.is_empty() && (self.focus == Focus::Tree || self.welcome_shown()) {
            // The explorer or the welcome panel: a connection URL makes a new profile.
            self.paste_dsn(text);
        } else if self.overlays.is_empty() && self.monitor_filtering() {
            self.monitor_filter_paste(text);
        } else if self.overlays.is_empty() && (self.monitor_shown() || self.relations_shown()) {
            // The Monitor tab's views take no text but its filter's, a Relations tab none.
        } else if self.overlays.is_empty() && self.focus == Focus::Results && self.cell_edit_open() {
            self.cell_edit_paste(text);
        } else if self.overlays.is_empty() && self.focus == Focus::Results && self.grid_prompt_open() {
            self.grid_prompt_paste(text);
        } else if self.overlays.is_empty() && self.bar_editing() {
            self.bar_paste(text);
        } else if self.overlays.is_empty() && self.focus == Focus::Results && !self.tabs.is_empty() {
            // A range into the grid's rows.
            self.grid_paste(text);
        } else if self.overlays.is_empty() && self.focus == Focus::Editor && !self.tabs.is_empty() {
            let t = self.tab_mut();
            let ev = t.editor.paste(text);
            t.popup = None;
            if t.editor.take_refused() {
                self.say_read_only();
            }
            // Into the search prompt, the text is not changed.
            if matches!(ev, EdEvent::Changed { .. }) {
                self.edited();
            }
        }
    }

    /// Resolve a key in the current context. `repeat`: terminal auto-repeat, which
    /// runs only repeatable actions (movement) but still types and edits in widgets.
    pub(super) fn handle_key(&mut self, key: KeyEvent, repeat: bool) {
        self.bar_settle();
        let chord = KeyChord::from_event(&key);
        let ctx = self.key_context();
        // An answer waits for transactions to end: `Esc` (outside text input, no dialog open)
        // stops waiting.
        if key.code == KeyCode::Esc
            && self.overlays.is_empty()
            && !matches!(ctx, Ctx::VimInsert)
            && !ctx.is_text_input()
            && self.end_dropped()
        {
            return;
        }
        // The completion popup takes its keys before the text it completes.
        let owner = match ctx {
            Ctx::VimInsert => Some(PopupOwner::Editor),
            Ctx::FilterDialogText => self.filter_dialog_sql_field().map(PopupOwner::Dialog),
            _ => None,
        };
        // In a field of the filter dialog `Enter` applies and `Tab` (`Shift+Tab`) moves to the
        // next part, unless the user turned to the popup (moved in it, or asked for it).
        let dialog_key = match key.code {
            KeyCode::Enter | KeyCode::Tab => key.modifiers.is_empty(),
            KeyCode::BackTab => (key.modifiers - KeyModifiers::SHIFT).is_empty(),
            _ => false,
        };
        let untouched =
            ctx == Ctx::FilterDialogText && dialog_key && self.tab().popup.as_ref().is_some_and(|p| !p.touched);
        // The dialog's popup is drawn over it: no other overlay is.
        let above = match owner {
            Some(PopupOwner::Dialog(_)) => false,
            _ => !self.overlays.is_empty(),
        };
        if owner.is_some()
            && !untouched
            && self.tab().popup.as_ref().map(|p| p.owner) == owner
            && !above
            && self.keymap.binds(Ctx::Completion, &chord)
        {
            self.key_state.clear();
            self.popup_key(key);
            return;
        }
        // Outside text input, Hangul typed with a Korean input source means the QWERTY keys at
        // the same places; not the character a vim command waits for (`f`, `t`, `r`), which is
        // taken as it is typed. The register after `Ctrl+R` in Insert mode is a key too.
        let literal = matches!(ctx, Ctx::VimNormal | Ctx::VimVisual) && self.tab().editor.awaiting_char();
        let register = ctx == Ctx::VimInsert && self.tab().editor.awaiting_key();
        let mapped = match chord.code {
            KeyCode::Char(c) if chord.is_plain_char() && (!ctx.is_text_input() || register) && !literal => {
                hangul::keys(c)
            }
            _ => None,
        };
        match mapped {
            Some(keys) => {
                self.hangul_hint = Some(self.now());
                // A syllable is several keys; each is resolved where the previous one left off.
                for k in keys {
                    let ctx = self.key_context();
                    self.feed_key(ctx, KeyChord::char(k), repeat);
                }
            }
            None => self.feed_key(ctx, chord, repeat),
        }
    }

    fn feed_key(&mut self, ctx: Ctx, k: KeyChord, repeat: bool) {
        // A vim command waiting for its argument (`d…`, `f…`) gets the key, unless it is an app key
        // of the workspace (run, commands, quit, …).
        let rctx = if matches!(ctx, Ctx::VimNormal | Ctx::VimVisual) && self.tab().editor.awaiting_key() {
            Ctx::Workspace
        } else {
            ctx
        };
        let r = self.keymap.feed(&mut self.key_state, rctx, k);
        self.track_leader(r == Resolved::Pending && !repeat);
        match r {
            Resolved::Action(a) => {
                // An app key closes the search prompt first, as `Esc` (the cursor goes back):
                // a run, a tab or pane switch never sees the cursor where the prompt previewed
                // it. `Ctrl+C` there still cancels the running query.
                self.close_search_prompt();
                if !repeat || action::spec(a).repeatable {
                    self.dispatch_from(a, tips::Source::Key);
                }
            }
            // A held key does not start a sequence.
            Resolved::Pending if repeat => self.key_state.clear(),
            Resolved::Pending => {}
            Resolved::Unbound(seq) => self.leader_unbound(&seq),
            Resolved::Forward(keys) => self.forward(ctx, &keys, repeat),
        }
    }

    /// Close the search prompt of the active tab's editor or grid as `Esc` does; whether one
    /// was open.
    pub(super) fn close_search_prompt(&mut self) -> bool {
        if self.grid_prompt_open() {
            self.close_grid_prompt();
            return true;
        }
        if self.tabs.is_empty() || !self.tab().editor.searching() {
            return false;
        }
        self.tab_mut().editor.close_prompt();
        true
    }

    /// Keys no action claims go to the widget of context `ctx`.
    fn forward(&mut self, ctx: Ctx, keys: &[KeyChord], repeat: bool) {
        match ctx {
            Ctx::VimNormal | Ctx::VimVisual | Ctx::VimInsert | Ctx::VimSearch | Ctx::Ddl => {
                for k in keys {
                    self.editor_key(k.to_event());
                }
            }
            Ctx::Commands => keys.iter().for_each(|k| self.command_key(k.to_event(), repeat)),
            Ctx::Password => keys.iter().for_each(|k| self.prompt_key(k.to_event(), repeat)),
            Ctx::ExplorerFilter => keys.iter().for_each(|k| self.explorer_filter_key(k.to_event())),
            Ctx::GridSearch => keys.iter().for_each(|k| self.grid_prompt_key(k.to_event())),
            Ctx::QueryBarText => keys.iter().for_each(|k| self.bar_text_key(k.to_event())),
            Ctx::MonitorFilter => keys.iter().for_each(|k| self.monitor_filter_key(k.to_event())),
            Ctx::CellEdit => keys.iter().for_each(|k| self.cell_edit_key(k.to_event())),
            Ctx::CellEditor => keys.iter().for_each(|k| self.cell_lines_key(k.to_event())),
            Ctx::QuickConnect => keys.iter().for_each(|k| self.quick_key(k.to_event(), repeat)),
            Ctx::TabList => keys.iter().for_each(|k| self.tab_list_key(k.to_event(), repeat)),
            Ctx::Chooser | Ctx::ChooserFilter => keys.iter().for_each(|k| self.chooser_key(k.to_event(), repeat)),
            Ctx::Picker => keys.iter().for_each(|k| self.picker_key(k.to_event(), repeat)),
            Ctx::NameInput => keys.iter().for_each(|k| self.name_key(k.to_event(), repeat)),
            Ctx::ScriptTree | Ctx::ScriptTreeName => {
                keys.iter().for_each(|k| self.script_tree_key(k.to_event(), repeat))
            }
            Ctx::ContextMenu => keys.iter().for_each(|k| self.menu_key(*k, repeat)),
            Ctx::Confirm => keys.iter().for_each(|k| self.confirm_key(k.to_event(), repeat)),
            Ctx::RunConfirm => keys.iter().for_each(|k| self.run_confirm_key(k.to_event(), repeat)),
            Ctx::TxSummary => keys.iter().for_each(|k| self.tx_summary_key(k.to_event(), repeat)),
            Ctx::EditPreview => keys.iter().for_each(|k| self.edit_preview_key(k.to_event(), repeat)),
            Ctx::SessionView => keys.iter().for_each(|k| self.session_view_key(k.to_event(), repeat)),
            Ctx::WhatsNew => keys.iter().for_each(|k| self.whats_new_key(k.to_event(), repeat)),
            Ctx::UpdateNotice => keys.iter().for_each(|k| self.update_notice_key(k.to_event(), repeat)),
            Ctx::IconsAsk => keys.iter().for_each(|k| self.icons_ask_key(k.to_event(), repeat)),
            Ctx::ProfileForm => keys.iter().for_each(|k| self.form_key(k.to_event(), repeat)),
            Ctx::Settings => keys.iter().for_each(|k| self.settings_key(k.to_event(), repeat)),
            Ctx::Export => keys.iter().for_each(|k| self.export_form_key(k.to_event(), repeat)),
            Ctx::FilterDialog | Ctx::FilterDialogText => keys.iter().for_each(|k| self.filter_dialog_key(k.to_event())),
            Ctx::CellViewer => self.viewer_keys(keys),
            Ctx::WhichKey => keys.iter().for_each(|k| self.which_key_key(*k, repeat)),
            Ctx::Help => self.help_keys(keys, repeat),
            Ctx::HelpFilter => keys.iter().for_each(|k| self.help_filter_key(k.to_event())),
            Ctx::GridPeek => self.peek_forward(keys),
            _ => {}
        }
    }

    pub(super) fn prompt_key(&mut self, key: KeyEvent, repeat: bool) {
        let Some(p) = self.overlays.prompt_mut() else { return };
        let savable = p.save_to.is_some();
        match key.code {
            KeyCode::Esc => self.prompt_closed(),
            KeyCode::Enter if !repeat => self.prompt_entered(),
            KeyCode::Tab | KeyCode::BackTab if !repeat && savable => p.save_focus = !p.save_focus,
            KeyCode::Char(' ') if p.save_focus => {
                if !repeat {
                    p.save = !p.save;
                }
            }
            _ if p.save_focus => {}
            _ => {
                p.input.handle_key(&key);
            }
        }
    }

    /// Keys of the profile form.
    pub(super) fn form_key(&mut self, key: KeyEvent, repeat: bool) {
        let test_running = self.conn_test.as_ref().is_some_and(|t| t.state == TestState::Running);
        // A save waits for the keychain (at most its time limit): keys wait too.
        let Some(f) = self.overlays.form_mut().filter(|f| !f.saving) else { return };
        if key.code == KeyCode::Esc && test_running {
            self.cancel_test();
            return;
        }
        let out = f.key(&key);
        if repeat && out != FormOutcome::None {
            return;
        }
        let edited = f.edited();
        // Asked while a test runs, a question the test raises (a host key to trust) would take
        // the place of this one: the test stops first, as `Esc` stops it.
        if out == FormOutcome::Cancel && edited && test_running {
            self.cancel_test();
        }
        match out {
            FormOutcome::None => {}
            FormOutcome::Save => self.save_form(),
            FormOutcome::Test => self.test_in_context(None),
            FormOutcome::Choose(profiles::Field::SshEnabled) => self.open_tunnel_picker(),
            FormOutcome::Choose(profiles::Field::Environment) => self.open_environment_picker(),
            FormOutcome::Choose(
                f @ (profiles::Field::SessionPreset | profiles::Field::EnvSessionPg | profiles::Field::EnvSessionMy),
            ) => self.open_session_picker(f),
            FormOutcome::Choose(profiles::Field::Folder) => self.open_form_folder_pick(),
            FormOutcome::Choose(f) if f.is_choice() => self.open_choice_picker(f),
            FormOutcome::Choose(f) => self.open_form_chooser(f),
            // Changes would be lost: asked first (`Enter` keeps editing, `y` discards).
            FormOutcome::Cancel if edited => self.confirm(
                Label::FormDiscardTitle,
                Label::FormDiscardText,
                Label::FormDiscardKeys,
                ConfirmAction::DiscardForm,
            ),
            FormOutcome::Cancel => self.cancel_form(),
        }
    }

    /// Close the form without saving it (a form it was opened from comes back).
    pub(super) fn cancel_form(&mut self) {
        if !self.close_form(None) {
            self.clear_test();
        }
    }

    /// Move the focus to the next (`d = 1`) or previous pane. Without profiles there are two
    /// panes: the explorer and the welcome panel; without a tab only the explorer.
    pub(super) fn cycle_focus(&mut self, d: i32) {
        // The panes on screen, in order: a table tab has no editor, a query tab shows its
        // results once it ran.
        // A hidden explorer is skipped (its own key shows it again).
        let order: Vec<Focus> = [Focus::Tree, Focus::Editor, Focus::Results]
            .into_iter()
            .filter(|f| self.focusable(*f) && (*f != Focus::Tree || self.explorer_shown()))
            .collect();
        let n = order.len() as i32;
        // The inspector counts as the results' place.
        let now = if self.focus == Focus::Inspector { Focus::Results } else { self.focus };
        let i = order.iter().position(|f| *f == now).unwrap_or(0) as i32;
        self.focus = order[((i + d).rem_euclid(n)) as usize];
        self.explorer.filtering = false;
    }

    /// Keys of the completion popup (`overlay.completion`).
    pub(super) fn popup_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let t = self.tabs.active_mut();
        let Some(p) = t.popup.as_mut() else { return };
        let n = p.items.len();
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                p.touched = true;
                p.selected = if key.code == KeyCode::Up { (p.selected + n - 1) % n } else { (p.selected + 1) % n };
            }
            KeyCode::Char('p' | 'n') if ctrl => {
                p.touched = true;
                p.selected =
                    if key.code == KeyCode::Char('p') { (p.selected + n - 1) % n } else { (p.selected + 1) % n };
            }
            KeyCode::Tab | KeyCode::Enter => {
                let text = p.items[p.selected].text().to_string();
                let (start, trail, owner) = (p.replace_start, p.trail, p.owner);
                t.popup = None;
                t.values_wait = None;
                match owner {
                    PopupOwner::Editor => {
                        let end = t.editor.offset() + trail;
                        if start <= end {
                            t.editor.replace_range(start, end, &text);
                        }
                        self.edited();
                    }
                    PopupOwner::Dialog(_) => {
                        if let Some(input) = self.overlays.filter_dialog_mut().and_then(|d| d.input_mut()) {
                            let end = (input.cursor_byte() + trail).min(input.text().len());
                            input.replace(start..end, &text);
                        }
                    }
                }
            }
            KeyCode::Esc => {
                t.popup = None;
                t.values_wait = None;
            }
            _ => {}
        }
    }

    pub(super) fn update_completion(&mut self, force: bool) {
        self.complete_here(force, None);
    }

    /// Make the completion popup at the cursor. In a string literal compared with a column whose
    /// table's checks are not known, its structure is asked for ([`App::ask_checks`]).
    /// `literal`: the structure came late, and the popup changes only if the cursor is still in
    /// the literal whose value starts there.
    pub(super) fn complete_here(&mut self, force: bool, literal: Option<usize>) {
        // The text around the cursor holds its whole `;`-delimited segment, which is all the
        // completer reads.
        let (base, text, state, off) = self.tab_mut().editor.completion_context();
        let out = self.complete_text(&text, off, state, force, false);
        let popup = out.completion.map(|c| Popup {
            items: c.items,
            selected: 0,
            replace_start: base + c.replace_start,
            trail: c.trail,
            owner: PopupOwner::Editor,
            touched: force,
        });
        self.completed(popup, literal);
        if let Some(w) = out.wants_checks {
            self.ask_checks(w.schema, w.table, base + w.literal, PopupOwner::Editor);
        }
    }

    /// The completion engine over `text` (the cursor at byte `off`, the lexer in `state` at its
    /// start) with what the active tab knows: its database's catalog, the checks' values known
    /// there, and its search path. `quote_always`: names as a table's filter writes them
    /// ([`complete_with`]).
    pub(super) fn complete_text(
        &mut self,
        text: &str,
        off: usize,
        state: datarig_core::sql::lexer::LexState,
        force: bool,
        quote_always: bool,
    ) -> datarig_core::sql::complete::Outcome {
        let (path, other) = (self.tab_path(self.tab()), self.other_database(self.tab()).map(str::to_string));
        let profile = self.tab().profile;
        if let (Some(p), Some(db)) = (profile, other.as_deref()) {
            self.ensure_aux(p, db);
        }
        let catalog = self.conns.catalog_in(profile, other.as_deref());
        let checks = profile.and_then(|p| self.conns.checks_in(p, other.as_deref()));
        let lookup = |schema: &str, table: &str| match checks?.get(&(schema.to_string(), table.to_string()))? {
            TableChecks::Known(v) => Some(v.as_slice()),
            TableChecks::Asked | TableChecks::Failed(_) => None,
        };
        let Some(dialect) = self.tab_dialect(self.tab().id) else {
            return datarig_core::sql::complete::Outcome { completion: None, wants_checks: None };
        };
        complete_with(text, off, catalog, force, &path, dialect, state, &lookup, quote_always)
    }

    /// The active tab's popup is `popup` now. `literal`: the checks' values came late, and the
    /// popup shows only if it offers values for the literal whose value starts there.
    pub(super) fn completed(&mut self, popup: Option<Popup>, literal: Option<usize>) {
        let t = self.tabs.active_mut();
        match literal {
            None => t.popup = popup,
            Some(at) => {
                if let Some(p) = popup.filter(|p| p.replace_start == at && p.items[0].kind == Kind::Value) {
                    t.popup = Some(p);
                }
            }
        }
    }

    /// Completion wants the checks of `schema.table` in `profile`'s `database` (`None`: its own)
    /// for the literal whose value starts at `literal` in the active tab: the table's structure
    /// is asked for, once until it comes (when the driver reads structures; after a failed read,
    /// not before [`CHECKS_RETRY`]), and the tab waits for it ([`ValuesWait`]). It is read again
    /// after the catalog was: a structure the explorer holds may be older.
    pub(super) fn ask_checks(&mut self, schema: String, table: String, literal: usize, owner: PopupOwner) {
        let Some(profile) = self.tab().profile else { return };
        let database = self.other_database(self.tab()).map(str::to_string);
        if !self.structure_on(profile) {
            return;
        }
        let key = (schema.clone(), table.clone());
        let now = self.now();
        let Some(cache) = self.conns.checks_in_mut(profile, database.as_deref()) else { return };
        let asked = match cache.get(&key) {
            Some(TableChecks::Failed(at)) if now.saturating_duration_since(*at) < CHECKS_RETRY => return,
            Some(TableChecks::Asked) => true,
            _ => false,
        };
        cache.insert(key, TableChecks::Asked);
        let generation = self.conns.get(profile).map_or(0, |c| c.generation);
        let t = self.tabs.active_mut();
        t.values_wait = Some(ValuesWait {
            binding: t.binding,
            profile,
            generation,
            database: database.clone(),
            schema: schema.clone(),
            table: table.clone(),
            literal,
            owner,
            asked: false,
        });
        if asked {
            return;
        }
        let cmd = DbCommand::LoadStructure { schema, table };
        match database.as_deref() {
            None => self.send_meta(profile, cmd),
            Some(db) => {
                if let Some(s) = self.conns.aux(profile, db).and_then(|a| a.session.as_ref()) {
                    s.send(cmd);
                }
            }
        }
    }

    pub(super) fn ident_prefix_len(&self) -> usize {
        self.tab().editor.ident_before_cursor().chars().count()
    }

    /// A character was typed in Insert mode: refine an open popup at once, otherwise
    /// schedule it `[editor] completion_delay_ms` from now, opened at that deadline (after `.`,
    /// a string's opening quote, or once the identifier has `COMPLETION_MIN_PREFIX` chars; an
    /// identifier character typed while it is scheduled keeps it so: `shop.u`, `'p`); with no
    /// delay it opens at once.
    pub(super) fn on_typed(&mut self, c: char) {
        let quote = self.tab_dialect(self.tab().id).is_some_and(|d| d.string_quotes().contains(&c));
        let pending = is_ident_char(c) && self.tab().completion_due.is_some();
        if self.tab().popup.is_some() {
            self.update_completion(false);
        } else if c == '.' || quote || pending || self.ident_prefix_len() >= COMPLETION_MIN_PREFIX {
            let delay = Duration::from_millis(self.prefs.completion_delay.millis());
            if delay.is_zero() {
                self.tab_mut().completion_due = None;
                self.update_completion(false);
            } else {
                self.tab_mut().completion_due = Some(self.now() + delay);
            }
        } else {
            self.tab_mut().completion_due = None;
        }
    }

    /// What editor `ed` (the active tab's, or the cell editor's of several lines) has to say
    /// after a key: a register it could not use, a search's, a mark's or an editor command's
    /// notice; a yank goes to the system clipboard as `[editor] clipboard` says.
    pub(super) fn editor_said(&mut self, ed: fn(&mut Self) -> Option<&mut crate::widgets::editor::Editor>) {
        let Some(e) = ed(self) else { return };
        let problem = e.take_register_problem();
        let search = e.take_search_notice();
        let mark = e.take_mark_notice();
        let ex = e.take_ex_notice();
        if let Some(y) = e.take_yank() {
            self.editor_yanked(y);
        }
        if let Some(p) = problem {
            let msg = match p {
                RegProblem::Empty(c) => Msg::EditorRegisterEmpty { name: format!("\"{c}") },
                RegProblem::ReadOnly(c) => Msg::EditorRegisterReadOnly { name: format!("\"{c}") },
            };
            self.flash(Notice::new(msg, Level::Warning));
        }
        if let Some(n) = search {
            self.flash(search_notice(n));
        }
        if let Some(n) = mark {
            let msg = match n {
                MarkNotice::NotSet(c) => Msg::EditorMarkNotSet { mark: c.to_string() },
                MarkNotice::Unknown(c) => Msg::EditorMarkUnknown { mark: c.to_string() },
            };
            self.flash(Notice::new(msg, Level::Error));
        }
        if let Some(e) = ex {
            self.flash(Notice::new(super::cmdline::ex_error(e), Level::Error));
        }
    }

    pub(super) fn editor_key(&mut self, key: KeyEvent) {
        // The system clipboard is read only for the command that puts it (`"+p`).
        if self.tab().editor.reads_clipboard(&key) {
            let text = self.editor_clipboard_text();
            self.tab_mut().editor.set_clipboard_text(text.as_deref());
        }
        let pairs = self.prefs.auto_pairs == datarig_core::config::AutoPairs::On;
        let soft_tab = self.prefs.soft_tab_backspace == datarig_core::config::SoftTabBackspace::On;
        let t = self.tabs.active_mut();
        t.editor.auto_pairs = pairs;
        t.editor.soft_tab_backspace = soft_tab;
        let ev = t.editor.handle_key(key);
        let refused = t.editor.take_refused();
        self.editor_said(|a| Some(&mut a.tab_mut().editor));
        if refused {
            self.say_read_only();
        }
        if matches!(ev, EdEvent::Changed { .. }) {
            self.edited();
        }
        let quotes = self.tab_dialect(self.tab().id).map_or(&[][..], |d| d.string_quotes());
        let t = self.tabs.active_mut();
        // A popup of values is refined by any character typed in its literal.
        let values = t.popup.as_ref().is_some_and(|p| p.items.first().is_some_and(|c| c.kind == Kind::Value));
        match ev {
            EdEvent::Changed { typed: Some(c) } if is_ident_char(c) || c == '.' || values || quotes.contains(&c) => {
                self.on_typed(c)
            }
            EdEvent::Changed { typed: None } if t.popup.is_some() && t.editor.mode == Mode::Insert => {
                t.completion_due = None;
                self.update_completion(false)
            }
            // A wait for a table's checks stays while typing: the answer shows only if the cursor
            // is still in the same literal then.
            EdEvent::Changed { .. } => {
                t.popup = None;
                t.completion_due = None;
            }
            EdEvent::Moved => {
                t.popup = None;
                t.completion_due = None;
                t.values_wait = None;
            }
            EdEvent::None => {}
        }
    }

    /// What a node of profile `id`'s schema tree asked for.
    pub(super) fn tree_action(&mut self, id: ProfileId, action: TreeAction) {
        match action {
            TreeAction::None => {}
            TreeAction::LoadObjects(schema) => {
                self.send_meta(id, DbCommand::LoadObjects { schema: schema.clone() });
                if self.routines_on(id) {
                    self.conns.entry(id).tree.routines_loading(&schema);
                    self.send_meta(id, DbCommand::LoadRoutines { schema });
                }
            }
            TreeAction::ShowDdl(object) => self.open_ddl(id, None, object),
            TreeAction::LoadSchemas => {
                self.send_meta(id, DbCommand::LoadSchemas);
                self.send_meta(id, DbCommand::LoadCatalog);
                // The keys are read again too: the cached ones may be out of date.
                self.reload_keys(id);
                self.forget_order_keys(id, Some(None));
            }
            TreeAction::Open { schema, name } => self.open_table(id, None, &schema, &name),
            TreeAction::LoadStructure { schema, name } => {
                if !self.structure_on(id) {
                    return;
                }
                self.conns.entry(id).tree.structure_loading(&schema, &name);
                self.send_meta(id, DbCommand::LoadStructure { schema, table: name });
            }
            TreeAction::Reveal { schema, name } => {
                let Some(c) = self.conns.get_mut(id) else { return };
                match c.tree.reveal(&schema, &name) {
                    Reveal::Found(n) => self.explorer.select_kind(RowKind::Node(id, n)),
                    Reveal::Pending(action) => self.tree_action(id, action),
                    Reveal::Missing => self.reveal_missing(&schema, &name),
                }
            }
        }
    }

    /// Read profile `id`'s key columns again (a refresh, or DDL run in the app), when its
    /// driver reports them. The reads planned after a lock start over.
    pub(super) fn reload_keys(&mut self, id: ProfileId) {
        if self.read_keys(id) {
            self.conns.entry(id).keys_retry = None;
        }
    }

    /// Send the read of profile `id`'s key columns; whether its driver reports them.
    fn read_keys(&mut self, id: ProfileId) -> bool {
        if !self.conns.get(id).and_then(|c| c.meta.as_ref()).is_some_and(|s| s.caps.key_metadata) {
            return false;
        }
        self.conns.entry(id).keys = Keys::Unknown;
        self.send_meta(id, DbCommand::LoadKeys);
        true
    }

    /// The key columns that a lock kept from being read, read again now that their wait
    /// ([`conn::KEYS_RETRY`]) is over.
    pub(super) fn keys_retry_tick(&mut self, now: Instant) {
        let due: Vec<ProfileId> = self
            .conns
            .iter()
            .filter(|(_, c)| c.keys_retry.and_then(|r| r.due).is_some_and(|d| d <= now))
            .map(|(id, _)| id)
            .collect();
        for id in due {
            if self.read_keys(id)
                && let Some(r) = self.conns.entry(id).keys_retry.as_mut()
            {
                *r = conn::KeysRetry { tries: r.tries + 1, due: None, reading: true, by_timer: true };
            } else {
                self.conns.entry(id).keys_retry = None;
            }
        }
    }

    /// When the next planned read of key columns goes ([`App::keys_retry_tick`]).
    pub(super) fn keys_retry_due(&self) -> Option<Instant> {
        self.conns.iter().filter_map(|(_, c)| c.keys_retry.and_then(|r| r.due)).min()
    }

    /// For a copy or an export that needs the key columns: when a lock kept the active tab's
    /// profile's keys from being read, read them again at once (unless a read is on its way).
    pub(super) fn keys_read_again_now(&mut self) {
        let Some(id) = (!self.tabs.is_empty()).then(|| self.tab().profile).flatten() else { return };
        let Some(r) = self.conns.get(id).and_then(|c| c.keys_retry) else { return };
        if !r.reading && self.read_keys(id) {
            self.conns.entry(id).keys_retry = Some(conn::KeysRetry { due: None, reading: true, by_timer: false, ..r });
        }
    }

    /// Cell viewer keys; `keys` is one key or a whole sequence (`g g`).
    pub(super) fn viewer_keys(&mut self, keys: &[KeyChord]) {
        let Some(v) = self.overlays.viewer_mut() else { return };
        let page = v.view_h.max(1);
        if keys.len() == 2 && keys.iter().all(|k| *k == KeyChord::char('g')) {
            v.scroll = 0;
            return;
        }
        for k in keys {
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.overlays.close(OverlayKind::CellViewer);
                    return;
                }
                KeyCode::Char('j') | KeyCode::Down => v.scroll += 1,
                KeyCode::Char('k') | KeyCode::Up => v.scroll = v.scroll.saturating_sub(1),
                KeyCode::PageDown | KeyCode::Char(' ') => v.scroll += page,
                KeyCode::PageUp => v.scroll = v.scroll.saturating_sub(page),
                KeyCode::Char('G') => v.scroll = usize::MAX / 2,
                _ => {}
            }
        }
    }

    pub(super) fn handle_mouse(&mut self, m: MouseEvent) {
        if self.layout.too_small {
            // A release there still ends a drag (nothing moves).
            if m.kind == MouseEventKind::Up(MouseButton::Left) {
                self.end_tab_drag();
                self.pointer.drag = None;
                self.pointer.drag_at = None;
            }
            return;
        }
        // A click while the search prompt is open only closes it.
        if matches!(m.kind, MouseEventKind::Down(_)) && self.close_search_prompt() {
            return;
        }
        if let MouseEventKind::Down(b) = m.kind
            && self.cell_edit_click(m.column, m.row, b == MouseButton::Left)
        {
            return;
        }
        let (x, y) = (m.column, m.row);
        let inside = |r: Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        let l = self.layout.clone();
        // The wheel over the grid closes the cell editor, changing nothing (as `Esc` does): it
        // would scroll off its cell. The editor of several lines closes on any wheel.
        let wheel = matches!(
            m.kind,
            MouseEventKind::ScrollDown
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        );
        if wheel && (inside(l.results) || self.cell_lines_open()) && self.cell_edit_open() {
            self.tabs.active_mut().cell_edit = None;
        }
        match m.kind {
            // A Relations tab's view: the wheel moves it (sideways with Shift), a right click
            // focuses the card there and opens its menu; a left click is below.
            MouseEventKind::ScrollDown
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight
                if self.relations_shown() && inside(l.results) =>
            {
                let sideways = matches!(m.kind, MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight)
                    || m.modifiers.contains(KeyModifiers::SHIFT);
                let d = match m.kind {
                    MouseEventKind::ScrollDown | MouseEventKind::ScrollRight => 1,
                    _ => -1,
                };
                self.relations_wheel(d * if sideways { SIDE_STEP as isize } else { WHEEL_STEP }, sideways);
            }
            MouseEventKind::Down(MouseButton::Right) if self.relations_shown() && inside(l.results) => {
                self.focus = Focus::Results;
                self.relations_click(x, y, false);
                self.open_relations_menu();
            }
            _ if self.relations_shown()
                && inside(l.results)
                && !matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) => {}
            // Sideways (a trackpad, a tilting wheel): the grid's view, a few characters an event.
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight if inside(l.results) => {
                let d = if m.kind == MouseEventKind::ScrollRight { 1 } else { -1 };
                if self.plan_shown() {
                    self.plan_scroll(d, true);
                } else if self.chart_shown() {
                    self.chart_scroll(d);
                } else if !self.peek_wheel(x, y, 0, d * SIDE_STEP as isize) {
                    self.scroll_grid(0, d * SIDE_STEP as isize);
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let d = if m.kind == MouseEventKind::ScrollDown { WHEEL_STEP } else { -WHEEL_STEP };
                if let Some(v) = self.overlays.viewer_mut() {
                    v.scroll = (v.scroll as isize + d).max(0) as usize;
                } else if inside(l.tree) {
                    self.explorer_mouse(m);
                } else if inside(l.editor) {
                    let t = self.tab_mut();
                    t.popup = None;
                    t.editor.scroll(d);
                } else if inside(l.results) && self.monitor_shown() {
                    self.monitor_wheel(d > 0);
                } else if inside(l.results) && self.tab().exec.view == tabs::ResultView::Messages {
                    let s = &mut self.tab_mut().exec.messages_scroll;
                    *s = (*s as isize + d).max(0) as usize;
                } else if inside(l.results) && self.changes_shown() {
                    let step = if d > 0 { edit::ChangesAction::Down } else { edit::ChangesAction::Up };
                    for _ in 0..d.unsigned_abs() {
                        self.changes_action(step);
                    }
                } else if inside(l.results) && self.plan_shown() {
                    self.plan_scroll(d, m.modifiers.contains(KeyModifiers::SHIFT));
                } else if inside(l.results) && self.chart_shown() {
                    self.chart_scroll(d);
                } else if inside(l.results) && m.modifiers.contains(KeyModifiers::SHIFT) {
                    // Shift+wheel: sideways, as a horizontal wheel.
                    if !self.peek_wheel(x, y, 0, d.signum() * SIDE_STEP as isize) {
                        self.scroll_grid(0, d.signum() * SIDE_STEP as isize);
                    }
                } else if inside(l.results) && self.peek_wheel(x, y, d, 0) {
                    // A peek's rows scrolled.
                } else if inside(l.results) {
                    self.scroll_grid(d, 0);
                    // A drag goes on: the selection follows the rows that came under the
                    // pointer.
                    if let (Some(Drag::Grid { .. }), Some((dx, dy))) = (self.pointer.drag, self.pointer.drag_at) {
                        self.drag_to(dx, dy, false);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right)
                if inside(l.tree) && !self.overlays.is_open(OverlayKind::CellViewer) =>
            {
                self.open_context_menu(x, y);
            }
            MouseEventKind::Down(MouseButton::Right) if inside(l.results) && self.monitor_shown() => {
                self.focus = Focus::Results;
                self.monitor_select_at(x, y);
                self.open_action_menu();
            }
            MouseEventKind::Down(MouseButton::Right)
                if inside(l.results) && !self.overlays.is_open(OverlayKind::CellViewer) =>
            {
                // Its menu is the outer grid's: a peek closes first.
                self.peek_close(false);
                self.open_grid_menu(x, y);
            }
            MouseEventKind::Down(MouseButton::Right) if inside(l.tab_bar) && !self.tabs.is_empty() => {
                self.tab_bar_menu(x, y)
            }
            // The welcome panel (no profile yet), or a query tab's editor.
            MouseEventKind::Down(MouseButton::Right) if inside(l.editor) && self.welcome_shown() => {
                self.open_welcome_menu((x, y))
            }
            MouseEventKind::Down(MouseButton::Right)
                if inside(l.editor)
                    && !self.tabs.is_empty()
                    && self.editor_shown()
                    && !self.overlays.is_open(OverlayKind::CellViewer) =>
            {
                self.open_editor_menu_at(x, y)
            }
            // The explorer's export's line in the status bar: its view.
            MouseEventKind::Down(MouseButton::Left)
                if inside(l.status_message) && self.tables_status_shown() && self.overlays.is_empty() =>
            {
                self.show_tables_export()
            }
            MouseEventKind::Down(MouseButton::Left) if inside(l.tab_bar) && !self.tabs.is_empty() => {
                self.tab_bar_click(x, false)
            }
            MouseEventKind::Down(MouseButton::Middle) if inside(l.tab_bar) && !self.tabs.is_empty() => {
                self.tab_bar_click(x, true)
            }
            MouseEventKind::Down(MouseButton::Middle)
                if inside(l.tree) && !self.overlays.is_open(OverlayKind::CellViewer) =>
            {
                self.explorer_mouse(m)
            }
            // The explorer's right border: a drag resizes it.
            MouseEventKind::Down(MouseButton::Left)
                if inside(l.explorer_edge) && !self.overlays.is_open(OverlayKind::CellViewer) =>
            {
                self.pointer.drag = Some(Drag::ExplorerEdge);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.overlays.is_open(OverlayKind::CellViewer) {
                    return;
                }
                self.left_click(m, inside(l.divider) && l.divider.height > 0);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(Drag::Header(p)) = self.pointer.drag
                    && !self.header_drag(p)
                {
                    return;
                }
                if !self.tab_drag_to(x, y) {
                    self.drag_to(x, y, true)
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let pressed = self.pointer.drag;
                self.tab_drag_release(x, y);
                self.pointer.drag = None;
                self.pointer.drag_at = None;
                self.detail_release(x, y);
                self.bar_release(x, y);
                if let Some(Drag::Header(p)) = pressed {
                    self.header_release(p, x, y);
                }
            }
            _ => {}
        }
    }

    /// The left button was released at (x, y): over the column of the inspector's Row tab it was
    /// pressed on (of the result shown then and now), the grid's cell moves to that column (the
    /// grid scrolls to it); a second click there, after a first one that picked it, shows its
    /// value whole, as a second click on a cell of the grid does.
    fn detail_release(&mut self, x: u16, y: u16) {
        let hit = if self.tabs.is_empty() { None } else { self.detail_hit(x, y) };
        let now = self.now();
        let Some(picked) = self.pointer.detail_press.press(MouseEventKind::Up(MouseButton::Left), hit, now) else {
            // Nothing picked (released elsewhere): the next click there is a first one.
            self.pointer.detail_picked = None;
            return;
        };
        let t = self.tabs.active_mut();
        let total = match &t.results {
            Results::Rows(rs) => rs.columns.len(),
            _ => 0,
        };
        let g = &mut t.grid;
        g.inspect_col(picked.1, total);
        g.anchor = None;
        g.detached = false;
        let again = self.pointer.clicks == 2 && self.pointer.detail_picked == Some(picked);
        self.pointer.detail_picked = Some(picked);
        if again {
            self.pointer.last_click = None;
            self.grid_action(GridAction::ViewCell);
        }
    }

    /// The wheel over the grid (as in a browser): the view scrolls `rows`
    /// rows and `chars` characters within the page; the selected cell stays on its row, also
    /// off screen, until a key or a click moves it. Nothing is fetched (pages are explicit).
    fn scroll_grid(&mut self, rows: isize, chars: isize) {
        let t = self.tabs.active_mut();
        if let Results::Rows(rs) = &t.results {
            let was = (t.grid.top, t.grid.x_off);
            t.grid.scroll(rows, chars, rs.rows.len());
            // The cells moved under the pointer: the one it lit is not under it any more (the
            // frame keeps the scrolled view, so it cannot tell).
            if (t.grid.top, t.grid.x_off) != was {
                self.drop_cell_hover();
            }
        }
    }

    /// A click on the document tab bar at column `x`, by what was drawn there: a
    /// tab becomes active (`close`: a middle click closes it, asking first as `Ctrl+W` does); a
    /// scroll mark activates the nearest hidden tab on its side; `+` opens a new console as
    /// `Ctrl+T` does. The focus stays where it is (but for the new console's).
    /// A left press on a tab's body may start a drag of it (`app::tab_drag`).
    fn tab_bar_click(&mut self, x: u16, close: bool) {
        use crate::widgets::tabbar::TabHit;
        let Some(hit) = self.pointer.tab_hits.iter().find(|(a, b, _)| x >= *a && x < *b).map(|h| h.2) else { return };
        let (index, close) = match hit {
            TabHit::Tab(i) => (i, close),
            TabHit::More(i) if !close => (i, false),
            TabHit::More(_) => return,
            // Its `×`: closed as `Ctrl+W` does, asking first.
            TabHit::Close(i) => (i, true),
            // A middle click on `+` does nothing.
            TabHit::New if close => return,
            TabHit::New => {
                self.overlays.close(OverlayKind::CellViewer);
                return self.new_tab();
            }
        };
        self.overlays.close(OverlayKind::CellViewer);
        self.switch_tab(|m| m.activate(index));
        if close && self.tabs.active_index() == index {
            self.request_close_tab();
        } else if !close && hit == TabHit::Tab(index) {
            self.arm_tab_drag(index, x);
        }
    }

    /// A left click at `m` (no cell viewer open). A click on the results pane's top border
    /// (`on_divider`) acts as a click there (a title's tab names, the paging arrows) and starts
    /// a drag that resizes the panes.
    fn left_click(&mut self, m: MouseEvent, on_divider: bool) {
        let (x, y) = (m.column, m.row);
        let inside = |r: Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        let l = self.layout.clone();
        if inside(l.tree) {
            self.focus = Focus::Tree;
            self.explorer_mouse(m);
            return;
        }
        // The previous and next page marks of the results title.
        if !self.tabs.is_empty() && (inside(l.page_prev) || inside(l.page_next)) {
            self.focus = Focus::Results;
            return if inside(l.page_prev) { self.page_prev() } else { self.page_next() };
        }
        // A part of a table tab's query bar: it acts on the release over it.
        if !self.tabs.is_empty() && self.bar_press(x, y) {
            return;
        }
        // A second click on the same cell soon after the first: the cell viewer (a word
        // in the editor; a third click there: the line).
        let now = self.now();
        let again = self
            .pointer
            .last_click
            .is_some_and(|(t, lx, ly)| now.saturating_duration_since(t) < DOUBLE_CLICK && (lx, ly) == (x, y));
        self.pointer.clicks = if again { (self.pointer.clicks + 1).min(3) } else { 1 };
        let double = self.pointer.clicks == 2;
        self.pointer.last_click = Some((now, x, y));
        if self.welcome_shown() {
            if inside(l.editor) {
                self.focus = Focus::Editor;
            }
        } else if self.tabs.is_empty() {
            // The empty state: nothing to focus there.
        } else if inside(l.editor) {
            self.focus = Focus::Editor;
            let i = l.editor_text;
            let clicks = self.pointer.clicks;
            let t = self.tab_mut();
            t.popup = None;
            if inside(i) {
                let (cx, cy) = (x - i.x, y - i.y);
                match clicks {
                    2 => t.editor.select_word(t.editor.pos_at(cx, i32::from(cy))),
                    3 => t.editor.select_line(t.editor.pos_at(cx, i32::from(cy)).0),
                    _ => {
                        t.editor.click(cx, cy);
                        let anchor = (t.editor.row, t.editor.col);
                        self.pointer.drag = Some(Drag::Editor { anchor });
                    }
                }
            }
        } else if inside(l.strip) {
            // A result tab of the strip.
            self.focus = Focus::Results;
            let hit = self.pointer.strip_hits.iter().find(|(a, b, ..)| x >= *a && x < *b).map(|h| (h.2, h.3));
            match hit {
                Some((Some(i), _)) => self.tab_mut().show_result(i),
                Some((None, view)) => self.tab_mut().exec.view = view,
                None => {}
            }
        } else if inside(l.results) && self.relations_shown() {
            self.focus = Focus::Results;
            // A second click on a card starts there.
            if self.relations_click(x, y, double) && double {
                self.pointer.last_click = None;
            }
        } else if inside(l.results) && self.monitor_shown() {
            self.focus = Focus::Results;
            // A second click on a session shows it in full.
            if self.monitor_click(x, y) && double {
                self.pointer.last_click = None;
                self.monitor_action(super::monitor::MonitorAction::Details);
            }
        } else if inside(l.results) && self.plan_shown() {
            self.focus = Focus::Results;
            if double {
                self.pointer.last_click = None;
            }
            self.plan_click(x, y, double);
        } else if inside(l.results) && self.changes_shown() {
            // The Changes tab takes the keys; the grid behind it is not touched.
            self.focus = Focus::Results;
        } else if inside(l.results) && self.chart_shown() {
            self.focus = Focus::Results;
            // A second click on the same point shows its row.
            if self.chart_click(x, y, true) && double {
                self.pointer.last_click = None;
                self.chart_action(super::chart::ChartAction::GotoRow);
            }
        } else if inside(l.results) {
            self.focus = Focus::Results;
            // A peek below the grid's row takes the clicks on it; one elsewhere closes it.
            if self.peek_click(x, y, double) {
                return;
            }
            // A table tab's header sort zone (its last two columns) sorts by the column, as `s`
            // on it does; the column becomes the cursor's.
            let zone = match &self.tab().results {
                Results::Rows(_) if self.tab().is_table() => self.tab().grid.sort_zone_col(x, y),
                _ => None,
            };
            if let Some(c) = zone {
                let id = self.tab().id;
                let g = &mut self.tab_mut().grid;
                g.go_to(g.row, c);
                g.anchor = None;
                g.detached = false;
                return self.table_sort(id, c, datarig_core::query::SortStep::Only);
            }
            // No cell shown (every column hidden): nothing to select or drag.
            if self.grid_no_cell() {
                return;
            }
            // A table tab's header name or type: armed, the column's popup on the release over
            // it, whole columns on a drag from it ([`App::header_drag`]). Shift extends the
            // selection there is, below.
            if !m.modifiers.contains(KeyModifiers::SHIFT)
                && let Some(p) = self.header_press_at(x, y)
            {
                self.pointer.drag = Some(Drag::Header(p));
                return;
            }
            let t = self.tabs.active_mut();
            // The row-number gutter selects whole rows, a header whole columns;
            // Shift extends the selection there is; a drag from there extends it.
            let extend = m.modifiers.contains(KeyModifiers::SHIFT);
            let whole = match &t.results {
                Results::Rows(rs) => {
                    let g = &t.grid;
                    let row = g.gutter_row(x, y, rs.rows.len()).map(|r| (Shape::Rows, (r, g.col)));
                    row.or_else(|| g.header_col(x, y).map(|c| (Shape::Cols, (g.row, c))))
                }
                _ => None,
            };
            if let Some((shape, to)) = whole {
                t.grid.select_whole(shape, to, extend);
                let anchor = t.grid.anchor.unwrap_or(to);
                self.pointer.drag = Some(Drag::Grid { anchor, shape });
                return;
            }
            let hit = match &t.results {
                Results::Rows(rs) => t.grid.click(x, y, rs.rows.len()),
                _ => false,
            };
            if hit && m.modifiers.contains(KeyModifiers::CONTROL) {
                // Ctrl+click: the peek from that cell, where `K` would show one; a second one
                // soon after is a first click again.
                self.tab_mut().grid.anchor = None;
                self.pointer.last_click = None;
                if self.peek_acts() {
                    self.peek_key();
                }
            } else if hit && double {
                self.pointer.last_click = None;
                self.grid_action(GridAction::ViewCell);
            } else if hit {
                // A click drops the selected range; a drag from here starts one.
                t.grid.anchor = None;
                self.pointer.drag = Some(Drag::Grid { anchor: (t.grid.row, t.grid.col), shape: Shape::Cells });
            }
        } else if inside(l.detail) {
            // The inspector takes the focus; its title's tab names switch tabs; a column of its
            // Row tab is armed (picked on the release over it).
            self.focus = Focus::Inspector;
            let (hit, now) = (self.detail_hit(x, y), self.now());
            self.pointer.detail_press.press(m.kind, hit, now);
            if self.pointer.detail_press.armed.is_none() {
                self.pointer.detail_picked = None;
            }
            if y == l.detail.y {
                let rel = x.saturating_sub(l.detail.x);
                let tabs = crate::widgets::inspector::tab_labels(&self.i18n, self.detail.tab);
                if (tabs[0].1..tabs[0].2).contains(&rel) {
                    self.detail.tab = DetailTab::Cell;
                } else if (tabs[1].1..tabs[1].2).contains(&rel) {
                    self.detail.tab = DetailTab::Row;
                }
            }
        }
        if on_divider {
            self.pointer.drag = Some(Drag::Divider);
        }
    }

    /// The left button moved to (x, y) while held: extend the drag's selection. Past the
    /// editor's top or bottom the selection goes one line further, so the view scrolls.
    /// `moved`: the pointer moved (a drag event, not the wheel): only then does a pointer past
    /// the grid's left or right edge move its view sideways.
    fn drag_to(&mut self, x: u16, y: u16, moved: bool) {
        match self.pointer.drag {
            Some(Drag::Editor { anchor }) if self.focus == Focus::Editor && !self.tabs.is_empty() => {
                let i = self.layout.editor_text;
                let rel_y = (i32::from(y) - i32::from(i.y)).clamp(-1, i32::from(i.height));
                let rel_x = x.saturating_sub(i.x).min(i.width.saturating_sub(1));
                let t = self.tab_mut();
                let to = t.editor.pos_at(rel_x, rel_y);
                t.editor.drag_select(anchor, to);
            }
            Some(Drag::Divider) if !self.tabs.is_empty() => self.drag_divider(y),
            // The border follows the pointer: the explorer ends on its column.
            Some(Drag::ExplorerEdge) => self.resize_explorer((x + 1).saturating_sub(self.layout.workspace.x)),
            Some(Drag::Grid { .. }) if !self.tabs.is_empty() && self.grid_no_cell() => self.pointer.drag = None,
            Some(Drag::Grid { anchor, shape }) if self.focus == Focus::Results && !self.tabs.is_empty() => {
                self.pointer.drag_at = Some((x, y));
                let t = self.tabs.active_mut();
                let Results::Rows(rs) = &t.results else { return };
                let (total, cols) = (rs.rows.len(), rs.columns.len());
                let (row, mut col) = t.grid.drag_target(x, y, total, cols);
                // Past the left or right edge a drag event moves the view a few characters that
                // way; the wheel moves the rows only (the column stays).
                if shape != Shape::Rows && t.grid.beside(x) {
                    col = if moved { t.grid.drag_edge(x).unwrap_or(col) } else { t.grid.col };
                }
                // Whole rows follow the pointer's row only, whole columns its column only.
                let to = match shape {
                    Shape::Cells => (row, col),
                    Shape::Rows => (row, t.grid.col),
                    Shape::Cols => (t.grid.row, col),
                };
                t.grid.go_to(to.0, to.1);
                t.grid.detached = false;
                // A rectangle as `v` makes it, once the pointer left the first cell.
                if shape != Shape::Cells || to != anchor || t.grid.anchor.is_some() {
                    t.grid.anchor = Some(anchor);
                    t.grid.shape = shape;
                }
            }
            _ => {}
        }
    }
}

/// What a search has to say, as the status bar flashes it (the editor's and the grid's).
pub(super) fn search_notice(n: SearchNotice) -> Notice {
    let (msg, level) = match n {
        SearchNotice::Wrapped { bottom: true } => (Msg::Label(Label::EditorSearchWrappedBottom), Level::Warning),
        SearchNotice::Wrapped { bottom: false } => (Msg::Label(Label::EditorSearchWrappedTop), Level::Warning),
        SearchNotice::NotFound(pattern) => (Msg::EditorSearchNotFound { pattern }, Level::Error),
        SearchNotice::Invalid(error) => (Msg::EditorSearchInvalid { error }, Level::Error),
        SearchNotice::NoPrevious => (Msg::Label(Label::EditorSearchNoPrevious), Level::Error),
        SearchNotice::NoWord => (Msg::Label(Label::EditorSearchNoWord), Level::Error),
    };
    Notice::new(msg, level)
}
