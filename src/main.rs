use serde_json::Value;
use std::env;
use std::error::Error;
use std::process;
use steerbox::agent_watch_store::WatchStore;
use steerbox::audit_store::{
    CheckpointMetadata, CheckpointStore, RunSummary, SideEffectLedger, SideEffectRecord,
    TraceRecord, TraceStore,
};
use steerbox::board_projection::BoardProjection;
use steerbox::domain::{
    EventEnvelope, GoalContract, HumanSteeringMode, LoopBudget, LoopStatus, PlanExecutionStage,
    PlanExecutionState, PlanRevision, RiskLevel,
};
use steerbox::event_log::EventLog;
use steerbox::execution_query::{
    diagnose_failed_markdown, provider_markdown_summary, verify_markdown_artifact, ExecutionQuery,
};
use steerbox::http_transport::{
    CredentialError, CredentialResolver, EnvironmentCredentialResolver, ResolvedCredential,
};
#[cfg(target_os = "linux")]
use steerbox::loop_controller::empty_sum::{
    build_recheck, close_repair_verification, inspect_recheck, preflight_recheck,
    preflight_recheck_test, publication_approval, publish_repair, recheck_build_approval,
    recheck_test_approval, test_recheck, RepairReview,
};
use steerbox::loop_controller::{LoopControllerError, ReadOnlyLoopController};
use steerbox::model_adapter::{LocalFixtureModelAdapter, ModelDecision};
use steerbox::model_call_store::ModelCallStore;
use steerbox::policy_gate::{PolicyDecision, PolicyGate, PolicyRequest};
use steerbox::provider_runner::check_repair_reservations;
use steerbox::runtime_config::RuntimeConfig;
use steerbox::runtime_status::RuntimeStatus;
use steerbox::state_store::StateStore;
use steerbox::stream_reporter::{public_id, ProgressSubject, StreamReporter};
use steerbox::tool_call_store::{ToolCallRecordStore, ToolCallStoreError};
use steerbox::tool_registry::{SideEffectClass, ToolProfile, ToolRegistry};
use steerbox::user_command_inbox::{
    CommandKind, CommandStatus, UserCommand, UserCommandEntry, UserCommandInbox,
    UserCommandInboxError,
};
use steerbox::workspace_edit::{edit_markdown, verify_written_markdown, WorkspaceEditError};

mod approval_cli;
mod model_coverage_cli;
mod model_usage_cli;
mod profile_cli;
mod provider_cli;
mod provider_credential_check_cli;
mod provider_markdown_cli;
mod provider_readonly_cli;
mod provider_stdin;
mod recovery_inspect_cli;
mod recovery_report_cli;
#[cfg(target_os = "linux")]
mod repair_request_cli;

fn main() {
    if let Err(error) = run(env::args().skip(1)) {
        if error.is::<recovery_inspect_cli::FindingsReported>() {
            process::exit(2);
        }
        if error.is::<provider_credential_check_cli::CredentialCheckFailed>() {
            process::exit(1);
        }
        eprintln!("steerbox: {error}");
        process::exit(1);
    }
}

fn source_versions(
    mut args: impl Iterator<Item = String>,
    invalid: &'static str,
) -> Result<std::collections::BTreeMap<String, String>, &'static str> {
    let mut versions = std::collections::BTreeMap::new();
    while let Some(flag) = args.next() {
        if flag != "--source" || versions.len() == 8 {
            return Err(invalid);
        }
        let path = args.next().ok_or(invalid)?;
        let digest = args.next().ok_or(invalid)?;
        if versions.insert(path, digest).is_some() {
            return Err(invalid);
        }
    }
    if versions.is_empty() {
        return Err(invalid);
    }
    Ok(versions)
}

#[derive(Debug, PartialEq, Eq)]
enum EmptySumMode {
    Published,
    Baseline,
    Reproduce,
}

impl EmptySumMode {
    fn from_flag(value: &str) -> Option<Self> {
        match value {
            "--baseline" => Some(Self::Baseline),
            "--reproduce" => Some(Self::Reproduce),
            _ => None,
        }
    }
}

fn empty_sum_args(
    args: impl Iterator<Item = String>,
    invalid: &'static str,
) -> Result<(EmptySumMode, std::vec::IntoIter<String>), &'static str> {
    let mut mode = EmptySumMode::Published;
    let mut values = Vec::new();
    for (index, value) in args.enumerate() {
        match EmptySumMode::from_flag(&value) {
            Some(flag) if index == 0 => mode = flag,
            Some(_) => return Err(invalid),
            None => values.push(value),
        }
    }
    Ok((mode, values.into_iter()))
}

#[cfg(target_os = "linux")]
fn empty_sum_pair_args(args: impl Iterator<Item = String>) -> Option<[String; 6]> {
    let values: Vec<_> = args.collect();
    if values.iter().any(|v| EmptySumMode::from_flag(v).is_some()) {
        return None;
    }
    values.try_into().ok()
}

#[cfg(target_os = "linux")]
fn empty_sum_review_args(values: &[String]) -> Option<RepairReview<'_>> {
    let [config, task, workspace, key, build, review, directory] = values else {
        return None;
    };
    if values
        .iter()
        .any(|v| v.is_empty() || v.trim() != v || v.starts_with('-'))
        || !std::path::Path::new(workspace).is_absolute()
        || !std::path::Path::new(directory).is_absolute()
    {
        return None;
    }
    Some(RepairReview {
        config: config.as_ref(),
        task,
        workspace: workspace.as_ref(),
        key,
        expected_build: build,
        expected_review: review,
        directory: directory.as_ref(),
    })
}

#[cfg(target_os = "linux")]
fn empty_sum_publication_args(values: &[String]) -> Option<(RepairReview<'_>, &str)> {
    let (publication, selectors) = values.split_last()?;
    let input = empty_sum_review_args(selectors)?;
    repair_request_cli::sha256_hex(publication)?;
    Some((input, publication))
}

#[cfg(target_os = "linux")]
fn empty_sum_recheck_build_args(values: &[String]) -> Option<(RepairReview<'_>, &str, &str, &str)> {
    let [selectors @ .., key, digest] = values else {
        return None;
    };
    let (input, publication) = empty_sum_publication_args(selectors)?;
    if !(1..=64).contains(&key.len())
        || key.starts_with('-')
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || key == input.key
        || key == input.task
    {
        return None;
    }
    repair_request_cli::sha256_hex(digest)?;
    Some((input, publication, key, digest))
}

#[cfg(target_os = "linux")]
const FIXED_TEST_UNAVAILABLE: &str =
    "fixed test unavailable; inspect approval and test records before retry";

#[cfg(target_os = "linux")]
fn report_empty_sum_test(result: Value) -> Result<(), Box<dyn Error>> {
    println!("{result}");
    if result["verdict"] == "failed" {
        return Err("fixed functional verification failed".into());
    }
    Ok(())
}

fn proposal_source_selector<I: Iterator<Item = String>>(
    args: &mut std::iter::Peekable<I>,
    invalid: &'static str,
) -> Result<Option<steerbox::recovery_input::proposal::ProposalSourceSelector>, &'static str> {
    if args.next_if(|arg| arg == "--proposal-source").is_none() {
        return Ok(None);
    }
    Ok(Some(
        steerbox::recovery_input::proposal::ProposalSourceSelector {
            loop_run_id: args.next().ok_or(invalid)?,
            task_run_id: args.next().ok_or(invalid)?,
            attempt_id: args.next().ok_or(invalid)?,
            directory: args.next().ok_or(invalid)?.into(),
            authorization: args.next().ok_or(invalid)?,
        },
    ))
}

const INIT_USAGE: &str = concat!(
    "  steerbox init <project_ref> [--template <config.json>]\n",
    "  steerbox setup <project_ref> [--template <config.json>] (alias for init)\n",
    "  steerbox runtime init <project_ref>",
);

fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let missing_project = || format!("missing project_ref\n{INIT_USAGE}");
    match (args.next().as_deref(), args.next().as_deref()) {
        (Some("--help" | "-h"), None) => print_usage(),
        (None, None) => return Err("missing command; see steerbox --help".into()),
        (Some("recovery"), Some("inspect")) => recovery_inspect_cli::run(args)?,
        (Some("recovery"), Some("report")) => recovery_report_cli::run(args)?,
        (Some("recovery"), Some("compare-proposal")) => {
            recovery_inspect_cli::compare_proposal(args)?
        }
        (Some("recovery"), Some("rebuild-state")) => {
            let path = args.next().ok_or("missing config path")?;
            if args.next().as_deref() != Some("--apply") || args.next().is_some() {
                return Err("expected recovery rebuild-state <config> --apply".into());
            }
            let status = steerbox::recovery_rebuild::rebuild_state(path)?;
            println!(
                "{}",
                serde_json::json!({"status":status,"execution_resumed":false})
            );
        }
        (Some("recovery"), Some("compare-markdown")) => {
            recovery_inspect_cli::compare_markdown(args)?
        }
        (Some("runtime"), Some("init")) => {
            let project_ref = args.next().ok_or_else(missing_project)?;
            if args.next().is_some() || project_ref.starts_with('-') {
                return Err("unexpected init argument".into());
            }
            init_project(project_ref, None)?
        }
        (Some("init" | "setup"), project) => {
            let project_ref = project.ok_or_else(missing_project)?;
            let template = match args.next().as_deref() {
                None => None,
                Some("--template") => Some(args.next().ok_or("missing template path")?),
                _ => return Err("unexpected init argument".into()),
            };
            if args.next().is_some() || project_ref.starts_with('-') {
                return Err("unexpected init argument".into());
            }
            init_project(project_ref.to_owned(), template)?;
        }
        (Some("config"), Some("profiles")) => profile_cli::profiles(args)?,
        (Some("config"), Some("token-limit")) => profile_cli::token_limit(args)?,
        (Some("config"), Some("check-credential")) => {
            provider_credential_check_cli::run(args)?;
        }
        (Some("config"), Some("import-profile")) => {
            let invalid = "expected config import-profile <config.json> --template <template.json> --model <id>";
            let path = args.next().ok_or(invalid)?;
            if args.next().as_deref() != Some("--template") {
                return Err(invalid.into());
            }
            let template = args.next().ok_or(invalid)?;
            if args.next().as_deref() != Some("--model") {
                return Err(invalid.into());
            }
            let id = args.next().ok_or(invalid)?;
            if args.next().is_some() || id.starts_with("--") || !profile_cli::safe_id(&id, true) {
                return Err(invalid.into());
            }
            let changed = RuntimeConfig::import_profile(path.as_ref(), template.as_ref(), &id)?;
            println!("profile={}", if changed { "imported" } else { "unchanged" });
        }
        (Some("config"), Some("validate")) => {
            let path = args.next().ok_or("missing config path")?;
            let config = RuntimeConfig::load(path)?;
            println!(
                "valid project={} data_root={} model_profiles={}",
                config.project_ref,
                config.data_root.display(),
                config.model_profiles.len()
            );
        }
        (Some("tool"), Some("recipe")) => {
            let id = args.next().ok_or("missing recipe id")?;
            if args.next().is_some() {
                return Err("unexpected tool recipe argument".into());
            }
            let registry = ToolRegistry::baseline()?;
            let recipe = registry.recipe(&id).ok_or("unknown tool recipe")?;
            let mut guidance = serde_json::to_value(recipe)?;
            guidance["execution_authorized"] = false.into();
            println!("{}", serde_json::to_string_pretty(&guidance)?);
        }
        (Some("tool"), Some("list")) => {
            let registry = ToolRegistry::baseline()?;
            println!("工具能力\n{}", registry.render_capability_table());
            println!(
                "\n运行说明\n- ✅ 启用表示允许路由选择，不代表自动批准。\n- 按需能力不会因展示而启动；详细调用记录进入 EventLog。"
            );
        }
        (Some("approval"), Some(mode @ ("preflight" | "review"))) => {
            println!("{}", approval_cli::run(args, mode == "preflight")?);
        }
        (Some("approval"), Some("status")) => println!("{}", approval_cli::status(args)?),
        (Some("approval"), Some("expire-due")) => {
            let path = args.next().ok_or("missing config")?;
            if args.next().is_some() {
                return Err("unexpected approval expire-due argument".into());
            }
            let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
            let count = steerbox::approval_contract::ApprovalStore::open(config.approvals_path())
                .expire_due(&config.project_ref)
                .map_err(|_| "approval expiry failed; check ledger before retrying")?;
            println!("expired={count}");
        }
        (Some("approval"), Some("model")) => {
            let config = RuntimeConfig::load(args.next().ok_or("missing config path")?)?;
            let option = args.next();
            let value = args.next();
            if args.next().is_some() {
                return Err("unexpected approval model argument".into());
            }
            let profile = match (option.as_deref(), value.as_deref()) {
                (None, None) => steerbox::approval_model::current(&config)?,
                (Some("--set"), Some(id)) => steerbox::approval_model::select(&config, Some(id))?,
                (Some("--clear"), None) => steerbox::approval_model::select(&config, None)?,
                _ => return Err("expected --set <model_id> or --clear".into()),
            };
            println!(
                "approval_model={}",
                profile.map_or("unset", |p| p.model_id.as_str())
            );
        }
        (Some("tool"), Some("search")) => {
            let query = args.collect::<Vec<_>>().join(" ");
            let registry = ToolRegistry::baseline()?;
            let matches = registry.search(&query);
            if matches.is_empty() {
                println!("no matching tools");
            } else {
                for profile in matches {
                    println!(
                        "{} — {} — {} — side_effect_class={} risk_level={:?}",
                        profile.tool_id,
                        profile.name,
                        profile.description,
                        profile.side_effect_class.audit_label(),
                        profile.risk_level
                    );
                }
            }
            println!("\n发现结果不授予调用权限；实际调用仍须经过 PolicyGate。");
        }
        (Some("status"), path) => {
            let expected = "expected steerbox status <config.json> [--loop <loop_run_id>]";
            let path = path.ok_or(expected)?;
            if path.starts_with('-') {
                return Err(expected.into());
            }
            let rest: Vec<_> = args.collect();
            let loop_filter = match rest.as_slice() {
                [] => None,
                [flag, loop_run_id]
                    if flag == "--loop"
                        && !loop_run_id.is_empty()
                        && !loop_run_id.starts_with('-') =>
                {
                    Some(loop_run_id.clone())
                }
                _ => return Err(expected.into()),
            };
            let config = RuntimeConfig::load(path)?;
            let status = RuntimeStatus::capture(&config, loop_filter.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
        (Some("event"), Some("list")) => {
            let path = args.next().ok_or("missing config path")?;
            let offset = args
                .next()
                .map(|value| {
                    value
                        .parse::<usize>()
                        .map_err(|error| format!("invalid offset: {error}"))
                })
                .transpose()?;
            let limit = args
                .next()
                .map(|value| {
                    value
                        .parse::<usize>()
                        .map_err(|error| format!("invalid limit: {error}"))
                })
                .transpose()?;
            if offset.is_some() != limit.is_some() {
                return Err("event list requires both offset and limit".into());
            }
            let config = RuntimeConfig::load(path)?;
            let log = EventLog::open(config.events_path())?;
            let (events, header) = match (offset, limit) {
                (Some(offset), Some(limit)) => (
                    log.read_page(offset, limit)?,
                    format!("offset={offset} limit={limit} "),
                ),
                (None, None) => (log.read_all()?, String::new()),
                _ => unreachable!("offset and limit are checked together"),
            };
            println!("{header}events={}", events.len());
            for event in events {
                println!(
                    "sequence={} type={} aggregate={}:{}",
                    event.sequence_no.unwrap_or_default(),
                    event.event_type,
                    event.aggregate_type,
                    event.aggregate_id
                );
            }
        }
        (Some("event"), Some("append")) => {
            let config_path = args.next().ok_or("missing config path")?;
            let event_type = args.next().ok_or("missing event_type")?;
            let aggregate_type = args.next().ok_or("missing aggregate_type")?;
            let aggregate_id = args.next().ok_or("missing aggregate_id")?;
            let event_id = args.next().ok_or("missing event_id")?;
            let correlation_id = args.next().ok_or("missing correlation_id")?;
            let payload_text = args.next().unwrap_or_else(|| "{}".into());
            let payload = serde_json::from_str::<Value>(&payload_text)
                .map_err(|error| format!("invalid payload JSON: {error}"))?;
            let config = RuntimeConfig::load(config_path)?;
            let mut log = EventLog::open(config.events_path())?;
            let _writer = log.try_run_writer()?;
            let event = EventEnvelope::new(
                aggregate_type,
                event_id,
                event_type,
                aggregate_id,
                correlation_id,
                payload,
            )?;
            let sequence = log.append(event)?;
            println!("appended sequence={sequence}");
        }
        (Some("execution"), Some("list")) => {
            let path = args.next().ok_or("missing config path")?;
            let config = RuntimeConfig::load(path)?;
            let log = EventLog::open(config.events_path())?;
            let query = ExecutionQuery::from_event_log(&log)?;
            println!("{}", serde_json::to_string_pretty(&query.list())?);
        }
        (Some("execution"), Some("show")) => {
            let path = args.next().ok_or("missing config path")?;
            let loop_run_id = args.next().ok_or("missing loop_run_id")?;
            let config = RuntimeConfig::load(path)?;
            let log = EventLog::open(config.events_path())?;
            let query = ExecutionQuery::from_event_log(&log)?;
            let snapshot = query
                .surface_snapshot(&loop_run_id)
                .ok_or_else(|| format!("execution not found: {loop_run_id}"))?;
            println!("{}", serde_json::to_string_pretty(&snapshot)?);
        }
        (Some("execution"), Some("reflection")) => {
            let args: Vec<_> = args.collect();
            let [path, goal_id, loop_id, task_id] = args.as_slice() else {
                return Err("invalid execution reflection arguments".into());
            };
            let summary = steerbox::reflection_summary::query_failure_reflection_summary(
                std::path::Path::new(path),
                goal_id,
                loop_id,
                task_id,
            )?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        (Some("execution"), Some("recipe-candidate")) => {
            const INVALID: &str = "invalid recipe candidate arguments";
            let config_path = args.next().ok_or(INVALID)?;
            let goal_id = args.next().ok_or(INVALID)?;
            let task_id = args.next().ok_or(INVALID)?;
            let loop_run_id = args.next().ok_or(INVALID)?;
            let task_run_id = args.next().ok_or(INVALID)?;
            let source_event_id = args.next().ok_or(INVALID)?;
            if args.next().is_some() {
                return Err(INVALID.into());
            }
            let config = RuntimeConfig::load_bounded(config_path)
                .map_err(|_| "invalid recipe candidate configuration")?;
            let candidate = steerbox::recipe_candidate::project_recipe_candidate(
                &config.events_path(),
                steerbox::recipe_candidate::RecipeCandidateScope {
                    project_id: &config.project_ref,
                    goal_id: &goal_id,
                    task_id: &task_id,
                    task_run_id: &task_run_id,
                    loop_run_id: &loop_run_id,
                },
                &source_event_id,
            )?;
            println!("{}", serde_json::to_string_pretty(&candidate)?);
        }
        (Some("execution"), Some("summary")) => {
            let path = args.next().ok_or("missing config path")?;
            let loop_run_id = args.next().ok_or("missing loop_run_id")?;
            let task_run_id = args.next().ok_or("missing task_run_id")?;
            if args.next().is_some() {
                return Err("unexpected execution summary argument".into());
            }
            let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
            let summary = provider_markdown_summary(&config, &loop_run_id, &task_run_id)?
                .ok_or("Markdown execution not found")?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        (Some("execution"), Some(mode @ ("verify-markdown" | "diagnose-markdown"))) => {
            let args: Vec<_> = args.take(6).collect();
            let [path, loop_id, task_id, workspace, relative] = args.as_slice() else {
                return Err("invalid Markdown artifact query arguments".into());
            };
            let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
            let query = if mode == "diagnose-markdown" {
                diagnose_failed_markdown
            } else {
                verify_markdown_artifact
            };
            let report = query(
                &config,
                loop_id,
                task_id,
                std::path::Path::new(workspace),
                relative,
            )
            .map_err(|_| "Markdown artifact verification unavailable")?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.verified
                && (mode == "verify-markdown" || report.missing_local_links.is_none())
            {
                return Err(Box::new(recovery_inspect_cli::FindingsReported));
            }
        }
        (Some("agent"), Some("inbox")) => {
            let path = args.next().ok_or("missing config path")?;
            if args.next().is_some() {
                return Err("invalid agent inbox arguments".into());
            }
            let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
            let store = WatchStore::new(config.events_path().with_file_name("agent-watch.json"));
            let now_ms = u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis(),
            )?;
            let items = store
                .inbox(now_ms)
                .map_err(|_| "agent inbox snapshot unavailable")?;
            println!("{}", serde_json::json!({"items":items}));
        }
        (Some("agent"), Some("result")) => {
            let path = args.next().ok_or("missing config path")?;
            let task = args.next().ok_or("missing task id")?;
            let attempt = args.next().ok_or("missing attempt id")?;
            if args.next().is_some() {
                return Err("invalid result arguments".into());
            }
            let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
            let store = WatchStore::new(config.events_path().with_file_name("agent-watch.json"));
            let result = store
                .result_id(&task, &attempt)
                .map_err(|_| "result unavailable")?;
            println!(
                "{}",
                serde_json::json!({"task_id":task,"attempt_id":attempt,"result_id":result})
            );
        }
        (Some("agent"), Some(mode @ ("status" | "watch" | "notices"))) => {
            let path = args.next().ok_or("missing config path")?;
            let timeout_ms: u64 = args.next().ok_or("missing heartbeat timeout")?.parse()?;
            let interval = if mode != "status" {
                let ms: u64 = args.next().ok_or("missing report interval")?.parse()?;
                if !(100..=86_400_000).contains(&ms) {
                    return Err("report interval must be 100..86400000 ms".into());
                }
                Some(std::time::Duration::from_millis(ms))
            } else {
                None
            };
            if timeout_ms == 0 || args.next().is_some() {
                return Err("invalid agent status arguments".into());
            }
            let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
            let watch_path = config.events_path().with_file_name("agent-watch.json");
            let store = WatchStore::new(watch_path);
            use std::io::Write;
            let mut output = std::io::stdout().lock();
            loop {
                let now_ms = u64::try_from(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_millis(),
                )?;
                let reports = store.reports(now_ms, timeout_ms);
                let Some(interval) = interval else {
                    let reports = reports.map_err(|_| "agent watch snapshot could not be read")?;
                    writeln!(output, "{}", serde_json::to_string_pretty(&reports)?)?;
                    break;
                };
                let frame = match reports {
                    Ok(tasks) if mode == "notices" => {
                        use steerbox::agent_watch::{DeliveryPhase, WatchStatus};
                        let notices: Vec<_> = tasks
                            .into_iter()
                            .filter_map(|task| {
                                let d = task.delegation?;
                                if task.status == WatchStatus::Completed
                                    || (task.status == WatchStatus::Cancelled
                                        && !task.side_effect_unknown)
                                    || (task.status == WatchStatus::Running && !task.lost)
                                    || (task.status == WatchStatus::AwaitingReview
                                        && d.phase == DeliveryPhase::Received)
                                {
                                    return None;
                                }
                                Some(serde_json::json!({
                                    "task_id":task.task_id, "agent_id":task.agent_id,
                                    "attempt_id":d.attempt_id, "phase":d.phase,
                                    "status":task.status, "lost":task.lost,
                                    "side_effect_unknown":task.side_effect_unknown
                                }))
                            })
                            .collect();
                        serde_json::json!({"observed_at_ms":now_ms,"notices":notices})
                    }
                    Ok(tasks) => serde_json::json!({"observed_at_ms":now_ms,"tasks":tasks}),
                    Err(_) => {
                        serde_json::json!({"observed_at_ms":now_ms,"error":"snapshot_unavailable"})
                    }
                };
                writeln!(output, "{frame}")?;
                output.flush()?;
                std::thread::sleep(interval);
            }
        }
        (Some("execution"), Some("page")) => {
            let path = args.next().ok_or("missing config path")?;
            let loop_run_id = args.next().ok_or("missing loop_run_id")?;
            let offset = args
                .next()
                .ok_or("missing offset")?
                .parse::<usize>()
                .map_err(|error| format!("invalid offset: {error}"))?;
            let limit = args
                .next()
                .ok_or("missing limit")?
                .parse::<usize>()
                .map_err(|error| format!("invalid limit: {error}"))?;
            // Pagination addresses this detached observation, not a live cursor or stream.
            let config = RuntimeConfig::load(path)?;
            let log = EventLog::open(config.events_path())?;
            let query = ExecutionQuery::from_event_log(&log)?;
            let page = query
                .events_page(&loop_run_id, offset, limit)
                .ok_or_else(|| format!("execution not found: {loop_run_id}"))?;
            println!("{}", serde_json::to_string_pretty(&page)?);
        }
        (Some("model-call"), Some("usage")) => model_usage_cli::run(args)?,
        (Some("model-call"), Some("failures")) => model_usage_cli::failures(args)?,
        (Some("model-call"), Some("reliability")) => model_usage_cli::reliability(args)?,
        (Some("model-call"), Some("timeout")) => model_usage_cli::timeout(args)?,
        (Some("model-call"), Some("coverage")) => model_coverage_cli::run(args)?,
        (Some("model-call"), Some("page")) => {
            let path = args.next().ok_or("missing config path")?;
            let offset = args
                .next()
                .ok_or("missing offset")?
                .parse::<usize>()
                .map_err(|error| format!("invalid offset: {error}"))?;
            let limit = args
                .next()
                .ok_or("missing limit")?
                .parse::<usize>()
                .map_err(|error| format!("invalid limit: {error}"))?;
            let config = RuntimeConfig::load(path)?;
            let store = ModelCallStore::open(config.model_calls_path())?;
            let model_calls = store.read_page(offset, limit)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "offset": offset,
                    "limit": limit,
                    "count": model_calls.len(),
                    "model_calls": model_calls,
                }))?
            );
        }
        (Some("tool-call"), Some("page")) => {
            let path = args.next().ok_or("missing config path")?;
            let offset = args
                .next()
                .ok_or("missing offset")?
                .parse::<usize>()
                .map_err(|error| format!("invalid offset: {error}"))?;
            let limit = args
                .next()
                .ok_or("missing limit")?
                .parse::<usize>()
                .map_err(|error| format!("invalid limit: {error}"))?;
            let config = RuntimeConfig::load(path)?;
            let store = ToolCallRecordStore::open(config.tool_calls_path())?;
            let tool_calls = store
                .read_page(offset, limit)
                .map_err(|error| match error {
                    ToolCallStoreError::InvalidJson { line, .. } => {
                        format!("tool call record line {line} is invalid JSON")
                    }
                    other => other.to_string(),
                })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "offset": offset,
                    "limit": limit,
                    "count": tool_calls.len(),
                    "tool_calls": tool_calls,
                }))?
            );
        }
        #[cfg(unix)]
        (Some("command"), Some("listen")) => {
            use std::io::Write as _;
            use std::time::Duration;
            use steerbox::user_command_inbox::{
                CommandPollResult, CommandPoller, UnixCommandReader,
            };

            let path = args.next().ok_or("missing config path")?;
            if args.next().is_some() {
                return Err("unexpected command listen argument".into());
            }
            let config = RuntimeConfig::load(path)?;
            let inbox = UserCommandInbox::open(config.commands_path());
            let mut poller = CommandPoller::new(UnixCommandReader::stdin()?);
            loop {
                match poller.poll()? {
                    CommandPollResult::Command(command) => {
                        let entry = inbox.submit(command)?;
                        let line = serde_json::to_string(&command_metadata(&entry))?;
                        let mut output = std::io::stdout().lock();
                        writeln!(output, "{line}")?;
                        output.flush()?;
                    }
                    CommandPollResult::NoInput => std::thread::sleep(Duration::from_millis(10)),
                    CommandPollResult::Eof => break,
                }
            }
        }
        (Some("command"), Some("submit")) => {
            let path = args.next().ok_or("missing config path")?;
            let command_json = args.next().ok_or("missing command JSON")?;
            let config = RuntimeConfig::load(path)?;
            let command = serde_json::from_str::<UserCommand>(&command_json)
                .map_err(|error| format!("invalid command JSON: {error}"))?;
            let inbox = UserCommandInbox::open(config.commands_path());
            let entry = inbox.submit(command)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&command_metadata(&entry))?
            );
        }
        (Some("command"), Some(action @ ("cancel" | "takeover" | "reject-action"))) => {
            let path = args.next().ok_or("missing config path")?;
            let loop_run_id = args.next().ok_or("missing loop_run_id")?;
            let (kind, payload) = match action {
                "reject-action" => {
                    let id = args.next().ok_or("missing approval_request_id")?;
                    if id.trim().is_empty()
                        || !steerbox::redaction::redact_text(&id).is_ok_and(|s| s == id)
                    {
                        return Err("invalid approval request reference".into());
                    }
                    (
                        CommandKind::RejectAction,
                        serde_json::json!({"approval_request_id": id}),
                    )
                }
                "takeover" => (CommandKind::Takeover, serde_json::json!({})),
                _ => (CommandKind::Cancel, serde_json::json!({})),
            };
            let command_id = args.next().ok_or("missing command_id")?;
            let actor_ref = args.next().ok_or("missing actor_ref")?;
            if args.next().is_some() {
                return Err(format!("unexpected command {action} argument").into());
            }
            let config = RuntimeConfig::load(path)?;
            let log = EventLog::open(config.events_path())?;
            let query = ExecutionQuery::from_event_log(&log)?;
            let run = query
                .record(&loop_run_id)
                .ok_or_else(|| format!("execution not found: {loop_run_id}"))?;
            let project_id = run.project_id.ok_or("execution has no project identity")?;
            let command = UserCommand::new(
                &command_id,
                actor_ref,
                project_id,
                run.goal_id,
                run.task_run_id,
                loop_run_id,
                kind,
                &command_id,
                payload,
            )?;
            let inbox = UserCommandInbox::open(config.commands_path());
            if !matches!(run.status, LoopStatus::Running | LoopStatus::Paused) {
                match inbox.latest(&command_id) {
                    Err(UserCommandInboxError::CommandNotFound { .. }) => {
                        return Err("execution is already terminal".into());
                    }
                    result => {
                        result?;
                    }
                }
            }
            let entry = inbox.submit(command)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&command_metadata(&entry))?
            );
        }
        (Some("command"), Some("show")) => {
            let path = args.next().ok_or("missing config path")?;
            let command_id = args.next().ok_or("missing command_id")?;
            let config = RuntimeConfig::load(path)?;
            let inbox = UserCommandInbox::open(config.commands_path());
            let entry = inbox.latest(&command_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&command_metadata(&entry))?
            );
        }
        (Some("board"), Some("list")) => {
            let config_path = args.next().ok_or("missing config path")?;
            let config = RuntimeConfig::load(config_path)?;
            let events = EventLog::open(config.events_path())?.read_all()?;
            let projection = BoardProjection::rebuild(&events)?;
            println!("{}", serde_json::to_string_pretty(&projection)?);
        }
        (Some("loop"), Some("readonly")) => {
            let config_path = args.next().ok_or("missing config path")?;
            let project_id = args.next().ok_or("missing project_id")?;
            let goal_id = args.next().ok_or("missing goal_id")?;
            let loop_run_id = args.next().ok_or("missing loop_run_id")?;
            let task_run_id = args.next().ok_or("missing task_run_id")?;
            let step_id = args.next().ok_or("missing step_id")?;
            let objective = args.next().ok_or("missing objective")?;
            let observation = args.next().ok_or("missing observation")?;
            let config = RuntimeConfig::load(config_path)?;
            check_repair_reservations(&config.events_path(), &loop_run_id, &task_run_id)?;
            let mut log = EventLog::open(config.events_path())?;
            let _ = log.try_run_writer()?;
            check_repair_reservations(log.path(), &loop_run_id, &task_run_id)?;
            let event_project_id = project_id.clone();
            let goal = GoalContract::new(
                goal_id,
                project_id,
                objective,
                vec![".".into()],
                Vec::new(),
                vec!["manual_review".into()],
            );
            let result = ReadOnlyLoopController::run_recorded_observation(
                log,
                goal,
                loop_run_id,
                task_run_id,
                step_id,
                observation,
                StreamReporter::stdout(),
            );
            // An identity rejection precedes any append. Do not turn it into
            // an implicit repair of a potentially inconsistent state file.
            if let Err(
                error @ (LoopControllerError::RunIdentityConflict
                | LoopControllerError::InvalidObservationIdentity),
            ) = result
            {
                return Err(error.into());
            }
            let ((step, run, task), _) =
                finish_local_loop_with_projection(&config, result.map_err(Into::into))?;
            let traces = TraceStore::open(config.traces_path());
            traces.append(&TraceRecord {
                trace_id: format!("{}:step:{}", run.loop_run_id, step.step_id),
                goal_id: Some(run.goal_id.clone()),
                loop_run_id: Some(run.loop_run_id.clone()),
                step_id: Some(step.step_id.clone()),
                kind: "step_summary".into(),
                summary: step.summary.clone().unwrap_or_default(),
                occurred_at: step
                    .finished_at
                    .clone()
                    .unwrap_or_else(|| run.started_at.clone()),
            })?;
            traces.append(&TraceRecord {
                trace_id: format!("{}:completed", run.loop_run_id),
                goal_id: Some(run.goal_id.clone()),
                loop_run_id: Some(run.loop_run_id.clone()),
                step_id: None,
                kind: "loop_summary".into(),
                summary: "readonly loop completed".into(),
                occurred_at: run
                    .finished_at
                    .clone()
                    .unwrap_or_else(|| run.started_at.clone()),
            })?;
            let mut checkpoint_log = EventLog::open(config.events_path())?;
            let checkpoint_id = checkpoint_log.invocation_id(
                &run.loop_run_id,
                &format!("{}:checkpoint:completed", run.loop_run_id),
            )?;
            CheckpointStore::open(config.checkpoints_path()).append(&CheckpointMetadata {
                checkpoint_id: checkpoint_id.clone(),
                goal_id: run.goal_id.clone(),
                loop_run_id: run.loop_run_id.clone(),
                step_id: Some(step.step_id.clone()),
                files: Vec::new(),
                diff_boundary: "no_workspace_write_readonly_loop".into(),
                recoverability: "event_and_state_replayable".into(),
                side_effect_refs: Vec::new(),
                created_at: run
                    .finished_at
                    .clone()
                    .unwrap_or_else(|| run.started_at.clone()),
            })?;
            let mut checkpoint_event = EventEnvelope::new(
                "checkpoint",
                checkpoint_id,
                "checkpoint_created",
                &run.loop_run_id,
                &run.loop_run_id,
                serde_json::json!({
                    "step_id": step.step_id,
                    "diff_boundary": "no_workspace_write_readonly_loop",
                    "recoverability": "event_and_state_replayable"
                }),
            )?;
            checkpoint_event.project_id = Some(event_project_id);
            checkpoint_event.goal_id = Some(run.goal_id.clone());
            checkpoint_event.loop_run_id = Some(run.loop_run_id.clone());
            checkpoint_event.task_id = Some(task.task_id);
            checkpoint_event.task_run_id = Some(task.task_run_id);
            checkpoint_event.attempt_id = task.current_attempt_id;
            checkpoint_log.append(checkpoint_event)?;
            println!(
                "loop={} status={:?} step={} step_status={:?}",
                public_id(ProgressSubject::Loop, &run.loop_run_id),
                run.status,
                public_id(ProgressSubject::Step, &step.step_id),
                step.status
            );
        }
        (Some("loop"), Some("fixture")) => {
            let config_path = args.next().ok_or("missing config path")?;
            let project_id = args.next().ok_or("missing project_id")?;
            let goal_id = args.next().ok_or("missing goal_id")?;
            let loop_run_id = args.next().ok_or("missing loop_run_id")?;
            let task_run_id = args.next().ok_or("missing task_run_id")?;
            let model_id = args.next().ok_or("missing model_id")?;
            let decision = parse_model_decision(args.next().as_deref().unwrap_or("complete_loop"))?;
            let observation = args.next().ok_or("missing observation")?;
            let summary = args
                .next()
                .unwrap_or_else(|| "local fixture response".into());
            let config = RuntimeConfig::load(config_path)?;
            check_repair_reservations(&config.events_path(), &loop_run_id, &task_run_id)?;
            let mut log = EventLog::open(config.events_path())?;
            let _ = log.try_run_writer()?;
            check_repair_reservations(log.path(), &loop_run_id, &task_run_id)?;
            let trace_goal_id = goal_id.clone();
            let trace_loop_run_id = loop_run_id.clone();
            let goal = GoalContract::new(
                goal_id,
                project_id.clone(),
                "fixture model observation",
                vec![".".into()],
                Vec::new(),
                vec!["manual_review".into()],
            );
            let budget = LoopBudget::new(1, 0, 1, 1, 0, 1, 1, 1);
            let result = (|| -> Result<_, Box<dyn Error>> {
                let mut controller = ReadOnlyLoopController::start_with_progress_sink(
                    log,
                    goal,
                    loop_run_id,
                    task_run_id,
                    budget,
                    StreamReporter::stdout(),
                )?;
                let adapter = LocalFixtureModelAdapter::new(decision, summary);
                let actual =
                    controller.run_model_step(&adapter, model_id, "step-1", observation)?;
                Ok((actual, controller_status(&controller)))
            })();
            let ((actual, status), _) = finish_local_loop_with_projection(&config, result)?;
            TraceStore::open(config.traces_path()).append(&TraceRecord {
                trace_id: format!("{}:model:step-1", trace_loop_run_id),
                goal_id: Some(trace_goal_id.clone()),
                loop_run_id: Some(trace_loop_run_id.clone()),
                step_id: Some("step-1".into()),
                kind: "model_decision".into(),
                summary: format!("fixture decision: {actual:?}"),
                occurred_at: chrono::Utc::now().to_rfc3339(),
            })?;
            let checkpoint_id = format!("{}:checkpoint:fixture", trace_loop_run_id);
            CheckpointStore::open(config.checkpoints_path()).append(&CheckpointMetadata {
                checkpoint_id: checkpoint_id.clone(),
                goal_id: trace_goal_id.clone(),
                loop_run_id: trace_loop_run_id.clone(),
                step_id: Some("step-1".into()),
                files: Vec::new(),
                diff_boundary: "no_workspace_write_fixture_loop".into(),
                recoverability: "event_and_state_replayable".into(),
                side_effect_refs: Vec::new(),
                created_at: chrono::Utc::now().to_rfc3339(),
            })?;
            let mut checkpoint_log = EventLog::open(config.events_path())?;
            let mut checkpoint_event = EventEnvelope::new(
                "checkpoint",
                checkpoint_id,
                "checkpoint_created",
                &trace_loop_run_id,
                &trace_loop_run_id,
                serde_json::json!({
                    "step_id": "step-1",
                    "diff_boundary": "no_workspace_write_fixture_loop",
                    "recoverability": "event_and_state_replayable"
                }),
            )?;
            checkpoint_event.project_id = Some(project_id);
            checkpoint_event.goal_id = Some(trace_goal_id);
            checkpoint_event.loop_run_id = Some(trace_loop_run_id);
            checkpoint_log.append(checkpoint_event)?;
            println!("decision={actual:?} loop_status={status:?}");
        }
        (Some("loop"), Some("preflight-markdown")) => {
            println!("{}", provider_markdown_cli::preflight(args)?);
        }
        (Some("loop"), Some("provider-markdown")) => {
            println!("{}", provider_markdown_cli::run(args)?);
        }
        (Some("loop"), Some("preflight-readonly")) => {
            println!("{}", provider_readonly_cli::preflight(args)?);
        }
        (Some("loop"), Some("provider-readonly")) => {
            println!("{}", provider_readonly_cli::run(args)?);
        }
        (Some("loop"), Some("preflight-source-proposal")) => {
            println!("{}", provider_readonly_cli::proposal::preflight(args)?);
        }
        (Some("loop"), Some("provider-source-proposal")) => {
            println!("{}", provider_readonly_cli::proposal::run(args)?);
        }
        (Some("loop"), Some("preflight-source-feedback")) => {
            println!("{}", provider_readonly_cli::feedback::preflight(args)?);
        }
        (Some("loop"), Some("provider-source-feedback")) => {
            println!("{}", provider_readonly_cli::feedback::run(args)?);
        }
        (Some("loop"), Some("provider")) => {
            println!("{}", provider_cli::run(args)?);
        }
        (Some("loop"), Some("preflight-provider")) => {
            println!("{}", provider_cli::preflight(args)?);
        }
        #[cfg(target_os = "linux")]
        (
            Some("dev"),
            Some(command @ ("begin-empty-sum-reproduction" | "record-empty-sum-failure")),
        ) => {
            use steerbox::loop_controller::empty_sum;
            const INVALID: &str = "invalid fixed reproduction arguments";
            let values: Vec<_> = args.collect();
            if values.iter().any(|v| v.is_empty() || v.starts_with("--")) {
                return Err(INVALID.into());
            }
            let result = match (command, values.as_slice()) {
                ("begin-empty-sum-reproduction", [config, key, workspace, digest]) => {
                    empty_sum::begin_reproduction(config.as_ref(), key, workspace.as_ref(), digest)
                }
                ("record-empty-sum-failure", [config, key, workspace, verification, digest]) => {
                    empty_sum::record_failure(
                        config.as_ref(),
                        key,
                        workspace.as_ref(),
                        verification,
                        digest,
                    )
                }
                _ => return Err(INVALID.into()),
            }
            .ok_or(
                "fixed reproduction outcome unconfirmed; inspect event and verification records",
            )?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some(command @ ("quote-empty-sum-repair" | "reserve-empty-sum-repair"))) => {
            const INVALID: &str = "invalid fixed repair arguments";
            let values: Vec<_> = args.collect();
            if values.iter().any(|v| v.is_empty() || v.starts_with("--")) {
                return Err(INVALID.into());
            }
            let [config, task, workspace, verification, build, quote, tail @ ..] =
                values.as_slice()
            else {
                return Err(INVALID.into());
            };
            let (review, unavailable) = match (command, tail) {
                ("quote-empty-sum-repair", []) => (None, "fixed repair quote unavailable"),
                ("reserve-empty-sum-repair", [digest]) => (
                    Some(digest.as_str()),
                    "fixed repair reservation unconfirmed, inspect event history",
                ),
                _ => return Err(INVALID.into()),
            };
            let result = steerbox::loop_controller::empty_sum::plan_repair(
                config.as_ref(),
                task,
                workspace.as_ref(),
                verification,
                build,
                quote.as_ref(),
                review,
            )
            .ok_or(unavailable)?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("preflight-empty-sum-repair")) => {
            const INVALID: &str = "fixed repair preflight unavailable";
            let [config, task, workspace, verification, build, claim] =
                empty_sum_pair_args(args).ok_or(INVALID)?;
            let result = steerbox::loop_controller::empty_sum::preflight_repair(
                config.as_ref(),
                &task,
                workspace.as_ref(),
                &verification,
                &build,
                &claim,
            )
            .ok_or(INVALID)?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (
            Some("dev"),
            Some(command @ ("request-empty-sum-disclosure" | "decide-empty-sum-disclosure")),
        ) => {
            use steerbox::approval_contract::{ApprovalDecision, ApprovalScope};
            const INVALID: &str = "invalid fixed disclosure arguments";
            let values: Vec<_> = args.collect();
            if values.iter().any(|v| v.is_empty() || v.starts_with("--")) {
                return Err(INVALID.into());
            }
            let [config, task, workspace, verification, build, review, tail @ ..] =
                values.as_slice()
            else {
                return Err(INVALID.into());
            };
            let decision = match (command, tail) {
                ("request-empty-sum-disclosure", []) => None,
                ("decide-empty-sum-disclosure", [action]) => Some(match action.as_str() {
                    "approve-once" => ApprovalDecision::Approve(ApprovalScope::Once),
                    "reject" => ApprovalDecision::Reject,
                    _ => return Err(INVALID.into()),
                }),
                _ => return Err(INVALID.into()),
            };
            let result = steerbox::loop_controller::empty_sum::disclosure_approval(
                config.as_ref(),
                task,
                workspace.as_ref(),
                verification,
                build,
                review,
                decision,
            )
            .ok_or("fixed disclosure approval unconfirmed, inspect approval history")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("request-empty-sum-repair")) => {
            let values: Vec<_> = args.collect();
            let report = repair_request_cli::request(&values)?;
            println!("{report}");
            if !repair_request_cli::delivered(&report) {
                return Err(
                    "no private proposal delivered, inspect settlement and do not retry".into(),
                );
            }
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("inspect-empty-sum-repair")) => {
            let values: Vec<_> = args.collect();
            let input = empty_sum_review_args(&values)
                .ok_or("invalid fixed repair inspection arguments")?;
            let result = steerbox::loop_controller::empty_sum::inspect_repair_proposal(
                input.config,
                input.task,
                input.workspace,
                input.key,
                input.expected_build,
                input.expected_review,
                input.directory,
            )
            .ok_or("fixed repair proposal evidence unavailable")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (
            Some("dev"),
            Some(command @ ("request-empty-sum-publication" | "decide-empty-sum-publication")),
        ) => {
            use steerbox::approval_contract::{ApprovalDecision, ApprovalScope};
            const INVALID: &str = "invalid fixed publication arguments";
            let values: Vec<_> = args.collect();
            let (selectors, tail) = values.split_at_checked(7).ok_or(INVALID)?;
            let input = empty_sum_review_args(selectors).ok_or(INVALID)?;
            let (publication, decision) = match (command, tail) {
                ("request-empty-sum-publication", [digest]) => (digest, None),
                ("decide-empty-sum-publication", [digest, action]) => {
                    let decision = match action.as_str() {
                        "approve-once" => ApprovalDecision::Approve(ApprovalScope::Once),
                        "reject" => ApprovalDecision::Reject,
                        _ => return Err(INVALID.into()),
                    };
                    (digest, Some(decision))
                }
                _ => return Err(INVALID.into()),
            };
            repair_request_cli::sha256_hex(publication).ok_or(INVALID)?;
            let result = publication_approval(input, publication, decision)
                .ok_or("fixed publication approval unconfirmed, inspect approval history")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("publish-empty-sum-repair")) => {
            let values: Vec<_> = args.collect();
            let (input, publication) =
                empty_sum_publication_args(&values).ok_or("invalid fixed publication arguments")?;
            let result = publish_repair(input, publication)
                .ok_or("fixed repair publication unconfirmed, inspect journals and do not retry")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("preflight-empty-sum-recheck")) => {
            let values: Vec<_> = args.collect();
            let (input, publication) =
                empty_sum_publication_args(&values).ok_or("invalid fixed publication arguments")?;
            let result = preflight_recheck(input, publication)
                .ok_or("fixed repair recheck evidence unavailable")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (
            Some("dev"),
            Some(command @ ("request-empty-sum-recheck-build" | "decide-empty-sum-recheck-build")),
        ) => {
            use steerbox::approval_contract::{ApprovalDecision, ApprovalScope};
            const INVALID: &str = "invalid fixed recheck build arguments";
            let values: Vec<_> = args.collect();
            let (selectors, action) = values.split_at_checked(10).ok_or(INVALID)?;
            let (input, publication, key, digest) =
                empty_sum_recheck_build_args(selectors).ok_or(INVALID)?;
            let decision = match (command, action) {
                ("request-empty-sum-recheck-build", []) => None,
                ("decide-empty-sum-recheck-build", [value]) => Some(match value.as_str() {
                    "approve-once" => ApprovalDecision::Approve(ApprovalScope::Once),
                    "reject" => ApprovalDecision::Reject,
                    _ => return Err(INVALID.into()),
                }),
                _ => return Err(INVALID.into()),
            };
            let result = recheck_build_approval(input, publication, key, digest, decision)
                .ok_or("fixed recheck build approval unconfirmed, inspect approval history")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("build-empty-sum-recheck")) => {
            let values: Vec<_> = args.collect();
            let (input, publication, key, digest) = empty_sum_recheck_build_args(&values)
                .ok_or("invalid fixed recheck build arguments")?;
            let result = build_recheck(input, publication, key, digest)
                .ok_or("fixed recheck build unconfirmed, inspect receipts and do not retry")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("preflight-empty-sum-recheck-test")) => {
            let values: Vec<_> = args.collect();
            let (input, publication, key, digest) = empty_sum_recheck_build_args(&values)
                .ok_or("invalid fixed recheck build arguments")?;
            let result = preflight_recheck_test(input, publication, key, digest)
                .ok_or("fixed recheck test evidence unavailable")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (
            Some("dev"),
            Some(
                command @ ("request-empty-sum-recheck-test"
                | "decide-empty-sum-recheck-test"
                | "test-empty-sum-recheck"),
            ),
        ) => {
            use steerbox::approval_contract::{ApprovalDecision, ApprovalScope};
            const INVALID: &str = "invalid fixed recheck test arguments";
            let values: Vec<_> = args.collect();
            let (selectors, tail) = values.split_at_checked(10).ok_or(INVALID)?;
            let (input, publication, key, build_hash) =
                empty_sum_recheck_build_args(selectors).ok_or(INVALID)?;
            let (test_hash, action) = tail.split_first().ok_or(INVALID)?;
            repair_request_cli::sha256_hex(test_hash).ok_or(INVALID)?;
            let decision = match (command, action) {
                ("test-empty-sum-recheck", []) => {
                    let result = test_recheck(input, publication, key, build_hash, test_hash);
                    return report_empty_sum_test(result.ok_or(
                        "fixed recheck test unconfirmed, inspect receipts and do not retry",
                    )?);
                }
                ("request-empty-sum-recheck-test", []) => None,
                ("decide-empty-sum-recheck-test", [value]) => Some(match value.as_str() {
                    "approve-once" => ApprovalDecision::Approve(ApprovalScope::Once),
                    "reject" => ApprovalDecision::Reject,
                    _ => return Err(INVALID.into()),
                }),
                _ => return Err(INVALID.into()),
            };
            let result =
                recheck_test_approval(input, publication, key, build_hash, test_hash, decision)
                    .ok_or("fixed recheck test approval unconfirmed, inspect approval history")?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("inspect-empty-sum-recheck")) => {
            const UNAVAILABLE: &str = "fixed recheck verification unavailable";
            let values: Vec<_> = args.collect();
            let (test_hash, selectors) = values.split_last().ok_or(UNAVAILABLE)?;
            let (input, publication, key, build_hash) =
                empty_sum_recheck_build_args(selectors).ok_or(UNAVAILABLE)?;
            repair_request_cli::sha256_hex(test_hash).ok_or(UNAVAILABLE)?;
            let result = inspect_recheck(input, publication, key, build_hash, test_hash)
                .ok_or(UNAVAILABLE)?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("close-empty-sum-recheck")) => {
            const UNAVAILABLE: &str =
                "fixed recheck closure unavailable; inspect persisted history before retrying";
            let values: Vec<_> = args.collect();
            let (test_hash, selectors) = values.split_last().ok_or(UNAVAILABLE)?;
            let (input, publication, key, build_hash) =
                empty_sum_recheck_build_args(selectors).ok_or(UNAVAILABLE)?;
            repair_request_cli::sha256_hex(test_hash).ok_or(UNAVAILABLE)?;
            let result = close_repair_verification(input, publication, key, build_hash, test_hash)
                .ok_or(UNAVAILABLE)?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some("inspect-empty-sum-pair")) => {
            const INVALID: &str = "fixed repair pair evidence unavailable";
            let [config, publication, workspace, baseline_key, candidate_key, candidate_digest] =
                empty_sum_pair_args(args).ok_or(INVALID)?;
            let result = steerbox::loop_controller::empty_sum::inspect_pair(
                config.as_ref(),
                &publication,
                workspace.as_ref(),
                &baseline_key,
                &candidate_key,
                &candidate_digest,
            )
            .ok_or(INVALID)?;
            println!("{result}");
        }
        #[cfg(target_os = "linux")]
        (
            Some("dev"),
            Some(
                mode @ ("preflight-empty-sum-test"
                | "request-empty-sum-test"
                | "decide-empty-sum-test"
                | "test-empty-sum"),
            ),
        ) => {
            use steerbox::approval_contract::{ApprovalDecision, ApprovalScope};
            use steerbox::loop_controller::empty_sum::{self, TestAction};
            const INVALID: &str = FIXED_TEST_UNAVAILABLE;
            let (source, mut args) = empty_sum_args(args, INVALID)?;
            let config = args.next().ok_or(INVALID)?;
            let key = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            let verification = args.next().ok_or(INVALID)?;
            let digest = args.next().ok_or(INVALID)?;
            let action = match (mode, args.next().as_deref()) {
                ("preflight-empty-sum-test", None) => TestAction::Preflight,
                ("request-empty-sum-test", None) => TestAction::Request,
                ("decide-empty-sum-test", Some("approve-once")) => {
                    TestAction::Decide(ApprovalDecision::Approve(ApprovalScope::Once))
                }
                ("decide-empty-sum-test", Some("reject")) => {
                    TestAction::Decide(ApprovalDecision::Reject)
                }
                ("test-empty-sum", None) => TestAction::Run,
                _ => return Err(INVALID.into()),
            };
            if args.next().is_some() {
                return Err(INVALID.into());
            }
            let operation = match source {
                EmptySumMode::Published => empty_sum::test_stage,
                EmptySumMode::Baseline => empty_sum::baseline_test_stage,
                EmptySumMode::Reproduce => empty_sum::reproduce_test_stage,
            };
            let result = operation(
                config.as_ref(),
                &key,
                workspace.as_ref(),
                &verification,
                &digest,
                action,
            );
            report_empty_sum_test(result.ok_or(INVALID)?)?;
        }
        #[cfg(target_os = "linux")]
        (Some("dev"), Some(mode @ ("build-empty-sum" | "inspect-empty-sum"))) => {
            use steerbox::loop_controller::empty_sum;
            let inspecting = mode == "inspect-empty-sum";
            let invalid = if inspecting {
                "fixed verification evidence unavailable"
            } else {
                "fixed build unavailable; inspect approval and build records before retry"
            };
            let (source, mut args) = empty_sum_args(args, invalid)?;
            let config = args.next().ok_or(invalid)?;
            let key = args.next().ok_or(invalid)?;
            let workspace = args.next().ok_or(invalid)?;
            let verification = args.next().ok_or(invalid)?;
            let digest = args.next().ok_or(invalid)?;
            if args.next().is_some() {
                return Err(invalid.into());
            }
            let operation = match (source, inspecting) {
                (EmptySumMode::Published, false) => empty_sum::build,
                (EmptySumMode::Published, true) => empty_sum::inspect,
                (EmptySumMode::Baseline, false) => empty_sum::baseline_build,
                (EmptySumMode::Baseline, true) => empty_sum::baseline_inspect,
                (EmptySumMode::Reproduce, false) => empty_sum::reproduce_build,
                (EmptySumMode::Reproduce, true) => empty_sum::reproduce_inspect,
            };
            let result = operation(
                config.as_ref(),
                &key,
                workspace.as_ref(),
                &verification,
                &digest,
            )
            .ok_or(invalid)?;
            println!("{result}");
        }
        (Some("dev"), Some(mode @ ("request-empty-sum-build" | "decide-empty-sum-build"))) => {
            use steerbox::approval_contract::{ApprovalDecision, ApprovalScope};
            use steerbox::loop_controller::empty_sum;

            const INVALID: &str = "fixed build approval refused; check approval status";
            let (source, mut args) = empty_sum_args(args, INVALID)?;
            let config = args.next().ok_or(INVALID)?;
            let key = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            let verification = args.next().ok_or(INVALID)?;
            let digest = args.next().ok_or(INVALID)?;
            let decision = match (mode, args.next().as_deref()) {
                ("request-empty-sum-build", None) => None,
                ("decide-empty-sum-build", Some("approve-once")) => {
                    Some(ApprovalDecision::Approve(ApprovalScope::Once))
                }
                ("decide-empty-sum-build", Some("reject")) => Some(ApprovalDecision::Reject),
                _ => return Err(INVALID.into()),
            };
            if args.next().is_some() {
                return Err(INVALID.into());
            }
            let operation = match source {
                EmptySumMode::Published => empty_sum::build_approval,
                EmptySumMode::Baseline => empty_sum::baseline_build_approval,
                EmptySumMode::Reproduce => empty_sum::reproduce_build_approval,
            };
            let result = operation(
                config.as_ref(),
                &key,
                workspace.as_ref(),
                &verification,
                &digest,
                decision,
            )
            .ok_or(INVALID)?;
            println!("{result}");
        }
        (Some("dev"), Some("preflight-empty-sum")) => {
            use steerbox::loop_controller::empty_sum;
            const INVALID: &str = "fixed source verification preflight refused";
            let (source, mut args) = empty_sum_args(args, INVALID)?;
            let config = args.next().ok_or(INVALID)?;
            let key = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            if args.next().is_some() {
                return Err(INVALID.into());
            }
            let operation = match source {
                EmptySumMode::Published => empty_sum::preflight,
                EmptySumMode::Baseline => empty_sum::baseline_preflight,
                EmptySumMode::Reproduce => empty_sum::reproduce_preflight,
            };
            let result = operation(config.as_ref(), &key, workspace.as_ref()).ok_or(INVALID)?;
            println!("{result}");
        }
        (Some("dev"), Some("verify-source")) => {
            const INVALID: &str = "source publication could not be verified";
            let config = args.next().ok_or(INVALID)?;
            let key = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            let mut args = args.peekable();
            let versions = args
                .peek()
                .is_some()
                .then(|| source_versions(args, INVALID))
                .transpose()?;
            let result = steerbox::loop_controller::source_patch::verify_source(
                config.as_ref(),
                &key,
                workspace.as_ref(),
                versions.as_ref(),
            )
            .ok_or(INVALID)?;
            println!("{result}");
        }
        (Some("dev"), Some("verify-source-in-task")) => {
            use std::collections::BTreeMap;
            use std::io::Read;
            use std::path::PathBuf;
            const INVALID: &str = "source publication could not be verified in task";
            let config = args.next().ok_or(INVALID)?;
            let root = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            if root.trim().is_empty()
                || workspace.is_empty()
                || !std::path::Path::new(&workspace).is_absolute()
            {
                return Err(INVALID.into());
            }
            let mut apply_result: Option<PathBuf> = None;
            let mut proposal_source: Option<
                steerbox::recovery_input::proposal::ProposalSourceSelector,
            > = None;
            let mut versions = BTreeMap::new();
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--apply-result" if apply_result.is_none() => {
                        apply_result = Some(PathBuf::from(args.next().ok_or(INVALID)?));
                    }
                    "--proposal-source" if proposal_source.is_none() => {
                        proposal_source =
                            Some(steerbox::recovery_input::proposal::ProposalSourceSelector {
                                loop_run_id: args.next().ok_or(INVALID)?,
                                task_run_id: args.next().ok_or(INVALID)?,
                                attempt_id: args.next().ok_or(INVALID)?,
                                directory: args.next().ok_or(INVALID)?.into(),
                                authorization: args.next().ok_or(INVALID)?,
                            });
                    }
                    "--source" if versions.len() < 8 => {
                        let path = args.next().ok_or(INVALID)?;
                        let value = args.next().ok_or(INVALID)?;
                        let hex = value.strip_prefix("sha256:").unwrap_or(&value);
                        if path.is_empty() || path.starts_with("--") {
                            return Err(INVALID.into());
                        }
                        if hex.len() != 64
                            || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                        {
                            return Err(INVALID.into());
                        }
                        let digest = format!("sha256:{hex}");
                        if versions.insert(path, digest).is_some() {
                            return Err(INVALID.into());
                        }
                    }
                    _ => return Err(INVALID.into()),
                }
            }
            let apply_result = apply_result.ok_or(INVALID)?;
            let proposal_source = proposal_source.ok_or(INVALID)?;
            let file = std::fs::File::open(&apply_result).map_err(|_| INVALID)?;
            let mut bytes = Vec::new();
            file.take(64 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| INVALID)?;
            if bytes.len() > 64 * 1024 {
                return Err(INVALID.into());
            }
            let apply_result: Value = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
            let result = steerbox::loop_controller::source_patch::verify_source_in_task(
                config.as_ref(),
                &root,
                workspace.as_ref(),
                &versions,
                &apply_result,
                proposal_source,
            )
            .ok_or(INVALID)?;
            println!("{result}");
        }
        (Some("dev"), Some("verify-source-in-task-cycles")) => {
            use std::collections::BTreeMap;
            use std::io::Read;
            use std::path::PathBuf;
            const INVALID: &str = "source publication could not be verified in task cycles";
            let config = args.next().ok_or(INVALID)?;
            let root = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            if root.trim().is_empty()
                || workspace.is_empty()
                || !std::path::Path::new(&workspace).is_absolute()
            {
                return Err(INVALID.into());
            }
            let mut apply_paths: Vec<PathBuf> = Vec::new();
            let mut proposal_sources = Vec::new();
            let mut pending_apply: Option<PathBuf> = None;
            let mut versions = BTreeMap::new();
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--source" if versions.len() < 8 => {
                        let path = args.next().ok_or(INVALID)?;
                        let value = args.next().ok_or(INVALID)?;
                        let hex = value.strip_prefix("sha256:").unwrap_or(&value);
                        if path.is_empty() || path.starts_with("--") {
                            return Err(INVALID.into());
                        }
                        if hex.len() != 64
                            || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                        {
                            return Err(INVALID.into());
                        }
                        let digest = format!("sha256:{hex}");
                        if versions.insert(path, digest).is_some() {
                            return Err(INVALID.into());
                        }
                    }
                    "--apply-result"
                        if pending_apply.is_none()
                            && apply_paths.len() < 2
                            && apply_paths.len() == proposal_sources.len() =>
                    {
                        pending_apply = Some(PathBuf::from(args.next().ok_or(INVALID)?));
                    }
                    "--proposal-source"
                        if pending_apply.is_some() && proposal_sources.len() < 2 =>
                    {
                        let selector = steerbox::recovery_input::proposal::ProposalSourceSelector {
                            loop_run_id: args.next().ok_or(INVALID)?,
                            task_run_id: args.next().ok_or(INVALID)?,
                            attempt_id: args.next().ok_or(INVALID)?,
                            directory: args.next().ok_or(INVALID)?.into(),
                            authorization: args.next().ok_or(INVALID)?,
                        };
                        apply_paths.push(pending_apply.take().ok_or(INVALID)?);
                        proposal_sources.push(selector);
                    }
                    _ => return Err(INVALID.into()),
                }
            }
            if pending_apply.is_some() || apply_paths.len() != 2 || proposal_sources.len() != 2 {
                return Err(INVALID.into());
            }
            let mut apply_results = Vec::new();
            for path in &apply_paths {
                let file = std::fs::File::open(path).map_err(|_| INVALID)?;
                let mut bytes = Vec::new();
                file.take(64 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| INVALID)?;
                if bytes.len() > 64 * 1024 {
                    return Err(INVALID.into());
                }
                apply_results.push(serde_json::from_slice(&bytes).map_err(|_| INVALID)?);
            }
            let result = steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
                config.as_ref(),
                &root,
                workspace.as_ref(),
                &versions,
                &apply_results,
                &proposal_sources,
            )
            .ok_or(INVALID)?;
            println!("{result}");
        }
        (Some("dev"), Some("review-source-set-in-task")) => {
            const INVALID: &str = "invalid review-source-set-in-task arguments";
            let config = args.next().ok_or(INVALID)?;
            let root = args.next().ok_or(INVALID)?;
            let parent = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            let mut args = args.peekable();
            let proposal_source = proposal_source_selector(&mut args, INVALID)?.ok_or(INVALID)?;
            if args.next_if(|arg| arg == "--unbound-manual").is_some() {
                return Err(INVALID.into());
            }
            let versions = source_versions(args, INVALID)?;
            let result = steerbox::loop_controller::source_patch::review_scoped_in_task(
                config.as_ref(),
                &root,
                &parent,
                workspace.as_ref(),
                &versions,
                proposal_source,
                std::io::stdin().lock(),
            )?;
            println!("{result}");
        }
        (Some("dev"), Some("apply-source-set-in-task")) => {
            const INVALID: &str = "invalid apply-source-set-in-task arguments";
            let config = args.next().ok_or(INVALID)?;
            let root = args.next().ok_or(INVALID)?;
            let parent = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            let marker = args.next().ok_or(INVALID)?;
            let approved = args.next().ok_or(INVALID)?;
            if marker != "--approve-once" {
                return Err("explicit source approval required".into());
            }
            let mut args = args.peekable();
            let proposal_source = proposal_source_selector(&mut args, INVALID)?.ok_or(INVALID)?;
            if args.next_if(|arg| arg == "--unbound-manual").is_some() {
                return Err(INVALID.into());
            }
            let versions = source_versions(args, INVALID)?;
            let result = steerbox::loop_controller::source_patch::apply_scoped_in_task(
                config.as_ref(),
                &root,
                &parent,
                workspace.as_ref(),
                &versions,
                proposal_source,
                &approved,
                std::io::stdin().lock(),
            )?;
            println!("{result}");
        }
        (Some("dev"), Some("apply-source")) => {
            let arguments: Vec<_> = args.take(8).collect();
            let [config, key, workspace, relative, before, marker, after] = arguments.as_slice()
            else {
                return Err("invalid apply-source arguments".into());
            };
            if marker != "--approve-once" {
                return Err("explicit source approval required".into());
            }
            let result = steerbox::loop_controller::source_patch::apply_once(
                config.as_ref(),
                key,
                workspace.as_ref(),
                relative,
                before,
                after,
                std::io::stdin().lock(),
            )?;
            println!("{result}");
        }
        (Some("dev"), Some("review-source")) => {
            let arguments: Vec<_> = args.take(4).collect();
            let [workspace, relative, digest] = arguments.as_slice() else {
                return Err("invalid review-source arguments".into());
            };
            let proposal = steerbox::tool_executor::source_patch::review(
                workspace.as_ref(),
                relative,
                digest,
                std::io::stdin().lock(),
            )?;
            println!("{}", serde_json::to_string(&proposal)?);
        }
        (Some("dev"), Some("review-source-set")) => {
            const INVALID: &str = "invalid review-source-set arguments";
            let workspace = args.next().ok_or(INVALID)?;
            let mut args = args.peekable();
            let binding = if args.next_if(|arg| arg == "--bind-approval").is_some() {
                Some((args.next().ok_or(INVALID)?, args.next().ok_or(INVALID)?))
            } else {
                None
            };
            let proposal_source = proposal_source_selector(&mut args, INVALID)?;
            let unbound_manual = args.next_if(|arg| arg == "--unbound-manual").is_some();
            if !matches!(
                (binding.is_some(), proposal_source.is_some(), unbound_manual),
                (false, false, false) | (true, true, false) | (true, false, true)
            ) {
                return Err(INVALID.into());
            }
            let versions = source_versions(args, INVALID)?;
            if let Some((config, key)) = binding {
                let proposal = steerbox::loop_controller::source_patch::review_for_approval(
                    config.as_ref(),
                    &key,
                    workspace.as_ref(),
                    &versions,
                    proposal_source,
                    std::io::stdin().lock(),
                )?;
                println!("{proposal}");
            } else {
                let proposal = steerbox::tool_executor::source_patch::review_scoped(
                    workspace.as_ref(),
                    &versions,
                    std::io::stdin().lock(),
                )?;
                let mut proposal = serde_json::to_value(proposal)?;
                proposal["source_binding"] = serde_json::json!("unbound_manual");
                println!("{}", serde_json::to_string(&proposal)?);
            }
        }
        (Some("dev"), Some("apply-source-set")) => {
            const INVALID: &str = "invalid apply-source-set arguments";
            let config = args.next().ok_or(INVALID)?;
            let key = args.next().ok_or(INVALID)?;
            let workspace = args.next().ok_or(INVALID)?;
            if args.next().as_deref() != Some("--approve-once") {
                return Err("explicit source approval required".into());
            }
            let approved = args.next().ok_or(INVALID)?;
            let mut args = args.peekable();
            let proposal_source = proposal_source_selector(&mut args, INVALID)?;
            let unbound_manual = args.next_if(|arg| arg == "--unbound-manual").is_some();
            if proposal_source.is_some() == unbound_manual {
                return Err(INVALID.into());
            }
            let versions = source_versions(args, INVALID)?;
            let result = steerbox::loop_controller::source_patch::apply_scoped_once(
                config.as_ref(),
                &key,
                workspace.as_ref(),
                &versions,
                proposal_source,
                &approved,
                std::io::stdin().lock(),
            )?;
            println!("{result}");
        }
        (Some("dev"), Some("preview-source")) => {
            let arguments: Vec<_> = args.take(4).collect();
            let [workspace, relative, digest] = arguments.as_slice() else {
                return Err("invalid preview-source arguments".into());
            };
            let preview = steerbox::tool_executor::source_patch::preview(
                workspace.as_ref(),
                relative,
                digest,
                std::io::stdin().lock(),
            )?;
            println!("{}", serde_json::to_string(&preview)?);
        }
        (Some("dev"), Some("markdown")) => {
            let config_path = args.next().ok_or("missing config path")?;
            let project_id = args.next().ok_or("missing project_id")?;
            let goal_id = args.next().ok_or("missing goal_id")?;
            let loop_run_id = args.next().ok_or("missing loop_run_id")?;
            let task_run_id = args.next().ok_or("missing task_run_id")?;
            let step_id = args.next().ok_or("missing step_id")?;
            let relative_path = args.next().ok_or("missing relative markdown path")?;
            let expected = args.next().ok_or("missing expected content")?;
            let replacement = args.next().ok_or("missing replacement content")?;
            let interaction_mode = args
                .next()
                .ok_or("missing interaction mode (auto|ask|approved)")?;
            if args.next().is_some() {
                return Err("unexpected dev markdown argument".into());
            }
            let (human_steering_mode, approved) = match interaction_mode.as_str() {
                "auto" => (HumanSteeringMode::AutonomousLoop, true),
                "approved" => (HumanSteeringMode::HumanSteerableLoop, true),
                "ask" => {
                    return Err("ask mode requires an interactive approval resolver; use auto for bounded Markdown edits or approved for an explicit approval marker".into());
                }
                _ => {
                    return Err(
                        "dev markdown interaction mode must be one of: auto, ask, approved".into(),
                    );
                }
            };
            let config = RuntimeConfig::load(config_path)?;
            check_repair_reservations(&config.events_path(), &loop_run_id, &task_run_id)?;
            let mut log = EventLog::open(config.events_path())?;
            let _writer = log.try_run_writer()?;
            check_repair_reservations(log.path(), &loop_run_id, &task_run_id)?;
            let mut goal = GoalContract::new(
                goal_id.clone(),
                project_id.clone(),
                "update a Markdown document and verify links",
                vec![".".into()],
                vec![".steerbox".into()],
                vec!["markdown_link_check".into()],
            );
            goal.success_criteria = vec!["markdown_link_check".into()];
            goal.allowed_tools = vec!["write_file".into()];
            goal.human_steering_mode = human_steering_mode;
            let history = log.read_all()?;
            let current = StateStore::rebuild(&history)?;
            if current.loop_run(&loop_run_id).is_some() {
                return Err("loop ID already exists".into());
            }
            if [&project_id, &goal_id, &loop_run_id, &task_run_id, &step_id]
                .iter()
                .any(|id| id.trim().is_empty())
            {
                return Err("empty markdown execution identity".into());
            }
            let creation_loop = if let Some(existing) = current.goal(&goal_id) {
                goal.created_at = existing.created_at.clone();
                goal.updated_at = existing.updated_at.clone();
                if &goal != existing {
                    return Err("goal ID already exists with a different contract".into());
                }
                let created = history
                    .iter()
                    .find(|e| e.event_type == "goal_created" && e.aggregate_id == goal_id)
                    .ok_or("missing goal creation event")?;
                Some(created.loop_run_id.clone())
            } else {
                None
            };
            drop(history);
            drop(current);
            let goal_trace_id = format!("{goal_id}:created");
            // A negative verdict is still a completed verification. Keep it through
            // every fallible audit write, including projection after a partial log.
            let mut verification_failure = None;
            let result = (|| -> Result<_, Box<dyn Error>> {
                let mut plan = PlanExecutionState::new(PlanRevision::initial(
                    format!("{loop_run_id}:markdown"),
                    &goal_id,
                    1,
                ))?;
                if creation_loop.is_none() {
                    append_runtime_event(
                        &mut log,
                        "goal",
                        &goal_id,
                        "goal_created",
                        &project_id,
                        &goal_id,
                        &loop_run_id,
                        None,
                        serde_json::json!({"goal":goal}),
                    )?;
                }
                let traces = TraceStore::open(config.traces_path());
                let origin = creation_loop.unwrap_or_else(|| Some(loop_run_id.clone()));
                let summary = format!("Goal created: {}", goal.objective);
                let records = traces.read_all()?;
                let mut matches = records.iter().filter(|t| t.trace_id == goal_trace_id);
                if let Some(trace) = matches.next() {
                    if matches.next().is_some()
                        || trace.goal_id.as_ref() != Some(&goal_id)
                        || trace.loop_run_id != origin
                        || trace.step_id.is_some()
                        || trace.kind != "goal"
                        || trace.summary != summary
                    {
                        return Err("conflicting goal trace".into());
                    }
                } else {
                    traces.append(&TraceRecord {
                        trace_id: goal_trace_id.clone(),
                        goal_id: Some(goal_id.clone()),
                        loop_run_id: origin,
                        step_id: None,
                        kind: "goal".into(),
                        summary,
                        occurred_at: chrono::Utc::now().to_rfc3339(),
                    })?;
                }
                append_runtime_event(
                    &mut log,
                    "loop_run",
                    &loop_run_id,
                    "loop_started",
                    &project_id,
                    &goal_id,
                    &loop_run_id,
                    None,
                    serde_json::json!({"status":"running","task_run_id":task_run_id.clone(),"plan":plan}),
                )?;
                append_runtime_event(
                    &mut log,
                    "loop_step",
                    &step_id,
                    "step_started",
                    &project_id,
                    &goal_id,
                    &loop_run_id,
                    Some(&step_id),
                    serde_json::json!({"phase":"act","step_no":1}),
                )?;

                let mut registry = ToolRegistry::new();
                registry.register(ToolProfile {
                    tool_id: "write_file".into(),
                    name: "Markdown file write".into(),
                    description: "approved local Markdown edit".into(),
                    input_schema: serde_json::json!({"path":"string","content":"string"}),
                    output_schema: serde_json::json!({"changed":"boolean"}),
                    side_effect_class: SideEffectClass::WorkspaceWrite,
                    risk_level: if human_steering_mode == HumanSteeringMode::AutonomousLoop {
                        RiskLevel::Medium
                    } else {
                        RiskLevel::High
                    },
                    allowed_in_modes: vec![human_steering_mode],
                    recipe_ref: Some(
                        if human_steering_mode == HumanSteeringMode::AutonomousLoop {
                            "markdown-edit-workspace"
                        } else {
                            "file-write-verification"
                        }
                        .into(),
                    ),
                    version: 1,
                })?;
                let request = PolicyRequest {
                    policy_event_id: format!("{step_id}:policy"),
                    tool_id: "write_file".into(),
                    project_id: project_id.clone(),
                    goal_id: goal_id.clone(),
                    task_run_id: task_run_id.clone(),
                    loop_run_id: loop_run_id.clone(),
                    step_id: step_id.clone(),
                    correlation_id: loop_run_id.clone(),
                    human_steering_mode,
                };
                let policy = PolicyGate::new();
                let decision = policy.evaluate(&registry, &goal, &request);
                policy.record_decision(&mut log, &request, &decision)?;
                let expected_decision = if human_steering_mode == HumanSteeringMode::AutonomousLoop
                {
                    PolicyDecision::Allow
                } else {
                    PolicyDecision::RequireHumanApproval
                };
                if decision.decision != expected_decision {
                    return Err(format!("write policy denied: {:?}", decision.decision).into());
                }

                let checkpoint_id = format!("{step_id}:checkpoint:before-write");
                plan.advance(PlanExecutionStage::Executing)?;
                CheckpointStore::open(config.checkpoints_path()).append(&CheckpointMetadata {
                    checkpoint_id: checkpoint_id.clone(),
                    goal_id: goal_id.clone(),
                    loop_run_id: loop_run_id.clone(),
                    step_id: Some(step_id.clone()),
                    files: vec![relative_path.clone()],
                    diff_boundary: format!("{relative_path}:before-write"),
                    recoverability: "original-content-captured-by-expected-input".into(),
                    side_effect_refs: vec![format!("{step_id}:side-effect")],
                    created_at: chrono::Utc::now().to_rfc3339(),
                })?;
                append_runtime_event(
                    &mut log,
                    "checkpoint",
                    &checkpoint_id,
                    "checkpoint_created",
                    &project_id,
                    &goal_id,
                    &loop_run_id,
                    Some(&step_id),
                    serde_json::json!({"files":[relative_path],"recoverability":"original-content-captured-by-expected-input","plan":plan}),
                )?;

                let edit = match edit_markdown(
                    &config.data_root,
                    &goal,
                    &relative_path,
                    &expected,
                    &replacement,
                    approved,
                ) {
                    Ok(edit) => edit,
                    Err(error) => {
                        let reason = match &error {
                            WorkspaceEditError::ExpectedContentMismatch => {
                                "expected_content_mismatch"
                            }
                            WorkspaceEditError::NotMarkdown(_) => "not_markdown",
                            WorkspaceEditError::OutOfScope(_) => "out_of_scope",
                            WorkspaceEditError::InvalidPath(_) => "invalid_path",
                            WorkspaceEditError::SymbolicLink(_) => "symbolic_link",
                            WorkspaceEditError::OutsideWorkspaceResolved(_) => "outside_workspace",
                            WorkspaceEditError::NotRegularFile(_) => "not_regular_file",
                            // Publication may already have happened, or approval is pending.
                            WorkspaceEditError::Io { .. }
                            | WorkspaceEditError::ApprovalRequired
                            | WorkspaceEditError::VerificationContentMismatch => {
                                return Err(error.into());
                            }
                        };
                        let close = (|| -> Result<(), Box<dyn Error>> {
                            plan.advance(PlanExecutionStage::Failed)?;
                            append_runtime_event(
                                &mut log,
                                "loop_step",
                                &step_id,
                                "step_failed",
                                &project_id,
                                &goal_id,
                                &loop_run_id,
                                Some(&step_id),
                                serde_json::json!({"phase":"act","reason":reason}),
                            )?;
                            append_runtime_event(
                                &mut log,
                                "loop_run",
                                &loop_run_id,
                                "loop_failed",
                                &project_id,
                                &goal_id,
                                &loop_run_id,
                                None,
                                serde_json::json!({"status":"failed","verification":"not_run","plan":plan}),
                            )?;
                            Ok(())
                        })();
                        if let Err(close_error) = close {
                            return Err(
                                format!("{error}; closing failed plan: {close_error}").into()
                            );
                        }
                        return Err(error.into());
                    }
                };
                let side_effect_id = format!("{step_id}:side-effect");
                SideEffectLedger::open(config.side_effects_path()).append(&SideEffectRecord {
                    side_effect_id: side_effect_id.clone(),
                    goal_id: goal_id.clone(),
                    loop_run_id: loop_run_id.clone(),
                    tool_id: "write_file".into(),
                    class: "reversible_local_change".into(),
                    status: "completed".into(),
                    summary: format!("{} changed={}", edit.relative_path, edit.changed),
                    created_at: chrono::Utc::now().to_rfc3339(),
                })?;
                append_runtime_event(
                    &mut log,
                    "workspace",
                    &relative_path,
                    "file_change_recorded",
                    &project_id,
                    &goal_id,
                    &loop_run_id,
                    Some(&step_id),
                    serde_json::json!({"path":edit.relative_path,"changed":edit.changed,"bytes_before":edit.bytes_before,"bytes_after":edit.bytes_after}),
                )?;
                plan.advance(PlanExecutionStage::Verifying)?;
                let verification =
                    verify_written_markdown(&config.data_root, &relative_path, &replacement);
                let verification_passed = verification.as_ref().is_ok_and(|result| result.passed);
                let (verification_status, missing_links) = match verification {
                    Ok(result) if result.passed => ("passed", result.missing_links),
                    Ok(result) => {
                        verification_failure =
                            Some(("missing_links", "markdown verification failed".into()));
                        ("failed", result.missing_links)
                    }
                    Err(error) => {
                        let reason = match error {
                            WorkspaceEditError::VerificationContentMismatch => "content_changed",
                            _ => "verification_unavailable",
                        };
                        verification_failure = Some((reason, error.into()));
                        ("error", Vec::new())
                    }
                };
                let verification_reason = verification_failure.as_ref().map(|(reason, _)| *reason);
                let verification_sequence = append_runtime_event(
                    &mut log,
                    "verification",
                    &relative_path,
                    "verification_completed",
                    &project_id,
                    &goal_id,
                    &loop_run_id,
                    Some(&step_id),
                    serde_json::json!({"check_type":"markdown_links","status":verification_status,"reason":verification_reason,"missing_links":missing_links,"plan":plan}),
                )?;
                append_runtime_event(
                    &mut log,
                    "loop_step",
                    &step_id,
                    if verification_passed {
                        "step_completed"
                    } else {
                        "step_failed"
                    },
                    &project_id,
                    &goal_id,
                    &loop_run_id,
                    Some(&step_id),
                    serde_json::json!({"phase":"verify","verification":verification_status}),
                )?;
                plan.advance(if verification_passed {
                    PlanExecutionStage::Completed
                } else {
                    PlanExecutionStage::Failed
                })?;
                let (final_status, terminal_event) = match plan.stage {
                    PlanExecutionStage::Completed => ("completed", "loop_completed"),
                    PlanExecutionStage::Failed => ("failed", "loop_failed"),
                    _ => return Err("markdown plan has no terminal result".into()),
                };
                append_runtime_event(
                    &mut log,
                    "loop_run",
                    &loop_run_id,
                    terminal_event,
                    &project_id,
                    &goal_id,
                    &loop_run_id,
                    None,
                    serde_json::json!({"status":final_status,"verification":verification_status,"verification_sequence":verification_sequence,"plan":plan}),
                )?;
                Ok((
                    edit.changed,
                    checkpoint_id,
                    side_effect_id,
                    verification_status,
                    final_status,
                ))
            })();
            let audit_failed = result.is_err();
            let (
                (changed, checkpoint_id, side_effect_id, verification_status, final_status),
                events,
            ) = finish_local_loop_with_projection(&config, result).map_err(|error| {
                let stage = if error.is::<LocalExecutionAndProjectionFailed>() {
                    "event recording and state projection"
                } else if audit_failed {
                    "event recording"
                } else {
                    "state projection"
                };
                markdown_close_error(verification_failure.take(), stage, error)
            })?;
            let run_events: Vec<_> = events
                .iter()
                .filter(|event| event.loop_run_id.as_deref() == Some(loop_run_id.as_str()))
                .collect();
            let trace_id = format!("{step_id}:verification");
            TraceStore::open(config.traces_path())
                .append(&TraceRecord {
                    trace_id: trace_id.clone(),
                    goal_id: Some(goal_id.clone()),
                    loop_run_id: Some(loop_run_id.clone()),
                    step_id: Some(step_id.clone()),
                    kind: "verification".into(),
                    summary: format!("markdown links {verification_status}"),
                    occurred_at: chrono::Utc::now().to_rfc3339(),
                })
                .map_err(|error| {
                    markdown_close_error(
                        verification_failure.take(),
                        "verification trace",
                        error.into(),
                    )
                })?;
            RunSummary {
                schema_version: 1,
                project_id: project_id.clone(),
                goal_id: goal_id.clone(),
                loop_run_id: loop_run_id.clone(),
                task_run_id: task_run_id.clone(),
                final_status: final_status.into(),
                step_ids: vec![step_id.clone()],
                file_changes: if changed {
                    vec![relative_path.clone()]
                } else {
                    Vec::new()
                },
                verification_status: verification_status.into(),
                event_ids: run_events
                    .iter()
                    .map(|event| event.event_id.clone())
                    .collect(),
                verification_event_ids: run_events
                    .iter()
                    .filter(|event| event.event_type == "verification_completed")
                    .map(|event| event.event_id.clone())
                    .collect(),
                trace_ids: vec![goal_trace_id, trace_id],
                checkpoint_ids: vec![checkpoint_id],
                side_effect_ids: vec![side_effect_id],
                event_count: run_events.len(),
                generated_at: chrono::Utc::now().to_rfc3339(),
            }
            .write_json(config.run_summary_path(&loop_run_id))
            .map_err(|error| {
                markdown_close_error(verification_failure.take(), "run summary", error.into())
            })?;
            println!("edited={relative_path} verification={verification_status}");
            if let Some((_, primary)) = verification_failure {
                return Err(primary);
            }
        }
        _ => {
            return Err("unsupported command; see steerbox --help".into());
        }
    }
    Ok(())
}

