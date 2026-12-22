use super::{
    ui::{AScoutRunView, Interface, Request},
    view,
};
use ascout::control_plane::gateway::agent::protocol::{BranchRole, UiPrompt};
use ascout::control_plane::gateway::ui::Connection;
use ascout::control_plane::speculative_tree::BranchStatus;
use ascout::control_plane::ui_projection::UiProjection;
use ascout::protocol::contract::MaterializationResolution;
use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

struct Terminal(libc::termios);
impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.0);
        }
        print!("\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
    }
}

pub fn start(
    interface: Interface,
    connection: Connection,
    reader: UiProjection,
) -> io::Result<JoinHandle<()>> {
    let mut original = std::mem::MaybeUninit::uninit();
    if unsafe { libc::tcgetattr(0, original.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let original = unsafe { original.assume_init() };
    let mut raw = original;
    unsafe {
        libc::cfmakeraw(&mut raw);
    }
    if unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) } != 0 {
        return Err(io::Error::last_os_error());
    }
    print!("\x1b[?1049h\x1b[?25l");
    io::stdout().flush()?;
    Ok(std::thread::spawn(move || {
        let _terminal = Terminal(original);
        if let Err(error) = run(&interface, &connection, &reader) {
            eprintln!("TUI: {error}");
            let _ = connection.request(Request::Shutdown);
        }
    }))
}

fn run(interface: &Interface, connection: &Connection, reader: &UiProjection) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for byte in io::stdin().lock().bytes() {
            if tx.send(byte).is_err() {
                break;
            }
        }
    });
    run_input(interface, connection, reader, rx)
}

fn run_input(
    interface: &Interface,
    connection: &Connection,
    reader: &UiProjection,
    rx: mpsc::Receiver<io::Result<u8>>,
) -> io::Result<()> {
    let mut tui = TuiState::default();
    loop {
        let mut state = super::ui::run_view(reader.state_event_set());
        let warnings = reader.warnings();
        if !warnings.is_empty() {
            state.notice = warnings.join("\n");
        }
        if !state.connected {
            break;
        }
        let prompt = state
            .prompts
            .iter()
            .find(|(_, (owner, _))| Some(owner) == state.tree.authority_branch_id.as_ref())
            .map(|(id, (_, prompt))| (id, prompt));
        tui.sync_prompt(prompt);
        tui.sync_conflicts(&state);
        tui.render_content(interface, &state, prompt)?;
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(byte)) => tui.handle_byte(byte, connection, &state, prompt),
            Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = connection.request(Request::Shutdown);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => tui.handle_escape_timeout(connection, &state, prompt),
        }
    }
    Ok(())
}

#[derive(Default)]
struct LineBuffer {
    text: String,
    cursor: usize,
    pending_utf8: Vec<u8>,
}

impl LineBuffer {
    fn as_str(&self) -> &str {
        &self.text
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.pending_utf8.clear();
    }

    fn set(&mut self, value: &str) {
        self.text = value.to_string();
        self.cursor = self.text.len();
        self.pending_utf8.clear();
    }

    fn insert_char(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    fn push_byte(&mut self, byte: u8) {
        self.pending_utf8.push(byte);
        match std::str::from_utf8(&self.pending_utf8) {
            Ok(valid) => {
                self.text.insert_str(self.cursor, valid);
                self.cursor += valid.len();
                self.pending_utf8.clear();
            }
            Err(err) if err.error_len().is_none() && self.pending_utf8.len() < 4 => {}
            Err(_) => {
                self.pending_utf8.clear();
            }
        }
    }

    fn backspace(&mut self) {
        self.pending_utf8.clear();
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.remove(idx);
            self.cursor = idx;
        }
    }

    fn delete(&mut self) {
        self.pending_utf8.clear();
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    fn move_left(&mut self) {
        self.pending_utf8.clear();
        if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = idx;
        }
    }

