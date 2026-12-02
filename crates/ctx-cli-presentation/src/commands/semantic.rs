use clap::{Args, Subcommand};
use serde_json::Value;

use crate::output::JsonOutputFormat;
use crate::ui::{
    fields, outcome, section, Document, Field, Line, Outcome, OutcomeState, Span, Token,
};

use super::doctor_presentation::bounded_terminal_detail;

#[derive(Debug, Args)]
pub struct SemanticArgs {
    #[command(subcommand)]
    pub command: SemanticCommand,
}

impl SemanticArgs {
    pub fn json_output(&self) -> bool {
        match &self.command {
            SemanticCommand::Enable(args) => args.format.is_json(),
            SemanticCommand::Status(args) | SemanticCommand::Disable(args) => args.format.is_json(),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum SemanticCommand {
    #[command(about = "Enable semantic search and start model indexing")]
    Enable(SemanticEnableArgs),
    #[command(about = "Show semantic search readiness and executor selection")]
    Status(SemanticFormatArgs),
    #[command(about = "Disable semantic search and retain local assets")]
    Disable(SemanticFormatArgs),
}

#[derive(Debug, Args)]
pub struct SemanticEnableArgs {
    #[arg(
        long,
        help = "Wait until semantic search is ready for the current index"
    )]
    pub wait: bool,
    #[arg(
        long,
        value_name = "builtin|URL",
        help = "Select builtin or discover and accept the semantic space served by URL"
    )]
    pub executor: Option<String>,
    #[arg(long, value_enum, default_value_t = JsonOutputFormat::Text)]
    pub format: JsonOutputFormat,
}

#[derive(Debug, Args)]
pub struct SemanticFormatArgs {
    #[arg(long, value_enum, default_value_t = JsonOutputFormat::Text)]
    pub format: JsonOutputFormat,
}