#[derive(thiserror::Error)]
#[error("markdown verification failed ({reason}); {stage} also failed")]
struct MarkdownCloseFailed {
    reason: &'static str,
    stage: &'static str,
    #[source]
    primary: Box<dyn Error>,
    _diagnostic: Box<dyn Error>,
}

impl std::fmt::Debug for MarkdownCloseFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, formatter)
    }
}

fn markdown_close_error(
    failure: Option<(&'static str, Box<dyn Error>)>,
    stage: &'static str,
    diagnostic: Box<dyn Error>,
) -> Box<dyn Error> {
    let Some((reason, primary)) = failure else {
        return diagnostic;
    };
    Box::new(MarkdownCloseFailed {
        reason,
        stage,
        primary,
        _diagnostic: diagnostic,
    })
}

#[derive(thiserror::Error)]
#[error("{execution}; state projection also failed")]
struct LocalExecutionAndProjectionFailed {
    #[source]
    execution: Box<dyn Error>,
    _projection: Box<dyn Error>,
}

impl std::fmt::Debug for LocalExecutionAndProjectionFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, formatter)
    }
}

// The caller holds the run writer while the projection catches up to the event log.
fn finish_local_loop_with_projection<T>(
    config: &RuntimeConfig,
    execution: Result<T, Box<dyn Error>>,
) -> Result<(T, Vec<EventEnvelope>), Box<dyn Error>> {
    let projection = (|| -> Result<_, Box<dyn Error>> {
        let events = EventLog::open(config.events_path())?.read_all()?;
        StateStore::rebuild(&events)?.persist(config.state_path())?;
        Ok(events)
    })();
    match (execution, projection) {
        (Err(execution), Err(projection)) => Err(Box::new(LocalExecutionAndProjectionFailed {
            execution,
            _projection: projection,
        })),
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => Err(error),
        (Ok(value), Ok(events)) => Ok((value, events)),
    }
}

