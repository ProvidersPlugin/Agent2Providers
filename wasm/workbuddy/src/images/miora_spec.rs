//! WorkBuddy 国内区 `/miora/v1` 生图能力解析、尺寸规划与水印策略。
//! 本模块不做网络 I/O；release 为 `panic = "abort"`，非测试代码零 unwrap/expect/panic。

use super::super::{image_models, util};
pub use super::miora_protocol::*;
use agent2api_wasm_sdk::{json, Value};
use serde_json::Map;

#[allow(dead_code)]
pub const API_PREFIX: &str = "/miora/v1";
pub const CAPABILITIES_PATH: &str = "/miora/v1/capabilities";
pub const UPLOADS_PATH: &str = "/miora/v1/uploads";
pub const TASKS_PATH: &str = "/miora/v1/tasks";
pub const BATCH_GET_PATH: &str = "/miora/v1/tasks/batch-get";
pub const TASKS_PREFIX: &str = "/miora/v1/tasks/";
pub const IMAGE_CAPABILITY: &str = "image.generate";

pub const SETTING_WATERMARK_KEY: &str = "mioraWatermark";
pub const WATERMARK_OFF: &str = "off";
pub const WATERMARK_DEFAULT: &str = "default";

const DEFAULT_SIZE: (u32, u32) = (1024, 1024);

pub fn settings_group() -> Value {
    json!({ "label": "WorkBuddy 国内版" })
}

pub fn settings_schema() -> Value {
    json!({
        "version": 1,
        "title": "WorkBuddy 国内版生图设置",
        "runtime_overrides": false,
        "description": "控制支持水印开关的新生图模型（如 hy-image-3.5-preview）的默认水印行为。hy-image-3.5、MiniMax、可灵等新模型本身无水印；旧版 hunyuan-image-alpha 由上游服务端强制加水印，无法通过参数关闭。",
        "fields": [
            {
                "key": SETTING_WATERMARK_KEY,
                "label": "生图水印策略",
                "type": "select",
                "default": WATERMARK_OFF,
                "options": [
                    { "value": WATERMARK_OFF, "label": "默认关闭水印（推荐）" },
                    { "value": WATERMARK_DEFAULT, "label": "遵循模型默认" }
                ],
                "description": "仅对上游声明支持水印开关的新模型（通过 footnote 参数）生效；部分旧模型仍由上游强制加水印。"
            }
        ]
    })
}

pub fn is_known_miora_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.starts_with("hy-image-")
        || lower.starts_with("minimax-image-")
        || lower.starts_with("kling-image-")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SizePlan {
    Size(String),
    ResolutionAspect {
        resolution: Option<String>,
        aspect_ratio: String,
    },
}

#[derive(Clone, Copy, Debug, Default)]
struct SizeConstraint {
    min_pixels: Option<u64>,
    max_pixels: Option<u64>,
    min_edge: Option<u32>,
    max_edge: Option<u32>,
}

#[derive(Clone, Debug)]
struct SizeCandidate {
    width: u32,
    height: u32,
    size: String,
    ratio: String,
    resolution: Option<String>,
}

pub(super) fn non_empty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) fn positive_u64(value: Option<&Value>) -> Option<u64> {
    let raw = value?;
    raw.as_u64().or_else(|| {
        util::number(raw)
            .filter(|n| *n >= 0.0 && *n <= u64::MAX as f64)
            .map(|n| n.round() as u64)
    })
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        if let Some(text) = non_empty(Some(item)) {
            if !out.contains(&text) {
                out.push(text);
            }
        }
    }
    out
}

pub(super) fn string_map(value: Option<&Value>) -> Option<Map<String, Value>> {
    let record = value.and_then(Value::as_object)?;
    let mut out = Map::new();
    for (key, item) in record {
        let converted = match item {
            Value::String(text) => Some(text.clone()),
            Value::Number(num) => Some(num.to_string()),
            Value::Bool(flag) => Some(if *flag { "true" } else { "false" }.to_string()),
            _ => None,
        };
        if let Some(text) = converted {
            out.insert(key.clone(), Value::String(text));
        }
    }
    (!out.is_empty()).then_some(out)
}

