//! XML `<tool_use>` 与门控元工具扁平标签（`<tool_search>` / `<defer_execute_tool>`）解析器。
//!
//! 职责边界：
//! - 大小写不敏感匹配 `<tool_use ...>`（支持多属性、单双引号、换行、自闭合、空体及无 `name` JSON 载荷）；
//! - 仅在调用方明确允许 `ToolSearch` / `DeferExecuteTool` 时，激活对应的扁平标签（含大小写与驼峰变体）；
//! - 顺序扫描 `<parameter>` / `<antml:parameter>` 或使用括号配平扫描 JSON 对象，
//!   防止参数正文或字符串中出现 `</tool_use>` / `</defer_execute_tool>` 时提前截断；
//! - 跳过开标签与空白后若首个非空字符不合法，立即返回 `NotAToolCall` 回退为普通正文，避免卡流。

use crate::text_tools::{norm_name, TextToolCall};
use crate::text_tools_parse::{
    attr_value, decode_param_value, find_json_object_end, parse_attributes, parse_tool_call_json,
    skip_ws, MAX_XML_HEAD_BYTES,
};
use crate::{json, Value};

const MAX_CLOSE_TAG_WS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlatMetaTag {
    ToolSearch,
    DeferExecuteTool,
}

impl FlatMetaTag {
    pub fn canonical_lookup_name(self) -> &'static str {
        match self {
            Self::ToolSearch => "ToolSearch",
            Self::DeferExecuteTool => "DeferExecuteTool",
        }
    }

    pub fn tag_names(self) -> &'static [&'static str] {
        match self {
            Self::ToolSearch => &["tool_search", "toolsearch"],
            Self::DeferExecuteTool => &["defer_execute_tool", "deferexecutetool"],
        }
    }
}

pub enum XmlOpenTagMatch<'a> {
    None,
    Incomplete,
    Matched {
        len: usize,
        attrs_raw: &'a str,
        self_closing: bool,
    },
}

pub enum FlatOpenTagMatch {
    None,
    Incomplete,
    Matched { tag: FlatMetaTag, len: usize },
}

pub enum XmlBodyParse {
    Wait,
    NotAToolCall,
    Ready { call: TextToolCall, consumed: usize },
    RejectedWhole { consumed: usize },
    Truncated,
}

enum ParamOpenMatch<'a> {
    None,
    Incomplete,
    Matched {
        len: usize,
        attrs_raw: &'a str,
        is_antml: bool,
        self_closing: bool,
    },
}

enum PartialJsonName {
    Found(String),
    Pending,
    Absent,
}

fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn is_ascii_prefix_ci(tail: &str, target: &str) -> bool {
    !tail.is_empty()
        && tail.len() <= target.len()
        && target.as_bytes()[..tail.len()].eq_ignore_ascii_case(tail.as_bytes())
}

/// 在引号感知下查找开标签结尾 `>`（从 `start` 处开始扫描），遇到引号外 `<` 则判定非法。
fn scan_xml_head_end(s: &str, start: usize) -> Option<Result<usize, ()>> {
    let mut in_quote: Option<u8> = None;
    for (rel, b) in s[start..].bytes().enumerate() {
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'<' => return Some(Err(())),
            b'>' => return Some(Ok(start + rel)),
            _ => {}
        }
    }
    None
}

