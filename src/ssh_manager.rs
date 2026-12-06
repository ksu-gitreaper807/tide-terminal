use crate::{
    ssh_hosts::{self, Host},
    theme,
    ui::track,
};
use anyhow::{Context, Result, ensure};
use crossbeam_channel::Receiver;
use eframe::egui::{self, Rect};
use std::collections::BTreeMap;

struct Draft {
    original: Option<Host>,
    host: Host,
    port: String,
    confirm_remove: bool,
}

impl Draft {
    fn new(original: Option<Host>) -> Self {
        let host = original.clone().unwrap_or_default();
        let port = host.port.map(|port| port.to_string()).unwrap_or_default();
        Self {
            original,
            host,
            port,
            confirm_remove: false,
        }
    }

    fn edited_host(&self) -> Result<Host> {
        let mut host = self.host.clone();
        for value in [
            &mut host.name,
            &mut host.host,
            &mut host.user,
            &mut host.group,
            &mut host.identity_file,
        ] {
            *value = value.trim().to_owned();
        }
        let port = self.port.trim();
        if !port.is_empty() {
            let port = port
                .parse::<u16>()
                .context("Port must be between 1 and 65535")?;
            ensure!(port > 0, "Port must be between 1 and 65535");
            host.port = Some(port);
        } else {
            host.port = None;
        }
        Ok(host)
    }
}

#[derive(Default)]
pub struct Manager {
    pub open: bool,
    pub error: Option<String>,
    search_focus: bool,
    query: String,
    saved: Vec<Host>,
    aliases: Vec<Host>,
    loading: Option<Receiver<Result<Vec<Host>>>>,
    discovery_error: Option<String>,
    draft: Option<Draft>,
}

impl Manager {
    pub fn open(&mut self, ctx: &egui::Context) {
        *self = Self {
            open: true,
            search_focus: true,
            ..Self::default()
        };
        match ssh_hosts::load(&ssh_hosts::store_path()) {
            Ok(hosts) => self.saved = hosts,
            Err(error) => self.error = Some(format!("{error:#}")),
        }
        if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            let ctx = ctx.clone();
            let (tx, rx) = crossbeam_channel::bounded(1);
            std::thread::spawn(move || {
                let hosts = ssh_hosts::aliases(std::path::Path::new(&home))
                    .map(|aliases| aliases.iter().map(|alias| Host::alias(alias)).collect());
                let _ = tx.send(hosts);
                ctx.request_repaint();
            });
            self.loading = Some(rx);
        }
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        rects: &mut BTreeMap<String, Rect>,
        width: f32,
        height: f32,
    ) -> Option<Host> {
        if let Some(result) = self.loading.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.loading = None;
            match result {
                Ok(hosts) => self.aliases = hosts,
                Err(error) => self.discovery_error = Some(format!("{error:#}")),
            }
        }
        let mut selected = None;
        let mut close = false;
        let modal = theme::dialog(ctx, "ssh_manager").show(ctx, |ui| {
            ui.set_width(width);
            close = theme::heading(ui, "SSH Manager");
            if let Some(draft) = &mut self.draft {
                let result = edit(ui, rects, draft, height);
                match result {
                    Edit::Wait => (),
                    Edit::Cancel => {
                        self.draft = None;
                        self.error = None;
                    }
                    Edit::Save | Edit::Remove => {
                        let replacement = if result == Edit::Save {
                            draft.edited_host().map(Some)
                        } else {
                            Ok(None)
                        };
                        match replacement.and_then(|host| {
                            ssh_hosts::change(
                                &ssh_hosts::store_path(),
                                draft.original.as_ref(),
                                host,
                            )
                        }) {
                            Ok(hosts) => {
                                self.saved = hosts;
                                self.query.clear();
                                self.draft = None;
                                self.error = None;
                                self.search_focus = true;
                            }
                            Err(error) => self.error = Some(format!("{error:#}")),
                        }
                    }
                }
            } else {
                ui.horizontal(|ui| {
                    let search = track(
                        rects,
                        "ssh_query",
                        ui.add(
                            egui::TextEdit::singleline(&mut self.query)
                                .desired_width((width - 135.).max(100.))
                                .hint_text(theme::hint("Search by host, user, or group")),
                        ),
                    );
                    if self.search_focus {
                        search.request_focus();
                        self.search_focus = false;
                    }
                    if track(rects, "ssh_add", ui.add(theme::primary("Add host"))).clicked() {
                        self.draft = Some(Draft::new(None));
                        self.error = None;
                    }
                });
                let query = self.query.trim().to_lowercase();
                egui::ScrollArea::vertical()
                    .id_salt("ssh_hosts_list")
                    .max_height(height)
                    .show(ui, |ui| {
                        let saved = self.saved.iter().filter(|host| host.matches(&query));
                        let aliases = self.aliases.iter().filter(|host| host.matches(&query));
                        let mut empty = true;
                        for (title, editable, hosts) in [
                            ("Saved hosts", true, saved.collect::<Vec<_>>()),
                            ("OpenSSH aliases", false, aliases.collect()),
                        ] {
                            if hosts.is_empty() {
                                continue;
                            }
                            empty = false;
                            ui.add_space(10.);
                            theme::section(ui, title);
                            for (index, host) in hosts.into_iter().enumerate() {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ui.available_width(), 42.),
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let prefix = if editable { "saved" } else { "alias" };
                                        if track(
                                            rects,
                                            &format!("ssh_{prefix}_{index}"),
                                            ui.button("Connect"),
                                        )
                                        .clicked()
                                        {
                                            selected = Some(host.clone());
                                        }
                                        if editable
                                            && track(
                                                rects,
                                                &format!("ssh_edit_{index}"),
                                                ui.button("Edit"),
                                            )
                                            .clicked()
                                        {
                                            self.draft = Some(Draft::new(Some(host.clone())));
                                            self.error = None;
                                        }
                                        ui.allocate_ui_with_layout(
                                            ui.available_size(),
                                            egui::Layout::top_down(egui::Align::Min),
                                            |ui| {
                                                ui.add(egui::Label::new(&host.name).truncate());
                                                if editable {
                                                    let user = if host.user.is_empty() {
                                                        String::new()
                                                    } else {
                                                        format!("{}@", host.user)
                                                    };
                                                    let port = host
                                                        .port
                                                        .map(|port| format!("  ·  Port {port}"))
                                                        .unwrap_or_default();
                                                    let group = if host.group.is_empty() {
                                                        String::new()
                                                    } else {
                                                        format!("  ·  {}", host.group)
                                                    };
                                                    ui.add(
                                                        egui::Label::new(theme::hint(&format!(
                                                            "{user}{}{port}{group}",
                                                            host.host
                                                        )))
                                                        .truncate(),
                                                    );
                                                }
                                            },
                                        );
                                    },
                                );
                                ui.separator();
                            }
                        }
                        if empty && self.loading.is_none() {
                            ui.label(theme::hint(if query.is_empty() {
                                "Add a host to open it from here."
                            } else {
                                "No matching hosts"
                            }));
                        }
                        if self.loading.is_some() {
                            ui.label(theme::hint("Reading OpenSSH aliases…"));
                        }
                        if let Some(error) = &self.discovery_error {
                            ui.label(theme::hint(error));
                        }
                    });
            }
            if let Some(error) = &self.error {
                ui.colored_label(theme::DANGER, error);
            }
        });
        if close || modal.should_close() {
            self.open = false;
        }
        selected
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    Wait,
    Cancel,
    Save,
    Remove,
}

