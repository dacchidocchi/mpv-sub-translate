mod acp;
mod config;
mod error;
mod subs;
mod worker;

use crate::config::Config;
use crate::worker::Worker;
use mpv_client::{Event, EventQueueToken, Handle};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

#[derive(Clone, Deserialize)]
pub(crate) struct TrackInfo {
    #[serde(rename = "type")]
    pub track_type: Option<String>,
    pub id: Option<i64>,
    pub selected: Option<bool>,
    pub external: Option<bool>,
    #[serde(rename = "external-filename")]
    pub external_filename: Option<String>,
    pub codec: Option<String>,
    #[serde(rename = "ff-index")]
    pub ff_index: Option<i64>,
}

pub(crate) enum UiAction {
    Osd(String, u32),
    SubAdd {
        path: String,
        title: String,
        lang: String,
    },
    SubReload,
    ResumeIfAutoPaused,
}

pub(crate) struct SharedState {
    pub active: AtomicBool,
    pub paused: AtomicBool,
    pub cancel: AtomicBool,
    pub auto_paused_video: AtomicBool,
    pub translated: AtomicUsize,
    pub total: AtomicUsize,
    time_pos_bits: AtomicU64,
    pub session_id: Mutex<Option<String>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            auto_paused_video: AtomicBool::new(false),
            translated: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            time_pos_bits: AtomicU64::new(0.0_f64.to_bits()),
            session_id: Mutex::new(None),
        }
    }

    pub fn set_time_pos(&self, secs: f64) {
        self.time_pos_bits.store(secs.to_bits(), Ordering::Relaxed);
    }

    pub fn get_time_pos(&self) -> f64 {
        f64::from_bits(self.time_pos_bits.load(Ordering::Relaxed))
    }

    fn status_label(&self) -> &'static str {
        match (
            self.active.load(Ordering::SeqCst),
            self.paused.load(Ordering::SeqCst),
        ) {
            (true, true) => "Paused",
            (true, false) => "Translating",
            (false, _) => "Complete",
        }
    }

    fn short_session_id(&self) -> String {
        self.session_id
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(|s| s.chars().take(8).collect())
            .unwrap_or_else(|| "N/A".into())
    }

    fn reset(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        self.auto_paused_video.store(false, Ordering::SeqCst);
        self.translated.store(0, Ordering::SeqCst);
        self.total.store(0, Ordering::SeqCst);
        if let Ok(mut sid) = self.session_id.lock() {
            *sid = None;
        }
    }
}

struct Plugin<'a> {
    mp: &'a Handle,
    cfg: Config,
    state: Arc<SharedState>,
    tx: Sender<UiAction>,
    rx: Receiver<UiAction>,
}

