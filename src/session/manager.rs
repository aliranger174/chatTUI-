use crate::api::providers::gemini_model_id;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static SAVE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// Provider data that must be echoed back verbatim on replay: Gemini's
    /// `thoughtSignature`, or Anthropic's thinking blocks before this call.
    /// Absent otherwise and for sessions recorded before it was preserved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

const REPLAY_VERSION: u8 = 1;

/// How long a tool-using run took, saved on its last message so the
/// transcript can show its `Worked for` row again after a reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRecord {
    /// From the accepted submit until the run ended.
    pub elapsed_ms: u64,
    /// Unix time in seconds when the run finished.
    pub finished_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayScope {
    version: u8,
    provider: String,
    model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallRecord>>,
    /// Origin of opaque signatures, shared by the entire assistant turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_scope: Option<ReplayScope>,
    /// The original failure status of a tool result, including after reload.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    /// Reasoning the model showed before this answer. Never sent back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// How long the model reasoned, in seconds, when it was measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_secs: Option<u64>,
    /// Timing on the last assistant response or tool result of a tool-using run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<WorkRecord>,
}

impl Message {
    pub fn replay_signature<'a>(
        &self,
        call: &'a ToolCallRecord,
        provider: &str,
        model: &str,
    ) -> Option<&'a str> {
        let signature = call.signature.as_deref()?;
        let compatible = match &self.replay_scope {
            Some(scope) => {
                scope.version == REPLAY_VERSION
                    && scope.provider == provider
                    && if provider == "gemini" {
                        gemini_model_id(&scope.model) == gemini_model_id(model)
                    } else {
                        scope.model == model
                    }
            }
            // Older sessions carry no model ID. Claude stored an array of
            // blocks, while Gemini stored a single opaque string.
            None => match provider {
                "anthropic" => signature.trim_start().starts_with('['),
                "gemini" => !signature.trim_start().starts_with('['),
                _ => false,
            },
        };
        compatible.then_some(signature)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: u64,
    pub title: String,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<crate::context::CompactionState>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    sessions: Vec<Session>,
    current: usize,
}

pub struct SessionManager {
    store: Store,
    path: PathBuf,
}

