//! 从最新原生checkin/token.rs迁移的纯文本提取部分，不执行任何JavaScript。
//! 只接受明确jsToken赋值/同函数形参传入的64至256位偶数长度十六进制值。
//! 活动页HTML按<script>块与decodeURIComponent片段局部容错解码，避免无关位置的非法%XX拖死提取。

const MAX: usize = 1024 * 1024;
const MAX_DECODE_ROUNDS: usize = 3;

pub fn extract(raw: &str) -> Option<String> {
    if raw.len() > MAX {
        return None;
    }
    let text = raw.trim();
    if valid(text) {
        return Some(text.into());
    }
    if text.to_ascii_lowercase().contains("<script") {
        script_token(text)
    } else {
        extract_script(text)
    }
}

fn script_token(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(rel) = lower.get(offset..).and_then(|rest| rest.find("<script")) {
        let start = offset + rel;
        let head = start + "<script".len();
        let Some(&boundary) = lower.as_bytes().get(head) else {
            break;
        };
        if boundary != b'>' && !boundary.is_ascii_whitespace() {
            offset = head;
            continue;
        }
        let Some(gt) = lower.get(head..).and_then(|rest| rest.find('>')) else {
            break;
        };
        let body = head + gt + 1;
        let Some(close) = lower.get(body..).and_then(|rest| rest.find("</script")) else {
            break;
        };
        let end = body + close;
        if let Some(block) = text.get(body..end) {
            if let Some(token) = extract_script(block) {
                return Some(token);
            }
        }
        offset = end + "</script".len();
    }
    None
}

fn extract_script(script: &str) -> Option<String> {
    if let Some(token) = fragment(script) {
        return Some(token);
    }
    for payload in decode_uri_component_args(script) {
        if let Some(token) = decode_and_match(&payload) {
            return Some(token);
        }
    }
    decode_and_match(script)
}

fn decode_and_match(input: &str) -> Option<String> {
    let mut text = input.to_string();
    for _ in 0..=MAX_DECODE_ROUNDS {
        if valid(text.trim()) {
            return Some(text.trim().into());
        }
        if let Some(token) = fragment(&text) {
            return Some(token);
        }
        let decoded = percent_decode_tolerant(&text);
        if decoded == text {
            break;
        }
        text = decoded;
    }
    None
}

fn decode_uri_component_args(script: &str) -> Vec<String> {
    let mut args = Vec::new();
    for (position, _) in script.match_indices("decodeURIComponent").take(64) {
        if position > 0
            && script
                .as_bytes()
                .get(position - 1)
                .is_some_and(|byte| identifier_byte(*byte))
        {
            continue;
        }
        let Some(after) = script
            .get(position + "decodeURIComponent".len()..)
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('('))
            .map(str::trim_start)
        else {
            continue;
        };
        let Some(&quote) = after.as_bytes().first() else {
            continue;
        };
        if !matches!(quote, b'\'' | b'"' | b'`') {
            continue;
        }
        if let Some(inner) = quoted_slice(&after[1..], quote) {
            args.push(inner.to_string());
        }
    }
    args
}

fn quoted_slice(rest: &str, quote: u8) -> Option<&str> {
    let bytes = rest.as_bytes();
    let mut index = 0;
    let mut escaped = false;
    while let Some(&byte) = bytes.get(index) {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == quote {
            return rest.get(..index);
        }
        index += 1;
    }
    None
}

fn fragment(script: &str) -> Option<String> {
    for (position, _) in script.match_indices("jsToken").take(256) {
        if position > 0
            && script
                .as_bytes()
                .get(position - 1)
                .is_some_and(|byte| identifier_byte(*byte))
        {
            continue;
        }
        let Some(value) = script
            .get(position + "jsToken".len()..)
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('='))
        else {
            continue;
        };
        if let Some((token, _)) = literal(value) {
            return Some(token.into());
        }
        let Some((variable, _)) = identifier(value) else {
            continue;
        };
        let Some(prefix) = script.get(..position) else {
            continue;
        };
        let Some(start) = prefix.rfind("function") else {
            continue;
        };
        let Some(fn_head) = prefix.get(start + "function".len()..) else {
            continue;
        };
        let Some((name, rest)) = identifier(fn_head) else {
            continue;
        };
        let Some(arguments) = rest.trim_start().strip_prefix('(') else {
            continue;
        };
        let Some((parameter, rest)) = identifier(arguments) else {
            continue;
        };
        if parameter != variable {
            continue;
        }
        let Some(body) = rest
            .trim_start()
            .strip_prefix(')')
            .and_then(|rest| rest.trim_start().strip_prefix('{'))
        else {
            continue;
        };
        if body.contains('}') {
            continue;
        }
        if let Some(after) = script.get(position..) {
            if let Some(token) = call(after, name) {
                return Some(token);
            }
        }
    }
    None
}