fn extract_image_capability(value: &Value, depth: usize) -> Option<Map<String, Value>> {
    if depth > 4 {
        return None;
    }
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .find_map(|item| extract_image_capability(item, depth + 1));
    }
    let obj = value.as_object()?;
    if obj.get("key").and_then(Value::as_str) == Some(IMAGE_CAPABILITY) {
        return Some(obj.clone());
    }
    if let Some(caps) = obj.get("capabilities") {
        if caps.is_array() {
            return extract_image_capability(caps, depth + 1);
        }
        if let Some(caps_obj) = caps.as_object() {
            if let Some(by_key) = caps_obj.get(IMAGE_CAPABILITY).and_then(Value::as_object) {
                return Some(by_key.clone());
            }
            return extract_image_capability(caps, depth + 1);
        }
    }
    if let Some(data) = obj.get("data") {
        return extract_image_capability(data, depth + 1);
    }
    obj.get(IMAGE_CAPABILITY)
        .and_then(Value::as_object)
        .cloned()
}

fn parse_dimensions(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    let (left, right) = trimmed
        .split_once('x')
        .or_else(|| trimmed.split_once('X'))
        .or_else(|| trimmed.split_once('×'))
        .or_else(|| trimmed.split_once('*'))?;
    let w = left.trim().parse::<u32>().ok()?;
    let h = right.trim().parse::<u32>().ok()?;
    (w > 0 && h > 0 && w <= 65_535 && h <= 65_535).then_some((w, h))
}

fn normalize_size(raw: &str) -> Option<String> {
    parse_dimensions(raw).map(|(w, h)| format!("{w}x{h}"))
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let next = a % b;
        a = b;
        b = next;
    }
    if a == 0 { 1 } else { a }
}

fn canonical_ratio_of(width: u32, height: u32) -> String {
    let d = gcd(u64::from(width), u64::from(height));
    format!("{}:{}", u64::from(width) / d, u64::from(height) / d)
}

