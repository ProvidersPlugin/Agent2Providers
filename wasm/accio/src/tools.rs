//! ADK args_json 是片段，核心 Gemini 转换器只接受一次完整 functionCall。
//! 因此只归并本家工具参数，完成后每个调用向核心发送一次，不把每片变成一个新工具。

use crate::util;
use agent2api_wasm_sdk::{json, Error, Result, Value};
use std::borrow::Cow;

const MAX_CALLS: usize = 256;
const MAX_ARGUMENTS: usize = 1024 * 1024;
const MAX_TOTAL: usize = 4 * 1024 * 1024;
const MAX_ESCAPE_SPACES: usize = 8;

struct Call {
    upstream_id: String,
    id: String,
    name: String,
    arguments: String,
    signature: Option<String>,
}

#[derive(Default)]
pub struct Tools {
    calls: Vec<Call>,
    bytes: usize,
}

fn invalid(message: &str) -> Error {
    Error::http(502, message).with_code("accio_tool_protocol")
}

/// 匹配 JSON 字符串内 `\u` 后已读到 1–3 位十六进制、中间夹入 ASCII 空格/制表符、
/// 且后续恰好能补满 4 位十六进制的损坏转义（如 `\u7 ed5` → `\u7ed5`）。
/// 0 位前缀（如 `\u face`）不猜，4 位连续 hex 本身合法也无需改写。
fn match_spaced_unicode_escape(bytes: &[u8], start: usize) -> Option<([u8; 4], usize)> {
    let mut hex = [0u8; 4];
    let mut hex_len = 0usize;
    let mut cursor = start;
    while hex_len < 4 {
        match bytes.get(cursor).copied() {
            Some(byte) if byte.is_ascii_hexdigit() => {
                hex[hex_len] = byte;
                hex_len += 1;
                cursor += 1;
            }
            _ => break,
        }
    }
    if hex_len == 0 || hex_len == 4 {
        return None;
    }
    let mut saw_space = false;
    let mut spaces = 0usize;
    while hex_len < 4 {
        match bytes.get(cursor).copied() {
            Some(b' ' | b'\t') => {
                saw_space = true;
                spaces += 1;
                if spaces > MAX_ESCAPE_SPACES {
                    return None;
                }
                cursor += 1;
            }
            Some(byte) if byte.is_ascii_hexdigit() => {
                hex[hex_len] = byte;
                hex_len += 1;
                cursor += 1;
            }
            _ => return None,
        }
    }
    saw_space.then_some((hex, cursor))
}