fn init_project(project_ref: String, template: Option<String>) -> Result<(), Box<dyn Error>> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut config = RuntimeConfig::default_for_project(project_ref)?;
    if let Some(template) = template {
        let source = RuntimeConfig::load(template).map_err(|_| "invalid configuration template")?;
        config.model_profiles = source.model_profiles;
        config.reported_token_limit = source.reported_token_limit;
    }
    let path = config.config_path();
    let encoded = serde_json::to_vec_pretty(&config)?;
    std::fs::create_dir_all(&config.data_root)?;
    // Avoid touching an existing project's log. Publication decides races.
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return Err(format!("configuration already exists: {}", path.display()).into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let log = EventLog::open_for_append(config.events_path())?;
    let directory = std::fs::File::open(&config.data_root)?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let staged = config
        .data_root
        .join(format!(".config-{}-{nonce}.tmp", process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    // Only the exclusive creator reaches cleanup. Never unlink the final path.
    let published = (|| -> std::io::Result<()> {
        file.write_all(&encoded)?;
        file.sync_all()?;
        // Linking the complete inode fails atomically if another init won.
        std::fs::hard_link(&staged, &path)
    })();
    if let Err(cleanup) = std::fs::remove_file(&staged) {
        let outcome = match published {
            Ok(()) => "configuration published".to_owned(),
            Err(error) => format!("configuration publication failed: {error}"),
        };
        return Err(format!(
            "{outcome}; cleanup failed for {}: {cleanup}",
            staged.display()
        )
        .into());
    }
    match published {
        Ok(()) => directory.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!("configuration already exists: {}", path.display()).into());
        }
        Err(error) => return Err(error.into()),
    }
    println!(
        "initialized project={} data_root={}",
        config.project_ref,
        config.data_root.display()
    );
    println!("config={}", config.config_path().display());
    println!("event_log={}", log.path().display());
    Ok(())
}

