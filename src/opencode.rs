//! OpenCode's own OTLP traces (OpenCode 2.3, `ROADMAP-0.6-1.0.md` 5.9).
//!
//! OpenCode exports traces (OTLP/HTTP JSON) when `OTEL_EXPORTER_OTLP_ENDPOINT` is set
//! (docs/INSTRUMENTATION.md § OpenCode), as `service.name = opencode`. `tests/opencode.rs` reads
//! spans built from its source (`tests/fixtures/opencode/2.3-source/`):
//!
//! - a `SessionRunner.drain` root per turn, every span in it annotated with `session.id`;
//! - a `SessionStep.attempt` per model call: the provider and model, the agent
//!   (`gen_ai.agent.name`), and when it ends the usage (`gen_ai.usage.*`) and OpenCode's own
//!   price for it (`opencode.usage.cost_usd`, kept as an attribute: evald prices the call from its
//!   tokens, as for every other source);
//! - an `LLM.stream` span inside each attempt, covering only the provider stream, with the
//!   provider and model but no usage;
//! - a `Tool.execute` span per tool call (`gen_ai.tool.name`, `gen_ai.tool.call.id`).
//!
//! What this module fixes: **`LLM.stream` is the same call as its attempt.** It names a model, so
//! evald took it for a second model call, with its usage missing: every call counted twice in a
//! session, and a usage warning on each. Its usage is set aside as a copy
//! ([`crate::agent::USAGE_COPY`]), as for Codex's and Gemini CLI's traced copies of their calls.
//!
//! And **the stream, not the attempt, is the model's time.** The attempt's span also runs the
//! tools its turn called, so `evald latency` times the call by its stream
//! ([`crate::latency::TIMING_KEY`]: `model` on the stream, `turn` on the attempt). The attempt
//! stays the priced call.

use crate::model::NormalizedSpan;

/// The `service.name` OpenCode exports under.
pub const SERVICE_NAME: &str = "opencode";

/// Whether spans from this service are OpenCode's.
pub(crate) fn is_trace_scope(service_name: Option<&str>) -> bool {
    service_name == Some(SERVICE_NAME)
}

/// The fix-up above, on one of OpenCode's spans.
pub(crate) fn fix_trace_span(n: &mut NormalizedSpan) {
    use crate::latency::{TIMING_KEY, TIMING_MODEL, TIMING_TURN};
    let timing = match n.name.as_str() {
        "LLM.stream" => {
            crate::agent::set_aside(n, crate::agent::USAGE_COPY);
            TIMING_MODEL
        }
        "SessionStep.attempt" => TIMING_TURN,
        _ => return,
    };
    n.raw_attributes
        .insert(TIMING_KEY.into(), serde_json::Value::String(timing.into()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_provider_stream_is_a_copy_of_its_call_and_the_attempt_is_the_call() {
        let mut stream = crate::store::test_span("t", "s", 1);
        stream.name = "LLM.stream".into();
        stream.oi_kind = Some("LLM".into());
        fix_trace_span(&mut stream);
        assert_eq!(stream.oi_kind.as_deref(), Some("CHAIN"));
        assert_eq!(
            stream.raw_attributes[crate::agent::USAGE_KEY],
            serde_json::json!(crate::agent::USAGE_COPY)
        );
        // The stream is the model's time, the attempt the turn's.
        assert_eq!(
            stream.raw_attributes[crate::latency::TIMING_KEY],
            serde_json::json!(crate::latency::TIMING_MODEL)
        );

        let mut attempt = crate::store::test_span("t", "a", 1);
        attempt.name = "SessionStep.attempt".into();
        attempt.oi_kind = Some("LLM".into());
        fix_trace_span(&mut attempt);
        assert_eq!(attempt.oi_kind.as_deref(), Some("LLM"));
        assert_eq!(
            attempt.raw_attributes[crate::latency::TIMING_KEY],
            serde_json::json!(crate::latency::TIMING_TURN)
        );
        assert!(!attempt.raw_attributes.contains_key(crate::agent::USAGE_KEY));
    }

    #[test]
    fn only_opencode_s_service_is_opencode_s() {
        assert!(is_trace_scope(Some("opencode")));
        assert!(!is_trace_scope(Some("opencode-proxy")));
        assert!(!is_trace_scope(None));
    }
}