/// 仅在 JSON 字符串字面量内执行词法级 `\u` 空白容错修复：
/// 完整消费 `\\` / `\"` 等双字节标准转义，避免误伤 `\\u7 ed5` 与非字符串内容。
/// 未命中任何可修复转义时返回 `None`（零分配）。
fn repair_unicode_escapes(raw: &str) -> Option<String> {
    if !raw.contains("\\u") {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut in_string = false;
    let mut index = 0usize;
    let mut copy_from = 0usize;
    let mut repaired: Option<String> = None;

    while let Some(&byte) = bytes.get(index) {
        if !in_string {
            if byte == b'"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' => {
                in_string = false;
                index += 1;
            }
            b'\\' => match bytes.get(index + 1).copied() {
                Some(b'\\' | b'"' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                    index += 2;
                }
                Some(b'u') => {
                    if let Some((hex, end)) = match_spaced_unicode_escape(bytes, index + 2) {
                        let out = repaired.get_or_insert_with(|| String::with_capacity(raw.len()));
                        if let Some(prefix) = raw.get(copy_from..index) {
                            out.push_str(prefix);
                        }
                        out.push_str("\\u");
                        for digit in hex {
                            out.push(char::from(digit));
                        }
                        copy_from = end;
                        index = end;
                    } else {
                        index += 2;
                    }
                }
                _ => {
                    index += 1;
                }
            },
            _ => {
                index += 1;
            }
        }
    }

    repaired.map(|mut out| {
        if let Some(tail) = raw.get(copy_from..) {
            out.push_str(tail);
        }
        out
    })
}

fn parse_arguments(raw: &str) -> std::result::Result<(Cow<'_, str>, Value), serde_json::Error> {
    match serde_json::from_str::<Value>(raw) {
        Ok(value) => Ok((Cow::Borrowed(raw), value)),
        Err(original) => {
            if let Some(repaired) = repair_unicode_escapes(raw) {
                match serde_json::from_str::<Value>(&repaired) {
                    Ok(value) => Ok((Cow::Owned(repaired), value)),
                    Err(after_repair) => Err(after_repair),
                }
            } else {
                Err(original)
            }
        }
    }
}

fn invalid_arguments(name: &str, bytes: usize, err: &serde_json::Error) -> Error {
    let reason = match err.classify() {
        serde_json::error::Category::Eof => "参数流被截断，未形成完整 JSON",
        serde_json::error::Category::Syntax => "参数流不是有效 JSON",
        _ => "参数流 JSON 解析失败",
    };
    invalid(&format!(
        "Accio 工具「{name}」{reason}（已接收 {bytes} 字节，失败位置：第 {} 行第 {} 列）",
        err.line(),
        err.column()
    ))
}

impl Tools {
    pub fn accept(&mut self, call: &Value, signature: Option<&str>) -> Result<()> {
        let id = util::text(call, &["id"]);
        let name = util::text(call, &["name"]);
        if id.len() > 512
            || name.len() > 256
            || id.chars().any(char::is_control)
            || name.chars().any(char::is_control)
        {
            return Err(invalid("Accio 上游工具调用标识无效"));
        }
        if !call.is_object() {
            return Err(invalid("Accio 工具调用不是有效对象"));
        }
        let raw = call
            .get("argsJson")
            .filter(|value| !value.is_null())
            .or_else(|| call.get("args_json").filter(|value| !value.is_null()))
            .or_else(|| call.get("args"));
        let arguments = match raw {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Null) | None => String::new(),
            Some(value) => value.to_string(),
        };
        if arguments.len() > MAX_ARGUMENTS {
            return Err(invalid("Accio 工具参数超过 1 MiB 限制"));
        }
        let complete = |value: &str| !value.trim().is_empty() && parse_arguments(value).is_ok();
        let found = if !id.is_empty() {
            self.calls.iter().position(|call| call.upstream_id == id)
        } else {
            None
        };
        let found = found.or_else(|| {
            self.calls
                .last()
                .filter(|last| {
                    (id.is_empty() || last.upstream_id.is_empty())
                        && (name.is_empty() || last.name.is_empty() || name == last.name)
                        && !(complete(&last.arguments) && complete(&arguments))
                })
                .map(|_| self.calls.len() - 1)
        });
        let index = match found {
            Some(index) => index,
            None => {
                if self.calls.len() >= MAX_CALLS {
                    return Err(invalid("Accio 单轮工具调用数量超过限制"));
                }
                let local_id = if id.is_empty() {
                    next_local_id(self.calls.len())?
                } else {
                    id.clone()
                };
                self.calls.push(Call {
                    upstream_id: id.clone(),
                    id: local_id,
                    name: String::new(),
                    arguments: String::new(),
                    signature: None,
                });
                self.calls.len() - 1
            }
        };
        let target = &mut self.calls[index];
        if !name.is_empty() {
            if !target.name.is_empty() && target.name != name {
                return Err(invalid("Accio 同一工具调用的名称发生变化"));
            }
            target.name = name;
        }
        if target.upstream_id.is_empty() && !id.is_empty() {
            target.id = id.clone();
            target.upstream_id = id;
        }
        if let Some(signature) = signature.filter(|signature| !signature.is_empty()) {
            if signature.len() > 64 * 1024 {
                return Err(invalid("Accio 工具签名超过限制"));
            }
            if target
                .signature
                .as_deref()
                .is_some_and(|previous| previous != signature)
            {
                return Err(invalid("Accio 工具签名在同一调用内变化"));
            }
            target.signature = Some(signature.into());
        }
        // 同一显式 id 的完整快照重复到达可忽略；不同 id 永远不合并。
        if !target.upstream_id.is_empty()
            && !arguments.is_empty()
            && target.arguments == arguments
            && complete(&arguments)
        {
            return Ok(());
        }
        let cumulative = !target.upstream_id.is_empty()
            && !target.arguments.is_empty()
            && arguments.starts_with(&target.arguments);
        if complete(&target.arguments) && !arguments.trim().is_empty() && !cumulative {
            return Err(invalid(
                "Accio 工具参数在完整 JSON 后仍被追加，未猜测或重复执行调用",
            ));
        }
        let added = if cumulative {
            arguments.len() - target.arguments.len()
        } else {
            arguments.len()
        };
        self.bytes = self.bytes.saturating_add(added);
        if self.bytes > MAX_TOTAL || target.arguments.len().saturating_add(added) > MAX_ARGUMENTS {
            return Err(invalid("Accio 工具参数累计超过限制"));
        }
        if cumulative {
            target.arguments = arguments;
        } else {
            target.arguments.push_str(&arguments);
        }
        Ok(())
    }

    pub fn has_named(&self) -> bool {
        self.calls.iter().any(|call| !call.name.trim().is_empty())
    }

    pub fn finish(&mut self) -> Result<Vec<Value>> {
        let mut parts = Vec::with_capacity(self.calls.len());
        for call in self.calls.drain(..) {
            if call.name.trim().is_empty() {
                return Err(invalid("Accio 工具参数没有对应工具名"));
            }
            let arguments = if call.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                call.arguments
            };
            let received_bytes = arguments.len();
            let (normalized, parsed) = parse_arguments(&arguments)
                .map_err(|err| invalid_arguments(&call.name, received_bytes, &err))?;
            if !parsed.is_object() {
                return Err(invalid(&format!(
                    "Accio 工具「{}」参数必须是 JSON 对象（已接收 {} 字节）",
                    call.name, received_bytes
                )));
            }
            let mut part = json!({
                "functionCall": { "id": call.id, "name": call.name, "args": normalized.as_ref() }
            });
            if let Some(signature) = call.signature {
                part["thoughtSignature"] = json!(signature);
            }
            parts.push(part);
        }
        Ok(parts)
    }
}

