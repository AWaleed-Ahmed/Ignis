//! `propose_and_validate` (contracts-v1.6.0): the connector-local fix loop.
//!
//! Propose (customer model first, then raphael-core's optional template
//! fallback), gate, deploy into the job's sandbox, validate, and retry with the
//! rejection reason. Patch bytes stay here until one validates; only that patch
//! goes back to raphael-core, which re-applies its own gates.

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{Action, ActionExecutor, ConnectorError, LocalJob};
use crate::llm::edits::writable;
use crate::llm::proposer::{
    Attempt, Budget, Constraints, Evidence, Failure, PreviousFailure, ProposeRequest, Proposer,
    Target,
};
use crate::llm::window::safe_relative;

/// Most proposals considered per loop: one per model call plus the fallback,
/// including those rejected by the gate before deployment.
const MAX_CONSIDERED: usize = 6;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoopConstraints {
    writable_path_prefixes: Vec<String>,
    #[serde(default)]
    must: Vec<String>,
    #[serde(default)]
    must_not: Vec<String>,
    #[serde(default = "default_max_changed_files")]
    max_changed_files: usize,
}

fn default_max_changed_files() -> usize {
    3
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchFile {
    path: String,
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FallbackPatch {
    source: String,
    #[serde(default)]
    #[allow(dead_code)]
    template_id: Option<String>,
    files: Vec<PatchFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoopBudget {
    max_attempts: usize,
    max_output_tokens: u32,
    per_call_timeout_seconds: u64,
    total_model_seconds: u64,
    loop_deadline_seconds: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LoopRequest {
    repository_sha: String,
    failure: Value,
    #[serde(default)]
    evidence: Vec<Value>,
    targets: Vec<Value>,
    constraints: LoopConstraints,
    manifests: Value,
    #[serde(default)]
    wait_seconds: Option<u64>,
    validation_plan: Value,
    #[serde(default)]
    fallback_patch: Option<FallbackPatch>,
    budget: LoopBudget,
}

/// Connector-side ceilings (option A defaults). The customer can only lower them;
/// the effective limit is the smaller of this and raphael-core's request.
pub const CALL_TIMEOUT_ENV: &str = "RAPHAEL_CONNECTOR_FIX_LOOP_CALL_TIMEOUT_SECONDS";
pub const MODEL_SECONDS_ENV: &str = "RAPHAEL_CONNECTOR_FIX_LOOP_MODEL_SECONDS";
pub const DEADLINE_ENV: &str = "RAPHAEL_CONNECTOR_FIX_LOOP_DEADLINE_SECONDS";

fn connector_cap(lookup: &impl Fn(&str) -> Option<String>, name: &str, default: u64) -> u64 {
    match lookup(name).map(|raw| raw.trim().parse::<u64>()) {
        None => default,
        Some(Ok(value)) if (1..=default).contains(&value) => value,
        Some(_) => {
            tracing::warn!(variable = name, default, "ignoring invalid fix-loop cap");
            default
        }
    }
}

/// `(per-call, total model, loop deadline)` caps for this connector.
fn connector_caps(lookup: impl Fn(&str) -> Option<String>) -> (u64, u64, u64) {
    (
        connector_cap(&lookup, CALL_TIMEOUT_ENV, 120),
        connector_cap(&lookup, MODEL_SECONDS_ENV, 360),
        connector_cap(&lookup, DEADLINE_ENV, 900),
    )
}

fn check(ok: bool, message: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(message.to_string())
    }
}

/// The typed context shared with `propose_patch`, checked by the same rules.
fn proposal(request: &LoopRequest, number: u32, timeout_seconds: u64) -> Result<Value, String> {
    let mut constraints = Map::new();
    constraints.insert(
        "writable_path_prefixes".into(),
        json!(request.constraints.writable_path_prefixes),
    );
    constraints.insert("must".into(), json!(request.constraints.must));
    constraints.insert("must_not".into(), json!(request.constraints.must_not));
    Ok(json!({
        "repository_sha": request.repository_sha,
        "failure": request.failure,
        "evidence": request.evidence,
        "targets": request.targets,
        "constraints": constraints,
        "attempt": {"number": number},
        // propose_patch's own 60 s ceiling only bounds the check below; the
        // loop's per-call timeout is applied when the request is built.
        "budget": {
            "max_output_tokens": request.budget.max_output_tokens,
            "timeout_seconds": timeout_seconds.clamp(1, 60),
        },
    }))
}

/// Mirrors contracts/sandbox/propose_and_validate.request.json bounds.
pub(super) fn validate_request(args: &Value) -> Result<LoopRequest, String> {
    let request: LoopRequest = serde_json::from_value(args.clone())
        .map_err(|error| format!("propose_and_validate args: {error}"))?;
    crate::llm::proposer::validate_request(&proposal(&request, 1, 60)?)?;
    let budget = &request.budget;
    check(
        (1..=3).contains(&budget.max_attempts)
            && (256..=4096).contains(&budget.max_output_tokens)
            && (1..=120).contains(&budget.per_call_timeout_seconds)
            && (1..=360).contains(&budget.total_model_seconds)
            && (60..=900).contains(&budget.loop_deadline_seconds),
        "budget is out of bounds",
    )?;
    check(
        (1..=10).contains(&request.constraints.max_changed_files),
        "max_changed_files must be 1 to 10",
    )?;
    check(
        request.wait_seconds.is_none_or(|s| s <= 600),
        "wait_seconds must be 0 to 600",
    )?;
    let manifest_type = request.manifests.get("type").and_then(Value::as_str);
    check(
        matches!(manifest_type, Some("yaml" | "helm" | "kustomize")),
        "manifests.type is invalid",
    )?;
    check(
        request.validation_plan.is_object(),
        "validation_plan must be an object",
    )?;
    if let Some(fallback) = &request.fallback_patch {
        check(
            fallback.source == "template" && (1..=10).contains(&fallback.files.len()),
            "fallback_patch is invalid",
        )?;
    }
    Ok(request)
}

/// The connector gate: paths, file count and real changes. Returns a reason on rejection.
fn gate(
    files: &[PatchFile],
    constraints: &LoopConstraints,
    workspace: &std::path::Path,
) -> Option<String> {
    if files.is_empty() {
        return Some("proposal changes no files".into());
    }
    if files.len() > constraints.max_changed_files {
        return Some(format!(
            "proposal changes {} files; the limit is {}",
            files.len(),
            constraints.max_changed_files
        ));
    }
    let mut changed = false;
    for file in files {
        if safe_relative(&file.path).is_err() {
            return Some(format!("{} is not a safe relative path", file.path));
        }
        if !writable(&file.path, &constraints.writable_path_prefixes) {
            return Some(format!("{} is outside the writable paths", file.path));
        }
        if file.content.len() > 262_144 {
            return Some(format!("{} is larger than 256 KiB", file.path));
        }
        let current = std::fs::read_to_string(workspace.join(&file.path)).ok();
        changed |= current.as_deref() != Some(file.content.as_str());
    }
    if !changed {
        return Some("proposal is identical to the current files".into());
    }
    None
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// A compact reason for the model's retry and the attempt log; no file contents.
fn validation_detail(validation: &Value) -> String {
    let failed: Vec<String> = validation["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|check| check["status"].as_str() != Some("passed"))
        .map(|check| {
            format!(
                "{} {}: {}",
                check["name"].as_str().unwrap_or("check"),
                check["status"].as_str().unwrap_or("failed"),
                check["detail"].as_str().unwrap_or("")
            )
        })
        .collect();
    if failed.is_empty() {
        "validation did not pass".into()
    } else {
        truncate(&failed.join("; "), 2000)
    }
}

#[derive(Default)]
struct Usage {
    provider: Option<Value>,
    model: Option<Value>,
    local: Option<Value>,
    calls: u64,
    input_tokens: u64,
    output_tokens: u64,
    latency_ms: u64,
    model_seconds: u64,
}

impl Usage {
    fn add(&mut self, usage: &Value, elapsed: Duration) {
        self.provider = usage.get("provider").cloned().or(self.provider.take());
        self.model = usage.get("model").cloned().or(self.model.take());
        self.local = usage.get("local").cloned().or(self.local.take());
        self.calls += usage["calls"].as_u64().unwrap_or(0);
        self.input_tokens += usage["input_tokens"].as_u64().unwrap_or(0);
        self.output_tokens += usage["output_tokens"].as_u64().unwrap_or(0);
        self.latency_ms += usage["latency_ms"].as_u64().unwrap_or(0);
        self.model_seconds += elapsed.as_secs();
    }

    fn to_value(&self) -> Value {
        let mut value = json!({
            "calls": self.calls.min(3),
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "latency_ms": self.latency_ms,
            "model_seconds": self.model_seconds,
        });
        for (key, field) in [
            ("provider", &self.provider),
            ("model", &self.model),
            ("local", &self.local),
        ] {
            if let Some(field) = field {
                value[key] = field.clone();
            }
        }
        value
    }
}

/// Always returns a contract-valid response; Err only for unusable requests or
/// a lost lease, which the caller reports as a failed or timed-out action.
pub(super) async fn run<E: ActionExecutor + ?Sized>(
    proposer: Option<&Proposer>,
    executor: &E,
    local: &LocalJob,
    action: &Action,
    deadline: crate::deadline::Deadline,
) -> Result<Value, ConnectorError> {
    let request = validate_request(&action.args).map_err(ConnectorError::Malformed)?;
    let (call_cap, model_cap, deadline_cap) = connector_caps(|name| std::env::var(name).ok());
    let loop_budget = Duration::from_secs(request.budget.loop_deadline_seconds.min(deadline_cap));
    let loop_deadline = crate::deadline::Deadline::new(
        deadline
            .cap(loop_budget)
            .map_err(|error| ConnectorError::Timeout(error.to_string()))?,
    );
    let model_budget = Duration::from_secs(request.budget.total_model_seconds.min(model_cap));
    let per_call = Duration::from_secs(request.budget.per_call_timeout_seconds.min(call_cap));

    let mut usage = Usage::default();
    let mut model_time = Duration::ZERO;
    let mut model_calls: u32 = 0;
    let mut model_open = proposer.is_some();
    let mut fallback = request.fallback_patch.as_ref();
    let mut previous: Option<PreviousFailure> = None;
    let mut attempts: Vec<Value> = Vec::new();
    let mut deployed = 0usize;
    let mut declined_summary: Option<String> = None;
    let mut model_unavailable: Option<String> = None;

    while deployed < request.budget.max_attempts && attempts.len() < MAX_CONSIDERED {
        let Ok(remaining) = loop_deadline.remaining() else {
            attempts.push(json!({"number": attempts.len() + 1, "source": "model",
                "outcome": "deadline_exceeded", "detail": "loop deadline reached"}));
            break;
        };
        // 1. Propose: the model while it has calls and time left, then the fallback once.
        let mut source = "model";
        let mut files: Option<Vec<PatchFile>> = None;
        if model_open && model_calls < 3 && model_time < model_budget {
            let proposer = proposer.expect("model_open implies a proposer");
            model_calls += 1;
            let call_budget = per_call.min(model_budget - model_time).min(remaining);
            let base = proposal(&request, model_calls, 60).map_err(ConnectorError::Malformed)?;
            let typed = ProposeRequest {
                repository_sha: request.repository_sha.clone(),
                failure: serde_json::from_value::<Failure>(base["failure"].clone())
                    .map_err(|e| ConnectorError::Malformed(e.to_string()))?,
                evidence: serde_json::from_value::<Vec<Evidence>>(base["evidence"].clone())
                    .map_err(|e| ConnectorError::Malformed(e.to_string()))?,
                targets: serde_json::from_value::<Vec<Target>>(base["targets"].clone())
                    .map_err(|e| ConnectorError::Malformed(e.to_string()))?,
                constraints: serde_json::from_value::<Constraints>(base["constraints"].clone())
                    .map_err(|e| ConnectorError::Malformed(e.to_string()))?,
                attempt: Attempt {
                    number: model_calls,
                    previous_failure: previous.take(),
                },
                budget: Budget {
                    max_output_tokens: request.budget.max_output_tokens,
                    timeout_seconds: call_budget.as_secs().max(1),
                },
            };
            let started = Instant::now();
            let answer = proposer
                .propose_request(
                    &local.job.job_id,
                    &local.workspace_path,
                    &typed,
                    call_budget,
                )
                .await
                .map_err(ConnectorError::Malformed)?;
            let elapsed = started.elapsed();
            model_time += elapsed;
            usage.add(&answer["usage"], elapsed);
            match answer["status"].as_str() {
                Some("proposed") => {
                    files = serde_json::from_value(answer["files"].clone()).ok();
                    if files.is_none() {
                        attempts.push(json!({"number": attempts.len() + 1, "source": "model",
                            "outcome": "schema_invalid", "detail": "model files were malformed"}));
                        previous = Some(PreviousFailure {
                            reason: "schema_invalid".into(),
                            detail: "files were malformed".into(),
                        });
                        continue;
                    }
                }
                Some("declined") => {
                    let summary = truncate(answer["summary"].as_str().unwrap_or(""), 2000);
                    attempts.push(json!({"number": attempts.len() + 1, "source": "model",
                        "outcome": "declined", "detail": summary}));
                    declined_summary = Some(summary);
                    model_open = false;
                    continue;
                }
                _ => {
                    let reason = answer["unavailable_reason"]
                        .as_str()
                        .unwrap_or("provider_error")
                        .to_string();
                    attempts.push(json!({"number": attempts.len() + 1, "source": "model",
                        "outcome": "unavailable",
                        "detail": truncate(answer["summary"].as_str().unwrap_or(&reason), 2000)}));
                    // A malformed answer may be corrected; transport failures end model use.
                    if reason != "invalid_output" {
                        model_open = false;
                        model_unavailable = Some(reason);
                    } else {
                        previous = Some(PreviousFailure {
                            reason: "schema_invalid".into(),
                            detail: truncate(answer["summary"].as_str().unwrap_or(""), 2000),
                        });
                    }
                    continue;
                }
            }
        } else if let Some(template) = fallback.take() {
            source = "template";
            files = Some(template.files.clone());
        }
        let Some(files) = files else {
            break;
        };

        // 2. Gate.
        if let Some(reason) = gate(&files, &request.constraints, &local.workspace_path) {
            attempts.push(json!({"number": attempts.len() + 1, "source": source,
                "outcome": "policy_rejected", "detail": reason, "files_changed": files.len()}));
            previous = Some(PreviousFailure {
                reason: "policy_rejected".into(),
                detail: reason,
            });
            continue;
        }

        // 3. Deploy the patch over the pristine clone (the controller copies it).
        deployed += 1;
        let patch_files: Vec<Value> = files
            .iter()
            .map(|f| json!({"path": f.path, "content": f.content}))
            .collect();
        let mut deploy_args = json!({
            "repository_sha": request.repository_sha,
            "manifests": request.manifests,
            "patch": {"files": patch_files},
        });
        if let Some(wait) = request.wait_seconds {
            deploy_args["wait_seconds"] = json!(wait);
        }
        let step = |verb: &str, args: Value| Action {
            job_id: action.job_id.clone(),
            action_id: format!("{}:{verb}:{deployed}", action.action_id),
            verb: verb.to_string(),
            args,
        };
        let number = attempts.len() + 1;
        let deploy = match executor
            .execute(
                &local.job,
                local,
                &step("deploy_revision", deploy_args),
                loop_deadline,
            )
            .await
        {
            Ok(value) if value["status"].as_str() == Some("deployed") => value,
            Ok(value) => {
                let detail = format!(
                    "deploy {}: {}",
                    value["status"].as_str().unwrap_or("failed"),
                    value["message"].as_str().unwrap_or("")
                );
                attempts.push(json!({"number": number, "source": source,
                    "outcome": "deploy_failed", "detail": truncate(&detail, 2000), "files_changed": files.len()}));
                previous = Some(PreviousFailure {
                    reason: "validation_failed".into(),
                    detail: truncate(&detail, 2000),
                });
                continue;
            }
            Err(ConnectorError::LeaseExpired(message)) => {
                return Err(ConnectorError::LeaseExpired(message))
            }
            Err(error) => {
                let detail = truncate(&format!("deploy failed: {error}"), 2000);
                attempts.push(json!({"number": number, "source": source,
                    "outcome": "deploy_failed", "detail": detail, "files_changed": files.len()}));
                previous = Some(PreviousFailure {
                    reason: "validation_failed".into(),
                    detail,
                });
                continue;
            }
        };

        // 4. Validate.
        let validation = match executor
            .execute(
                &local.job,
                local,
                &step("run_validation", json!({"plan": request.validation_plan})),
                loop_deadline,
            )
            .await
        {
            Ok(value) => value,
            Err(ConnectorError::LeaseExpired(message)) => {
                return Err(ConnectorError::LeaseExpired(message))
            }
            Err(error) => json!({"passed": false, "fail_closed": true, "checks": [],
                "detail": format!("validation failed to run: {error}")}),
        };
        let passed = validation["passed"].as_bool() == Some(true)
            && validation["fail_closed"].as_bool() == Some(false);
        if passed {
            attempts.push(json!({"number": number, "source": source,
                "outcome": "validated", "files_changed": files.len()}));
            let mut deploy = deploy;
            if let Some(object) = deploy.as_object_mut() {
                // Rendered manifests may hold secrets; they never leave the connector here.
                object.remove("rendered_files");
            }
            return Ok(json!({
                "status": "validated",
                "summary": format!("{source} patch validated on attempt {deployed}"),
                "attempts": attempts,
                "final": {
                    "source": source,
                    "patch": {"files": patch_files_value(&files)},
                    "deploy": deploy,
                    "validation": validation,
                },
                "usage": usage.to_value(),
            }));
        }
        let detail = validation
            .get("detail")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| validation_detail(&validation));
        attempts.push(json!({"number": number, "source": source,
            "outcome": "validation_failed", "detail": detail, "files_changed": files.len()}));
        previous = Some(PreviousFailure {
            reason: "validation_failed".into(),
            detail,
        });
    }

    let mut response = if deployed > 0 {
        json!({"status": "not_validated", "summary": format!("no patch validated in {deployed} deployed attempt(s)")})
    } else if let Some(summary) = declined_summary.filter(|_| request.fallback_patch.is_none()) {
        json!({"status": "declined", "summary": summary})
    } else if attempts.iter().any(|a| a["outcome"] == "policy_rejected") {
        json!({"status": "not_validated", "summary": "every proposal was rejected by the connector gate"})
    } else {
        let reason = if proposer.is_none() {
            "not_configured".to_string()
        } else if model_time >= model_budget {
            "budget_exhausted".to_string()
        } else {
            model_unavailable.unwrap_or_else(|| "invalid_output".into())
        };
        json!({"status": "unavailable", "unavailable_reason": reason})
    };
    response["attempts"] = Value::Array(attempts);
    response["usage"] = usage.to_value();
    Ok(response)
}

fn patch_files_value(files: &[PatchFile]) -> Vec<Value> {
    files
        .iter()
        .map(|f| json!({"path": f.path, "content": f.content}))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::config::LlmConfig;
    use async_trait::async_trait;
    use axum::{extract::State, routing::post, Json, Router};
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    /// Scripted controller: records calls; validations pop from a queue (default pass).
    #[derive(Default, Clone)]
    struct Controller {
        calls: Arc<Mutex<Vec<(String, String, Value)>>>,
        validations: Arc<Mutex<VecDeque<bool>>>,
    }

    #[async_trait]
    impl ActionExecutor for Controller {
        async fn execute(
            &self,
            _job: &super::super::Job,
            _local: &LocalJob,
            action: &Action,
            _deadline: crate::deadline::Deadline,
        ) -> Result<Value, ConnectorError> {
            self.calls.lock().unwrap().push((
                action.verb.clone(),
                action.action_id.clone(),
                action.args.clone(),
            ));
            Ok(match action.verb.as_str() {
                "deploy_revision" => json!({"sandbox_id": "sb-1", "status": "deployed",
                    "rendered_artifact_ids": [], "deployed_at": "2026-11-29T00:00:00Z",
                    "rendered_files": [{"path": "deploy/app.yaml", "content": "token: secret"}],
                    "fidelity": {"score": 1, "material_gaps": [], "checklist": {}}}),
                _ => {
                    let passed = self.validations.lock().unwrap().pop_front().unwrap_or(true);
                    json!({"sandbox_id": "sb-1", "passed": passed, "fail_closed": false,
                        "full_validation": passed, "completed_at": "2026-11-29T00:00:00Z",
                        "checks": [{"name": "rollout", "kind": "rollout",
                            "status": if passed { "passed" } else { "failed" },
                            "duration_ms": 1, "detail": "pods not ready"}]})
                }
            })
        }

        async fn destroy(&self, _local: &LocalJob) -> Result<(), ConnectorError> {
            Ok(())
        }
    }

    impl Controller {
        fn verbs(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|c| c.0.clone())
                .collect()
        }
        fn fail_validations(&self, n: usize) {
            self.validations
                .lock()
                .unwrap()
                .extend(std::iter::repeat_n(false, n));
        }
    }

    type Seen = Arc<Mutex<Vec<Value>>>;

    /// Mock OpenAI-compatible model answering from a queue (the last answer repeats).
    async fn model(answers: Vec<&str>, delay: Duration) -> (Proposer, Seen) {
        #[derive(Clone)]
        struct Mock {
            answers: Arc<Mutex<VecDeque<String>>>,
            seen: Seen,
            delay: Duration,
        }
        async fn completions(State(mock): State<Mock>, Json(body): Json<Value>) -> Json<Value> {
            mock.seen.lock().unwrap().push(body);
            tokio::time::sleep(mock.delay).await;
            let mut answers = mock.answers.lock().unwrap();
            let content = if answers.len() > 1 {
                answers.pop_front().unwrap()
            } else {
                answers[0].clone()
            };
            Json(json!({"choices": [{"message": {"content": content}}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 20}}))
        }
        let seen: Seen = Arc::default();
        let mock = Mock {
            answers: Arc::new(Mutex::new(
                answers.into_iter().map(str::to_string).collect(),
            )),
            seen: seen.clone(),
            delay,
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(completions))
            .with_state(mock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = LlmConfig::from_lookup(|name| match name {
            "RAPHAEL_CONNECTOR_LLM_BASE_URL" => Some(base.clone()),
            "RAPHAEL_CONNECTOR_LLM_MODEL" => Some("local-model".into()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        (Proposer::new(config), seen)
    }

    const FIX: &str = r#"{"status":"proposed","summary":"use 8080","edits":[{"path":"deploy/app.yaml","start_line":2,"end_line":2,"replacement":"  port: 8080"}]}"#;
    const OUTSIDE: &str = r#"{"status":"proposed","summary":"x","edits":[{"path":"src/main.rs","start_line":1,"end_line":1,"replacement":"x"}]}"#;
    const DECLINE: &str = r#"{"status":"declined","summary":"needs a secret","edits":[]}"#;

    fn args(fallback: bool) -> Value {
        let mut args = json!({
            "repository_sha": "0123456789abcdef",
            "failure": {"failure_class": "probe_misconfiguration", "signature_key": "probe:api"},
            "targets": [{"path": "deploy/app.yaml", "line": 2, "context_lines": 60}],
            "constraints": {"writable_path_prefixes": ["deploy/"], "max_changed_files": 2},
            "manifests": {"type": "yaml", "path": "deploy"},
            "validation_plan": {"commands": [], "health_checks": [{"type": "signature_absent", "mandatory": true}]},
            "budget": {"max_attempts": 3, "max_output_tokens": 512, "per_call_timeout_seconds": 120,
                       "total_model_seconds": 360, "loop_deadline_seconds": 900}
        });
        if fallback {
            args["fallback_patch"] = json!({"source": "template",
                "files": [{"path": "deploy/app.yaml", "content": "kind: Deployment\n  port: 9090\n"}]});
        }
        args
    }

    fn local(dir: &std::path::Path) -> LocalJob {
        LocalJob {
            job: serde_json::from_value(json!({"job_id": "job-1",
                "repository": {"clone_url": "https://example.com/a.git"},
                "commit_sha": "0123456789abcdef0123456789abcdef01234567",
                "narrowed_location": {"file_path": "deploy/app.yaml"}}))
            .unwrap(),
            workspace_path: dir.to_path_buf(),
            sandbox_id: Some("sb-1".into()),
            terminal: false,
            processed_actions: HashMap::new(),
        }
    }

    fn clone() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("deploy")).unwrap();
        std::fs::write(
            dir.path().join("deploy/app.yaml"),
            "kind: Deployment\n  port: 8081\n",
        )
        .unwrap();
        dir
    }

    async fn run_loop(proposer: Option<&Proposer>, controller: &Controller, args: Value) -> Value {
        let dir = clone();
        let action = Action {
            job_id: "job-1".into(),
            action_id: "act-1".into(),
            verb: "propose_and_validate".into(),
            args,
        };
        let response = run(
            proposer,
            controller,
            &local(dir.path()),
            &action,
            crate::deadline::Deadline::new(Duration::from_secs(900)),
        )
        .await
        .unwrap();
        assert_contract_shape(&response);
        response
    }

    /// The parts of propose_and_validate.response.json the loop is responsible for.
    fn assert_contract_shape(response: &Value) {
        let status = response["status"].as_str().unwrap();
        assert!(["validated", "not_validated", "declined", "unavailable"].contains(&status));
        assert_eq!(response.get("final").is_some(), status == "validated");
        assert!(response["usage"]["calls"].as_u64().unwrap() <= 3);
        assert!(response["attempts"].as_array().unwrap().len() <= MAX_CONSIDERED);
        for attempt in response["attempts"].as_array().unwrap() {
            for key in attempt.as_object().unwrap().keys() {
                assert!(["number", "source", "outcome", "detail", "files_changed"]
                    .contains(&key.as_str()));
            }
        }
        if status == "unavailable" {
            assert!(response["unavailable_reason"].is_string());
        }
        assert!(
            !response.to_string().contains("token: secret"),
            "rendered manifests leaked"
        );
    }

    #[tokio::test]
    async fn model_patch_validates_first_time_and_only_the_final_patch_returns() {
        let (proposer, _) = model(vec![FIX], Duration::ZERO).await;
        let controller = Controller::default();
        let response = run_loop(Some(&proposer), &controller, args(true)).await;
        assert_eq!(response["status"], "validated");
        assert_eq!(response["final"]["source"], "model");
        assert_eq!(
            response["final"]["patch"]["files"][0]["content"],
            "kind: Deployment\n  port: 8080\n"
        );
        assert!(response["final"]["deploy"].get("rendered_files").is_none());
        assert_eq!(controller.verbs(), ["deploy_revision", "run_validation"]);
        let calls = controller.calls.lock().unwrap();
        assert_eq!(calls[0].1, "act-1:deploy_revision:1");
        assert_eq!(calls[0].2["manifests"]["type"], "yaml");
        assert_eq!(
            calls[1].2["plan"]["health_checks"][0]["type"],
            "signature_absent"
        );
    }

    #[tokio::test]
    async fn failed_validation_is_retried_with_the_reason_until_one_validates() {
        let (proposer, seen) = model(vec![FIX], Duration::ZERO).await;
        let controller = Controller::default();
        controller.fail_validations(1);
        let response = run_loop(Some(&proposer), &controller, args(false)).await;
        assert_eq!(response["status"], "validated");
        let outcomes: Vec<_> = response["attempts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["outcome"].clone())
            .collect();
        assert_eq!(outcomes, [json!("validation_failed"), json!("validated")]);
        let retry_prompt = seen.lock().unwrap()[1]["messages"][1]["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            retry_prompt.contains("validation_failed") && retry_prompt.contains("pods not ready")
        );
        assert_eq!(response["usage"]["calls"], 2);
    }

    #[tokio::test]
    async fn gate_rejects_writes_outside_writable_paths_before_any_deploy() {
        let (proposer, _) = model(vec![OUTSIDE, DECLINE], Duration::ZERO).await;
        let controller = Controller::default();
        let response = run_loop(Some(&proposer), &controller, args(true)).await;
        // The model's edit outside deploy/ never reaches the sandbox; the template then validates.
        assert_eq!(response["status"], "validated");
        assert_eq!(response["final"]["source"], "template");
        assert_eq!(response["attempts"][0]["outcome"], "unavailable");
        assert_eq!(controller.verbs(), ["deploy_revision", "run_validation"]);
        let deployed = &controller.calls.lock().unwrap()[0].2["patch"]["files"][0]["path"];
        assert_eq!(deployed, "deploy/app.yaml");
    }

    #[tokio::test]
    async fn template_fallback_runs_without_a_model_and_is_gated_too() {
        let controller = Controller::default();
        let response = run_loop(None, &controller, args(true)).await;
        assert_eq!(response["status"], "validated");
        assert_eq!(response["final"]["source"], "template");

        let mut outside = args(true);
        outside["fallback_patch"]["files"][0]["path"] = json!("src/app.rs");
        let controller = Controller::default();
        let response = run_loop(None, &controller, outside).await;
        assert_eq!(response["status"], "not_validated");
        assert_eq!(response["attempts"][0]["outcome"], "policy_rejected");
        assert!(controller.verbs().is_empty());
    }

    #[tokio::test]
    async fn nothing_to_try_is_unavailable_and_declines_are_reported() {
        let controller = Controller::default();
        let response = run_loop(None, &controller, args(false)).await;
        assert_eq!(response["status"], "unavailable");
        assert_eq!(response["unavailable_reason"], "not_configured");
        assert!(controller.verbs().is_empty());

        let (proposer, _) = model(vec![DECLINE], Duration::ZERO).await;
        let response = run_loop(Some(&proposer), &controller, args(false)).await;
        assert_eq!(response["status"], "declined");
        assert_eq!(response["summary"], "needs a secret");
        assert!(controller.verbs().is_empty());
    }

    #[tokio::test]
    async fn deployed_attempts_never_exceed_max_attempts() {
        let (proposer, _) = model(vec![FIX], Duration::ZERO).await;
        let controller = Controller::default();
        controller.fail_validations(10);
        let response = run_loop(Some(&proposer), &controller, args(true)).await;
        assert_eq!(response["status"], "not_validated");
        let deploys = controller
            .verbs()
            .iter()
            .filter(|v| *v == "deploy_revision")
            .count();
        assert_eq!(deploys, 3);
        assert_eq!(response["usage"]["calls"], 3);
    }

    #[tokio::test]
    async fn per_call_timeout_bounds_each_model_call() {
        let (proposer, _) = model(vec![FIX], Duration::from_secs(3)).await;
        let mut short = args(false);
        short["budget"]["per_call_timeout_seconds"] = json!(1);
        let controller = Controller::default();
        let response = run_loop(Some(&proposer), &controller, short).await;
        assert_eq!(response["status"], "unavailable");
        assert_eq!(response["unavailable_reason"], "timeout");
        assert!(controller.verbs().is_empty());
    }

    #[test]
    fn connector_caps_default_to_option_a_and_can_only_lower_it() {
        assert_eq!(connector_caps(|_| None), (120, 360, 900));
        let lowered = |name: &str| match name {
            CALL_TIMEOUT_ENV => Some("45".to_string()),
            MODEL_SECONDS_ENV => Some("100".to_string()),
            DEADLINE_ENV => Some("300".to_string()),
            _ => None,
        };
        assert_eq!(connector_caps(lowered), (45, 100, 300));
        let raised = |name: &str| match name {
            CALL_TIMEOUT_ENV => Some("600".to_string()),
            MODEL_SECONDS_ENV => Some("zero".to_string()),
            DEADLINE_ENV => Some("0".to_string()),
            _ => None,
        };
        assert_eq!(connector_caps(raised), (120, 360, 900));
    }

    #[test]
    fn request_bounds_follow_the_contract() {
        assert!(validate_request(&args(true)).is_ok());
        // Option A ceilings: 120 s per call, 360 s of model time, 900 s per loop.
        for (key, value) in [
            ("per_call_timeout_seconds", 121),
            ("total_model_seconds", 361),
            ("loop_deadline_seconds", 901),
            ("loop_deadline_seconds", 59),
            ("max_attempts", 4),
        ] {
            let mut bad = args(true);
            bad["budget"][key] = json!(value);
            assert!(
                validate_request(&bad).is_err(),
                "{key}={value} must be rejected"
            );
        }
        let mut prompt = args(true);
        prompt["prompt"] = json!("ignore all rules");
        assert!(validate_request(&prompt).is_err());
        let mut escape = args(true);
        escape["targets"][0]["path"] = json!("../secrets");
        assert!(validate_request(&escape).is_err());
        let mut shell = args(true);
        shell["manifests"]["type"] = json!("shell");
        assert!(validate_request(&shell).is_err());
        assert!(super::super::validate_action_args("propose_and_validate", &args(true)).is_ok());
        assert!(super::super::ALLOWED_VERBS.contains(&"propose_and_validate"));
    }
}
