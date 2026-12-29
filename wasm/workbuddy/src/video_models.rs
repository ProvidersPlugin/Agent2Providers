//! 视频模型能力取 /v3/config 标签（text-to-video / image-to-video）。
//! 与 image_models 同一口径：只把目录里明确声明视频标签的条目当视频模型。
use agent2api_wasm_sdk::{json, Value};

pub const TAG_TEXT_TO_VIDEO: &str = "text-to-video";
pub const TAG_IMAGE_TO_VIDEO: &str = "image-to-video";

pub fn capabilities(row: &Value) -> Option<(bool, bool)> {
    let tags = row["tags"].as_array()?;
    let generation = tags.iter().any(|tag| tag == TAG_TEXT_TO_VIDEO);
    let image_to_video = tags.iter().any(|tag| tag == TAG_IMAGE_TO_VIDEO);
    (generation || image_to_video).then_some((generation, image_to_video))
}

pub fn decorate(row: &Value) -> Option<Value> {
    let (generation, image_to_video) = capabilities(row)?;
    let mut row = row.clone();
    row["kind"] = json!("video");
    row["output_modalities"] = json!(["video"]);
    row["supports_video_generation"] = json!(generation);
    row["supports_image_to_video"] = json!(image_to_video);
    row["supportsToolCall"] = json!(false);
    row["supportsReasoning"] = json!(false);
    Some(row)
}

pub fn builtin() -> Vec<Value> {
    [
        ("kling-video-v3", "Kling Video V3", true, true),
        ("minimax-video-h3", "MiniMax Video H3", true, true),
    ]
    .into_iter()
    .filter_map(|(id, name, text, image)| {
        let mut tags = Vec::new();
        if text {
            tags.push(json!(TAG_TEXT_TO_VIDEO));
        }
        if image {
            tags.push(json!(TAG_IMAGE_TO_VIDEO));
        }
        decorate(&json!({ "id": id, "name": name, "tags": tags }))
    })
    .collect()
}
