use crate::acp;
use crate::config::Config;
use crate::error::{PluginError, Result};
use crate::subs::SubDocument;
use crate::{SharedState, TrackInfo, UiAction};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct ExtractSource<'a> {
    input_path: &'a str,
    map_arg: Option<String>,
    seed: String,
}

struct PreparedSub {
    doc: Arc<Mutex<SubDocument>>,
    extraction_done: Arc<AtomicBool>,
    cache_path: PathBuf,
}

pub struct Worker {
    tx: Sender<UiAction>,
    cfg: Config,
    state: Arc<SharedState>,
    video_path: String,
    track: TrackInfo,
    sub_added: bool,
}

impl Worker {
    pub fn spawn(
        tx: Sender<UiAction>,
        cfg: Config,
        state: Arc<SharedState>,
        video_path: String,
        track: TrackInfo,
    ) {
        let mut worker = Self {
            tx,
            cfg,
            state,
            video_path,
            track,
            sub_added: false,
        };
        thread::spawn(move || {
            worker.run();
            let _ = worker.tx.send(UiAction::ResumeIfAutoPaused);
            worker.state.active.store(false, Ordering::SeqCst);
        });
    }

    fn send_osd(&self, msg: impl Into<String>, duration_ms: u32) {
        let _ = self.tx.send(UiAction::Osd(msg.into(), duration_ms));
    }

