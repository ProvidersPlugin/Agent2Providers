use super::*;
use crate::json;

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

fn run_utf8_byte_chunks(
    input: &str,
    allowed: &[&str],
    step: usize,
) -> (String, Vec<TextToolCall>, bool) {
    let mut parser = TextToolParser::new(allowed.iter().copied());
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut idx = 0;
    while idx < input.len() {
        let mut next = (idx + step).min(input.len());
        while next < input.len() && !input.is_char_boundary(next) {
            next += 1;
        }
        let out = parser.push(&input[idx..next]).unwrap();
        text.push_str(&out.text);
        calls.extend(out.calls);
        idx = next;
    }
    let tail = parser.finish().unwrap();
    text.push_str(&tail.text);
    calls.extend(tail.calls);
    (text, calls, parser.had_truncated_call())
}

fn assert_splits_match_whole(input: &str, allowed: &[&str]) -> (String, Vec<TextToolCall>, bool) {
    let baseline = run_chunks(input, allowed, 0);
    for step in [1, 2, 3, 5, 7] {
        let char_res = run_chunks(input, allowed, step);
        assert_eq!(
            char_res, baseline,
            "char step={step} 与整段结果不一致，input={input:?}"
        );
        let byte_res = run_utf8_byte_chunks(input, allowed, step);
        assert_eq!(
            byte_res, baseline,
            "byte step={step} 与整段结果不一致，input={input:?}"
        );
    }
    baseline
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

#[test]
fn issue_1237_parses_flat_tool_search_prose_and_defer_execute_tool() {
    let input = concat!(
        "我先搜索需要的工具。\n",
        "<tool_search>\n",
        "{\"tool_names\":[\"exec_command\"]}\n",
        "</tool_search>\n",
        "接下来执行命令。\n",
        "<defer_execute_tool>\n",
        "{\n",
        "  \"toolName\": \"exec_command\",\n",
        "  \"params\": {\n",
        "    \"cmd\": \"git status\",\n",
        "    \"cwd\": \"/workspace\"\n",
        "  }\n",
        "}\n",
        "</defer_execute_tool>"
    );
    let allowed = &["ToolSearch", "DeferExecuteTool", "exec_command"];
    let (text, calls, trunc) = assert_splits_match_whole(input, allowed);
    assert!(!trunc);
    assert_eq!(text, "我先搜索需要的工具。\n\n接下来执行命令。\n");
    assert_eq!(
        calls,
        vec![
            TextToolCall {
                name: "ToolSearch".into(),
                arguments: json!({ "tool_names": ["exec_command"] }),
            },
            TextToolCall {
                name: "DeferExecuteTool".into(),
                arguments: json!({
                    "toolName": "exec_command",
                    "params": {
                        "cmd": "git status",
                        "cwd": "/workspace"
                    }
                }),
            },
        ]
    );
}

#[test]
fn issue_1237_parses_tool_use_with_parameter_and_canonicalizes_names() {
    let samples = [
        (
            "<tool_use name=\"ToolSearch\">\n<parameter name=\"tool_names\">[\"exec_command\"]</parameter>\n</tool_use>",
            "ToolSearch",
            json!({ "tool_names": ["exec_command"] }),
        ),
        (
            "<tool_use name=\"tool_search\">\n<parameter name=\"tool_names\" string=\"false\">[\"exec_command\"]</parameter>\n</tool_use>",
            "ToolSearch",
            json!({ "tool_names": ["exec_command"] }),
        ),
        (
            "<TOOL_USE\n  id='u1'\n  NAME='defer_execute_tool'\n>\n  <antml:parameter name='toolName' string='true'>exec_command</antml:parameter>\n  <antml:parameter name='params'>{\"cmd\":\"pwd\"}</antml:parameter>\n</TOOL_USE>",
            "DeferExecuteTool",
            json!({ "toolName": "exec_command", "params": { "cmd": "pwd" } }),
        ),
        (
            "<ToolSearch>\n{\"tool_names\":[\"exec_command\"]}\n</ToolSearch>",
            "ToolSearch",
            json!({ "tool_names": ["exec_command"] }),
        ),
        (
            "<DeferExecuteTool>\n<parameter name=\"toolName\" string=\"true\">exec_command</parameter>\n<parameter name=\"params\">{\"cmd\":\"ls\"}</parameter>\n</DeferExecuteTool>",
            "DeferExecuteTool",
            json!({ "toolName": "exec_command", "params": { "cmd": "ls" } }),
        ),
        (
            "<tool_use name=\"ExecCommand\">\n{\"cmd\":\"echo hi\"}\n</tool_use>",
            "exec_command",
            json!({ "cmd": "echo hi" }),
        ),
    ];

    let allowed = &["ToolSearch", "DeferExecuteTool", "exec_command"];
    for (sample, expected_name, expected_args) in samples {
        let (text, calls, trunc) = assert_splits_match_whole(sample, allowed);
        assert!(!trunc, "sample={sample}");
        assert_eq!(text, "", "sample={sample}");
        assert_eq!(
            calls,
            vec![TextToolCall {
                name: expected_name.into(),
                arguments: expected_args,
            }],
            "sample={sample}"
        );
    }
}

#[test]
fn parses_tool_use_variants_self_closing_empty_unnamed_and_string_true() {
    let allowed = &["ToolSearch", "exec_command", "create_user", "ping"];

    // 自闭合与空体
    let (text, calls, trunc) = assert_splits_match_whole(
        "<tool_use id=\"1\" name='ping' />\n<tool_use name=\"ping\"></tool_use>",
        allowed,
    );
    assert!(!trunc);
    assert_eq!(text, "");
    assert_eq!(
        calls,
        vec![
            TextToolCall {
                name: "ping".into(),
                arguments: json!({}),
            },
            TextToolCall {
                name: "ping".into(),
                arguments: json!({}),
            },
        ]
    );

    // 无 name 属性，体内为 JSON 信封
    let (text, calls, trunc) = assert_splits_match_whole(
        "准备搜索。\n<tool_use>\n{\"name\":\"tool_search\",\"arguments\":{\"tool_names\":[\"exec_command\"]}}\n</tool_use>",
        allowed,
    );
    assert!(!trunc);
    assert_eq!(text, "准备搜索。\n");
    assert_eq!(
        calls,
        vec![TextToolCall {
            name: "ToolSearch".into(),
            arguments: json!({ "tool_names": ["exec_command"] }),
        }]
    );

    // 有 name 属性且参数对象里恰好包含名为 "name" 的业务字段，不被误当信封解包
    let (text, calls, trunc) = assert_splits_match_whole(
        "<tool_use name=\"create_user\">{\"name\":\"Alice\",\"age\":30}</tool_use>",
        allowed,
    );
    assert!(!trunc);
    assert_eq!(text, "");
    assert_eq!(
        calls,
        vec![TextToolCall {
            name: "create_user".into(),
            arguments: json!({ "name": "Alice", "age": 30 }),
        }]
    );

    // string="true" 强制保留数字字符串，流尾缺闭合但 JSON 完整可容错提取
    let (text, calls, trunc) = assert_splits_match_whole(
        "<tool_use name=\"exec_command\"><parameter name=\"port\" string=\"true\">8080</parameter><parameter name=\"retry\" string=\"false\">3</parameter></tool_use>",
        allowed,
    );
    assert!(!trunc);
    assert_eq!(text, "");
    assert_eq!(
        calls,
        vec![TextToolCall {
            name: "exec_command".into(),
            arguments: json!({ "port": "8080", "retry": 3 }),
        }]
    );

    let (text, calls, trunc) = assert_splits_match_whole(
        "<tool_use name=\"exec_command\">\n{\"cmd\":\"whoami\"}",
        allowed,
    );
    assert!(!trunc);
    assert_eq!(text, "");
    assert_eq!(
        calls,
        vec![TextToolCall {
            name: "exec_command".into(),
            arguments: json!({ "cmd": "whoami" }),
        }]
    );
}

#[test]
fn does_not_truncate_when_payload_contains_closing_tags() {
    let allowed = &["DeferExecuteTool", "write_file"];
    let xml_nested = concat!(
        "<tool_use name=\"write_file\">\n",
        "<parameter name=\"path\" string=\"true\">doc.md</parameter>\n",
        "<parameter name=\"content\" string=\"true\">正文含 </tool_use> 与 </defer_execute_tool> 及 a < b</parameter>\n",
        "</tool_use>"
    );
    let (text, calls, trunc) = assert_splits_match_whole(xml_nested, allowed);
    assert!(!trunc);
    assert_eq!(text, "");
    assert_eq!(
        calls,
        vec![TextToolCall {
            name: "write_file".into(),
            arguments: json!({
                "path": "doc.md",
                "content": "正文含 </tool_use> 与 </defer_execute_tool> 及 a < b"
            }),
        }]
    );

    let json_nested = concat!(
        "<defer_execute_tool>\n",
        "{\n",
        "  \"toolName\": \"write_file\",\n",
        "  \"params\": {\n",
        "    \"content\": \"注意字符串内的 </defer_execute_tool> 和 \\\"}\\\" 不可截断\"\n",
        "  }\n",
        "}\n",
        "</defer_execute_tool>"
    );
    let (text, calls, trunc) = assert_splits_match_whole(json_nested, allowed);
    assert!(!trunc);
    assert_eq!(text, "");
    assert_eq!(
        calls,
        vec![TextToolCall {
            name: "DeferExecuteTool".into(),
            arguments: json!({
                "toolName": "write_file",
                "params": {
                    "content": "注意字符串内的 </defer_execute_tool> 和 \"}\" 不可截断"
                }
            }),
        }]
    );
}

#[test]
fn guards_markdown_fences_inline_code_and_blockquotes_for_new_tags() {
    let allowed = &["ToolSearch", "DeferExecuteTool", "exec_command"];
    let samples = [
        "<tool_use name=\"ToolSearch\"><parameter name=\"tool_names\">[\"exec_command\"]</parameter></tool_use>",
        "<tool_search>{\"tool_names\":[\"exec_command\"]}</tool_search>",
        "<defer_execute_tool>{\"toolName\":\"exec_command\",\"params\":{}}</defer_execute_tool>",
    ];
    for sample in samples {
        for doc in [
            format!("文档：\n```xml\n{sample}\n```\n完。"),
            format!("行内 `{sample}` 演示。"),
            format!("引用：\n> {sample}\n完。"),
        ] {
            let (text, calls, trunc) = assert_splits_match_whole(&doc, allowed);
            assert!(!trunc, "doc={doc}");
            assert!(calls.is_empty(), "不应解析引用/代码内标签: {doc}");
            assert_eq!(text, doc);
        }
    }
}

#[test]
fn enforces_strict_allowlist_and_meta_tag_gating_without_buffering() {
    // 1) 未在白名单的 <tool_use name="unknown"> 与无 name 未知工具整段原样放行
    let allowed = &["exec_command"];
    let unknown_named =
        "<tool_use name=\"unknown\"><parameter name=\"a\">1</parameter></tool_use>";
    let (text, calls, trunc) = assert_splits_match_whole(unknown_named, allowed);
    assert!(!trunc);
    assert!(calls.is_empty());
    assert_eq!(text, unknown_named);

    let unknown_unnamed =
        "<tool_use>{\"name\":\"unknown\",\"arguments\":{\"a\":1}}</tool_use>";
    let (text, calls, trunc) = assert_splits_match_whole(unknown_unnamed, allowed);
    assert!(!trunc);
    assert!(calls.is_empty());
    assert_eq!(text, unknown_unnamed);

    // 2) 未注册 ToolSearch / DeferExecuteTool 时扁平标签原样放行且不缓冲
    let flat_doc = "<tool_search>{\"tool_names\":[\"exec_command\"]}</tool_search>\n<defer_execute_tool>{\"toolName\":\"exec_command\",\"params\":{}}</defer_execute_tool>";
    let (text, calls, trunc) = assert_splits_match_whole(flat_doc, allowed);
    assert!(!trunc);
    assert!(calls.is_empty());
    assert_eq!(text, flat_doc);

    // 验证未注册时连未闭合的 <defer_execute_tool 前缀也不缓冲，立刻输出
    let mut parser = TextToolParser::new(["exec_command"]);
    let out = parser.push("<defer_execute_tool").unwrap();
    assert_eq!(out.text, "<defer_execute_tool");
    assert!(out.calls.is_empty());
    assert!(!out.holding_call);
    assert!(!parser.is_buffering());

    let out = parser.push("<tool_search").unwrap();
    assert_eq!(out.text, "<tool_search");
    assert!(out.calls.is_empty());
    assert!(!out.holding_call);
    assert!(!parser.is_buffering());

    // 3) 即使已注册普通工具如 input / code，也不泛化为任意 XML 标签
    let html_doc = "<input>{\"a\":1}</input><code>{\"b\":2}</code>";
    let (text, calls, trunc) = assert_splits_match_whole(html_doc, &["input", "code"]);
    assert!(!trunc);
    assert!(calls.is_empty());
    assert_eq!(text, html_doc);
}

#[test]
fn immediately_falls_back_on_unclosed_prose_without_stalling_or_502() {
    let cases = [
        "<tool_use name=\"exec_command\">这是普通讨论，不会卡流",
        "<tool_use name=\"exec_command\">   <div>普通 HTML 段落</div>",
        "<tool_use name=\"exec_command\">{ 这不是合法 JSON",
        "<tool_use>普通文本而非 JSON",
        "<tool_search>我想说明一下 tool_search 的用法",
        "<defer_execute_tool>这里只讨论 defer_execute_tool",
    ];
    let allowed = &["ToolSearch", "DeferExecuteTool", "exec_command"];
    for sample in cases {
        let mut parser = TextToolParser::new(allowed.iter().copied());
        let out = parser.push(sample).unwrap();
        assert_eq!(out.text, sample, "应在 finish 前立即吐出正文: {sample}");
        assert!(out.calls.is_empty());
        assert!(!out.holding_call);
        assert!(!parser.is_buffering());
        let tail = parser.finish().unwrap();
        assert_eq!(tail.text, "");
        assert!(tail.calls.is_empty());
        assert!(!parser.had_truncated_call());

        let (text, calls, trunc) = assert_splits_match_whole(sample, allowed);
        assert!(!trunc);
        assert!(calls.is_empty());
        assert_eq!(text, sample);
    }
}

#[test]
fn strips_stray_closers_only_after_tag_and_preserves_in_normal_prose() {
    let allowed = &["ToolSearch", "DeferExecuteTool", "exec_command"];

    // 紧跟工具调用后的孤立闭合尾渣（大小写不敏感）被清理
    let with_stray = concat!(
        "<tool_use name=\"exec_command\">{\"cmd\":\"ls\"}</tool_use>\n",
        "</TOOL_USE>\n",
        "<tool_search>{\"tool_names\":[\"exec_command\"]}</tool_search></ToolSearch>\n",
        "<defer_execute_tool>{\"toolName\":\"exec_command\",\"params\":{}}</defer_execute_tool></DEFER_EXECUTE_TOOL>"
    );
    let (text, calls, trunc) = assert_splits_match_whole(with_stray, allowed);
    assert!(!trunc);
    assert_eq!(text, "");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].name, "exec_command");
    assert_eq!(calls[1].name, "ToolSearch");
    assert_eq!(calls[2].name, "DeferExecuteTool");

    // 普通正文中的闭合标签字面量不被误删
    let normal_prose = "请用 </tool_use>、</tool_search> 和 </defer_execute_tool> 闭合。";
    let (text, calls, trunc) = assert_splits_match_whole(normal_prose, allowed);
    assert!(!trunc);
    assert!(calls.is_empty());
    assert_eq!(text, normal_prose);
}

#[test]
fn reports_truncation_only_for_real_truncated_calls() {
    let allowed = &["ToolSearch", "DeferExecuteTool", "exec_command"];

    for truncated in [
        "<tool_use name=\"exec_command\"><parameter name=\"cmd\">ls",
        "<tool_use name=\"exec_command\">{\"cmd\":\"ls",
        "<tool_search>{\"tool_names\":[\"exec",
        "<defer_execute_tool>{\"toolName\":\"exec_command\"",
        "<tool_use>{\"name\":\"exec_command\",\"arguments\":{\"cmd\":\"ls",
    ] {
        let (_, calls, trunc) = assert_splits_match_whole(truncated, allowed);
        assert!(calls.is_empty(), "truncated={truncated}");
        assert!(trunc, "应标记为截断: {truncated}");
    }
}
