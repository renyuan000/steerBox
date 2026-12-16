mod models;

use std::io::{self, Write};
use std::path::Path;
use steerbox::recovery_input::cold_start::{inspect, reference};

pub(super) fn run(
    mut args: impl Iterator<Item = String>,
) -> Result<(), Box<dyn std::error::Error>> {
    const INVALID: &str = "invalid recovery report arguments";
    let path = args
        .next()
        .filter(|p| !p.is_empty() && !p.starts_with('-'))
        .ok_or(INVALID)?;
    let timeout = match args.next().as_deref() {
        None => 60_000,
        Some("--heartbeat-timeout-ms") => args
            .next()
            .filter(|arg| arg.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|arg| arg.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .ok_or(INVALID)?,
        _ => return Err(INVALID.into()),
    };
    if args.next().is_some() {
        return Err(INVALID.into());
    }
    let (report, review) = inspect(Path::new(&path), timeout, models::summarize)?;
    writeln!(io::stdout().lock(), "{report}").map_err(|_| "recovery report output failed")?;
    if review {
        return Err(Box::new(crate::recovery_inspect_cli::FindingsReported));
    }
    Ok(())
}
