use std::io::{self, IsTerminal, Write};

use crate::provider_adapter::ProviderStreamEvent;

/// The runtime object whose progress is being reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressSubject {
    Step,
    Tool,
    Model,
    Action,
    Loop,
}

impl ProgressSubject {
    fn label(self) -> &'static str {
        match self {
            Self::Step => "step",
            Self::Tool => "tool",
            Self::Model => "model",
            Self::Action => "action",
            Self::Loop => "loop",
        }
    }
}

/// A safe, user-visible lifecycle state. It deliberately has no payload field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressStatus {
    Started,
    Progress,
    Completed,
    Failed,
    Paused,
    Resumed,
    Cancelled,
}

impl ProgressStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Progress => "progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Paused => "paused",
            Self::Resumed => "resumed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A compact event for progress sinks. IDs and summaries are untrusted;
/// StreamReporter only displays public lifecycle labels and structured counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressEvent {
    pub subject: ProgressSubject,
    pub subject_id: String,
    pub status: ProgressStatus,
    pub summary: Option<String>,
    pub progress: Option<(u32, u32)>,
}

/// Output boundary used by the runtime and replaceable by a CLI, TUI, API, or test sink.
pub trait ProgressSink {
    fn report(&mut self, event: ProgressEvent) -> io::Result<()>;

    /// Sinks without a details view still receive the original event.
    fn report_with_details(
        &mut self,
        event: ProgressEvent,
        _details: ProgressDetails,
    ) -> io::Result<()> {
        self.report(event)
    }

    /// Advisory only: no untrusted model strings and no effect on call settlement.
    fn reported_model_differs(&mut self) {}
}

/// Incremental, non-token provider stream lifecycle bridge.
///
/// This state machine accepts already parsed provider events one at a time so a
/// transport can report progress before the complete response is available.
/// It deliberately emits only lifecycle text and cumulative character counts;
/// provider delta contents, token counts, and finish details never reach the
/// progress sink. It does not implement network I/O or claim that a transport
/// is capable of live streaming.
pub struct ProviderStreamLifecycle<'a, S: ProgressSink + ?Sized> {
    sink: &'a mut S,
    model_id: String,
    request_id: Option<String>,
    cumulative_chars: u32,
    saw_delta: bool,
    completed: bool,
}

impl<'a, S: ProgressSink + ?Sized> ProviderStreamLifecycle<'a, S> {
    pub fn new(sink: &'a mut S, model_id: &str) -> io::Result<Self> {
        if model_id.trim().is_empty() {
            return Err(stream_contract_error("provider stream model id is empty"));
        }
        sink.report(ProgressEvent {
            subject: ProgressSubject::Model,
            subject_id: model_id.to_owned(),
            status: ProgressStatus::Started,
            summary: Some("model stream started".into()),
            progress: None,
        })?;
        Ok(Self {
            sink,
            model_id: model_id.to_owned(),
            request_id: None,
            cumulative_chars: 0,
            saw_delta: false,
            completed: false,
        })
    }

    pub fn accept(&mut self, event: ProviderStreamEvent) -> io::Result<()> {
        if self.completed {
            return Err(stream_contract_error(
                "provider stream event arrived after completed event",
            ));
        }
        match event {
            ProviderStreamEvent::Delta {
                request_id,
                model,
                text,
            } => {
                self.validate_identity(&request_id, &model)?;
                let delta_chars = text.chars().count().try_into().map_err(|_| {
                    stream_contract_error("provider stream delta character count overflow")
                })?;
                let cumulative_chars =
                    self.cumulative_chars
                        .checked_add(delta_chars)
                        .ok_or_else(|| {
                            stream_contract_error("provider stream character count overflow")
                        })?;
                let result = self.sink.report(ProgressEvent {
                    subject: ProgressSubject::Model,
                    subject_id: self.model_id.clone(),
                    status: ProgressStatus::Progress,
                    summary: Some(format!(
                        "model stream received {} characters",
                        cumulative_chars
                    )),
                    progress: None,
                });
                result?;
                self.request_id = Some(request_id);
                self.cumulative_chars = cumulative_chars;
                self.saw_delta = true;
                Ok(())
            }
            ProviderStreamEvent::Completed {
                request_id, model, ..
            } => {
                self.validate_identity(&request_id, &model)?;
                if !self.saw_delta {
                    return Err(stream_contract_error(
                        "provider stream has no delta before completed event",
                    ));
                }
                self.sink.report(ProgressEvent {
                    subject: ProgressSubject::Model,
                    subject_id: self.model_id.clone(),
                    status: ProgressStatus::Completed,
                    summary: Some(format!(
                        "model stream completed ({} characters)",
                        self.cumulative_chars
                    )),
                    progress: None,
                })?;
                self.completed = true;
                Ok(())
            }
        }
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if self.completed {
            Ok(())
        } else {
            Err(stream_contract_error(
                "provider stream has no completed event",
            ))
        }
    }

