use super::{
    Daemon, MethodResult, SpaceId, Value, json, param_space, param_str, rex_host, store_err,
    validate_repo_for_host,
};
use ryugu_core::DecisionPlan;

fn validate_target(daemon: &Daemon, plan: &DecisionPlan) -> Result<(), (&'static str, String)> {
    if rex_host(daemon, &plan.host).is_none() {
        return Err(("invalid_argument", "unknown placement".into()));
    }
    if let Some(repo) = &plan.repo_path
        && validate_repo_for_host(daemon, &plan.host, repo)? != *repo
    {
        return Err(("conflict", "repository changed or not canonical".into()));
    }
    Ok(())
}

pub(super) fn propose(
    daemon: &Daemon,
    space: &SpaceId,
    key: &str,
    host: &str,
    input: &Value,
) -> MethodResult {
    if !input.is_object() {
        return Err(("invalid_argument", "expected plan object".into()));
    }
    let mut value = input.clone();
    value["host"] = json!(host);
    let mut plan: DecisionPlan =
        serde_json::from_value(value).map_err(|e| ("invalid_argument", e.to_string()))?;
    plan.validate()
        .map_err(|e| ("invalid_argument", e.to_string()))?;
    if let Some(repo) = &plan.repo_path {
        plan.repo_path = Some(validate_repo_for_host(daemon, host, repo)?);
    }
    if rex_host(daemon, host).is_none() {
        return Err(("invalid_argument", "unknown placement".into()));
    }
    daemon
        .lock_store()
        .plan(space, key, &plan)
        .map_err(store_err)
}

pub(super) fn operator(daemon: &Daemon, method: &str, p: &Value) -> MethodResult {
    let space = param_space(daemon, p)?;
    let number = |key: &str| {
        p[key]
            .as_i64()
            .ok_or_else(|| ("invalid_argument", format!("{key} required")))
    };
    let revision = || number("expected_revision");
    let request = || param_str(p, "request_id");
    match method {
        "propose_plan" => {
            let key = ryugu_core::OperationId::parse(param_str(p, "operation_id")?)
                .map_err(|e| ("invalid_argument", e.to_string()))?;
            propose(
                daemon,
                &space,
                &format!("plan:{}:{key}", space.as_str()),
                p["host"].as_str().unwrap_or("local"),
                &p["plan"],
            )
        }
        "decide_plan" => {
            let id = request()?;
            if p.get("dismiss").is_some() && (p.get("choice").is_some() || p["dismiss"] != true) {
                return Err(("invalid_argument", "specify only choice or dismiss".into()));
            }
            let choice = if p["dismiss"] == true {
                None
            } else {
                let index = usize::try_from(number("choice")?)
                    .map_err(|_| ("invalid_argument", "bad choice".into()))?;
                let plan = daemon
                    .lock_store()
                    .decision_plan(&space, id)
                    .map_err(store_err)?;
                validate_target(daemon, &plan)?;
                Some(index)
            };
            daemon
                .lock_store()
                .decide(&space, id, revision()?, choice)
                .map_err(store_err)
        }
        "answer_questions" => daemon
            .lock_store()
            .answer_questions(&space, &p["targets"], param_str(p, "text")?)
            .map_err(store_err),
        "set_reminder" => daemon
            .lock_store()
            .remind(&space, request()?, revision()?, number("until")?)
            .map_err(store_err),
        "check_diff" => {
            let worker = param_str(p, "worker_id")?;
            let task = param_str(p, "task_id")?;
            let attempt = param_str(p, "expected_attempt_id")?;
            let fingerprint = param_str(p, "expected_fingerprint")?;
            let current = super::worker_diff_value(daemon, worker)?;
            if !current["review"].is_object()
                || current["attempt_id"] != attempt
                || current["fingerprint"] != fingerprint
            {
                return Err((
                    "conflict",
                    "差分または担当作業が変わりました。再読み込みしてください。".into(),
                ));
            }
            daemon
                .lock_store()
                .check_diff(&space, task, revision()?, attempt, fingerprint)
                .map_err(store_err)
        }
        "check_result" => daemon
            .lock_store()
            .check_result(
                &space,
                param_str(p, "task_id")?,
                revision()?,
                param_str(p, "outcome")?,
            )
            .map_err(store_err),
        "acknowledge_day" => daemon
            .lock_store()
            .acknowledge_day(&space, number("through_seq")?)
            .map_err(store_err),
        _ => Err(("invalid_argument", "unsupported workflow action".into())),
    }
}
