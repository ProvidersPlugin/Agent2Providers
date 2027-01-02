//! Trae 流式正文中的文本工具调用截留与还原（状态机入口，零外部正则依赖）。
//!
//! 解决 DeepSeek V4 / V4.1（如 `deepseek-v4.1-flash-1214`）及部分模型在 Trae 上游
//! 将原生工具调用漏进正文流的问题：
//! - DeepSeek DSML 标记（兼容全角 `｜` / 半角 `|`、单双竖线、多余空格及 `calls` / `function_calls` / `tool_calls`）；
//! - Hermes / GLM `<tool_call>...</tool_call>`（JSON 与 `<arg_key>`/`<arg_value>`）及残留闭合尾渣；
//! - Anthropic 风格 `<function_calls><invoke name="...">...</invoke></function_calls>`（仅对允许的工具生效）。
//!
//! 位于 Markdown 代码围栏（```` ``` ```` / `~~~`）、行内反引号或引用块中的示例文本原样放行，
//! 不误拦截普通解释内容；跨分片截断的标签按最小前缀暂存，绝不把半截标记漏到客户端。

use std::collections::HashSet;

use agent2api_wasm_sdk::{Error, Result, Value};

use super::text_tools_parse::{
    attr_value, could_start_known_tag, find_json_object_end, find_tool_call_close,
    parse_attributes, parse_dsml_invoke_body, parse_dsml_tag, parse_flat_tool_call, parse_glm_args,
    parse_tool_call_json, parse_tool_use_body, parse_xml_invoke_body, skip_ws, BlockParse,
    DsmlTagMatch, MAX_XML_HEAD_BYTES,
};

const MAX_HOLD_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct TextToolCall {
    pub name: String,
    pub arguments: Value,
}

#[derive(Default, Debug)]
pub struct PushOutput {
    pub text: String,
    pub calls: Vec<TextToolCall>,
    /// 当前是否正暂存一个已识别到的工具调用块（外层可据此发 SSE keepalive 防超时）。
    pub holding_call: bool,
}

#[derive(Clone, Default)]
struct QuoteState {
    at_line_start: bool,
    fence_char: u8,
    fence_len: usize,
    pending_fence_char: u8,
    pending_fence_len: usize,
    pending_gt: bool,
    in_blockquote: bool,
    inline_tick_len: usize,
    pending_tick_len: usize,
}

impl QuoteState {
    fn new() -> Self {
        Self {
            at_line_start: true,
            ..Default::default()
        }
    }

    fn is_quoted(&self) -> bool {
        self.fence_len >= 3
            || self.inline_tick_len > 0
            || self.in_blockquote
            || (self.fence_len == 0
                && self.pending_fence_char == b'`'
                && self.pending_fence_len > 0)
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
                self.pending_gt = false;
                self.in_blockquote = false;
                self.at_line_start = true;
                continue;
            }
            if byte == b'\r' {
                continue;
            }
            if self.pending_gt {
                self.pending_gt = false;
                if byte == b' ' || byte == b'\t' {
                    self.in_blockquote = true;
                    continue;
                }
            }
            if self.at_line_start {
                if byte == b' ' || byte == b'\t' {
                    continue;
                }
                if self.fence_len == 0 && byte == b'>' {
                    self.pending_gt = true;
                    self.at_line_start = false;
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

fn norm_name(s: &str) -> String {
    s.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

pub struct TextToolParser {
    enabled: bool,
    allowed_exact: HashSet<String>,
    allowed_norm: HashSet<String>,
    buf: String,
    quote: QuoteState,
    after_tag: bool,
    truncated: bool,
}

impl TextToolParser {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            allowed_exact: HashSet::new(),
            allowed_norm: HashSet::new(),
            buf: String::new(),
            quote: QuoteState::new(),
            after_tag: false,
            truncated: false,
        }
    }

    pub fn new<I, S>(allowed: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut allowed_exact = HashSet::new();
        let mut allowed_norm = HashSet::new();
        for item in allowed {
            let name = item.into();
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                allowed_norm.insert(norm_name(trimmed));
                allowed_exact.insert(trimmed.to_string());
            }
        }
        Self {
            enabled: !allowed_exact.is_empty(),
            allowed_exact,
            allowed_norm,
            buf: String::new(),
            quote: QuoteState::new(),
            after_tag: false,
            truncated: false,
        }
    }

    pub fn had_truncated_call(&self) -> bool {
        self.truncated
    }

    fn is_allowed_tool(&self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.allowed_exact.contains(trimmed)
            || self.allowed_norm.contains(&norm_name(trimmed))
    }

    /// 把标签里的大小写/下划线变体映射回会话声明的规范工具名，保证下游精确名匹配生效。
    fn canonical_allowed_name(&self, name: &str) -> Option<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if self.allowed_exact.contains(trimmed) {
            return Some(trimmed.to_string());
        }
        let norm = norm_name(trimmed);
        let mut hits: Vec<&String> = self
            .allowed_exact
            .iter()
            .filter(|candidate| norm_name(candidate) == norm)
            .collect();
        hits.sort();
        hits.first().map(|candidate| (*candidate).clone())
    }

