#![windows_subsystem = "windows"]
use anyhow::{Result, bail};
use eframe::egui;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent, Session};
use std::{path::PathBuf, sync::{Arc, Mutex}};

type Handle = Arc<ManagedTorrent>;

struct App {
    rt: tokio::runtime::Runtime,
    session: Arc<Session>,
    input: String,
    out_dir: String,
    only: String,
    torrents: Arc<Mutex<Vec<Handle>>>,
    status: Arc<Mutex<String>>,
    start_paused: bool,
    stop_when_done: bool,
    down_limit: String,
    up_limit: String,
    confirm_delete: Option<Handle>,
}

fn limit(v: &str) -> Option<std::num::NonZeroU32> {
    v.trim().parse::<f64>().ok().filter(|m| *m > 0.0)
        .and_then(|m| std::num::NonZeroU32::new((m * 1048576.0).min(u32::MAX as f64) as u32))
}

fn fmt_bytes(b: u64) -> String {
    let b = b as f64;
    if b >= 1073741824.0 { format!("{:.2} GiB", b / 1073741824.0) } else { format!("{:.1} MiB", b / 1048576.0) }
}

fn default_dir() -> String {
    std::env::var("USERPROFILE").map(|h| format!("{h}\\Downloads")).unwrap_or_else(|_| ".".into())
}

/// Windows-unsafe names librqbit does not reject: drive/stream colons, reserved devices,
/// trailing dot/space (aliasing), control chars.
fn check_component(c: &str) -> Result<()> {
    let bad = c.is_empty() || c == "." || c == ".."
        || c.chars().any(|ch| ch.is_control() || "<>:\"/\\|?*".contains(ch))
        || c.ends_with('.') || c.ends_with(' ');
    let stem = c.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        // COM1-9 / LPT1-9, and the superscript ¹²³ forms Windows also treats as devices
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem[3..].chars().count() == 1
            && stem[3..].chars().all(|d| d.is_ascii_digit() || "¹²³".contains(d)));
    if bad || reserved { bail!("refused: unsafe file name in torrent: {c:?}"); }
    Ok(())
}

/// "a.dll, b.dll" -> indices of files whose name matches (case-insensitive); None = all
fn pick(filter: &str, names: impl Iterator<Item = String>) -> Option<Vec<usize>> {
    let want: Vec<String> = filter.split(',').map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect();
    if want.is_empty() { return None; }
    Some(names.enumerate().filter(|(_, n)| want.contains(&n.to_lowercase())).map(|(i, _)| i).collect())
}

impl App {
    /// forget the torrent (files kept, saved progress cleared), re-add: full re-scan of disk,
    /// then only missing pieces download; extra files in the folder are never touched
    fn recheck(&self, h: Handle) {
        let (session, list, status) = (self.session.clone(), self.torrents.clone(), self.status.clone());
        let filter = self.only.clone();
        *status.lock().unwrap() = "rechecking...".into();
        self.rt.spawn(async move {
            let r: Result<Handle> = async {
                let bytes = h.metadata.load_full().map(|m| m.torrent_bytes.clone())
                    .ok_or_else(|| anyhow::anyhow!("no metadata yet"))?;
                let dir = h.output_folder().display().to_string();
                let picked = h.with_metadata(|m| pick(&filter, m.file_infos.iter()
                    .map(|f| f.relative_filename.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())))?;
                let only_files = picked.or_else(|| h.only_files());
                session.delete(h.id().into(), false).await?;
                let opts = AddTorrentOptions { overwrite: true, output_folder: Some(dir), only_files, ..Default::default() };
                match session.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await? {
                    AddTorrentResponse::Added(_, n) | AddTorrentResponse::AlreadyManaged(_, n) => Ok(n),
                    AddTorrentResponse::ListOnly(_) => bail!("list only"),
                }
            }.await;
            let mut l = list.lock().unwrap();
            l.retain(|x| !Arc::ptr_eq(x, &h));
            match r {
                Ok(n) => { l.push(n); *status.lock().unwrap() = String::new(); }
                Err(e) => *status.lock().unwrap() = format!("recheck error: {e:#}"),
            }
        });
    }