pub fn render_semantic_status(context: &crate::ui::RenderContext, report: &Value) -> Document {
    let enabled = bool_at(report, "/enabled");
    let status = str_at(report, "/status", "unavailable");
    let indexing_mode = str_at(report, "/indexing/mode", "unknown");
    let (state, title, detail) = if !enabled {
        if status == "disabling" {
            (
                OutcomeState::Neutral,
                "Semantic search is disabling",
                Some("The opt-out is saved; background semantic serving is stopping."),
            )
        } else {
            (
                OutcomeState::Neutral,
                "Semantic search is disabled",
                Some("No model acquisition, embedding requests, or semantic indexing will run."),
            )
        }
    } else {
        match status {
            "ready" => (
                OutcomeState::Success,
                "Semantic search is ready",
                Some("Hybrid and semantic search can use the current index."),
            ),
            "pending" if indexing_mode == "manual" => (
                OutcomeState::Neutral,
                "Semantic search is enabled",
                Some("Automatic model acquisition and indexing are paused in manual mode."),
            ),
            "pending" => (
                OutcomeState::Neutral,
                "Semantic search is preparing",
                Some("Model acquisition or semantic indexing is still in progress."),
            ),
            "failed" | "unavailable" => (
                OutcomeState::Warning,
                "Semantic search needs attention",
                Some("Inspect the reported reason or run ctx doctor."),
            ),
            _ => (
                OutcomeState::Neutral,
                "Semantic search is enabled",
                Some("Background maintenance has not reported a ready index yet."),
            ),
        }
    };
    // Surface the persisted background failure text so a missing ONNX Runtime,
    // model, or provisioning error is visible instead of only a state word.
    let background_error = semantic_background_error(report);
    let detail = match background_error.as_deref() {
        Some(error) if matches!(status, "failed" | "unavailable") => Some(error),
        _ => detail,
    };
    let mut document = outcome(
        context,
        Outcome {
            state,
            title,
            detail,
        },
    );
    let daemon_status = str_at(report, "/daemon/status", "unavailable");
    let reason = report
        .pointer("/reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty());
    let builtin_throttling = builtin_throttling_display(report);
    let mut values = vec![
        Field::new("Status", status),
        Field::new("Indexing", indexing_mode),
        Field::new("Background", daemon_status),
        Field::new("Executor", str_at(report, "/executor/kind", "builtin")),
        Field::new("Built-in throttling", &builtin_throttling),
    ];
    if let Some(endpoint) = report
        .pointer("/executor/endpoint")
        .and_then(Value::as_str)
        .filter(|endpoint| !endpoint.is_empty())
    {
        values.push(Field::new("Endpoint", endpoint));
    }
    if let Some(space_id) = report
        .pointer("/executor/space_id")
        .and_then(Value::as_str)
        .filter(|space_id| !space_id.is_empty())
    {
        values.push(Field::new("Space", space_id));
    }
    let dimensions = report
        .pointer("/executor/dimensions")
        .and_then(Value::as_u64)
        .map(|dimensions| dimensions.to_string());
    if let Some(dimensions) = dimensions.as_deref() {
        values.push(Field::new("Dimensions", dimensions));
    }
    if report
        .pointer("/executor/endpoint")
        .and_then(Value::as_str)
        .is_some()
    {
        let content = if str_at(report, "/executor/scope", "remote") == "loopback" {
            if enabled {
                "is sent to the loopback executor; trust it not to retain or forward"
            } else {
                "will be sent to the loopback executor when semantic search is enabled"
            }
        } else if enabled {
            "can be sent to the configured executor when semantic work runs"
        } else {
            "remote transfer is configured for when semantic search is enabled"
        };
        values.push(Field::new("Content", content));
    }
    let progress_display = (enabled && status == "pending")
        .then(|| semantic_traversal_progress_display(report))
        .flatten();
    if let Some(progress) = progress_display.as_deref() {
        values.push(Field::new("Progress", progress));
    }
    if let Some(reason) = reason {
        values.push(Field::new("Reason", reason));
    }
    document.push_blank();
    document.append(section("Semantic", fields(context, &values)));

    let next = if !enabled {
        Some("ctx semantic enable")
    } else if status == "ready" {
        Some("ctx search \"your query\"")
    } else if indexing_mode == "manual" {
        Some("ctx index mode auto")
    } else if matches!(status, "failed" | "unavailable") {
        Some("ctx doctor")
    } else {
        Some("ctx semantic status")
    };
    if let Some(next) = next {
        document.push_blank();
        document.append(section(
            "Next",
            Document::from_line(
                Line::new()
                    .with(Span::text("  "))
                    .with(Span::new(next, Token::Command)),
            ),
        ));
    }
    document
}

pub fn render_semantic_disabled(context: &crate::ui::RenderContext, report: &Value) -> Document {
    let status = str_at(report, "/status", "disabled");
    let pending = status == "disabling";
    let mut document = outcome(
        context,
        Outcome {
            state: if pending {
                OutcomeState::Neutral
            } else {
                OutcomeState::Success
            },
            title: if pending {
                "Semantic search is disabling"
            } else {
                "Semantic search disabled"
            },
            detail: Some(if pending {
                "The opt-out is saved; background serving is stopping. Downloaded assets are retained."
            } else {
                "Downloaded model, runtime, and semantic index data were retained."
            }),
        },
    );
    document.push_blank();
    document.append(section(
        "Semantic",
        fields(context, &[Field::new("Status", status)]),
    ));
    document
}

fn semantic_traversal_progress_display(report: &Value) -> Option<String> {
    let catch_up = report.pointer("/catch_up")?;
    let projection_gen = report
        .pointer("/projection/core_generation_id")
        .and_then(Value::as_str);
    if projection_gen.is_some()
        && catch_up.get("core_generation_id").and_then(Value::as_str) != projection_gen
    {
        return None;
    }
    let done = catch_up.get("sources_completed").and_then(Value::as_u64)?;
    let total = catch_up
        .get("sources_total")
        .and_then(Value::as_u64)
        .filter(|total| *total > 0)?;
    let done = done.min(total);
    let pct = ((u128::from(done) * 100) / u128::from(total)).min(100);
    Some(format!("{done} / {total} sources ({pct}%)"))
}

fn bool_at(report: &Value, pointer: &str) -> bool {
    report
        .pointer(pointer)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn builtin_throttling_display(report: &Value) -> String {
    let configured = report
        .pointer("/builtin_throttling/configured")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let configured = if configured { "enabled" } else { "disabled" };
    let effective = match report.pointer("/builtin_throttling/effective") {
        Some(Value::Bool(true)) => "enabled",
        Some(Value::Bool(false)) => "disabled",
        Some(Value::Null) => "not applicable",
        _ if report
            .pointer("/builtin_throttling/reason")
            .and_then(Value::as_str)
            == Some("external_executor") =>
        {
            "not applicable"
        }
        _ if report.pointer("/executor/kind").and_then(Value::as_str) == Some("http") => {
            "not applicable"
        }
        _ => configured,
    };
    format!("{effective} (configured: {configured})")
}

fn str_at<'a>(report: &'a Value, pointer: &str, fallback: &'a str) -> &'a str {
    report
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or(fallback)
}

/// Persisted error text from the last background semantic iteration, bounded
/// for terminal rendering. Successful runs and resource deferrals omit it.
fn semantic_background_error(report: &Value) -> Option<String> {
    report
        .pointer("/daemon/semantic_index/last_error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|error| !error.is_empty())
        .map(bounded_terminal_detail)
}

#[cfg(test)]
mod tests {
    use ctx_terminal::{RenderContext, StreamKind, TestContext};
    use serde_json::json;

    use super::*;

    #[test]
    fn failed_status_shows_the_background_runtime_error() {
        let rendered = render_semantic_status(
            &context(),
            &json!({
                "enabled": true,
                "status": "failed",
                "reason": "model_load_failed",
                "indexing": {"mode": "auto"},
                "daemon": {
                    "status": "running",
                    "semantic_index": {
                        "status": "pending",
                        "last_run_status": "skipped",
                        "last_run_reason": "model_load_failed",
                        "last_error": "no ONNX Runtime dynamic library candidates were found for linux-x64; set an absolute path with CTX_ONNXRUNTIME_DYLIB",
                    },
                },
            }),
        )
        .render_plain();

        assert!(
            rendered.contains("Semantic search needs attention"),
            "{rendered}"
        );
        assert!(
            rendered.contains("no ONNX Runtime dynamic library candidates were found"),
            "{rendered}"
        );
        assert!(rendered.contains("model_load_failed"), "{rendered}");
    }

    fn context() -> RenderContext {
        RenderContext::for_test(TestContext::pipe(StreamKind::Stdout))
    }

    #[test]
    fn disabled_status_points_to_the_namespace() {
        let rendered = render_semantic_status(
            &context(),
            &json!({
                "enabled": false,
                "status": "disabled",
                "indexing": {"mode": "auto"},
                "daemon": {"status": "running"},
            }),
        )
        .render_plain();

        assert!(
            rendered.contains("Semantic search is disabled"),
            "{rendered}"
        );
        assert!(rendered.contains("ctx semantic enable"), "{rendered}");
    }

    #[test]
    fn manual_pending_status_explains_the_required_lifecycle() {
        let rendered = render_semantic_status(
            &context(),
            &json!({
                "enabled": true,
                "status": "pending",
                "reason": "flat_f32_projection_missing",
                "indexing": {"mode": "manual"},
                "daemon": {"status": "disabled"},
                "executor": {
                    "kind": "http",
                    "endpoint": "https://embed.example.test",
                    "space_id": "acme/multilingual-v2",
                    "dimensions": 768
                },
                "local_only": false,
            }),
        )
        .render_plain();

        assert!(
            rendered.contains("Semantic search is enabled"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Automatic model acquisition and indexing are paused"),
            "{rendered}"
        );
        assert!(rendered.contains("ctx index mode auto"), "{rendered}");
        assert!(
            rendered.contains(
                "Content              can be sent to the configured executor when semantic work runs"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn external_executor_status_makes_the_content_boundary_visible() {
        let rendered = render_semantic_status(
            &context(),
            &json!({
                "enabled": true,
                "status": "ready",
                "indexing": {"mode": "auto"},
                "daemon": {"status": "running"},
                "executor": {
                    "kind": "http",
                    "endpoint": "https://embed.example.test",
                    "space_id": "acme/multilingual-v2",
                    "dimensions": 768
                },
                "builtin_throttling": {
                    "configured": true,
                    "effective": null,
                    "config_source": "default",
                    "reason": "external_executor"
                },
                "local_only": false,
            }),
        )
        .render_plain();

        assert!(rendered.contains("Executor             http"), "{rendered}");
        assert!(
            rendered.contains("https://embed.example.test"),
            "{rendered}"
        );
        assert!(rendered.contains("acme/multilingual-v2"), "{rendered}");
        assert!(rendered.contains("Dimensions"), "{rendered}");
        assert!(rendered.contains("768"), "{rendered}");
        assert!(
            rendered.contains("not applicable (configured: enabled)"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "Content              can be sent to the configured executor when semantic work runs"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn builtin_throttling_human_status_distinguishes_enabled_and_disabled() {
        for (configured, expected) in [
            (true, "enabled (configured: enabled)"),
            (false, "disabled (configured: disabled)"),
        ] {
            let rendered = render_semantic_status(
                &context(),
                &json!({
                    "enabled": true,
                    "status": "pending",
                    "indexing": {"mode": "manual"},
                    "daemon": {"status": "disabled"},
                    "executor": {"kind": "builtin"},
                    "builtin_throttling": {
                        "configured": configured,
                        "effective": configured,
                        "config_source": if configured { "default" } else { "config" },
                    },
                }),
            )
            .render_plain();

            assert!(rendered.contains(expected), "{rendered}");
        }
    }

    #[test]
    fn disabled_external_executor_reports_transfer_as_configured_not_active() {
        let rendered = render_semantic_status(
            &context(),
            &json!({
                "enabled": false,
                "status": "disabled",
                "indexing": {"mode": "auto"},
                "daemon": {"status": "running"},
                "executor": {
                    "kind": "http",
                    "endpoint": "https://embed.example.test"
                },
                "local_only": false,
            }),
        )
        .render_plain();

        assert!(
            rendered.contains(
                "Content              remote transfer is configured for when semantic search is enabled"
            ),
            "{rendered}"
        );
        assert!(
            !rendered.contains("Content              sent to the configured executor"),
            "{rendered}"
        );
    }

    #[test]
    fn loopback_executor_warns_that_the_local_process_can_retain_or_forward_content() {
        let rendered = render_semantic_status(
            &context(),
            &json!({
                "enabled": true,
                "status": "ready",
                "indexing": {"mode": "manual"},
                "daemon": {"status": "disabled"},
                "executor": {
                    "kind": "http",
                    "endpoint": "http://127.0.0.1:8080/",
                    "scope": "loopback",
                    "space_id": "local/model-v1",
                    "dimensions": 384
                },
                "local_only": true,
            }),
        )
        .render_plain();

        assert!(
            rendered.contains(
                "Content              is sent to the loopback executor; trust it not to retain or forward"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn pending_disable_reports_saved_policy_and_background_shutdown() {
        let rendered = render_semantic_disabled(
            &context(),
            &json!({
                "enabled": false,
                "status": "disabling",
            }),
        )
        .render_plain();

        assert!(
            rendered.contains("Semantic search is disabling"),
            "{rendered}"
        );
        assert!(rendered.contains("opt-out is saved"), "{rendered}");
        assert!(rendered.contains("Status  disabling"), "{rendered}");
    }

    #[test]
    fn pending_semantic_status_renders_exact_source_traversal_progress() {
        let rendered = render_semantic_status(
            &context(),
            &json!({
                "enabled": true,
                "status": "pending",
                "reason": "generation_not_acknowledged",
                "indexing": {"mode": "auto"},
                "daemon": {"status": "running"},
                "executor": {"kind": "builtin"},
                "projection": {"core_generation_id": "gen-1"},
                "catch_up": {
                    "core_generation_id": "gen-1",
                    "status": "budget_exhausted",
                    "sources_completed": 1287,
                    "sources_total": 4000,
                },
            }),
        )
        .render_plain();

        assert!(
            rendered.contains("Progress             1287 / 4000 sources (32%)"),
            "{rendered}"
        );
    }
}
