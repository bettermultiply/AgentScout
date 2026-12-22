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
use std::time::{Duration, Instant};

// ANSI SGR styles chosen to stay readable on both dark and light terminals.
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const ITALIC: &str = "\x1b[3m";
const CYAN: &str = "\x1b[36m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const MAGENTA: &str = "\x1b[35m";
const BLUE: &str = "\x1b[34m";
const GRAY: &str = "\x1b[90m";
const BG_SELECT: &str = "\x1b[48;5;236m";

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_HISTORY: usize = 200;
const MAX_INPUT_ROWS: usize = 6;
const ESCAPE_TIMEOUT: Duration = Duration::from_millis(35);
const IDLE_TICK: Duration = Duration::from_millis(80);
const CTRL_C_QUIT_WINDOW: Duration = Duration::from_millis(1500);

const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    ("ascout", "查看投机树与分支详情（只读）"),
    ("events", "查看控制面事件流（只读）"),
    ("help", "查看快捷键与命令帮助"),
    ("quit", "请求收尾并退出 AScout"),
];

struct Terminal(libc::termios);

impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.0);
        }
        // Disable bracketed paste, reset styling, restore cursor, leave alt screen.
        print!("\x1b[?2004l\x1b[0m\x1b[?25h\x1b[?1049l");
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
    // Enter alt screen, hide cursor, enable bracketed paste.
    print!("\x1b[?1049h\x1b[?25l\x1b[?2004h");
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
    let mut last_tick = Instant::now();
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
        tui.sync_tree_cursor(&state);
        if last_tick.elapsed() >= IDLE_TICK {
            tui.spinner_tick = tui.spinner_tick.wrapping_add(1);
            last_tick = Instant::now();
        }
        tui.render_content(interface, &state, prompt)?;

        let timeout = if tui.parser.has_pending_escape() {
            ESCAPE_TIMEOUT
        } else {
            IDLE_TICK
        };

        match rx.recv_timeout(timeout) {
            Ok(Ok(first_byte)) => {
                tui.handle_byte(first_byte, connection, &state, prompt);
                // Drain immediately available bytes in one batch so CJK input and
                // bracketed pastes don't trigger redundant full-frame redraws.
                for _ in 0..4096 {
                    match rx.try_recv() {
                        Ok(Ok(byte)) => tui.handle_byte(byte, connection, &state, prompt),
                        Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                            let _ = connection.request(Request::Shutdown);
                            return Ok(());
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                    }
                }
            }
            Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = connection.request(Request::Shutdown);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tui.handle_escape_timeout(connection, &state, prompt);
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KeyEvent {
    Char(u8),
    PasteText(String),
    Enter,
    Newline,
    Tab,
    Backspace,
    Delete,
    DeletePrevWord,
    DeleteNextWord,
    Up,
    Down,
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    PageUp,
    PageDown,
    ScrollUp,
    ScrollDown,
    Esc,
    Ctrl(char),
}

#[derive(Default)]
struct InputParser {
    escape: Vec<u8>,
    in_paste: bool,
    paste_buf: Vec<u8>,
}

impl InputParser {
    fn has_pending_escape(&self) -> bool {
        !self.in_paste && self.escape == b"\x1b"
    }

    fn reset(&mut self) {
        self.escape.clear();
        self.in_paste = false;
        self.paste_buf.clear();
    }

    fn feed(&mut self, byte: u8) -> Option<KeyEvent> {
        if self.in_paste {
            self.paste_buf.push(byte);
            if self.paste_buf.ends_with(b"\x1b[201~") {
                let end = self.paste_buf.len() - 6;
                let raw = String::from_utf8_lossy(&self.paste_buf[..end]).into_owned();
                let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
                self.paste_buf.clear();
                self.in_paste = false;
                return Some(KeyEvent::PasteText(normalized));
            }
            return None;
        }

        if !self.escape.is_empty() {
            self.escape.push(byte);
            return self.try_finish_escape();
        }

        match byte {
            27 => {
                self.escape.push(27);
                None
            }
            b'\r' => Some(KeyEvent::Enter),
            b'\n' => Some(KeyEvent::Newline), // Ctrl-J
            b'\t' => Some(KeyEvent::Tab),
            127 | 8 => Some(KeyEvent::Backspace),
            1 => Some(KeyEvent::Ctrl('a')),
            2 => Some(KeyEvent::Ctrl('b')),
            3 => Some(KeyEvent::Ctrl('c')),
            4 => Some(KeyEvent::Ctrl('d')),
            5 => Some(KeyEvent::Ctrl('e')),
            6 => Some(KeyEvent::Ctrl('f')),
            11 => Some(KeyEvent::Ctrl('k')),
            12 => Some(KeyEvent::Ctrl('l')),
            14 => Some(KeyEvent::Ctrl('n')),
            16 => Some(KeyEvent::Ctrl('p')),
            19 => Some(KeyEvent::Ctrl('s')),
            21 => Some(KeyEvent::Ctrl('u')),
            23 => Some(KeyEvent::DeletePrevWord), // Ctrl-W
            b if b >= 32 => Some(KeyEvent::Char(b)),
            _ => None,
        }
    }

    fn flush_timeout(&mut self) -> Option<KeyEvent> {
        if self.escape == b"\x1b" {
            self.escape.clear();
            return Some(KeyEvent::Esc);
        }
        self.escape.clear();
        None
    }

    fn try_finish_escape(&mut self) -> Option<KeyEvent> {
        let seq = self.escape.as_slice();
        if seq.len() < 2 {
            return None;
        }
        match seq[1] {
            b'[' => {
                // CSI sequence: ESC [ <param bytes 0x30..=0x3F>* <intermediate 0x20..=0x2F>* <final 0x40..=0x7E>
                if seq.len() == 2 {
                    return None;
                }
                let last = *seq.last().unwrap();
                if !(0x40..=0x7E).contains(&last) {
                    // Guard against malformed runaway sequences.
                    if seq.len() > 32 {
                        self.escape.clear();
                    }
                    return None;
                }
                let finished = std::mem::take(&mut self.escape);
                if finished == b"\x1b[200~" {
                    self.in_paste = true;
                    self.paste_buf.clear();
                    return None;
                }
                parse_csi(&finished)
            }
            b'O' => {
                // SS3 sequence: ESC O <final>
                if seq.len() < 3 {
                    return None;
                }
                let code = seq[2];
                self.escape.clear();
                match code {
                    b'A' => Some(KeyEvent::Up),
                    b'B' => Some(KeyEvent::Down),
                    b'C' => Some(KeyEvent::Right),
                    b'D' => Some(KeyEvent::Left),
                    b'H' => Some(KeyEvent::Home),
                    b'F' => Some(KeyEvent::End),
                    _ => None,
                }
            }
            other => {
                self.escape.clear();
                match other {
                    b'\r' | b'\n' => Some(KeyEvent::Newline), // Alt+Enter
                    127 | 8 => Some(KeyEvent::DeletePrevWord), // Alt+Backspace
                    b'b' | b'B' => Some(KeyEvent::WordLeft),   // Alt+B
                    b'f' | b'F' => Some(KeyEvent::WordRight),  // Alt+F
                    b'd' | b'D' => Some(KeyEvent::DeleteNextWord), // Alt+D
                    27 => Some(KeyEvent::Esc),
                    _ => None,
                }
            }
        }
    }
}

fn parse_csi(seq: &[u8]) -> Option<KeyEvent> {
    match seq {
        b"\x1b[A" => Some(KeyEvent::Up),
        b"\x1b[B" => Some(KeyEvent::Down),
        b"\x1b[C" => Some(KeyEvent::Right),
        b"\x1b[D" => Some(KeyEvent::Left),
        b"\x1b[H" | b"\x1b[1~" | b"\x1b[7~" => Some(KeyEvent::Home),
        b"\x1b[F" | b"\x1b[4~" | b"\x1b[8~" => Some(KeyEvent::End),
        b"\x1b[3~" => Some(KeyEvent::Delete),
        b"\x1b[5~" => Some(KeyEvent::PageUp),
        b"\x1b[6~" => Some(KeyEvent::PageDown),
        // Shift/Alt + Up/Down -> scroll viewport
        b"\x1b[1;2A" | b"\x1b[1;3A" => Some(KeyEvent::ScrollUp),
        b"\x1b[1;2B" | b"\x1b[1;3B" => Some(KeyEvent::ScrollDown),
        // Ctrl/Alt + Left/Right -> word movement
        b"\x1b[1;5D" | b"\x1b[1;3D" => Some(KeyEvent::WordLeft),
        b"\x1b[1;5C" | b"\x1b[1;3C" => Some(KeyEvent::WordRight),
        // Kitty keyboard protocol / xterm modifyOtherKeys Shift+Enter & Alt+Enter
        b"\x1b[13;2u" | b"\x1b[13;3u" | b"\x1b[27;2;13~" | b"\x1b[27;3;13~" => {
            Some(KeyEvent::Newline)
        }
        _ => None,
    }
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
        self.pending_utf8.clear();
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    fn insert_str(&mut self, s: &str) {
        self.pending_utf8.clear();
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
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

    fn delete_prev_word(&mut self) {
        self.pending_utf8.clear();
        let target = prev_word_boundary(&self.text, self.cursor);
        if target < self.cursor {
            self.text.drain(target..self.cursor);
            self.cursor = target;
        }
    }

    fn delete_next_word(&mut self) {
        self.pending_utf8.clear();
        let target = next_word_boundary(&self.text, self.cursor);
        if target > self.cursor {
            self.text.drain(self.cursor..target);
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

    fn move_word_left(&mut self) {
        self.pending_utf8.clear();
        self.cursor = prev_word_boundary(&self.text, self.cursor);
    }

    fn move_word_right(&mut self) {
        self.pending_utf8.clear();
        self.cursor = next_word_boundary(&self.text, self.cursor);
    }

    fn move_home(&mut self) {
        self.pending_utf8.clear();
        if let Some(nl) = self.text[..self.cursor].rfind('\n') {
            self.cursor = nl + 1;
        } else {
            self.cursor = 0;
        }
    }

    fn move_end(&mut self) {
        self.pending_utf8.clear();
        if let Some(rel) = self.text[self.cursor..].find('\n') {
            self.cursor += rel;
        } else {
            self.cursor = self.text.len();
        }
    }

    /// Moves cursor up one logical line; returns `false` if already on the first line.
    fn move_line_up(&mut self) -> bool {
        self.pending_utf8.clear();
        let Some(cur_line_start) = self.text[..self.cursor].rfind('\n').map(|i| i + 1) else {
            return false;
        };
        let col_chars = self.text[cur_line_start..self.cursor].chars().count();
        let prev_line_end = cur_line_start - 1;
        let prev_line_start = self.text[..prev_line_end]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        self.cursor = byte_offset_for_char_col(&self.text, prev_line_start, prev_line_end, col_chars);
        true
    }

    /// Moves cursor down one logical line; returns `false` if already on the last line.
    fn move_line_down(&mut self) -> bool {
        self.pending_utf8.clear();
        let Some(rel_nl) = self.text[self.cursor..].find('\n') else {
            return false;
        };
        let cur_line_start = self.text[..self.cursor]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        let col_chars = self.text[cur_line_start..self.cursor].chars().count();
        let next_line_start = self.cursor + rel_nl + 1;
        let next_line_end = self.text[next_line_start..]
            .find('\n')
            .map(|rel| next_line_start + rel)
            .unwrap_or(self.text.len());
        self.cursor = byte_offset_for_char_col(&self.text, next_line_start, next_line_end, col_chars);
        true
    }

    fn clear_before_cursor(&mut self) {
        self.pending_utf8.clear();
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        let start = if self.cursor == line_start && line_start > 0 {
            line_start - 1
        } else {
            line_start
        };
        if start < self.cursor {
            self.text.drain(start..self.cursor);
            self.cursor = start;
        }
    }

    fn clear_to_end(&mut self) {
        self.pending_utf8.clear();
        let line_end = self.text[self.cursor..]
            .find('\n')
            .map(|rel| self.cursor + rel)
            .unwrap_or(self.text.len());
        if line_end > self.cursor {
            self.text.drain(self.cursor..line_end);
        } else if self.cursor < self.text.len() {
            // At end of line: join with next line by removing '\n'.
            self.text.remove(self.cursor);
        }
    }

    /// Soft-wraps the buffer into visual rows of at most `max_width` columns,
    /// returning `(rows, cursor_row, cursor_col)`.
    fn layout_lines(&self, max_width: usize) -> (Vec<String>, usize, usize) {
        let max_width = max_width.max(4);
        let mut rows: Vec<String> = Vec::new();
        let mut cur_row = String::new();
        let mut cur_w = 0usize;
        let mut cursor_row = 0usize;
        let mut cursor_col = 0usize;
        let mut cursor_placed = false;

        for (byte_idx, ch) in self.text.char_indices() {
            if ch == '\n' {
                if byte_idx == self.cursor {
                    cursor_row = rows.len();
                    cursor_col = cur_w;
                    cursor_placed = true;
                }
                rows.push(std::mem::take(&mut cur_row));
                cur_w = 0;
                continue;
            }
            if ch.is_control() {
                if byte_idx == self.cursor {
                    cursor_row = rows.len();
                    cursor_col = cur_w;
                    cursor_placed = true;
                }
                continue;
            }
            let w = char_display_width(ch);
            if cur_w + w > max_width && !cur_row.is_empty() {
                rows.push(std::mem::take(&mut cur_row));
                cur_w = 0;
            }
            if byte_idx == self.cursor {
                cursor_row = rows.len();
                cursor_col = cur_w;
                cursor_placed = true;
            }
            cur_row.push(ch);
            cur_w += w;
        }

        if !cursor_placed {
            cursor_row = rows.len();
            cursor_col = cur_w;
        }
        rows.push(cur_row);
        (rows, cursor_row, cursor_col.min(max_width))
    }
}

fn byte_offset_for_char_col(text: &str, start: usize, end: usize, target_col: usize) -> usize {
    let mut offset = start;
    for (idx, ch) in text[start..end].chars().enumerate() {
        if idx == target_col {
            return offset;
        }
        offset += ch.len_utf8();
    }
    end
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn prev_word_boundary(text: &str, cursor: usize) -> usize {
    let mut idx = cursor;
    let slice = &text[..cursor];
    let mut chars = slice.char_indices().rev().peekable();
    while let Some(&(i, ch)) = chars.peek() {
        if ch.is_whitespace() {
            idx = i;
            chars.next();
        } else {
            break;
        }
    }
    let word_kind = chars.peek().map(|&(_, ch)| is_word_char(ch));
    while let Some(&(i, ch)) = chars.peek() {
        if ch.is_whitespace() || Some(is_word_char(ch)) != word_kind {
            break;
        }
        idx = i;
        chars.next();
    }
    idx
}

fn next_word_boundary(text: &str, cursor: usize) -> usize {
    let slice = &text[cursor..];
    let mut chars = slice.char_indices().peekable();
    let mut rel = 0;
    while let Some(&(i, ch)) = chars.peek() {
        if ch.is_whitespace() {
            rel = i + ch.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    let word_kind = chars.peek().map(|&(_, ch)| is_word_char(ch));
    while let Some(&(i, ch)) = chars.peek() {
        if ch.is_whitespace() || Some(is_word_char(ch)) != word_kind {
            break;
        }
        rel = i + ch.len_utf8();
        chars.next();
    }
    cursor + rel
}

#[derive(Default)]
struct TuiState {
    input: LineBuffer,
    parser: InputParser,
    observing: bool,
    events: bool,
    help: bool,
    facts: bool,
    selected: Option<String>,
    tree_cursor: usize,
    scroll: usize,
    max_scroll: usize,
    page_step: usize,
    previous: String,
    hint: String,
    hint_is_error: bool,
    prompt_id: Option<String>,
    prompt_error: String,
    answer: LineBuffer,
    choice: usize,
    conflict_choice: usize,
    confirm_overwrite: bool,
    conflict_signature: String,
    command_index: usize,
    dismissed_command_prompt: Option<String>,
    history: Vec<String>,
    history_index: Option<usize>,
    history_draft: String,
    last_ctrl_c: Option<Instant>,
    spinner_tick: usize,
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
            self.parser.reset();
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

    fn sync_tree_cursor(&mut self, state: &AScoutRunView) {
        let count = state.tree.branches.len();
        if count == 0 {
            self.tree_cursor = 0;
        } else if self.tree_cursor >= count {
            self.tree_cursor = count - 1;
        }
    }

    fn conflict_mode(&self, state: &AScoutRunView, prompt: Option<(&String, &UiPrompt)>) -> bool {
        prompt.is_none()
            && !self.observing
            && !self.events
            && !self.help
            && !state.materialization_conflicts.is_empty()
    }

    fn in_overlay_view(&self) -> bool {
        self.observing || self.events || self.help
    }

    fn matched_commands<'a>(
        &self,
        state: &'a AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) -> Vec<(&'a str, &'a str)> {
        if prompt.is_some()
            || self.in_overlay_view()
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
        let mut results: Vec<(&'a str, &'a str)> = Vec::new();
        for &(name, desc) in BUILTIN_COMMANDS {
            let full = format!("/{name}");
            if full.starts_with(prefix) {
                results.push((name, desc));
            }
        }
        for cmd in &state.commands {
            let Some(name) = cmd["name"].as_str() else {
                continue;
            };
            if results.iter().any(|(existing, _)| *existing == name) {
                continue;
            }
            let full = format!("/{name}");
            if full.starts_with(prefix) {
                results.push((name, cmd["description"].as_str().unwrap_or("")));
            }
        }
        results
    }

    fn push_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(entry) {
            self.history.push(entry.to_string());
            if self.history.len() > MAX_HISTORY {
                self.history.remove(0);
            }
        }
        self.history_index = None;
        self.history_draft.clear();
    }

    fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        match self.history_index {
            None => {
                self.history_draft = self.input.as_str().to_string();
                let idx = self.history.len() - 1;
                self.history_index = Some(idx);
                let text = self.history[idx].clone();
                self.input.set(&text);
                true
            }
            Some(0) => true,
            Some(idx) => {
                let next = idx - 1;
                self.history_index = Some(next);
                let text = self.history[next].clone();
                self.input.set(&text);
                true
            }
        }
    }

    fn history_next(&mut self) -> bool {
        let Some(idx) = self.history_index else {
            return false;
        };
        if idx + 1 < self.history.len() {
            let next = idx + 1;
            self.history_index = Some(next);
            let text = self.history[next].clone();
            self.input.set(&text);
        } else {
            self.history_index = None;
            let draft = std::mem::take(&mut self.history_draft);
            self.input.set(&draft);
        }
        true
    }

    fn set_hint(&mut self, text: impl Into<String>, is_error: bool) {
        self.hint = text.into();
        self.hint_is_error = is_error;
    }

    fn clear_hint(&mut self) {
        self.hint.clear();
        self.hint_is_error = false;
    }

    fn status_header(&self, state: &AScoutRunView, prompt: Option<(&String, &UiPrompt)>) -> String {
        let brand = format!("{BOLD}{CYAN}◆ AScout{RESET}");
        if prompt.is_some() {
            return format!(
                "{brand}  {YELLOW}● 等待确认{RESET}  {GRAY}· ↑/↓ 选择 · Enter 提交 · Esc 取消{RESET}"
            );
        }
        if self.help {
            return format!("{brand}  {CYAN}● 快捷键与命令帮助{RESET}  {GRAY}· Esc / q 返回{RESET}");
        }
        if self.events {
            return format!(
                "{brand}  {CYAN}● 事件流（只读）{RESET}  {GRAY}· ↑/↓ j/k 滚动 · g/G 首尾 · Esc 返回{RESET}"
            );
        }
        if self.observing {
            if self.selected.is_some() {
                let tabs = if self.facts {
                    format!("{GRAY}对话{RESET}  {BOLD}{CYAN}[ 事件 ]{RESET}")
                } else {
                    format!("{BOLD}{CYAN}[ 对话 ]{RESET}  {GRAY}事件{RESET}")
                };
                return format!(
                    "{brand}  {CYAN}● 分支观察{RESET}  {tabs}  {GRAY}· Tab 切换 · Esc 返回树{RESET}"
                );
            }
            return format!(
                "{brand}  {CYAN}● 投机树（只读）{RESET}  {GRAY}· ↑/↓ 选择 · Enter 查看 · Esc 返回{RESET}"
            );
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

        let spinner = SPINNER_FRAMES[self.spinner_tick % SPINNER_FRAMES.len()];
        let run_badge = if !state.materialization_conflicts.is_empty() {
            format!(
                "{BOLD}{RED}⚠ 写回冲突({}){RESET}",
                state.materialization_conflicts.len()
            )
        } else if state.running {
            format!("{YELLOW}{spinner} 运行中{RESET}")
        } else if state.ready {
            format!("{GREEN}● 就绪{RESET}")
        } else {
            format!("{GRAY}{spinner} 启动中{RESET}")
        };

        let spec_part = if active_candidates > 0 {
            format!("  {MAGENTA}⚡ 投机中({active_candidates}){RESET}")
        } else if let Some(saved) =
            format_saved_time(state.saved_time_measured_ms, state.saved_time_estimated_ms)
        {
            format!("  {GREEN}⚡ {saved}{RESET}")
        } else {
            String::new()
        };

        let scroll_part = if self.scroll > 0 {
            format!("  {YELLOW}↑ 已滚动({}) · Esc 回底{RESET}", self.scroll)
        } else {
            String::new()
        };

        format!(
            "{brand}  {run_badge}{spec_part}{scroll_part}  {GRAY}· /ascout 树 · /events 事件 · /help 帮助{RESET}"
        )
    }

    fn build_viewport_content(
        &self,
        interface: &Interface,
        state: &AScoutRunView,
    ) -> String {
        if self.help {
            return render_help_view();
        }
        if self.events {
            if state.events.is_empty() {
                return format!("\n  {GRAY}暂无事件记录。{RESET}\n");
            }
            let mut out = String::new();
            for event in &state.events {
                out.push_str(&format_event_line(event));
                out.push('\n');
            }
            return out;
        }
        if self.observing && self.selected.is_none() {
            return self.render_tree_view(state);
        }

        let id = self
            .selected
            .as_ref()
            .or(state.tree.authority_branch_id.as_ref());
        let Some(id) = id else {
            return render_welcome(state, self.spinner_tick);
        };
        let Some(branch) = state.tree.branches.get(id) else {
            return render_welcome(state, self.spinner_tick);
        };

        let mut content = String::new();
        if self.observing {
            content.push_str(&format_branch_header(branch, &state.tree));
            content.push('\n');
        }
        if self.facts {
            let matching: Vec<_> = state
                .events
                .iter()
                .filter(|e| e["branch_id"] == *id)
                .collect();
            if matching.is_empty() {
                content.push_str(&format!("  {GRAY}该分支暂无事件记录。{RESET}\n"));
            } else {
                for event in matching {
                    content.push_str(&format_event_line(event));
                    content.push('\n');
                    let detail = sanitize_plain(&view::structured(event));
                    for line in detail.lines() {
                        content.push_str(&format!("    {GRAY}{line}{RESET}\n"));
                    }
                }
            }
            return content;
        }

        if let Some(conversation) = interface.conversation(id) {
            let has_messages = !conversation.inherited.is_empty()
                || !conversation.messages.is_empty()
                || !conversation.streaming.is_empty();
            if !has_messages && !self.observing {
                return render_welcome(state, self.spinner_tick);
            }
            if conversation.role == BranchRole::Candidate {
                content.push_str(&format!(
                    "\n  {YELLOW}⚠ 候选分支（只读预览，查看不代表接受）{RESET}\n"
                ));
            }
            if !conversation.inherited.is_empty() {
                content.push_str(&format!("\n{GRAY}── 继承上下文 ──{RESET}\n"));
                for message in &conversation.inherited {
                    content.push_str(&format_message(message));
                }
                content.push_str(&format!("\n{CYAN}━━ 当前分支对话 ━━{RESET}\n"));
            }
            for message in &conversation.messages {
                content.push_str(&format_message(message));
            }
            if !conversation.streaming.is_empty() {
                let badge = if state.running && !self.observing {
                    let spinner = SPINNER_FRAMES[self.spinner_tick % SPINNER_FRAMES.len()];
                    format!("{YELLOW}{spinner}{RESET}")
                } else {
                    format!("{CYAN}●{RESET}")
                };
                content.push_str(&format!("\n{badge} {BOLD}Assistant{RESET}\n"));
                content.push_str(&format_markdown_block(&conversation.streaming));
                if !conversation.streaming.ends_with('\n') {
                    content.push('\n');
                }
            } else if state.running && !self.observing {
                let spinner = SPINNER_FRAMES[self.spinner_tick % SPINNER_FRAMES.len()];
                content.push_str(&format!("\n  {YELLOW}{spinner} 思考与执行中…{RESET}\n"));
            }
        } else if !self.observing {
            return render_welcome(state, self.spinner_tick);
        }

        content
    }

    fn render_tree_view(&self, state: &AScoutRunView) -> String {
        let mut out = format!("\n  {BOLD}{CYAN}投机树（只读观察）{RESET}\n");
        let ordered = view::ordered_tree_branches(&state.tree);
        if ordered.is_empty() {
            out.push_str(&format!("\n  {GRAY}暂无分支。{RESET}\n"));
            return out;
        }
        let active = self.tree_cursor.min(ordered.len().saturating_sub(1));
        out.push('\n');
        for (index, (branch, prefix)) in ordered.iter().enumerate() {
            let is_authority = Some(&branch.branch_id) == state.tree.authority_branch_id.as_ref();
            let is_selected = index == active;
            let status_color = match branch.status {
                BranchStatus::Running => YELLOW,
                BranchStatus::Promoted | BranchStatus::Promoting => GREEN,
                BranchStatus::Discarded => GRAY,
                BranchStatus::Blocked(_) => MAGENTA,
                BranchStatus::Finished => CYAN,
            };
            let marker = if is_selected {
                format!("{BOLD}{CYAN}❯{RESET}")
            } else {
                " ".to_string()
            };
            let bg = if is_selected { BG_SELECT } else { "" };
            let star = if is_authority {
                format!("{GREEN}★ {RESET}{bg}")
            } else {
                String::new()
            };
            let auth_tag = if is_authority {
                format!(" {GREEN}[当前权威]{RESET}{bg}")
            } else {
                String::new()
            };
            out.push_str(&format!(
                "{bg} {marker} {GRAY}{:>2}{RESET}{bg}  {GRAY}{prefix}{RESET}{bg}{star}{BOLD}{}{RESET}{bg}  {} / {status_color}{}{RESET}{bg}{GRAY}{}{RESET}{bg}{auth_tag}{RESET}\n",
                index + 1,
                view::short_id(&branch.branch_id),
                view::role_label(branch.role),
                view::status_label(branch.status),
                view::cleanup_label(branch.cleanup_state),
            ));
        }
        out.push_str(&format!(
            "\n  {GRAY}↑/↓ 选择分支后按 Enter 查看（也可直接输入编号）；Esc 返回主对话。{RESET}\n"
        ));
        out
    }

    fn build_bottom_panel(
        &self,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some((_, p)) = prompt {
            lines.push(format!("{BOLD}{YELLOW}◆ {}{RESET}", sanitize_plain(&p.title)));
            if let Some(msg) = p.message_text.as_deref() {
                for l in sanitize_plain(msg).lines() {
                    lines.push(format!("  {l}"));
                }
            }
            if p.kind == "confirm" || p.kind == "select" {
                let options: Vec<String> = if p.kind == "confirm" {
                    vec!["是 (y)".into(), "否 (n)".into()]
                } else {
                    p.options.clone()
                };
                // Keep the selection visible even when the catalog is larger than the terminal.
                let start = self.choice.saturating_sub(4);
                let end = self.choice.saturating_add(3).min(options.len());
                if start > 0 {
                    lines.push(format!("    {GRAY}↑ 上方还有 {start} 项{RESET}"));
                }
                for (index, option) in options.iter().enumerate().take(end).skip(start) {
                    let clean_opt = sanitize_plain(option);
                    if index == self.choice {
                        lines.push(format!(
                            "{BG_SELECT}  {BOLD}{CYAN}❯{RESET}{BG_SELECT} {BOLD}{clean_opt}{RESET}"
                        ));
                    } else {
                        lines.push(format!("    {GRAY}{clean_opt}{RESET}"));
                    }
                }
                if end < options.len() {
                    lines.push(format!("    {GRAY}↓ 下方还有 {} 项{RESET}", options.len() - end));
                }
            } else if let Some(ph) = p.placeholder.as_deref()
                && !ph.is_empty()
            {
                lines.push(format!("  {GRAY}{}{RESET}", sanitize_plain(ph)));
            }
            if !self.prompt_error.is_empty() {
                lines.push(format!("  {RED}{}{RESET}", sanitize_plain(&self.prompt_error)));
            }
            return lines;
        }

        if self.conflict_mode(state, prompt) {
            let can_overwrite_all = state
                .materialization_conflicts
                .iter()
                .all(|c| c.overwritable);
            lines.push(format!(
                "{BOLD}{RED}⚠ 工作区写回冲突（{} 个文件）{RESET}",
                state.materialization_conflicts.len()
            ));
            for conflict in state.materialization_conflicts.iter().take(6) {
                let lock = if conflict.overwritable {
                    ""
                } else {
                    " [不可覆盖]"
                };
                lines.push(format!(
                    "  {YELLOW}•{RESET} {} {GRAY}({}){lock}{RESET}",
                    sanitize_plain(&conflict.path),
                    sanitize_plain(&conflict.reason),
                ));
            }
            if state.materialization_conflicts.len() > 6 {
                lines.push(format!(
                    "  {GRAY}… 另有 {} 个文件{RESET}",
                    state.materialization_conflicts.len() - 6
                ));
            }
            let overwrite_label = if !can_overwrite_all {
                format!("{GRAY}3. 覆盖本地文件（存在不可覆盖项，已禁用）{RESET}")
            } else if self.confirm_overwrite {
                format!("{BOLD}{RED}3. 确认覆盖本地文件？（本地修改将丢失，再次按 Enter 执行 / Esc 取消）{RESET}")
            } else {
                "3. 覆盖本地文件（用 Agent 产物覆盖冲突文件）".to_string()
            };
            let options = [
                "1. 跳过冲突文件（推荐：保留本地修改，仅写回无冲突文件）".to_string(),
                "2. 放弃本次改动（保持工作区原样）".to_string(),
                overwrite_label,
            ];
            for (index, label) in options.iter().enumerate() {
                if index == self.conflict_choice {
                    lines.push(format!(
                        "{BG_SELECT}  {BOLD}{CYAN}❯{RESET}{BG_SELECT} {BOLD}{label}{RESET}"
                    ));
                } else {
                    lines.push(format!("    {label}"));
                }
            }
            return lines;
        }

        let matched = self.matched_commands(state, prompt);
        if !matched.is_empty() {
            let active_idx = self.command_index.min(matched.len() - 1);
            lines.push(format!(
                "{GRAY}命令补全（↑/↓ 选择 · Tab 补全 · Enter 执行 · Esc 关闭）{RESET}"
            ));
            let max_show = 8usize;
            let start = if active_idx >= max_show {
                active_idx + 1 - max_show
            } else {
                0
            };
            for (index, (name, desc)) in matched.iter().enumerate().skip(start).take(max_show) {
                let clean_desc = sanitize_plain(desc);
                if index == active_idx {
                    lines.push(format!(
                        "{BG_SELECT}  {BOLD}{CYAN}❯ /{name:<14}{RESET}{BG_SELECT} {clean_desc}{RESET}"
                    ));
                } else {
                    lines.push(format!(
                        "    {CYAN}/{name:<14}{RESET} {GRAY}{clean_desc}{RESET}"
                    ));
                }
            }
        }
        lines
    }

    fn footer_text(
        &self,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
        in_conflict: bool,
    ) -> (String, bool) {
        if let Some((_, p)) = prompt {
            let msg = if p.kind == "editor" {
                "Enter 换行 · Ctrl-S 提交 · Esc 取消 · Ctrl-C 中断"
            } else if p.kind == "confirm" {
                "↑/↓ 选择 · y/n 快捷确认 · Enter 提交 · Esc 取消"
            } else if p.kind == "select" {
                "↑/↓ 或数字键选择 · Enter 提交 · Esc 取消"
            } else {
                "Enter 提交 · Esc 取消 · Ctrl-U 清空 · Ctrl-C 中断"
            };
            return (msg.into(), false);
        }
        if in_conflict {
            if !self.hint.is_empty() {
                return (self.hint.clone(), self.hint_is_error);
            }
            if self.confirm_overwrite {
                return (
                    "再次按 Enter 确认覆盖本地文件 · Esc 取消确认".into(),
                    true,
                );
            }
            return (
                "↑/↓ 或 1-3 选择 · Enter 确认 · PgUp/PgDn 滚动上下文 · Ctrl-C 中断".into(),
                false,
            );
        }
        if !self.hint.is_empty() {
            return (self.hint.clone(), self.hint_is_error);
        }
        if !state.notice.is_empty() && !self.in_overlay_view() {
            return (state.notice.clone(), false);
        }
        if self.help {
            return ("Esc 或 q 返回主对话 · ↑/↓ 滚动".into(), false);
        }
        if self.events {
            return ("↑/↓ j/k 滚动 · PgUp/PgDn 翻页 · g/G 首尾 · Esc 返回".into(), false);
        }
        if self.observing {
            if self.selected.is_some() {
                return ("Tab 切换对话/事件 · ↑/↓ 滚动 · g/G 首尾 · Esc 返回树".into(), false);
            }
            return ("↑/↓ 选择分支 · Enter 查看 · 或输入编号 · Esc 返回".into(), false);
        }
        (
            "Enter 发送 · Shift+Enter 换行 · ↑/↓ 历史 · PgUp/Dn 滚动 · Ctrl-C 中断 · Ctrl-D 退出"
                .into(),
            false,
        )
    }

    fn input_placeholder(
        &self,
        prompt: Option<(&String, &UiPrompt)>,
    ) -> &'static str {
        if let Some((_, p)) = prompt {
            return match p.kind.as_str() {
                "editor" => "输入多行内容，Ctrl-S 提交，Esc 取消…",
                "secret" => "输入密钥（已隐藏），Enter 提交，Esc 取消…",
                _ => "输入回复，Enter 提交，Esc 取消…",
            };
        }
        if self.observing && self.selected.is_none() {
            return "↑/↓ 选择分支后按 Enter，或输入编号…";
        }
        "输入消息，/ 查看命令，Shift+Enter 换行…"
    }

    fn render_content(
        &mut self,
        interface: &Interface,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) -> io::Result<()> {
        let header = self.status_header(state, prompt);
        let content = self.build_viewport_content(interface, state);
        let panel_lines = self.build_bottom_panel(state, prompt);
        let in_conflict = self.conflict_mode(state, prompt);
        let (footer, footer_is_error) = self.footer_text(state, prompt, in_conflict);

        let show_composer = !in_conflict
            && !self.events
            && !self.help
            && !(self.observing && self.selected.is_some())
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
        let placeholder = self.input_placeholder(prompt);

        let metrics = draw(
            &header,
            &content,
            &panel_lines,
            active_buf,
            show_composer,
            placeholder,
            &footer,
            footer_is_error,
            self.scroll,
            &mut self.previous,
        )?;
        self.page_step = metrics.page_step.max(1);
        self.max_scroll = metrics.max_scroll;
        if self.scroll > self.max_scroll {
            self.scroll = self.max_scroll;
        }
        Ok(())
    }

    fn handle_byte(
        &mut self,
        byte: u8,
        connection: &Connection,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) {
        if let Some(event) = self.parser.feed(byte) {
            self.handle_key(event, connection, state, prompt);
        }
    }

    fn handle_escape_timeout(
        &mut self,
        connection: &Connection,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) {
        if let Some(event) = self.parser.flush_timeout() {
            self.handle_key(event, connection, state, prompt);
        }
    }

    fn handle_key(
        &mut self,
        event: KeyEvent,
        connection: &Connection,
        state: &AScoutRunView,
        prompt: Option<(&String, &UiPrompt)>,
    ) {
        // Global force-redraw shortcut (Ctrl-L)
        if event == KeyEvent::Ctrl('l') {
            self.previous.clear();
            return;
        }

        // Reset double-Ctrl-C latch on any non-Ctrl-C key
        if event != KeyEvent::Ctrl('c') {
            self.last_ctrl_c = None;
        }

        // 1. Active UiPrompt modal
        if let Some((id, p)) = prompt {
            self.handle_prompt_key(event, connection, id, p);
            return;
        }

        // 2. Materialization conflict resolution modal
        if self.conflict_mode(state, prompt) {
            self.handle_conflict_key(event, connection, state);
            return;
        }

        // 3. Help view
        if self.help {
            self.handle_readonly_scroll_key(event, connection, true);
            return;
        }

        // 4. Events view
        if self.events {
            self.handle_readonly_scroll_key(event, connection, true);
            return;
        }

        // 5. Branch detail view (observing + selected)
        if self.observing && self.selected.is_some() {
            match event {
                KeyEvent::Tab => {
                    self.facts = !self.facts;
                    self.scroll = 0;
                }
                KeyEvent::Esc | KeyEvent::Char(b'q') => {
                    self.selected = None;
                    self.facts = false;
                    self.scroll = 0;
                    self.clear_hint();
                }
                other => self.handle_readonly_scroll_key(other, connection, false),
            }
            return;
        }

        // 6. Speculative tree view (observing + no branch selected)
        if self.observing {
            self.handle_tree_key(event, connection, state);
            return;
        }

        // 7. Main chat composer & conversation view
        self.handle_chat_key(event, connection, state);
    }

    fn handle_prompt_key(
        &mut self,
        event: KeyEvent,
        connection: &Connection,
        id: &String,
        p: &UiPrompt,
    ) {
        let is_text = matches!(p.kind.as_str(), "input" | "editor" | "secret");
        match event {
            KeyEvent::Ctrl('d') => {
                if is_text && !self.answer.is_empty() {
                    self.answer.delete();
                } else {
                    let _ = connection.request(Request::Shutdown);
                }
            }
            KeyEvent::Ctrl('c') => {
                let _ = connection.request(Request::Interrupt);
            }
            KeyEvent::Esc => {
                if let Err(error) = connection.request(Request::UiPromptAnswer {
                    prompt_id: id.clone(),
                    answer: serde_json::Value::Null,
                    cancelled: true,
                }) {
                    self.prompt_error = error;
                }
            }
            KeyEvent::PageUp | KeyEvent::ScrollUp => {
                self.scroll = self.scroll.saturating_add(self.page_step.max(5)).min(self.max_scroll);
            }
            KeyEvent::PageDown | KeyEvent::ScrollDown => {
                self.scroll = self.scroll.saturating_sub(self.page_step.max(5));
            }
            KeyEvent::Up if !is_text => {
                self.choice = self.choice.saturating_sub(1);
            }
            KeyEvent::Down if !is_text => {
                let max = if p.kind == "confirm" {
                    1
                } else {
                    p.options.len().saturating_sub(1)
                };
                self.choice = (self.choice + 1).min(max);
            }
            KeyEvent::Char(b'y') | KeyEvent::Char(b'Y') if p.kind == "confirm" => {
                self.choice = 0;
                self.submit_prompt(connection, id, p);
            }
            KeyEvent::Char(b'n') | KeyEvent::Char(b'N') if p.kind == "confirm" => {
                self.choice = 1;
                self.submit_prompt(connection, id, p);
            }
            KeyEvent::Char(b) if p.kind == "select" && b.is_ascii_digit() && b != b'0' => {
                let idx = (b - b'1') as usize;
                if idx < p.options.len() {
                    self.choice = idx;
                    self.submit_prompt(connection, id, p);
                }
            }
            KeyEvent::Up if p.kind == "editor" => {
                self.answer.move_line_up();
            }
            KeyEvent::Down if p.kind == "editor" => {
                self.answer.move_line_down();
            }
            KeyEvent::Left | KeyEvent::Ctrl('b') if is_text => self.answer.move_left(),
            KeyEvent::Right | KeyEvent::Ctrl('f') if is_text => self.answer.move_right(),
            KeyEvent::WordLeft if is_text => self.answer.move_word_left(),
            KeyEvent::WordRight if is_text => self.answer.move_word_right(),
            KeyEvent::Home | KeyEvent::Ctrl('a') if is_text => self.answer.move_home(),
            KeyEvent::End | KeyEvent::Ctrl('e') if is_text => self.answer.move_end(),
            KeyEvent::Ctrl('u') if is_text => self.answer.clear_before_cursor(),
            KeyEvent::Ctrl('k') if is_text => self.answer.clear_to_end(),
            KeyEvent::Backspace if is_text => self.answer.backspace(),
            KeyEvent::Delete if is_text => self.answer.delete(),
            KeyEvent::DeletePrevWord if is_text => self.answer.delete_prev_word(),
            KeyEvent::DeleteNextWord if is_text => self.answer.delete_next_word(),
            KeyEvent::Newline if p.kind == "editor" => self.answer.insert_char('\n'),
            KeyEvent::Enter if p.kind == "editor" => self.answer.insert_char('\n'),
            KeyEvent::Enter | KeyEvent::Ctrl('s') => self.submit_prompt(connection, id, p),
            KeyEvent::PasteText(text) if is_text => {
                if p.kind != "editor" {
                    self.answer.insert_str(&text.replace('\n', " "));
                } else {
                    self.answer.insert_str(&text);
                }
            }
            KeyEvent::Char(b) if is_text => self.answer.push_byte(b),
            _ => {}
        }
    }

    fn submit_prompt(&mut self, connection: &Connection, id: &String, p: &UiPrompt) {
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

    fn handle_conflict_key(
        &mut self,
        event: KeyEvent,
        connection: &Connection,
        state: &AScoutRunView,
    ) {
        self.clear_hint();
        match event {
            KeyEvent::Ctrl('d') => {
                let _ = connection.request(Request::Shutdown);
            }
            KeyEvent::Ctrl('c') => {
                self.confirm_overwrite = false;
                let _ = connection.request(Request::Interrupt);
            }
            KeyEvent::Esc => {
                self.confirm_overwrite = false;
            }
            KeyEvent::Up => {
                self.conflict_choice = self.conflict_choice.saturating_sub(1);
                self.confirm_overwrite = false;
            }
            KeyEvent::Down => {
                self.conflict_choice = (self.conflict_choice + 1).min(2);
                self.confirm_overwrite = false;
            }
            KeyEvent::Char(b'1') => {
                self.conflict_choice = 0;
                self.confirm_overwrite = false;
                self.execute_conflict_choice(connection, state);
            }
            KeyEvent::Char(b'2') => {
                self.conflict_choice = 1;
                self.confirm_overwrite = false;
                self.execute_conflict_choice(connection, state);
            }
            KeyEvent::Char(b'3') => {
                self.conflict_choice = 2;
                self.execute_conflict_choice(connection, state);
            }
            KeyEvent::PageUp | KeyEvent::ScrollUp => {
                self.scroll = self.scroll.saturating_add(self.page_step.max(5)).min(self.max_scroll);
            }
            KeyEvent::PageDown | KeyEvent::ScrollDown => {
                self.scroll = self.scroll.saturating_sub(self.page_step.max(5));
            }
            KeyEvent::Enter => self.execute_conflict_choice(connection, state),
            _ => {}
        }
    }

    fn execute_conflict_choice(&mut self, connection: &Connection, state: &AScoutRunView) {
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
                    self.set_hint("存在不可覆盖的文件，无法执行覆盖", true);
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

    fn handle_readonly_scroll_key(
        &mut self,
        event: KeyEvent,
        connection: &Connection,
        allow_exit: bool,
    ) {
        match event {
            KeyEvent::Ctrl('d') => {
                let _ = connection.request(Request::Shutdown);
            }
            KeyEvent::Ctrl('c') => {
                let _ = connection.request(Request::Interrupt);
            }
            KeyEvent::Esc | KeyEvent::Char(b'q') if allow_exit => {
                self.events = false;
                self.help = false;
                self.observing = false;
                self.selected = None;
                self.facts = false;
                self.scroll = 0;
                self.clear_hint();
            }
            KeyEvent::Up | KeyEvent::Char(b'k') | KeyEvent::ScrollUp => {
                self.scroll = self.scroll.saturating_add(3).min(self.max_scroll);
            }
            KeyEvent::Down | KeyEvent::Char(b'j') | KeyEvent::ScrollDown => {
                self.scroll = self.scroll.saturating_sub(3);
            }
            KeyEvent::PageUp => {
                self.scroll = self.scroll.saturating_add(self.page_step.max(5)).min(self.max_scroll);
            }
            KeyEvent::PageDown => {
                self.scroll = self.scroll.saturating_sub(self.page_step.max(5));
            }
            KeyEvent::Char(b'g') | KeyEvent::Home => {
                self.scroll = self.max_scroll;
            }
            KeyEvent::Char(b'G') | KeyEvent::End => {
                self.scroll = 0;
            }
            _ => {}
        }
    }

    fn handle_tree_key(
        &mut self,
        event: KeyEvent,
        connection: &Connection,
        state: &AScoutRunView,
    ) {
        let ordered = view::ordered_tree_branches(&state.tree);
        let count = ordered.len();
        self.clear_hint();
        match event {
            KeyEvent::Ctrl('d') => {
                if !self.input.is_empty() {
                    self.input.delete();
                } else {
                    let _ = connection.request(Request::Shutdown);
                }
            }
            KeyEvent::Ctrl('c') => {
                if !self.input.is_empty() {
                    self.input.clear();
                } else {
                    let _ = connection.request(Request::Interrupt);
                }
            }
            KeyEvent::Esc => {
                self.observing = false;
                self.selected = None;
                self.facts = false;
                self.input.clear();
                self.scroll = 0;
            }
            KeyEvent::Char(b'q') if self.input.is_empty() => {
                self.observing = false;
                self.selected = None;
                self.facts = false;
                self.scroll = 0;
            }
            KeyEvent::Up | KeyEvent::Char(b'k') if self.input.is_empty() => {
                if count > 0 {
                    self.tree_cursor = (self.tree_cursor + count - 1) % count;
                }
            }
            KeyEvent::Down | KeyEvent::Char(b'j') if self.input.is_empty() => {
                if count > 0 {
                    self.tree_cursor = (self.tree_cursor + 1) % count;
                }
            }
            KeyEvent::PageUp | KeyEvent::ScrollUp => {
                self.scroll = self.scroll.saturating_add(self.page_step.max(5)).min(self.max_scroll);
            }
            KeyEvent::PageDown | KeyEvent::ScrollDown => {
                self.scroll = self.scroll.saturating_sub(self.page_step.max(5));
            }
            KeyEvent::Backspace => self.input.backspace(),
            KeyEvent::Delete => self.input.delete(),
            KeyEvent::Left => self.input.move_left(),
            KeyEvent::Right => self.input.move_right(),
            KeyEvent::Home | KeyEvent::Ctrl('a') => self.input.move_home(),
            KeyEvent::End | KeyEvent::Ctrl('e') => self.input.move_end(),
            KeyEvent::Ctrl('u') => self.input.clear_before_cursor(),
            KeyEvent::Enter => {
                let raw = self.input.as_str().trim().to_string();
                self.input.clear();
                if raw.is_empty() {
                    if let Some((branch, _)) = ordered.get(self.tree_cursor) {
                        self.selected = Some(branch.branch_id.clone());
                        self.facts = false;
                        self.scroll = 0;
                    }
                } else {
                    match view::select_branch(&state.tree, &raw) {
                        Ok(id) => {
                            self.selected = Some(id);
                            self.facts = false;
                            self.scroll = 0;
                        }
                        Err(err) => self.set_hint(err, true),
                    }
                }
            }
            KeyEvent::Char(b) => self.input.push_byte(b),
            _ => {}
        }
    }

    fn handle_chat_key(
        &mut self,
        event: KeyEvent,
        connection: &Connection,
        state: &AScoutRunView,
    ) {
        self.clear_hint();
        let matched_len = self.matched_commands(state, None).len();

        match event {
            KeyEvent::Ctrl('d') => {
                if !self.input.is_empty() {
                    self.input.delete();
                } else {
                    let _ = connection.request(Request::Shutdown);
                }
            }
            KeyEvent::Ctrl('c') => {
                if !self.input.is_empty() {
                    self.input.clear();
                    self.history_index = None;
                    self.dismissed_command_prompt = None;
                    self.set_hint("已清空当前输入", false);
                } else if state.running {
                    let _ = connection.request(Request::Interrupt);
                    self.set_hint("已发送中断请求", false);
                } else if let Some(prev) = self.last_ctrl_c
                    && prev.elapsed() <= CTRL_C_QUIT_WINDOW
                {
                    let _ = connection.request(Request::Shutdown);
                } else {
                    self.last_ctrl_c = Some(Instant::now());
                    self.set_hint("当前空闲 · 再按一次 Ctrl-C 或按 Ctrl-D 退出", false);
                }
            }
            KeyEvent::Esc => {
                if matched_len > 0 {
                    self.dismissed_command_prompt = Some(self.input.as_str().to_string());
                    self.command_index = 0;
                } else if self.scroll > 0 {
                    self.scroll = 0;
                } else if !self.input.is_empty() {
                    self.input.clear();
                    self.history_index = None;
                    self.set_hint("已清空当前输入", false);
                }
            }
            KeyEvent::Up | KeyEvent::Ctrl('p') => {
                if matched_len > 0 {
                    let cur = self.command_index.min(matched_len - 1);
                    self.command_index = (cur + matched_len - 1) % matched_len;
                } else if self.scroll > 0 && self.input.is_empty() {
                    self.scroll = self.scroll.saturating_add(3).min(self.max_scroll);
                } else if !self.input.move_line_up() {
                    if !self.history_prev() {
                        self.scroll = self.scroll.saturating_add(3).min(self.max_scroll);
                    }
                }
            }
            KeyEvent::Down | KeyEvent::Ctrl('n') => {
                if matched_len > 0 {
                    let cur = self.command_index.min(matched_len - 1);
                    self.command_index = (cur + 1) % matched_len;
                } else if self.scroll > 0 && self.input.is_empty() {
                    self.scroll = self.scroll.saturating_sub(3);
                } else if !self.input.move_line_down() {
                    if !self.history_next() {
                        self.scroll = self.scroll.saturating_sub(3);
                    }
                }
            }
            KeyEvent::ScrollUp => {
                self.scroll = self.scroll.saturating_add(3).min(self.max_scroll);
            }
            KeyEvent::ScrollDown => {
                self.scroll = self.scroll.saturating_sub(3);
            }
            KeyEvent::PageUp => {
                self.scroll = self.scroll.saturating_add(self.page_step.max(5)).min(self.max_scroll);
            }
            KeyEvent::PageDown => {
                self.scroll = self.scroll.saturating_sub(self.page_step.max(5));
            }
            KeyEvent::Left | KeyEvent::Ctrl('b') => self.input.move_left(),
            KeyEvent::Right | KeyEvent::Ctrl('f') => self.input.move_right(),
            KeyEvent::WordLeft => self.input.move_word_left(),
            KeyEvent::WordRight => self.input.move_word_right(),
            KeyEvent::Home | KeyEvent::Ctrl('a') => self.input.move_home(),
            KeyEvent::End | KeyEvent::Ctrl('e') => self.input.move_end(),
            KeyEvent::Ctrl('u') => {
                self.input.clear_before_cursor();
                self.on_input_edited();
            }
            KeyEvent::Ctrl('k') => {
                self.input.clear_to_end();
                self.on_input_edited();
            }
            KeyEvent::DeletePrevWord => {
                self.input.delete_prev_word();
                self.on_input_edited();
            }
            KeyEvent::DeleteNextWord => {
                self.input.delete_next_word();
                self.on_input_edited();
            }
            KeyEvent::Backspace => {
                self.input.backspace();
                self.on_input_edited();
            }
            KeyEvent::Delete => {
                self.input.delete();
                self.on_input_edited();
            }
            KeyEvent::Newline => {
                self.input.insert_char('\n');
                self.on_input_edited();
            }
            KeyEvent::PasteText(text) => {
                self.input.insert_str(&text);
                self.on_input_edited();
            }
            KeyEvent::Tab => {
                let matched = self.matched_commands(state, None);
                if let Some(&(name, _)) =
                    matched.get(self.command_index.min(matched.len().saturating_sub(1)))
                {
                    let suffix = if BUILTIN_COMMANDS.iter().any(|(n, _)| *n == name) {
                        format!("/{name}")
                    } else {
                        format!("/{name} ")
                    };
                    self.input.set(&suffix);
                    self.on_input_edited();
                }
            }
            KeyEvent::Enter => {
                let matched = self.matched_commands(state, None);
                let line = if let Some(&(name, _)) =
                    matched.get(self.command_index.min(matched.len().saturating_sub(1)))
                {
                    format!("/{name}")
                } else {
                    self.input.as_str().to_string()
                };
                self.dismissed_command_prompt = None;
                self.command_index = 0;
                self.input.clear();
                self.scroll = 0;

                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return;
                }
                match trimmed {
                    "/ascout" => {
                        self.observing = true;
                        self.events = false;
                        self.help = false;
                        self.selected = None;
                        self.tree_cursor = 0;
                    }
                    "/events" => {
                        self.events = true;
                        self.observing = false;
                        self.help = false;
                    }
                    "/help" => {
                        self.help = true;
                        self.observing = false;
                        self.events = false;
                    }
                    "/quit" | "/exit" => {
                        let _ = connection.request(Request::Shutdown);
                    }
                    "/overwrite" => {
                        let _ = connection.request(Request::ResolveMaterialization {
                            resolution: MaterializationResolution::Overwrite,
                        });
                    }
                    "/skip" => {
                        let _ = connection.request(Request::ResolveMaterialization {
                            resolution: MaterializationResolution::Skip,
                        });
                    }
                    "/discard" => {
                        let _ = connection.request(Request::ResolveMaterialization {
                            resolution: MaterializationResolution::Discard,
                        });
                    }
                    _ => {
                        self.push_history(&line);
                        let _ = connection.request(Request::Prompt { prompt: line });
                    }
                }
            }
            KeyEvent::Char(b) => {
                self.input.push_byte(b);
                self.on_input_edited();
            }
            _ => {}
        }
    }

    fn on_input_edited(&mut self) {
        self.dismissed_command_prompt = None;
        self.command_index = 0;
        self.history_index = None;
    }
}

fn render_welcome(state: &AScoutRunView, tick: usize) -> String {
    let spinner = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
    let status = if state.ready {
        format!("{GREEN}● Agent 已就绪，可直接输入任务{RESET}")
    } else {
        format!("{YELLOW}{spinner} 正在连接 Agent 与 Runtime…{RESET}")
    };
    format!(
        "\n\n  {BOLD}{CYAN}◆ AScout{RESET}  {GRAY}Speculative Execution Control Plane{RESET}\n  {status}\n\n  {GRAY}常用操作：{RESET}\n    {CYAN}/ascout{RESET}      {GRAY}查看投机树与分支详情{RESET}\n    {CYAN}/events{RESET}      {GRAY}查看控制面事件流{RESET}\n    {CYAN}/help{RESET}        {GRAY}查看完整快捷键说明{RESET}\n    {CYAN}Shift+Enter{RESET}  {GRAY}多行输入（亦支持 Ctrl-J / Alt+Enter / 粘贴多行）{RESET}\n    {CYAN}↑ / ↓{RESET}        {GRAY}浏览历史输入（PgUp/PgDn 或 Shift+↑/↓ 滚动对话）{RESET}\n"
    )
}

fn render_help_view() -> String {
    format!(
        "\n  {BOLD}{CYAN}AScout TUI 快捷键与命令{RESET}\n\n\
  {BOLD}输入与编辑{RESET}\n\
    {CYAN}Enter{RESET}                  发送消息 / 执行选中命令\n\
    {CYAN}Shift+Enter / Ctrl-J{RESET}   插入换行（亦支持 Alt+Enter 与多行粘贴）\n\
    {CYAN}↑ / ↓ / Ctrl-P / N{RESET}     浏览输入历史（多行时先在行间移动）\n\
    {CYAN}← / → / Ctrl-A / E{RESET}     移动光标 / 行首 / 行尾\n\
    {CYAN}Ctrl-← / → (Alt-B/F){RESET}   按词跳转\n\
    {CYAN}Ctrl-W / Alt-Backspace{RESET} 删除前一个词\n\
    {CYAN}Ctrl-U / Ctrl-K{RESET}        删除至行首 / 删除至行尾\n\
    {CYAN}Ctrl-L{RESET}                 强制重绘屏幕\n\n\
  {BOLD}滚动与控制{RESET}\n\
    {CYAN}PgUp / PgDn{RESET}            按页滚动对话（亦支持 Shift+↑/↓ 或 Alt+↑/↓）\n\
    {CYAN}Esc{RESET}                    关闭补全 / 回到底部 / 返回主对话 / 清空输入\n\
    {CYAN}Ctrl-C{RESET}                 清空输入 / 中断运行 / 空闲连按两次退出\n\
    {CYAN}Ctrl-D{RESET}                 输入为空时退出（非空时向前删除字符）\n\n\
  {BOLD}内置命令{RESET}\n\
    {CYAN}/ascout{RESET}                打开投机树（↑/↓ 选择，Enter 查看，Tab 切对话/事件）\n\
    {CYAN}/events{RESET}                查看控制面事件流（j/k 滚动，g/G 跳首尾）\n\
    {CYAN}/help{RESET}                  打开本帮助页\n\
    {CYAN}/quit{RESET}                  请求收尾并退出\n"
    )
}

fn format_branch_header(
    branch: &super::ui::ObservedBranch,
    tree: &super::ui::ObservedTree,
) -> String {
    let details = sanitize_plain(&view::branch_details(
        branch,
        tree,
        "运行事实见 Tab 事件视图；候选身份见角色与状态",
    ));
    let mut out = String::new();
    for (idx, line) in details.lines().enumerate() {
        if idx == 0 {
            out.push_str(&format!("\n  {BOLD}{CYAN}{line}{RESET}\n"));
        } else {
            out.push_str(&format!("  {GRAY}{line}{RESET}\n"));
        }
    }
    out
}

fn format_event_line(event: &serde_json::Value) -> String {
    let summary = sanitize_plain(&view::event_summary(event));
    let kind = event["event"].as_str().unwrap_or("");
    let color = match kind {
        "settlement" => {
            if event["hit"].as_bool().unwrap_or(false) {
                GREEN
            } else {
                YELLOW
            }
        }
        "tool_finished" | "action_started" => CYAN,
        "authority_changed" => MAGENTA,
        "branch_created" | "status_changed" => BLUE,
        _ => GRAY,
    };
    format!("  {color}{summary}{RESET}")
}

fn format_message(entry: &serde_json::Value) -> String {
    let role = entry["role"].as_str().unwrap_or("message");
    let mut out = String::new();
    match role {
        "user" => {
            out.push_str(&format!("\n{BOLD}{BLUE}❯ You{RESET}\n"));
            if let Some(value) = entry["content"].as_str() {
                for line in sanitize_plain(value).lines() {
                    out.push_str(&format!("  {BOLD}{line}{RESET}\n"));
                }
            } else if let Some(parts) = entry["content"].as_array() {
                for part in parts {
                    if let Some(t) = part["text"].as_str() {
                        for line in sanitize_plain(t).lines() {
                            out.push_str(&format!("  {BOLD}{line}{RESET}\n"));
                        }
                    }
                }
            }
        }
        "assistant" => {
            out.push_str(&format!("\n{CYAN}●{RESET} {BOLD}Assistant{RESET}\n"));
            if let Some(value) = entry["content"].as_str() {
                out.push_str(&format_markdown_block(value));
            } else if let Some(parts) = entry["content"].as_array() {
                for part in parts {
                    match part["type"].as_str() {
                        Some("text") => {
                            if let Some(t) = part["text"].as_str() {
                                out.push_str(&format_markdown_block(t));
                            }
                        }
                        Some("thinking") => {
                            let thinking = sanitize_plain(part["thinking"].as_str().unwrap_or(""));
                            let trimmed = thinking.trim();
                            if !trimmed.is_empty() {
                                out.push_str(&format!("  {DIM}{ITALIC}◇ Thinking{RESET}\n"));
                                for line in trimmed.lines() {
                                    out.push_str(&format!("  {GRAY}{ITALIC}│ {line}{RESET}\n"));
                                }
                            }
                        }
                        Some("toolCall") => {
                            let name = sanitize_plain(part["name"].as_str().unwrap_or("tool"));
                            let compact = format_tool_args_compact(&part["arguments"]);
                            out.push_str(&format!(
                                "  {CYAN}⚙ {BOLD}{name}{RESET} {GRAY}{compact}{RESET}\n"
                            ));
                        }
                        _ => out.push_str(&format!("  {GRAY}[暂未展示的内容]{RESET}\n")),
                    }
                }
            }
        }
        "toolResult" | "tool" => {
            let name = entry["toolName"]
                .as_str()
                .or_else(|| entry["name"].as_str())
                .unwrap_or("tool");
            let is_err = entry["isError"].as_bool().unwrap_or(false);
            let badge = if is_err {
                format!("{RED}✗ {}{RESET}", sanitize_plain(name))
            } else {
                format!("{GREEN}✓ {}{RESET}", sanitize_plain(name))
            };
            let preview = extract_tool_result_preview(entry);
            if preview.is_empty() {
                out.push_str(&format!("  {GRAY}└─{RESET} {badge}\n"));
            } else {
                out.push_str(&format!("  {GRAY}└─{RESET} {badge}  {GRAY}{preview}{RESET}\n"));
            }
        }
        other => {
            out.push_str(&format!("\n{GRAY}· {}{RESET}\n", sanitize_plain(other)));
            if let Some(value) = entry["content"].as_str() {
                out.push_str(&format_markdown_block(value));
            }
        }
    }
    if let Some(error) = entry["errorMessage"].as_str()
        && !error.is_empty()
    {
        for line in sanitize_plain(error).lines() {
            out.push_str(&format!("  {RED}✗ {line}{RESET}\n"));
        }
    }
    out
}

fn format_tool_args_compact(args: &serde_json::Value) -> String {
    match args {
        serde_json::Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .take(4)
                .map(|(k, v)| {
                    let val = match v {
                        serde_json::Value::String(s) => {
                            let one_line = sanitize_plain(s).replace('\n', " ");
                            let clipped = truncate_plain_chars(&one_line, 48);
                            format!("\"{clipped}\"")
                        }
                        other => truncate_plain_chars(&other.to_string(), 32),
                    };
                    format!("{k}={val}")
                })
                .collect();
            let suffix = if map.len() > 4 { ", …" } else { "" };
            format!("({}{suffix})", parts.join(", "))
        }
        serde_json::Value::Null => String::new(),
        other => truncate_plain_chars(&sanitize_plain(&other.to_string()), 80),
    }
}

fn extract_tool_result_preview(entry: &serde_json::Value) -> String {
    let raw = if let Some(s) = entry["content"].as_str() {
        s.to_string()
    } else if let Some(arr) = entry["content"].as_array() {
        arr.iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };
    let clean = sanitize_plain(&raw);
    let lines: Vec<&str> = clean.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    match lines.len() {
        0 => String::new(),
        1 => truncate_plain_chars(lines[0], 90),
        n => format!("{}  ({n} 行)", truncate_plain_chars(lines[0], 72)),
    }
}

fn format_markdown_block(raw: &str) -> String {
    let clean = sanitize_plain(raw);
    let mut out = String::new();
    let mut in_code_block = false;
    for line in clean.lines() {
        let trimmed = line.trim_start();
        if let Some(lang) = trimmed.strip_prefix("```") {
            in_code_block = !in_code_block;
            if in_code_block {
                let label = lang.trim();
                if label.is_empty() {
                    out.push_str(&format!("  {GRAY}┌── code{RESET}\n"));
                } else {
                    out.push_str(&format!("  {GRAY}┌── {label}{RESET}\n"));
                }
            } else {
                out.push_str(&format!("  {GRAY}└──{RESET}\n"));
            }
            continue;
        }
        if in_code_block {
            out.push_str(&format!("  {GRAY}│{RESET} {CYAN}{line}{RESET}\n"));
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("### ") {
            out.push_str(&format!("  {BOLD}{CYAN}{heading}{RESET}\n"));
        } else if let Some(heading) = trimmed.strip_prefix("## ") {
            out.push_str(&format!("  {BOLD}{BLUE}{heading}{RESET}\n"));
        } else if let Some(heading) = trimmed.strip_prefix("# ") {
            out.push_str(&format!("  {BOLD}{BLUE}{heading}{RESET}\n"));
        } else if let Some(item) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* "))
        {
            let indent = &line[..line.len() - trimmed.len()];
            out.push_str(&format!(
                "  {indent}{CYAN}•{RESET} {}\n",
                style_inline_markdown(item)
            ));
        } else {
            out.push_str(&format!("  {}\n", style_inline_markdown(line)));
        }
    }
    out
}

fn style_inline_markdown(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut in_code = false;
    let mut in_bold = false;
    while i < chars.len() {
        if chars[i] == '`' {
            in_code = !in_code;
            if in_code {
                out.push_str(CYAN);
            } else {
                out.push_str(RESET);
                if in_bold {
                    out.push_str(BOLD);
                }
            }
            i += 1;
            continue;
        }
        if !in_code && i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            in_bold = !in_bold;
            if in_bold {
                out.push_str(BOLD);
            } else {
                out.push_str(RESET);
            }
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    if in_code || in_bold {
        out.push_str(RESET);
    }
    out
}

fn sanitize_plain(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .map(|c| if c == '\t' { ' ' } else { c })
        .collect()
}

fn truncate_plain_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{head}…")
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

/// Wraps text containing ANSI SGR sequences (`\x1b[...m`) by display width,
/// re-applying active styles across wrapped lines and resetting at each line end.
fn wrap_ansi_lines(text: &str, max_width: usize) -> Vec<String> {
    let max_width = max_width.max(4);
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut active_sgr = String::new();
        let mut width = 0usize;
        let bytes = raw_line.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                let start = i;
                i += 2;
                while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    let final_byte = bytes[i];
                    i += 1;
                    if final_byte == b'm' {
                        let seq = &raw_line[start..i];
                        current.push_str(seq);
                        if seq == RESET || seq == "\x1b[m" {
                            active_sgr.clear();
                        } else {
                            active_sgr.push_str(seq);
                        }
                    }
                }
                continue;
            }

            let ch = raw_line[i..].chars().next().unwrap();
            i += ch.len_utf8();
            if ch.is_control() {
                continue;
            }
            let w = char_display_width(ch);
            if width + w > max_width && width > 0 {
                if !active_sgr.is_empty() {
                    current.push_str(RESET);
                }
                lines.push(std::mem::take(&mut current));
                current.push_str(&active_sgr);
                width = 0;
            }
            current.push(ch);
            width += w;
        }

        if !active_sgr.is_empty() {
            current.push_str(RESET);
        }
        lines.push(current);
    }
    lines
}

fn truncate_ansi_width(text: &str, max_width: usize) -> String {
    let mut out = String::new();
    let mut width = 0usize;
    let mut has_sgr = false;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let start = i;
            i += 2;
            while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                let final_byte = bytes[i];
                i += 1;
                if final_byte == b'm' {
                    out.push_str(&text[start..i]);
                    has_sgr = true;
                }
            }
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch.is_control() {
            continue;
        }
        let w = char_display_width(ch);
        if width + w > max_width {
            break;
        }
        out.push(ch);
        width += w;
    }
    if has_sgr {
        out.push_str(RESET);
    }
    out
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

struct DrawMetrics {
    page_step: usize,
    max_scroll: usize,
}

#[allow(clippy::too_many_arguments)]
fn draw(
    header: &str,
    content: &str,
    panel_lines: &[String],
    input: &LineBuffer,
    show_composer: bool,
    placeholder: &str,
    footer: &str,
    footer_is_error: bool,
    scroll: usize,
    previous: &mut String,
) -> io::Result<DrawMetrics> {
    let mut size = std::mem::MaybeUninit::<libc::winsize>::zeroed();
    unsafe {
        libc::ioctl(1, libc::TIOCGWINSZ, size.as_mut_ptr());
    }
    let size = unsafe { size.assume_init() };
    let rows = usize::from(size.ws_row).max(10);
    let cols = usize::from(size.ws_col).max(24);
    let (frame, metrics) = render_frame(
        rows,
        cols,
        header,
        content,
        panel_lines,
        input,
        show_composer,
        placeholder,
        footer,
        footer_is_error,
        scroll,
    );
    if frame != *previous {
        io::stdout().write_all(frame.as_bytes())?;
        io::stdout().flush()?;
        *previous = frame;
    }
    Ok(metrics)
}

#[allow(clippy::too_many_arguments)]
fn render_frame(
    rows: usize,
    cols: usize,
    header: &str,
    content: &str,
    panel_lines: &[String],
    input: &LineBuffer,
    show_composer: bool,
    placeholder: &str,
    footer: &str,
    footer_is_error: bool,
    scroll: usize,
) -> (String, DrawMetrics) {
    let rows = rows.max(8);
    let width = cols.max(20).saturating_sub(1);
    let divider = format!("{GRAY}{}{RESET}", "─".repeat(width));

    // Layout multiline composer first so panel & viewport budgets stay strictly within `rows`.
    let input_inner_width = width.saturating_sub(2).max(4);
    let (input_rows_all, cursor_row_abs, cursor_col) = input.layout_lines(input_inner_width);
    let max_input_rows = MAX_INPUT_ROWS.min(rows.saturating_sub(6).max(1));
    let visible_input_rows = if show_composer {
        input_rows_all.len().clamp(1, max_input_rows)
    } else {
        0
    };
    let input_scroll = if cursor_row_abs >= visible_input_rows && visible_input_rows > 0 {
        cursor_row_abs + 1 - visible_input_rows
    } else {
        0
    };
    let composer_chrome = if show_composer {
        visible_input_rows + 2
    } else {
        1
    };

    // Reserve at least 2 (header+divider) + 1 (viewport) + composer_chrome + 1 (footer).
    let base_reserved = 2 + 1 + composer_chrome + 1;
    let available_for_panel = rows.saturating_sub(base_reserved);
    let max_panel_rows = if available_for_panel >= 2 {
        (available_for_panel - 1).min((rows / 2).max(2))
    } else {
        0
    };

    // Layout bottom panel (commands / prompt / conflicts)
    let mut wrapped_panel: Vec<String> = Vec::new();
    if max_panel_rows > 0 {
        for line in panel_lines {
            wrapped_panel.extend(wrap_ansi_lines(line, width));
        }
        if wrapped_panel.len() > max_panel_rows {
            wrapped_panel.truncate(max_panel_rows);
        }
    }

    let panel_chrome = if wrapped_panel.is_empty() {
        0
    } else {
        1 + wrapped_panel.len()
    };
    let fixed_rows = 2 + panel_chrome + composer_chrome + 1;
    let viewport_height = rows.saturating_sub(fixed_rows).max(1);

    // Wrap conversation / viewport content
    let lines = wrap_ansi_lines(content, width);
    let max_scroll = lines.len().saturating_sub(viewport_height);
    let clamped_scroll = scroll.min(max_scroll);
    let end = lines.len().saturating_sub(clamped_scroll);
    let start = end.saturating_sub(viewport_height);

    // Synchronized Output + overwrite in place (no full-screen \x1b[2J flicker)
    let mut frame = String::with_capacity(4096);
    frame.push_str("\x1b[?2026h\x1b[?25l\x1b[H");

    // Row 1: Header
    frame.push_str(&truncate_ansi_width(&header.replace('\n', " "), width));
    frame.push_str("\x1b[K\r\n");
    // Row 2: Top divider
    frame.push_str(&divider);
    frame.push_str("\x1b[K\r\n");

    // Viewport rows
    for idx in 0..viewport_height {
        if let Some(line) = lines.get(start + idx).filter(|_| start + idx < end) {
            frame.push_str(line);
        }
        frame.push_str("\x1b[K\r\n");
    }

    // Optional bottom overlay panel
    if !wrapped_panel.is_empty() {
        frame.push_str(&divider);
        frame.push_str("\x1b[K\r\n");
        for line in &wrapped_panel {
            frame.push_str(line);
            frame.push_str("\x1b[K\r\n");
        }
    }

    // Composer box
    let mut cursor_pos: Option<(usize, usize)> = None;
    if show_composer {
        frame.push_str(&divider);
        frame.push_str("\x1b[K\r\n");
        let composer_start_row = 2 + viewport_height + panel_chrome + 2; // 1-based row of first input line
        for i in 0..visible_input_rows {
            let line_idx = input_scroll + i;
            let prefix = if line_idx == 0 {
                format!("{BOLD}{CYAN}❯ {RESET}")
            } else {
                format!("{GRAY}· {RESET}")
            };
            frame.push_str(&prefix);
            if input.is_empty() && i == 0 {
                frame.push_str(&format!(
                    "{GRAY}{}{RESET}",
                    truncate_ansi_width(placeholder, input_inner_width)
                ));
            } else if let Some(text) = input_rows_all.get(line_idx) {
                frame.push_str(text);
            }
            frame.push_str("\x1b[K\r\n");
        }
        let rel_row = cursor_row_abs.saturating_sub(input_scroll);
        cursor_pos = Some((composer_start_row + rel_row, 3 + cursor_col));
        frame.push_str(&divider);
        frame.push_str("\x1b[K\r\n");
    } else {
        frame.push_str(&divider);
        frame.push_str("\x1b[K\r\n");
    }

    // Footer (last row, no trailing newline to avoid terminal scroll)
    let footer_clean = sanitize_plain(footer).replace('\n', " ");
    let footer_styled = if footer_is_error {
        format!("{RED}{footer_clean}{RESET}")
    } else {
        format!("{GRAY}{footer_clean}{RESET}")
    };
    frame.push_str(&truncate_ansi_width(&footer_styled, width));
    frame.push_str("\x1b[K\x1b[J");

    if let Some((r, c)) = cursor_pos {
        frame.push_str(&format!("\x1b[{r};{c}H\x1b[?25h"));
    }
    frame.push_str("\x1b[?2026l");

    (
        frame,
        DrawMetrics {
            page_step: viewport_height.saturating_sub(2).max(1),
            max_scroll,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_paste_preserves_newlines_without_submitting() {
        let mut parser = InputParser::default();
        let payload = b"\x1b[200~line1\r\nline2\rline3\x1b[201~";
        let mut events = Vec::new();
        for &b in payload {
            if let Some(ev) = parser.feed(b) {
                events.push(ev);
            }
        }
        assert_eq!(
            events,
            vec![KeyEvent::PasteText("line1\nline2\nline3".to_string())]
        );
    }

    #[test]
    fn csi_and_ss3_sequences_do_not_leak_chars() {
        let mut parser = InputParser::default();
        let feed_all = |p: &mut InputParser, bytes: &[u8]| -> Vec<KeyEvent> {
            bytes.iter().filter_map(|&b| p.feed(b)).collect()
        };
        assert_eq!(feed_all(&mut parser, b"\x1bOH"), vec![KeyEvent::Home]);
        assert_eq!(feed_all(&mut parser, b"\x1bOF"), vec![KeyEvent::End]);
        assert_eq!(feed_all(&mut parser, b"\x1b[1;5D"), vec![KeyEvent::WordLeft]);
        assert_eq!(feed_all(&mut parser, b"\x1b[1;5C"), vec![KeyEvent::WordRight]);
        assert_eq!(feed_all(&mut parser, b"\x1b[13;2u"), vec![KeyEvent::Newline]);
        assert_eq!(feed_all(&mut parser, b"\x1b[1;2A"), vec![KeyEvent::ScrollUp]);
        // Unknown SGR mouse sequence should be cleanly swallowed without leaking characters
        assert_eq!(feed_all(&mut parser, b"\x1b[<64;12;34M"), vec![]);
    }

    #[test]
    fn multiline_buffer_editing_and_layout() {
        let mut buf = LineBuffer::default();
        buf.insert_str("hello world\nsecond line");
        assert_eq!(buf.layout_lines(20), (vec!["hello world".into(), "second line".into()], 1, 11));
        assert!(buf.move_line_up());
        assert_eq!(buf.cursor, 11);
        assert!(!buf.move_line_up());
        buf.delete_prev_word();
        assert_eq!(buf.as_str(), "hello \nsecond line");
        buf.clear_to_end();
        assert_eq!(buf.as_str(), "hello second line");
    }

    #[test]
    fn ansi_wrapping_preserves_color_and_cjk_width() {
        let input = format!("{CYAN}你好世界abc{RESET}");
        let lines = wrap_ansi_lines(&input, 6);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with(CYAN));
        assert!(lines[0].ends_with(RESET));
        assert!(lines[1].starts_with(CYAN));
        assert!(lines[1].ends_with(RESET));
    }

    #[test]
    fn history_preserves_draft_on_roundtrip() {
        let mut tui = TuiState::default();
        tui.push_history("first prompt");
        tui.push_history("second prompt");
        tui.input.set("draft in progress");
        assert!(tui.history_prev());
        assert_eq!(tui.input.as_str(), "second prompt");
        assert!(tui.history_prev());
        assert_eq!(tui.input.as_str(), "first prompt");
        assert!(tui.history_next());
        assert_eq!(tui.input.as_str(), "second prompt");
        assert!(tui.history_next());
        assert_eq!(tui.input.as_str(), "draft in progress");
    }

    /// Minimal VT100/ANSI screen emulator for verifying real rendered frames.
    struct VirtualScreen {
        rows: usize,
        lines: Vec<String>,
        cursor_row: usize,
        cursor_col: usize,
        cursor_visible: bool,
        overflow_rows: bool,
        max_line_width: usize,
    }

    impl VirtualScreen {
        fn render(rows: usize, _cols: usize, frame: &str) -> Self {
            let mut screen = Self {
                rows,
                lines: vec![String::new(); rows],
                cursor_row: 0,
                cursor_col: 0,
                cursor_visible: true,
                overflow_rows: false,
                max_line_width: 0,
            };
            let bytes = frame.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                    let start = i + 2;
                    i = start;
                    while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        let params = &frame[start..i];
                        let final_b = bytes[i];
                        i += 1;
                        match final_b {
                            b'H' => {
                                if params.is_empty() {
                                    screen.cursor_row = 0;
                                    screen.cursor_col = 0;
                                } else {
                                    let parts: Vec<usize> = params
                                        .split(';')
                                        .filter_map(|p| p.parse::<usize>().ok())
                                        .collect();
                                    screen.cursor_row = parts.first().copied().unwrap_or(1).saturating_sub(1);
                                    screen.cursor_col = parts.get(1).copied().unwrap_or(1).saturating_sub(1);
                                }
                            }
                            b'h' if params == "?25" => screen.cursor_visible = true,
                            b'l' if params == "?25" => screen.cursor_visible = false,
                            b'K' | b'J' | b'm' | b'h' | b'l' => {}
                            _ => {}
                        }
                    }
                    continue;
                }
                if bytes[i] == b'\r' {
                    screen.cursor_col = 0;
                    i += 1;
                    continue;
                }
                if bytes[i] == b'\n' {
                    screen.cursor_row += 1;
                    if screen.cursor_row >= screen.rows {
                        screen.overflow_rows = true;
                    }
                    i += 1;
                    continue;
                }
                let ch = frame[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if screen.cursor_row < screen.rows {
                    screen.lines[screen.cursor_row].push(ch);
                }
                screen.cursor_col += char_display_width(ch);
                screen.max_line_width = screen.max_line_width.max(screen.cursor_col);
            }
            screen
        }
    }

    #[test]
    fn cursor_moves_to_next_row_when_sitting_on_wrapped_cjk_char() {
        let mut buf = LineBuffer::default();
        // Width 6: "abcde" = 5 cols, "你" = 2 cols -> wraps to row 1 col 0
        buf.set("abcde你好");
        buf.cursor = 5; // pointing directly at '你'
        let (rows, cur_row, cur_col) = buf.layout_lines(6);
        assert_eq!(rows, vec!["abcde".to_string(), "你好".to_string()]);
        assert_eq!((cur_row, cur_col), (1, 0));
    }

    #[test]
    fn real_terminal_frame_fits_standard_and_tiny_sizes_without_overflow() {
        use ascout::control_plane::coordination::execution::{PresentationUpdate, PresentationUpdates};
        use ascout::control_plane::ledger::Ledger;
        use ascout::control_plane::observation::ObservationContent;

        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("events.jsonl")).unwrap();
        let projection = UiProjection::new(ledger.reader());
        let interface = Interface::new(projection.clone());

        ledger
            .append_observation(
                "task-1",
                ObservationContent::BranchCreated {
                    branch_id: "b-auth-001".into(),
                    parent_branch_id: None,
                    role: BranchRole::Authority,
                    chance_id: None,
                    speculation_kind: None,
                    speculation_started_at_ms: None,
                },
            )
            .unwrap();
        ledger
            .append_observation(
                "task-1",
                ObservationContent::AuthorityChanged {
                    branch_id: "b-auth-001".into(),
                    previous_authority: None,
                },
            )
            .unwrap();
        ledger
            .append_observation(
                "task-1",
                ObservationContent::RunStatus {
                    ready: true,
                    running: true,
                    notice: String::new(),
                    error: None,
                    connected: true,
                    materialization_conflicts: vec![],
                },
            )
            .unwrap();
        interface.update(PresentationUpdate::Transcript {
            branch_id: "b-auth-001",
            entry: &serde_json::json!({"role": "user", "content": "帮我检查一下 TUI 的多行输入与中文渲染"}),
        });
        interface.update(PresentationUpdate::Transcript {
            branch_id: "b-auth-001",
            entry: &serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "先检查宽字符宽度与换行逻辑"},
                    {"type": "toolCall", "name": "read_file", "arguments": {"path": "src/bin/ascout-control-plane/tui.rs"}},
                    {"type": "text", "text": "## 检查结果\n- 支持 `Shift+Enter` 换行\n```rust\nfn main() {}\n```"}
                ]
            }),
        });
        interface.update(PresentationUpdate::Output {
            branch_id: "b-auth-001",
            text: "正在流式输出回复内容……",
        });

        let state = super::super::ui::run_view(projection.state_event_set());
        let mut tui = TuiState::default();
        tui.input.set("/as");

        let header = tui.status_header(&state, None);
        let content = tui.build_viewport_content(&interface, &state);
        let panel = tui.build_bottom_panel(&state, None);
        let (footer, footer_err) = tui.footer_text(&state, None, false);
        let (frame, _metrics) = render_frame(
            24,
            80,
            &header,
            &content,
            &panel,
            &tui.input,
            true,
            tui.input_placeholder(None),
            &footer,
            footer_err,
            tui.scroll,
        );
        let screen = VirtualScreen::render(24, 80, &frame);
        assert!(!screen.overflow_rows, "24x80 frame overflowed rows");
        assert!(
            screen.max_line_width <= 80,
            "24x80 line width {} > 80",
            screen.max_line_width
        );
        assert!(screen.cursor_visible);
        assert_eq!(screen.cursor_col, 5);
        assert!(screen.lines[0].contains("AScout"));
        assert!(screen.lines.iter().any(|l| l.contains("/ascout")));

        // Tiny split-pane 10x32 terminal with 6-line multiline input + command popup
        tui.input.set("line1\nline2\nline3\nline4\nline5\nline6");
        let (tiny_frame, _) = render_frame(
            10,
            32,
            &header,
            &content,
            &panel,
            &tui.input,
            true,
            tui.input_placeholder(None),
            &footer,
            footer_err,
            0,
        );
        let tiny_screen = VirtualScreen::render(10, 32, &tiny_frame);
        assert!(!tiny_screen.overflow_rows, "10x32 tiny terminal overflowed rows!");
        assert!(
            tiny_screen.max_line_width <= 32,
            "10x32 line width {} > 32",
            tiny_screen.max_line_width
        );
        assert!(tiny_screen.cursor_row < 10);
    }

    #[test]
    fn end_to_end_keystroke_flow_with_real_connection() {
        use ascout::control_plane::ledger::Ledger;
        use ascout::control_plane::observation::ObservationContent;
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("events.jsonl")).unwrap();
        ledger
            .append_observation(
                "task-1",
                ObservationContent::BranchCreated {
                    branch_id: "b-root".into(),
                    parent_branch_id: None,
                    role: BranchRole::Authority,
                    chance_id: None,
                    speculation_kind: None,
                    speculation_started_at_ms: None,
                },
            )
            .unwrap();
        ledger
            .append_observation(
                "task-1",
                ObservationContent::BranchCreated {
                    branch_id: "b-cand".into(),
                    parent_branch_id: Some("b-root".into()),
                    role: BranchRole::Candidate,
                    chance_id: None,
                    speculation_kind: None,
                    speculation_started_at_ms: None,
                },
            )
            .unwrap();
        ledger
            .append_observation(
                "task-1",
                ObservationContent::AuthorityChanged {
                    branch_id: "b-root".into(),
                    previous_authority: None,
                },
            )
            .unwrap();
        ledger
            .append_observation(
                "task-1",
                ObservationContent::RunStatus {
                    ready: true,
                    running: false,
                    notice: String::new(),
                    error: None,
                    connected: true,
                    materialization_conflicts: vec![],
                },
            )
            .unwrap();

        let projection = UiProjection::new(ledger.reader());
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_clone = sent.clone();
        let connection = Connection::new(projection.clone(), move |req| {
            let tag = match req {
                Request::Prompt { prompt } => format!("prompt:{prompt}"),
                Request::Interrupt => "interrupt".into(),
                Request::Shutdown => "shutdown".into(),
                Request::ResolveMaterialization { .. } => "resolve".into(),
                Request::UiPromptAnswer { .. } => "answer".into(),
                _ => "other".into(),
            };
            sent_clone.lock().unwrap().push(tag);
            Ok(())
        });

        let state = super::super::ui::run_view(projection.state_event_set());
        let mut tui = TuiState::default();

        // 1. Bracketed paste multiline text then Enter -> single Prompt with newline
        for &b in b"\x1b[200~hello\r\nworld\x1b[201~\r" {
            tui.handle_byte(b, &connection, &state, None);
        }
        assert_eq!(sent.lock().unwrap().as_slice(), &["prompt:hello\nworld"]);

        // 2. Open /ascout via slash autocomplete ("/as" + Enter), move down, Enter to inspect candidate, Tab to facts, Esc twice to chat
        for &b in b"/as\r" {
            tui.handle_byte(b, &connection, &state, None);
        }
        assert!(tui.observing && tui.selected.is_none());
        for &b in b"\x1b[B\r" {
            tui.handle_byte(b, &connection, &state, None);
        }
        assert_eq!(tui.selected.as_deref(), Some("b-cand"));
        tui.handle_byte(b'\t', &connection, &state, None);
        assert!(tui.facts);
        tui.handle_byte(27, &connection, &state, None);
        tui.handle_escape_timeout(&connection, &state, None);
        assert!(tui.observing && tui.selected.is_none());
        tui.handle_byte(27, &connection, &state, None);
        tui.handle_escape_timeout(&connection, &state, None);
        assert!(!tui.observing);

        // 3. Double Ctrl-C when idle sends Shutdown
        tui.handle_byte(3, &connection, &state, None);
        assert_eq!(sent.lock().unwrap().len(), 1);
        tui.handle_byte(3, &connection, &state, None);
        assert_eq!(sent.lock().unwrap().last().map(String::as_str), Some("shutdown"));
    }
}