    fn move_right(&mut self) {
        self.pending_utf8.clear();
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn move_home(&mut self) {
        self.pending_utf8.clear();
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.pending_utf8.clear();
        self.cursor = self.text.len();
    }

    fn clear_before_cursor(&mut self) {
        self.pending_utf8.clear();
        if self.cursor > 0 {
            self.text.drain(..self.cursor);
            self.cursor = 0;
        }
    }
}

#[derive(Default)]
struct TuiState {
    input: LineBuffer,
    escape: Vec<u8>,
    observing: bool,
    events: bool,
    facts: bool,
    selected: Option<String>,
    scroll: usize,
    page_step: usize,
    previous: String,
    hint: String,
    prompt_id: Option<String>,
    prompt_error: String,
    answer: LineBuffer,
    choice: usize,
    conflict_choice: usize,
    confirm_overwrite: bool,
    conflict_signature: String,
    command_index: usize,
    dismissed_command_prompt: Option<String>,
}

impl TuiState {
    fn sync_prompt(&mut self, prompt: Option<(&String, &UiPrompt)>) {
        let next_id = prompt.map(|(id, _)| id.clone());
        if self.prompt_id != next_id {
            self.prompt_id = next_id;
            self.prompt_error.clear();
            self.answer
                .set(prompt.and_then(|(_, p)| p.prefill.as_deref()).unwrap_or(""));
            self.choice = 0;
            self.escape.clear();
            self.scroll = 0;
        }
    }

    fn sync_conflicts(&mut self, state: &AScoutRunView) {
        let sig = state
            .materialization_conflicts
            .iter()
            .map(|c| format!("{}\0{}\0{}", c.path, c.reason, c.overwritable))
            .collect::<Vec<_>>()
            .join("\n");
        if sig != self.conflict_signature {
            self.conflict_signature = sig;
            self.confirm_overwrite = false;
            self.conflict_choice = 0;
        }
    }

    fn conflict_mode(&self, state: &AScoutRunView, prompt: Option<(&String, &UiPrompt)>) -> bool {
        prompt.is_none()
            && !self.observing
            && !self.events
            && !state.materialization_conflicts.is_empty()
    }

    fn matched_commands<'a>(
        &self,
        state: &'a AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) -> Vec<(&'a str, &'a str)> {
        if prompt.is_some()
            || self.observing
            || self.events
            || !state.materialization_conflicts.is_empty()
        {
            return Vec::new();
        }
        let prefix = self.input.as_str();
        if !prefix.starts_with('/')
            || prefix.chars().any(char::is_whitespace)
            || self.dismissed_command_prompt.as_deref() == Some(prefix)
        {
            return Vec::new();
        }
        state
            .commands
            .iter()
            .filter_map(|c| {
                let name = c["name"].as_str()?;
                let full = format!("/{name}");
                full.starts_with(prefix)
                    .then_some((name, c["description"].as_str().unwrap_or("")))
            })
            .collect()
    }

    fn status_header(&self, state: &AScoutRunView, prompt: Option<(&String, &UiPrompt)>) -> String {
        if prompt.is_some() {
            return "AScout · 等待确认 · ↑/↓ 选择 · Enter 提交 · Esc 取消".into();
        }
        if self.events {
            return "AScout · 事件流（只读）· ↑/↓ PgUp/PgDn 滚动 · Esc 返回".into();
        }
        if self.observing {
            if self.selected.is_some() {
                return format!(
                    "AScout · 分支观察（{}）· Tab 切换事件/对话 · Esc 返回",
                    if self.facts { "事件" } else { "对话" }
                );
            }
            return "AScout · 投机树（只读）· 输入编号查看 · Esc 返回".into();
        }

        let active_candidates = state
            .tree
            .branches
            .values()
            .filter(|b| {
                b.role == BranchRole::Candidate
                    && matches!(b.status, BranchStatus::Running | BranchStatus::Blocked(_))
            })
            .count();

        let run_label = if !state.materialization_conflicts.is_empty() {
            format!("写回冲突({})", state.materialization_conflicts.len())
        } else if state.running {
            "运行中".into()
        } else if state.ready {
            "空闲".into()
        } else {
            "等待就绪".into()
        };

        let spec_part = if active_candidates > 0 {
            format!(" · 投机中({active_candidates})")
        } else if let Some(saved) = format_saved_time(
            state.saved_time_measured_ms,
            state.saved_time_estimated_ms,
        ) {
            format!(" · {saved}")
        } else {
            String::new()
        };

        format!(
            "AScout · {run_label}{spec_part} · /ascout 投机树 · /events 事件 · Ctrl-C 中断 · Ctrl-D 退出"
        )
    }

