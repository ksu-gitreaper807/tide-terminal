//! Monitor presentation and visibility scheduling for the active Tide tab.
use eframe::egui::{self, Color32, FontId, Pos2, Rect, RichText, Stroke, Vec2};
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};
use tide_terminal::{
    config::ResourceMonitor,
    monitor::{Monitor, Process, Rates, Sampling, Snapshot, Status},
    session::Session,
};

const HISTORY_CAPACITY: usize = 120;

#[derive(Default)]
pub struct MonitorView {
    worker: Monitor,
    target: Option<(u64, Sampling)>,
    generation: u64,
    due: Option<Instant>,
    data: SidebarData,
}

impl MonitorView {
    pub fn update(
        &mut self,
        ctx: &egui::Context,
        session: Option<&Session>,
        settings: &ResourceMonitor,
    ) {
        let session = session.filter(|session| session.is_running());
        let sampling = Sampling {
            interval: Duration::from_millis(settings.sample_ms),
            discovery: Duration::from_millis(settings.discovery_ms),
            pss: settings.pss.then(|| Duration::from_millis(settings.pss_ms)),
        };
        let target = session.map(|session| (session.id, sampling));
        if self.target != target {
            self.target = target;
            self.generation = self.generation.wrapping_add(1);
            self.due = None;
            self.data.clear();
        }
        if let Some((generation, snapshot)) = self.worker.poll()
            && generation == self.generation
            && self.target.is_some()
        {
            self.data.publish(snapshot);
        }
        let Some(session) = session else {
            self.data.waiting = false;
            return;
        };
        self.data.waiting = true;
        let now = Instant::now();
        if let Some(due) = self.due
            && due > now
        {
            ctx.request_repaint_after(due - now);
            return;
        }
        let wake = ctx.clone();
        match self.worker.request(
            session.monitor_target(),
            sampling,
            self.generation,
            move || {
                wake.request_repaint();
            },
        ) {
            Ok(true) => {
                self.due = Some(now + sampling.interval);
                ctx.request_repaint_after(sampling.interval);
            }
            Ok(false) => {} // The in-flight request will wake the window.
            Err(_) => {
                self.data.unavailable = true;
                self.due = Some(now + sampling.interval);
                ctx.request_repaint_after(sampling.interval);
            }
        }
    }

    pub fn data(&self) -> &SidebarData {
        &self.data
    }

    /// Diagnostic state for the GUI tests. Never include command arguments here.
    pub fn qa_snapshot(&self) -> serde_json::Value {
        let Some((session, _)) = self.target else {
            return serde_json::Value::Null;
        };
        let snapshot = self.data.snapshot.as_ref();
        serde_json::json!({
            "session": session, "samples": self.data.samples,
            "history": self.data.history.samples.len(),
            "status": snapshot.map(|s| match s.status {
                Status::Active => "active", Status::Idle => "idle", Status::Unavailable => "unavailable",
            }),
            "processes": snapshot.map(|s| s.processes.len()),
            "group": snapshot.and_then(|s| s.group),
            "cpu": snapshot.and_then(|s| s.cpu),
            "rss": snapshot.and_then(|s| s.resident),
            "network_rx": snapshot.and_then(|s| s.network.received),
            "network_tx": snapshot.and_then(|s| s.network.sent),
            "network_sockets": snapshot.and_then(|s|s.network.sockets),
            "nested_terminal": snapshot.is_some_and(|s|s.nested_terminal),
            "restricted_io": snapshot.is_some_and(|s|s.restricted_io),
            "scope_write_total": snapshot.and_then(|s|s.scoped_storage.map(|io|io.total_write)),
            "collector_ms": snapshot.map(|s| s.collect_time.as_secs_f64() * 1000.),
        })
    }
}

#[derive(Clone, Copy)]
struct HistorySample {
    cpu: Option<f64>,
    memory: Option<f64>,
    read: Option<f64>,
    write: Option<f64>,
    network_rx: Option<f64>,
    network_tx: Option<f64>,
}

#[derive(Default)]
struct History {
    samples: VecDeque<HistorySample>,
}

impl History {
    fn push(&mut self, sample: HistorySample) {
        if self.samples.len() == HISTORY_CAPACITY {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }
}

#[derive(Default)]
pub struct SidebarData {
    snapshot: Option<Snapshot>,
    history: History,
    tree: ProcessTree,
    samples: u64,
    waiting: bool,
    unavailable: bool,
}

impl SidebarData {
    fn clear(&mut self) {
        self.snapshot = None;
        self.history.samples.clear();
        self.tree = ProcessTree::default();
        self.samples = 0;
        self.unavailable = false;
    }

