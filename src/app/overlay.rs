//! The full-screen popups: keyboard shortcuts, saved-conversation history,
//! and the code-block browser. Opening, navigating and acting within each
//! overlay lives here; the rendering side is in `crate::ui::overlay`.

use crate::api::types::ReasoningEffort;
use crate::app::{App, Cell, ClipboardPending};
use crate::sandbox::permissions::PermissionMode;
use std::time::{Duration, Instant};

/// Full-screen popups rendered on top of the interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    Shortcuts,
    History { selected: usize },
    Code { selected: usize },
    Models { selected: usize },
    Providers { selected: usize },
    Effort { selected: usize },
    Permissions { selected: usize },
}

impl App {
    fn current_effort_index(&self) -> usize {
        reasoning_efforts()
            .iter()
            .position(|effort| *effort == self.config.reasoning_effort)
            .unwrap_or(0)
    }

    pub fn open_effort(&mut self) {
        self.overlay = Some(Overlay::Effort {
            selected: self.current_effort_index(),
        });
    }

    pub fn move_effort_selection(&mut self, delta: i32) {
        let len = reasoning_efforts().len();
        if let Some(Overlay::Effort { selected }) = &mut self.overlay {
            *selected = (*selected as i32 + delta).rem_euclid(len as i32) as usize;
        }
    }

    pub fn apply_selected_effort(&mut self) {
        let Some(Overlay::Effort { selected }) = self.overlay else {
            return;
        };
        let Some(effort) = reasoning_efforts().get(selected).copied() else {
            self.overlay = None;
            return;
        };
        if effort != self.config.reasoning_effort {
            self.config.reasoning_effort = effort;
            self.push_notice(format!("reasoning effort set to {}", effort.as_str()));
        }
        self.overlay = None;
    }

    pub(super) fn open_permissions(&mut self) {
        let selected = PermissionMode::ALL
            .iter()
            .position(|&mode| mode == self.sandbox.config.permission_mode)
            .unwrap_or(0);
        self.overlay = Some(Overlay::Permissions { selected });
    }

    pub fn move_permission_selection(&mut self, delta: i32) {
        if let Some(Overlay::Permissions { selected }) = &mut self.overlay {
            let len = PermissionMode::ALL.len() as i32;
            *selected = (*selected as i32 + delta).rem_euclid(len) as usize;
        }
    }

    pub fn apply_selected_permission(&mut self) {
        let Some(Overlay::Permissions { selected }) = self.overlay else {
            return;
        };
        if let Some(&mode) = PermissionMode::ALL.get(selected) {
            if mode != self.sandbox.config.permission_mode {
                self.set_permission_mode(mode);
            }
        }
        self.overlay = None;
    }

    pub fn toggle_shortcuts(&mut self) {
        self.overlay = match self.overlay {
            Some(Overlay::Shortcuts) => None,
            _ => Some(Overlay::Shortcuts),
        };
    }

    pub fn toggle_history(&mut self) {
        if self
            .overlay
            .is_some_and(|o| matches!(o, Overlay::History { .. }))
        {
            self.overlay = None;
        } else {
            self.open_history();
        }
    }

    pub fn open_history(&mut self) {
        self.delete_armed = None;
        self.overlay = Some(Overlay::History {
            selected: self.sessions.current_index(),
        });
    }

    pub fn move_history_selection(&mut self, delta: i32) {
        let len = self.sessions.len();
        if len == 0 {
            return;
        }
        self.delete_armed = None;
        if let Some(Overlay::History { selected }) = &mut self.overlay {
            let next = (*selected as i32 + delta).rem_euclid(len as i32);
            *selected = next as usize;
        }
    }

    /// A tool round paused on an approval prompt belongs to the conversation
    /// on screen. Before that conversation is left or deleted, end the run
    /// so its calls are answered in the right history, not the next one.
    fn stop_paused_round(&mut self) -> bool {
        if self.streaming {
            self.interrupt();
        }
        // A tool already in flight must report its outcome in the original
        // session. Never switch or delete that session until it has finished.
        if self.streaming || self.tool_round.is_some() {
            self.push_notice("wait for the running tool to stop before changing sessions".into());
            return false;
        }
        true
    }

