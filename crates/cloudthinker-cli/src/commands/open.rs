use cloudthinker_client::{WebPage, build_web_url, persistent_store};

use crate::engine::exit::{self, ExitCode};
use crate::engine::output;

pub fn run(
    base_url: &str,
    workspace: Option<&str>,
    target: WebPage,
    no_browser: bool,
) -> ExitCode {
    let workspace_id = persistent_store(base_url, workspace)
        .ok()
        .and_then(|store| store.load().ok().flatten())
        .and_then(|token| token.workspace_id);
    let url = match build_web_url(base_url, target, workspace_id, &[]) {
        Ok(url) => url,
        Err(error) => return exit::report(&error),
    };
    println!("{url}");
    if !no_browser
        && let Err(error) = open::that(&url)
    {
        output::warn(&format!("Could not open browser automatically: {error}"));
    }
    exit::ExitCode::Ok
}