fn print_usage() {
    eprintln!("Usage:");
    eprintln!("  steerbox recovery rebuild-state <config> --apply");
    eprintln!("  steerbox recovery report <config> [--heartbeat-timeout-ms <positive integer>]");
    eprintln!("  steerbox recovery compare-proposal <events.jsonl> <loop_run_id> <task_run_id> <proposal-dir> [authorization_sha256]");
    eprintln!("  steerbox recovery inspect <events.jsonl> [--state <state.json>] [--tools <tools.jsonl>] [--side-effects <side-effects.jsonl>]");
    eprintln!("  steerbox recovery compare-markdown <checkpoints.jsonl> <loop_run_id> <step_id> <absolute-workspace> <relative-path> [--snapshot-root <absolute-directory> --project-id <id>]");
    eprintln!("{INIT_USAGE}");
    eprintln!(
        "  steerbox config import-profile <config.json> --template <template.json> --model <id>"
    );
    eprintln!("  steerbox config validate <config.json>");
    eprintln!("  steerbox config check-credential <config.json> <model_id> [--explain]");
    eprintln!("  steerbox config token-limit <config.json> [--expect <unset|N> --set <N>]");
    eprintln!("  steerbox config profiles <config.json>");
    eprintln!("  steerbox tool list");
    eprintln!("  steerbox tool recipe <recipe_id>");
    eprintln!("  steerbox tool search <query>");
    eprintln!("  steerbox approval model <config.json> [--set <model_id> | --clear]");
    eprintln!("  steerbox approval status <config.json>");
    eprintln!("  steerbox approval expire-due <config.json>");
    eprintln!("  steerbox approval preflight <config.json> <request_id> <review_run_id>");
    eprintln!("  steerbox approval review <config.json> <request_id> <review_run_id> --credential-source env");
    eprintln!("  steerbox event list <config.json> [offset limit]");
    eprintln!("  steerbox event append <config.json> <event_type> <aggregate_type> <aggregate_id> <event_id> <correlation_id> [payload_json]");
    eprintln!("  steerbox status <config.json> [--loop <loop_run_id>]");
    eprintln!("  steerbox execution list <config.json>");
    eprintln!("  steerbox execution show <config.json> <loop_run_id>");
    eprintln!("  steerbox execution summary <config.json> <loop_run_id> <task_run_id>");
    eprintln!("  steerbox execution recipe-candidate <config.json> <goal_id> <task_id> <loop_run_id> <task_run_id> <source_event_id>");
    eprintln!(
        "  steerbox execution reflection <config.json> <goal_id> <loop_run_id> <task_run_id>"
    );
    eprintln!("  steerbox execution verify-markdown <config.json> <loop_run_id> <task_run_id> <absolute-workspace> <relative-path>");
    eprintln!("  steerbox execution diagnose-markdown <same arguments as verify-markdown>");
    eprintln!("  steerbox agent status <config.json> <heartbeat_timeout_ms>");
    eprintln!("  steerbox agent inbox <config.json>");
    eprintln!("  steerbox agent watch <config.json> <heartbeat_timeout_ms> <interval_ms>");
    eprintln!("  steerbox agent notices <config.json> <heartbeat_timeout_ms> <interval_ms>");
    eprintln!("  steerbox agent result <config.json> <task_id> <attempt_id>");
    eprintln!("  steerbox execution page <config.json> <loop_run_id> <offset> <limit>");
    eprintln!("  steerbox model-call page <config.json> <offset> <limit>");
    eprintln!("  steerbox model-call failures <config.json> --by-task");
    eprintln!("  steerbox model-call reliability <config.json> --by-task");
    eprintln!("  steerbox model-call timeout <config.json> --by-task");
    eprintln!("  steerbox model-call coverage <config.json> [--by-task]");
    eprintln!(
        "  steerbox model-call usage <config.json> [--by-task [--reconcile [--bills <call-bills.jsonl>] [--deliveries <deliveries.jsonl>]]] [--prices <call-prices.jsonl>]"
    );
    eprintln!("  steerbox tool-call page <config.json> <offset> <limit>");
    eprintln!("  steerbox command submit <config.json> <command-json>");
    eprintln!("  steerbox command cancel <config.json> <loop_run_id> <command_id> <actor_ref>");
    eprintln!("  steerbox command takeover <config.json> <loop_run_id> <command_id> <actor_ref>");
    eprintln!("  steerbox command reject-action <config.json> <loop_run_id> <approval_request_id> <command_id> <actor_ref>");
    eprintln!("  steerbox command show <config.json> <command_id>");
    eprintln!(
        "  steerbox command listen <config.json> (read UserCommand JSONL from stdin until EOF)"
    );
    eprintln!("  steerbox board list <config.json>");
    eprintln!("  steerbox loop readonly <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <step_id> <objective> <observation>");
    eprintln!("  steerbox loop fixture <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <model_id> [continue_observation|complete_loop|request_human] <observation> [summary]");
    eprintln!("  steerbox loop provider <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <model_id> <objective> <observation> [--credential-source env] [--stdin-commands once] [--recover-once --total-timeout-ms <1..120000> | --fallback-model <id> [--fallback-model <id>] [--total-timeout-ms <1..120000>]]");
    eprintln!(
        "    Fallback models are tried in order (maximum 2); default total timeout: 120000 ms."
    );
    eprintln!("  steerbox loop preflight-provider <same observation arguments as provider, without --stdin-commands; offline only>");
    eprintln!("    Recovery permits at most two observation-only model calls sharing one deadline/budget; no tools or writes.");
    eprintln!("  steerbox loop provider-readonly <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <model_id> <objective> <observation> --workspace <absolute> --max-iterations <1..16> --path <relative.md>... [--credential-source env]");
    eprintln!("  steerbox loop preflight-readonly <same arguments as provider-readonly>");
    eprintln!("    Offline preflight only: replace --path entries with --share-source-with <provider_id> (--source <relative-path> <sha256:64lowerhex>)...");
    eprintln!("  steerbox loop preflight-source-proposal <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <model_id> <objective> <observation> --workspace <absolute> --max-iterations <2..16> --share-source-with <provider_id> (--source <relative-path> <sha256:64lowerhex>)... --proposal-dir <absolute-0700-directory> [--after-verification <apply-or-verify-result.json>] [--require-verification-history once] [--check-credential once] [--retain-task once|twice] [--continue-task <parent_attempt>] --credential-source env");
    eprintln!("    --check-credential once is opt-in preflight-only; it checks local env:NAME availability without transport, network, value or balance validation, and does not enter authorization_sha256.");

    eprintln!("  steerbox loop provider-source-proposal <same public scope as preflight-source-proposal, without --check-credential> --authorize-proposal <authorization_sha256>");
    eprintln!("  steerbox loop preflight-source-feedback <config.json> <root-task-run-id> <apply-result.json> <model-id> <objective> <observation> --workspace <absolute> --share-source-with <provider_id> --credential-source env [--check-credential once] [--continue-task once]");
    eprintln!("  steerbox loop provider-source-feedback <same public scope as preflight-source-feedback, without --check-credential> --authorize-feedback <authorization_sha256>");
    eprintln!("    Tool-free metadata-only model feedback for one verified same-root apply; requires CompleteLoop with no action. No source bytes are sent.");
    eprintln!("    Default credential source is fail-closed; `--credential-source env` resolves only opaque env:NAME references.");
    eprintln!("  steerbox loop preflight-markdown <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <model_id> <objective> <observation> --workspace <absolute> --path <relative.md>... [--check-draft-model <id>] [--fallback-model <id>]");
    eprintln!("  steerbox loop provider-markdown <same scope arguments as preflight-markdown> --authorize-markdown once [--authorize-source-sha256 <digest>] [--authorize-snapshot once] [--fallback-model <id>] [--authorize-feedback once | --authorize-draft-correction once [--draft-correction-model <id>]] [--stdin-commands once] [--credential-source env]");
    eprintln!("  steerbox loop provider-markdown <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <model_id> <objective> <observation> --workspace <absolute> --path <relative.md> --authorize-markdown once --append-only once [--fallback-model <id>] [--stdin-commands once] [--credential-source env]");
    eprintln!("    Append only: one existing file, original kept local, 16 KiB each for original and fragment. Requires a single writer. No feedback, snapshot, source disclosure or repair.");
    eprintln!("    Snapshot capture requires --authorize-source-sha256 and stores a local copy of the original with restricted permissions.");
    eprintln!("    Draft correction requires --authorize-source-sha256, excludes feedback and may resend the source for an extra charge.");
    eprintln!("    For one post-write repair add --repair-loop <parent_loop> --repair-task <parent_task> --authorize-repair once with fresh run IDs and --authorize-source-sha256; excludes feedback and draft correction.");
    eprintln!("    Explicit fallback: --fallback-model <id> allows one retryable provider-failure switch before a parsed action, sharing the same TaskRun budget and at most one write; excludes feedback, draft correction and repair; source disclosure also covers the selected fallback provider.");
    eprintln!("    Authorizes only this one-shot Markdown scope; no persistent approval, retries or automatic rollback.");
    eprintln!("  steerbox dev review-source <absolute-workspace> <relative-path> <sha256:64lowerhex> < response.json");
    eprintln!("  steerbox dev review-source-set <absolute-workspace> [--bind-approval <config.json> <run-key> (--proposal-source <loop> <task> <attempt> <proposal-dir> <authorization>|--unbound-manual)] (--source <relative-path> <sha256:64lowerhex>)... < response.json");
    eprintln!("  steerbox dev apply-source-set <config.json> <run-key> <absolute-workspace> --approve-once <approval_sha256> (--proposal-source <loop> <task> <attempt> <proposal-dir> <authorization>|--unbound-manual) (--source <relative-path> <sha256:64lowerhex>)... < response.json");
    eprintln!("    Output contains source; keep it out of logs. A proposal is not approval.");
    eprintln!("  steerbox dev preview-source <absolute-workspace> <relative-path> <sha256:64lowerhex> < patch.json");
    eprintln!("  steerbox dev apply-source <config.json> <run-key> <absolute-workspace> <relative-path> <before_sha256> --approve-once <after_sha256> < patch.json");
    eprintln!("  steerbox dev verify-source <config.json> <run-key> <absolute-workspace> [--source <relative-path> <before_sha256>]...");
    eprintln!("  steerbox dev verify-source-in-task <config.json> <root-task-run-id> <absolute-workspace> --apply-result <apply-result.json> --proposal-source <loop> <task> <attempt> <proposal-dir> <authorization> (--source <relative-path> <current_sha256>)...");
    eprintln!("    Read-only same-root verify of one closed apply receipt, proposal/approval chain, current bytes, and (when Succeeded) the completed tool-free feedback claim/model call/evidence and root success. Multi-cycle roots are rejected rather than partially claimed.");
    eprintln!("  steerbox dev verify-source-in-task-cycles <config.json> <root-task-run-id> <absolute-workspace> (--source <relative-path> <current_sha256>)... --apply-result <cycle1.json> --proposal-source <loop> <task> <attempt> <dir> <authorization> --apply-result <cycle2.json> --proposal-source <loop> <task> <attempt> <dir> <authorization>");
    eprintln!("    Read-only same-root verification of two ordered source cycles (proposal1/apply1/held feedback3, proposal4/apply5/final feedback6), both proposal sources, both approval digests/records, both apply chains and final current bytes; no writes, no approval consumption and no model calls.");
    eprintln!("  steerbox dev review-source-set-in-task <config.json> <root-task-run-id> <parent-attempt-id> <absolute-workspace> --proposal-source <loop> <task> <attempt> <proposal-dir> <authorization> (--source <relative-path> <sha256:64lowerhex>)... < response.json");
    eprintln!("  steerbox dev apply-source-set-in-task <config.json> <root-task-run-id> <parent-attempt-id> <absolute-workspace> --approve-once <approval_sha256> --proposal-source <loop> <task> <attempt> <proposal-dir> <authorization> (--source <relative-path> <sha256:64lowerhex>)... < response.json");
    eprintln!("    Same-root apply requires a retained Running TaskRun whose current Attempt is the WaitingHuman proposal Attempt; the child Attempt leaves the root Running and can be followed by the tool-free feedback command.");
    let empty_sum_args =
        "[--baseline|--reproduce] <config.json> <publication-key|reproduction-key> <absolute-workspace>";
    eprintln!("  steerbox dev preflight-empty-sum {empty_sum_args}");
    eprintln!("    Use an independent <reproduction-key> with --reproduce; use <publication-key> with --baseline or no flag. The flag must come first.");
    eprintln!("  steerbox dev request-empty-sum-build {empty_sum_args} <verification-key> <build_intent_sha256>");
    eprintln!("  steerbox dev decide-empty-sum-build {empty_sum_args} <verification-key> <build_intent_sha256> <approve-once|reject>");
    #[cfg(target_os = "linux")]
    eprintln!(
        "  steerbox dev build-empty-sum {empty_sum_args} <verification-key> <build_intent_sha256>"
    );
    #[cfg(target_os = "linux")]
    {
        eprintln!("  steerbox dev begin-empty-sum-reproduction <config.json> <reproduction-key> <absolute-workspace> <build_intent_sha256>");
        eprintln!("  steerbox dev record-empty-sum-failure <config.json> <reproduction-key> <absolute-workspace> <verification-key> <build_intent_sha256>");
        eprintln!("  steerbox dev quote-empty-sum-repair <config.json> <task> <absolute-workspace> <verification-key> <build-intent-sha256> <quote.json> (absolute quote path, read-only plan)");
        eprintln!("  steerbox dev reserve-empty-sum-repair <config.json> <task> <absolute-workspace> <verification-key> <build-intent-sha256> <quote.json> <review-sha256> (absolute quote path, reserve once without sending)");
        eprintln!("  steerbox dev preflight-empty-sum-repair <config.json> <reproduction-key> <absolute-workspace> <verification-key> <build-intent-sha256> <claim-intent-sha256> (offline preview)");
        let review_args = "<config.json> <reproduction-key> <absolute-workspace> <verification-key> <build-intent-sha256> <review-sha256> <absolute-private-directory>";
        eprintln!("  steerbox dev inspect-empty-sum-repair {review_args} (read-only)");
        eprintln!(
            "  steerbox dev request-empty-sum-publication {review_args} <publication-sha256>"
        );
        eprintln!("  steerbox dev decide-empty-sum-publication {review_args} <publication-sha256> <approve-once|reject>");
        eprintln!("  steerbox dev publish-empty-sum-repair {review_args} <publication-sha256>");
        eprintln!("  steerbox dev preflight-empty-sum-recheck {review_args} <publication-sha256> (read-only, no approval consumption or build authorization)");
        let recheck_build_args = format!(
            "{review_args} <publication-sha256> <new-verification-key> <recheck-build-sha256>"
        );
        eprintln!("  steerbox dev request-empty-sum-recheck-build {recheck_build_args}");
        eprintln!("  steerbox dev decide-empty-sum-recheck-build {recheck_build_args} <approve-once|reject>");
        eprintln!("  steerbox dev build-empty-sum-recheck {recheck_build_args}");
        eprintln!("  steerbox dev preflight-empty-sum-recheck-test {recheck_build_args} (read-only, no approval, build or test execution)");
        let recheck_test_args = format!("{recheck_build_args} <recheck-test-sha256>");
        eprintln!("  steerbox dev request-empty-sum-recheck-test {recheck_test_args}");
        eprintln!("  steerbox dev decide-empty-sum-recheck-test {recheck_test_args} <approve-once|reject>");
        eprintln!("  steerbox dev test-empty-sum-recheck {recheck_test_args}");
        eprintln!("  steerbox dev inspect-empty-sum-recheck {recheck_test_args} (read-only)");
        eprintln!(
            "  steerbox dev close-empty-sum-recheck {recheck_test_args} (writes terminal evidence)"
        );
        eprintln!("  steerbox dev request-empty-sum-disclosure <config.json> <task> <absolute-workspace> <verification-key> <build-sha256> <review-sha256>");
        eprintln!("  steerbox dev decide-empty-sum-disclosure <config.json> <task> <absolute-workspace> <verification-key> <build-sha256> <review-sha256> <approve-once|reject>");
        eprintln!("  steerbox dev request-empty-sum-repair <config.json> <reproduction-key> <absolute-workspace> <verification-key> <build-intent-sha256> --proposal-dir <absolute-private-directory> --credential-source env --authorize-fee-once <review-sha256> --model-call-id <exact-call-id> --confirmed-tariff-json <CallReservation-json> --local-limit-nusd <positive-integer> --accept-unverified-input once --accept-actual-invoice once (one potentially billable request, never retry)");
        eprintln!("  steerbox dev preflight-empty-sum-test {empty_sum_args} <verification-key> <build_intent_sha256>");
        eprintln!("  steerbox dev request-empty-sum-test {empty_sum_args} <verification-key> <test_intent_sha256>");
        eprintln!("  steerbox dev decide-empty-sum-test {empty_sum_args} <verification-key> <test_intent_sha256> <approve-once|reject>");
        eprintln!("  steerbox dev test-empty-sum {empty_sum_args} <verification-key> <test_intent_sha256>");
        eprintln!("  steerbox dev inspect-empty-sum {empty_sum_args} <verification-key> <build_intent_sha256>");
        eprintln!("  steerbox dev inspect-empty-sum-pair <config.json> <publication-key> <absolute-workspace> <baseline-key> <candidate-key> <candidate-build-intent-sha256> (read-only)");
    }
    eprintln!("  steerbox dev markdown <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <step_id> <path> <expected> <replacement> <auto|ask|approved>");
}

