//! 流式正文中的文本工具调用截留与还原（状态机入口，零外部正则依赖）。
//!
//! 解决部分模型将原生工具调用漏进正文流的问题：
//! - DeepSeek DSML 标记（兼容全角 `｜` / 半角 `|`、单双竖线、多余空格及 `calls` / `function_calls` / `tool_calls`）；
//! - Hermes / GLM `<tool_call>...</tool_call>`（JSON 与 `<arg_key>`/`<arg_value>`）及残留闭合尾渣；
//! - Anthropic 风格 `<function_calls><invoke name="...">...</invoke></function_calls>`（仅对允许的工具生效）；
//! - 通用 `<tool_use ...>...</tool_use>`（白名单强门控，支持 JSON 与 `<parameter>` 载荷及自闭合）；
//! - 门控元工具扁平标签 `<tool_search>` / `<ToolSearch>` 与 `<defer_execute_tool>` / `<DeferExecuteTool>`。
//!
//! 位于 Markdown 代码围栏（```` ``` ```` / `~~~`）、行内反引号或引用块中的示例文本原样放行，
//! 不误拦截普通解释内容；跨分片截断的标签按最小前缀暂存，绝不把半截标记漏到客户端。

use std::collections::{HashMap, HashSet};

use crate::{json, Error, Result, Value};