impl<'a> Plugin<'a> {
    fn new(mp: &'a Handle, cfg: Config) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            mp,
            cfg,
            state: Arc::new(SharedState::new()),
            tx,
            rx,
        }
    }

    fn osd(&self, msg: &str, duration_ms: u32) {
        let dur = duration_ms.to_string();
        let text = format!("[sub-translate] {msg}");
        let _ = self.mp.command(["show-text", text.as_str(), dur.as_str()]);
    }

    fn find_active_sub_track(&self) -> Option<TrackInfo> {
        let raw = self.mp.get_property::<String>("track-list").ok()?;
        let tracks = serde_json::from_str::<Vec<TrackInfo>>(&raw).ok()?;
        tracks
            .iter()
            .find(|t| t.track_type.as_deref() == Some("sub") && t.selected == Some(true))
            .or_else(|| {
                tracks
                    .iter()
                    .find(|t| t.track_type.as_deref() == Some("sub"))
            })
            .cloned()
    }

    fn spawn_translation(&self) {
        let Some(track) = self.find_active_sub_track() else {
            if self.cfg.show_osd {
                self.osd("No subtitle track found", 3000);
            }
            return;
        };

        let video_path = self.mp.get_property("path").unwrap_or_default();
        self.state.cancel.store(false, Ordering::SeqCst);
        self.state.active.store(true, Ordering::SeqCst);
        self.state.paused.store(false, Ordering::SeqCst);

        if self.cfg.pause_until_ready {
            let already_paused = self.mp.get_property::<bool>("pause").unwrap_or(false);
            if !already_paused {
                let _ = self.mp.set_property("pause", true);
                self.state.auto_paused_video.store(true, Ordering::SeqCst);
            }
        }

        Worker::spawn(
            self.tx.clone(),
            self.cfg.clone(),
            Arc::clone(&self.state),
            video_path,
            track,
        );
    }

    fn drain_ui_actions(&self) {
        while let Ok(action) = self.rx.try_recv() {
            match action {
                UiAction::Osd(msg, dur) if self.cfg.show_osd => self.osd(&msg, dur),
                UiAction::Osd(_, _) => {}
                UiAction::SubAdd { path, title, lang } => {
                    let _ = self.mp.command([
                        "sub-add",
                        path.as_str(),
                        "select",
                        title.as_str(),
                        lang.as_str(),
                    ]);
                }
                UiAction::SubReload => {
                    let _ = self.mp.command(["sub-reload"]);
                }
                UiAction::ResumeIfAutoPaused => {
                    if self.state.auto_paused_video.swap(false, Ordering::SeqCst) {
                        let _ = self.mp.set_property("pause", false);
                    }
                }
            }
        }
    }

    fn handle_toggle(&self) {
        if !self.state.active.load(Ordering::SeqCst) {
            self.spawn_translation();
            return;
        }

        let was_paused = self.state.paused.fetch_xor(true, Ordering::SeqCst);
        if !self.cfg.show_osd {
            return;
        }
        let tr = self.state.translated.load(Ordering::SeqCst);
        let tot = self.state.total.load(Ordering::SeqCst);
        if was_paused {
            self.osd(&format!("Resuming translation ({tr}/{tot})..."), 3000);
        } else {
            self.osd(&format!("Translation paused ({tr}/{tot})"), 3000);
        }
    }

    fn handle_status(&self) {
        let tot = self.state.total.load(Ordering::SeqCst);
        if tot == 0 {
            self.osd(
                &format!(
                    "Idle | acp={} | lang={}",
                    self.cfg.acp_cmd, self.cfg.target_lang
                ),
                4000,
            );
            return;
        }

        let tr = self.state.translated.load(Ordering::SeqCst);
        self.osd(
            &format!(
                "{}: {tr}/{tot} lines | acp={} | lang={} | session={}",
                self.state.status_label(),
                self.cfg.acp_cmd,
                self.cfg.target_lang,
                self.state.short_session_id()
            ),
            4000,
        );
    }

    fn handle_client_message(&self, args: &[&str]) {
        match args.first().copied() {
            Some("sub-translate-toggle") => self.handle_toggle(),
            Some("sub-translate-status") => self.handle_status(),
            _ => {}
        }
    }

    fn run(&self, mut token: EventQueueToken) {
        loop {
            let ev = self.mp.wait_event(&mut token, 0.1);
            self.drain_ui_actions();
            if self.state.active.load(Ordering::Relaxed) {
                if let Ok(pos) = self.mp.get_property::<f64>("time-pos") {
                    self.state.set_time_pos(pos);
                }
            }

            match ev {
                Event::Shutdown => {
                    self.state.reset();
                    break;
                }
                Event::EndFile(_) => self.state.reset(),
                Event::FileLoaded
                    if self.cfg.auto_start && !self.state.active.load(Ordering::SeqCst) =>
                {
                    self.spawn_translation();
                }
                Event::ClientMessage(msg) => self.handle_client_message(&msg.args()),
                _ => {}
            }
        }
    }
}

#[mpv_client::main]
fn main(mp: &Handle, token: EventQueueToken) -> i32 {
    let cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            let text = format!("[sub-translate] {e}");
            let _ = mp.command(["show-text", text.as_str(), "6000"]);
            eprintln!("[mpv-sub-translate] {e}");
            return 1;
        }
    };

    Plugin::new(mp, cfg).run(token);
    0
}