#[cfg(not(test))]
fn next_local_id(_index: usize) -> Result<String> {
    Ok(format!("call_{}", util::uuid()?.replace('-', "")))
}

#[cfg(test)]
fn next_local_id(index: usize) -> Result<String> {
    Ok(format!("call_test_{index}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish_single(name: &str, args_json: &str) -> Result<Value> {
        let mut tools = Tools::default();
        tools.accept(
            &json!({ "id": "call_1", "name": name, "args_json": args_json }),
            None,
        )?;
        let parts = tools.finish()?;
        assert_eq!(parts.len(), 1);
        parts
            .into_iter()
            .next()
            .ok_or_else(|| Error::new("missing tool call part"))
    }

    #[test]
    fn valid_json_is_untouched() {
        let raw = r#"{"question":"认证，绕开蓝牙","path":"C:\\u7 ed5\\file.txt"}"#;
        let part = finish_single("AskUserQuestion", raw);
        assert!(part.is_ok());
        if let Ok(part) = part {
            assert_eq!(part["functionCall"]["args"], raw);
        }
        assert_eq!(repair_unicode_escapes(raw), None);
    }

    #[test]
    fn repairs_spaced_unicode_escapes_and_emits_repaired_args() {
        let raw = "{\"q\":\"\\u8ba4\\u8bc1\\uff0c\\u7 ed5\\u5f00\\u7e d9\\u7ed 50\\u7\ted9中文\"}";
        let part = finish_single("AskUserQuestion", raw);
        assert!(part.is_ok());
        if let Ok(part) = part {
            let emitted = part["functionCall"]["args"].as_str().unwrap_or("");
            assert_eq!(
                emitted,
                r#"{"q":"\u8ba4\u8bc1\uff0c\u7ed5\u5f00\u7ed9\u7ed50\u7ed9中文"}"#
            );
            let parsed = serde_json::from_str::<Value>(emitted);
            assert!(parsed.is_ok());
            if let Ok(parsed) = parsed {
                assert_eq!(parsed["q"], "认证，绕开给绕0给中文");
            }
        }
    }

    #[test]
    fn repairs_surrogate_pairs_and_rejects_lone_surrogate() {
        let pair = r#"{"emoji":"\ud 83d\ud e00"}"#;
        let part = finish_single("AskUserQuestion", pair);
        assert!(part.is_ok());
        if let Ok(part) = part {
            let emitted = part["functionCall"]["args"].as_str().unwrap_or("");
            let parsed = serde_json::from_str::<Value>(emitted);
            assert!(parsed.is_ok());
            if let Ok(parsed) = parsed {
                assert_eq!(parsed["emoji"], "😀");
            }
        }

        let lone = finish_single("AskUserQuestion", r#"{"emoji":"\ud 83d"}"#);
        assert!(lone.is_err());
    }

    #[test]
    fn preserves_escaped_backslash_and_handles_escaped_quotes_and_odd_backslashes() {
        let raw = r#"{"literal":"\\u7 ed5","quoted":"a \" \u7 ed5","odd":"\\\u7 ed9"}"#;
        let part = finish_single("AskUserQuestion", raw);
        assert!(part.is_ok());
        if let Ok(part) = part {
            let emitted = part["functionCall"]["args"].as_str().unwrap_or("");
            let parsed = serde_json::from_str::<Value>(emitted);
            assert!(parsed.is_ok());
            if let Ok(parsed) = parsed {
                assert_eq!(parsed["literal"], r"\u7 ed5");
                assert_eq!(parsed["quoted"], "a \" 绕");
                assert_eq!(parsed["odd"], r"\给");
            }
        }
    }

    #[test]
    fn does_not_misrepair_zero_hex_prefix_or_non_string_content() {
        let face = finish_single("AskUserQuestion", r#"{"q":"\u face"}"#);
        assert!(face.is_err());
        if let Err(err) = face {
            assert_eq!(err.status, Some(502));
            assert_eq!(err.code.as_deref(), Some("accio_tool_protocol"));
            assert!(err.message.contains("AskUserQuestion"));
            assert!(err.message.contains("不是有效 JSON"));
            assert!(!err.message.contains("face"));
        }

        assert_eq!(repair_unicode_escapes(r#"{\u7 ed5: 1}"#), None);
    }

    #[test]
    fn reports_structured_truncation_and_syntax_errors_without_leaking_payload() {
        let secret = "SECRET_PAYLOAD_DO_NOT_LEAK_987654";
        let truncated = format!(r#"{{"secret":"{secret}","part":"\u7 ed5","cut":"#);
        let err = finish_single("AskUserQuestion", &truncated);
        assert!(err.is_err());
        if let Err(err) = err {
            assert_eq!(err.status, Some(502));
            assert_eq!(err.code.as_deref(), Some("accio_tool_protocol"));
            assert!(err.message.contains("AskUserQuestion"));
            assert!(err.message.contains("被截断"));
            assert!(err.message.contains(&format!("已接收 {} 字节", truncated.len())));
            assert!(err.message.contains("第 1 行第"));
            assert!(!err.message.contains(secret));
        }

        let bad_syntax = format!(r#"{{"secret":"{secret}" "oops":1}}"#);
        let err = finish_single("AskUserQuestion", &bad_syntax);
        assert!(err.is_err());
        if let Err(err) = err {
            assert_eq!(err.status, Some(502));
            assert_eq!(err.code.as_deref(), Some("accio_tool_protocol"));
            assert!(err.message.contains("不是有效 JSON"));
            assert!(!err.message.contains(secret));
        }

        let non_object = finish_single("AskUserQuestion", r#"["not","an","object"]"#);
        assert!(non_object.is_err());
        if let Err(err) = non_object {
            assert_eq!(err.status, Some(502));
            assert_eq!(err.code.as_deref(), Some("accio_tool_protocol"));
            assert!(err.message.contains("AskUserQuestion"));
            assert!(err.message.contains("JSON 对象"));
            assert!(!err.message.contains("not"));
        }
    }

    #[test]
    fn consecutive_no_id_same_name_calls_do_not_glue_when_first_has_spaced_escape() {
        let mut tools = Tools::default();
        assert!(tools
            .accept(
                &json!({ "name": "AskUserQuestion", "args_json": r#"{"q":"\u7 ed5"}"# }),
                None,
            )
            .is_ok());
        assert!(tools
            .accept(
                &json!({ "name": "AskUserQuestion", "args_json": r#"{"q":"\u7 ed9"}"# }),
                None,
            )
            .is_ok());
        let parts = tools.finish();
        assert!(parts.is_ok());
        if let Ok(parts) = parts {
            assert_eq!(parts.len(), 2);
            assert_eq!(parts[0]["functionCall"]["args"], r#"{"q":"\u7ed5"}"#);
            assert_eq!(parts[1]["functionCall"]["args"], r#"{"q":"\u7ed9"}"#);
        }
    }

    #[test]
    fn chunked_spaced_unicode_escape_across_frames_repairs_on_finish() {
        let mut tools = Tools::default();
        assert!(tools
            .accept(
                &json!({ "id": "call_chunk", "name": "AskUserQuestion", "args_json": r#"{"q":"\u7 "# }),
                None,
            )
            .is_ok());
        assert!(tools
            .accept(
                &json!({ "id": "call_chunk", "name": "AskUserQuestion", "args_json": r#"ed5"}"# }),
                None,
            )
            .is_ok());
        let parts = tools.finish();
        assert!(parts.is_ok());
        if let Ok(parts) = parts {
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0]["functionCall"]["args"], r#"{"q":"\u7ed5"}"#);
        }
    }
}
