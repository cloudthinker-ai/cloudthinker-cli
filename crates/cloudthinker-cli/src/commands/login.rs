//! `cloudthinker login` — browser PKCE login over a loopback callback.

use std::future::Future;
use std::io::{IsTerminal, Write};
use std::time::Duration;

use cloudthinker_client::{
    CliConfig, CtClient, Loopback, PkceChallenge, StoredToken, TokenStore, check_access_token,
    cli_config_path, consent_url_with_scopes, persistent_store, wait_for_device_token,
};
use cloudthinker_client::{CtError, CtResult};
use cloudthinker_client::{URL_ENV_VAR, display_origin, origin_of, other_origin};

use crate::engine::exit::{self, ExitCode};
use crate::engine::login_menu::{self, Method};
use crate::engine::login_mode::{self, LoginEnvironment, LoginFlow};
use crate::engine::output;

/// Consent code TTL — mirrors the server's one-time-code lifetime.
const LOGIN_WAIT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Default)]
pub struct LoginOptions {
    pub no_browser: bool,
    pub device_auth: bool,
    pub remember_url: bool,
    pub scopes: Vec<String>,
}

pub async fn run(base_url: &str, options: LoginOptions) -> ExitCode {
    let remember = options.remember_url;
    let code = log_in(base_url, options).await;
    if code == ExitCode::Ok && remember {
        remember_url(base_url);
    }
    code
}

const TOKEN_INPUT_MAX_BYTES: u64 = 4096;

pub async fn run_token(base_url: &str, remember: bool) -> ExitCode {
    let code = log_in_token(base_url).await;
    if code == ExitCode::Ok && remember {
        remember_url(base_url);
    }
    code
}

async fn log_in_token(base_url: &str) -> ExitCode {
    use std::io::Read;
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        output::eprintln_error(
            "pipe the token on stdin so it never shows on screen: cloudthinker login --token < token.txt",
        );
        return ExitCode::Usage;
    }
    let mut input = String::new();
    if let Err(error) = stdin
        .lock()
        .take(TOKEN_INPUT_MAX_BYTES)
        .read_to_string(&mut input)
    {
        output::eprintln_error(&format!("could not read the token from stdin: {error}"));
        return ExitCode::Usage;
    }
    let token = input.trim();
    if let Err(err) = check_access_token(token) {
        return report_login(&err, base_url);
    }
    let store = match persistent_store(base_url, None) {
        Ok(store) => store,
        Err(err) => return report_login(&err, base_url),
    };
    if let Err(err) = store.acquire_lock() {
        return report_login(&err, base_url);
    }
    let client = match CtClient::new(base_url, store.clone()) {
        Ok(client) => client,
        Err(err) => return report_login(&err, base_url),
    };
    let found = match client.token_view(token).await {
        Ok(found) => found,
        Err(err) => return report_login(&err, base_url),
    };
    for workspace_id in found.workspace_ids.iter().rev() {
        let stored = StoredToken {
            access_token: token.to_string(),
            refresh_token: None,
            expires_at: found.expires_at,
            workspace_id: Some(*workspace_id),
            workspace_name: None,
        };
        if let Err(err) = store.save(&stored) {
            return report_login(&err, base_url);
        }
    }
    let active = found
        .workspace_ids
        .first()
        .map(ToString::to_string)
        .unwrap_or_default();
    let others = found.workspace_ids.len().saturating_sub(1);
    output::progress(&format!(
        "Logged in with an access token. Active workspace: {active}{}.",
        if others > 0 {
            format!("; {others} more saved, switch with cloudthinker auth switch <workspace-id>")
        } else {
            String::new()
        }
    ));
    match &found.role {
        Some(role) => output::progress(&format!("Role: {}", output::terminal_text(role))),
        None => output::progress(&format!(
            "Scopes: {}",
            output::terminal_text(&found.scopes.join(", "))
        )),
    }
    if let Some(expires_at) = found.expires_at {
        output::progress(&format!("The token expires at {expires_at}."));
    }
    ExitCode::Ok
}

