//! Optional in-process stdin bridge for foreground provider commands.

use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use steerbox::event_log::EventLog;
use steerbox::user_command_inbox::{
    CommandPollResult, CommandPoller, NonBlockingCommandReader, UserCommand, UserCommandInbox,
    UserCommandInboxError,
};

pub(crate) fn start_stdin_bridge(
    inbox: UserCommandInbox,
    cancel: UserCommand,
    events_path: impl Into<std::path::PathBuf>,
) -> Result<StdinCommandBridge, String> {
    #[cfg(unix)]
    {
        let reader = steerbox::user_command_inbox::UnixCommandReader::stdin()
            .map_err(|_| "stdin command reader unavailable".to_string())?;
        StdinCommandBridge::start(reader, inbox, cancel, events_path).map_err(str::to_string)
    }
    #[cfg(not(unix))]
    {
        let _ = (inbox, cancel, events_path);
        Err("stdin command bridge is not supported on this platform".into())
    }
}

pub(crate) struct StdinCommandBridge {
    stop: Arc<AtomicBool>,
    fatal: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StdinCommandBridge {
    /// Perform one synchronous poll before the provider can start. A pre-queued
    /// command is therefore visible before the first model dispatch, while
    /// reader errors on that first poll fail closed before any execution.
    pub(crate) fn start<R: NonBlockingCommandReader + Send + 'static>(
        reader: R,
        inbox: UserCommandInbox,
        cancel: UserCommand,
        events_path: impl Into<std::path::PathBuf>,
    ) -> Result<Self, &'static str> {
        let events_path = events_path.into();
        let stop = Arc::new(AtomicBool::new(false));
        let fatal = Arc::new(AtomicBool::new(false));
        let mut poller = CommandPoller::new(reader);
        match poller.poll() {
            Ok(CommandPollResult::Command(command)) => {
                if !submit_command(&inbox, command) {
                    return Err("stdin command bridge failed");
                }
            }
            Ok(CommandPollResult::NoInput) => {}
            Ok(CommandPollResult::Eof) => {
                return Ok(Self {
                    stop,
                    fatal,
                    handle: None,
                })
            }
            Err(UserCommandInboxError::InvalidJson { .. }) => {
                eprintln!("steerbox: stdin command rejected");
            }
            Err(UserCommandInboxError::InputLineTooLong { .. })
            | Err(UserCommandInboxError::PartialLineAtEof)
            | Err(UserCommandInboxError::Io { .. }) => {
                eprintln!("steerbox: stdin command rejected");
                return Err("stdin command bridge failed");
            }
            Err(_) => eprintln!("steerbox: stdin command rejected"),
        }

        let worker_stop = Arc::clone(&stop);
        let worker_fatal = Arc::clone(&fatal);
        let handle = thread::Builder::new()
            .name("steerbox-stdin".into())
            .spawn(move || loop {
                if worker_stop.load(Ordering::Relaxed) {
                    break;
                }
                match poller.poll() {
                    Ok(CommandPollResult::Command(command)) => {
                        if !submit_command(&inbox, command) {
                            request_cancel(&inbox, &cancel, &worker_fatal, &events_path);
                            break;
                        }
                    }
                    Ok(CommandPollResult::NoInput) => thread::sleep(Duration::from_millis(10)),
                    Ok(CommandPollResult::Eof) => break,
                    Err(UserCommandInboxError::InvalidJson { .. }) => {
                        eprintln!("steerbox: stdin command rejected");
                    }
                    Err(UserCommandInboxError::InputLineTooLong { .. })
                    | Err(UserCommandInboxError::PartialLineAtEof)
                    | Err(UserCommandInboxError::Io { .. }) => {
                        eprintln!("steerbox: stdin command rejected");
                        request_cancel(&inbox, &cancel, &worker_fatal, &events_path);
                        break;
                    }
                    Err(_) => eprintln!("steerbox: stdin command rejected"),
                }
            })
            .map_err(|_| "stdin command bridge thread failed")?;
        Ok(Self {
            stop,
            fatal,
            handle: Some(handle),
        })
    }

    pub(crate) fn finish(mut self) -> Result<(), &'static str> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle
                .join()
                .map_err(|_| "stdin command bridge thread failed")?;
        }
        if self.fatal.load(Ordering::Relaxed) {
            Err("stdin command bridge failed")
        } else {
            Ok(())
        }
    }
}

impl Drop for StdinCommandBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn submit_command(inbox: &UserCommandInbox, command: UserCommand) -> bool {
    match inbox.submit(command) {
        Ok(entry) => {
            eprintln!("steerbox: stdin command accepted status={:?}", entry.status);
            true
        }
        Err(UserCommandInboxError::Io { .. }) => {
            eprintln!("steerbox: stdin command rejected");
            false
        }
        Err(_) => {
            eprintln!("steerbox: stdin command rejected");
            true
        }
    }
}

fn request_cancel(
    inbox: &UserCommandInbox,
    cancel: &UserCommand,
    fatal: &AtomicBool,
    events_path: &Path,
) {
    fatal.store(true, Ordering::Relaxed);
    if loop_started(events_path, &cancel.loop_run_id) {
        let mut cancel = cancel.clone();
        cancel.requested_at = chrono::Utc::now().to_rfc3339();
        let _ = inbox.submit(cancel);
        eprintln!("steerbox: stdin command reader failed; cancellation requested");
    } else {
        eprintln!("steerbox: stdin command reader failed; no started loop to cancel");
    }
}

fn loop_started(path: &Path, loop_run_id: &str) -> bool {
    EventLog::read_existing(path)
        .map(|events| {
            events.iter().any(|event| {
                event.event_type == "loop_started"
                    && event.loop_run_id.as_deref() == Some(loop_run_id)
            })
        })
        .unwrap_or(false)
}