    fn pause(&self, h: Handle) {
        let (s, st) = (self.session.clone(), self.status.clone());
        self.rt.spawn(async move { if let Err(e) = s.pause(&h).await { *st.lock().unwrap() = format!("pause error: {e:#}"); } });
    }

    fn resume(&self, h: Handle) {
        let (s, st) = (self.session.clone(), self.status.clone());
        self.rt.spawn(async move { if let Err(e) = s.unpause(&h).await { *st.lock().unwrap() = format!("resume error: {e:#}"); } });
    }

    /// stop and forget the torrent; delete_files also removes its downloaded data
    fn remove(&self, h: Handle, delete_files: bool) {
        let (s, list, st) = (self.session.clone(), self.torrents.clone(), self.status.clone());
        list.lock().unwrap().retain(|x| !Arc::ptr_eq(x, &h));
        self.rt.spawn(async move {
            if let Err(e) = s.delete(h.id().into(), delete_files).await { *st.lock().unwrap() = format!("remove error: {e:#}"); }
        });
    }

    fn add(&self, src: String) {
        let (session, list, status, out) =
            (self.session.clone(), self.torrents.clone(), self.status.clone(), self.out_dir.clone());
        let filter = self.only.clone();
        let paused = self.start_paused;
        *status.lock().unwrap() = "adding...".into();
        self.rt.spawn(async move {
            let r: Result<Handle> = async {
                let dir: String;
                let only_files: Option<Vec<usize>>;
                let add = if src.starts_with("magnet:") || src.starts_with("http") {
                    AddTorrent::from_url(src)
                } else {
                    AddTorrent::from_bytes(std::fs::read(&src)?)
                };
                // pass 1: metadata only, vet every filename before anything touches disk
                let peek = AddTorrentOptions { list_only: true, output_folder: Some(out.clone()), ..Default::default() };
                let bytes = match session.add_torrent(add, Some(peek)).await? {
                    AddTorrentResponse::AlreadyManaged(_, h) => return Ok(h),
                    AddTorrentResponse::Added(..) => bail!("unexpected add on list_only"),
                    AddTorrentResponse::ListOnly(r) => {
                        for fd in r.info.iter_file_details() {
                            if fd.attrs().symlink { bail!("refused: torrent contains a symlink"); }
                            for c in fd.filename.to_vec() { check_component(&c)?; }
                        }
                        only_files = pick(&filter, r.info.iter_file_details()
                            .map(|fd| fd.filename.to_vec().last().cloned().unwrap_or_default()));
                        if only_files.as_ref().is_some_and(|v| v.is_empty()) { bail!("no files match the Only files list"); }
                        // every torrent gets its own folder under the save dir
                        let name = r.info.name().map(|n| n.into_owned()).unwrap_or_else(|| r.info_hash.as_string());
                        let name: String = name.chars()
                            .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
                            .collect::<String>().trim_end_matches(['.', ' ']).to_string();
                        let name = if check_component(&name).is_ok() { name } else { r.info_hash.as_string() };
                        dir = std::path::Path::new(&out).join(name).display().to_string();
                        r.torrent_bytes
                    }
                };
                let opts = AddTorrentOptions { overwrite: true, output_folder: Some(dir), only_files, paused, ..Default::default() };
                match session.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await? {
                    AddTorrentResponse::Added(_, h) | AddTorrentResponse::AlreadyManaged(_, h) => Ok(h),
                    AddTorrentResponse::ListOnly(_) => bail!("list only"),
                }
            }
            .await;
            match r {
                Ok(h) => {
                    let mut l = list.lock().unwrap();
                    if !l.iter().any(|x| Arc::ptr_eq(x, &h)) { l.push(h); }
                    *status.lock().unwrap() = String::new();
                }
                Err(e) => *status.lock().unwrap() = format!("error: {e:#}"),
            }
        });
    }
}