async fn log_in(base_url: &str, options: LoginOptions) -> ExitCode {
    let store = match persistent_store(base_url, None) {
        Ok(store) => store,
        Err(err) => return report_login(&err, base_url),
    };
    if let Err(err) = store.acquire_lock() {
        return report_login(&err, base_url);
    }
    let client = match CtClient::new(base_url, store.clone()) {
        Ok(client) => client,
        Err(err) => return report_login(&err, base_url),
    };

    let no_browser = options.no_browser;
    let environment = LoginEnvironment::from_process(options.device_auth);
    let detected = login_mode::choose(&environment);
    let headless = matches!(detected, LoginFlow::HeadlessDevice(_));
    let flow = match ask_flow(&environment, detected) {
        Some(flow) => flow,
        None => return ExitCode::Interrupted,
    };
    match flow {
        LoginFlow::Device => {
            return run_device_login(
                &client,
                store.as_ref(),
                no_browser || headless,
                &options.scopes,
            )
            .await;
        }
        LoginFlow::HeadlessDevice(reason) => {
            output::progress(&login_mode::switch_line(reason));
            return run_device_login(&client, store.as_ref(), true, &options.scopes).await;
        }
        LoginFlow::Browser => {}
    }

    let pkce = PkceChallenge::generate();
    let loopback = match loopback_or_device_login(Loopback::bind(pkce.state.clone()), || {
        run_device_login(&client, store.as_ref(), no_browser, &options.scopes)
    })
    .await
    {
        Ok(loopback) => loopback,
        Err(code) => return code,
    };
    let url = match consent_url_with_scopes(
        base_url,
        &pkce.challenge,
        loopback.port(),
        &pkce.state,
        &options.scopes,
    ) {
        Ok(url) => url,
        Err(err) => return report_login(&err, base_url),
    };

    // Always print the URL so a headless environment (or a failed browser open)
    // still has a path forward.
    let offer_copy = copy_offered();
    output::progress(&format!(
        "Open this URL to authorize CloudThinker:\n  {url}{}",
        copy_hint(offer_copy)
    ));
    if !no_browser {
        let _ = open::that(&url);
    }

    let waited = offering_copy(offer_copy, url.as_str(), loopback.wait_for_code(LOGIN_WAIT)).await;
    let code = match waited {
        None => return ExitCode::Interrupted,
        Some(Ok(code)) => code,
        Some(Err(err)) => {
            return report_login(
                &callback_wait_error(err, &cloudthinker_client::login_command(base_url)),
                base_url,
            );
        }
    };
    let token = match client.exchange_code(&code, &pkce.verifier).await {
        Ok(token) => token,
        Err(err) => return report_login(&err, base_url),
    };

    finish_login(store.as_ref(), &token)
}

/// Login failures print one plain line; the exit code stays `exit::code_for`.
fn report_login(err: &CtError, base_url: &str) -> ExitCode {
    let login = cloudthinker_client::login_command(base_url);
    match err {
        CtError::LoginDenied => output::eprintln_error(&format!(
            "Login was denied in the browser, so nothing was saved. Run `{login}` again and approve it with the account you want to use."
        )),
        CtError::Store(_) => output::eprintln_error(&plain(err)),
        _ => return exit::report(err),
    }
    exit::code_for(err)
}

fn plain(err: &CtError) -> String {
    match err {
        CtError::Store(message) | CtError::Timeout(message) => message.clone(),
        other => other.to_string(),
    }
}

fn ask_flow(environment: &LoginEnvironment, detected: LoginFlow) -> Option<LoginFlow> {
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !interactive || login_mode::explicit(environment).is_some() {
        return Some(detected);
    }
    let suggested = match detected {
        LoginFlow::Browser => Method::Browser,
        LoginFlow::Device | LoginFlow::HeadlessDevice(_) => Method::Code,
    };
    match login_menu::ask(suggested) {
        Ok(Some(Method::Browser)) => Some(LoginFlow::Browser),
        Ok(Some(Method::Code)) => Some(LoginFlow::Device),
        Ok(None) => None,
        Err(_) => Some(detected),
    }
}