fn call(script: &str, name: &str) -> Option<String> {
    for (position, _) in script.match_indices(name).take(1024) {
        if position > 0
            && script
                .as_bytes()
                .get(position - 1)
                .is_some_and(|byte| identifier_byte(*byte) || *byte == b'.')
        {
            continue;
        }
        let Some(argument) = script
            .get(position + name.len()..)
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('('))
        else {
            continue;
        };
        let Some((token, rest)) = literal(argument) else {
            continue;
        };
        if rest.trim_start().starts_with(')') {
            return Some(token.into());
        }
    }
    None
}

fn identifier(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let first = *text.as_bytes().first()?;
    if !first.is_ascii_alphabetic() && first != b'_' && first != b'$' {
        return None;
    }
    let end = text
        .bytes()
        .take_while(|byte| identifier_byte(*byte))
        .count();
    Some((text.get(..end)?, text.get(end..)?))
}

fn identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn literal(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let quote = *text.as_bytes().first()?;
    if !matches!(quote, b'\'' | b'"' | b'`') {
        return None;
    }
    let rest = text.get(1..)?;
    let end = rest.find(quote as char)?;
    let token = rest.get(..end)?;
    valid(token).then_some((token, rest.get(end + 1..)?))
}

fn valid(token: &str) -> bool {
    (64..=256).contains(&token.len())
        && token.len().is_multiple_of(2)
        && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn percent_byte(bytes: &[u8], index: usize) -> Option<u8> {
    if bytes.get(index).copied() != Some(b'%') {
        return None;
    }
    let high = hex(*bytes.get(index + 1)?)?;
    let low = hex(*bytes.get(index + 2)?)?;
    Some(high * 16 + low)
}

fn percent_decode_tolerant(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(byte) = percent_byte(bytes, index) {
            if byte < 0x80 {
                out.push(char::from(byte));
                index += 3;
                continue;
            }
            let start = index;
            let mut run = Vec::new();
            while let Some(next) = percent_byte(bytes, index).filter(|next| *next >= 0x80) {
                run.push(next);
                index += 3;
            }
            if let Ok(decoded) = std::str::from_utf8(&run) {
                out.push_str(decoded);
            } else if let Some(original) = text.get(start..index) {
                out.push_str(original);
            }
            continue;
        }
        if let Some(ch) = text.get(index..).and_then(|rest| rest.chars().next()) {
            out.push(ch);
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_HEX: &str = "9C98A1B2C3D4E5F60123456789ABCDEF9C98A1B2C3D4E5F60123456789ABCDEF9C98A1B2C3D4E5F60123456789ABCDEF";

    #[test]
    fn extracts_tokens_with_double_single_and_backtick_delimiters() {
        let double_quoted = format!(
            r#"<html><script>try{{eval(decodeURIComponent("function%20fn%28a%29%7Bwindow.jsToken%20%3D%20a%7D%3Bfn%28%22{SAMPLE_HEX}%22%29"))}}catch(o){{}}</script></html>"#
        );
        let backtick = format!(
            r#"<html><script>eval(decodeURIComponent(`function%20fn%28a%29%7Bwindow.jsToken%20%3D%20a%7D%3Bfn%28%22{SAMPLE_HEX}%22%29`))</script></html>"#
        );
        let single_quoted = format!(
            r#"<html><script>eval(decodeURIComponent('function%20fn%28a%29%7Bwindow.jsToken%20%3D%20a%7D%3Bfn%28%27{SAMPLE_HEX}%27%29'))</script></html>"#
        );
        let direct_backtick = format!(r#"<script>window.jsToken = `{SAMPLE_HEX}`;</script>"#);

        assert_eq!(SAMPLE_HEX.len(), 96);
        assert_eq!(extract(&double_quoted).as_deref(), Some(SAMPLE_HEX));
        assert_eq!(extract(&backtick).as_deref(), Some(SAMPLE_HEX));
        assert_eq!(extract(&single_quoted).as_deref(), Some(SAMPLE_HEX));
        assert_eq!(extract(&direct_backtick).as_deref(), Some(SAMPLE_HEX));
    }

    #[test]
    fn ignores_invalid_percent_utf8_elsewhere_in_html_and_same_script() {
        let html = format!(
            concat!(
                r#"<html><head><link href="/legacy?q=%B0%D9&bad=%FF&trunc=%E0%A4%A"></head>"#,
                r#"<script>var noise = "%FF%E0%A4%A";</script>"#,
                r#"<script>var bad = "%FF%E0%A4%A"; eval(decodeURIComponent(`function%20fn%28a%29%7Bwindow.jsToken%20%3D%20a%7D%3Bfn%28%22{token}%22%29`));</script>"#,
                r#"</html>"#
            ),
            token = SAMPLE_HEX
        );
        assert_eq!(extract(&html).as_deref(), Some(SAMPLE_HEX));
    }

    #[test]
    fn returns_none_when_no_valid_token_exists() {
        assert_eq!(
            extract(r#"<html><script>var other = "1234"; var bad = "%FF";</script></html>"#),
            None
        );
        assert_eq!(
            extract(r#"<script>window.jsToken = "ABCDEF";</script>"#),
            None
        );
        assert_eq!(
            extract(&format!(r#"<script>window.notjsToken = "{SAMPLE_HEX}";</script>"#)),
            None
        );
    }
}