impl eframe::App for App {
    fn on_exit(&mut self) {
        // pause + flush so the next start resumes instead of re-checking
        let s = self.session.clone();
        self.rt.block_on(async move { s.stop().await });
    }

    fn ui(&mut self, root: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        // drag and drop .torrent files
        let dropped: Vec<_> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        for p in dropped { self.add(p.display().to_string()); }

        egui::CentralPanel::default().show(root, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Rivulet");
                let on = librqbit::PUNCH_ENABLED.load(std::sync::atomic::Ordering::Relaxed);
                if ui.button(if on { "Hole punching: ON" } else { "Hole punching: OFF" }).clicked() {
                    librqbit::PUNCH_ENABLED.store(!on, std::sync::atomic::Ordering::Relaxed);
                }
            });
            ui.horizontal(|ui| {
                ui.label("Magnet / URL:");
                ui.add(egui::TextEdit::singleline(&mut self.input).desired_width(ui.available_width() - 60.0));
                if ui.button("Add").clicked() && !self.input.trim().is_empty() {
                    let s = self.input.trim().to_string();
                    self.input.clear();
                    self.add(s);
                }
            });
            ui.horizontal(|ui| {
                ui.label("Only files:");
                ui.add(egui::TextEdit::singleline(&mut self.only).hint_text("blank = all; e.g. a.dll, b.dll (applies on Add / Recheck)").desired_width(ui.available_width()));
            });
            ui.horizontal(|ui| {
                if ui.button("Open .torrent file...").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("torrent", &["torrent"]).pick_file() {
                        self.add(p.display().to_string());
                    }
                }
                ui.label("Save to:");
                ui.label(&self.out_dir);
                if ui.button("Change...").clicked() {
                    if let Some(p) = rfd::FileDialog::new().set_directory(&self.out_dir).pick_folder() {
                        self.out_dir = p.display().to_string();
                    }
                }
                if ui.button("Open folder").clicked() {
                    let _ = std::process::Command::new("explorer").arg(&self.out_dir).spawn();
                }
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.start_paused, "Add paused (don't auto-start)");
                ui.checkbox(&mut self.stop_when_done, "Stop when done (no seeding)");
            });
            ui.horizontal(|ui| {
                ui.label("Limit MiB/s  down:");
                let d = ui.add(egui::TextEdit::singleline(&mut self.down_limit).hint_text("none").desired_width(50.0));
                ui.label("up:");
                let u = ui.add(egui::TextEdit::singleline(&mut self.up_limit).hint_text("none").desired_width(50.0));
                if d.changed() { self.session.ratelimits.set_download_bps(limit(&self.down_limit)); }
                if u.changed() { self.session.ratelimits.set_upload_bps(limit(&self.up_limit)); }
                ui.separator();
                let all = self.torrents.lock().unwrap().clone();
                if ui.button("Pause all").clicked() { for h in &all { if !h.is_paused() { self.pause(h.clone()); } } }
                if ui.button("Resume all").clicked() { for h in &all { if h.is_paused() { self.resume(h.clone()); } } }
                if ui.button("Clear finished").on_hover_text("remove finished torrents, keep files").clicked() {
                    for h in all { if h.stats().finished { self.remove(h, false); } }
                }
            });
            let st = self.status.lock().unwrap().clone();
            if !st.is_empty() { ui.colored_label(egui::Color32::YELLOW, st); }
            ui.label("Tip: drag .torrent files onto this window.");
            ui.separator();

            let list = self.torrents.lock().unwrap().clone();
            egui::ScrollArea::vertical().show(ui, |ui| {
                for h in list {
                    let s = h.stats();
                    let frac = if s.total_bytes > 0 { s.progress_bytes as f32 / s.total_bytes as f32 } else { 0.0 };
                    let (speed, peers) = s.live.as_ref()
                        .map(|l| (l.download_speed.mbps, l.snapshot.peer_stats.live))
                        .unwrap_or((0.0, 0));
                    let hp = h.live().map(|l| l.punch_counts()).unwrap_or_default();
                    if let Ok(p) = std::env::var("RIVULET_STATS") {
                        let _ = std::fs::write(p, format!("peers {} punch {:?} bytes {}\n",
                            s.live.as_ref().map(|l| l.snapshot.peer_stats.live).unwrap_or(0), hp, s.progress_bytes));
                    }
                    let paused = h.is_paused();
                    if self.stop_when_done && s.finished && !paused
                        && matches!(s.state, librqbit::TorrentStatsState::Live) { self.pause(h.clone()); }
                    let name = h.name().unwrap_or_else(|| "(fetching metadata)".into());
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&name).strong());
                        if paused {
                            if ui.small_button("Resume").clicked() { self.resume(h.clone()); }
                        } else if ui.small_button("Stop").clicked() { self.pause(h.clone()); }
                        if ui.small_button("Recheck").clicked() { self.recheck(h.clone()); }
                        if ui.small_button("Folder").clicked() {
                            let _ = std::process::Command::new("explorer").arg(h.output_folder()).spawn();
                        }
                        if ui.small_button("Copy magnet").clicked() {
                            ui.ctx().copy_text(format!("magnet:?xt=urn:btih:{}&dn={}", h.info_hash().as_string(),
                                url::form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>()));
                        }
                        if ui.small_button("Remove").on_hover_text("forget torrent, keep files").clicked() { self.remove(h.clone(), false); }
                        if ui.small_button("Delete").on_hover_text("remove torrent AND its files").clicked() { self.confirm_delete = Some(h.clone()); }
                    });
                    let checking = matches!(s.state, librqbit::TorrentStatsState::Initializing { .. });
                    let up = s.live.as_ref().map(|l| l.upload_speed.mbps).unwrap_or(0.0);
                    let eta = s.live.as_ref().and_then(|l| l.time_remaining.as_ref()).map(|t| format!("  ETA {t}")).unwrap_or_default();
                    let ratio = if s.progress_bytes > 0 { s.uploaded_bytes as f64 / s.progress_bytes as f64 } else { 0.0 };
                    let text = if let Some(e) = &s.error { format!("error: {e}") } else if checking {
                        format!("checking existing files {:.1}% (peers connect after this)", frac * 100.0)
                    } else if paused {
                        format!("{}  {:.1}%  {} / {}", if s.finished { "done (stopped)" } else { "stopped" },
                            frac * 100.0, fmt_bytes(s.progress_bytes), fmt_bytes(s.total_bytes))
                    } else if s.finished {
                        format!("done, seeding  up {up:.2} MiB/s  ratio {ratio:.2}  peers {peers}")
                    } else {
                        format!("{:.1}%  {} / {}  down {speed:.2} up {up:.2} MiB/s{eta}  peers {peers}  punch {}/{}/{}/{}/{}",
                            frac * 100.0, fmt_bytes(s.progress_bytes), fmt_bytes(s.total_bytes), hp.0, hp.1, hp.2, hp.3, hp.4)
                    };
                    ui.add(egui::ProgressBar::new(frac).text(text));
                    ui.add_space(6.0);
                }
            });
        });
        if let Some(h) = self.confirm_delete.clone() {
            let mut keep_open = true;
            egui::Window::new("Delete torrent and files?").collapsible(false).resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(&ctx, |ui| {
                    ui.label(format!("{}\nThis permanently deletes the downloaded files.", h.name().unwrap_or_default()));
                    ui.horizontal(|ui| {
                        if ui.button("Delete files").clicked() { self.remove(h.clone(), true); keep_open = false; }
                        if ui.button("Cancel").clicked() { keep_open = false; }
                    });
                });
            if !keep_open { self.confirm_delete = None; }
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }
}