fn copy_offered() -> bool {
    cfg!(unix)
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
}

fn copy_hint(offered: bool) -> &'static str {
    if offered {
        "\n\nPress c to copy the URL."
    } else {
        ""
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitKey {
    Copy,
    Interrupt,
    Other,
}

#[cfg(unix)]
fn wait_key(bytes: &[u8]) -> WaitKey {
    if bytes.contains(&0x03) {
        WaitKey::Interrupt
    } else if bytes.iter().any(|byte| matches!(byte, b'c' | b'C')) {
        WaitKey::Copy
    } else {
        WaitKey::Other
    }
}

#[cfg(unix)]
async fn offering_copy<T>(offered: bool, url: &str, wait: impl Future<Output = T>) -> Option<T> {
    use crate::engine::remote::clipboard::{self, Copied};
    use crate::engine::remote::tty::RawTerminal;

    tokio::pin!(wait);
    let mut terminal = if offered {
        RawTerminal::prompt().ok()
    } else {
        None
    };
    loop {
        let Some(active) = terminal.as_ref() else {
            return Some(wait.await);
        };
        let mut closed = false;
        tokio::select! {
            result = &mut wait => return Some(result),
            input = active.input.read() => match input.map(|bytes| (bytes.is_empty(), wait_key(&bytes))) {
                Ok((true, _)) | Err(_) => closed = true,
                Ok((false, WaitKey::Interrupt)) => {
                    let _ = active.output.write_all(b"\r\n").await;
                    return None;
                }
                Ok((false, WaitKey::Copy)) => {
                    let remote = LoginEnvironment::from_process(false).ssh;
                    let line = match clipboard::write_text(url, remote).await {
                        Copied::Clipboard => "Copied the URL.\r\n".to_owned(),
                        Copied::Terminal => format!(
                            "{}Asked your terminal to copy the URL. If nothing pastes, select the URL above.\r\n",
                            clipboard::osc52(url)
                        ),
                    };
                    let _ = active.output.write_all(line.as_bytes()).await;
                }
                Ok((false, WaitKey::Other)) => {}
            },
        }
        if closed {
            terminal = None;
        }
    }
}

#[cfg(not(unix))]
async fn offering_copy<T>(_offered: bool, _url: &str, wait: impl Future<Output = T>) -> Option<T> {
    Some(wait.await)
}

async fn run_device_login(
    client: &CtClient,
    store: &dyn TokenStore,
    no_browser: bool,
    scopes: &[String],
) -> ExitCode {
    let authorization = match client.start_device_authorization(scopes).await {
        Ok(authorization) => authorization,
        Err(err) => return report_login(&err, client.base_url()),
    };

    let offer_copy = copy_offered();
    output::progress(&format!(
        "Open this URL to authorize CloudThinker:\n  {}\n\nConfirm that it shows this code:\n  {}\n(or enter it at {})\n\nThe code expires in {}.{}",
        authorization.verification_uri_complete,
        authorization.user_code,
        authorization.verification_uri,
        clock(authorization.expires_in),
        copy_hint(offer_copy)
    ));
    if !no_browser {
        let _ = open::that(&authorization.verification_uri_complete);
    }

    let waited = offering_copy(
        offer_copy,
        &authorization.verification_uri_complete,
        wait_with_status(
            wait_for_device_token(client, &authorization),
            authorization.expires_in,
        ),
    )
    .await;
    let token = match waited {
        None => return ExitCode::Interrupted,
        Some(Ok(token)) => token,
        Some(Err(err)) => return report_login(&err, client.base_url()),
    };
    finish_login(store, &token)
}

fn clock(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

async fn wait_with_status(
    wait: impl Future<Output = CtResult<StoredToken>>,
    expires_in: Duration,
) -> CtResult<StoredToken> {
    if !std::io::stderr().is_terminal() {
        return wait.await;
    }
    tokio::pin!(wait);
    let started = tokio::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            result = &mut wait => {
                let mut stderr = std::io::stderr();
                let _ = write!(stderr, "\r\x1b[2K");
                let _ = stderr.flush();
                return result;
            }
            _ = tick.tick() => {
                let elapsed = started.elapsed();
                let mut stderr = std::io::stderr();
                let _ = write!(
                    stderr,
                    "\r\x1b[2KWaiting for approval: {} elapsed, code expires in {}",
                    clock(elapsed),
                    clock(expires_in.saturating_sub(elapsed))
                );
                let _ = stderr.flush();
            }
        }
    }
}

