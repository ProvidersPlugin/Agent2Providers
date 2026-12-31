//! 跨 SSE 分片的思考标签拆解（`<thinking>` / `<think>` / `<reasoning>` / `<thought>`）。
//!
//! 在正文态跟踪 Markdown 代码围栏（行首 ```` ``` ```` / `~~~`）与行内反引号跨度，
//! 避免代码块或行内代码中的字面量 `<thinking>` / `<think>` 被误拆进推理字段。

const TAGS: [(&str, &str); 4] = [
    ("<thinking>", "</thinking>"),
    ("<think>", "</think>"),
    ("<reasoning>", "</reasoning>"),
    ("<thought>", "</thought>"),
];

#[derive(Clone)]
struct CodeState {
    at_line_start: bool,
    fence_char: u8,
    fence_len: usize,
    pending_fence_char: u8,
    pending_fence_len: usize,
    inline_tick_len: usize,
    pending_tick_len: usize,
}

impl Default for CodeState {
    fn default() -> Self {
        Self {
            at_line_start: true,
            fence_char: 0,
            fence_len: 0,
            pending_fence_char: 0,
            pending_fence_len: 0,
            inline_tick_len: 0,
            pending_tick_len: 0,
        }
    }
}

impl CodeState {
    fn is_quoted(&self) -> bool {
        self.fence_len >= 3
            || self.inline_tick_len > 0
            || (self.fence_len == 0
                && self.pending_fence_char == b'`'
                && self.pending_fence_len > 0)
    }

    fn is_idle(&self) -> bool {
        self.fence_len == 0
            && self.pending_fence_len == 0
            && self.inline_tick_len == 0
            && self.pending_tick_len == 0
    }

    fn advance(&mut self, text: &str) {
        for byte in text.bytes() {
            if byte == b'\n' {
                if self.fence_len >= 3 && self.pending_fence_len >= self.fence_len {
                    self.fence_char = 0;
                    self.fence_len = 0;
                } else if self.fence_len == 0 && self.pending_fence_len >= 3 {
                    self.fence_char = self.pending_fence_char;
                    self.fence_len = self.pending_fence_len;
                    self.inline_tick_len = 0;
                    self.pending_tick_len = 0;
                }
                self.pending_fence_char = 0;
                self.pending_fence_len = 0;
                self.at_line_start = true;
                continue;
            }
            if byte == b'\r' {
                continue;
            }
            if self.at_line_start {
                if byte == b' ' || byte == b'\t' {
                    continue;
                }
                if (self.fence_len == 0 && (byte == b'`' || byte == b'~'))
                    || (self.fence_len >= 3 && byte == self.fence_char)
                {
                    self.pending_fence_char = byte;
                    self.pending_fence_len = 1;
                    self.at_line_start = false;
                    continue;
                }
                self.at_line_start = false;
            } else if self.pending_fence_len > 0 {
                if byte == self.pending_fence_char {
                    self.pending_fence_len += 1;
                    continue;
                }
                if self.fence_len >= 3 {
                    if byte == b' ' || byte == b'\t' {
                        continue;
                    }
                    self.pending_fence_char = 0;
                    self.pending_fence_len = 0;
                    continue;
                }
                if self.pending_fence_len >= 3 {
                    if self.pending_fence_char == b'`' && byte == b'`' {
                        self.pending_fence_char = 0;
                        self.pending_fence_len = 0;
                    }
                    continue;
                }
                let ticks = if self.pending_fence_char == b'`' {
                    self.pending_fence_len
                } else {
                    0
                };
                self.pending_fence_char = 0;
                self.pending_fence_len = 0;
                if ticks > 0 {
                    self.apply_ticks(ticks);
                }
            }
            if self.fence_len >= 3 {
                continue;
            }
            if byte == b'`' {
                self.pending_tick_len += 1;
            } else if self.pending_tick_len > 0 {
                let ticks = std::mem::take(&mut self.pending_tick_len);
                self.apply_ticks(ticks);
            }
        }
        if self.pending_tick_len > 0 && self.fence_len == 0 {
            let ticks = std::mem::take(&mut self.pending_tick_len);
            self.apply_ticks(ticks);
        }
    }

    fn apply_ticks(&mut self, ticks: usize) {
        if self.inline_tick_len == 0 {
            self.inline_tick_len = ticks;
        } else if self.inline_tick_len == ticks {
            self.inline_tick_len = 0;
        }
    }
}

#[derive(Default)]
pub struct Parser {
    pending: String,
    close: Option<&'static str>,
    code: CodeState,
    pending_trim_newline: bool,
    finished: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub reasoning: bool,
}

impl Parser {
    pub fn is_idle(&self) -> bool {
        self.close.is_none()
            && self.pending.is_empty()
            && !self.pending_trim_newline
            && self.code.is_idle()
    }