    fn is_quoted_after(&self, prefix: &str) -> bool {
        let mut q = self.quote.clone();
        q.advance(prefix);
        q.is_quoted()
    }

    fn emit_visible(&mut self, out: &mut String, piece: &str) {
        if !piece.is_empty() {
            self.quote.advance(piece);
            out.push_str(piece);
        }
    }

    pub fn push(&mut self, chunk: &str) -> Result<PushOutput> {
        if !self.enabled {
            return Ok(PushOutput {
                text: chunk.to_string(),
                calls: Vec::new(),
                holding_call: false,
            });
        }
        if self.buf.len().saturating_add(chunk.len()) > MAX_HOLD_BYTES {
            return Err(Error::http(502, "Trae 文本工具调用超过受控缓冲大小"));
        }
        self.buf.push_str(chunk);
        self.drain(false)
    }

    pub fn finish(&mut self) -> Result<PushOutput> {
        if !self.enabled {
            return Ok(PushOutput::default());
        }
        self.drain(true)
    }

    fn drain(&mut self, end: bool) -> Result<PushOutput> {
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut holding_call = false;

        'drain: loop {
            if self.buf.is_empty() {
                break;
            }
            if self.after_tag {
                let ws_end = skip_ws(&self.buf, 0);
                if ws_end > 0 {
                    if ws_end == self.buf.len() {
                        if end {
                            self.buf.clear();
                        }
                        break;
                    }
                    if self.buf[ws_end..].starts_with('<') {
                        self.buf.drain(..ws_end);
                    } else {
                        self.after_tag = false;
                    }
                }
            }

            let Some(lt) = self.buf.find('<') else {
                let whole = std::mem::take(&mut self.buf);
                self.after_tag = false;
                self.emit_visible(&mut text, &whole);
                break;
            };

            if lt > 0 {
                let head = self.buf[..lt].to_string();
                let quoted = self.is_quoted_after(&head);
                self.buf.drain(..lt);
                self.after_tag = false;
                self.emit_visible(&mut text, &head);
                if quoted {
                    self.buf.drain(..1);
                    self.emit_visible(&mut text, "<");
                    continue;
                }
            } else if self.quote.is_quoted() {
                self.buf.drain(..1);
                self.emit_visible(&mut text, "<");
                continue;
            }

            // 1) DeepSeek DSML 标签
            match parse_dsml_tag(&self.buf) {
                DsmlTagMatch::Incomplete => {
                    if end {
                        let tail = std::mem::take(&mut self.buf);
                        if tail.contains("DSML") {
                            self.truncated = true;
                        } else {
                            self.emit_visible(&mut text, &tail);
                        }
                    } else {
                        holding_call = self.buf.contains("DSML");
                    }
                    break;
                }
                DsmlTagMatch::Matched {
                    len,
                    closing,
                    kind,
                    attrs,
                } => {
                    if !closing && kind == "invoke" {
                        let parsed_attrs = parse_attributes(attrs);
                        let name = attr_value(&parsed_attrs, "name")
                            .map(str::trim)
                            .unwrap_or("")
                            .to_string();
                        if !name.is_empty() {
                            match parse_dsml_invoke_body(&self.buf[len..], &name, end) {
                                BlockParse::Wait => {
                                    holding_call = true;
                                    break;
                                }
                                BlockParse::Ready { call, consumed } => {
                                    calls.push(call);
                                    self.buf.drain(..len + consumed);
                                    self.after_tag = true;
                                    continue;
                                }
                                BlockParse::Truncated => {
                                    self.truncated = true;
                                    self.buf.clear();
                                    break;
                                }
                            }
                        }
                    }
                    self.buf.drain(..len);
                    self.after_tag = true;
                    continue;
                }
                DsmlTagMatch::None => {}
            }

            // 2) <tool_call> / <toolcall> 及残留闭合标签
            if let Some(close_len) = [
                "</tool_call>",
                "</tool_calls>",
                "</toolcall>",
                "</tool_use>",
                "</tool_search>",
                "</defer_execute_tool>",
            ]
            .iter()
            .find(|t| self.buf.starts_with(*t))
            .map(|t| t.len())
            {
                self.buf.drain(..close_len);
                self.after_tag = true;
                continue;
            }
            if self.buf.starts_with("<tool_call>")
                || self.buf.starts_with("<tool_call ")
                || self.buf.starts_with("<toolcall>")
            {
                let Some(head_end) = self.buf.find('>') else {
                    if !end && self.buf.len() <= MAX_XML_HEAD_BYTES {
                        holding_call = true;
                        break;
                    }
                    self.truncated = true;
                    self.buf.clear();
                    break;
                };
                let open_len = head_end + 1;
                let attrs = if self.buf.starts_with("<tool_call ") {
                    parse_attributes(&self.buf["<tool_call ".len()..head_end])
                } else {
                    Vec::new()
                };
                let named = attr_value(&attrs, "name").map(str::to_string);
                let inner_ws = skip_ws(&self.buf, open_len);
                if inner_ws == self.buf.len() {
                    if !end {
                        holding_call = true;
                        break;
                    }
                    self.buf.clear();
                    self.after_tag = true;
                    break;
                }
                if !matches!(parse_dsml_tag(&self.buf[inner_ws..]), DsmlTagMatch::None) {
                    self.buf.drain(..inner_ws);
                    self.after_tag = true;
                    continue;
                }
                if let Some((close_rel, close_len)) = find_tool_call_close(&self.buf[open_len..]) {
                    let region = &self.buf[open_len..open_len + close_rel];
                    let parsed = if region.contains("<arg_key>") {
                        parse_glm_args(region)
                    } else {
                        parse_tool_call_json(region, named.as_deref())
                    };
                    if let Some(call) = parsed {
                        calls.push(call);
                        self.buf.drain(..open_len + close_rel + close_len);
                        self.after_tag = true;
                        continue;
                    }
                    let head_txt = self.buf[..open_len].to_string();
                    self.buf.drain(..open_len);
                    self.emit_visible(&mut text, &head_txt);
                    continue;
                }
                if !end {
                    holding_call = true;
                    break;
                }
                let region = &self.buf[open_len..];
                if let Some(obj_end) = find_json_object_end(region) {
                    if let Some(call) = parse_tool_call_json(&region[..obj_end], named.as_deref()) {
                        calls.push(call);
                        self.buf.drain(..open_len + obj_end);
                        self.after_tag = true;
                        continue;
                    }
                }
                self.truncated = true;
                self.buf.clear();
                break;
            }

            // 2.5) <tool_use name="X">...</tool_use>（Anthropic XML 属性形态）
            if self.buf.starts_with("<tool_use ") {
                const PREFIX: &str = "<tool_use ";
                let Some(head_rel) = self.buf[PREFIX.len()..].find('>') else {
                    if !end && self.buf.len() <= MAX_XML_HEAD_BYTES {
                        holding_call = true;
                        break;
                    }
                    let one = self.buf[..1].to_string();
                    self.buf.drain(..1);
                    self.emit_visible(&mut text, &one);
                    continue;
                };
                let open_len = PREFIX.len() + head_rel + 1;
                let attrs = parse_attributes(&self.buf[PREFIX.len()..PREFIX.len() + head_rel]);
                let raw_name = attr_value(&attrs, "name").map(str::trim).unwrap_or("");
                if let Some(name) = self.canonical_allowed_name(raw_name) {
                    match parse_tool_use_body(&self.buf[open_len..], &name, end) {
                        BlockParse::Wait => {
                            holding_call = true;
                            break;
                        }
                        BlockParse::Ready { call, consumed } => {
                            calls.push(call);
                            self.buf.drain(..open_len + consumed);
                            self.after_tag = true;
                            continue;
                        }
                        BlockParse::Truncated => {
                            self.truncated = true;
                            self.buf.clear();
                            break;
                        }
                    }
                } else {
                    // 未声明的工具不转成调用，整块原样作为正文保留，避免半截标签漏出。
                    if let Some(close_rel) = self.buf.find("</tool_use>") {
                        let whole_len = close_rel + "</tool_use>".len();
                        let whole = self.buf[..whole_len].to_string();
                        self.buf.drain(..whole_len);
                        self.emit_visible(&mut text, &whole);
                        continue;
                    }
                    if !end {
                        holding_call = true;
                        break;
                    }
                    let whole = std::mem::take(&mut self.buf);
                    self.emit_visible(&mut text, &whole);
                    break;
                }
            }

            // 2.6) 下划线扁平标签 <tool_search>{...}</tool_search> / <defer_execute_tool>{...}</defer_execute_tool>
            const FLAT_TAGS: [(&str, &str, &str); 2] = [
                ("<tool_search>", "</tool_search>", "ToolSearch"),
                ("<defer_execute_tool>", "</defer_execute_tool>", "DeferExecuteTool"),
            ];
            for (open, close, canonical) in FLAT_TAGS {
                if !self.buf.starts_with(open) {
                    continue;
                }
                if !self.is_allowed_tool(canonical) {
                    if let Some(close_rel) = self.buf[open.len()..].find(close) {
                        let whole_len = open.len() + close_rel + close.len();
                        let whole = self.buf[..whole_len].to_string();
                        self.buf.drain(..whole_len);
                        self.emit_visible(&mut text, &whole);
                        continue 'drain;
                    }
                    if !end {
                        holding_call = true;
                        break 'drain;
                    }
                    let whole = std::mem::take(&mut self.buf);
                    self.emit_visible(&mut text, &whole);
                    break 'drain;
                }
                let open_len = open.len();
                if let Some(close_rel) = self.buf[open_len..].find(close) {
                    let region = self.buf[open_len..open_len + close_rel].to_string();
                    if let Some(call) = parse_flat_tool_call(&region, canonical) {
                        calls.push(call);
                        self.buf.drain(..open_len + close_rel + close.len());
                        self.after_tag = true;
                        continue 'drain;
                    }
                    let head_txt = self.buf[..open_len].to_string();
                    self.buf.drain(..open_len);
                    self.emit_visible(&mut text, &head_txt);
                    continue 'drain;
                }
                if !end {
                    holding_call = true;
                    break 'drain;
                }
                let rest = self.buf[open_len..].to_string();
                if let Some(obj_len) = find_json_object_end(&rest) {
                    if let Some(call) = parse_flat_tool_call(&rest[..obj_len], canonical) {
                        calls.push(call);
                        self.buf.drain(..open_len + obj_len);
                        self.after_tag = true;
                        continue 'drain;
                    }
                }
                self.truncated = true;
                self.buf.clear();
                break 'drain;
            }

            // 3) Anthropic / XML <function_calls> 与 <invoke name="...">
            if let Some(wrap_len) = [
                "<function_calls>",
                "</function_calls>",
                "<antml:function_calls>",
                "</antml:function_calls>",
            ]
            .iter()
            .find(|t| self.buf.starts_with(*t))
            .map(|t| t.len())
            {
                let is_open = !self.buf.starts_with("</");
                if is_open {
                    let next_ws = skip_ws(&self.buf, wrap_len);
                    if next_ws == self.buf.len() {
                        if !end {
                            holding_call = true;
                            break;
                        }
                        let head_txt = std::mem::take(&mut self.buf);
                        self.emit_visible(&mut text, &head_txt);
                        break;
                    }
                    let rest = &self.buf[next_ws..];
                    let nested_invoke =
                        rest.starts_with("<invoke ") || rest.starts_with("<antml:invoke ");
                    let nested_tool_use = rest.starts_with("<tool_use ");
                    if could_start_known_tag(rest)
                        && !nested_invoke
                        && !nested_tool_use
                        && !end
                    {
                        holding_call = true;
                        break;
                    }
                    if nested_invoke || nested_tool_use {
                        let inv_prefix = if rest.starts_with("<antml:invoke ") {
                            "<antml:invoke ".len()
                        } else if rest.starts_with("<invoke ") {
                            "<invoke ".len()
                        } else {
                            "<tool_use ".len()
                        };
                        match rest[inv_prefix..].find('>') {
                            None if !end && rest.len() <= MAX_XML_HEAD_BYTES => {
                                holding_call = true;
                                break;
                            }
                            Some(head_rel) => {
                                let attrs =
                                    parse_attributes(&rest[inv_prefix..inv_prefix + head_rel]);
                                let name = attr_value(&attrs, "name").unwrap_or("");
                                if self.is_allowed_tool(name) {
                                    self.buf.drain(..next_ws);
                                    self.after_tag = true;
                                    continue;
                                }
                            }
                            None => {}
                        }
                    }
                    let head_txt = self.buf[..wrap_len].to_string();
                    self.buf.drain(..wrap_len);
                    self.emit_visible(&mut text, &head_txt);
                    continue;
                } else if self.after_tag {
                    self.buf.drain(..wrap_len);
                    continue;
                }
            }

            if self.buf.starts_with("<invoke ") || self.buf.starts_with("<antml:invoke ") {
                let prefix_len = if self.buf.starts_with("<antml:invoke ") {
                    "<antml:invoke ".len()
                } else {
                    "<invoke ".len()
                };
                let Some(head_rel) = self.buf[prefix_len..].find('>') else {
                    if !end && self.buf.len() <= MAX_XML_HEAD_BYTES {
                        holding_call = true;
                        break;
                    }
                    let one = self.buf[..1].to_string();
                    self.buf.drain(..1);
                    self.emit_visible(&mut text, &one);
                    continue;
                };
                let open_len = prefix_len + head_rel + 1;
                let attrs = parse_attributes(&self.buf[prefix_len..prefix_len + head_rel]);
                let name = attr_value(&attrs, "name")
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                if self.is_allowed_tool(&name) {
                    match parse_xml_invoke_body(&self.buf[open_len..], &name, end) {
                        BlockParse::Wait => {
                            holding_call = true;
                            break;
                        }
                        BlockParse::Ready { call, consumed } => {
                            calls.push(call);
                            self.buf.drain(..open_len + consumed);
                            self.after_tag = true;
                            continue;
                        }
                        BlockParse::Truncated => {
                            self.truncated = true;
                            self.buf.clear();
                            break;
                        }
                    }
                }
            }

            if !end && could_start_known_tag(&self.buf) {
                break;
            }

            self.buf.drain(..1);
            self.emit_visible(&mut text, "<");
        }

