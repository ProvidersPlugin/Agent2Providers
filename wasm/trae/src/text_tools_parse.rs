//! Trae 文本工具调用的底层无状态解析器（DSML / `<tool_call>` / GLM / XML `<invoke>`）。

use agent2api_wasm_sdk::{json, Value};

use super::text_tools::TextToolCall;

pub const MAX_XML_HEAD_BYTES: usize = 512;

pub enum DsmlTagMatch<'a> {
    None,
    Incomplete,
    Matched {
        len: usize,
        closing: bool,
        kind: String,
        attrs: &'a str,
    },
}

pub enum BlockParse {
    Wait,
    Ready { call: TextToolCall, consumed: usize },
    Truncated,
}

fn is_pipe(ch: char) -> bool {
    ch == '|' || ch == '｜'
}

pub fn skip_ws(s: &str, i: usize) -> usize {
    for (off, ch) in s[i..].char_indices() {
        if !ch.is_ascii_whitespace() {
            return i + off;
        }
    }
    s.len()
}

fn skip_pipes_and_ws(s: &str, i: usize) -> (usize, bool) {
    let mut saw_pipe = false;
    for (off, ch) in s[i..].char_indices() {
        if is_pipe(ch) {
            saw_pipe = true;
        } else if !ch.is_ascii_whitespace() {
            return (i + off, saw_pipe);
        }
    }
    (s.len(), saw_pipe)
}

/// 识别以 `<` 开头的 DeepSeek DSML 标签，兼容全角 `｜` / 半角 `|`、单双竖线和空格变体。
pub fn parse_dsml_tag(s: &str) -> DsmlTagMatch<'_> {
    if !s.starts_with('<') {
        return DsmlTagMatch::None;
    }
    let mut i = skip_ws(s, 1);
    if i == s.len() {
        return DsmlTagMatch::Incomplete;
    }
    let mut closing = false;
    if s[i..].starts_with('/') {
        closing = true;
        i = skip_ws(s, i + 1);
        if i == s.len() {
            return DsmlTagMatch::Incomplete;
        }
    }
    let (after_pipes, saw_pipe) = skip_pipes_and_ws(s, i);
    if !saw_pipe {
        return DsmlTagMatch::None;
    }
    if after_pipes == s.len() {
        return DsmlTagMatch::Incomplete;
    }
    let rem = &s[after_pipes..];
    if rem.len() < 4 {
        if "DSML".starts_with(rem) {
            return DsmlTagMatch::Incomplete;
        }
        return DsmlTagMatch::None;
    }
    if !rem.starts_with("DSML") {
        return DsmlTagMatch::None;
    }
    let (mut pos, _) = skip_pipes_and_ws(s, after_pipes + 4);
    if pos == s.len() {
        return DsmlTagMatch::Incomplete;
    }
    if s[pos..].starts_with('/') {
        closing = true;
        pos = skip_ws(s, pos + 1);
        if pos == s.len() {
            return DsmlTagMatch::Incomplete;
        }
    }
    let tail = &s[pos..];
    let mut close_rel = None;
    let mut in_quote: Option<u8> = None;
    for (idx, b) in tail.bytes().enumerate() {
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'>' => {
                close_rel = Some(idx);
                break;
            }
            b'<' => return DsmlTagMatch::None,
            _ => {}
        }
    }
    let Some(close_rel) = close_rel else {
        return DsmlTagMatch::Incomplete;
    };
    let head = tail[..close_rel].trim();
    let kind_end = head
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
        .unwrap_or(head.len());
    let kind = head[..kind_end].to_ascii_lowercase();
    let attrs = head[kind_end..].trim();
    DsmlTagMatch::Matched {
        len: pos + close_rel + 1,
        closing,
        kind,
        attrs,
    }
}

