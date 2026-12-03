//! Settings → Cloud sync: connect Google Drive, set the passphrase, and
//! push / pull the setup. The moving parts live in `rgrip_core::sync`.

use super::*;
use rgrip_core::sync::{self, Action as SyncAction, Plan, Report, SyncConfig};

pub(super) struct SyncDialog {
    /// What is saved on disk (sign-in, last sync).
    cfg: SyncConfig,
    /// Edit buffers; the passphrase starts as the saved one.
    passphrase: String,
    confirm: String,
    /// What the worker is doing right now.
    busy: Option<&'static str>,
    report: Option<Report>,
    error: Option<String>,
}

impl SyncDialog {
    fn new() -> Self {
        let cfg = sync::load_config();
        Self { passphrase: cfg.passphrase.clone(), confirm: String::new(), cfg, busy: None, report: None, error: None }
    }

    /// A passphrase that isn't the saved one is typed twice.
    fn needs_confirm(&self) -> bool {
        self.passphrase != self.cfg.passphrase
    }
}

#[cfg(debug_assertions)]
impl SyncDialog {
    /// Screenshot scenes: a connected dialog, with a conflict to resolve
    /// (`conflict`) or in sync. Nothing is read from or written to disk.
    pub(super) fn demo(conflict: bool) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default();
        let cfg = SyncConfig {
            google: Some(sync::google::GoogleAuth { email: "you@example.com".into(), ..Default::default() }),
            passphrase: "demo".into(),
            base: None,
            last_synced: Some(now - 3 * 3600),
        };
        let plan = if conflict { Plan::Conflict } else { Plan::InSync };
        let report = Report { plan, moved: None, remote_modified: Some("2026-12-03T09:41:07.123Z".into()) };
        Self { passphrase: cfg.passphrase.clone(), confirm: String::new(), cfg, busy: None, report: Some(report), error: None }
    }
}

/// "5 min ago", from unix seconds.
fn ago(then: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(then);
    match now.saturating_sub(then) {
        0..=59 => "just now".into(),
        s @ 60..=3599 => format!("{} min ago", s / 60),
        s @ 3600..=86399 => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / 86400),
    }
}

impl App {
    pub(super) fn open_sync(&mut self) {
        self.sync_dialog = Some(SyncDialog::new());
        if self.sync_dialog.as_ref().is_some_and(|d| d.cfg.google.is_some()) {
            self.sync_start(SyncAction::Check);
        }
    }

    /// Run `action` on the worker, saving the passphrase first.
    fn sync_start(&mut self, action: SyncAction) {
        let Some(d) = &mut self.sync_dialog else { return };
        if action != SyncAction::Check {
            if d.passphrase.is_empty() {
                d.error = Some("Enter a passphrase: it encrypts everything before it is uploaded".into());
                return;
            }
            if d.needs_confirm() && d.confirm != d.passphrase {
                d.error = Some("The two passphrases don't match".into());
                return;
            }
            let mut cfg = sync::load_config();
            cfg.passphrase = d.passphrase.clone();
            if let Err(e) = sync::save_config(&cfg) {
                d.error = Some(format!("Could not save: {e}"));
                return;
            }
            d.cfg = cfg;
            d.confirm.clear();
        }
        d.error = None;
        d.busy = Some(match action {
            SyncAction::Check => "Checking…",
            SyncAction::Sync => "Syncing…",
            SyncAction::Push => "Uploading…",
            SyncAction::Pull => "Downloading…",
        });
        self.worker.send(Cmd::Sync(action));
    }

    pub(super) fn on_sync_connected(&mut self, result: Result<String, String>) {
        let Some(d) = &mut self.sync_dialog else { return };
        d.busy = None;
        d.cfg = sync::load_config();
        match result {
            Ok(_) => self.sync_start(SyncAction::Check),
            Err(e) => d.error = Some(e),
        }
    }