#[allow(clippy::too_many_arguments)]
fn append_runtime_event(
    log: &mut EventLog,
    aggregate_type: &str,
    aggregate_id: &str,
    event_type: &str,
    project_id: &str,
    goal_id: &str,
    loop_run_id: &str,
    step_id: Option<&str>,
    payload: Value,
) -> Result<u64, Box<dyn Error>> {
    let mut event = EventEnvelope::new(
        aggregate_type,
        format!("{aggregate_id}:{event_type}"),
        event_type,
        aggregate_id,
        loop_run_id,
        payload,
    )?;
    event.project_id = Some(project_id.into());
    event.goal_id = Some(goal_id.into());
    event.loop_run_id = Some(loop_run_id.into());
    event.step_id = step_id.map(str::to_owned);
    Ok(log.append(event)?)
}

fn command_metadata(entry: &UserCommandEntry) -> Value {
    let command = &entry.command;
    let mut metadata = serde_json::json!({
        "command_id": command.command_id,
        "actor_ref": command.actor_ref,
        "project_id": command.project_id,
        "goal_id": command.goal_id,
        "task_run_id": command.task_run_id,
        "loop_run_id": command.loop_run_id,
        "command_kind": command.command_kind,
        "correlation_id": command.correlation_id,
        "expected_object_version": command.expected_object_version,
        "requested_at": command.requested_at,
        "status": entry.status,
        "updated_at": entry.updated_at,
        "payload_omitted": true,
    });
    if command.command_kind == CommandKind::Cancel && entry.status == CommandStatus::Classified {
        metadata["cancel_receipt"] = Value::from("waiting_for_boundary");
    }
    metadata
}