pub fn parse_attributes(raw: &str) -> Vec<(String, String)> {
    let mut rest = raw.trim();
    let mut out = Vec::new();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else {
            break;
        };
        let key = rest[..eq].trim().to_ascii_lowercase();
        let after_eq = rest[eq + 1..].trim_start();
        let Some(quote) = after_eq
            .bytes()
            .next()
            .filter(|b| matches!(*b, b'"' | b'\''))
        else {
            break;
        };
        let content = &after_eq[1..];
        let Some(end) = content.bytes().position(|b| b == quote) else {
            break;
        };
        let val = content[..end].to_string();
        if !key.is_empty() {
            out.push((key, val));
        }
        rest = content[end + 1..].trim_start();
    }
    out
}

pub fn attr_value<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn decode_param_value(raw: &str, string_attr: Option<&str>) -> Value {
    if string_attr.is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return Value::String(raw.to_string());
    }
    serde_json::from_str::<Value>(raw.trim()).unwrap_or_else(|_| Value::String(raw.to_string()))
}

/// 顺序解析 `<[DSML]invoke ...>` 之后的标签体：
/// 处于 `<parameter>` 内容中时仅寻找对应的闭合 `parameter` 标签，避免参数正文里的
/// 示例代码包含 `</DSML calls>` 导致提前截断。
pub fn parse_dsml_invoke_body(body: &str, name: &str, end: bool) -> BlockParse {
    let mut args = serde_json::Map::new();
    let mut pos = 0;
    let mut closed_cleanly = false;
    let mut consumed = body.len();

    while pos < body.len() {
        let Some(rel) = body[pos..].find('<') else {
            break;
        };
        let at = pos + rel;
        match parse_dsml_tag(&body[at..]) {
            DsmlTagMatch::Incomplete => {
                if !end {
                    return BlockParse::Wait;
                }
                break;
            }
            DsmlTagMatch::None => {
                pos = at + 1;
            }
            DsmlTagMatch::Matched {
                len,
                closing: true,
                kind,
                ..
            } if kind == "invoke" => {
                closed_cleanly = true;
                consumed = at + len;
                break;
            }
            DsmlTagMatch::Matched {
                closing: false,
                kind,
                ..
            } if kind == "invoke" => {
                closed_cleanly = true;
                consumed = at;
                break;
            }
            DsmlTagMatch::Matched {
                closing: true,
                kind,
                ..
            } if matches!(kind.as_str(), "calls" | "function_calls" | "tool_calls") => {
                closed_cleanly = true;
                consumed = at;
                break;
            }
            DsmlTagMatch::Matched {
                len,
                closing: false,
                kind,
                attrs,
            } if kind == "parameter" => {
                let parsed_attrs = parse_attributes(attrs);
                let param_name = attr_value(&parsed_attrs, "name")
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                let string_attr = attr_value(&parsed_attrs, "string").map(str::to_string);
                let val_start = at + len;
                let mut scan = val_start;
                let mut val_end: Option<(usize, usize)> = None;
                while scan < body.len() {
                    let Some(r2) = body[scan..].find('<') else {
                        break;
                    };
                    let p2 = scan + r2;
                    match parse_dsml_tag(&body[p2..]) {
                        DsmlTagMatch::Incomplete => {
                            if !end {
                                return BlockParse::Wait;
                            }
                            break;
                        }
                        DsmlTagMatch::Matched {
                            len: close_len,
                            closing: true,
                            kind: close_kind,
                            ..
                        } if close_kind == "parameter" => {
                            val_end = Some((p2, p2 + close_len));
                            break;
                        }
                        DsmlTagMatch::Matched {
                            closing: false,
                            kind: next_kind,
                            ..
                        } if next_kind == "parameter" => {
                            val_end = Some((p2, p2));
                            break;
                        }
                        DsmlTagMatch::Matched {
                            closing: true,
                            kind: close_kind,
                            ..
                        } if close_kind == "invoke" => {
                            val_end = Some((p2, p2));
                            break;
                        }
                        DsmlTagMatch::Matched { len: other_len, .. } => {
                            scan = p2 + other_len;
                        }
                        DsmlTagMatch::None => {
                            scan = p2 + 1;
                        }
                    }
                }
                match val_end {
                    Some((end_idx, next_scan)) => {
                        if !param_name.is_empty() {
                            let value = decode_param_value(
                                &body[val_start..end_idx],
                                string_attr.as_deref(),
                            );
                            args.insert(param_name, value);
                        }
                        pos = next_scan;
                    }
                    None => {
                        if !end {
                            return BlockParse::Wait;
                        }
                        return BlockParse::Truncated;
                    }
                }
            }
            DsmlTagMatch::Matched { len, .. } => {
                pos = at + len;
            }
        }
    }

    if !closed_cleanly {
        if !end {
            return BlockParse::Wait;
        }
        if !body.trim().is_empty() && args.is_empty() {
            return BlockParse::Truncated;
        }
    }

    BlockParse::Ready {
        call: TextToolCall {
            name: name.to_string(),
            arguments: Value::Object(args),
        },
        consumed,
    }
}

