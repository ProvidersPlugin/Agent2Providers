//! 图像模型能力取/v3/config标签；国内兜底来自真实派发，不把国际目录混进来。
use agent2api_wasm_sdk::{json, Value};
pub fn capabilities(row: &Value) -> Option<(bool, bool)> {
    let tags = row["tags"].as_array()?;
    let generation = tags.iter().any(|tag| tag == "text-to-image");
    let editing = tags.iter().any(|tag| tag == "image-to-image");
    (generation || editing).then_some((generation, editing))
}
pub fn decorate(row: &Value) -> Option<Value> {
    let (generation, editing) = capabilities(row)?;
    let mut row = row.clone();
    row["kind"] = json!("image");
    row["output_modalities"] = json!(["image"]);
    row["supports_image_generation"] = json!(generation);
    row["supports_image_editing"] = json!(editing);
    row["supportsImages"] = json!(editing);
    row["supportsToolCall"] = json!(false);
    row["supportsReasoning"] = json!(false);
    Some(row)
}
pub fn is_miora(row: &Value) -> bool {
    row.get("workbuddyImageApi").and_then(Value::as_str) == Some("miora")
}
pub fn decorate_miora(
    id: &str,
    name: &str,
    generation: bool,
    editing: bool,
    caps: Value,
) -> Value {
    let mut tags = Vec::new();
    if generation {
        tags.push("text-to-image");
    }
    if editing {
        tags.push("image-to-image");
    }
    json!({
        "id": id,
        "name": name,
        "tags": tags,
        "kind": "image",
        "output_modalities": ["image"],
        "supports_image_generation": generation,
        "supports_image_editing": editing,
        "supportsImages": editing,
        "supportsToolCall": false,
        "supportsReasoning": false,
        "workbuddyImageApi": "miora",
        "workbuddyAccountScoped": false,
        "mioraCapabilities": caps,
    })
}
pub fn builtin() -> Vec<Value> {
    let mut models = vec![
        decorate_miora(
            "hy-image-3.5",
            "Hunyuan Image 3.5",
            true,
            true,
            json!({
                "isDefault": true,
                "maxReferenceImages": 5,
                "allowedResolutions": ["2K"],
                "aspectRatios": ["1:1", "16:9", "9:16", "4:3", "3:4"],
                "aspectRatioSizes": {
                    "1:1": { "2K": "2048x2048" },
                    "16:9": { "2K": "2560x1440" },
                    "9:16": { "2K": "1440x2560" },
                    "4:3": { "2K": "2304x1728" },
                    "3:4": { "2K": "1728x2304" }
                },
                "sizeConstraint": { "minPixels": 3_686_400, "maxPixels": 4_194_304 },
                "supportsWatermark": false,
            }),
        ),
        decorate_miora(
            "hy-image-3.5-preview",
            "Hunyuan Image 3.5 Preview",
            true,
            true,
            json!({
                "maxReferenceImages": 10,
                "allowedResolutions": ["1K", "1.5K", "2K"],
                "supportsWatermark": true,
                "watermarkFootnoteValues": { "enable": "", "disable": "0" },
            }),
        ),
        decorate_miora(
            "minimax-image-h3",
            "MiniMax Image H3",
            true,
            true,
            json!({
                "maxReferenceImages": 16,
                "allowedResolutions": ["1K", "2K", "4K"],
                "supportsWatermark": false,
            }),
        ),
        decorate_miora(
            "minimax-image-h3-highspeed",
            "MiniMax Image H3 Highspeed",
            true,
            true,
            json!({
                "maxReferenceImages": 16,
                "allowedResolutions": ["1K", "2K", "4K"],
                "supportsWatermark": false,
            }),
        ),
        decorate_miora(
            "kling-image-v4",
            "Kling Image 4.0",
            true,
            true,
            json!({
                "maxReferenceImages": 10,
                "allowedResolutions": ["2K", "4K", "8K"],
                "supportsWatermark": false,
            }),
        ),
    ];
    models.extend(
        [
            (
                "hunyuan-image-alpha",
                "Hunyuan Image Alpha",
                "text-to-image",
            ),
            (
                "hunyuan-image-alpha-edit",
                "Hunyuan Image Alpha Edit",
                "image-to-image",
            ),
        ]
        .into_iter()
        .filter_map(|(id, name, tag)| decorate(&json!({ "id": id, "name": name, "tags": [tag] }))),
    );
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_lists_miora_models_first_and_keeps_legacy_alpha_fallback() {
        let models = builtin();
        let ids: Vec<&str> = models.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "hy-image-3.5",
                "hy-image-3.5-preview",
                "minimax-image-h3",
                "minimax-image-h3-highspeed",
                "kling-image-v4",
                "hunyuan-image-alpha",
                "hunyuan-image-alpha-edit",
            ]
        );
        assert!(is_miora(&models[0]));
        assert_eq!(models[0]["mioraCapabilities"]["isDefault"], true);
        assert!(!is_miora(&models[5]));
    }
}