    pub(super) fn on_sync_done(&mut self, action: SyncAction, result: Result<Report, String>) {
        let pulled = matches!(&result, Ok(r) if r.moved == Some(Plan::Pull));
        if pulled {
            self.reload_synced();
        }
        match &result {
            Ok(r) if r.moved.is_some() => self.toast = Some((r.summary().to_string(), theme::OK(), Instant::now())),
            Err(e) if self.sync_dialog.is_none() => self.toast = Some((e.clone(), theme::ERROR(), Instant::now())),
            _ => {}
        }
        let Some(d) = &mut self.sync_dialog else { return };
        d.busy = None;
        d.cfg = sync::load_config();
        match result {
            // What was just moved leaves both sides equal.
            Ok(r) if r.moved.is_some() => d.report = Some(Report { plan: Plan::InSync, moved: None, remote_modified: r.remote_modified }),
            Ok(r) => d.report = Some(r),
            // A failed background check isn't worth an alarm.
            Err(e) => {
                if action != SyncAction::Check || d.report.is_none() {
                    d.error = Some(e);
                }
            }
        }
    }

    /// Pick up what a pull wrote: settings, commands, connections, queries.
    fn reload_synced(&mut self) {
        self.settings = config::load_settings();
        theme::set_themes(&self.egui_ctx, &self.settings.dark_theme, &self.settings.light_theme);
        theme::set_choice(&self.egui_ctx, self.settings.theme);
        rgrip_core::commands::set_active(config::load_commands().unwrap_or_else(rgrip_core::commands::defaults));

        let (loaded, folders) = config::load_connections();
        let mut old: HashMap<String, Conn> = std::mem::take(&mut self.conns).into_iter().map(|c| (c.cfg.id.clone(), c)).collect();
        let mut reconnect = Vec::new();
        for cfg in loaded {
            match old.remove(&cfg.id) {
                Some(conn) if conn.cfg == cfg => self.conns.push(conn),
                Some(mut conn) => {
                    let was_connected = !matches!(conn.status, Status::Disconnected);
                    self.worker.send(Cmd::Disconnect(cfg.id.clone()));
                    conn.cfg = cfg;
                    conn.status = Status::Disconnected;
                    conn.clear_cache();
                    if was_connected {
                        reconnect.push(conn.cfg.id.clone());
                    }
                    self.conns.push(conn);
                }
                None => self.conns.push(Conn::new(cfg)),
            }
        }
        // Connections that are gone from the synced setup.
        for id in old.into_keys() {
            self.worker.send(Cmd::Disconnect(id.clone()));
            while let Some(i) = self.tabs.iter().position(|t| t.conn == id) {
                self.close_tab(i);
            }
        }
        for id in reconnect {
            if let Some(ci) = self.conn_index(&id) {
                self.apply(Action::Connect(ci));
            }
        }
        self.conn_folders = conn_folders(&self.conns, &folders);
        self.reload_queries();
    }