pub fn find_json_object_end(s: &str) -> Option<usize> {
    let trimmed_start = skip_ws(s, 0);
    if !s[trimmed_start..].starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (rel, b) in s[trimmed_start..].bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(trimmed_start + rel + 1);
                }
            }
            _ => {}
        }
    }
    None
}

pub fn parse_glm_args(body: &str) -> Option<TextToolCall> {
    let first_key = body.find("<arg_key>")?;
    let name = body[..first_key].trim();
    if name.is_empty() || name.contains('<') || name.len() > 256 {
        return None;
    }
    let mut rest = &body[first_key..];
    let mut args = serde_json::Map::new();
    while let Some(k_start) = rest.find("<arg_key>") {
        let after_k = &rest[k_start + "<arg_key>".len()..];
        let k_end = after_k.find("</arg_key>")?;
        let key = after_k[..k_end].trim();
        let after_k_close = &after_k[k_end + "</arg_key>".len()..];
        let v_start = after_k_close.find("<arg_value>")?;
        let after_v = &after_k_close[v_start + "<arg_value>".len()..];
        let v_end = after_v.find("</arg_value>")?;
        let raw_val = &after_v[..v_end];
        if !key.is_empty() {
            let val = serde_json::from_str::<Value>(raw_val.trim())
                .unwrap_or_else(|_| Value::String(raw_val.to_string()));
            args.insert(key.to_string(), val);
        }
        rest = &after_v[v_end + "</arg_value>".len()..];
    }
    Some(TextToolCall {
        name: name.to_string(),
        arguments: Value::Object(args),
    })
}

pub fn parse_tool_call_json(raw: &str, named: Option<&str>) -> Option<TextToolCall> {
    let val = serde_json::from_str::<Value>(raw.trim()).ok()?;
    let obj = val.as_object()?;
    if let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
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
        return Some(TextToolCall {
            name: name.to_string(),
            arguments,
        });
    }
    if let Some(name) = named.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(TextToolCall {
            name: name.to_string(),
            arguments: Value::Object(obj.clone()),
        });
    }
    None
}

pub fn find_tool_call_close(s: &str) -> Option<(usize, usize)> {
    for tag in ["</tool_call>", "</tool_calls>", "</toolcall>"] {
        if let Some(pos) = s.find(tag) {
            return Some((pos, tag.len()));
        }
    }
    None
}

