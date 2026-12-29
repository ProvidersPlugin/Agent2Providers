use super::*;
use agent2api_wasm_sdk::settings::{Group, Schema};

fn sample_capabilities() -> Value {
    json!({
        "code": 0,
        "msg": "OK",
        "data": {
            "capabilities": [
                { "key": "video.generate", "models": [{ "model_id": "kling-video-v3" }] },
                {
                    "key": "image.generate",
                    "default_model": "hy-image-3.5",
                    "models": [
                        {
                            "model_id": "hy-image-3.5-preview",
                            "label": "Hunyuan Image 3.5 Preview",
                            "capabilities": {
                                "supportedTools": ["text_to_image", "edit_image"],
                                "maxReferenceImages": 10,
                                "allowedResolutions": ["1K", "1.5K", "2K"],
                                "aspectRatios": ["1:1", "16:9"],
                                "aspectRatioSizes": {
                                    "1:1": { "1K": "1024x1024", "2K": "2048x2048" },
                                    "16:9": { "2K": "1920x1080" }
                                },
                                "supportsWatermark": true,
                                "watermarkFootnoteValues": { "enable": "", "disable": "0" }
                            }
                        },
                        {
                            "model_id": "hy-image-3.5",
                            "label": "Hunyuan Image 3.5",
                            "capabilities": {
                                "supportedTools": ["text_to_image", "edit_image"],
                                "maxReferenceImages": 5,
                                "allowedResolutions": ["2K"],
                                "aspectRatios": ["1:1", "16:9"],
                                "aspectRatioSizes": {
                                    "1:1": { "2K": "2048x2048" },
                                    "16:9": { "2K": "2560x1440" }
                                },
                                "sizeConstraint": { "minPixels": 3_686_400, "maxPixels": 4_194_304 },
                                "supportsWatermark": false
                            }
                        },
                        {
                            "id": "minimax-image-h3",
                            "name": "MiniMax Image H3",
                            "capabilities": {
                                "maxReferenceImages": 16,
                                "allowedSizes": ["1024x1024", "2048x2048"],
                                "supportsWatermark": false
                            }
                        },
                        {
                            "id": "kling-image-v4",
                            "name": "Kling Image 4.0",
                            "capabilities": {
                                "supportedTools": ["text_to_image"],
                                "maxReferenceImages": 10,
                                "aspectRatioSizes": [
                                    { "aspect_ratio": "1:1", "resolution": "2K", "size": "2048x2048" }
                                ],
                                "supportsWatermark": false
                            }
                        },
                        {
                            "id": "ignored-model",
                            "capabilities": { "supportedTools": ["video_only"] }
                        }
                    ]
                }
            ]
        }
    })
}

#[test]
fn settings_schema_and_group_match_sdk_strict_types() {
    let schema: Schema =
        serde_json::from_value(settings_schema()).expect("schema should deserialize");
    let group: Group = serde_json::from_value(settings_group()).expect("group should deserialize");
    assert_eq!(schema.version, 1);
    assert!(!schema.runtime_overrides);
    assert_eq!(schema.fields.len(), 1);
    assert_eq!(schema.fields[0].key, SETTING_WATERMARK_KEY);
    assert_eq!(schema.fields[0].default, json!(WATERMARK_OFF));
    assert_eq!(group.label, json!("WorkBuddy 国内版"));
}

#[test]
fn parse_capabilities_puts_default_first_and_supports_both_shapes() {
    let models = parse_capabilities(&sample_capabilities());
    assert_eq!(models.len(), 4);
    assert_eq!(models[0]["id"], "hy-image-3.5");
    assert_eq!(models[0]["workbuddyImageApi"], "miora");
    assert_eq!(models[0]["mioraCapabilities"]["isDefault"], true);
    assert_eq!(models[0]["supports_image_generation"], true);
    assert_eq!(models[0]["supports_image_editing"], true);
    assert_eq!(models[0]["supportsImages"], true);
    assert_eq!(models[3]["id"], "kling-image-v4");
    assert_eq!(models[3]["supports_image_generation"], true);
    assert_eq!(models[3]["supports_image_editing"], false);
    assert_eq!(models[3]["supportsImages"], false);
    assert_eq!(
        models[3]["mioraCapabilities"]["aspectRatioSizes"]["1:1"]["2K"],
        "2048x2048"
    );
}

