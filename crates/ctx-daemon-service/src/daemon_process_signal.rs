use std::{
    ffi::OsStr,
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    time::Duration,
};

use anyhow::{Context, Result};

use crate::{daemon_wakeup::DaemonWakeup, query_service::DaemonLifecycleState};

const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(1);
const FORCED_EXIT_CODE: i32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProcessSignalAction {
    IgnoreDisarmed,
    RequestGracefulShutdown,
    ForceExit,
}

fn classify_process_signal(
    disarmed: &Arc<(Mutex<bool>, Condvar)>,
    signal_received: &AtomicBool,
) -> ProcessSignalAction {
    let (lock, _) = &**disarmed;
    let guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *guard {
        return ProcessSignalAction::IgnoreDisarmed;
    }
    if signal_received.swap(true, Ordering::SeqCst) {
        ProcessSignalAction::ForceExit
    } else {
        ProcessSignalAction::RequestGracefulShutdown
    }
}

fn forced_exit_with_reason(reason: &str) -> ! {
    let _ = writeln!(std::io::stderr(), "ctx daemon: {reason}");
    let _ = std::io::stderr().flush();
    std::process::exit(FORCED_EXIT_CODE);
}

pub(crate) struct DaemonShutdownSignalGuard {
    disarmed: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for DaemonShutdownSignalGuard {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.disarmed;
        let mut disarmed = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *disarmed = true;
        condvar.notify_all();
    }
}

fn wait_for_shutdown_deadline(
    deadline_receiver: mpsc::Receiver<()>,
    disarmed: &Arc<(Mutex<bool>, Condvar)>,
    timeout: Duration,
) -> bool {
    if deadline_receiver.recv().is_err() {
        return false;
    }
    let (lock, condvar) = &**disarmed;
    let guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (guard, _) = condvar
        .wait_timeout_while(guard, timeout, |disarmed| !*disarmed)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    !*guard
}

pub(super) fn install_daemon_shutdown_handlers(
    handle_process_signals: bool,
    finite_worker: bool,
    wakeup: Arc<DaemonWakeup>,
    lifecycle_state: Arc<DaemonLifecycleState>,
) -> Result<DaemonShutdownSignalGuard> {
    let disarmed = Arc::new((Mutex::new(false), Condvar::new()));
    let guard = DaemonShutdownSignalGuard {
        disarmed: Arc::clone(&disarmed),
    };
    let lifeline_enabled = finite_worker
        && std::env::var_os(ctx_daemon_runtime::FINITE_WORKER_LIFELINE_ENV).as_deref()
            == Some(OsStr::new("1"));
    if !handle_process_signals && !lifeline_enabled {
        return Ok(guard);
    }
    let (deadline_sender, deadline_receiver) = mpsc::sync_channel(1);
    let deadline_disarmed = Arc::clone(&disarmed);
    std::thread::Builder::new()
        .name("ctx-daemon-signal-deadline".to_owned())
        .spawn(move || {
            if wait_for_shutdown_deadline(deadline_receiver, &deadline_disarmed, SHUTDOWN_DEADLINE)
            {
                forced_exit_with_reason(&format!(
                    "forced exit after shutdown signal exceeded {}s deadline",
                    SHUTDOWN_DEADLINE.as_secs()
                ));
            }
        })
        .context("start ctx daemon process signal deadline")?;
    if handle_process_signals {
        let signal_received = AtomicBool::new(false);
        let signal_disarmed = Arc::clone(&disarmed);
        let signal_deadline = deadline_sender.clone();
        let signal_wakeup = Arc::clone(&wakeup);
        let signal_lifecycle = Arc::clone(&lifecycle_state);
        // Background daemons can inherit ignored SIGINT. This process owns its
        // signal lifecycle, so install handlers for both SIGINT and SIGTERM.
        ctrlc::set_handler(move || {
            match classify_process_signal(&signal_disarmed, &signal_received) {
                ProcessSignalAction::IgnoreDisarmed => {}
                ProcessSignalAction::ForceExit => {
                    forced_exit_with_reason("forced exit after receiving a second shutdown signal");
                }
                ProcessSignalAction::RequestGracefulShutdown => {
                    let _ = signal_deadline.try_send(());
                    signal_lifecycle.mark_stopping();
                    signal_wakeup.signal_shutdown();
                }
            }
        })
        .context("install ctx daemon process signal handler")?;
    }
    if lifeline_enabled {
        std::thread::Builder::new()
            .name("ctx-finite-worker-lifeline".to_owned())
            .spawn(move || {
                monitor_parent_lifeline(std::io::stdin().lock(), move || {
                    let _ = deadline_sender.try_send(());
                    lifecycle_state.mark_stopping();
                    wakeup.signal_shutdown();
                });
            })
            .context("start ctx finite worker parent-lifeline monitor")?;
    }
    Ok(guard)
}