use crate::text_tools_parse::{
    attr_value, could_start_known_tag, could_start_known_tag_with_flat, find_json_object_end,
    find_tool_call_close, parse_attributes, parse_dsml_invoke_body, parse_dsml_tag,
    parse_glm_args, parse_tool_call_json, parse_xml_invoke_body, skip_ws, BlockParse,
    DsmlTagMatch, MAX_XML_HEAD_BYTES,
};
use crate::text_tools_xml::{
    match_stray_xml_close, parse_flat_meta_open, parse_named_xml_body, parse_tool_use_open,
    parse_unnamed_tool_use_body, FlatMetaTag, FlatOpenTagMatch, XmlBodyParse, XmlOpenTagMatch,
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

pub(crate) fn norm_name(s: &str) -> String {
    s.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

pub struct TextToolParser {
    enabled: bool,
    allowed_exact: HashSet<String>,
    canonical_by_norm: HashMap<String, String>,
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
            canonical_by_norm: HashMap::new(),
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
        let mut canonical_by_norm = HashMap::new();
        for item in allowed {
            let name = item.into();
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                canonical_by_norm
                    .entry(norm_name(trimmed))
                    .or_insert_with(|| trimmed.to_string());
                allowed_exact.insert(trimmed.to_string());
            }
        }
        Self {
            enabled: !allowed_exact.is_empty(),
            allowed_exact,
            canonical_by_norm,
            buf: String::new(),
            quote: QuoteState::new(),
            after_tag: false,
            truncated: false,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn disable(&mut self) {
        self.enabled = false;
        self.buf.clear();
        self.after_tag = false;
    }

    pub fn is_buffering(&self) -> bool {
        !self.buf.is_empty() || self.after_tag
    }

    pub fn is_idle(&self) -> bool {
        !self.enabled || (self.buf.is_empty() && !self.after_tag && !self.quote.is_quoted())
    }

    pub fn had_truncated_call(&self) -> bool {
        self.truncated
    }

    /// 按白名单还原工具标准名：精确命中返回原名，归一化命中返回注册标准名，未命中返回 `None`。
    pub fn canonical_name(&self, name: &str) -> Option<&str> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(exact) = self.allowed_exact.get(trimmed) {
            return Some(exact.as_str());
        }
        self.canonical_by_norm
            .get(&norm_name(trimmed))
            .map(String::as_str)
    }

    fn is_allowed_tool(&self, name: &str) -> bool {
        self.canonical_name(name).is_some()
    }

    fn canonicalize_call(&self, mut call: TextToolCall) -> TextToolCall {
        if let Some(canonical) = self.canonical_name(&call.name) {
            call.name = canonical.to_string();
        }
        call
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

    fn emit_buf_prefix(&mut self, out: &mut String, len: usize) {
        let prefix = self.buf[..len].to_string();
        self.buf.drain(..len);
        self.after_tag = false;
        self.emit_visible(out, &prefix);
    }

    /// 处理 `XmlBodyParse` 状态，返回 `true` 表示继续主循环，`false` 表示跳出循环。
    fn apply_xml_body_parse(
        &mut self,
        open_len: usize,
        parsed: XmlBodyParse,
        text: &mut String,
        calls: &mut Vec<TextToolCall>,
        holding_call: &mut bool,
    ) -> bool {
        match parsed {
            XmlBodyParse::Wait => {
                *holding_call = true;
                false
            }
            XmlBodyParse::Ready { call, consumed } => {
                calls.push(call);
                self.buf.drain(..open_len + consumed);
                self.after_tag = true;
                true
            }
            XmlBodyParse::NotAToolCall => {
                self.emit_buf_prefix(text, open_len);
                true
            }
            XmlBodyParse::RejectedWhole { consumed } => {
                self.emit_buf_prefix(text, open_len + consumed);
                true
            }
            XmlBodyParse::Truncated => {
                self.truncated = true;
                self.buf.clear();
                false
            }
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
            return Err(Error::http(502, "文本工具调用超过受控缓冲大小"));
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
        let allow_tool_search = self.is_allowed_tool(FlatMetaTag::ToolSearch.canonical_lookup_name());
        let allow_defer_execute =
            self.is_allowed_tool(FlatMetaTag::DeferExecuteTool.canonical_lookup_name());

        loop {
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
                                    calls.push(self.canonicalize_call(call));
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
            if let Some(close_len) = ["</tool_call>", "</tool_calls>", "</toolcall>"]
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
                        calls.push(self.canonicalize_call(call));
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
                        calls.push(self.canonicalize_call(call));
                        self.buf.drain(..open_len + obj_end);
                        self.after_tag = true;
                        continue;
                    }
                }
                self.truncated = true;
                self.buf.clear();
                break;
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
                    if could_start_known_tag(rest)
                        && !rest.starts_with("<invoke ")
                        && !rest.starts_with("<antml:invoke ")
                        && !end
                    {
                        holding_call = true;
                        break;
                    }
                    if rest.starts_with("<invoke ") || rest.starts_with("<antml:invoke ") {
                        let inv_prefix = if rest.starts_with("<antml:invoke ") {
                            "<antml:invoke ".len()
                        } else {
                            "<invoke ".len()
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
                if let Some(canonical) = self.canonical_name(&name).map(str::to_string) {
                    match parse_xml_invoke_body(&self.buf[open_len..], &canonical, end) {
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

            // 4) 紧跟标签/工具调用后的孤立闭合尾渣清理
            if self.after_tag {
                if let Some(close_len) =
                    match_stray_xml_close(&self.buf, allow_tool_search, allow_defer_execute)
                {
                    self.buf.drain(..close_len);
                    continue;
                }
            }

            // 5) 通用 <tool_use ...>...</tool_use> 解析（严格白名单门控）
            match parse_tool_use_open(&self.buf) {
                XmlOpenTagMatch::Incomplete => {
                    if !end {
                        break;
                    }
                }
                XmlOpenTagMatch::Matched {
                    len: open_len,
                    attrs_raw,
                    self_closing,
                } => {
                    let attrs = parse_attributes(attrs_raw);
                    let raw_name = attr_value(&attrs, "name").map(str::to_string);
                    match raw_name {
                        Some(name_val) => {
                            let Some(canonical) =
                                self.canonical_name(&name_val).map(str::to_string)
                            else {
                                self.emit_buf_prefix(&mut text, open_len);
                                continue;
                            };
                            if self_closing {
                                calls.push(TextToolCall {
                                    name: canonical,
                                    arguments: json!({}),
                                });
                                self.buf.drain(..open_len);
                                self.after_tag = true;
                                continue;
                            }
                            let parsed = parse_named_xml_body(
                                &self.buf[open_len..],
                                &canonical,
                                &["tool_use"],
                                end,
                            );
                            if self.apply_xml_body_parse(
                                open_len,
                                parsed,
                                &mut text,
                                &mut calls,
                                &mut holding_call,
                            ) {
                                continue;
                            }
                            break;
                        }
                        None => {
                            if self_closing {
                                self.emit_buf_prefix(&mut text, open_len);
                                continue;
                            }
                            let parsed = parse_unnamed_tool_use_body(
                                &self.buf[open_len..],
                                |name| self.canonical_name(name).map(str::to_string),
                                end,
                            );
                            if self.apply_xml_body_parse(
                                open_len,
                                parsed,
                                &mut text,
                                &mut calls,
                                &mut holding_call,
                            ) {
                                continue;
                            }
                            break;
                        }
                    }
                }
                XmlOpenTagMatch::None => {}
            }

            // 6) 门控扁平元工具标签 <tool_search> / <defer_execute_tool>（含大小写/驼峰变体）
            match parse_flat_meta_open(&self.buf, allow_tool_search, allow_defer_execute) {
                FlatOpenTagMatch::Incomplete => {
                    if !end {
                        break;
                    }
                }
                FlatOpenTagMatch::Matched { tag, len: open_len } => {
                    if let Some(canonical) = self
                        .canonical_name(tag.canonical_lookup_name())
                        .map(str::to_string)
                    {
                        let parsed = parse_named_xml_body(
                            &self.buf[open_len..],
                            &canonical,
                            tag.tag_names(),
                            end,
                        );
                        if self.apply_xml_body_parse(
                            open_len,
                            parsed,
                            &mut text,
                            &mut calls,
                            &mut holding_call,
                        ) {
                            continue;
                        }
                        break;
                    }
                }
                FlatOpenTagMatch::None => {}
            }

            if !end
                && could_start_known_tag_with_flat(
                    &self.buf,
                    allow_tool_search,
                    allow_defer_execute,
                )
            {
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
#[path = "text_tools_tests.rs"]
mod tests;