    fn render_content(
        &mut self,
        interface: &Interface,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) -> io::Result<()> {
        let id = self
            .selected
            .as_ref()
            .or(state.tree.authority_branch_id.as_ref());
        let mut content = String::new();
        if self.events {
            if state.events.is_empty() {
                content.push_str("暂无事件记录。\n");
            } else {
                for event in &state.events {
                    content.push_str(&view::event_summary(event));
                    content.push('\n');
                }
            }
        } else if self.observing && self.selected.is_none() {
            content.push_str("投机树 — 只读观察\n");
            let ordered = view::ordered_tree_branches(&state.tree);
            if ordered.is_empty() {
                content.push_str("\n暂无分支。\n");
            } else {
                for (index, (branch, prefix)) in ordered.iter().enumerate() {
                    let is_authority =
                        Some(&branch.branch_id) == state.tree.authority_branch_id.as_ref();
                    content.push_str(&format!(
                        "\n{:>2}  {}{}{}  {} / {}{}{}\n",
                        index + 1,
                        prefix,
                        if is_authority { "★ " } else { "" },
                        view::short_id(&branch.branch_id),
                        view::role_label(branch.role),
                        view::status_label(branch.status),
                        view::cleanup_label(branch.cleanup_state),
                        if is_authority { " [当前权威]" } else { "" },
                    ));
                }
            }
            content.push_str("\n输入编号查看详情；Esc 返回主对话。查看不代表接受。\n");
        } else if let Some(id) = id
            && let Some(branch) = state.tree.branches.get(id)
        {
            if self.observing {
                content.push_str(&view::branch_details(
                    branch,
                    &state.tree,
                    "运行事实见 Tab 事件视图；候选身份见角色与状态",
                ));
            }
            if self.facts {
                for event in state.events.iter().filter(|e| e["branch_id"] == *id) {
                    content.push_str(&view::structured(event));
                }
            } else if let Some(conversation) = interface.conversation(id) {
                if conversation.role == BranchRole::Candidate {
                    content.push_str("\n候选内容；查看不代表接受。\n");
                }
                if !conversation.inherited.is_empty() {
                    content.push_str("\n── 继承上下文 ──\n");
                }
                for message in &conversation.inherited {
                    content.push_str(&message_text(message));
                }
                content.push_str("\n━━ 本 Branch 独有内容 ━━\n");
                for message in &conversation.messages {
                    content.push_str(&message_text(message));
                }
                content.push_str(&conversation.streaming);
            }
        }