    pub fn load_selected_session(&mut self) {
        let Some(Overlay::History { selected }) = self.overlay else {
            return;
        };
        if selected != self.sessions.current_index() {
            if !self.stop_paused_round() {
                return;
            }
            let saved = self.sessions.select(selected);
            self.sandbox.reset_chat();
            self.rebuild_cells();
            self.report_save(saved);
            self.scroll_from_bottom = 0;
        }
        self.overlay = None;
    }

    /// `d` in the history card: the first press arms the selected row, a
    /// second press on the same row deletes it.
    pub fn delete_selected_session(&mut self) {
        let Some(Overlay::History { selected }) = self.overlay else {
            return;
        };
        if self.sessions.len() <= 1 {
            return;
        }
        if self.delete_armed != Some(selected) {
            self.delete_armed = Some(selected);
            return;
        }
        self.delete_armed = None;
        let was_current = selected == self.sessions.current_index();
        if was_current && !self.stop_paused_round() {
            return;
        }
        let saved = self.sessions.delete_at(selected);
        let len = self.sessions.len();
        if let Some(Overlay::History { selected }) = &mut self.overlay {
            *selected = (*selected).min(len - 1);
        }
        if was_current {
            self.sandbox.reset_chat();
            self.rebuild_cells();
            self.scroll_from_bottom = 0;
        }
        self.report_save(saved);
    }

    // -- code blocks -----------------------------------------------------------

    /// Every fenced code block in the conversation, in order. An in-flight
    /// streamed response is included too, so code can be copied while it is
    /// still being generated.
    pub fn code_blocks(&self) -> Vec<crate::code::CodeBlock> {
        let mut blocks = Vec::new();
        for cell in &self.cells {
            if let Cell::Assistant(text) = cell {
                blocks.extend(crate::code::extract(text));
            }
        }
        if !self.response.is_empty() {
            blocks.extend(crate::code::extract(&self.response));
        }
        blocks
    }

    pub fn open_code(&mut self) {
        if self.code_blocks().is_empty() {
            self.push_error("no code blocks in this conversation yet".into());
            return;
        }
        self.overlay = Some(Overlay::Code { selected: 0 });
    }

    pub fn toggle_code(&mut self) {
        if self
            .overlay
            .is_some_and(|o| matches!(o, Overlay::Code { .. }))
        {
            self.overlay = None;
        } else {
            self.open_code();
        }
    }

    pub fn move_code_selection(&mut self, delta: i32) {
        let len = self.code_blocks().len();
        if len == 0 {
            return;
        }
        if let Some(Overlay::Code { selected }) = &mut self.overlay {
            *selected = (*selected as i32 + delta).rem_euclid(len as i32) as usize;
        }
    }

    /// `Enter` in the code overlay: probe tools on a worker, then send any
    /// OSC 52 sequence from the terminal loop after the worker completes.
    pub fn copy_selected_code(&mut self) {
        let Some(Overlay::Code { selected }) = self.overlay else { return; };
        self.overlay = None;
        let Some(block) = self.code_blocks().into_iter().nth(selected) else {
            return;
        };
        let lang = if block.lang.is_empty() {
            "code"
        } else {
            &block.lang
        };
        let label = format!("{lang} block ({} lines)", block.code.lines().count());
        self.start_copy(block.code, Some(label));
    }

    pub fn copy_selection(&mut self, text: String) {
        self.start_copy(text, None);
    }

    fn start_copy(&mut self, text: String, block: Option<String>) {
        if self.clipboard_pending.is_some() {
            self.show_copy_feedback("clipboard busy — try again shortly".into());
            return;
        }
        if block.is_some() {
            self.push_notice("copying code block…".into());
        } else {
            self.show_copy_feedback("copying selection…".into());
        }
        let task = tokio::task::spawn_blocking(move || {
            let method = crate::clipboard::try_system_clipboard(&text);
            (text, method)
        });
        self.clipboard_pending = Some(ClipboardPending { task, block });
    }