    fn publish(&mut self, snapshot: Snapshot) {
        if snapshot.status != Status::Active
            || self.snapshot.as_ref().is_none_or(|old| {
                old.status != Status::Active
                    || old.workload != snapshot.workload
                    || old.scoped_storage.is_some() != snapshot.scoped_storage.is_some()
            })
        {
            self.history.samples.clear();
        }
        self.samples += 1;
        if snapshot.status == Status::Active {
            self.history.push(HistorySample {
                cpu: snapshot.cpu,
                memory: snapshot.resident.map(|bytes| bytes as f64),
                read: snapshot
                    .scoped_storage
                    .map_or(snapshot.io.storage_read, |io| io.read),
                write: snapshot
                    .scoped_storage
                    .map_or(snapshot.io.storage_write, |io| io.write),
                network_rx: snapshot.network.received,
                network_tx: snapshot.network.sent,
            });
        }
        self.tree = ProcessTree::from_processes(&snapshot.processes);
        self.snapshot = Some(snapshot);
        self.unavailable = false;
    }
}

#[derive(Default)]
struct ProcessTree {
    roots: Vec<usize>,
    children: Vec<Vec<usize>>,
}

impl ProcessTree {
    fn from_processes(processes: &[Process]) -> Self {
        let indices: BTreeMap<_, _> = processes
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.pid, i))
            .collect();
        let mut tree = Self {
            roots: Vec::new(),
            children: vec![Vec::new(); processes.len()],
        };
        for (index, process) in processes.iter().enumerate() {
            if let Some(&parent) = indices.get(&process.parent)
                && parent != index
                && processes[parent].id.started <= process.id.started
            {
                tree.children[parent].push(index);
            } else {
                tree.roots.push(index);
            }
        }
        tree
    }

    fn show(&self, ui: &mut egui::Ui, snapshot: &Snapshot, index: usize, depth: usize) {
        let process = &snapshot.processes[index];
        let label = format!(
            "{}  ·  {}  ·  {}",
            process.name,
            process.id.pid,
            percent(process.cpu)
        );
        egui::CollapsingHeader::new(label)
            .id_salt((snapshot.workload, process.id))
            .show(ui, |ui| {
                ui.small(format!(
                    "Parent {}   Group {}   State {}",
                    process.parent, process.group, process.state
                ));
                ui.small(format!(
                    "{} threads   Elapsed {}",
                    process
                        .threads
                        .map_or_else(|| "—".into(), |n| n.to_string()),
                    elapsed(process.elapsed)
                ));
                if let Some(arguments) = &process.command_line {
                    ui.label(RichText::new(arguments).monospace().small());
                }
                ui.small(format!(
                    "CPU time {} ({} user, {} kernel)",
                    seconds(
                        process
                            .user
                            .zip(process.kernel)
                            .map(|(user, kernel)| user + kernel)
                    ),
                    seconds(process.user),
                    seconds(process.kernel)
                ));
                ui.small(format!(
                    "RSS {}   Virtual {}",
                    bytes(process.resident),
                    bytes(process.virtual_bytes)
                ));
                if process.pss.is_some() {
                    ui.small(format!("PSS {}", bytes(process.pss)));
                }
                io_values(ui, process.io);
                ui.small(format!(
                    "Cancelled writes {}",
                    process
                        .canceled_write
                        .map_or_else(|| "—".into(), |n| format!("{n:+} B"))
                ));
                if depth < 32 {
                    for &child in &self.children[index] {
                        self.show(ui, snapshot, child, depth + 1);
                    }
                } else if !self.children[index].is_empty() {
                    ui.small("Further descendants are included in the totals.");
                }
            });
    }
}

pub struct Sidebar;