    fn validate_identity(&self, request_id: &str, model: &str) -> io::Result<()> {
        if request_id.trim().is_empty() || model.trim().is_empty() {
            return Err(stream_contract_error(
                "provider stream event identity fields must be non-empty",
            ));
        }
        if model != self.model_id {
            return Err(stream_contract_error(
                "provider stream event identity does not match",
            ));
        }
        if let Some(expected_request_id) = self.request_id.as_deref() {
            if request_id != expected_request_id {
                return Err(stream_contract_error(
                    "provider stream event identity does not match",
                ));
            }
        }
        Ok(())
    }
}

/// Bridge a validated provider stream into safe, user-visible lifecycle
/// events. Delta payloads are intentionally reduced to cumulative character
/// counts; the provider text and token counts never enter the progress sink.
pub fn report_provider_stream<S: ProgressSink + ?Sized>(
    sink: &mut S,
    model_id: &str,
    events: &[ProviderStreamEvent],
) -> io::Result<()> {
    validate_provider_stream(events)?;
    if model_id.trim().is_empty() {
        return Err(stream_contract_error("provider stream model id is empty"));
    }

    sink.report(ProgressEvent {
        subject: ProgressSubject::Model,
        subject_id: model_id.to_owned(),
        status: ProgressStatus::Started,
        summary: Some("model stream started".into()),
        progress: None,
    })?;

    let mut cumulative_chars = 0u32;
    for event in events {
        let ProviderStreamEvent::Delta { text, .. } = event else {
            continue;
        };
        cumulative_chars = cumulative_chars
            .checked_add(text.chars().count().try_into().map_err(|_| {
                stream_contract_error("provider stream delta character count overflow")
            })?)
            .ok_or_else(|| stream_contract_error("provider stream character count overflow"))?;
        sink.report(ProgressEvent {
            subject: ProgressSubject::Model,
            subject_id: model_id.to_owned(),
            status: ProgressStatus::Progress,
            summary: Some(format!(
                "model stream received {cumulative_chars} characters"
            )),
            progress: None,
        })?;
    }

    sink.report(ProgressEvent {
        subject: ProgressSubject::Model,
        subject_id: model_id.to_owned(),
        status: ProgressStatus::Completed,
        summary: Some(format!(
            "model stream completed ({cumulative_chars} characters)"
        )),
        progress: None,
    })
}