        let in_conflict = self.conflict_mode(state, prompt);
        if let Some((_, prompt)) = prompt {
            content = format!(
                "{}\n{}\n",
                prompt.title,
                prompt.message_text.as_deref().unwrap_or("")
            );
            if prompt.kind == "confirm" || prompt.kind == "select" {
                let options = if prompt.kind == "confirm" {
                    vec!["是".into(), "否".into()]
                } else {
                    prompt.options.clone()
                };
                // Keep the selection visible even when the catalog is larger than the terminal.
                let start = self.choice.saturating_sub(4);
                let end = self.choice.saturating_add(2);
                for (index, option) in options.iter().enumerate().take(end).skip(start) {
                    content.push_str(&format!(
                        "{} {}\n",
                        if index == self.choice { "❯" } else { " " },
                        option
                    ));
                }
            } else {
                content.push_str(prompt.placeholder.as_deref().unwrap_or(""));
                content.push('\n');
                if prompt.kind != "secret" {
                    content.push_str(self.answer.as_str());
                }
            }
            if !self.prompt_error.is_empty() {
                content.push_str(&format!("\n{}\n", self.prompt_error));
            }
        } else if in_conflict {
            let can_overwrite_all = state
                .materialization_conflicts
                .iter()
                .all(|c| c.overwritable);
            content.push_str(&format!(
                "\n━━ 工作区写回冲突（{} 个文件）━━\n以下文件在工作区中已发生变化，请选择处理方式：\n",
                state.materialization_conflicts.len()
            ));
            for conflict in &state.materialization_conflicts {
                content.push_str(&format!(
                    "  • {}  ({}){}\n",
                    conflict.path,
                    conflict.reason,
                    if conflict.overwritable {
                        ""
                    } else {
                        " [不可覆盖]"
                    }
                ));
            }
            content.push('\n');
            let overwrite_label = if !can_overwrite_all {
                "覆盖本地文件（存在不可覆盖项，已禁用）"
            } else if self.confirm_overwrite {
                "确认覆盖本地文件？（本地修改将丢失，再次按 Enter 执行 / Esc 取消）"
            } else {
                "覆盖本地文件（用 Agent 产物覆盖冲突文件）"
            };
            let options = [
                "跳过冲突文件（推荐：保留本地修改，仅写回无冲突文件）",
                "放弃本次改动（保持工作区原样）",
                overwrite_label,
            ];
            for (index, label) in options.iter().enumerate() {
                content.push_str(&format!(
                    "{} {}\n",
                    if index == self.conflict_choice {
                        "❯"
                    } else {
                        " "
                    },
                    label
                ));
            }
        } else {
            let matched = self.matched_commands(state, prompt);
            if !matched.is_empty() {
                let active_idx = self.command_index.min(matched.len() - 1);
                content.push_str("\n命令（↑/↓ 选择 · Tab 补全 · Enter 发送 · Esc 关闭）\n");
                for (index, (name, desc)) in matched.iter().enumerate() {
                    content.push_str(&format!(
                        "{} /{}  {}\n",
                        if index == active_idx { "❯" } else { " " },
                        name,
                        desc
                    ));
                }
            }
        }

        let header = self.status_header(state, prompt);
        let notice = if let Some((_, p)) = prompt {
            if p.kind == "editor" {
                "Enter 换行；Ctrl-S 提交；Esc 取消；Ctrl-C 中断；Ctrl-D 退出"
            } else {
                "↑/↓ 选择；Enter 提交；Esc 取消；Ctrl-C 中断；Ctrl-D 退出"
            }
        } else if in_conflict {
            if !self.hint.is_empty() {
                &self.hint
            } else if self.confirm_overwrite {
                "再次按 Enter 确认覆盖本地文件；Esc 取消确认"
            } else {
                "↑/↓ 选择处理方式；Enter 确认；PgUp/PgDn 滚动；Ctrl-C 中断；Ctrl-D 退出"
            }
        } else if self.observing || self.events {
            &self.hint
        } else if !self.hint.is_empty() {
            &self.hint
        } else {
            &state.notice
        };

        let show_cursor = !in_conflict
            && !matches!(
                prompt.map(|(_, p)| p.kind.as_str()),
                Some("confirm" | "select")
            );
        let masked;
        let active_buf = match prompt.map(|(_, p)| p.kind.as_str()) {
            Some("secret") => {
                masked = LineBuffer {
                    text: "*".repeat(self.answer.text.chars().count()),
                    cursor: self.answer.text[..self.answer.cursor].chars().count(),
                    ..Default::default()
                };
                &masked
            }
            Some(_) => &self.answer,
            None => &self.input,
        };

        let page_step = draw(
            &header,
            &content,
            active_buf,
            show_cursor,
            notice,
            self.scroll,
            &mut self.previous,
        )?;
        self.page_step = page_step.max(1);
        Ok(())
    }

