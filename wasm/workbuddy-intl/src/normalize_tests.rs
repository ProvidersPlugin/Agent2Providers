use super::*;

#[test]
fn stop_string_wraps_into_single_element_array_and_is_idempotent() {
    let mut body = json!({
        "model": "kimi-k3.2-flash",
        "stop": "\n\n",
        "messages": [{"role": "user", "content": "Reply OK"}]
    });
    let report = normalize_outbound(&mut body, &json!({ "uid": "u12345678" }));
    assert!(report.stop_normalized);
    assert_eq!(body["stop"], json!(["\n\n"]));

    let second = normalize_outbound(&mut body, &json!({ "uid": "u12345678" }));
    assert!(!second.stop_normalized);
    assert_eq!(body["stop"], json!(["\n\n"]));
}

#[test]
fn empty_stop_values_are_removed_and_mixed_arrays_filter_empty_strings() {
    for raw in [json!(""), json!([]), json!(["", ""])] {
        let mut body = json!({ "stop": raw, "messages": [] });
        let report = normalize_outbound(&mut body, &json!({ "uid": "u12345678" }));
        assert!(report.stop_normalized);
        assert!(body.get("stop").is_none());
    }

    let mut mixed = json!({ "stop": ["\n\n", "", "END"], "messages": [] });
    let report = normalize_outbound(&mut mixed, &json!({ "uid": "u12345678" }));
    assert!(report.stop_normalized);
    assert_eq!(mixed["stop"], json!(["\n\n", "END"]));
}

#[test]
fn valid_stop_array_and_null_remain_untouched() {
    let mut arr = json!({ "stop": ["\n\n", "END"], "messages": [] });
    let report = normalize_outbound(&mut arr, &json!({ "uid": "u12345678" }));
    assert!(!report.stop_normalized);
    assert_eq!(arr["stop"], json!(["\n\n", "END"]));

    let mut null_stop = json!({ "stop": null, "messages": [] });
    let report = normalize_outbound(&mut null_stop, &json!({ "uid": "u12345678" }));
    assert!(!report.stop_normalized);
    assert_eq!(null_stop["stop"], Value::Null);
}