        Ok(PushOutput {
            text,
            calls,
            holding_call,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent2api_wasm_sdk::json;

    fn run_chunks(input: &str, allowed: &[&str], step: usize) -> (String, Vec<TextToolCall>, bool) {
        let mut parser = TextToolParser::new(allowed.iter().copied());
        let mut text = String::new();
        let mut calls = Vec::new();
        if step == 0 {
            let out = parser.push(input).unwrap();
            text.push_str(&out.text);
            calls.extend(out.calls);
        } else {
            let chars: Vec<char> = input.chars().collect();
            for chunk in chars.chunks(step) {
                let piece: String = chunk.iter().collect();
                let out = parser.push(&piece).unwrap();
                text.push_str(&out.text);
                calls.extend(out.calls);
            }
        }
        let tail = parser.finish().unwrap();
        text.push_str(&tail.text);
        calls.extend(tail.calls);
        (text, calls, parser.had_truncated_call())
    }

    #[test]
    fn parses_dsml_tool_search_fullwidth_and_ascii_pipes_across_arbitrary_splits() {
        let samples = [
            r#"<｜｜DSML｜｜ calls> <｜｜DSML｜｜ invoke name="ToolSearch"> <｜｜DSML｜｜ parameter name="tool_names" string="false">["pwsh", "mcp__mem0__mem0_search", "read", "write", "edit"]</｜｜DSML｜｜ parameter> </｜｜DSML｜｜ invoke> </｜｜DSML｜｜ calls>"#,
            r#"< | | DSML | | calls> < | | DSML | | invoke name="ToolSearch"> < | | DSML | | parameter name="tool_names" string="false">["pwsh", "mcp__mem0__mem0_search", "read", "write", "edit"]</ | | DSML | | parameter> </ | | DSML | | invoke> </ | | DSML | | calls>"#,
            "<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"ToolSearch\">\n<｜DSML｜parameter name=\"tool_names\" string=\"false\">[\"pwsh\", \"mcp__mem0__mem0_search\", \"read\", \"write\", \"edit\"]</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜function_calls>",
        ];
        for sample in samples {
            for step in [0, 1, 2, 5, 13] {
                let (text, calls, trunc) =
                    run_chunks(sample, &["ToolSearch", "DeferExecuteTool", "pwsh"], step);
                assert!(!trunc, "step={step}");
                assert_eq!(text, "", "step={step} 不应泄漏任何 DSML 或空白");
                assert_eq!(calls.len(), 1, "step={step}");
                assert_eq!(calls[0].name, "ToolSearch");
                assert_eq!(
                    calls[0].arguments,
                    json!({ "tool_names": ["pwsh", "mcp__mem0__mem0_search", "read", "write", "edit"] })
                );
            }
        }
    }

    #[test]
    fn parses_parallel_dsml_defer_execute_and_preserves_leading_prose() {
        let input = concat!(
            "我先查看这两个文件。\n",
            "<｜｜DSML｜｜ calls>",
            "<｜｜DSML｜｜ invoke name=\"DeferExecuteTool\">",
            "<｜｜DSML｜｜ parameter name=\"toolName\" string=\"true\">read</｜｜DSML｜｜ parameter>",
            "<｜｜DSML｜｜ parameter name=\"params\" string=\"false\">{\"path\":\"a.rs\"}</｜｜DSML｜｜ parameter>",
            "</｜｜DSML｜｜ invoke>",
            "<｜｜DSML｜｜ invoke name=\"DeferExecuteTool\">",
            "<｜｜DSML｜｜ parameter name=\"toolName\" string=\"true\">write</｜｜DSML｜｜ parameter>",
            "<｜｜DSML｜｜ parameter name=\"params\" string=\"false\">{\"path\":\"b.html\",\"content\":\"<div>a < b</div>\"}</｜｜DSML｜｜ parameter>",
            "</｜｜DSML｜｜ invoke>",
            "</｜｜DSML｜｜ calls>"
        );
        for step in [0, 1, 3, 9] {
            let (text, calls, trunc) =
                run_chunks(input, &["ToolSearch", "DeferExecuteTool", "read", "write"], step);
            assert!(!trunc);
            assert_eq!(text, "我先查看这两个文件。\n");
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].name, "DeferExecuteTool");
            assert_eq!(
                calls[0].arguments,
                json!({ "toolName": "read", "params": { "path": "a.rs" } })
            );
            assert_eq!(calls[1].name, "DeferExecuteTool");
            assert_eq!(
                calls[1].arguments,
                json!({ "toolName": "write", "params": { "path": "b.html", "content": "<div>a < b</div>" } })
            );
        }
    }