    fn handle_escape_sequence(
        &mut self,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) {
        let in_conflict = self.conflict_mode(state, prompt);
        let matched_len = self.matched_commands(state, prompt).len();
        let active_buf = if prompt.is_some() {
            &mut self.answer
        } else {
            &mut self.input
        };
        let editing_text = !in_conflict
            && !matches!(
                prompt.map(|(_, p)| p.kind.as_str()),
                Some("confirm" | "select")
            );
        match self.escape.as_slice() {
            b"\x1b[A" => {
                if prompt.is_some() {
                    self.choice = self.choice.saturating_sub(1);
                } else if in_conflict {
                    self.conflict_choice = self.conflict_choice.saturating_sub(1);
                    self.confirm_overwrite = false;
                } else if matched_len > 0 {
                    let cur = self.command_index.min(matched_len - 1);
                    self.command_index = (cur + matched_len - 1) % matched_len;
                } else {
                    self.scroll = self.scroll.saturating_add(3);
                }
            }
            b"\x1b[B" => {
                if let Some((_, p)) = prompt {
                    self.choice = (self.choice + 1).min(if p.kind == "confirm" {
                        1
                    } else {
                        p.options.len().saturating_sub(1)
                    });
                } else if in_conflict {
                    self.conflict_choice = (self.conflict_choice + 1).min(2);
                    self.confirm_overwrite = false;
                } else if matched_len > 0 {
                    let cur = self.command_index.min(matched_len - 1);
                    self.command_index = (cur + 1) % matched_len;
                } else {
                    self.scroll = self.scroll.saturating_sub(3);
                }
            }
            b"\x1b[C" if editing_text => active_buf.move_right(),
            b"\x1b[D" if editing_text => active_buf.move_left(),
            b"\x1b[H" | b"\x1b[1~" if editing_text => active_buf.move_home(),
            b"\x1b[F" | b"\x1b[4~" if editing_text => active_buf.move_end(),
            b"\x1b[3~" if editing_text => active_buf.delete(),
            b"\x1b[5~" if prompt.is_none() => {
                self.scroll = self.scroll.saturating_add(self.page_step.max(5));
            }
            b"\x1b[6~" if prompt.is_none() => {
                self.scroll = self.scroll.saturating_sub(self.page_step.max(5));
            }
            _ => {}
        }
        self.escape.clear();
    }