/// 匹配开标签 `<tool_use`（大小写不敏感），支持任意属性顺序、单双引号、换行及自闭合 `/>`。
pub fn parse_tool_use_open(s: &str) -> XmlOpenTagMatch<'_> {
    const TAG: &str = "<tool_use";
    if !s.starts_with('<') {
        return XmlOpenTagMatch::None;
    }
    if s.len() < TAG.len() {
        return if is_ascii_prefix_ci(s, TAG) {
            XmlOpenTagMatch::Incomplete
        } else {
            XmlOpenTagMatch::None
        };
    }
    if !starts_with_ascii_ci(s, TAG) {
        return XmlOpenTagMatch::None;
    }
    if s.len() == TAG.len() {
        return XmlOpenTagMatch::Incomplete;
    }
    let next = s.as_bytes()[TAG.len()];
    if next == b'>' {
        return XmlOpenTagMatch::Matched {
            len: TAG.len() + 1,
            attrs_raw: "",
            self_closing: false,
        };
    }
    if next == b'/' {
        if s.len() == TAG.len() + 1 {
            return XmlOpenTagMatch::Incomplete;
        }
        return if s.as_bytes()[TAG.len() + 1] == b'>' {
            XmlOpenTagMatch::Matched {
                len: TAG.len() + 2,
                attrs_raw: "",
                self_closing: true,
            }
        } else {
            XmlOpenTagMatch::None
        };
    }
    if !next.is_ascii_whitespace() {
        return XmlOpenTagMatch::None;
    }
    match scan_xml_head_end(s, TAG.len()) {
        Some(Ok(head_end)) => {
            let raw = &s[TAG.len()..head_end];
            let trimmed_end = raw.trim_end();
            if let Some(before_slash) = trimmed_end.strip_suffix('/') {
                XmlOpenTagMatch::Matched {
                    len: head_end + 1,
                    attrs_raw: before_slash,
                    self_closing: true,
                }
            } else {
                XmlOpenTagMatch::Matched {
                    len: head_end + 1,
                    attrs_raw: raw,
                    self_closing: false,
                }
            }
        }
        Some(Err(())) => XmlOpenTagMatch::None,
        None => {
            if s.len() <= MAX_XML_HEAD_BYTES {
                XmlOpenTagMatch::Incomplete
            } else {
                XmlOpenTagMatch::None
            }
        }
    }
}

/// 匹配受白名单门控的 `<tool_search>` / `<ToolSearch>` / `<defer_execute_tool>` / `<DeferExecuteTool>` 开标签。
pub fn parse_flat_meta_open(
    s: &str,
    allow_tool_search: bool,
    allow_defer_execute: bool,
) -> FlatOpenTagMatch {
    if (!allow_tool_search && !allow_defer_execute) || !s.starts_with('<') {
        return FlatOpenTagMatch::None;
    }
    let mut candidates = [(FlatMetaTag::ToolSearch, ""); 4];
    let mut count = 0usize;
    if allow_tool_search {
        for &name in FlatMetaTag::ToolSearch.tag_names() {
            candidates[count] = (FlatMetaTag::ToolSearch, name);
            count += 1;
        }
    }
    if allow_defer_execute {
        for &name in FlatMetaTag::DeferExecuteTool.tag_names() {
            candidates[count] = (FlatMetaTag::DeferExecuteTool, name);
            count += 1;
        }
    }

    let mut any_incomplete = false;
    for &(tag, name) in &candidates[..count] {
        let name_end = 1 + name.len();
        if s.len() < name_end {
            if s.len() == 1 || name.as_bytes()[..s.len() - 1].eq_ignore_ascii_case(&s.as_bytes()[1..])
            {
                any_incomplete = true;
            }
            continue;
        }
        if !s.as_bytes()[1..name_end].eq_ignore_ascii_case(name.as_bytes()) {
            continue;
        }
        if s.len() == name_end {
            return FlatOpenTagMatch::Incomplete;
        }
        let next = s.as_bytes()[name_end];
        if next == b'>' {
            return FlatOpenTagMatch::Matched {
                tag,
                len: name_end + 1,
            };
        }
        if next.is_ascii_whitespace() {
            match scan_xml_head_end(s, name_end) {
                Some(Ok(head_end)) => {
                    if s[name_end..head_end].trim_end().ends_with('/') {
                        return FlatOpenTagMatch::None;
                    }
                    return FlatOpenTagMatch::Matched {
                        tag,
                        len: head_end + 1,
                    };
                }
                Some(Err(())) => return FlatOpenTagMatch::None,
                None => {
                    return if s.len() <= MAX_XML_HEAD_BYTES {
                        FlatOpenTagMatch::Incomplete
                    } else {
                        FlatOpenTagMatch::None
                    };
                }
            }
        }
    }

    if any_incomplete {
        FlatOpenTagMatch::Incomplete
    } else {
        FlatOpenTagMatch::None
    }
}

