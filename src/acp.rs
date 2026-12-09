use crate::config::Config;
use crate::error::{PluginError, Result};
use crate::subs::CueEntry;
use agent_client_protocol::{
    Agent, Client, ClientCapabilities, ClientSideConnection, ContentBlock, Error as AcpError,
    InitializeRequest, ModelId, NewSessionRequest, PromptRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SessionId, SessionNotification,
    SessionUpdate, SetSessionModelRequest, TextContent, V1,
};
use std::collections::HashMap;
use std::env;
use std::process::Stdio;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::process::{Child, Command};
use tokio::runtime::Runtime;
use tokio::task::LocalSet;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

fn format_batch(entries: &[CueEntry]) -> String {
    entries
        .iter()
        .map(|e| {
            format!(
                "[{}] {}",
                e.id,
                e.original.replace("\r\n", "\\N").replace('\n', "\\N")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_batch_response(response: &str) -> HashMap<usize, String> {
    let mut map = HashMap::new();
    for raw_line in response.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("```") {
            continue;
        }
        let Some(rest) = line.strip_prefix('[') else {
            continue;
        };
        let Some((id_str, text)) = rest.split_once(']') else {
            continue;
        };
        let Ok(id) = id_str.trim().parse::<usize>() else {
            continue;
        };
        let clean = text.trim();
        if !clean.is_empty() {
            map.insert(id, clean.to_string());
        }
    }
    map
}

struct AcpClientHandler {
    buffer: Arc<Mutex<String>>,
}

#[async_trait::async_trait(?Send)]
impl Client for AcpClientHandler {
    async fn request_permission(
        &self,
        _args: RequestPermissionRequest,
    ) -> std::result::Result<RequestPermissionResponse, AcpError> {
        Ok(RequestPermissionResponse {
            outcome: RequestPermissionOutcome::Cancelled,
            meta: None,
        })
    }

    async fn session_notification(
        &self,
        args: SessionNotification,
    ) -> std::result::Result<(), AcpError> {
        let SessionUpdate::AgentMessageChunk { content } = args.update else {
            return Ok(());
        };
        if let ContentBlock::Text(TextContent { text, .. }) = content {
            if let Ok(mut buf) = self.buffer.lock() {
                buf.push_str(&text);
            }
        }
        Ok(())
    }
}

pub struct AcpSession {
    rt: Runtime,
    local: LocalSet,
    conn: Rc<ClientSideConnection>,
    session_id: SessionId,
    buffer: Arc<Mutex<String>>,
    system_prompt: String,
    turn: usize,
    _child: Child,
}

impl AcpSession {
    pub fn connect(cfg: &Config) -> Result<Self> {
        let parts = shlex::split(&cfg.acp_cmd)
            .ok_or_else(|| PluginError::Config("invalid quoting in acp_cmd".into()))?;
        let Some((program, args)) = parts.split_first() else {
            return Err(PluginError::Config("acp_cmd is empty".into()));
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| PluginError::Acp(format!("tokio runtime: {e}")))?;
        let local = LocalSet::new();

        let (child, conn, buffer, session_id) = local.block_on(&rt, async {
            let mut child = Command::new(program)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .env("NO_COLOR", "1")
                .env("TERM", "dumb")
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| PluginError::Acp(format!("failed to spawn '{program}': {e}")))?;

            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| PluginError::Acp("missing stdin".into()))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| PluginError::Acp("missing stdout".into()))?;

            let buffer = Arc::new(Mutex::new(String::new()));
            let handler = AcpClientHandler {
                buffer: Arc::clone(&buffer),
            };

            let (conn, io_task) =
                ClientSideConnection::new(handler, stdin.compat_write(), stdout.compat(), |fut| {
                    tokio::task::spawn_local(fut);
                });
            tokio::task::spawn_local(async move {
                let _ = io_task.await;
            });

            let init_req = InitializeRequest {
                protocol_version: V1,
                client_capabilities: ClientCapabilities::default(),
                meta: None,
            };
            conn.initialize(init_req)
                .await
                .map_err(|e| PluginError::Acp(format!("initialize failed: {e}")))?;

            let cwd = env::current_dir().unwrap_or_else(|_| "/tmp".into());
            let new_sess = conn
                .new_session(NewSessionRequest {
                    cwd,
                    mcp_servers: Vec::new(),
                    meta: None,
                })
                .await
                .map_err(|e| PluginError::Acp(format!("new_session failed: {e}")))?;

            if !cfg.model.is_empty() {
                let _ = conn
                    .set_session_model(SetSessionModelRequest {
                        session_id: new_sess.session_id.clone(),
                        model_id: ModelId(cfg.model.clone().into()),
                        meta: None,
                    })
                    .await;
            }

            Ok::<_, PluginError>((child, Rc::new(conn), buffer, new_sess.session_id))
        })?;

        Ok(Self {
            rt,
            local,
            conn,
            session_id,
            buffer,
            system_prompt: cfg.prompt.replace("{target_lang}", &cfg.target_lang),
            turn: 0,
            _child: child,
        })
    }

    pub fn session_id_label(&self) -> String {
        self.session_id.0.to_string()
    }

    pub fn is_first_turn(&self) -> bool {
        self.turn == 0
    }

    pub fn translate_batch(&mut self, batch: &[CueEntry]) -> Result<String> {
        if let Ok(mut buf) = self.buffer.lock() {
            buf.clear();
        }

        let lines = format_batch(batch);
        let prompt = if self.turn > 0 {
            format!("Translate the next batch using the same rules and [ID] format:\n{lines}")
        } else {
            format!(
                "{}\n\n\
                Format requirements:\n\
                - Preserve all tag placeholders like <T0>, <T1> and line breaks (\\N) in their exact positions.\n\
                - Output ONLY the translated lines using the exact format: [ID] translated text\n\
                - Do NOT add explanations, notes, markdown code fences, or extra text.\n\
                - Every input [ID] MUST appear exactly once in your output, in the same order.\n\n\
                Lines to translate:\n{lines}",
                self.system_prompt.trim()
            )
        };

        let conn = Rc::clone(&self.conn);
        let sid = self.session_id.clone();
        let content = vec![ContentBlock::from(prompt)];

        self.local.block_on(&self.rt, async move {
            conn.prompt(PromptRequest {
                session_id: sid,
                prompt: content,
                meta: None,
            })
            .await
            .map_err(|e| PluginError::Acp(format!("prompt failed: {e}")))
        })?;

        self.turn += 1;
        Ok(self.buffer.lock().map(|b| b.clone()).unwrap_or_default())
    }
}