fn monitor_parent_lifeline(mut reader: impl Read, on_parent_lost: impl FnOnce()) {
    let mut byte = [0_u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(1) if byte[0] == ctx_daemon_runtime::FINITE_WORKER_LIFELINE_DETACH_BYTE => {
                // The owning CLI exited normally; let FiniteCoreWorkerExit
                // govern quiescence and any coalesced successor requests.
                return;
            }
            Ok(0) | Ok(_) => {
                on_parent_lost();
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                on_parent_lost();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_lifeline_detach_byte_does_not_trigger_shutdown() {
        let triggered = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&triggered);
        let data = [ctx_daemon_runtime::FINITE_WORKER_LIFELINE_DETACH_BYTE];
        monitor_parent_lifeline(std::io::Cursor::new(data), move || {
            flag.store(true, Ordering::SeqCst);
        });
        assert!(!triggered.load(Ordering::SeqCst));
    }

    #[test]
    fn parent_lifeline_eof_without_detach_byte_triggers_shutdown() {
        let triggered = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&triggered);
        monitor_parent_lifeline(std::io::Cursor::new(Vec::<u8>::new()), move || {
            flag.store(true, Ordering::SeqCst);
        });
        assert!(triggered.load(Ordering::SeqCst));
    }

    #[test]
    fn parent_lifeline_unexpected_byte_triggers_shutdown() {
        let triggered = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&triggered);
        let data = [ctx_daemon_runtime::FINITE_WORKER_LIFELINE_DETACH_BYTE];
        assert_ne!(data[0], b'X');
        monitor_parent_lifeline(std::io::Cursor::new(*b"X"), move || {
            flag.store(true, Ordering::SeqCst);
        });
        assert!(triggered.load(Ordering::SeqCst));
    }

    #[test]
    fn shutdown_deadline_disarms_cleanly_before_timeout() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let disarmed = Arc::new((Mutex::new(false), Condvar::new()));
        let guard = DaemonShutdownSignalGuard {
            disarmed: Arc::clone(&disarmed),
        };
        let worker_disarmed = Arc::clone(&disarmed);
        let worker = std::thread::spawn(move || {
            wait_for_shutdown_deadline(receiver, &worker_disarmed, Duration::from_secs(10))
        });
        sender.send(()).unwrap();
        drop(guard);
        assert!(
            !worker.join().unwrap(),
            "disarming the guard must cancel the forced-exit deadline"
        );
    }

    #[test]
    fn shutdown_deadline_fires_when_not_disarmed() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let disarmed = Arc::new((Mutex::new(false), Condvar::new()));
        let _guard = DaemonShutdownSignalGuard {
            disarmed: Arc::clone(&disarmed),
        };
        sender.send(()).unwrap();
        assert!(
            wait_for_shutdown_deadline(receiver, &disarmed, Duration::from_millis(20)),
            "unarmed guard must trigger forced exit after deadline"
        );
    }

    #[test]
    fn signal_after_disarm_is_ignored_without_forced_exit() {
        let disarmed = Arc::new((Mutex::new(false), Condvar::new()));
        let signal_received = AtomicBool::new(false);
        let guard = DaemonShutdownSignalGuard {
            disarmed: Arc::clone(&disarmed),
        };
        assert_eq!(
            classify_process_signal(&disarmed, &signal_received),
            ProcessSignalAction::RequestGracefulShutdown
        );
        drop(guard);
        assert_eq!(
            classify_process_signal(&disarmed, &signal_received),
            ProcessSignalAction::IgnoreDisarmed,
            "a second signal after disarm must not force-exit mid-handoff"
        );

        let fresh_disarmed = Arc::new((Mutex::new(false), Condvar::new()));
        let fresh_received = AtomicBool::new(false);
        drop(DaemonShutdownSignalGuard {
            disarmed: Arc::clone(&fresh_disarmed),
        });
        assert_eq!(
            classify_process_signal(&fresh_disarmed, &fresh_received),
            ProcessSignalAction::IgnoreDisarmed
        );
        assert_eq!(
            classify_process_signal(&fresh_disarmed, &fresh_received),
            ProcessSignalAction::IgnoreDisarmed
        );
    }

    #[test]
    fn second_signal_while_armed_requests_forced_exit() {
        let disarmed = Arc::new((Mutex::new(false), Condvar::new()));
        let signal_received = AtomicBool::new(false);
        let _guard = DaemonShutdownSignalGuard {
            disarmed: Arc::clone(&disarmed),
        };
        assert_eq!(
            classify_process_signal(&disarmed, &signal_received),
            ProcessSignalAction::RequestGracefulShutdown
        );
        assert_eq!(
            classify_process_signal(&disarmed, &signal_received),
            ProcessSignalAction::ForceExit
        );
    }
}