    fn show_copy_feedback(&mut self, message: String) {
        self.copy_feedback = Some((message, Instant::now() + Duration::from_secs(3)));
    }

    pub fn copy_feedback(&self) -> Option<&str> {
        self.copy_feedback
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(message, _)| message.as_str())
    }

    /// Report whether the footer changed, including its expiry on an idle screen.
    pub async fn receive_clipboard(&mut self) -> bool {
        let expired = self.copy_feedback.is_some() && self.copy_feedback().is_none();
        if expired {
            self.copy_feedback = None;
        }
        if !self
            .clipboard_pending
            .as_ref()
            .is_some_and(|pending| pending.task.is_finished())
        {
            return expired;
        }
        let pending = self.clipboard_pending.take().expect("checked above");
        let result = match pending.task.await {
            Ok((text, method)) => crate::clipboard::finish_copy(&text, method),
            Err(error) => Err(error.into()),
        };
        self.report_copy(pending.block, result);
        true
    }

    fn report_copy(
        &mut self,
        block: Option<String>,
        result: anyhow::Result<crate::clipboard::CopyOutcome>,
    ) {
        let label = block.as_deref().unwrap_or("selection");
        let failed = result.is_err();
        let message = match result {
            Ok(outcome) if outcome.verified => format!("copied {label} via {}", outcome.method),
            Ok(outcome) => {
                let mut message = format!("sent {label} via {} — paste to confirm", outcome.method);
                if let Some(hint) = outcome.hint {
                    message.push_str(&format!(" ({hint})"));
                }
                message
            }
            Err(error) => format!("clipboard failed — {error}"),
        };
        if block.is_none() {
            self.show_copy_feedback(message);
        } else if failed {
            self.push_error(message);
        } else {
            self.push_notice(message);
        }
    }

}

