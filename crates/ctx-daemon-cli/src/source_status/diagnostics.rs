use serde_json::{json, Value};

use crate::compact_json;

pub(super) fn refresh_diagnostics_report(receipt: Option<&Value>) -> Option<Value> {
    let receipt = receipt?;
    let mut source_failures = Vec::new();
    let mut record_rejections = Vec::new();
    for (route_identity, result) in receipt
        .get("route_results")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let Some(fields) = result.as_array() else {
            continue;
        };
        let outcome = fields.first().and_then(Value::as_str);
        if matches!(outcome, Some("s" | "f")) {
            if let Some(failures) = fields.get(4).and_then(Value::as_array) {
                source_failures.extend(
                    failures.iter().filter_map(|failure| {
                        compact_source_failure_report(route_identity, failure)
                    }),
                );
            }
        }
        if outcome == Some("s") {
            if let Some(rejections) = fields.get(6).and_then(Value::as_array) {
                record_rejections.extend(rejections.iter().filter_map(|rejection| {
                    compact_record_rejection_report(route_identity, rejection)
                }));
            }
        }
    }
    Some(compact_json(json!({
        "source_failure_total": receipt.get("source_failure_total"),
        "source_failures_shown": source_failures.len(),
        "source_failures_omitted": receipt.get("source_failures_omitted"),
        "source_failures": source_failures,
        "rejected_record_total": receipt.get("rejected_record_total"),
        "rejection_diagnostics_shown": record_rejections.len(),
        "rejection_diagnostics_omitted": receipt.get("rejection_diagnostics_omitted"),
        "record_rejections": record_rejections,
    })))
}

fn compact_source_failure_report(route_identity: &str, value: &Value) -> Option<Value> {
    let fields = value.as_array().filter(|fields| fields.len() == 6)?;
    Some(json!({
        "route_identity": route_identity,
        "source_identity": fields[0].as_str()?,
        "provider": fields[1].as_str()?,
        "class": match fields[2].as_str()? {
            "u" => "unavailable",
            "c" => "source_changed",
            "r" => "unreadable",
            "i" => "incompatible",
            _ => return None,
        },
        "carried_forward": fields[3].as_bool()?,
        "source_selector": fields[4].as_str()?,
        "detail": fields[5].as_str()?,
    }))
}

fn compact_record_rejection_report(route_identity: &str, value: &Value) -> Option<Value> {
    let fields = value.as_array().filter(|fields| fields.len() == 7)?;
    Some(json!({
        "route_identity": route_identity,
        "source_identity": fields[0].as_str()?,
        "provider": fields[1].as_str()?,
        "source_selector": fields[2].as_str()?,
        "line": fields[3].as_u64()?,
        "payload_type": fields[4].as_str()?,
        "class": match fields[5].as_str()? {
            "m" => "malformed_record",
            "u" => "unsupported_record",
            _ => return None,
        },
        "detail": fields[6].as_str()?,
    }))
}