/// 大小写不敏感匹配闭合标签 `</{tag_name}>`（允许 `>` 前存在空白）。
pub fn match_xml_close_tag(s: &str, tag_name: &str) -> Option<usize> {
    let prefix_len = 2 + tag_name.len();
    if s.len() <= prefix_len || !s.starts_with("</") {
        return None;
    }
    if !s.as_bytes()[2..prefix_len].eq_ignore_ascii_case(tag_name.as_bytes()) {
        return None;
    }
    let after_ws = skip_ws(s, prefix_len);
    if after_ws.saturating_sub(prefix_len) > MAX_CLOSE_TAG_WS {
        return None;
    }
    if after_ws < s.len() && s.as_bytes()[after_ws] == b'>' {
        Some(after_ws + 1)
    } else {
        None
    }
}

fn match_any_xml_close(s: &str, close_names: &[&str]) -> Option<usize> {
    for &name in close_names {
        if let Some(len) = match_xml_close_tag(s, name) {
            return Some(len);
        }
    }
    None
}

/// 判断 `tail` 是否是 `</{tag_name}>` 的未闭合真前缀（已包含 `>` 时返回 `false`，避免卡流）。
fn could_start_close_tag(tail: &str, tag_name: &str) -> bool {
    if !tail.starts_with('<') || tail.contains('>') {
        return false;
    }
    if tail == "<" || tail == "</" {
        return true;
    }
    if !tail.starts_with("</") {
        return false;
    }
    let rest = &tail[2..];
    if rest.len() <= tag_name.len() {
        return tag_name.as_bytes()[..rest.len()].eq_ignore_ascii_case(rest.as_bytes());
    }
    if !rest.as_bytes()[..tag_name.len()].eq_ignore_ascii_case(tag_name.as_bytes()) {
        return false;
    }
    let trailing = &rest[tag_name.len()..];
    trailing.len() <= MAX_CLOSE_TAG_WS && trailing.bytes().all(|b| b.is_ascii_whitespace())
}

fn could_start_any_close_tag(tail: &str, close_names: &[&str]) -> bool {
    close_names.iter().any(|name| could_start_close_tag(tail, name))
}

/// 匹配紧跟工具调用之后的孤立闭合尾渣（`</tool_use>` 及门控开启时的 `</tool_search>` / `</defer_execute_tool>`）。
pub fn match_stray_xml_close(
    s: &str,
    allow_tool_search: bool,
    allow_defer_execute: bool,
) -> Option<usize> {
    if let Some(len) = match_xml_close_tag(s, "tool_use") {
        return Some(len);
    }
    if allow_tool_search {
        if let Some(len) = match_any_xml_close(s, FlatMetaTag::ToolSearch.tag_names()) {
            return Some(len);
        }
    }
    if allow_defer_execute {
        if let Some(len) = match_any_xml_close(s, FlatMetaTag::DeferExecuteTool.tag_names()) {
            return Some(len);
        }
    }
    None
}

/// 流式前缀探测：判断 `tail` 是否可能演化为 `<tool_use>` / `</tool_use>` 或门控开启的扁平元工具开闭标签。
pub fn could_start_xml_or_flat_tag(
    tail: &str,
    allow_tool_search: bool,
    allow_defer_execute: bool,
) -> bool {
    if !tail.starts_with('<') {
        return false;
    }
    if matches!(parse_tool_use_open(tail), XmlOpenTagMatch::Incomplete)
        || could_start_close_tag(tail, "tool_use")
    {
        return true;
    }
    if allow_tool_search || allow_defer_execute {
        if matches!(
            parse_flat_meta_open(tail, allow_tool_search, allow_defer_execute),
            FlatOpenTagMatch::Incomplete
        ) {
            return true;
        }
        if allow_tool_search
            && could_start_any_close_tag(tail, FlatMetaTag::ToolSearch.tag_names())
        {
            return true;
        }
        if allow_defer_execute
            && could_start_any_close_tag(tail, FlatMetaTag::DeferExecuteTool.tag_names())
        {
            return true;
        }
    }
    false
}