    fn handle_byte(
        &mut self,
        byte: u8,
        connection: &Connection,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) {
        if !self.escape.is_empty() {
            self.escape.push(byte);
            let done = match self.escape.as_slice() {
                b"\x1b[A" | b"\x1b[B" | b"\x1b[C" | b"\x1b[D" | b"\x1b[H" | b"\x1b[F"
                | b"\x1b[1~" | b"\x1b[3~" | b"\x1b[4~" | b"\x1b[5~" | b"\x1b[6~" => true,
                seq if seq.len() == 2 && seq[1] != b'[' => true,
                seq if seq.len() >= 4 => true,
                seq if seq.len() == 3 && !seq[2].is_ascii_digit() => true,
                _ => false,
            };
            if done {
                self.handle_escape_sequence(state, prompt);
            }
            return;
        }

        if let Some((id, p)) = prompt {
            let editing_text = matches!(p.kind.as_str(), "input" | "editor" | "secret");
            match byte {
                4 => {
                    let _ = connection.request(Request::Shutdown);
                }
                3 => {
                    let _ = connection.request(Request::Interrupt);
                }
                27 => self.escape.push(27),
                1 if editing_text => self.answer.move_home(),
                5 if editing_text => self.answer.move_end(),
                21 if editing_text => self.answer.clear_before_cursor(),
                127 | 8 if editing_text => self.answer.backspace(),
                b'\r' | b'\n' if p.kind == "editor" => self.answer.insert_char('\n'),
                b'\r' | b'\n' | 19 => {
                    let value = match p.kind.as_str() {
                        "confirm" => serde_json::json!(self.choice == 0),
                        "select" => p
                            .options
                            .get(self.choice)
                            .map(|s| serde_json::json!(s))
                            .unwrap_or(serde_json::Value::Null),
                        _ => serde_json::json!(self.answer.as_str()),
                    };
                    if let Err(error) = connection.request(Request::UiPromptAnswer {
                        prompt_id: id.clone(),
                        answer: value,
                        cancelled: false,
                    }) {
                        self.prompt_error = error;
                    }
                }
                byte if byte >= 32 && editing_text => self.answer.push_byte(byte),
                _ => {}
            }
            return;
        }

        if self.conflict_mode(state, prompt) {
            self.hint.clear();
            match byte {
                4 => {
                    let _ = connection.request(Request::Shutdown);
                }
                3 => {
                    self.confirm_overwrite = false;
                    let _ = connection.request(Request::Interrupt);
                }
                27 => self.escape.push(27),
                b'\r' | b'\n' => {
                    let can_overwrite_all = state
                        .materialization_conflicts
                        .iter()
                        .all(|c| c.overwritable);
                    match self.conflict_choice {
                        0 => {
                            let _ = connection.request(Request::ResolveMaterialization {
                                resolution: MaterializationResolution::Skip,
                            });
                        }
                        1 => {
                            let _ = connection.request(Request::ResolveMaterialization {
                                resolution: MaterializationResolution::Discard,
                            });
                        }
                        2 => {
                            if !can_overwrite_all {
                                self.hint = "存在不可覆盖的文件，无法执行覆盖".into();
                            } else if !self.confirm_overwrite {
                                self.confirm_overwrite = true;
                            } else {
                                self.confirm_overwrite = false;
                                let _ = connection.request(Request::ResolveMaterialization {
                                    resolution: MaterializationResolution::Overwrite,
                                });
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            return;
        }

        if !self.observing && !self.events {
            self.hint.clear();
        }
        match byte {
            4 => {
                let _ = connection.request(Request::Shutdown);
            }
            3 => {
                if !self.input.is_empty() {
                    self.input.clear();
                    if !self.observing && !self.events {
                        self.hint = "已清空当前输入".into();
                    }
                } else if state.running {
                    let _ = connection.request(Request::Interrupt);
                } else if !self.observing && !self.events {
                    self.hint = "当前空闲 · 按 Ctrl-D 退出".into();
                }
            }
            27 => self.escape.push(27),
            1 => self.input.move_home(),
            5 => self.input.move_end(),
            21 => self.input.clear_before_cursor(),
            b'\t' if self.selected.is_some() => {
                self.facts = !self.facts;
                self.scroll = 0;
            }
            b'\t' if !self.observing && !self.events && self.input.as_str().starts_with('/') => {
                let matched = self.matched_commands(state, prompt);
                if let Some(&(name, _)) = matched
                    .get(self.command_index.min(matched.len().saturating_sub(1)))
                {
                    self.dismissed_command_prompt = None;
                    self.command_index = 0;
                    self.input.set(&format!("/{name} "));
                }
            }
            127 | 8 => {
                self.dismissed_command_prompt = None;
                self.command_index = 0;
                self.input.backspace();
            }
            b'\r' | b'\n' => {
                let matched = self.matched_commands(state, prompt);
                let line = if let Some(&(name, _)) = matched
                    .get(self.command_index.min(matched.len().saturating_sub(1)))
                {
                    format!("/{name}")
                } else {
                    self.input.as_str().to_string()
                };
                self.dismissed_command_prompt = None;
                self.command_index = 0;
                self.input.clear();
                self.scroll = 0;
                if line == "/ascout" {
                    self.observing = true;
                    self.events = false;
                    self.selected = None;
                    self.hint = "输入编号查看分支；↑/↓ PgUp/PgDn 滚动；Esc 返回".into();
                } else if line == "/events" {
                    self.events = true;
                    self.observing = false;
                    self.hint = "事件流（只读）；↑/↓ PgUp/PgDn 滚动；Esc 返回".into();
                } else if self.observing {
                    match view::select_branch(&state.tree, &line) {
                        Ok(id) => {
                            self.selected = Some(id);
                            self.facts = false;
                            self.hint = "只读观察；Tab 切换运行事实/对话；Esc 返回".into();
                        }
                        Err(error) => self.hint = error,
                    }
                } else if !self.events && !line.trim().is_empty() {
                    let resolution = match line.trim() {
                        "/overwrite" => Some(MaterializationResolution::Overwrite),
                        "/skip" => Some(MaterializationResolution::Skip),
                        "/discard" => Some(MaterializationResolution::Discard),
                        _ => None,
                    };
                    let request = resolution.map_or(Request::Prompt { prompt: line }, |resolution| {
                        Request::ResolveMaterialization { resolution }
                    });
                    let _ = connection.request(request);
                }
            }
            byte if byte >= 32 => {
                self.dismissed_command_prompt = None;
                self.command_index = 0;
                self.input.push_byte(byte);
            }
            _ => {}
        }
    }

    fn handle_escape_timeout(
        &mut self,
        connection: &Connection,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) {
        if self.escape == b"\x1b" {
            if let Some((id, _)) = prompt {
                if let Err(error) = connection.request(Request::UiPromptAnswer {
                    prompt_id: id.clone(),
                    answer: serde_json::Value::Null,
                    cancelled: true,
                }) {
                    self.prompt_error = error;
                }
            } else if self.confirm_overwrite {
                self.confirm_overwrite = false;
            } else if !self.matched_commands(state, prompt).is_empty() {
                self.dismissed_command_prompt = Some(self.input.as_str().to_string());
                self.command_index = 0;
            } else if self.observing || self.events {
                if self.selected.is_some() {
                    self.selected = None;
                    self.facts = false;
                    self.scroll = 0;
                    self.hint = "输入编号查看分支；↑/↓ PgUp/PgDn 滚动；Esc 返回".into();
                } else {
                    self.observing = false;
                    self.events = false;
                    self.facts = false;
                    self.input.clear();
                    self.scroll = 0;
                    self.hint.clear();
                }
            }
        }
        self.escape.clear();
    }
}

fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    // Combining marks & zero-width characters
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    ) {
        return 0;
    }
    // East Asian Wide / Fullwidth (CJK, Kana, Hangul, fullwidth punctuation, common emojis)
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

fn wrap_display_lines(text: &str, max_width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for raw_line in text.lines() {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut width = 0;
        for ch in raw_line.chars() {
            let w = char_display_width(ch);
            if width + w > max_width && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                width = 0;
            }
            current.push(ch);
            width += w;
        }
        lines.push(current);
    }
    lines
}

fn truncate_display_width(text: &str, max_width: usize) -> String {
    let mut out = String::new();
    let mut width = 0;
    for ch in text.chars() {
        let w = char_display_width(ch);
        if width + w > max_width {
            break;
        }
        out.push(ch);
        width += w;
    }
    out
}

/// Returns the visible slice of `buf` fitting in `max_width` columns and the 0-based cursor column inside it.
fn visible_input_window(buf: &LineBuffer, max_width: usize) -> (String, usize) {
    let mut pieces: Vec<(String, usize)> = Vec::new();
    let mut cursor_piece_idx = 0;
    let mut byte_pos = 0;
    for ch in buf.text.chars() {
        if byte_pos == buf.cursor {
            cursor_piece_idx = pieces.len();
        }
        if ch == '\n' {
            pieces.push((" ↵ ".into(), 3));
        } else if !ch.is_control() {
            pieces.push((ch.to_string(), char_display_width(ch)));
        }
        byte_pos += ch.len_utf8();
    }
    if byte_pos == buf.cursor {
        cursor_piece_idx = pieces.len();
    }

    // Determine window start so cursor stays within [0, max_width].
    let mut start = 0;
    let mut cursor_col: usize = pieces[..cursor_piece_idx].iter().map(|(_, w)| *w).sum();
    while cursor_col > max_width && start < cursor_piece_idx {
        cursor_col = cursor_col.saturating_sub(pieces[start].1);
        start += 1;
    }

    let mut out = String::new();
    let mut width = 0;
    for (s, w) in &pieces[start..] {
        if width + *w > max_width {
            break;
        }
        out.push_str(s);
        width += *w;
    }
    (out, cursor_col.min(max_width))
}

fn message_text(entry: &serde_json::Value) -> String {
    let mut text = format!("\n{}\n", entry["role"].as_str().unwrap_or("message"));
    if let Some(value) = entry["content"].as_str() {
        text.push_str(value);
    } else if let Some(parts) = entry["content"].as_array() {
        for part in parts {
            match part["type"].as_str() {
                Some("text") => text.push_str(part["text"].as_str().unwrap_or("")),
                Some("thinking") => text.push_str(part["thinking"].as_str().unwrap_or("")),
                Some("toolCall") => text.push_str(&format!(
                    "\n工具 {}\n{}\n",
                    part["name"].as_str().unwrap_or(""),
                    view::structured(&part["arguments"])
                )),
                _ => text.push_str("[暂未展示的内容]"),
            }
        }
    }
    if let Some(error) = entry["errorMessage"].as_str() {
        text.push_str(error);
    }
    text.push('\n');
    text
}

fn format_duration_short(ms: f64) -> String {
    let abs = ms.abs();
    if abs < 1000.0 {
        format!("{}ms", abs.round() as i64)
    } else if abs < 60_000.0 {
        let s = abs / 1000.0;
        if s < 10.0 {
            format!("{s:.1}s")
        } else {
            format!("{s:.0}s")
        }
    } else {
        let total = (abs / 1000.0).round() as i64;
        format!("{}m{}s", total / 60, total % 60)
    }
}

fn format_saved_time(measured: Option<f64>, estimated: Option<f64>) -> Option<String> {
    if let Some(m) = measured {
        if m > 0.0 {
            return Some(format!("省时 {}", format_duration_short(m)));
        }
        if m < 0.0 {
            return None;
        }
    }
    if let Some(e) = estimated
        && e > 0.0
    {
        return Some(format!("省时 ~{}", format_duration_short(e)));
    }
    None
}

fn draw(
    header: &str,
    content: &str,
    input: &LineBuffer,
    show_cursor: bool,
    notice: &str,
    scroll: usize,
    previous: &mut String,
) -> io::Result<usize> {
    let mut size = std::mem::MaybeUninit::<libc::winsize>::zeroed();
    unsafe {
        libc::ioctl(1, libc::TIOCGWINSZ, size.as_mut_ptr());
    }
    let size = unsafe { size.assume_init() };
    let rows = usize::from(size.ws_row).max(8);
    let width = usize::from(size.ws_col).max(20) - 1;
    let height = rows - 4;
    let clean = |s: &str| {
        s.chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .collect::<String>()
    };
    let lines = wrap_display_lines(&clean(content), width);
    let end = lines
        .len()
        .saturating_sub(scroll.min(lines.len().saturating_sub(height)));
    let mut frame = String::from("\x1b[?25l\x1b[H\x1b[2J");
    frame.push_str(&truncate_display_width(&clean(header).replace('\n', " "), width));
    frame.push_str("\r\n");
    for index in 0..height {
        if let Some(line) = lines
            .get(end.saturating_sub(height) + index)
            .filter(|_| end.saturating_sub(height) + index < end)
        {
            frame.push_str(line)
        }
        frame.push_str("\r\n");
    }
    frame.push_str(&truncate_display_width(
        &clean(notice).replace('\n', " "),
        width,
    ));
    frame.push_str("\r\n❯ ");
    let input_width = width.saturating_sub(2);
    let (visible_input, cursor_col) = visible_input_window(input, input_width);
    frame.push_str(&visible_input);
    if show_cursor {
        // Row is 1-based: 1 (header) + height + 1 (notice) + 1 (input) = height + 3
        let input_row = height + 3;
        let col = 3 + cursor_col;
        frame.push_str(&format!("\x1b[{input_row};{col}H\x1b[?25h"));
    }
    if frame != *previous {
        io::stdout().write_all(frame.as_bytes())?;
        io::stdout().flush()?;
        *previous = frame;
    }
    Ok(height.saturating_sub(2))
}
