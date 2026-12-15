use serde_json::json;
use std::time::{Duration, Instant};
use steerbox::domain::EventEnvelope;
use steerbox::execution_query::ExecutionQuery;

#[test]
fn detached_history_scan() {
    let large = std::env::var("STEERBOX_QUERY_PERF").as_deref() == Ok("1");
    let rows = if large { 10_000 } else { 100 };
    for loops in [1, rows / 10] {
        let history: Vec<_> = (0..rows)
            .map(|i| {
                let id = format!("run-{}", i % loops);
                let mut event = EventEnvelope::new(
                    "loop_run",
                    format!("event-{i}"),
                    if i < loops {
                        "loop_started"
                    } else {
                        "observation"
                    },
                    &id,
                    "history",
                    json!({"goal_id":"goal","task_run_id":id}),
                )
                .unwrap();
                event.sequence_no = Some(i as u64 + 1);
                event
            })
            .collect();
        let mut build = [Duration::ZERO; 7];
        let mut list = build;
        let mut page = build;
        for i in 0..build.len() {
            let start = Instant::now();
            let query = ExecutionQuery::from_events(&history).unwrap();
            build[i] = start.elapsed();
            let start = Instant::now();
            let records = query.list();
            list[i] = start.elapsed();
            assert_eq!(records.len(), loops);
            assert!(records.iter().all(|r| r.event_count == rows / loops));
            let start = Instant::now();
            let tail = query.events_page("run-0", rows / loops - 5, 5).unwrap();
            page[i] = start.elapsed();
            assert_eq!(tail.total, rows / loops);
            assert_eq!(tail.events.len(), 5);
            assert_eq!(tail.events[4].event_id, format!("event-{}", rows - loops));
            assert!(!tail.has_more);
        }
        build.sort_unstable();
        list.sort_unstable();
        page.sort_unstable();
        eprintln!(
            "rows={rows} loops={loops} samples=7 median build={:?} list={:?} page={:?}",
            build[3], list[3], page[3]
        );
    }
}