fn parse_param_open(s: &str) -> ParamOpenMatch<'_> {
    const TAGS: [(&str, bool); 2] = [("<parameter", false), ("<antml:parameter", true)];
    if !s.starts_with('<') {
        return ParamOpenMatch::None;
    }
    let mut any_incomplete = false;
    for (tag, is_antml) in TAGS {
        if s.len() < tag.len() {
            if is_ascii_prefix_ci(s, tag) {
                any_incomplete = true;
            }
            continue;
        }
        if !starts_with_ascii_ci(s, tag) {
            continue;
        }
        if s.len() == tag.len() {
            return ParamOpenMatch::Incomplete;
        }
        let next = s.as_bytes()[tag.len()];
        if next == b'>' {
            return ParamOpenMatch::Matched {
                len: tag.len() + 1,
                attrs_raw: "",
                is_antml,
                self_closing: false,
            };
        }
        if next == b'/' {
            if s.len() == tag.len() + 1 {
                return ParamOpenMatch::Incomplete;
            }
            return if s.as_bytes()[tag.len() + 1] == b'>' {
                ParamOpenMatch::Matched {
                    len: tag.len() + 2,
                    attrs_raw: "",
                    is_antml,
                    self_closing: true,
                }
            } else {
                ParamOpenMatch::None
            };
        }
        if !next.is_ascii_whitespace() {
            continue;
        }
        return match scan_xml_head_end(s, tag.len()) {
            Some(Ok(head_end)) => {
                let raw = &s[tag.len()..head_end];
                let trimmed_end = raw.trim_end();
                if let Some(before_slash) = trimmed_end.strip_suffix('/') {
                    ParamOpenMatch::Matched {
                        len: head_end + 1,
                        attrs_raw: before_slash,
                        is_antml,
                        self_closing: true,
                    }
                } else {
                    ParamOpenMatch::Matched {
                        len: head_end + 1,
                        attrs_raw: raw,
                        is_antml,
                        self_closing: false,
                    }
                }
            }
            Some(Err(())) => ParamOpenMatch::None,
            None => {
                if s.len() <= MAX_XML_HEAD_BYTES {
                    ParamOpenMatch::Incomplete
                } else {
                    ParamOpenMatch::None
                }
            }
        };
    }
    if any_incomplete {
        ParamOpenMatch::Incomplete
    } else {
        ParamOpenMatch::None
    }
}

fn find_xml_close_tag(s: &str, tag_name: &str) -> Option<(usize, usize)> {
    let mut pos = 0;
    while pos < s.len() {
        let rel = s[pos..].find('<')?;
        let at = pos + rel;
        if let Some(close_len) = match_xml_close_tag(&s[at..], tag_name) {
            return Some((at, close_len));
        }
        pos = at + 1;
    }
    None
}

fn parse_named_json_arguments(raw: &str, canonical_name: &str) -> Option<Value> {
    let val = serde_json::from_str::<Value>(raw.trim()).ok()?;
    let obj = val.as_object()?;
    if let Some(inner_name) = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let is_envelope_key = |k: &str| {
            matches!(
                k,
                "name" | "arguments" | "parameters" | "params" | "args" | "id" | "type"
            )
        };
        if norm_name(inner_name) == norm_name(canonical_name)
            && obj.keys().all(|k| is_envelope_key(k))
        {
            let args_val = obj
                .get("arguments")
                .or_else(|| obj.get("parameters"))
                .or_else(|| obj.get("params"))
                .or_else(|| obj.get("args"));
            let arguments = match args_val {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({})),
                Some(Value::Object(m)) => Value::Object(m.clone()),
                _ => json!({}),
            };
            return Some(arguments);
        }
    }
    Some(Value::Object(obj.clone()))
}

fn looks_like_json_object_start(body: &str, brace_pos: usize) -> bool {
    let after = skip_ws(body, brace_pos + 1);
    after >= body.len() || matches!(body.as_bytes()[after], b'"' | b'}')
}