fn main() -> eframe::Result<()> {
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    let out_dir = default_dir();
    // more trackers = more peers: a built-in set plus the live ngosang "best" list (3 s cap)
    let mut list: Vec<String> = [
        "udp://tracker.opentrackr.org:1337/announce",
        "udp://open.stealth.si:80/announce",
        "udp://tracker.torrent.eu.org:451/announce",
        "udp://exodus.desync.com:6969/announce",
        "udp://open.demonii.com:1337/announce",
        "udp://explodie.org:6969/announce",
        "udp://tracker.dler.org:6969/announce",
        "udp://tracker.qu.ax:6969/announce",
        "udp://tracker.theoks.net:6969/announce",
        "udp://tracker.tiny-vps.com:6969/announce",
        "udp://tracker-udp.gbitt.info:80/announce",
        "udp://opentracker.io:6969/announce",
        "udp://tracker.0x7c0.com:6969/announce",
        "udp://tracker.srv00.com:6969/announce",
        "udp://tracker.bittor.pw:1337/announce",
        "http://tracker.opentrackr.org:1337/announce",
    ].iter().map(|s| s.to_string()).collect();
    list.extend(rt.block_on(async {
        let c = reqwest::Client::builder().timeout(std::time::Duration::from_secs(3)).build().ok()?;
        let t = c.get("https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt")
            .send().await.ok()?.text().await.ok()?;
        Some(t.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect::<Vec<_>>())
    }).unwrap_or_default());
    let trackers = list.iter().filter_map(|t| url::Url::parse(t).ok()).collect();
    let opts = librqbit::SessionOptions {
        // default is no listener: no incoming peers at all
        listen: Some(librqbit::ListenerOptions {
            mode: librqbit::ListenerMode::TcpAndUtp, // TCP-only dropped the swarm to 0 peers
            listen_addr: (std::net::Ipv6Addr::UNSPECIFIED, 6881).into(),
            enable_upnp_port_forwarding: true, // incoming peers; operator chose speed over a closed port
            ..Default::default()
        }),
        ratelimits: librqbit::limits::LimitsConfig {
            upload_bps: std::env::var("RIVULET_UP_MBPS").ok().and_then(|v| v.parse::<u32>().ok())
                .and_then(|m| std::num::NonZeroU32::new(m * 1024 * 1024)),
            download_bps: None,
        },
        peer_limit: Some(100_000), // no cap in practice (None = librqbit default 128)
        // dead peers time out in 3 s (default 10 s), slots refill faster
        connect: Some(librqbit::ConnectionOptions {
            enable_tcp: true,
            peer_opts: Some(librqbit::PeerConnectionOptions {
                connect_timeout: Some(std::time::Duration::from_secs(3)),
                max_request_window: Some(512), // default 128 x 16 KiB in flight per peer
                ..Default::default()
            }),
            ..Default::default()
        }),
        trackers,
        fastresume: true,
        persistence: Some(librqbit::SessionPersistenceConfig::Json { folder: None }),
        ..Default::default()
    };
    let session = rt.block_on(Session::new_with_opts(PathBuf::from(&out_dir), opts)).expect("session");
    // persisted torrents resume in the session; show them
    let restored: Vec<Handle> = session.with_torrents(|it| it.map(|(_, h)| h.clone()).collect());
    let app = App {
        rt, session, input: String::new(), out_dir, only: String::new(),
        torrents: Arc::new(Mutex::new(restored)), status: Default::default(),
        start_paused: false, stop_when_done: false, down_limit: String::new(),
        up_limit: std::env::var("RIVULET_UP_MBPS").unwrap_or_default(), confirm_delete: None,
    };
    if let Some(arg) = std::env::args().nth(1) { app.add(arg); } // "Open with" / file association
    eframe::run_native(
        "Rivulet",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default().with_inner_size([860.0, 480.0]).with_drag_and_drop(true).with_icon(icon()),
            ..Default::default()
        },
        Box::new(|_| Ok(Box::new(app))),
    )
}

/// window/taskbar icon, same art as the exe resource
fn icon() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../assets/rivulet.png")).expect("icon").into_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData { rgba: img.into_raw(), width, height }
}
