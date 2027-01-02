use super::*;

const PNG_1X1: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

#[test]
fn crc32_matches_ieee_802_3_standard_vector() {
    assert_eq!(crc32_hex(b"123456789"), "cbf43926");
    assert_eq!(crc32_hex(b""), "00000000");
}

#[test]
fn flattens_only_active_turn_images_and_marks_unuploadable_links() {
    let messages = vec![
        json!({ "role": "system", "content": "You are helpful." }),
        json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "older turn" },
                { "type": "image_url", "image_url": { "url": PNG_1X1 } }
            ]
        }),
        json!({ "role": "assistant", "content": "seen older" }),
        json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "current screenshot" },
                { "type": "image_url", "image_url": { "url": PNG_1X1 } }
            ]
        }),
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{ "id": "tc1", "function_call": { "name": "read", "arguments": "{}" } }]
        }),
        json!({ "role": "tool", "tool_call_id": "tc1", "content": "ok" }),
    ];

    let flat = flatten_messages(&messages, true).expect("flatten ok");
    assert_eq!(flat.system, "You are helpful.");
    assert!(!flat.has_unuploadable);
    // 旧轮图片不上传，保留历史占位；最新连续 user 段的图片在工具结果续轮中仍被保留上传。
    assert_eq!(flat.images.len(), 1);
    assert_eq!(flat.images[0].mime, "image/png");
    assert_eq!(flat.images[0].ext, "png");
    assert!(flat.prompt.contains(OLD_IMAGE_PLACEHOLDER));
    assert!(flat.prompt.contains("[Image #1]"));

    // 外链图片在最新一轮出现时必须标记 has_unuploadable，绝不静默丢图。
    let with_link = vec![json!({
        "role": "user",
        "content": [
            { "type": "text", "text": "look" },
            { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
        ]
    })];
    let link_flat = flatten_messages(&with_link, true).expect("flatten link");
    assert!(link_flat.has_unuploadable);
    assert!(link_flat.images.is_empty());
}

#[test]
fn build_put_url_validates_https_and_rejects_traversal() {
    assert_eq!(
        build_put_url("tos-cn-beijing.volces.com", "tos-cn-i-abc/img.png").unwrap(),
        "https://tos-cn-beijing.volces.com/tos-cn-i-abc/img.png"
    );
    assert_eq!(
        build_put_url("https://tos-d-x-hl.snssdk.com/", "/a/b.jpg").unwrap(),
        "https://tos-d-x-hl.snssdk.com/a/b.jpg"
    );
    assert!(build_put_url("http://insecure.example.com", "a.png").is_err());
    assert!(build_put_url("tos-cn-beijing.volces.com", "../secret").is_err());
    let bad = build_put_url("user:pass@tos-cn-beijing.volces.com", "a.png").unwrap_err();
    assert_eq!(bad.code.as_deref(), Some("trae_image_upload_failed"));
}

#[test]
fn maps_apply_and_put_upload_errors_by_stage() {
    // 阶段 1 传输：保留 aborted / timeout，forbidden 统一 502 并提示接口未授权。
    assert_eq!(
        map_upload_apply_transport(Error::http(499, "cancel").with_code("aborted"))
            .code
            .as_deref(),
        Some("aborted")
    );
    assert_eq!(
        map_upload_apply_transport(Error::http(504, "timeout").with_code("timeout"))
            .code
            .as_deref(),
        Some("timeout")
    );
    let apply_forbidden =
        map_upload_apply_transport(Error::http(403, "denied").with_code("forbidden"));
    assert_eq!(apply_forbidden.status, Some(502));
    assert_eq!(apply_forbidden.code.as_deref(), Some("trae_image_upload_failed"));
    assert_eq!(apply_forbidden.message, "Trae 图片上传接口未获插件授权");

    // 阶段 1 响应：保留 trae_session_expired，403/4011 等转为 trae_image_upload_failed。
    assert_eq!(
        map_upload_apply_response(401, &json!({ "code": 1001 }))
            .code
            .as_deref(),
        Some("trae_session_expired")
    );
    let apply_4011 = map_upload_apply_response(
        403,
        &json!({ "code": 4011, "message": "access_rejected Bearer tok" }),
    );
    assert_eq!(apply_4011.status, Some(403));
    assert_eq!(apply_4011.code.as_deref(), Some("trae_image_upload_failed"));
    assert_eq!(apply_4011.upstream_code, Some(4011));
    assert_eq!(
        apply_4011.message,
        "Trae 图片上传地址申请失败（HTTP 403，业务码 4011）"
    );

    let read_html = map_upload_apply_read_error(403, errors::upstream(403, &Value::Null));
    assert_eq!(read_html.status, Some(403));
    assert_eq!(read_html.code.as_deref(), Some("trae_image_upload_failed"));
    assert_eq!(read_html.message, "Trae 图片上传地址申请失败（HTTP 403）");

    // 阶段 2 直传：forbidden 统一 502 并区分未授权 vs DNS 私网拦截，timeout 保留，非 2xx 带 HTTP 码。
    let put_forbidden = map_upload_put_transport(
        Error::http(403, "denied").with_code("forbidden"),
        Some("tos-cn-beijing.ivolces.com"),
    );
    assert_eq!(put_forbidden.status, Some(502));
    assert_eq!(put_forbidden.code.as_deref(), Some("trae_image_upload_failed"));
    assert_eq!(
        put_forbidden.message,
        "Trae 图片上传目标域名（tos-cn-beijing.ivolces.com）未获插件授权"
    );
    let put_private = map_upload_put_transport(
        Error::http(403, "插件通配域名解析到本机、私网或保留地址，已停止连接")
            .with_code("forbidden"),
        Some("tos-cn-beijing.ivolces.com"),
    );
    assert_eq!(put_private.status, Some(502));
    assert_eq!(
        put_private.message,
        "Trae 图片上传目标域名（tos-cn-beijing.ivolces.com）解析到受限内网地址，已拦截直连"
    );
    let put_no_host =
        map_upload_put_transport(Error::http(403, "denied").with_code("forbidden"), None);
    assert_eq!(put_no_host.status, Some(502));
    assert_eq!(put_no_host.message, "Trae 图片上传目标域名未获插件授权");
    assert_eq!(
        map_upload_put_transport(Error::http(504, "slow").with_code("timeout"), None)
            .code
            .as_deref(),
        Some("timeout")
    );
    let put_503 = map_upload_put_status(503);
    assert_eq!(put_503.status, Some(502));
    assert_eq!(put_503.code.as_deref(), Some("trae_image_upload_failed"));
    assert_eq!(put_503.message, "Trae 图片直传失败（HTTP 503）");
}

