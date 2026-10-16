//! Mount… (Phase 9 follow-up): a library source, or a folder inside one, as a drive letter
//! or mount folder through `mounts.add` on keel-daemon. The app is not the mounting
//! process: it talks to the daemon (preview, its own confirmation, execute) and shows what
//! is mounted as a badge in the sidebar. Attached to the daemon, the calls go through the
//! window's connection (`LibraryBackend::Daemon`); with the library open in-process they
//! use a connection of their own, for a daemon that may still run separately.

use crate::backend::Remote;
use crate::i18n::tr;
use crate::keys::Action;
use crate::state::{AppState, Msg};
use crate::worker;
use keel_api::client::Client;
use keel_api::types::{MountInfo, PlanPreview};
use keel_api::ApiError;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Shown whenever no daemon answers.
pub const NOT_RUNNING: &str = "keel-daemon is not running: start it with `keel daemon start`";
const START_HINT: &str = "start it with `keel daemon start`";
/// The library is open in this window (it holds the library: no daemon can serve it).
/// English on a worker thread (no language there).
pub fn in_process() -> String {
    tr("mount_ui.in_process").to_owned()
}
const REFRESH: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq)]
pub enum MountCmd {
    /// Open the dialog for `source` (and a folder inside it).
    Open {
        source: String,
        subtree: String,
    },
    /// Preview `method` on the daemon; the app confirms, then executes.
    Plan {
        method: String,
        params: Value,
    },
    Execute {
        plan_id: String,
        input_hash: String,
    },
}

pub enum MountMsg {
    List(Vec<MountInfo>),
    Preview {
        method: String,
        plan: PlanPreview,
    },
    Done(String),
    Failed(String),
    /// The Browse… folder picker's answer.
    Picked(String),
}

#[derive(Default)]
pub struct MountUi {
    pub mounts: Vec<MountInfo>,
    pub(crate) asked: Option<Instant>,
    pub(crate) busy: bool,
}

/// A daemon error as the user should read it.
pub fn error_text(e: &ApiError) -> String {
    if e.code == ApiError::MOUNTS_UNAVAILABLE {
        if e.message.contains("keel daemon start") {
            return e.message.clone();
        }
        return format!("{} ({START_HINT})", e.message);
    }
    e.message.clone()
}

/// Free drive letters K..=Z: not a drive now (`in_use`), not a mount's target.
pub fn free_letters(mounts: &[MountInfo], in_use: impl Fn(char) -> bool) -> Vec<char> {
    ('K'..='Z')
        .filter(|&c| {
            !in_use(c)
                && !mounts
                    .iter()
                    .any(|m| m.target.to_ascii_uppercase().starts_with(c))
        })
        .collect()
}

/// `mounted K:` (several: `mounted K:, L:`) for a source's sidebar row.
pub fn badge(mounts: &[MountInfo], source: &str) -> Option<String> {
    let t: Vec<String> = mounts
        .iter()
        .filter(|m| m.source == source)
        .map(|m| short_target(&m.target))
        .collect();
    (!t.is_empty()).then(|| format!("mounted {}", t.join(", ")))
}

fn short_target(t: &str) -> String {
    let is_letter = t.trim_end_matches(['\\', '/', ':']).len() == 1;
    if is_letter {
        return format!("{}:", t.chars().next().unwrap_or('?').to_ascii_uppercase());
    }
    std::path::Path::new(t)
        .file_name()
        .map_or_else(|| t.to_owned(), |n| n.to_string_lossy().into_owned())
}