    pub(super) fn sync_ui(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.sync_dialog else { return };
        let (mut close, mut connect, mut disconnect) = (false, false, false);
        let mut run = None;
        let busy = d.busy.is_some();
        let modal = egui::Modal::new(Id::new("cloud-sync"))
            .frame(Frame::new().fill(theme::SURFACE()).stroke(Stroke::new(1.0_f32, theme::BORDER())).corner_radius(12).inner_margin(Margin::same(20)))
            .show(ctx, |ui| {
                ui.set_width(440.0);
                ui.label(RichText::new("Cloud sync").heading().color(theme::TEXT()));
                ui.add_space(2.0);
                ui.label(
                    RichText::new("Keeps your connections (with passwords), folders, settings, saved queries and slash commands the same on every Mac. They are encrypted with your passphrase before they leave this one.")
                        .size(12.5)
                        .color(theme::MUTED()),
                );
                ui.add_space(14.0);

                ui.label(RichText::new("Google Drive").size(12.0).color(theme::MUTED()));
                ui.add_space(2.0);
                ui.horizontal(|ui| match &d.cfg.google {
                    Some(g) => {
                        ui.label(RichText::new(if g.email.is_empty() { "Connected" } else { g.email.as_str() }).color(theme::TEXT()));
                        if ui.add_enabled(!busy, Button::new("Disconnect")).on_hover_text("Forget this sign-in and the passphrase on this Mac. The synced file stays in your Drive.").clicked() {
                            disconnect = true;
                        }
                    }
                    None => {
                        if ui.add_enabled(!busy, Button::new("Connect Google Drive…")).on_hover_text("Opens your browser. rgrip can only see its own hidden folder in your Drive.").clicked() {
                            connect = true;
                        }
                        if busy {
                            ui.spinner();
                            ui.label(RichText::new("Waiting for you in the browser…").size(12.0).color(theme::MUTED()));
                        }
                    }
                });

                if d.cfg.google.is_some() {
                    ui.add_space(14.0);
                    ui.label(RichText::new("Passphrase").size(12.0).color(theme::MUTED()));
                    ui.add_space(2.0);
                    ui.add(TextEdit::singleline(&mut d.passphrase).password(true).desired_width(f32::INFINITY).margin(Margin::symmetric(8, 6)));
                    if d.needs_confirm() {
                        ui.add_space(6.0);
                        ui.label(RichText::new("Type it again").size(12.0).color(theme::MUTED()));
                        ui.add_space(2.0);
                        ui.add(TextEdit::singleline(&mut d.confirm).password(true).desired_width(f32::INFINITY).margin(Margin::symmetric(8, 6)));
                    }
                    ui.add_space(4.0);
                    ui.label(RichText::new("Use the same passphrase on every Mac. If you lose it the synced data can't be recovered; the files on this Mac are unaffected.").size(11.5).color(theme::FAINT()));

                    ui.add_space(14.0);
                    let conflict = d.report.as_ref().is_some_and(|r| r.plan == Plan::Conflict);
                    ui.horizontal(|ui| {
                        if let Some(what) = d.busy {
                            ui.spinner();
                            ui.label(RichText::new(what).color(theme::MUTED()));
                        } else if let Some(r) = &d.report {
                            let color = if r.plan == Plan::Conflict { theme::ERROR() } else { theme::TEXT() };
                            ui.label(RichText::new(r.summary()).color(color));
                        }
                    });
                    let mut facts = Vec::new();
                    if let Some(t) = d.cfg.last_synced {
                        facts.push(format!("Last synced here {}", ago(t)));
                    }
                    if let Some(m) = d.report.as_ref().and_then(|r| r.remote_modified.as_deref()) {
                        facts.push(format!("Cloud copy changed {}", m.replace('T', " ").trim_end_matches('Z').split('.').next().unwrap_or_default()));
                    }
                    if !facts.is_empty() {
                        ui.label(RichText::new(facts.join(" · ")).size(11.5).color(theme::FAINT()));
                    }
                    ui.add_space(10.0);
                    if conflict && !busy {
                        ui.label(RichText::new("This Mac and the cloud copy both changed since the last sync. Choose which to keep; the other is replaced. (Before downloading, what's here is saved in the sync-backup folder.)").size(12.0).color(theme::MUTED()));
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button("Keep this Mac's  ↑").on_hover_text("Replace the cloud copy with what's on this Mac").clicked() {
                                run = Some(SyncAction::Push);
                            }
                            if ui.button("Keep the cloud's  ↓").on_hover_text("Replace what's on this Mac with the cloud copy").clicked() {
                                run = Some(SyncAction::Pull);
                            }
                        });
                    } else if ui.add_enabled(!busy, Button::new(RichText::new("Sync now").color(theme::BG())).fill(theme::ACCENT())).clicked() {
                        run = Some(SyncAction::Sync);
                    }
                }
                if let Some(e) = &d.error {
                    ui.add_space(8.0);
                    ui.label(RichText::new(e).color(theme::ERROR()));
                }
                ui.add_space(14.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                });
            });
        if connect {
            d.busy = Some("Connecting…");
            d.error = None;
            self.worker.send(Cmd::SyncConnect);
        }
        if disconnect {
            match sync::disconnect() {
                Ok(()) => *d = SyncDialog::new(),
                Err(e) => d.error = Some(e),
            }
        }
        if close || modal.should_close() {
            self.sync_dialog = None;
        }
        if let Some(a) = run {
            self.sync_start(a);
        }
    }
}