pub fn parse_xml_invoke_body(body: &str, name: &str, end: bool) -> BlockParse {
    let close_pos = body
        .find("</invoke>")
        .map(|p| (p, "</invoke>".len()))
        .or_else(|| body.find("</antml:invoke>").map(|p| (p, "</antml:invoke>".len())));
    let Some((region_end, close_len)) = close_pos else {
        if !end {
            return BlockParse::Wait;
        }
        return BlockParse::Truncated;
    };
    let region = &body[..region_end];
    let mut args = serde_json::Map::new();
    let mut pos = 0;
    while pos < region.len() {
        let Some(rel) = region[pos..].find('<') else {
            break;
        };
        let at = pos + rel;
        let rem = &region[at..];
        let prefix_len = if rem.starts_with("<parameter ") {
            "<parameter ".len()
        } else if rem.starts_with("<antml:parameter ") {
            "<antml:parameter ".len()
        } else {
            pos = at + 1;
            continue;
        };
        let Some(head_end) = rem[prefix_len..].find('>') else {
            break;
        };
        let attrs = parse_attributes(&rem[prefix_len..prefix_len + head_end]);
        let val_start = at + prefix_len + head_end + 1;
        let close_tag = if rem.starts_with("<antml:") {
            "</antml:parameter>"
        } else {
            "</parameter>"
        };
        let Some(val_rel) = region[val_start..].find(close_tag) else {
            return BlockParse::Truncated;
        };
        if let Some(param_name) = attr_value(&attrs, "name")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let raw_val = &region[val_start..val_start + val_rel];
            let value = decode_param_value(raw_val, attr_value(&attrs, "string"));
            args.insert(param_name.to_string(), value);
        }
        pos = val_start + val_rel + close_tag.len();
    }
    BlockParse::Ready {
        call: TextToolCall {
            name: name.to_string(),
            arguments: Value::Object(args),
        },
        consumed: region_end + close_len,
    }
}

/// 解析 `<tool_use name="X"><parameter name="k" [string="true|false"]>v</parameter></tool_use>`。
/// 值与 `string` 属性语义与 `parse_dsml_invoke_body` / `parse_xml_invoke_body` 一致。
pub fn parse_tool_use_body(body: &str, name: &str, end: bool) -> BlockParse {
    let Some(close_rel) = body.find("</tool_use>") else {
        if !end {
            return BlockParse::Wait;
        }
        return BlockParse::Truncated;
    };
    let region = &body[..close_rel];
    let mut args = serde_json::Map::new();
    let mut pos = 0;
    while pos < region.len() {
        let Some(rel) = region[pos..].find('<') else {
            break;
        };
        let at = pos + rel;
        let rem = &region[at..];
        let prefix_len = if rem.starts_with("<parameter ") {
            "<parameter ".len()
        } else if rem.starts_with("<antml:parameter ") {
            "<antml:parameter ".len()
        } else {
            pos = at + 1;
            continue;
        };
        let Some(head_end) = rem[prefix_len..].find('>') else {
            if !end {
                return BlockParse::Wait;
            }
            return BlockParse::Truncated;
        };
        let attrs = parse_attributes(&rem[prefix_len..prefix_len + head_end]);
        let val_start = at + prefix_len + head_end + 1;
        let close_tag = if rem.starts_with("<antml:") {
            "</antml:parameter>"
        } else {
            "</parameter>"
        };
        let Some(val_rel) = region[val_start..].find(close_tag) else {
            if !end {
                return BlockParse::Wait;
            }
            return BlockParse::Truncated;
        };
        if let Some(param_name) = attr_value(&attrs, "name")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let raw_val = &region[val_start..val_start + val_rel];
            let value = decode_param_value(raw_val, attr_value(&attrs, "string"));
            args.insert(param_name.to_string(), value);
        }
        pos = val_start + val_rel + close_tag.len();
    }
    BlockParse::Ready {
        call: TextToolCall {
            name: name.to_string(),
            arguments: Value::Object(args),
        },
        consumed: close_rel + "</tool_use>".len(),
    }
}

/// 解析扁平下划线标签 `<tool_search>{...}</tool_search>` /
/// `<defer_execute_tool>{...}</defer_execute_tool>` 的 JSON 标签体；工具名由调用方传入规范名。
pub fn parse_flat_tool_call(region: &str, canonical: &str) -> Option<TextToolCall> {
    let val = serde_json::from_str::<Value>(region.trim()).ok()?;
    let obj = val.as_object()?;
    Some(TextToolCall {
        name: canonical.to_string(),
        arguments: Value::Object(obj.clone()),
    })
}