fn parse_model_decision(value: &str) -> Result<ModelDecision, Box<dyn Error>> {
    match value {
        "continue_observation" => Ok(ModelDecision::ContinueObservation),
        "complete_loop" => Ok(ModelDecision::CompleteLoop),
        "request_human" => Ok(ModelDecision::RequestHuman),
        _ => Err(format!("unsupported fixture decision: {value}").into()),
    }
}

fn controller_status(controller: &ReadOnlyLoopController) -> LoopStatus {
    controller.status()
}

/// No implicit environment, config, or disk secret lookup. A trusted embedding
/// supplies its resolver through ForegroundProviderRun::run_with_resolver.
struct UnconfiguredCredentialResolver;

impl CredentialResolver for UnconfiguredCredentialResolver {
    fn resolve(&self, _: &str) -> Result<ResolvedCredential, CredentialError> {
        Err(CredentialError::Unavailable)
    }
}

#[derive(Clone)]
enum CliCredentialResolver {
    Unconfigured,
    Environment,
}

impl CredentialResolver for CliCredentialResolver {
    fn resolve(&self, auth_ref: &str) -> Result<ResolvedCredential, CredentialError> {
        match self {
            Self::Unconfigured => UnconfiguredCredentialResolver.resolve(auth_ref),
            Self::Environment => EnvironmentCredentialResolver.resolve(auth_ref),
        }
    }
}