/// `~/Keel Mounts/<label>`, the label made safe as one folder name.
pub fn default_folder(home: &std::path::Path, label: &str) -> String {
    let name: String = label
        .chars()
        .map(|c| {
            if "/\\:*?\"<>|".contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim().trim_matches('.');
    home.join("Keel Mounts")
        .join(if name.is_empty() { "Library" } else { name })
        .display()
        .to_string()
}

pub struct MountDialog {
    pub source: String,
    pub label: String,
    /// Read-only: relative to the source, "" = all of it.
    pub subtree: String,
    windows: bool,
    pub letters: Vec<char>,
    pub letter: Option<char>,
    pub folder: String,
    /// The library is open in this window: Mount cannot work (`in_process`).
    pub in_process: bool,
}

impl MountDialog {
    pub fn new(
        source: String,
        label: String,
        subtree: String,
        windows: bool,
        letters: Vec<char>,
        folder: String,
    ) -> Self {
        Self {
            source,
            label,
            subtree,
            windows,
            letter: letters.first().copied(),
            letters,
            folder,
            in_process: false,
        }
    }

    /// The `mounts.add` params, or why the dialog cannot continue.
    pub fn params(&self) -> Result<Value, String> {
        if self.in_process {
            return Err(in_process());
        }
        let target = if self.windows {
            let c = self.letter.ok_or(tr("mount_ui.no_letter"))?;
            format!("{c}:")
        } else {
            let f = self.folder.trim();
            if f.is_empty() {
                return Err(tr("mount_ui.choose_folder").into());
            }
            if !std::path::Path::new(f).is_absolute() {
                return Err(tr("mount_ui.not_absolute").into());
            }
            f.to_owned()
        };
        Ok(json!({"source": self.source, "subtree": self.subtree, "target": target}))
    }
}

/// The dialog's body; answers with `Plan` on OK.
pub fn dialog_ui(ui: &mut egui::Ui, d: &mut MountDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("mount_ui.title").replace("{name}", &d.label));
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(tr("mount_ui.shows"));
        let mut shown = if d.subtree.is_empty() {
            tr("mount_ui.everything").replace("{name}", &d.label)
        } else {
            format!("{}/{}", d.label, d.subtree)
        };
        ui.add_enabled(false, egui::TextEdit::singleline(&mut shown));
    });
    ui.horizontal(|ui| {
        if d.windows {
            ui.label(tr("mount_ui.drive"));
            let text = d
                .letter
                .map_or(tr("mount_ui.none_free").into(), |c| format!("{c}:"));
            egui::ComboBox::from_id_salt("keel-mount-letter")
                .selected_text(text)
                .show_ui(ui, |ui| {
                    for &c in &d.letters {
                        ui.selectable_value(&mut d.letter, Some(c), format!("{c}:"));
                    }
                });
        } else {
            ui.label(tr("mount_ui.folder"));
            ui.text_edit_singleline(&mut d.folder);
            if ui.button(tr("mount_ui.browse")).clicked() {
                ui.ctx()
                    .data_mut(|m| m.insert_temp(egui::Id::new("keel-mount-browse"), true));
            }
        }
    });
    ui.add_space(4.0);
    if !d.in_process {
        ui.weak(tr("mount_ui.needs_daemon"));
    }
    let params = d.params();
    if let Err(why) = &params {
        ui.colored_label(ui.visuals().error_fg_color, why);
    }
    ui.add_space(8.0);
    let mut out = None;
    ui.horizontal(|ui| {
        let ok = ui.add_enabled(params.is_ok(), egui::Button::new(tr("mount_ui.mount")));
        if let (true, Ok(params)) = (ok.clicked(), &params) {
            out = Some(Action::Mount(MountCmd::Plan {
                method: "mounts.add".into(),
                params: params.clone(),
            }));
        }
        *cancel |= ui.button(tr("mount_ui.cancel")).clicked();
    });
    out
}

/// The source row's context-menu entries: Mount… and one Unmount per mount.
pub fn source_menu(ui: &mut egui::Ui, source: &str, out: &mut Vec<Action>) {
    if ui.button(tr("mount_ui.mount_menu")).clicked() {
        out.push(Action::Mount(MountCmd::Open {
            source: source.to_owned(),
            subtree: String::new(),
        }));
        ui.close_menu();
    }
    for m in published(ui.ctx()).iter().filter(|m| m.source == source) {
        if ui
            .button(tr("mount_ui.unmount").replace("{name}", &short_target(&m.target)))
            .clicked()
        {
            out.push(Action::Mount(MountCmd::Plan {
                method: "mounts.remove".into(),
                params: json!({ "target": m.target }),
            }));
            ui.close_menu();
        }
    }
}

/// "Mount this folder…" for a folder inside a `library://` tab.
pub fn folder_action(dir: &keel_vfs::VPath) -> Option<Action> {
    let (source, sub) = keel_vfs::library::split(dir)?;
    Some(Action::Mount(MountCmd::Open {
        source: source.to_owned(),
        subtree: sub.trim_matches('/').to_owned(),
    }))
}

/// The sidebar badge for `source`.
pub fn badge_for(ctx: &egui::Context, source: &str) -> Option<String> {
    badge(&published(ctx), source)
}

fn published(ctx: &egui::Context) -> Vec<MountInfo> {
    ctx.data(|d| d.get_temp(egui::Id::new("keel-mounts")))
        .unwrap_or_default()
}

/// Where mount calls go: the window's daemon connection (attached), a connection of their
/// own (the library is off here; a daemon may run), or nowhere (the library is open in this
/// window, so no daemon can serve it).
pub enum Via {
    Remote(Arc<Remote>),
    Own,
    InProcess,
}