#[test]
fn parse_capabilities_accepts_object_map_and_top_level_shapes() {
    let mapped = json!({
        "capabilities": {
            "image.generate": {
                "models": [{ "id": "hy-image-3.5", "capabilities": { "supportsWatermark": false } }]
            }
        }
    });
    assert_eq!(parse_capabilities(&mapped).len(), 1);
    let direct = json!({
        "key": "image.generate",
        "models": [{ "id": "hy-image-3.5" }]
    });
    assert_eq!(parse_capabilities(&direct).len(), 1);
}

#[test]
fn plan_size_maps_hy_image_and_filters_invalid_constraints() {
    let models = parse_capabilities(&sample_capabilities());
    let hy_caps = &models[0]["mioraCapabilities"];
    assert_eq!(
        plan_size("hy-image-3.5", Some(hy_caps), Some("auto")),
        SizePlan::Size("2048x2048".into())
    );
    assert_eq!(
        plan_size("hy-image-3.5", Some(hy_caps), Some("1024x1024")),
        SizePlan::Size("2048x2048".into())
    );
    assert_eq!(
        plan_size("hy-image-3.5", Some(hy_caps), Some("1280x720")),
        SizePlan::Size("2560x1440".into())
    );

    let illegal_candidates = json!({
        "allowedSizes": ["512x512", "1024x1024"],
        "sizeConstraint": { "minPixels": 3_686_400, "maxPixels": 4_194_304 }
    });
    assert_eq!(
        plan_size("hy-image-3.5", Some(&illegal_candidates), Some("1024x1024")),
        SizePlan::Size("1920x1920".into())
    );

    let ratio_only = json!({
        "aspectRatios": ["1:1", "16:9"],
        "allowedResolutions": ["1K", "2K"],
        "defaultResolution": "2K"
    });
    assert_eq!(
        plan_size("custom-miora", Some(&ratio_only), Some("1280x720")),
        SizePlan::ResolutionAspect {
            resolution: Some("2K".into()),
            aspect_ratio: "16:9".into(),
        }
    );
}

#[test]
fn resolve_footnote_respects_capabilities_policy_and_explicit_input() {
    let models = parse_capabilities(&sample_capabilities());
    let hy_caps = &models[0]["mioraCapabilities"];
    let preview_caps = &models[1]["mioraCapabilities"];
    assert_eq!(resolve_footnote(&json!({}), Some(hy_caps), WATERMARK_OFF), None);
    assert_eq!(
        resolve_footnote(&json!({}), Some(preview_caps), WATERMARK_OFF).as_deref(),
        Some("0")
    );
    assert_eq!(
        resolve_footnote(&json!({}), Some(preview_caps), WATERMARK_DEFAULT),
        None
    );
    assert_eq!(
        resolve_footnote(&json!({ "footnote": "my-tag" }), Some(preview_caps), WATERMARK_OFF)
            .as_deref(),
        Some("my-tag")
    );
}