/// 顺序解析 `<parameter ...>...</parameter>`（兼容 `<antml:parameter`）直至遇到外层闭合标签。
fn parse_xml_param_body(
    body: &str,
    canonical_name: &str,
    close_names: &[&str],
    end: bool,
) -> XmlBodyParse {
    let mut args = serde_json::Map::new();
    let mut pos = 0;

    loop {
        pos = skip_ws(body, pos);
        if pos == body.len() {
            return if end {
                XmlBodyParse::Truncated
            } else {
                XmlBodyParse::Wait
            };
        }
        let rem = &body[pos..];
        if let Some(close_len) = match_any_xml_close(rem, close_names) {
            return XmlBodyParse::Ready {
                call: TextToolCall {
                    name: canonical_name.to_string(),
                    arguments: Value::Object(args),
                },
                consumed: pos + close_len,
            };
        }
        if !end && could_start_any_close_tag(rem, close_names) {
            return XmlBodyParse::Wait;
        }
        match parse_param_open(rem) {
            ParamOpenMatch::Incomplete => {
                return if end {
                    XmlBodyParse::Truncated
                } else {
                    XmlBodyParse::Wait
                };
            }
            ParamOpenMatch::Matched {
                len,
                attrs_raw,
                is_antml,
                self_closing,
            } => {
                let attrs = parse_attributes(attrs_raw);
                let param_name = attr_value(&attrs, "name")
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                let string_attr = attr_value(&attrs, "string");
                if self_closing {
                    if !param_name.is_empty() {
                        args.insert(param_name, Value::String(String::new()));
                    }
                    pos += len;
                    continue;
                }
                let close_tag = if is_antml {
                    "antml:parameter"
                } else {
                    "parameter"
                };
                let val_start = pos + len;
                let Some((val_rel, close_len)) = find_xml_close_tag(&body[val_start..], close_tag)
                else {
                    return if end {
                        XmlBodyParse::Truncated
                    } else {
                        XmlBodyParse::Wait
                    };
                };
                if !param_name.is_empty() {
                    let raw_val = &body[val_start..val_start + val_rel];
                    args.insert(param_name, decode_param_value(raw_val, string_attr));
                }
                pos = val_start + val_rel + close_len;
            }
            ParamOpenMatch::None => return XmlBodyParse::NotAToolCall,
        }
    }
}

/// 解析已明确工具名的标签体（`<tool_use name="...">`、`<tool_search>`、`<defer_execute_tool>`）。
pub fn parse_named_xml_body(
    body: &str,
    canonical_name: &str,
    close_names: &[&str],
    end: bool,
) -> XmlBodyParse {
    let ws = skip_ws(body, 0);
    if ws == body.len() {
        return if end {
            XmlBodyParse::Truncated
        } else {
            XmlBodyParse::Wait
        };
    }
    match body.as_bytes()[ws] {
        b'{' => {
            if !looks_like_json_object_start(body, ws) {
                return XmlBodyParse::NotAToolCall;
            }
            let Some(obj_end_rel) = find_json_object_end(&body[ws..]) else {
                return if end {
                    XmlBodyParse::Truncated
                } else {
                    XmlBodyParse::Wait
                };
            };
            let after_json = ws + obj_end_rel;
            let json_raw = &body[ws..after_json];
            let close_ws = skip_ws(body, after_json);
            let consumed = if close_ws == body.len() {
                if !end {
                    return XmlBodyParse::Wait;
                }
                after_json
            } else if let Some(close_len) = match_any_xml_close(&body[close_ws..], close_names) {
                close_ws + close_len
            } else if !end && could_start_any_close_tag(&body[close_ws..], close_names) {
                return XmlBodyParse::Wait;
            } else {
                return XmlBodyParse::NotAToolCall;
            };
            match parse_named_json_arguments(json_raw, canonical_name) {
                Some(arguments) => XmlBodyParse::Ready {
                    call: TextToolCall {
                        name: canonical_name.to_string(),
                        arguments,
                    },
                    consumed,
                },
                None => XmlBodyParse::NotAToolCall,
            }
        }
        b'<' => parse_xml_param_body(body, canonical_name, close_names, end),
        _ => XmlBodyParse::NotAToolCall,
    }
}