/// One call to keel-daemon on a worker thread (never the UI thread).
fn call(via: &Via, method: &str, params: Value) -> Result<Value, String> {
    match via {
        Via::Remote(r) => return r.call_raw(method, params).map_err(|e| error_text(&e)),
        Via::InProcess => return Err(in_process()),
        Via::Own => {}
    }
    let cfg = crate::backend::host_config(&crate::cli::profile()).map_err(|e| format!("{e:#}"))?;
    let mut client = Client::connect(&cfg.socket_name()).map_err(|_| NOT_RUNNING.to_string())?;
    client.call(method, params).map_err(|e| error_text(&e))
}

impl AppState {
    /// Where mount calls go now.
    fn mount_via(&self) -> Via {
        match (self.library.remote(), &self.library.lib) {
            (Some(r), _) => Via::Remote(r.clone()),
            (None, Some(_)) => Via::InProcess,
            (None, None) => Via::Own,
        }
    }

    pub fn mount_cmd(&mut self, cmd: MountCmd) {
        // The daemon is gone: nothing changes until the user reconnects or opens it here.
        if self.library.lost && !matches!(cmd, MountCmd::Open { .. }) {
            return self.toasts.error(crate::library::LOST);
        }
        match cmd {
            MountCmd::Open { source, subtree } => {
                let label = crate::library::label_of(&source).unwrap_or_else(|| source.clone());
                let used: Vec<char> = (self.sidebar.drives.iter())
                    .filter_map(|(n, ..)| n.chars().next())
                    .map(|c| c.to_ascii_uppercase())
                    .collect();
                let letters = free_letters(&self.mount.mounts, |c| used.contains(&c));
                let home = directories::UserDirs::new()
                    .map(|u| u.home_dir().to_path_buf())
                    .unwrap_or_default();
                let mut dialog = MountDialog::new(
                    source,
                    label.clone(),
                    subtree,
                    cfg!(windows),
                    letters,
                    default_folder(&home, &label),
                );
                dialog.in_process = matches!(self.mount_via(), Via::InProcess);
                self.dialog = Some(crate::dialogs::Dialog::Mount(Box::new(dialog)));
            }
            MountCmd::Plan { method, params } => {
                let (tx, ctx, via) = (self.tx.clone(), self.ctx.clone(), self.mount_via());
                worker::spawn("keel-mount-plan", move || {
                    let msg = (|| {
                        // A new mount folder is made by the daemon once confirmed.
                        let v = call(&via, &method, params)?;
                        let plan: PlanPreview =
                            serde_json::from_value(v).map_err(|e| e.to_string())?;
                        Ok::<_, String>(MountMsg::Preview { method, plan })
                    })()
                    .unwrap_or_else(MountMsg::Failed);
                    worker::send(&tx, &ctx, Msg::Mount(msg));
                });
            }
            MountCmd::Execute {
                plan_id,
                input_hash,
            } => {
                let (tx, ctx, via) = (self.tx.clone(), self.ctx.clone(), self.mount_via());
                worker::spawn("keel-mount-run", move || {
                    let params = json!({"plan_id": plan_id, "input_hash": input_hash});
                    let msg = match call(&via, "execute", params) {
                        Ok(v) => {
                            MountMsg::Done(v["result"]["target"].as_str().unwrap_or("").to_owned())
                        }
                        Err(e) => MountMsg::Failed(e),
                    };
                    worker::send(&tx, &ctx, Msg::Mount(msg));
                });
            }
        }
    }

    pub fn mount_msg(&mut self, msg: MountMsg) {
        match msg {
            MountMsg::List(list) => {
                self.mount.busy = false;
                self.mount.mounts = list;
                let shared = self.mount.mounts.clone();
                self.ctx
                    .data_mut(|d| d.insert_temp(egui::Id::new("keel-mounts"), shared));
            }
            MountMsg::Preview { method, plan } => {
                let mut text = plan.summary.clone();
                for w in &plan.warnings {
                    text.push_str(&format!("\n! {}", w.message));
                }
                if method == "mounts.remove" {
                    text.push('\n');
                    text.push_str(tr("mount_ui.unmount_now"));
                }
                self.dialog = Some(crate::dialogs::Dialog::Confirm {
                    text,
                    yes: tr(if method == "mounts.remove" {
                        "mount_ui.unmount_button"
                    } else {
                        "mount_ui.mount"
                    }),
                    on_yes: Action::Mount(MountCmd::Execute {
                        plan_id: plan.plan_id,
                        input_hash: plan.input_hash,
                    }),
                });
            }
            MountMsg::Done(target) => {
                self.toasts
                    .info(tr("mount_ui.updated").replace("{target}", &target));
                // Re-read the list at the next tick.
                self.mount.asked = None;
            }
            MountMsg::Failed(text) => self.toasts.error(text),
            MountMsg::Picked(path) => {
                if let Some(crate::dialogs::Dialog::Mount(d)) = &mut self.dialog {
                    d.folder = path;
                }
            }
        }
    }