async fn loopback_or_device_login<F, Fut>(
    loopback: cloudthinker_client::CtResult<Loopback>,
    device_login: F,
) -> Result<Loopback, ExitCode>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ExitCode>,
{
    match loopback {
        Ok(loopback) => Ok(loopback),
        Err(err) => {
            output::warn(&format!(
                "Loopback callback unavailable ({err}); switching to device-code login."
            ));
            Err(device_login().await)
        }
    }
}

fn callback_wait_error(
    error: cloudthinker_client::CtError,
    login: &str,
) -> cloudthinker_client::CtError {
    match error {
        cloudthinker_client::CtError::Timeout(_) => cloudthinker_client::CtError::Timeout(format!(
            "timed out waiting for browser consent; try `{login} --device-auth`"
        )),
        error => error,
    }
}

fn remember_url(base_url: &str) {
    let path = match cli_config_path() {
        Ok(path) => path,
        Err(err) => {
            output::warn(&format!(
                "Could not remember {base_url} as the default. {}",
                plain(&err)
            ));
            return;
        }
    };
    let mut config = CliConfig::load(&path);
    let remembered = match config.remember_url(base_url, crate::DEFAULT_BASE_URL) {
        Ok(false) => true,
        Ok(true) => match config.save(&path) {
            Ok(()) => {
                output::progress(&remembered_line(config.saved_url()));
                true
            }
            Err(err) => {
                output::warn(&format!(
                    "Could not remember {base_url} as the default ({}). Make {} writable or set HOME to a folder you can write to.",
                    plain(&err),
                    path.parent().unwrap_or(&path).display()
                ));
                false
            }
        },
        Err(err) => {
            output::warn(&format!(
                "Could not remember {base_url} as the default. {}",
                plain(&err)
            ));
            false
        }
    };
    let shadow = std::env::var(URL_ENV_VAR)
        .ok()
        .filter(|value| remembered && !value.is_empty())
        .and_then(|value| other_origin(&value, base_url));
    if let (Some(shadow), Ok(origin)) = (shadow, origin_of(base_url)) {
        output::warn(&format!(
            "{URL_ENV_VAR} is set to {} in this shell and overrides this default. Unset it to use {}.",
            display_origin(&shadow),
            display_origin(&origin)
        ));
    }
}

pub(crate) fn forget_url(base_url: &str) {
    let path = match cli_config_path() {
        Ok(path) => path,
        Err(err) => {
            output::warn(&format!(
                "could not forget {base_url} as the default: {err}"
            ));
            return;
        }
    };
    let mut config = CliConfig::load(&path);
    if !config.forget_url(base_url) {
        return;
    }
    match config.save(&path) {
        Ok(()) => output::progress(&remembered_line(None)),
        Err(err) => output::warn(&format!(
            "could not forget {base_url} as the default: {err}"
        )),
    }
}

fn remembered_line(saved: Option<&str>) -> String {
    match saved {
        Some(url) => format!(
            "Commands now use {} by default. Pass --url to use another address.",
            output::terminal_text(url)
        ),
        None => format!("Commands now use {} by default.", crate::DEFAULT_BASE_URL),
    }
}