fn validate_provider_stream(events: &[ProviderStreamEvent]) -> io::Result<()> {
    if events.is_empty() {
        return Err(stream_contract_error("provider stream contains no events"));
    }
    let Some(completed_index) = events
        .iter()
        .position(|event| matches!(event, ProviderStreamEvent::Completed { .. }))
    else {
        return Err(stream_contract_error(
            "provider stream has no completed event",
        ));
    };
    if completed_index != events.len() - 1 {
        return Err(stream_contract_error(
            "provider stream completed event must be last",
        ));
    }
    if !events[..completed_index]
        .iter()
        .any(|event| matches!(event, ProviderStreamEvent::Delta { .. }))
    {
        return Err(stream_contract_error(
            "provider stream has no delta before completed event",
        ));
    }
    let (expected_request_id, expected_model) = match &events[0] {
        ProviderStreamEvent::Delta {
            request_id, model, ..
        }
        | ProviderStreamEvent::Completed {
            request_id, model, ..
        } => (request_id, model),
    };
    if expected_request_id.trim().is_empty() || expected_model.trim().is_empty() {
        return Err(stream_contract_error(
            "provider stream event identity fields must be non-empty",
        ));
    }
    for event in events {
        let (request_id, model) = match event {
            ProviderStreamEvent::Delta {
                request_id, model, ..
            }
            | ProviderStreamEvent::Completed {
                request_id, model, ..
            } => (request_id, model),
        };
        if request_id != expected_request_id || model != expected_model {
            return Err(stream_contract_error(
                "provider stream event identity does not match",
            ));
        }
    }
    Ok(())
}

fn stream_contract_error(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Optional facts supplied by the caller for this event only.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProgressDetails {
    pub elapsed_ms: Option<u64>,
    pub steps: Option<(u32, u32)>,
    pub next: Option<NextAction>,
    /// Number of an existing public reference, rendered as rN.
    pub reference: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
pub enum NextAction {
    Verify,
}

#[derive(Clone, Copy)]
enum Layout {
    NonInteractive,
    Terminal,
    Fixed(usize),
}

impl Layout {
    fn width(self) -> Option<usize> {
        match self {
            Self::NonInteractive => None,
            Self::Terminal => Some(columns(std::env::var("COLUMNS").ok().as_deref())),
            Self::Fixed(width) => Some(width),
        }
    }
}

fn columns(hint: Option<&str>) -> usize {
    hint.filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(40)
        .min(120) as usize
}

/// A synchronous, single-line reporter. Generic writers default to the
/// noninteractive format, independent of the host process's terminal.
pub struct StreamReporter<W: Write> {
    writer: W,
    enabled: bool,
    layout: Layout,
}

impl StreamReporter<io::Stdout> {
    /// Only terminal stdout consults COLUMNS, once per visible event.
    pub fn stdout() -> Self {
        let stdout = io::stdout();
        let terminal = stdout.is_terminal();
        let mut reporter = Self::new(stdout);
        if terminal {
            reporter.layout = Layout::Terminal;
        }
        reporter
    }
}

impl<W: Write> StreamReporter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            enabled: true,
            layout: Layout::NonInteractive,
        }
    }

    /// Override the output target for subsequent events without changing the environment.
    pub fn set_layout(&mut self, is_terminal: bool, columns_hint: Option<&str>) {
        self.layout = if is_terminal {
            Layout::Fixed(columns(columns_hint))
        } else {
            Layout::NonInteractive
        };
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn started(
        &mut self,
        subject: ProgressSubject,
        subject_id: &str,
        summary: Option<&str>,
        progress: Option<(u32, u32)>,
    ) -> io::Result<()> {
        self.report_event(
            subject,
            subject_id,
            ProgressStatus::Started,
            summary,
            progress,
        )
    }

    pub fn completed(
        &mut self,
        subject: ProgressSubject,
        subject_id: &str,
        summary: Option<&str>,
        progress: Option<(u32, u32)>,
    ) -> io::Result<()> {
        self.report_event(
            subject,
            subject_id,
            ProgressStatus::Completed,
            summary,
            progress,
        )
    }

    pub fn progress(
        &mut self,
        subject: ProgressSubject,
        subject_id: &str,
        summary: Option<&str>,
        progress: (u32, u32),
    ) -> io::Result<()> {
        self.report_event(
            subject,
            subject_id,
            ProgressStatus::Progress,
            summary,
            Some(progress),
        )
    }

    pub fn failed(
        &mut self,
        subject: ProgressSubject,
        subject_id: &str,
        summary: Option<&str>,
        progress: Option<(u32, u32)>,
    ) -> io::Result<()> {
        self.report_event(
            subject,
            subject_id,
            ProgressStatus::Failed,
            summary,
            progress,
        )
    }

    pub fn paused(
        &mut self,
        subject: ProgressSubject,
        subject_id: &str,
        summary: Option<&str>,
        progress: Option<(u32, u32)>,
    ) -> io::Result<()> {
        self.report_event(
            subject,
            subject_id,
            ProgressStatus::Paused,
            summary,
            progress,
        )
    }

    pub fn resumed(
        &mut self,
        subject: ProgressSubject,
        subject_id: &str,
        summary: Option<&str>,
        progress: Option<(u32, u32)>,
    ) -> io::Result<()> {
        self.report_event(
            subject,
            subject_id,
            ProgressStatus::Resumed,
            summary,
            progress,
        )
    }

    pub fn cancelled(
        &mut self,
        subject: ProgressSubject,
        subject_id: &str,
        summary: Option<&str>,
        progress: Option<(u32, u32)>,
    ) -> io::Result<()> {
        self.report_event(
            subject,
            subject_id,
            ProgressStatus::Cancelled,
            summary,
            progress,
        )
    }

    fn report_event(
        &mut self,
        subject: ProgressSubject,
        subject_id: &str,
        status: ProgressStatus,
        summary: Option<&str>,
        progress: Option<(u32, u32)>,
    ) -> io::Result<()> {
        if let Some((current, total)) = progress {
            if current > total {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "progress current value must not exceed total",
                ));
            }
        }
        self.report(ProgressEvent {
            subject,
            subject_id: subject_id.to_owned(),
            status,
            summary: summary.map(str::to_owned),
            progress,
        })
    }

    /// Render only facts from this event. Extra projection fields are wide-TTY only.
    pub fn report_with_details(
        &mut self,
        event: ProgressEvent,
        details: ProgressDetails,
    ) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        for (current, total) in event.progress.into_iter().chain(details.steps) {
            if current > total {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "progress current value must not exceed total",
                ));
            }
        }
        let mut line = progress_line(&event, details, self.layout.width());
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()
    }
}