#[test]
fn build_task_body_keeps_size_and_resolution_mutually_exclusive() {
    let body = build_task_body(
        "hy-image-3.5",
        "a cat",
        &SizePlan::Size("2048x2048".into()),
        &["fk-1".into()],
        None,
    );
    assert_eq!(body["capability"], "image.generate");
    assert_eq!(body["params"]["size"], "2048x2048");
    assert!(body["params"].get("resolution").is_none());
    assert!(body["params"].get("aspect_ratio").is_none());
    assert_eq!(body["params"]["references"], json!([{ "file_key": "fk-1" }]));
    assert!(body["params"].get("footnote").is_none());

    let ratio_body = build_task_body(
        "hy-image-3.5-preview",
        "a dog",
        &SizePlan::ResolutionAspect {
            resolution: Some("2K".into()),
            aspect_ratio: "16:9".into(),
        },
        &[],
        Some("0"),
    );
    assert!(ratio_body["params"].get("size").is_none());
    assert_eq!(ratio_body["params"]["resolution"], "2K");
    assert_eq!(ratio_body["params"]["aspect_ratio"], "16:9");
    assert_eq!(ratio_body["params"]["footnote"], "0");
}

#[test]
fn parse_upload_and_tasks_validate_fields() {
    let reused = parse_upload(&json!({ "data": { "file_key": "k1", "reused": true } })).unwrap();
    assert!(reused.reused);
    assert_eq!(reused.file_key, "k1");

    let fresh = parse_upload(&json!({
        "data": {
            "file_key": "k2",
            "reused": false,
            "upload": {
                "url": "https://ai-corpus-backup-1258344699.cos.ap-beijing.myqcloud.com/up?sig=1",
                "method": "put",
                "headers": { "Content-Type": "image/png" }
            }
        }
    }))
    .unwrap();
    assert_eq!(fresh.method, "PUT");
    assert_eq!(fresh.headers.len(), 1);
    assert!(parse_upload(&json!({
        "data": { "file_key": "k3", "upload": { "url": "http://insecure.example/x", "method": "PUT" } }
    }))
    .is_err());

    let submitted = parse_submitted_task(&json!({
        "code": 0,
        "data": { "task_id": "t-1", "status": "queued", "next_poll_after_ms": 1500 }
    }))
    .unwrap();
    assert_eq!(submitted.task_id, "t-1");
    assert!(!is_terminal_status(&submitted.status));
    assert_eq!(submitted.next_poll_after_ms, Some(1500));

    let tasks = parse_task_list(&json!({
        "code": 0,
        "data": {
            "tasks": [{
                "task_id": "t-1",
                "status": "succeeded",
                "artifacts": [
                    { "kind": "image", "mime_type": "image/png", "url": "https://cos.example/a.png" },
                    { "kind": "image", "url": "https://cos.example/expired.png", "expired": true }
                ],
                "billing": { "actual_credit": 2.18 }
            }]
        }
    }))
    .unwrap();
    assert_eq!(tasks[0].image_urls, vec!["https://cos.example/a.png"]);
    assert!(tasks[0].artifact_expired);
    assert_eq!(tasks[0].credit, Some(2.18));
}

#[test]
fn error_mapping_redacts_secrets_and_classifies_statuses() {
    let route = map_http_error(400, &json!({ "code": 14401, "msg": "route config not found" }), &[]);
    assert_eq!(route.code.as_deref(), Some("miora_route_missing"));

    let quota = map_http_error(
        400,
        &json!({ "error_code": "QUOTA_EXCEEDED", "msg": "credits exhausted tok-secret" }),
        &["tok-secret"],
    );
    assert_eq!(quota.status, Some(402));
    assert!(!quota.message.contains("tok-secret"));

    let busy = map_http_error(429, &json!({ "error_code": "RATE_LIMITED", "msg": "slow down" }), &[]);
    assert_eq!(busy.status, Some(429));

    let rejected = map_task_failure(
        &TaskState {
            task_id: "t-9".into(),
            status: "failed".into(),
            image_urls: Vec::new(),
            artifact_expired: false,
            credit: None,
            next_poll_after_ms: None,
            error_code: Some("CONTENT_REJECTED".into()),
            error_message: Some("unsafe tok-secret".into()),
        },
        &["tok-secret"],
    );
    assert_eq!(rejected.code.as_deref(), Some("workbuddy_content_blocked"));
    assert!(!rejected.message.contains("tok-secret"));
}