/// Persist the freshly exchanged token and report the outcome.
///
/// Extracted from `run` so the save -> report ORDERING invariant (a failing
/// `store.save` must never report a successful login) is unit-testable
/// without a browser/loopback/network round-trip.
fn finish_login(store: &dyn TokenStore, token: &StoredToken) -> ExitCode {
    if let Err(err) = store.save(token) {
        return report_login(&err, "cloudthinker login");
    }
    if let Some(unreadable) = store.recovered_file() {
        output::warn(&format!(
            "The credentials file could not be read, so it was moved to {} and a new one was written.",
            unreadable.display()
        ));
    }

    match (&token.workspace_name, token.workspace_id) {
        (Some(workspace), _) => output::progress(&format!(
            "Logged in to {}.",
            output::terminal_text(workspace)
        )),
        (None, Some(workspace)) => output::progress(&format!("Logged in to {workspace}.")),
        (None, None) => output::progress("Logged in."),
    }
    ExitCode::Ok
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use cloudthinker_client::{CtError, CtResult};

    use super::*;

    /// Records every save call so tests can assert the save actually happened
    /// (not just the exit code). `save_fails` simulates an unwritable
    /// credentials file (e.g. disk full, no writable config dir).
    #[derive(Default)]
    struct FakeStore {
        saved: Mutex<Vec<StoredToken>>,
        save_fails: bool,
    }

    impl FakeStore {
        fn failing() -> Self {
            Self {
                save_fails: true,
                ..Self::default()
            }
        }
    }

    impl TokenStore for FakeStore {
        fn load(&self) -> CtResult<Option<StoredToken>> {
            Ok(None)
        }

        fn save(&self, token: &StoredToken) -> CtResult<()> {
            self.saved.lock().expect("mock lock").push(token.clone());
            if self.save_fails {
                return Err(CtError::Store("disk full".into()));
            }
            Ok(())
        }

        fn clear(&self) -> CtResult<()> {
            Ok(())
        }

        fn refresh_enabled(&self) -> bool {
            true
        }
    }

    fn a_token() -> StoredToken {
        StoredToken {
            access_token: "access-token".into(),
            refresh_token: Some("refresh-token".into()),
            expires_at: None,
            workspace_id: None,
            workspace_name: None,
        }
    }

    #[test]
    fn finish_login_saves_then_reports_ok_when_store_succeeds() {
        let store = FakeStore::default();
        let code = finish_login(&store, &a_token());

        assert_eq!(code, ExitCode::Ok);
        assert_eq!(store.saved.lock().expect("mock lock").len(), 1);
    }

    // I7: the highest-value ordering invariant — a failing `store.save` must
    // NEVER report login success. A step-ordering bug (reporting success
    // before `save` returns `Ok`) would pass every other existing test.
    #[test]
    fn finish_login_never_reports_success_when_store_save_fails() {
        let code = finish_login(&FakeStore::failing(), &a_token());

        assert_ne!(
            code,
            ExitCode::Ok,
            "a failed store.save must not report login success"
        );
    }

    #[tokio::test]
    async fn bind_failure_starts_device_login_exactly_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let result = loopback_or_device_login(Err(CtError::Login("bind failed".into())), || {
            let calls = Arc::clone(&calls);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                ExitCode::Ok
            }
        })
        .await;

        assert!(matches!(result, Err(ExitCode::Ok)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn c_copies_and_ctrl_c_cancels_while_login_waits() {
        assert_eq!(wait_key(b"c"), WaitKey::Copy);
        assert_eq!(wait_key(b"C"), WaitKey::Copy);
        assert_eq!(wait_key(b"\x03"), WaitKey::Interrupt);
        assert_eq!(wait_key(b"c\x03"), WaitKey::Interrupt);
        assert_eq!(wait_key(b"\r"), WaitKey::Other);
        assert_eq!(wait_key(b"\x1b[A"), WaitKey::Other);
    }

    #[test]
    fn callback_timeout_preserves_browser_mode_and_prints_device_recovery() {
        let error = callback_wait_error(
            CtError::Timeout("old message".into()),
            "cloudthinker login --url https://dev.cloudthinker.io",
        );

        assert!(matches!(
            error,
            CtError::Timeout(message) if message
                == "timed out waiting for browser consent; try `cloudthinker login --url https://dev.cloudthinker.io --device-auth`"
        ));
    }
}