#[cfg(test)]
mod empty_sum_cli_tests {
    use super::{empty_sum_args, EmptySumMode};

    #[test]
    fn leading_mode_preserves_key_and_remaining_arguments() {
        for (flag, expected, key) in [
            (None, EmptySumMode::Published, "publication"),
            (Some("--baseline"), EmptySumMode::Baseline, "publication"),
            (Some("--reproduce"), EmptySumMode::Reproduce, "task"),
        ] {
            let tail = ["config", key, "/workspace", "verify", "digest", "reject"];
            let args = flag.into_iter().chain(tail).map(String::from);
            let (mode, rest) = empty_sum_args(args, "invalid").unwrap();
            assert_eq!(mode, expected);
            assert_eq!(rest.as_slice(), tail);
        }
    }

    #[test]
    fn rejects_mixed_repeated_and_misplaced_modes() {
        for flag in ["--baseline", "--reproduce"] {
            for first in ["--baseline", "--reproduce", "config"] {
                let args = [first, flag, "key", "/workspace"]
                    .into_iter()
                    .map(String::from);
                assert_eq!(empty_sum_args(args, "invalid").unwrap_err(), "invalid");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pair_rejects_both_modes() {
        let pair = ["config", "pub", "/workspace", "before", "after", "digest"];
        let parse =
            |args: [&str; 6]| super::empty_sum_pair_args(args.into_iter().map(String::from));
        assert_eq!(parse(pair).unwrap(), pair);
        for flag in ["--baseline", "--reproduce"] {
            for index in 0..pair.len() {
                let mut args = pair;
                args[index] = flag;
                assert!(parse(args).is_none());
            }
        }
    }
}