    #[test]
    fn preserves_dsml_and_xml_examples_inside_code_fences_and_backticks() {
        let sample_call = r#"<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name="ToolSearch"><｜｜DSML｜｜ parameter name="tool_names" string="false">["read"]</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>"#;
        for doc in [
            format!("示例：\n```xml\n{sample_call}\n```\n结束。"),
            format!("行内 `{sample_call}` 说明。"),
            format!("引用：\n> {sample_call}\n完成。"),
        ] {
            for step in [0, 1, 7] {
                let (text, calls, trunc) = run_chunks(&doc, &["ToolSearch", "read"], step);
                assert!(!trunc);
                assert!(calls.is_empty(), "代码块/引用内不应误解析为调用: {doc}");
                assert_eq!(text, doc);
            }
        }
    }

    #[test]
    fn parses_tool_call_json_and_strips_stray_closers() {
        let json_call = "先执行命令。\n<tool_call>{\"name\":\"pwsh\",\"arguments\":{\"command\":\"ls\"}}</tool_call>";
        for step in [0, 1, 4] {
            let (text, calls, trunc) = run_chunks(json_call, &["pwsh"], step);
            assert!(!trunc);
            assert_eq!(text, "先执行命令。\n");
            assert_eq!(
                calls,
                vec![TextToolCall {
                    name: "pwsh".into(),
                    arguments: json!({"command": "ls"})
                }]
            );
        }

        let stray = "</｜｜DSML｜｜ calls>";
        for step in [0, 1, 3] {
            let (text, calls, trunc) = run_chunks(stray, &["pwsh"], step);
            assert!(!trunc);
            assert_eq!(text, "");
            assert!(calls.is_empty());
        }
    }
}