fn edit(
    ui: &mut egui::Ui,
    rects: &mut BTreeMap<String, Rect>,
    draft: &mut Draft,
    height: f32,
) -> Edit {
    let mut action = Edit::Wait;
    egui::ScrollArea::vertical()
        .id_salt("ssh_host_editor")
        .max_height(height)
        .show(ui, |ui| {
            egui::Grid::new("ssh_host_inputs")
                .num_columns(2)
                .spacing([14., 9.])
                .show(ui, |ui| {
                    for (id, label, hint, value) in [
                        (
                            "ssh_name",
                            "Display name",
                            "Work server",
                            &mut draft.host.name,
                        ),
                        (
                            "ssh_host",
                            "Host or alias",
                            "server.example.org",
                            &mut draft.host.host,
                        ),
                        (
                            "ssh_user",
                            "Username",
                            "OpenSSH default",
                            &mut draft.host.user,
                        ),
                        ("ssh_port", "Port", "OpenSSH default", &mut draft.port),
                        ("ssh_group", "Group", "Optional", &mut draft.host.group),
                        (
                            "ssh_identity",
                            "Identity file",
                            "OpenSSH default or path to key",
                            &mut draft.host.identity_file,
                        ),
                    ] {
                        ui.label(label);
                        track(
                            rects,
                            id,
                            ui.add(
                                egui::TextEdit::singleline(value)
                                    .id_salt(id)
                                    .desired_width((ui.available_width() - 20.).max(120.))
                                    .hint_text(theme::hint(hint)),
                            ),
                        );
                        ui.end_row();
                    }
                });
        });
    ui.add_space(10.);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if track(rects, "ssh_save", ui.add(theme::primary("Save host"))).clicked() {
            action = Edit::Save;
        }
        if track(rects, "ssh_cancel", ui.button("Cancel")).clicked() {
            action = Edit::Cancel;
        }
        if draft.original.is_some() {
            let label = if draft.confirm_remove {
                "Confirm remove"
            } else {
                "Remove"
            };
            if track(rects, "ssh_remove", ui.button(label)).clicked() {
                if draft.confirm_remove {
                    action = Edit::Remove;
                }
                draft.confirm_remove = true;
            }
        }
    });
    action
}