#[test]
fn collects_upload_hosts_sanitizes_host_and_falls_back_across_candidates() {
    let hosts = collect_upload_hosts(Some(&json!([
        "  ",
        "tos-a.ivolces.com",
        { "host": "https://tos-a.ivolces.com/" },
        { "domain": "tos-b.bytetos.com" },
        "tos-a.ivolces.com\nInjected",
        { "upload_host": "tos-c.byteimg.com" }
    ])));
    assert_eq!(
        hosts,
        vec!["tos-a.ivolces.com", "tos-b.bytetos.com", "tos-c.byteimg.com"]
    );

    // store_uri 本身已是完整 URL 时直接单元素目标列表；http:// 直接拒绝。
    assert_eq!(
        resolve_put_urls(&hosts, "https://direct.volces.com/k/1.png?sig=tok").unwrap(),
        vec!["https://direct.volces.com/k/1.png?sig=tok"]
    );
    assert!(resolve_put_urls(&hosts, "http://direct.volces.com/k/1.png").is_err());

    // 脱敏 host 剥离凭据/路径/查询并拒绝非法 host。
    assert_eq!(
        extract_safe_host("https://user:pass@TOS-A.Ivolces.Com:443/obj?X-Tos-Sig=secret#f")
            .as_deref(),
        Some("tos-a.ivolces.com")
    );
    assert_eq!(extract_safe_host("https://localhost/a"), None);
    assert_eq!(extract_safe_host("https://[::1]/a"), None);

    // 第一个被拒、第二个 200 时顺延成功。
    let urls = resolve_put_urls(&hosts, "k/1.png").unwrap();
    let mut tried = Vec::new();
    upload_put_with_fallback(&urls, |u| {
        tried.push(u.to_string());
        if tried.len() == 1 {
            Err(Error::http(403, "denied").with_code("forbidden"))
        } else {
            Ok(200)
        }
    })
    .expect("fallback should succeed on second host");
    assert_eq!(tried.len(), 2);

    // 全部未授权时去重并最多汇总 3 个脱敏 host（502）；有 HTTP 错误时优先保留具体状态码。
    let four = vec![
        "https://a.example.com/x?sig=1".to_string(),
        "https://b.example.com/x?sig=2".to_string(),
        "https://c.example.com/x?sig=3".to_string(),
        "https://d.example.com/x?sig=4".to_string(),
    ];
    let all_forbidden = upload_put_with_fallback(&four, |_| {
        Err(Error::http(403, "未授权").with_code("forbidden"))
    })
    .unwrap_err();
    assert_eq!(all_forbidden.status, Some(502));
    assert_eq!(
        all_forbidden.message,
        "Trae 图片上传目标域名（a.example.com、b.example.com、c.example.com）未获插件授权"
    );
    assert!(!all_forbidden.message.contains("sig="));

    let with_http = upload_put_with_fallback(&four[..2], |u| {
        if u.contains("a.example.com") {
            Err(Error::http(403, "未授权").with_code("forbidden"))
        } else {
            Ok(503)
        }
    })
    .unwrap_err();
    assert_eq!(with_http.message, "Trae 图片直传失败（HTTP 503）");

    // 私网拦截单独提示，aborted 立即终止。
    let priv_err = upload_put_with_fallback(&four[..1], |_| {
        Err(Error::http(403, "解析到本机或私网").with_code("forbidden"))
    })
    .unwrap_err();
    assert_eq!(priv_err.status, Some(502));
    assert_eq!(
        priv_err.message,
        "Trae 图片上传目标域名（a.example.com）解析到受限内网地址，已拦截直连"
    );
    let mut abort_calls = 0usize;
    let aborted = upload_put_with_fallback(&four[..2], |_| {
        abort_calls += 1;
        Err(Error::http(499, "cancel").with_code("aborted"))
    })
    .unwrap_err();
    assert_eq!(abort_calls, 1);
    assert_eq!(aborted.code.as_deref(), Some("aborted"));
}