pub(crate) const fn reasoning_efforts() -> [ReasoningEffort; 7] {
    [
        ReasoningEffort::Auto,
        ReasoningEffort::Off,
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::config::Config;
    use crate::session::manager::SessionManager;

    fn test_app() -> App {
        App::new(Config::default(), SessionManager::for_tests())
    }

    #[test]
    fn replay_keeps_assistant_text_before_tool_calls_and_results() {
        use crate::session::manager::ToolCallRecord;
        let mut app = test_app();
        app.sessions
            .add_assistant_with_tools(
                "Checking the directory".into(),
                None,
                None,
                vec![ToolCallRecord {
                    id: "list".into(),
                    name: "list_files".into(),
                    arguments: "{}".into(),
                    signature: None,
                }],
                "fixture",
                "model",
            )
            .unwrap();
        app.sessions
            .add_tool_result("list", "file.txt", false)
            .unwrap();
        app.rebuild_cells();
        assert!(matches!(
            app.cells.as_slice(),
            [
                Cell::Assistant(_),
                Cell::ToolCall { .. },
                Cell::ToolResult { content, .. }
            ] if content == "file.txt"
        ));
    }

    #[tokio::test]
    async fn selection_feedback_stays_out_of_history_and_expires() {
        let mut app = test_app();
        app.report_copy(
            None,
            Ok(crate::clipboard::CopyOutcome {
                method: "terminal clipboard (OSC 52)".into(),
                verified: false,
                hint: None,
            }),
        );
        let message = app.copy_feedback().unwrap();
        assert!(message.contains("OSC 52") && message.contains("paste to confirm"));
        assert!(app.cells.is_empty());
        app.report_copy(
            None,
            Ok(crate::clipboard::CopyOutcome {
                method: "system clipboard".into(),
                verified: true,
                hint: None,
            }),
        );
        assert!(app.copy_feedback().unwrap().contains("copied selection"));
        app.copy_feedback.as_mut().unwrap().1 = std::time::Instant::now();
        assert!(app.copy_feedback().is_none());
        assert!(app.receive_clipboard().await);
        assert!(!app.receive_clipboard().await);
        assert!(app.cells.is_empty());
        app.report_copy(
            Some("rust block (2 lines)".into()),
            Ok(crate::clipboard::CopyOutcome {
                method: "system clipboard".into(),
                verified: true,
                hint: None,
            }),
        );
        assert!(
            matches!(app.cells.last(), Some(Cell::Notice(msg)) if msg.contains("copied rust block (2 lines)"))
        );
    }

    #[test]
    fn code_blocks_are_collected_from_assistant_messages() {
        let mut app = test_app();
        app.cells.push(Cell::Assistant(
            "intro\n```rust\nlet x = 1;\n```\nmiddle\n```js\nlet y = 2;\n```".into(),
        ));
        app.response = "```py\nprint(1)".into(); // streamed, still unclosed
        let blocks = app.code_blocks();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].lang, "rust");
        assert_eq!(blocks[0].code, "let x = 1;");
        assert_eq!(blocks[1].lang, "js");
        assert_eq!(blocks[2].lang, "py");
    }

    #[test]
    fn code_overlay_opens_only_with_blocks() {
        let mut app = test_app();
        app.open_code();
        assert!(app.overlay.is_none());
        assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
        app.cells
            .push(Cell::Assistant("```\ncode here\n```".into()));
        app.open_code();
        assert!(matches!(app.overlay, Some(Overlay::Code { selected: 0 })));
        app.move_code_selection(3); // wraps around with a single block
        assert!(matches!(app.overlay, Some(Overlay::Code { selected: 0 })));
    }

    #[test]
    fn effort_overlay_opens_at_current_value_and_applies_selection() {
        let mut app = test_app();
        app.config.reasoning_effort = ReasoningEffort::Medium;
        app.open_effort();
        assert!(matches!(app.overlay, Some(Overlay::Effort { selected: 3 })));

        app.move_effort_selection(1);
        assert!(matches!(app.overlay, Some(Overlay::Effort { selected: 4 })));
        app.apply_selected_effort();
        assert_eq!(app.config.reasoning_effort, ReasoningEffort::High);
        assert!(app.overlay.is_none());
        assert!(matches!(app.cells.last(), Some(Cell::Notice(text)) if text.contains("high")));
    }

    #[test]
    fn effort_overlay_wraps_and_keeps_same_value_quiet() {
        let mut app = test_app();
        app.open_effort();
        app.move_effort_selection(-1);
        assert!(matches!(app.overlay, Some(Overlay::Effort { selected: 6 })));
        app.apply_selected_effort();
        assert_eq!(app.config.reasoning_effort, ReasoningEffort::Max);

        let notice_count = app.cells.len();
        app.open_effort();
        app.apply_selected_effort();
        assert_eq!(app.cells.len(), notice_count);
    }

    #[test]
    fn history_overlay_moves_and_clamps() {
        let mut app = test_app();
        app.sessions.new_session().unwrap();
        app.sessions.new_session().unwrap();
        app.open_history();
        app.move_history_selection(5);
        if let Some(Overlay::History { selected }) = app.overlay {
            assert!(selected < app.sessions.len());
        } else {
            panic!("history overlay should be open");
        }
    }

    #[test]
    fn deleting_a_conversation_needs_a_second_d_on_the_same_row() {
        let mut app = test_app();
        app.sessions.new_session().unwrap();
        app.open_history();
        app.delete_selected_session();
        assert_eq!(app.sessions.len(), 2, "one press only arms the delete");
        // Moving away disarms it.
        app.move_history_selection(1);
        app.move_history_selection(-1);
        app.delete_selected_session();
        assert_eq!(app.sessions.len(), 2);
        app.delete_selected_session();
        assert_eq!(app.sessions.len(), 1);
    }
}
