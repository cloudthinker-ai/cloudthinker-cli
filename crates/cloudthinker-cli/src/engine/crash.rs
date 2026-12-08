use std::io::Write;
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use cloudthinker_client::report;
use cloudthinker_client::{CtError, CtResult};

use super::exit::{self, ExitCode};

const TEST_PANIC_ENV: &str = "CLOUDTHINKER_TEST_PANIC";
const PANIC_EXIT: u8 = 101;
const SEND_LATER: &str = "Something broke. The crash report could not be sent; send it later with: cloudthinker doctor --report";
const SEND_YOURSELF: &str =
    "Something broke. Send the crash report with: cloudthinker doctor --report";
const SAVE_YOURSELF: &str = "Something broke. Save a report for support with: cloudthinker doctor --report --out report.json";
const NOTICE: &str = "Crash reports are on: a crash sends a short report with no personal data. Turn off: cloudthinker config set reports.auto false, or set CLOUDTHINKER_CLI_NO_REPORTS=1.";

static BASE_URL: OnceLock<String> = OnceLock::new();
static RECORDED: AtomicBool = AtomicBool::new(false);
static ACTIVE_RUN: Mutex<Option<report::ActiveRun>> = Mutex::new(None);

pub fn set_base_url(base_url: &str) {
    BASE_URL.set(base_url.to_owned()).ok();
    report::set_server(base_url);
}

pub fn first_run_notice() {
    if report::auto_send_on() && report::take_first_notice() {
        writeln!(std::io::stderr(), "{NOTICE}").ok();
    }
}

pub struct ActiveRun {
    sender: Option<InterruptedSender>,
}

struct InterruptedSender {
    done: Receiver<()>,
    thread: JoinHandle<()>,
    deadline: Instant,
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        stop_tracking();
        if let Some(sender) = self.sender.take() {
            let remaining = sender.deadline.saturating_duration_since(Instant::now());
            if sender.done.recv_timeout(remaining).is_ok() {
                sender.thread.join().ok();
            }
        }
    }
}

pub fn track_run(base_url: &str) -> ActiveRun {
    *ACTIVE_RUN.lock().unwrap_or_else(PoisonError::into_inner) = report::track_run(base_url);
    ActiveRun {
        sender: start_interrupted_sender(base_url),
    }
}

fn start_interrupted_sender(base_url: &str) -> Option<InterruptedSender> {
    let interrupted = report::take_interrupted_run(base_url)?;
    let base_url = base_url.to_owned();
    let deadline = Instant::now() + report::INTERRUPTED_SEND_TIMEOUT;
    let (finished, done) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .spawn(move || {
            if let Ok(report) = interrupted.into_report() {
                send_report(&base_url, &report).ok();
            }
            finished.send(()).ok();
        })
        .ok()?;
    Some(InterruptedSender {
        done,
        thread,
        deadline,
    })
}

pub fn stop_tracking() {
    ACTIVE_RUN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
}

pub fn install_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        let frames = report::our_frames(&std::backtrace::Backtrace::force_capture().to_string());
        record(&[panic_line(info)], &frames, PANIC_EXIT);
    }));
}

fn panic_line(info: &PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic");
    match info.location() {
        Some(at) => format!(
            "panic: {message} at {}:{}",
            report::short_path(at.file()),
            at.line()
        ),
        None => format!("panic: {message}"),
    }
}

pub fn fatal(error: &CtError, code: ExitCode) {
    let unexpected = match error {
        CtError::Protocol(_) => true,
        CtError::Api { status, .. } => *status >= 500 && !matches!(status, 502..=504),
        _ => false,
    };
    if unexpected {
        record(&[error.to_string()], &[], code as u8);
    }
}

#[expect(
    clippy::panic,
    reason = "the test switch must raise a real panic so the crash path can be proven end to end"
)]
pub fn forced_failure() -> Option<ExitCode> {
    match std::env::var(TEST_PANIC_ENV).as_deref() {
        Ok("1" | "panic") => std::panic::panic_any("forced test crash"),
        Ok("error") => Some(exit::report(&CtError::Protocol(
            "forced test failure".into(),
        ))),
        _ => None,
    }
}

fn record(error: &[String], frames: &[String], exit_code: u8) {
    if RECORDED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(crash) = report::crash(error, frames, exit_code) else {
        return;
    };
    if report::save_crash(&crash).is_ok() {
        stop_tracking();
    }
    print_report_result(&crash);
}

fn print_report_result(crash: &report::CliReport) {
    let line = if report::reports_disabled() {
        SAVE_YOURSELF.to_owned()
    } else if !report::auto_send_on() {
        SEND_YOURSELF.to_owned()
    } else {
        match send_blocking(crash) {
            Ok(reference) => format!("Crash report sent: {reference}"),
            Err(_) => SEND_LATER.to_owned(),
        }
    };
    writeln!(std::io::stderr(), "{line}").ok();
    writeln!(
        std::io::stderr(),
        "{}",
        crate::commands::doctor_fix::FIX_HINT
    )
    .ok();
}

fn send_blocking(crash: &cloudthinker_client::report::CliReport) -> CtResult<String> {
    let base_url = BASE_URL
        .get()
        .cloned()
        .unwrap_or_else(cloudthinker_client::effective_default_url);
    let crash = crash.clone();
    std::thread::spawn(move || send_report(&base_url, &crash))
        .join()
        .unwrap_or_else(|_| Err(CtError::Transport("the report sender stopped".into())))
}

fn send_report(base_url: &str, report: &report::CliReport) -> CtResult<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| CtError::Transport(error.to_string()))?;
    runtime.block_on(report::send(base_url, report))
}