    /// Per frame: the Browse… button, and a refresh of `mounts.list` every few seconds
    /// while the library is open through a daemon (a stopped daemon just means no mounts;
    /// a lost one is not asked until the window reconnects).
    pub fn mount_tick(&mut self) {
        if self
            .ctx
            .data_mut(|d| d.remove_temp::<bool>(egui::Id::new("keel-mount-browse")))
            .is_some()
        {
            let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
            // The worker thread has no language: read the title here.
            let title = tr("mount_ui.pick_title").to_owned();
            worker::spawn("keel-mount-pick", move || {
                if let Some(dir) = crate::platform::file_dialog(&title, |d| d.pick_folder()) {
                    let msg = MountMsg::Picked(dir.display().to_string());
                    worker::send(&tx, &ctx, Msg::Mount(msg));
                }
            });
        }
        let due = self.mount.asked.is_none_or(|t| t.elapsed() > REFRESH);
        let via = self.mount_via();
        let lost = self.library.lost || matches!(via, Via::InProcess);
        if !self.library.is_open() || lost || self.mount.busy || !due {
            return;
        }
        self.mount.asked = Some(Instant::now());
        self.mount.busy = true;
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        worker::spawn("keel-mount-list", move || {
            let list = call(&via, "mounts.list", Value::Null)
                .ok()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            worker::send(&tx, &ctx, Msg::Mount(MountMsg::List(list)));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_api::config::HostConfig;

    fn mount(target: &str, source: &str) -> MountInfo {
        MountInfo {
            target: target.into(),
            source: source.into(),
            source_label: "Photos".into(),
            subtree: String::new(),
            root: String::new(),
            backend: "winfsp".into(),
        }
    }

    fn dialog(windows: bool, letters: Vec<char>, folder: &str) -> MountDialog {
        MountDialog::new(
            "a".into(),
            "A".into(),
            "x/y".into(),
            windows,
            letters,
            folder.into(),
        )
    }

    #[test]
    fn first_free_letter_is_selected() {
        let letters = free_letters(&[mount("K:", "a")], |c| c == 'L');
        assert_eq!(letters[0], 'M');
        assert!(!letters.contains(&'K') && !letters.contains(&'L'));
        let d = dialog(true, letters, "");
        assert_eq!(d.letter, Some('M'));
        assert_eq!(
            d.params().unwrap(),
            json!({"source": "a", "subtree": "x/y", "target": "M:"})
        );
    }

    #[test]
    fn validation() {
        assert!(dialog(true, vec![], "").params().is_err());
        let mut f = dialog(false, vec![], "  ");
        assert!(f.params().is_err());
        f.folder = "relative/dir".into();
        assert!(f.params().is_err());
        f.folder = std::env::temp_dir().display().to_string();
        assert_eq!(f.params().unwrap()["target"], f.folder);
    }

    #[test]
    fn default_folder_is_safe() {
        let home = std::path::Path::new("h");
        assert!(default_folder(home, "Photos/2026: x").ends_with("Photos_2026_ x"));
        assert!(default_folder(home, "  ").ends_with("Library"));
    }

    #[test]
    fn badges() {
        let m = [
            mount("K:", "a"),
            mount("l:\\", "a"),
            mount("/m/Keel Mounts/b", "b"),
        ];
        assert_eq!(badge(&m, "a").unwrap(), "mounted K:, L:");
        assert_eq!(badge(&m, "b").unwrap(), "mounted b");
        assert_eq!(badge(&m, "c"), None);
    }

    #[test]
    fn attached_calls_go_through_the_windows_daemon_connection() {
        let (config, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let profile = format!("mount-test-{}", std::process::id());
        let cfg = HostConfig::read(&profile, config.path().into(), data.path().into());
        let name = cfg.socket_name();
        let _daemon = keel_daemon::server::Daemon::start(keel_daemon::server::Options {
            cfg,
            ws: None,
            web: None,
            ws_allow_remote: false,
            web_hosts: Vec::new(),
            net: None,
        })
        .unwrap();
        let remote = Via::Remote(Remote::connect(&name).unwrap());
        assert_eq!(
            call(&remote, "mounts.list", Value::Null).unwrap(),
            json!([])
        );
        let e = call(
            &remote,
            "mounts.add",
            json!({"source": "none", "target": "/nonexistent"}),
        )
        .unwrap_err();
        // Without a mount backend built in, the error carries the start hint.
        if e.contains("--features") {
            assert!(e.contains("keel daemon start"), "{e}");
        }
    }

    /// With the library open in this window no daemon can serve it: the dialog and every
    /// call point to the background-daemon setting instead of `keel daemon start`.
    #[test]
    fn in_process_points_to_the_daemon_setting() {
        let e = call(&Via::InProcess, "mounts.list", Value::Null).unwrap_err();
        assert!(e.contains("Run the library in a background daemon"), "{e}");
        assert!(!e.contains("keel daemon start"), "{e}");
        let mut d = dialog(true, vec!['K'], "");
        d.in_process = true;
        assert_eq!(d.params().unwrap_err(), in_process());
        crate::i18n::set("es");
        let es = d.params().unwrap_err();
        crate::i18n::set("en");
        assert!(es.contains("Ejecutar la biblioteca en un daemon"), "{es}");
    }

    /// The mount folder is not made before the preview is confirmed (the daemon makes it
    /// when it mounts).
    #[test]
    fn previewing_a_mount_makes_no_folder() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Keel Mounts").join("Photos");
        let mut st = crate::state::AppState::new(
            egui::Context::default(),
            Arc::new(keel_vfs::Router::new()),
            keel_vfs::VPath::local(dir.path()),
        );
        st.mount_cmd(MountCmd::Plan {
            method: "mounts.add".into(),
            params: json!({"source": "s", "target": target.display().to_string()}),
        });
        let m = st.rx.recv_timeout(Duration::from_secs(30)).unwrap();
        st.apply(m);
        assert!(!target.exists() && !target.parent().unwrap().exists());
    }

    #[test]
    fn errors() {
        let e = ApiError::new(ApiError::MOUNTS_UNAVAILABLE, "no mount backend");
        assert!(error_text(&e).contains("keel daemon start"));
        let e = ApiError::new(
            ApiError::MOUNTS_UNAVAILABLE,
            "mounts are served by keel-daemon: start it with `keel daemon start`",
        );
        assert_eq!(error_text(&e), e.message);
        assert_eq!(error_text(&ApiError::failed("boom")), "boom");
    }

    #[test]
    fn mount_dialog_speaks_spanish() {
        use egui_kittest::kittest::Queryable;
        let shows = |lang: &str| {
            crate::i18n::set(lang);
            let h = egui_kittest::Harness::new_ui_state(
                |ui, d: &mut MountDialog| {
                    dialog_ui(ui, d, &mut false);
                },
                dialog(false, vec![], ""),
            );
            let found = |label| h.query_by_label(label).is_some();
            (
                [
                    found("Examinar…"),
                    found("Montar"),
                    found("Elige una carpeta"),
                ],
                [found("Browse…"), found("Mount"), found("Choose a folder")],
            )
        };
        assert_eq!(shows("es"), ([true; 3], [false; 3]));
        assert_eq!(shows("en"), ([false; 3], [true; 3]));
    }

    /// Backlog 4: the unmount confirmation and the done toast in the interface language.
    #[test]
    fn mount_confirmation_and_toast_speak_spanish() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::state::AppState::new(
            egui::Context::default(),
            Arc::new(keel_vfs::Router::new()),
            keel_vfs::VPath::local(dir.path()),
        );
        let plan = PlanPreview {
            plan_id: "p".into(),
            input_hash: "h".into(),
            operation: "mounts.remove".into(),
            summary: "Unmount K:".into(),
            changes: vec![],
            warnings: vec![],
            expires_at: 0,
        };
        crate::i18n::set("es");
        st.mount_msg(MountMsg::Preview {
            method: "mounts.remove".into(),
            plan,
        });
        st.mount_msg(MountMsg::Done("K:".into()));
        crate::i18n::set("en");
        let Some(crate::dialogs::Dialog::Confirm { text, yes, .. }) = &st.dialog else {
            panic!("no confirmation");
        };
        assert_eq!(
            (text.as_str(), *yes),
            ("Unmount K:\n¿Desmontar ahora?", "Desmontar")
        );
        assert_eq!(
            st.toasts.list.last().unwrap().text,
            "Lista de montajes actualizada: K:"
        );
    }
}