fn parse_ratio(raw: &str) -> Option<(f64, f64)> {
    let trimmed = raw.trim();
    let (left, right) = trimmed
        .split_once(':')
        .or_else(|| trimmed.split_once('：'))
        .or_else(|| trimmed.split_once('/'))
        .or_else(|| trimmed.split_once('x'))
        .or_else(|| trimmed.split_once('X'))
        .or_else(|| trimmed.split_once('×'))
        .or_else(|| trimmed.split_once('*'))?;
    let w = left.trim().parse::<f64>().ok()?;
    let h = right.trim().parse::<f64>().ok()?;
    (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then_some((w, h))
}

fn parse_aspect_ratio_sizes(raw: Option<&Value>) -> Option<Map<String, Value>> {
    let raw = raw?;
    let mut out = Map::new();
    let mut put = |ratio: &str, resolution: &str, size: &str| {
        let Some(norm) = normalize_size(size) else {
            return;
        };
        let entry = out
            .entry(ratio.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(bucket) = entry.as_object_mut() {
            bucket.insert(resolution.to_string(), Value::String(norm));
        }
    };
    if let Some(items) = raw.as_array() {
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let ratio = non_empty(obj.get("aspect_ratio"))
                .or_else(|| non_empty(obj.get("aspectRatio")))
                .or_else(|| non_empty(obj.get("ratio")));
            let Some(ratio) = ratio else {
                continue;
            };
            if let Some(size) = non_empty(obj.get("size")) {
                let res = non_empty(obj.get("resolution")).unwrap_or_else(|| "default".into());
                put(&ratio, &res, &size);
                continue;
            }
            if let Some(sizes) = obj.get("sizes").and_then(Value::as_object) {
                for (res, val) in sizes {
                    if let Some(size) = non_empty(Some(val)) {
                        put(&ratio, res, &size);
                    }
                }
            }
        }
    } else if let Some(obj) = raw.as_object() {
        for (ratio, value) in obj {
            if let Some(direct) = non_empty(Some(value)) {
                put(ratio, "default", &direct);
                continue;
            }
            let Some(by_res) = value.as_object() else {
                continue;
            };
            for (res, entry) in by_res {
                if let Some(size) = non_empty(Some(entry)) {
                    put(ratio, res, &size);
                } else if let Some(size) = entry
                    .as_object()
                    .and_then(|nested| non_empty(nested.get("size")))
                {
                    put(ratio, res, &size);
                }
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

fn parse_size_constraint_map(
    record: &Map<String, Value>,
    merged: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let nested = record
        .get("sizeConstraint")
        .and_then(Value::as_object)
        .or_else(|| merged.get("sizeConstraint").and_then(Value::as_object));
    let pick = |keys: &[&str]| -> Option<u64> {
        for key in keys {
            if let Some(val) = nested.and_then(|n| positive_u64(n.get(*key))) {
                return Some(val);
            }
            if let Some(val) = positive_u64(merged.get(*key)) {
                return Some(val);
            }
        }
        None
    };
    let mut out = Map::new();
    for (out_key, keys) in [
        ("minPixels", &["minPixels", "min_pixels"][..]),
        ("maxPixels", &["maxPixels", "max_pixels"][..]),
        ("minEdge", &["minEdge", "min_edge", "minSide", "min_side"][..]),
        ("maxEdge", &["maxEdge", "max_edge", "maxSide", "max_side"][..]),
    ] {
        if let Some(val) = pick(keys).filter(|v| *v > 0) {
            out.insert(out_key.to_string(), json!(val));
        }
    }
    (!out.is_empty()).then_some(out)
}

fn read_size_constraint(caps: Option<&Value>) -> SizeConstraint {
    let Some(obj) = caps
        .and_then(|c| c.get("sizeConstraint"))
        .and_then(Value::as_object)
    else {
        return SizeConstraint::default();
    };
    SizeConstraint {
        min_pixels: positive_u64(obj.get("minPixels")).filter(|v| *v > 0),
        max_pixels: positive_u64(obj.get("maxPixels")).filter(|v| *v > 0),
        min_edge: positive_u64(obj.get("minEdge"))
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0),
        max_edge: positive_u64(obj.get("maxEdge"))
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0),
    }
}

fn fits_constraint(width: u32, height: u32, constraint: SizeConstraint) -> bool {
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    let min_side = width.min(height);
    let max_side = width.max(height);
    !(constraint.min_pixels.is_some_and(|min| pixels < min)
        || constraint.max_pixels.is_some_and(|max| pixels > max)
        || constraint.min_edge.is_some_and(|min| min_side < min)
        || constraint.max_edge.is_some_and(|max| max_side > max))
}

fn supported_tool(tools: &[String], targets: &[&str]) -> bool {
    if tools.is_empty() {
        return true;
    }
    tools.iter().any(|tool| {
        let lower = tool.trim().to_ascii_lowercase();
        targets.contains(&lower.as_str())
    })
}

pub fn parse_capabilities(payload: &Value) -> Vec<Value> {
    let Some(capability) = extract_image_capability(payload, 0) else {
        return Vec::new();
    };
    let Some(raw_models) = capability.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let default_model = non_empty(capability.get("default_model"))
        .or_else(|| non_empty(capability.get("defaultModel")));
    let mut defaults = capability.clone();
    defaults.remove("models");

    let mut preferred = Vec::new();
    let mut others = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in raw_models {
        let Some(record) = entry.as_object() else {
            continue;
        };
        let mut merged = defaults.clone();
        for (k, v) in record {
            if k != "capabilities" {
                merged.insert(k.clone(), v.clone());
            }
        }
        if let Some(nested) = record.get("capabilities").and_then(Value::as_object) {
            for (k, v) in nested {
                merged.insert(k.clone(), v.clone());
            }
        }
        let Some(id) = non_empty(record.get("model_id"))
            .or_else(|| non_empty(record.get("id")))
            .or_else(|| non_empty(record.get("model")))
        else {
            continue;
        };
        if !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let tools = string_list(merged.get("supportedTools"));
        let generation = supported_tool(
            &tools,
            &["text_to_image", "text-to-image", "texttoimage", "generate"],
        );
        let editing = supported_tool(
            &tools,
            &["edit_image", "image-to-image", "imagetoimage", "edit"],
        );
        if !generation && !editing {
            continue;
        }
        let name = non_empty(record.get("label"))
            .or_else(|| non_empty(record.get("name")))
            .or_else(|| non_empty(merged.get("displayName")))
            .unwrap_or_else(|| id.clone());
        let is_default = default_model.as_deref() == Some(id.as_str())
            || record.get("default").and_then(Value::as_bool) == Some(true)
            || merged.get("default").and_then(Value::as_bool) == Some(true)
            || merged.get("isDefault").and_then(Value::as_bool) == Some(true);

        let mut caps = Map::new();
        if let Some(max_ref) = positive_u64(merged.get("maxReferenceImages")).filter(|v| *v > 0) {
            caps.insert("maxReferenceImages".into(), json!(max_ref));
        }
        let allowed_sizes: Vec<String> = string_list(merged.get("allowedSizes"))
            .into_iter()
            .filter_map(|s| normalize_size(&s))
            .collect();
        if !allowed_sizes.is_empty() {
            caps.insert("allowedSizes".into(), json!(allowed_sizes));
        }
        if let Some(map) = parse_aspect_ratio_sizes(
            merged
                .get("aspectRatioSizes")
                .or_else(|| merged.get("aspect_ratio_sizes")),
        ) {
            caps.insert("aspectRatioSizes".into(), Value::Object(map));
        }
        let allowed_resolutions = string_list(merged.get("allowedResolutions"));
        if !allowed_resolutions.is_empty() {
            caps.insert("allowedResolutions".into(), json!(allowed_resolutions));
        }
        let aspect_ratios = string_list(merged.get("aspectRatios"));
        if !aspect_ratios.is_empty() {
            caps.insert("aspectRatios".into(), json!(aspect_ratios));
        }
        if let Some(sc) = parse_size_constraint_map(record, &merged) {
            caps.insert("sizeConstraint".into(), Value::Object(sc));
        }
        if let Some(flag) = merged.get("supportsWatermark").and_then(Value::as_bool) {
            caps.insert("supportsWatermark".into(), json!(flag));
        }
        if let Some(values) = string_map(
            merged
                .get("watermarkFootnoteValues")
                .or_else(|| merged.get("watermark_footnote_values")),
        ) {
            caps.insert("watermarkFootnoteValues".into(), Value::Object(values));
        }
        if let Some(res) = non_empty(merged.get("defaultResolution")) {
            caps.insert("defaultResolution".into(), json!(res));
        }
        if let Some(limit) = positive_u64(merged.get("promptLengthLimit")).filter(|v| *v > 0) {
            caps.insert("promptLengthLimit".into(), json!(limit));
        }
        if is_default {
            caps.insert("isDefault".into(), json!(true));
        }
        let item = image_models::decorate_miora(&id, &name, generation, editing, Value::Object(caps));
        if is_default {
            preferred.push(item);
        } else {
            others.push(item);
        }
    }
    preferred.extend(others);
    preferred
}

fn collect_candidates(
    caps: &Value,
    constraint: SizeConstraint,
    default_res: Option<&str>,
) -> Vec<SizeCandidate> {
    let mut pool: Vec<SizeCandidate> = Vec::new();
    let mut push = |raw: &str, res: Option<String>| {
        let Some((width, height)) = parse_dimensions(raw) else {
            return;
        };
        if !fits_constraint(width, height, constraint) {
            return;
        }
        let size = format!("{width}x{height}");
        if let Some(existing) = pool.iter_mut().find(|c| c.width == width && c.height == height) {
            let new_is_default = default_res.is_some() && res.as_deref() == default_res;
            if existing.resolution.is_none() || new_is_default {
                existing.resolution = res;
            }
            return;
        }
        pool.push(SizeCandidate {
            width,
            height,
            size,
            ratio: canonical_ratio_of(width, height),
            resolution: res,
        });
    };
    if let Some(by_ratio) = caps.get("aspectRatioSizes").and_then(Value::as_object) {
        for value in by_ratio.values() {
            if let Some(by_res) = value.as_object() {
                for (res, size_val) in by_res {
                    if let Some(size) = size_val.as_str() {
                        push(size, Some(res.clone()));
                    }
                }
            }
        }
    }
    if let Some(sizes) = caps.get("allowedSizes").and_then(Value::as_array) {
        for size_val in sizes {
            if let Some(size) = size_val.as_str() {
                push(size, None);
            }
        }
    }
    pool
}

fn fit_to_constraint(width: u32, height: u32, constraint: SizeConstraint) -> Option<(u32, u32)> {
    if fits_constraint(width, height, constraint) {
        return Some((width, height));
    }
    let w = f64::from(width);
    let h = f64::from(height);
    let area = w * h;
    let min_side = w.min(h);
    let max_side = w.max(h);
    let mut scale_up = 1.0_f64;
    if let Some(min_px) = constraint.min_pixels {
        scale_up = scale_up.max((min_px as f64 / area).sqrt());
    }
    if let Some(min_edge) = constraint.min_edge {
        scale_up = scale_up.max(f64::from(min_edge) / min_side);
    }
    let mut scale_down = f64::INFINITY;
    if let Some(max_px) = constraint.max_pixels {
        scale_down = scale_down.min((max_px as f64 / area).sqrt());
    }
    if let Some(max_edge) = constraint.max_edge {
        scale_down = scale_down.min(f64::from(max_edge) / max_side);
    }
    let scale = if scale_up > 1.0 && scale_up <= scale_down {
        scale_up
    } else if scale_down < 1.0 || scale_up > 1.0 {
        scale_down
    } else {
        1.0
    };
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let mut fw = (w * scale).round().clamp(1.0, 65_535.0) as u32;
    let mut fh = (h * scale).round().clamp(1.0, 65_535.0) as u32;
    if constraint
        .min_pixels
        .is_some_and(|min| u64::from(fw) * u64::from(fh) < min)
    {
        fw = (w * scale).ceil().clamp(1.0, 65_535.0) as u32;
        fh = (h * scale).ceil().clamp(1.0, 65_535.0) as u32;
    }
    if constraint
        .max_pixels
        .is_some_and(|max| u64::from(fw) * u64::from(fh) > max)
    {
        fw = (w * scale).floor().clamp(1.0, 65_535.0) as u32;
        fh = (h * scale).floor().clamp(1.0, 65_535.0) as u32;
    }
    fits_constraint(fw, fh, constraint).then_some((fw, fh))
}

fn resolution_rank(label: &str) -> Option<f64> {
    let trimmed = label.trim().to_ascii_uppercase();
    if let Some(prefix) = trimmed.strip_suffix('K') {
        let num = prefix.trim().parse::<f64>().ok()?;
        return (num.is_finite() && num > 0.0).then_some(num * 1024.0);
    }
    let num = trimmed.parse::<f64>().ok()?;
    (num.is_finite() && num > 0.0).then_some(num)
}

fn closest_ratio(ratios: &[String], req_w: u32, req_h: u32) -> Option<String> {
    let target = f64::from(req_w) / f64::from(req_h);
    let mut best: Option<(&str, f64)> = None;
    for candidate in ratios {
        let Some((cw, ch)) = parse_ratio(candidate) else {
            continue;
        };
        let diff = ((cw / ch) / target).ln().abs();
        if best.is_none_or(|(_, score)| diff < score) {
            best = Some((candidate.as_str(), diff));
        }
    }
    best.map(|(ratio, _)| ratio.to_string())
}

pub fn plan_size(model: &str, caps: Option<&Value>, requested: Option<&str>) -> SizePlan {
    let trimmed = requested.map(str::trim).unwrap_or("");
    let (is_auto, (req_w, req_h)) = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        (true, DEFAULT_SIZE)
    } else if let Some(dims) = parse_dimensions(trimmed) {
        (false, dims)
    } else {
        (true, DEFAULT_SIZE)
    };
    let req_ratio_key = canonical_ratio_of(req_w, req_h);
    let req_area = f64::from(req_w) * f64::from(req_h);
    let req_long = f64::from(req_w.max(req_h));
    let req_ratio = f64::from(req_w) / f64::from(req_h);

    if let Some(caps) = caps {
        let constraint = read_size_constraint(Some(caps));
        let default_res = non_empty(caps.get("defaultResolution"));
        let pool = collect_candidates(caps, constraint, default_res.as_deref());
        if !pool.is_empty() {
            if !is_auto {
                if let Some(exact) = pool.iter().find(|c| c.width == req_w && c.height == req_h) {
                    return SizePlan::Size(exact.size.clone());
                }
            }
            let same_ratio: Vec<&SizeCandidate> =
                pool.iter().filter(|c| c.ratio == req_ratio_key).collect();
            let search: Vec<&SizeCandidate> = if same_ratio.is_empty() {
                pool.iter().collect()
            } else {
                same_ratio
            };
            let mut best: Option<(&SizeCandidate, f64)> = None;
            for candidate in search {
                let ratio_diff = ((f64::from(candidate.width) / f64::from(candidate.height))
                    / req_ratio)
                    .ln()
                    .abs();
                let area_diff = if is_auto {
                    (f64::from(candidate.width.max(candidate.height)) / req_long)
                        .ln()
                        .abs()
                } else {
                    ((f64::from(candidate.width) * f64::from(candidate.height)) / req_area)
                        .ln()
                        .abs()
                };
                let bonus = if default_res.is_some()
                    && candidate.resolution.as_deref() == default_res.as_deref()
                {
                    -0.0001
                } else {
                    0.0
                };
                let score = ratio_diff * 1_000_000.0 + area_diff + bonus;
                if best.is_none_or(|(_, current)| score < current) {
                    best = Some((candidate, score));
                }
            }
            if let Some((candidate, _)) = best {
                return SizePlan::Size(candidate.size.clone());
            }
        }
        let has_constraint = constraint.min_pixels.is_some()
            || constraint.max_pixels.is_some()
            || constraint.min_edge.is_some()
            || constraint.max_edge.is_some();
        if has_constraint {
            if let Some((w, h)) = fit_to_constraint(req_w, req_h, constraint) {
                return SizePlan::Size(format!("{w}x{h}"));
            }
        }
        let aspect_ratios = string_list(caps.get("aspectRatios"));
        let allowed_res = string_list(caps.get("allowedResolutions"));
        if !aspect_ratios.is_empty() || !allowed_res.is_empty() || default_res.is_some() {
            let aspect_ratio =
                closest_ratio(&aspect_ratios, req_w, req_h).unwrap_or(req_ratio_key);
            let resolution = if !allowed_res.is_empty() {
                if let Some(pref) = default_res
                    .as_deref()
                    .filter(|p| allowed_res.iter().any(|r| r == p))
                {
                    Some(pref.to_string())
                } else {
                    allowed_res
                        .iter()
                        .min_by(|a, b| {
                            let da = resolution_rank(a).map(|r| (r - req_long).abs()).unwrap_or(0.0);
                            let db = resolution_rank(b).map(|r| (r - req_long).abs()).unwrap_or(0.0);
                            da.total_cmp(&db)
                        })
                        .cloned()
                }
            } else {
                default_res
            };
            return SizePlan::ResolutionAspect {
                resolution,
                aspect_ratio,
            };
        }
    }

    if is_auto && model.eq_ignore_ascii_case("hy-image-3.5") {
        SizePlan::Size("2048x2048".into())
    } else {
        SizePlan::Size(format!("{req_w}x{req_h}"))
    }
}

pub fn resolve_footnote(original: &Value, caps: Option<&Value>, policy: &str) -> Option<String> {
    if let Some(explicit) = non_empty(original.get("footnote")) {
        return Some(explicit);
    }
    if caps
        .and_then(|c| c.get("supportsWatermark"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return None;
    }
    let values = caps
        .and_then(|c| c.get("watermarkFootnoteValues"))
        .and_then(Value::as_object);
    if policy.trim().eq_ignore_ascii_case(WATERMARK_DEFAULT) {
        values
            .and_then(|m| non_empty(m.get("enable")))
            .filter(|s| !s.is_empty())
    } else {
        values
            .and_then(|m| non_empty(m.get("disable")))
            .filter(|s| !s.is_empty())
    }
}

#[cfg(test)]
#[path = "miora_tests.rs"]
mod tests;