/// 从截断在流尾的未闭合 JSON 对象中尽力探测顶层 `"name"` 字段，区分截断调用与无关散文。
fn extract_partial_json_name(raw: &str) -> PartialJsonName {
    let bytes = raw.as_bytes();
    let mut i = skip_ws(raw, 0);
    if i >= bytes.len() || bytes[i] != b'{' {
        return PartialJsonName::Absent;
    }
    i = skip_ws(raw, i + 1);
    if i >= bytes.len() {
        return PartialJsonName::Pending;
    }
    if bytes[i] != b'"' {
        return PartialJsonName::Absent;
    }
    let key_start = i;
    i += 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            break;
        }
        i += 1;
    }
    if i >= bytes.len() {
        let partial = &raw[key_start + 1..];
        return if "name".starts_with(partial) || "arguments".starts_with(partial) {
            PartialJsonName::Pending
        } else {
            PartialJsonName::Absent
        };
    }
    let Ok(key) = serde_json::from_str::<String>(&raw[key_start..=i]) else {
        return PartialJsonName::Absent;
    };
    if key != "name" {
        return if matches!(key.as_str(), "arguments" | "parameters" | "params" | "args") {
            PartialJsonName::Pending
        } else {
            PartialJsonName::Absent
        };
    }
    i = skip_ws(raw, i + 1);
    if i >= bytes.len() {
        return PartialJsonName::Pending;
    }
    if bytes[i] != b':' {
        return PartialJsonName::Absent;
    }
    i = skip_ws(raw, i + 1);
    if i >= bytes.len() {
        return PartialJsonName::Pending;
    }
    if bytes[i] != b'"' {
        return PartialJsonName::Absent;
    }
    let val_start = i;
    i += 1;
    escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            break;
        }
        i += 1;
    }
    if i >= bytes.len() {
        return PartialJsonName::Pending;
    }
    match serde_json::from_str::<String>(&raw[val_start..=i]) {
        Ok(name) => PartialJsonName::Found(name),
        Err(_) => PartialJsonName::Absent,
    }
}

/// 解析无 `name` 属性的 `<tool_use>{json}</tool_use>`，解析出工具名后仍严格受白名单门控。
pub fn parse_unnamed_tool_use_body<F>(body: &str, resolve_canonical: F, end: bool) -> XmlBodyParse
where
    F: Fn(&str) -> Option<String>,
{
    let ws = skip_ws(body, 0);
    if ws == body.len() {
        return if end {
            XmlBodyParse::NotAToolCall
        } else {
            XmlBodyParse::Wait
        };
    }
    if body.as_bytes()[ws] != b'{' || !looks_like_json_object_start(body, ws) {
        return XmlBodyParse::NotAToolCall;
    }
    let Some(obj_end_rel) = find_json_object_end(&body[ws..]) else {
        if !end {
            return XmlBodyParse::Wait;
        }
        return match extract_partial_json_name(&body[ws..]) {
            PartialJsonName::Found(name) if resolve_canonical(&name).is_some() => {
                XmlBodyParse::Truncated
            }
            PartialJsonName::Pending => XmlBodyParse::Truncated,
            PartialJsonName::Found(_) | PartialJsonName::Absent => XmlBodyParse::NotAToolCall,
        };
    };
    let after_json = ws + obj_end_rel;
    let json_raw = &body[ws..after_json];
    let close_ws = skip_ws(body, after_json);
    const CLOSE_NAMES: [&str; 1] = ["tool_use"];
    let consumed = if close_ws == body.len() {
        if !end {
            return XmlBodyParse::Wait;
        }
        after_json
    } else if let Some(close_len) = match_any_xml_close(&body[close_ws..], &CLOSE_NAMES) {
        close_ws + close_len
    } else if !end && could_start_any_close_tag(&body[close_ws..], &CLOSE_NAMES) {
        return XmlBodyParse::Wait;
    } else {
        return XmlBodyParse::NotAToolCall;
    };
    if let Some(mut call) = parse_tool_call_json(json_raw, None) {
        if let Some(canonical) = resolve_canonical(&call.name) {
            call.name = canonical;
            return XmlBodyParse::Ready { call, consumed };
        }
    }
    XmlBodyParse::RejectedWhole { consumed }
}
