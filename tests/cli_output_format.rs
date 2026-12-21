use std::io::{self, Write};

use steerbox::stream_reporter::{
    NextAction, ProgressDetails, ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject,
    StreamReporter,
};

fn event() -> ProgressEvent {
    ProgressEvent {
        subject: ProgressSubject::Tool,
        subject_id: "tool-1".into(),
        status: ProgressStatus::Progress,
        summary: Some("visible".into()),
        progress: Some((1, 2)),
    }
}

fn details() -> ProgressDetails {
    ProgressDetails {
        elapsed_ms: Some(120),
        steps: Some((1, 4)),
        next: Some(NextAction::Verify),
        reference: Some(7),
    }
}

fn render(
    tty: bool,
    columns: Option<&str>,
    event: ProgressEvent,
    facts: ProgressDetails,
) -> String {
    let mut output = Vec::new();
    let mut reporter = StreamReporter::new(&mut output);
    reporter.set_layout(tty, columns);
    reporter.report_with_details(event, facts).unwrap();
    String::from_utf8(output).unwrap()
}

const NARROW: &str = "tool tool-1 progress [1/2]\n";
const WIDE: &str =
    "tool tool-1 progress [1/2] elapsed_ms=120 steps=1/4 next=verify ref=r7 - visible\n";
const PIPE: &str = "tool tool-1 progress [1/2] - visible\n";

#[test]
fn terminal_contract_drops_whole_fields_and_keeps_the_status() {
    for (width, expected) in [
        ("1", "progress\n"),
        ("12", "progress\n"),
        ("13", "tool progress\n"),
        ("16", "tool progress\n"),
        ("19", "tool progress\n"),
        ("20", "tool tool-1 progress\n"),
        ("24", "tool tool-1 progress\n"),
        ("25", "tool tool-1 progress\n"),
        ("26", NARROW),
        ("40", NARROW),
        ("79", NARROW),
        ("80", WIDE),
        ("120", WIDE),
        ("160", WIDE),
    ] {
        assert_eq!(
            render(true, Some(width), event(), details()),
            expected,
            "{width}"
        );
    }
}

#[test]
fn unknown_zero_malformed_and_overflowing_widths_use_forty_columns() {
    let mut exact = event();
    exact.subject_id = "step-1:read_file".into();
    exact.progress = Some((123, 456));
    let mut over = exact.clone();
    over.progress = Some((123, 4567));
    for hint in [
        None,
        Some(""),
        Some("0"),
        Some("-1"),
        Some("+80"),
        Some(" 80"),
        Some("80\n"),
        Some("80.0"),
        Some("80x24"),
        Some("999999999999999999999999999999"),
    ] {
        assert_eq!(render(true, hint, event(), details()), NARROW, "{hint:?}");
        assert_eq!(
            render(true, hint, exact.clone(), details()),
            "tool step-1:read_file progress [123/456]\n"
        );
        assert_eq!(
            render(true, hint, over.clone(), details()),
            "tool step-1:read_file progress\n"
        );
    }
}

#[test]
fn noninteractive_is_byte_compatible_and_ignores_width_and_projection() {
    let mut output = Vec::new();
    StreamReporter::new(&mut output).report(event()).unwrap();
    assert_eq!(output, PIPE.as_bytes());
    for hint in [
        None,
        Some("1"),
        Some("40"),
        Some("80"),
        Some("160"),
        Some("invalid"),
    ] {
        assert_eq!(render(false, hint, event(), details()), PIPE);
    }
}

#[test]
fn wide_stops_at_first_overflow_and_caps_at_120_without_padding() {
    let mut long = event();
    long.subject_id = "step-1:loop:2:verification:markdown_link_check".into();
    let core = "tool step-1:loop:2:verification:markdown_link_check progress [1/2]";
    for (width, suffix) in [
        ("80", ""),
        ("81", " elapsed_ms=120"),
        ("119", " elapsed_ms=120 steps=1/4 next=verify ref=r7"),
        (
            "120",
            " elapsed_ms=120 steps=1/4 next=verify ref=r7 - visible",
        ),
        (
            "160",
            " elapsed_ms=120 steps=1/4 next=verify ref=r7 - visible",
        ),
    ] {
        assert_eq!(
            render(true, Some(width), long.clone(), details()),
            format!("{core}{suffix}\n")
        );
    }
    let mut facts = details();
    facts.reference = Some(77);
    assert_eq!(
        render(true, Some("160"), long.clone(), facts),
        format!("{core} elapsed_ms=120 steps=1/4 next=verify ref=r77\n")
    );
    long.progress = Some((u32::MAX, u32::MAX));
    assert_eq!(
        render(true, Some("80"), long, details()),
        "tool step-1:loop:2:verification:markdown_link_check progress\n"
    );
}

#[test]
fn each_event_uses_its_own_layout_and_facts_and_flushes_once() {
    #[derive(Default)]
    struct Capture(Vec<u8>, Vec<usize>);
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.1.push(self.0.len());
            Ok(())
        }
    }
    let mut capture = Capture::default();
    let mut reporter = StreamReporter::new(&mut capture);
    reporter.set_layout(true, Some("160"));
    reporter.report_with_details(event(), details()).unwrap();
    reporter.set_layout(true, Some("40"));
    reporter.report(event()).unwrap();
    reporter.set_layout(true, Some("80"));
    reporter.report(event()).unwrap();
    let mut sparse = event();
    sparse.progress = None;
    sparse.summary = None;
    reporter
        .report_with_details(
            sparse,
            ProgressDetails {
                steps: Some((0, 4)),
                ..Default::default()
            },
        )
        .unwrap();
    let expected = format!("{WIDE}{NARROW}{PIPE}tool tool-1 progress steps=0/4\n");
    assert_eq!(capture.0, expected.as_bytes());
    let second = WIDE.len() + NARROW.len();
    assert_eq!(
        capture.1,
        [WIDE.len(), second, second + PIPE.len(), expected.len()]
    );
}

#[test]
fn invalid_counts_are_rejected_even_when_hidden() {
    for (tty, width) in [(true, "1"), (true, "80"), (false, "40")] {
        let mut output = Vec::new();
        let mut reporter = StreamReporter::new(&mut output);
        reporter.set_layout(tty, Some(width));
        let mut bad = event();
        bad.progress = Some((2, 1));
        let mut facts = details();
        facts.steps = Some((5, 4));
        for (event, details) in [(bad, details()), (event(), facts)] {
            let error = reporter.report_with_details(event, details).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(output.is_empty());
    }
}

#[test]
fn redact_before_layout_and_never_expand_bounded_markdown() {
    let mut private = event();
    private.subject_id = "env:PRIVATE\n\x1b[2J".into();
    private.summary = Some("private\r\n\u{9a8c}e\u{301}".into());
    for (tty, width, expected) in [
        (true, "40", "tool [REDACTED] progress [1/2]\n"),
        (true, "80", "tool [REDACTED] progress [1/2] - [REDACTED]\n"),
        (false, "1", "tool [REDACTED] progress [1/2] - [REDACTED]\n"),
    ] {
        assert_eq!(
            render(
                tty,
                Some(width),
                private.clone(),
                ProgressDetails::default()
            ),
            expected
        );
    }
    private.subject_id = "bounded-markdown".into();
    for (tty, width) in [(true, "1"), (true, "40"), (true, "160"), (false, "80")] {
        assert_eq!(
            render(tty, Some(width), private.clone(), details()),
            "tool bounded-markdown progress\n"
        );
    }
}