pub fn could_start_known_tag(tail: &str) -> bool {
    if !tail.starts_with('<') {
        return false;
    }
    if matches!(parse_dsml_tag(tail), DsmlTagMatch::Incomplete) {
        return true;
    }
    const PREFIXES: [&str; 21] = [
        "<tool_call>",
        "<tool_call ",
        "</tool_call>",
        "</tool_calls>",
        "<toolcall>",
        "</toolcall>",
        "<function_calls>",
        "</function_calls>",
        "<antml:function_calls>",
        "</antml:function_calls>",
        "<invoke ",
        "<antml:invoke ",
        "</invoke>",
        "<tool_use ",
        "</tool_use>",
        "<tool_search>",
        "<tool_search ",
        "</tool_search>",
        "<defer_execute_tool>",
        "<defer_execute_tool ",
        "</defer_execute_tool>",
    ];
    if PREFIXES.iter().any(|p| p.starts_with(tail)) {
        return true;
    }
    if tail.len() <= MAX_XML_HEAD_BYTES
        && !tail.contains('>')
        && (tail.starts_with("<tool_call ")
            || tail.starts_with("<invoke ")
            || tail.starts_with("<antml:invoke ")
            || tail.starts_with("<tool_use ")
            || tail.starts_with("<tool_search ")
            || tail.starts_with("<defer_execute_tool "))
    {
        return true;
    }
    false
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_tools::{TextToolCall, TextToolParser};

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
    fn parses_flat_underscore_tool_tags_across_arbitrary_splits() {
        let input = concat!(
            "先查一下。\n",
            "<tool_search>\n{\"tool_names\":[\"exec_command\"]}\n</tool_search>\n",
            "<defer_execute_tool>{\"toolName\":\"exec_command\",\"params\":{\"cmd\":\"ls\",\"max_output_tokens\":5000}}</defer_execute_tool>"
        );
        for step in [0, 1, 2, 5, 13] {
            let (text, calls, trunc) =
                run_chunks(input, &["ToolSearch", "DeferExecuteTool", "exec_command"], step);
            assert!(!trunc, "step={step}");
            assert_eq!(text, "先查一下。\n", "step={step}");
            assert_eq!(calls.len(), 2, "step={step}");
            assert_eq!(calls[0].name, "ToolSearch");
            assert_eq!(calls[0].arguments, json!({ "tool_names": ["exec_command"] }));
            assert_eq!(calls[1].name, "DeferExecuteTool");
            assert_eq!(
                calls[1].arguments,
                json!({ "toolName": "exec_command", "params": { "cmd": "ls", "max_output_tokens": 5000 } })
            );
        }
    }

    #[test]
    fn parses_tool_use_xml_form_and_string_attribute_across_splits() {
        let input = concat!(
            "开始。\n",
            "<tool_use name=\"ToolSearch\">\n",
            "<parameter name=\"tool_names\">[\"exec_command\"]</parameter>\n",
            "</tool_use>\n",
            "<tool_use name=\"DeferExecuteTool\">",
            "<parameter name=\"toolName\" string=\"true\">exec_command</parameter>",
            "<parameter name=\"params\" string=\"false\">{\"cmd\":\"ls\"}</parameter>",
            "</tool_use>"
        );
        for step in [0, 1, 3, 7] {
            let (text, calls, trunc) =
                run_chunks(input, &["ToolSearch", "DeferExecuteTool", "exec_command"], step);
            assert!(!trunc, "step={step}");
            assert_eq!(text, "开始。\n", "step={step}");
            assert_eq!(calls.len(), 2, "step={step}");
            assert_eq!(calls[0].name, "ToolSearch");
            assert_eq!(calls[0].arguments, json!({ "tool_names": ["exec_command"] }));
            assert_eq!(calls[1].name, "DeferExecuteTool");
            assert_eq!(
                calls[1].arguments,
                json!({ "toolName": "exec_command", "params": { "cmd": "ls" } })
            );
        }
    }

    #[test]
    fn parses_tool_use_inside_function_calls_wrapper() {
        let input = "<function_calls><tool_use name=\"ToolSearch\"><parameter name=\"tool_names\">[\"exec_command\"]</parameter></tool_use></function_calls>";
        for step in [0, 1, 4] {
            let (text, calls, trunc) = run_chunks(input, &["ToolSearch", "exec_command"], step);
            assert!(!trunc, "step={step}");
            assert_eq!(text, "", "step={step}");
            assert_eq!(calls.len(), 1, "step={step}");
            assert_eq!(calls[0].name, "ToolSearch");
            assert_eq!(calls[0].arguments, json!({ "tool_names": ["exec_command"] }));
        }
    }

    #[test]
    fn preserves_new_tag_examples_inside_code_fences_backticks_and_quotes() {
        let sample = "<tool_search>{\"tool_names\":[\"exec_command\"]}</tool_search>";
        let sample_use = "<tool_use name=\"ToolSearch\"><parameter name=\"tool_names\">[\"exec_command\"]</parameter></tool_use>";
        for doc in [
            format!("示例：\n```xml\n{sample}\n{sample_use}\n```\n结束。"),
            format!("行内 `{sample}` 与 `{sample_use}` 说明。"),
            format!("引用：\n> {sample}\n> {sample_use}\n完成。"),
        ] {
            for step in [0, 1, 7] {
                let (text, calls, trunc) =
                    run_chunks(&doc, &["ToolSearch", "DeferExecuteTool", "exec_command"], step);
                assert!(!trunc, "step={step}");
                assert!(calls.is_empty(), "代码块/引用内不应误解析为调用: {doc}");
                assert_eq!(text, doc, "step={step}");
            }
        }
    }

    #[test]
    fn does_not_convert_undeclared_new_tag_tools() {
        let flat = "<tool_search>{\"tool_names\":[\"exec_command\"]}</tool_search>";
        for step in [0, 1, 3] {
            let (text, calls, trunc) = run_chunks(flat, &["pwsh"], step);
            assert!(!trunc, "step={step}");
            assert!(calls.is_empty(), "未声明工具不应被转换: step={step}");
            assert_eq!(text, flat, "step={step}");
        }
        let xml = "<tool_use name=\"ToolSearch\"><parameter name=\"tool_names\">[\"exec_command\"]</parameter></tool_use>";
        for step in [0, 1, 3] {
            let (text, calls, trunc) = run_chunks(xml, &["pwsh"], step);
            assert!(!trunc, "step={step}");
            assert!(calls.is_empty(), "未声明工具不应被转换: step={step}");
            assert_eq!(text, xml, "step={step}");
        }
    }

    #[test]
    fn truncated_new_tag_marks_truncated_without_leaking() {
        let (text, calls, trunc) = run_chunks("<tool_search>{\"tool_names\":[", &["ToolSearch"], 0);
        assert!(trunc);
        assert!(calls.is_empty());
        assert_eq!(text, "");

        let (text2, calls2, trunc2) = run_chunks(
            "<tool_use name=\"ToolSearch\"><parameter name=\"tool_names\">[\"exec_command\"]",
            &["ToolSearch"],
            0,
        );
        assert!(trunc2);
        assert!(calls2.is_empty());
        assert_eq!(text2, "");
    }

    #[test]
    fn strips_stray_new_tag_closers() {
        let stray = "正文</tool_use></tool_search></defer_execute_tool>";
        let (text, calls, trunc) = run_chunks(stray, &["ToolSearch", "DeferExecuteTool"], 0);
        assert!(!trunc);
        assert!(calls.is_empty());
        assert_eq!(text, "正文");
    }
}