impl SessionManager {
    pub fn load() -> Result<Self> {
        let path = history_path(crate::paths::app_data_dir().as_deref());
        let mut manager = Self {
            store: Store::default(),
            path,
        };
        if manager.path.exists() {
            // A corrupt history must never brick startup: quarantine the
            // file and start fresh instead of failing.
            use std::io::Read;
            let mut bytes = Vec::new();
            fs::File::open(&manager.path)?
                .take(MAX_HISTORY_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_HISTORY_BYTES {
                anyhow::bail!("conversation history exceeds 64 MiB — preserve or archive sessions.json before continuing");
            }
            match serde_json::from_slice(&bytes) {
                Ok(store) => {
                    manager.store = store;
                    manager.split_saved_reasoning();
                }
                Err(error) => {
                    // Hard-linking a unique name never replaces an earlier
                    // quarantine. If this or the unlink fails, keep the
                    // original file and refuse startup instead of saving a
                    // fresh store over the only recoverable history.
                    let quarantine = unique_quarantine_path(&manager.path);
                    fs::hard_link(&manager.path, &quarantine).with_context(|| {
                        format!("history is unreadable ({error}); preserving {}", manager.path.display())
                    })?;
                    fs::remove_file(&manager.path).with_context(|| {
                        format!("history is unreadable ({error}); preserving {}", manager.path.display())
                    })?;
                    eprintln!(
                        "chatTUI: sessions.json was unreadable ({error}); preserved at {} and starting fresh",
                        quarantine.display()
                    );
                }
            }
        }
        if manager.store.sessions.is_empty() {
            manager.new_session()?;
        } else {
            manager.store.current = manager.store.current.min(manager.store.sessions.len() - 1);
        }
        Ok(manager)
    }

    pub fn save(&self) -> Result<()> {
        // Compact, not pretty: the whole store is rewritten on every change,
        // and indentation only makes it larger and slower to write.
        let data = serde_json::to_vec(&self.store)?;
        if data.len() > MAX_HISTORY_BYTES {
            anyhow::bail!("conversation history exceeds the 64 MiB save limit");
        }
        crate::paths::write_atomically(&self.path, &data).context("saving history")
    }

    pub fn current(&self) -> &Session {
        &self.store.sessions[self.store.current]
    }
    pub fn current_mut(&mut self) -> &mut Session {
        &mut self.store.sessions[self.store.current]
    }
    pub fn sessions(&self) -> &[Session] {
        &self.store.sessions
    }

    pub fn current_index(&self) -> usize {
        self.store.current
    }

    pub fn len(&self) -> usize {
        self.store.sessions.len()
    }

    pub fn select(&mut self, index: usize) -> Result<()> {
        // Re-selecting the open conversation changes nothing to save.
        if index < self.store.sessions.len() && index != self.store.current {
            self.store.current = index;
            self.save()?;
        }
        Ok(())
    }

    pub fn delete_at(&mut self, index: usize) -> Result<()> {
        if self.store.sessions.len() <= 1 || index >= self.store.sessions.len() {
            return Ok(());
        }
        self.store.sessions.remove(index);
        if self.store.current == index {
            self.store.current = self.store.current.min(self.store.sessions.len() - 1);
        } else if self.store.current > index {
            self.store.current -= 1;
        }
        self.save()
    }

    pub fn new_session(&mut self) -> Result<()> {
        // Sessions are newest-first; looking at last() reused id 2 forever.
        let id = self.store.sessions.iter().map(|s| s.id).max().unwrap_or(0)
            .checked_add(1).context("session id overflow")?;
        self.store.sessions.insert(
            0,
            Session {
                id,
                title: "New conversation".into(),
                messages: Vec::new(),
                compaction: None,
            },
        );
        self.store.current = 0;
        self.save()
    }

    pub fn add_message(&mut self, role: impl Into<String>, content: impl Into<String>) -> Result<()> {
        let message = Message {
            role: role.into(),
            content: content.into(),
            tool_call_id: None,
            tool_calls: None,
            replay_scope: None,
            is_error: false,
            reasoning: None,
            reasoning_secs: None,
            work: None,
        };
        let session = self.current_mut();
        if session.title == "New conversation" && message.role == "user" {
            session.title = message
                .content
                .lines()
                .next()
                .unwrap_or("New conversation")
                .chars()
                .take(42)
                .collect();
        }
        session.messages.push(message);
        self.save()
    }

    pub fn add_tool_result(&mut self, tool_call_id: impl Into<String>, content: impl Into<String>, is_error: bool) -> Result<()> {
        let message = Message {
            role: "tool".into(),
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: None,
            replay_scope: None,
            is_error,
            reasoning: None,
            reasoning_secs: None,
            work: None,
        };
        self.current_mut().messages.push(message);
        self.save()
    }

    /// An assistant answer, with the reasoning shown before it, how many
    /// seconds that reasoning took, and the timing of the run it ends.
    pub fn add_assistant(
        &mut self,
        content: String,
        reasoning: Option<String>,
        reasoning_secs: Option<u64>,
        work: Option<WorkRecord>,
    ) -> Result<()> {
        self.push_assistant(content, reasoning, reasoning_secs, None, None, work)
    }

    pub fn add_assistant_with_tools(
        &mut self,
        content: String,
        reasoning: Option<String>,
        reasoning_secs: Option<u64>,
        tool_calls: Vec<ToolCallRecord>,
        provider: &str,
        model: &str,
    ) -> Result<()> {
        let scope = tool_calls
            .iter()
            .any(|call| call.signature.is_some())
            .then(|| ReplayScope {
                version: REPLAY_VERSION,
                provider: provider.into(),
                model: model.into(),
            });
        self.push_assistant(content, reasoning, reasoning_secs, Some(tool_calls), scope, None)
    }

    fn push_assistant(
        &mut self,
        content: String,
        reasoning: Option<String>,
        reasoning_secs: Option<u64>,
        tool_calls: Option<Vec<ToolCallRecord>>,
        replay_scope: Option<ReplayScope>,
        work: Option<WorkRecord>,
    ) -> Result<()> {
        self.current_mut().messages.push(Message {
            role: "assistant".into(),
            content,
            tool_call_id: None,
            tool_calls,
            replay_scope,
            is_error: false,
            reasoning,
            reasoning_secs,
            work,
        });
        self.save()
    }

    /// Histories from before 0.2.18 kept reasoning inside the answer as
    /// leading `<think>` blocks. Move it to the `reasoning` field on load.
    fn split_saved_reasoning(&mut self) {
        for message in self.store.sessions.iter_mut().flat_map(|s| s.messages.iter_mut()) {
            if message.role != "assistant" || message.reasoning.is_some() {
                continue;
            }
            let (reasoning, answer) = crate::api::types::split_inline_reasoning(&message.content);
            if !reasoning.is_empty() {
                let answer = answer.to_string();
                message.reasoning = Some(reasoning);
                message.content = answer;
            }
        }
    }
}

fn history_path(app_data_dir: Option<&Path>) -> PathBuf {
    app_data_dir
        .map(|dir| dir.join("sessions.json"))
        .unwrap_or_else(|| PathBuf::from("sessions.json"))
}

fn unique_quarantine_path(path: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_nanos())
        .unwrap_or(0);
    path.with_file_name(format!(
        "sessions.json.corrupt-{stamp}-{}-{}",
        std::process::id(),
        SAVE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

#[cfg(test)]
impl SessionManager {
    pub fn for_tests() -> Self {
        let mut manager = Self {
            store: Store::default(),
            path: std::env::temp_dir().join(format!(
                "chat-tui-test-sessions-{}-{}.json",
                std::process::id(),
                SAVE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            )),
        };
        manager.new_session().unwrap();
        manager
    }

    pub fn reload_for_tests(self) -> Session {
        let mut store: Store = serde_json::from_slice(&fs::read(&self.path).unwrap()).unwrap();
        fs::remove_file(self.path).unwrap();
        store.sessions.remove(store.current)
    }

    /// Make every later save fail: a directory now sits at the history path.
    pub fn break_saves_for_tests(&self) {
        let _ = std::fs::remove_file(&self.path);
        std::fs::create_dir_all(&self.path).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_work_record_saves_with_its_final_answer_and_old_messages_load_without_it() {
        let mut manager = SessionManager::for_tests();
        manager.add_message("user", "question").unwrap();
        let record = WorkRecord {
            elapsed_ms: 1_631_000,
            finished_at: 1_766_654_640,
        };
        manager
            .add_assistant("done".into(), None, None, Some(record))
            .unwrap();
        manager
            .add_assistant("plain".into(), None, None, None)
            .unwrap();
        let saved = serde_json::to_string(&manager.store).unwrap();
        assert_eq!(saved.matches("\"work\"").count(), 1, "{saved}");
        let messages = manager.reload_for_tests().messages;
        assert_eq!(messages[1].work, Some(record));
        assert!(messages[2].work.is_none());

        let legacy: Message =
            serde_json::from_str(r#"{"role":"assistant","content":"old"}"#).unwrap();
        assert!(legacy.work.is_none());
    }

    #[test]
    fn saved_signatures_are_scoped_to_the_original_provider_and_model() {
        let mut manager = SessionManager::for_tests();
        let record = ToolCallRecord {
            id: "c1".into(),
            name: "list_files".into(),
            arguments: "{}".into(),
            signature: Some("opaque".into()),
        };
        manager
            .add_assistant_with_tools(String::new(), None, None, vec![record], "gemini", "m1")
            .unwrap();
        manager.add_tool_result("c1", "done", false).unwrap();
        let history = manager.reload_for_tests();
        let mut message = history.messages[0].clone();
        let call = &message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(
            message.replay_signature(call, "gemini", "m1"),
            Some("opaque")
        );
        assert_eq!(message.replay_signature(call, "other", "m1"), None);
        assert_eq!(message.replay_signature(call, "gemini", "m2"), None);
        message.replay_scope.as_mut().unwrap().model = "models/m1".into();
        for model in ["m1", "publishers/google/models/m1"] {
            assert_eq!(
                message.replay_signature(call, "gemini", model),
                Some("opaque")
            );
        }
        assert_eq!(message.replay_signature(call, "gemini", "other/m1"), None);
        message.replay_scope.as_mut().unwrap().provider = "other".into();
        assert_eq!(message.replay_signature(call, "other", "m1"), None);
        message.replay_scope.as_mut().unwrap().provider = "gemini".into();
        message.replay_scope.as_mut().unwrap().version += 1;
        assert_eq!(message.replay_signature(call, "gemini", "m1"), None);
        assert_eq!(call.signature.as_deref(), Some("opaque"));
        assert!(history.messages[1].replay_scope.is_none());
    }

    #[test]
    fn unscoped_legacy_signatures_only_replay_on_their_original_protocol() {
        for (signature, provider, other) in [
            ("opaque", "gemini", "anthropic"),
            (
                r#"[{"type":"thinking","signature":"sig"}]"#,
                "anthropic",
                "gemini",
            ),
        ] {
            let message: Message = serde_json::from_value(serde_json::json!({
                "role":"assistant", "content":"", "tool_calls":[{
                    "name":"list_files", "id":"c", "arguments":"{}", "signature":signature,
                }],
            }))
            .unwrap();
            assert!(message.replay_scope.is_none());
            let call = &message.tool_calls.as_ref().unwrap()[0];
            assert_eq!(
                message.replay_signature(call, provider, "m"),
                Some(signature)
            );
            assert_eq!(message.replay_signature(call, other, "m"), None);
            assert_eq!(message.replay_signature(call, "custom", "m"), None);
        }
    }

    #[test]
    fn context_metadata_defaults_and_survives_saved_history_reload() {
        let legacy: Session =
            serde_json::from_str(r#"{"id":1,"title":"old","messages":[]}"#).unwrap();
        assert!(legacy.compaction.is_none());
        let mut manager = SessionManager::for_tests();
        manager.add_message("user", "old prompt").unwrap();
        manager.add_message("assistant", "old answer").unwrap();
        manager.add_message("user", "current prompt").unwrap();
        let before = serde_json::to_value(&manager.current().messages).unwrap();
        manager.current_mut().compaction = Some(crate::context::CompactionState {
            summary: "reference notes".into(),
            cursor: 2,
        });
        manager.save().unwrap();
        let store: Store = serde_json::from_slice(&std::fs::read(&manager.path).unwrap()).unwrap();
        assert_eq!(store.sessions[0].compaction.as_ref().unwrap().cursor, 2);
        assert_eq!(
            serde_json::to_value(&store.sessions[0].messages).unwrap(),
            before
        );
    }

    #[test]
    fn history_is_saved_compactly_and_reloads() {
        let mut manager = SessionManager::for_tests();
        manager.add_message("user", "hello").unwrap();
        let bytes = std::fs::read(&manager.path).unwrap();
        assert!(!bytes.contains(&b'\n'), "history should be written without indentation");
        let store: Store = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(store.sessions[0].messages[0].content, "hello");
    }

    #[test]
    fn selecting_the_open_session_does_not_rewrite_history() {
        let mut manager = SessionManager::for_tests();
        manager.new_session().unwrap();
        manager.break_saves_for_tests();
        // Any save would fail now, so Ok proves nothing was written.
        assert!(manager.select(manager.current_index()).is_ok());
        assert!(manager.select(1).is_err());
    }

    #[test]
    fn history_uses_the_shared_chat_tui_directory() {
        assert_eq!(
            history_path(Some(Path::new("/home/test/.chatTUI"))),
            PathBuf::from("/home/test/.chatTUI/sessions.json")
        );
        assert_eq!(history_path(None), PathBuf::from("sessions.json"));
    }

    #[test]
    fn new_sessions_have_unique_ids_and_tool_failures_survive_reload() {
        let mut manager = SessionManager::for_tests();
        manager.new_session().unwrap();
        manager.new_session().unwrap();
        let ids: Vec<u64> = manager.sessions().iter().map(|session| session.id).collect();
        assert_eq!(ids, vec![3, 2, 1]);
        manager.add_tool_result("c1", "command failed", true).unwrap();
        let bytes = std::fs::read(&manager.path).unwrap();
        let store: Store = serde_json::from_slice(&bytes).unwrap();
        assert!(store.sessions[0].messages[0].is_error);
        let old: Message = serde_json::from_str(r#"{"role":"tool","content":"ok"}"#).unwrap();
        assert!(!old.is_error);
    }

    #[test]
    fn tool_call_record_round_trips_the_signature() {
        let record = ToolCallRecord {
            id: "c1".into(),
            name: "list_files".into(),
            arguments: "{}".into(),
            signature: Some("sig-bytes".into()),
        };
        let json = serde_json::to_string(&record).unwrap();
        let back: ToolCallRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.signature.as_deref(), Some("sig-bytes"));
    }

    #[test]
    fn legacy_tool_call_records_have_no_signature() {
        // Sessions written before signatures existed must load unchanged.
        let back: ToolCallRecord =
            serde_json::from_str(r#"{"id":"c1","name":"x","arguments":"{}"}"#).unwrap();
        assert_eq!(back.signature, None);
    }

    #[test]
    fn signature_free_records_serialize_without_the_field() {
        let record = ToolCallRecord {
            id: "c1".into(),
            name: "list_files".into(),
            arguments: "{}".into(),
            signature: None,
        };
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("signature"));
    }

    #[test]
    fn old_think_tags_move_to_the_reasoning_field_and_later_tags_stay() {
        let mut manager = SessionManager::for_tests();
        manager.add_message("assistant", "<think>old plan</think>The answer").unwrap();
        manager.add_message("assistant", "Quote: <think>x</think>").unwrap();
        manager.add_message("user", "<think>typed by the user</think>").unwrap();
        manager.split_saved_reasoning();
        let messages = &manager.current().messages;
        assert_eq!(messages[0].reasoning.as_deref(), Some("old plan"));
        assert_eq!(messages[0].content, "The answer");
        assert_eq!(messages[1].reasoning, None);
        assert_eq!(messages[1].content, "Quote: <think>x</think>");
        assert_eq!(messages[2].content, "<think>typed by the user</think>");
    }

    #[test]
    fn reasoning_is_saved_and_reloads() {
        let mut manager = SessionManager::for_tests();
        manager
            .add_assistant("answer".into(), Some("plan".into()), Some(12), None)
            .unwrap();
        let store: Store = serde_json::from_slice(&std::fs::read(&manager.path).unwrap()).unwrap();
        assert_eq!(store.sessions[0].messages[0].reasoning.as_deref(), Some("plan"));
        assert_eq!(store.sessions[0].messages[0].reasoning_secs, Some(12));
        assert_eq!(store.sessions[0].messages[0].content, "answer");
    }
}