    fn cache_key(&self, seed: &str) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(seed.as_bytes());
        hasher.update(self.cfg.target_lang.as_bytes());
        hasher.finalize().to_hex()[..16].to_string()
    }

    fn spawn_streaming_extractor(
        &self,
        input_path: &str,
        map_arg: Option<String>,
        doc: Arc<Mutex<SubDocument>>,
        extraction_done: Arc<AtomicBool>,
    ) -> Result<()> {
        let codec = self.track.codec.as_deref().unwrap_or("").to_lowercase();
        if matches!(
            codec.as_str(),
            "hdmv_pgs_subtitle" | "pgs" | "dvd_subtitle" | "vobsub" | "dvb_subtitle" | "xsub"
        ) {
            return Err(PluginError::Ffmpeg(format!(
                "bitmap subtitle codec '{codec}' cannot be translated as text (requires OCR)"
            )));
        }
        let is_ass = matches!(codec.as_str(), "ass" | "ssa");
        let codec_arg = if is_ass { "copy" } else { "ass" };

        let mut cmd = Command::new(&self.cfg.ffmpeg_bin);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .args(["-y", "-v", "error", "-vn", "-an", "-dn", "-i", input_path]);
        if let Some(ref map) = map_arg {
            cmd.args(["-map", map]);
        }
        cmd.args(["-c:s", codec_arg, "-f", "ass", "pipe:1"]);

        let mut child = cmd
            .spawn()
            .map_err(|e| PluginError::Ffmpeg(format!("spawn failed: {e}")))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PluginError::Ffmpeg("missing stdout".into()))?;
        let state = Arc::clone(&self.state);

        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if state.cancel.load(Ordering::SeqCst) {
                    let _ = child.kill();
                    break;
                }
                let Ok(text) = line else { break };
                if let Ok(mut guard) = doc.lock() {
                    if guard.push_ass_line(&text) {
                        state.translated.fetch_add(1, Ordering::Relaxed);
                    }
                    state.total.store(guard.entries.len(), Ordering::Relaxed);
                }
            }
            let _ = child.wait();
            extraction_done.store(true, Ordering::SeqCst);
        });

        Ok(())
    }

    fn resolve_source(&self) -> Result<ExtractSource<'_>> {
        if self.track.external == Some(true) {
            let ext_path = self.track.external_filename.as_deref().ok_or_else(|| {
                PluginError::Config("could not resolve external subtitle path".into())
            })?;
            return Ok(ExtractSource {
                input_path: ext_path,
                map_arg: None,
                seed: ext_path.to_string(),
            });
        }

        let map = match self.track.ff_index {
            Some(idx) => format!("0:{idx}"),
            None => format!("0:s:{}", (self.track.id.unwrap_or(1) - 1).max(0)),
        };
        Ok(ExtractSource {
            input_path: self.video_path.as_str(),
            map_arg: Some(map),
            seed: format!("{}|track:{}", self.video_path, self.track.id.unwrap_or(0)),
        })
    }

    fn prepare_document(&self) -> Result<PreparedSub> {
        let _ = fs::create_dir_all(&self.cfg.cache_dir);

        let src = self.resolve_source()?;
        let key = self.cache_key(&src.seed);
        let cache_path = self
            .cfg
            .cache_dir
            .join(format!("{key}.{}.ass", self.cfg.target_lang));
        let partial = cache_path.exists().then_some(cache_path.as_path());
        let doc = Arc::new(Mutex::new(SubDocument::new(partial)));
        let extraction_done = Arc::new(AtomicBool::new(false));

        self.spawn_streaming_extractor(
            src.input_path,
            src.map_arg,
            Arc::clone(&doc),
            Arc::clone(&extraction_done),
        )?;

        Ok(PreparedSub {
            doc,
            extraction_done,
            cache_path,
        })
    }

    fn wait_while_paused(&self) -> bool {
        while self.state.paused.load(Ordering::SeqCst) {
            if self.state.cancel.load(Ordering::SeqCst) {
                return false;
            }
            thread::sleep(Duration::from_millis(200));
        }
        !self.state.cancel.load(Ordering::SeqCst)
    }

    fn notify_sub_update(&mut self, cache_path: &Path) {
        let Some(path_str) = cache_path.to_str() else {
            return;
        };
        if self.sub_added {
            let _ = self.tx.send(UiAction::SubReload);
            return;
        }

        let title = format!("Translated ({} - acp)", self.cfg.target_lang);
        let _ = self.tx.send(UiAction::SubAdd {
            path: path_str.to_string(),
            title,
            lang: self.cfg.target_lang.clone(),
        });
        let _ = self.tx.send(UiAction::ResumeIfAutoPaused);
        self.sub_added = true;
        self.send_osd(
            format!(
                "Subtitles active ({}/{}) [{}]",
                self.state.translated.load(Ordering::SeqCst),
                self.state.total.load(Ordering::SeqCst),
                self.cfg.target_lang
            ),
            3000,
        );
    }

    fn run(&mut self) {
        let PreparedSub {
            doc,
            extraction_done,
            cache_path,
        } = match self.prepare_document() {
            Ok(v) => v,
            Err(e) => {
                self.send_osd(e.to_string(), 4000);
                return;
            }
        };

        let done_marker = PathBuf::from(format!("{}.done", cache_path.display()));
        if cache_path.exists() && done_marker.exists() {
            self.notify_sub_update(&cache_path);
            self.send_osd(
                format!("Loaded from cache [{}]", self.cfg.target_lang),
                3000,
            );
            return;
        }

        self.send_osd(
            format!(
                "Translating to [{}] via ACP ({})...",
                self.cfg.target_lang, self.cfg.acp_cmd
            ),
            3000,
        );

        let mut session = match acp::AcpSession::connect(&self.cfg) {
            Ok(s) => s,
            Err(err) => {
                self.send_osd(err.to_string(), 5000);
                return;
            }
        };

        if let Ok(mut guard) = self.state.session_id.lock() {
            *guard = Some(session.session_id_label());
        }

        let mut wait_started = Instant::now();

        while self.wait_while_paused() {
            let time_pos = self.state.get_time_pos();
            let limit = if session.is_first_turn() {
                self.cfg.first_batch_size
            } else {
                self.cfg.batch_size
            };
            let is_done = extraction_done.load(Ordering::SeqCst);

            let batch = {
                let Ok(guard) = doc.lock() else { break };
                guard.next_batch(time_pos, limit)
            };

            let Some(batch) = batch else {
                if is_done {
                    let translated = self.state.translated.load(Ordering::SeqCst);
                    let total = self.state.total.load(Ordering::SeqCst);
                    if translated > 0 {
                        let _ = fs::write(&done_marker, b"done\n");
                        self.send_osd(
                            format!(
                                "Translation complete ({translated}/{total} lines) [{}]",
                                self.cfg.target_lang
                            ),
                            5000,
                        );
                    } else {
                        self.send_osd("No translatable text subtitles found", 4000);
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(150));
                continue;
            };

            if !is_done && batch.len() < limit && wait_started.elapsed() < Duration::from_secs(1) {
                thread::sleep(Duration::from_millis(150));
                continue;
            }

            let response_text = match session.translate_batch(&batch) {
                Ok(r) => r,
                Err(err) => {
                    self.send_osd(err.to_string(), 5000);
                    self.state.paused.store(true, Ordering::SeqCst);
                    continue;
                }
            };

            if self.state.cancel.load(Ordering::SeqCst) {
                return;
            }

            let parsed = acp::parse_batch_response(&response_text);
            let write_ok = if let Ok(mut guard) = doc.lock() {
                let count = guard.apply_translations(&batch, &parsed);
                self.state.translated.fetch_add(count, Ordering::SeqCst);
                guard.write_to_file(&cache_path).is_ok()
            } else {
                false
            };

            wait_started = Instant::now();
            if write_ok {
                self.notify_sub_update(&cache_path);
            }
        }
    }
}