impl<W: Write> ProgressSink for StreamReporter<W> {
    fn report(&mut self, event: ProgressEvent) -> io::Result<()> {
        self.report_with_details(event, ProgressDetails::default())
    }

    fn report_with_details(
        &mut self,
        event: ProgressEvent,
        details: ProgressDetails,
    ) -> io::Result<()> {
        StreamReporter::report_with_details(self, event, details)
    }
}

fn progress_line(event: &ProgressEvent, details: ProgressDetails, width: Option<usize>) -> String {
    let subject = event.subject.label();
    let id = public_id(event.subject, &event.subject_id);
    let status = event.status.label();
    let mut line = format!("{subject} {id} {status}");
    if id == "bounded-markdown" {
        return line;
    }

    // All public fields are printable ASCII after filtering, so bytes equal
    // display columns. Drop whole fields, never truncate a label or count.
    let limit = width.unwrap_or(usize::MAX);
    if line.len() > limit {
        let short = format!("{subject} {status}");
        return if short.len() <= limit {
            short
        } else {
            status.to_owned()
        };
    }
    let mut append = |field: &str| {
        if line.len() + 1 + field.len() > limit {
            return false;
        }
        line.push(' ');
        line.push_str(field);
        true
    };
    if let Some((current, total)) = event.progress {
        if !append(&format!("[{current}/{total}]")) {
            return line;
        }
    }
    if let Some(width) = width {
        if width < 80 {
            return line;
        }
        if let Some(ms) = details.elapsed_ms {
            if !append(&format!("elapsed_ms={ms}")) {
                return line;
            }
        }
        if let Some((used, max)) = details.steps {
            if !append(&format!("steps={used}/{max}")) {
                return line;
            }
        }
        if let Some(NextAction::Verify) = details.next {
            if !append("next=verify") {
                return line;
            }
        }
        if let Some(reference) = details.reference {
            if !append(&format!("ref=r{reference}")) {
                return line;
            }
        }
    }
    if let Some(summary) = event.summary.as_deref().and_then(sanitize_summary) {
        append(&format!("- {summary}"));
    }
    line
}