    pub fn push(&mut self, text: &str) -> Vec<Piece> {
        if text.is_empty() {
            return Vec::new();
        }
        self.pending.push_str(text);
        self.drain(false)
    }

    pub fn finish(&mut self) -> Vec<Piece> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.drain(true)
    }

    fn emit_content(&mut self, output: &mut Vec<Piece>, text: String) {
        if !text.is_empty() {
            self.code.advance(&text);
            output.push(Piece {
                text,
                reasoning: false,
            });
        }
    }

    fn drain(&mut self, final_chunk: bool) -> Vec<Piece> {
        let mut output = Vec::new();
        while !self.pending.is_empty() {
            if self.pending_trim_newline {
                if self.pending == "\n" || self.pending == "\r" {
                    if final_chunk {
                        self.pending.clear();
                        self.pending_trim_newline = false;
                    }
                    break;
                }
                if self.pending.starts_with("\n\n") || self.pending.starts_with("\r\n") {
                    self.pending.drain(..2);
                    if self.code.fence_len == 0 {
                        self.code.at_line_start = true;
                    }
                } else if self.pending.starts_with('\n') {
                    self.pending.drain(..1);
                    if self.code.fence_len == 0 {
                        self.code.at_line_start = true;
                    }
                }
                self.pending_trim_newline = false;
                continue;
            }
            if let Some(close) = self.close {
                if let Some(at) = self.pending.find(close) {
                    if at > 0 {
                        output.push(Piece {
                            text: self.pending[..at].into(),
                            reasoning: true,
                        });
                    }
                    let rest = self.pending[at + close.len()..].to_string();
                    self.pending = rest;
                    self.pending_trim_newline = true;
                    self.close = None;
                    continue;
                }
            } else {
                let next = TAGS
                    .iter()
                    .flat_map(|(open, close)| [(*open, Some(*close)), (*close, None)])
                    .filter_map(|(tag, close)| self.pending.find(tag).map(|at| (at, tag, close)))
                    .min_by_key(|(at, _, _)| *at);
                if let Some((at, tag, close)) = next {
                    let mut probe = self.code.clone();
                    probe.advance(&self.pending[..at]);
                    if probe.is_quoted() {
                        let literal_end = at + tag.len();
                        let literal = self.pending[..literal_end].to_string();
                        self.pending.drain(..literal_end);
                        self.emit_content(&mut output, literal);
                        continue;
                    }
                    let prefix = self.pending[..at].to_string();
                    self.pending.drain(..at);
                    self.emit_content(&mut output, prefix);
                    let rest = self.pending[tag.len()..].to_string();
                    self.pending = rest;
                    if close.is_none() {
                        self.pending_trim_newline = true;
                    }
                    self.close = close;
                    continue;
                }
            }
            let keep = if final_chunk {
                0
            } else if let Some(close) = self.close {
                trailing_tag(&self.pending, &[close])
            } else {
                trailing_any(&self.pending).max(trailing_fence_chars(&self.pending))
            };
            let safe = self.pending.len() - keep;
            if safe > 0 {
                let piece = self.pending[..safe].to_string();
                self.pending.drain(..safe);
                if self.close.is_some() {
                    output.push(Piece {
                        text: piece,
                        reasoning: true,
                    });
                } else {
                    self.emit_content(&mut output, piece);
                }
            }
            break;
        }
        output
    }
}

fn trailing_tag(text: &str, tags: &[&str]) -> usize {
    tags.iter()
        .filter_map(|tag| {
            (1..tag.len().min(text.len() + 1))
                .rev()
                .find(|length| {
                    text.is_char_boundary(text.len() - *length)
                        && text.ends_with(&tag[..*length])
                })
        })
        .max()
        .unwrap_or(0)
}

fn trailing_any(text: &str) -> usize {
    TAGS.iter()
        .flat_map(|(open, close)| [*open, *close])
        .filter_map(|tag| {
            (1..tag.len().min(text.len() + 1))
                .rev()
                .find(|length| {
                    text.is_char_boundary(text.len() - *length)
                        && text.ends_with(&tag[..*length])
                })
        })
        .max()
        .unwrap_or(0)
}

fn trailing_fence_chars(text: &str) -> usize {
    let bytes = text.as_bytes();
    let Some(&last) = bytes.last() else {
        return 0;
    };
    if last != b'`' && last != b'~' {
        return 0;
    }
    bytes.iter().rev().take_while(|&&b| b == last).count()
}

pub fn strip(text: &str) -> String {
    let mut output = text.to_string();
    for (open, close) in TAGS {
        output = output.replace(open, "").replace(close, "");
    }
    output
}