impl Sidebar {
    pub fn show(
        ctx: &egui::Context,
        session: u64,
        data: &SidebarData,
        toolbar_bottom: f32,
        settings: &ResourceMonitor,
        (background, ink): ([u8; 3], [u8; 3]),
    ) -> (Rect, bool) {
        let light =
            u32::from(background[0]) + u32::from(background[1]) + u32::from(background[2]) > 400;
        let ink = Color32::from_rgb(ink[0], ink[1], ink[2]);
        let fill = if light {
            Color32::from_rgb(244, 247, 251)
        } else {
            Color32::from_rgb(25, 30, 38)
        };
        let line = if light {
            Color32::from_rgb(204, 216, 230)
        } else {
            Color32::from_rgb(54, 66, 82)
        };
        let blue = if light {
            Color32::from_rgb(33, 91, 169)
        } else {
            Color32::from_rgb(127, 183, 251)
        };
        let green = if light {
            Color32::from_rgb(24, 111, 96)
        } else {
            Color32::from_rgb(111, 218, 174)
        };
        let max_width = (ctx.screen_rect().width() * 0.52).clamp(220., 640.);
        let mut close = false;
        let response = egui::SidePanel::right(egui::Id::new(("resource_sidebar", session)))
            .resizable(true)
            .width_range(220. ..=max_width)
            .default_width(settings.width.min(max_width))
            .frame(
                egui::Frame::NONE
                    .fill(fill)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                *ui.visuals_mut() = if light {
                    egui::Visuals::light()
                } else {
                    egui::Visuals::dark()
                };
                ui.visuals_mut().override_text_color = Some(ink);
                ui.spacing_mut().item_spacing.y = 7.;
                ui.add_space((toolbar_bottom + 8. - ui.cursor().top()).max(0.));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Resource monitor").strong().size(16.));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = ui
                            .small_button("×")
                            .on_hover_text("Hide resource monitor")
                            .clicked();
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        let Some(snapshot) = &data.snapshot else {
                            ui.label(if data.unavailable {
                                "Resource readings are unavailable."
                            } else if data.waiting {
                                "Waiting for a resource sample…"
                            } else {
                                "No foreground command is running."
                            });
                            return;
                        };
                        match snapshot.status {
                            Status::Idle => {
                                ui.label("No foreground command is running.");
                                return;
                            }
                            Status::Unavailable => {
                                ui.label("Foreground workload is unavailable.");
                                return;
                            }
                            Status::Active => {}
                        }
                        let leader = snapshot
                            .processes
                            .iter()
                            .find(|p| Some(p.id.pid) == snapshot.group)
                            .or_else(|| snapshot.processes.first());
                        if let Some(leader) = leader {
                            ui.label(RichText::new(&leader.name).strong().size(18.));
                            ui.small(format!(
                                "Group {}   {} {}   {} elapsed",
                                snapshot.group.unwrap_or(leader.group),
                                snapshot.processes.len(),
                                if snapshot.processes.len() == 1 {
                                    "process"
                                } else {
                                    "processes"
                                },
                                elapsed(
                                    snapshot
                                        .processes
                                        .iter()
                                        .map(|p| p.elapsed)
                                        .max()
                                        .unwrap_or_default()
                                )
                            ));
                        }

                        ui.add_space(16.);
                        ui.strong("CPU");
                        ui.label(format!(
                            "{} of one core   {} of machine",
                            percent(snapshot.cpu),
                            percent(
                                snapshot
                                    .cpu
                                    .zip(snapshot.logical_cpus)
                                    .map(|(cpu, cores)| cpu / f64::from(cores))
                            )
                        ));
                        graph(
                            ui,
                            &data.history,
                            &[(|p| p.cpu, blue)],
                            100.,
                            line,
                            |limit| percent(Some(limit)),
                        );

                        ui.add_space(16.);
                        ui.strong("Memory");
                        ui.label(format!(
                            "{} RSS estimate   {} RAM",
                            bytes(snapshot.resident),
                            bytes(snapshot.ram)
                        ));
                        ui.small(format!(
                            "{} of RAM   Peak {}   Virtual {}",
                            percent(
                                snapshot
                                    .resident
                                    .zip(snapshot.ram)
                                    .filter(|(_, ram)| *ram > 0)
                                    .map(|(resident, ram)| 100. * resident as f64 / ram as f64)
                            ),
                            bytes(snapshot.peak_resident),
                            bytes(snapshot.virtual_bytes)
                        ));
                        if settings.pss {
                            ui.small(format!("PSS {}", bytes(snapshot.pss)));
                        }
                        graph(
                            ui,
                            &data.history,
                            &[(|p| p.memory, blue)],
                            1024. * 1024.,
                            line,
                            size,
                        );

                        ui.add_space(16.);
                        ui.strong("Disk I/O");
                        if let Some(storage) = snapshot.scoped_storage {
                            let mut io = snapshot.io;
                            io.storage_read = storage.read;
                            io.storage_write = storage.write;
                            io_values(ui, io);
                            ui.small(format!(
                                "Scope totals  ↓ {}   ↑ {}",
                                bytes(Some(storage.total_read)),
                                bytes(Some(storage.total_write))
                            ));
                            ui.small(if storage.partial {
                                "Storage from the sudo scope · partial or warming up"
                            } else {
                                "Storage from the sudo scope"
                            });
                            ui.small("Linux still restricts some per-process I/O details.");
                        } else {
                            io_values(ui, snapshot.io);
                            ui.small(format!(
                                "Observed totals  ↓ {}   ↑ {}",
                                bytes(snapshot.total_read),
                                bytes(snapshot.total_write)
                            ));
                            if snapshot.restricted_io {
                                ui.small("Linux restricts disk I/O details for some processes.");
                            } else if snapshot.io_partial {
                                ui.small("I/O coverage is partial or still warming up.");
                            }
                        }
                        graph(
                            ui,
                            &data.history,
                            &[(|p| p.read, blue), (|p| p.write, green)],
                            1024.,
                            line,
                            |value| throughput(Some(value)),
                        );
                        ui.horizontal(|ui| {
                            ui.colored_label(blue, "↓ Storage read");
                            ui.colored_label(green, "↑ Storage write");
                        });
                        ui.add_space(16.);
                        ui.strong("Network · TCP");
                        ui.small(format!(
                            "↓ Receive {}   ↑ Send {}",
                            throughput(snapshot.network.received),
                            throughput(snapshot.network.sent)
                        ));
                        ui.small(format!(
                            "Observed totals  ↓ {}   ↑ {}",
                            bytes(snapshot.network.total_received),
                            bytes(snapshot.network.total_sent)
                        ));
                        if let Some(sockets) = snapshot.network.sockets {
                            ui.small(format!(
                                "{sockets} visible TCP {}",
                                if sockets == 1 { "socket" } else { "sockets" }
                            ));
                        }
                        if snapshot.network.partial {
                            ui.small("Some socket details are restricted or unavailable.");
                        }
                        graph(
                            ui,
                            &data.history,
                            &[(|p| p.network_rx, blue), (|p| p.network_tx, green)],
                            1024.,
                            line,
                            |limit| throughput(Some(limit)),
                        );
                        ui.add_space(16.);
                        ui.strong("Process tree");
                        if snapshot.nested_terminal {
                            ui.small("Includes the command running in a nested terminal.");
                        }
                        for &root in &data.tree.roots {
                            data.tree.show(ui, snapshot, root, 0);
                        }
                    });
            });
        (response.response.rect, close)
    }
}