const REDACTED: &str = "[REDACTED]";

/// Render only public aliases, numbered subjects and built-in tool labels.
/// Use the same boundary for progress and final text, never for audit identity.
pub fn public_id(subject: ProgressSubject, id: &str) -> &str {
    use ProgressSubject::*;
    let public = match (subject, id) {
        (_, "bounded-markdown") | (Model, "local-fixture" | "provider-model") => true,
        (Loop, "loop-cli" | "loop-fixture" | "loop-fixture-decision" | "loop-readonly") => true,
        (Step, _) => public_step(id),
        (Tool, _) if id.contains(':') => id.rsplit_once(':').is_some_and(|(step, tool)| {
            public_step(step.strip_suffix(":verification").unwrap_or(step))
                && matches!(
                    tool,
                    "read_file"
                        | "git_status"
                        | "git_diff"
                        | "rg_fixed"
                        | "markdown_link_check"
                        | "file_write_verification"
                        | "workspace_write"
                )
        }),
        _ => id
            .split_once('-')
            .is_some_and(|(label, n)| label == subject.label() && ordinal(n)),
    };
    if public {
        id
    } else {
        REDACTED
    }
}

fn public_step(id: &str) -> bool {
    let Some(step) = id.strip_prefix("step-") else {
        return false;
    };
    match step.split_once(":loop:") {
        Some((first, next)) => ordinal(first) && ordinal(next),
        None => ordinal(step),
    }
}

fn ordinal(value: &str) -> bool {
    value
        .parse::<u16>()
        .is_ok_and(|n| n > 0 && n.to_string() == value)
}

fn sanitize_summary(summary: &str) -> Option<&str> {
    if summary.trim().is_empty() {
        return None;
    }
    // Never copy free text, even after a recognized label or a redacted key.
    // Provider character counts are the only variable part of a public summary.
    let count = summary
        .strip_prefix("model stream received ")
        .and_then(|s| s.strip_suffix(" characters"))
        .or_else(|| {
            summary
                .strip_prefix("model stream completed (")
                .and_then(|s| s.strip_suffix(" characters)"))
        });
    if count.is_some_and(|s| s.parse::<u32>().is_ok_and(|n| n.to_string() == s)) {
        return Some(summary);
    }
    match summary {
        "starting"
        | "running"
        | "continuing"
        | "done"
        | "visible"
        | "response ready"
        | "permission denied"
        | "waiting for approval"
        | "cancelled by user"
        | "read-only check"
        | "loop started"
        | "loop completed"
        | "loop failed"
        | "loop paused"
        | "loop resumed"
        | "loop cancelled"
        | "step started"
        | "step running"
        | "step completed"
        | "step failed"
        | "model started"
        | "model call started"
        | "model call failed"
        | "model audit failed"
        | "model stream started"
        | "model action failed"
        | "action started"
        | "action completed"
        | "action execution failed"
        | "verification failed"
        | "tool started"
        | "tool completed"
        | "tool call started"
        | "tool call completed"
        | "tool call failed"
        | "tool call denied by policy"
        | "workspace mutation started"
        | "workspace mutation failed"
        | "workspace mutation completed"
        | "fixture decision: complete loop"
        | "continue observation; loop remains running"
        | "human intervention required; loop remains running"
        | "bounded resolved loop stopped: request human"
        | "bounded resolved loop stopped: no verified action" => Some(summary),
        _ => {
            // Preserve legacy redaction markers without echoing any supplied key or value.
            let has_key = |key: &str| {
                summary.split_whitespace().any(|word| {
                    word.strip_prefix(key)
                        .is_some_and(|s| s.starts_with(['=', ':']))
                })
            };
            Some(match (has_key("token"), has_key("password")) {
                (true, true) => "token=[REDACTED] password=[REDACTED]",
                (true, false) => "token=[REDACTED]",
                (false, true) => "password=[REDACTED]",
                _ => REDACTED,
            })
        }
    }
}