type Series = (fn(&HistorySample) -> Option<f64>, Color32);

fn graph(
    ui: &mut egui::Ui,
    history: &History,
    series: &[Series],
    floor: f64,
    line: Color32,
    scale_label: impl Fn(f64) -> String,
) {
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 38.), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter_at(rect);
    let limit = series
        .iter()
        .flat_map(|(value, _)| history.samples.iter().filter_map(value))
        .fold(floor, f64::max);
    painter.hline(rect.x_range(), rect.bottom(), Stroke::new(1_f32, line));
    painter.hline(rect.x_range(), rect.center().y, Stroke::new(1_f32, line));
    painter.text(
        rect.right_top(),
        egui::Align2::RIGHT_TOP,
        scale_label(limit),
        FontId::proportional(10.),
        ui.visuals().text_color(),
    );
    for (value, color) in series {
        let mut previous = None;
        for (index, point) in history.samples.iter().enumerate() {
            let next = value(point).map(|value| {
                let slots = HISTORY_CAPACITY - history.samples.len() + index;
                Pos2::new(
                    rect.left() + rect.width() * slots as f32 / (HISTORY_CAPACITY - 1) as f32,
                    rect.bottom() - rect.height() * (value / limit).clamp(0., 1.) as f32,
                )
            });
            if let (Some(a), Some(b)) = (previous, next) {
                painter.line_segment([a, b], Stroke::new(1.5_f32, *color));
            }
            previous = next;
        }
    }
}

fn io_values(ui: &mut egui::Ui, io: Rates) {
    ui.small(format!(
        "Storage  ↓ {}   ↑ {}",
        throughput(io.storage_read),
        throughput(io.storage_write)
    ));
    ui.small(format!(
        "Logical   ↓ {}   ↑ {}",
        throughput(io.logical_read),
        throughput(io.logical_write)
    ));
    let calls = |n: Option<f64>| n.map_or_else(|| "—".into(), |n| format!("{n:.1}/s"));
    ui.small(format!(
        "Syscalls  ↓ {}   ↑ {}",
        calls(io.reads),
        calls(io.writes)
    ));
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.1}%"))
}

fn seconds(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.2}s"))
}

fn elapsed(value: Duration) -> String {
    let secs = value.as_secs();
    if secs >= 3600 {
        format!("{}h {:02}m", secs / 3600, secs / 60 % 60)
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

fn bytes(value: Option<u64>) -> String {
    value.map_or_else(|| "—".into(), |value| size(value as f64))
}

fn throughput(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{}/s", size(value)))
}

fn size(mut value: f64) -> String {
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if value < 1024. || unit == "TiB" {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.;
    }
    unreachable!()
}
