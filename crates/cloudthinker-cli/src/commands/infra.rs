use std::io::{self, Read};
use std::time::Duration;

use clap::{Args, Subcommand};
use cloudthinker_client::{CtError, CtResult};
use reqwest::{Client, Response, StatusCode, Url, header};

use crate::engine::exit::{self, ExitCode};
use crate::engine::output;
use crate::infra_plan::{self, MAX_PLAN_BYTES};

const HCP_ORIGIN: &str = "https://app.terraform.io";
const TOKEN_ENV: &str = "TFC_TOKEN";

#[derive(Args, Debug)]
pub struct InfraArgs {
    #[command(subcommand)]
    command: InfraCommand,
}

#[derive(Subcommand, Debug)]
enum InfraCommand {
    #[command(about = "Read Terraform plan JSON from stdin and print a cleaned Infra upload")]
    StripPlan,
    #[command(about = "Read an HCP Terraform plan and print a cleaned Infra upload")]
    FetchPlan(FetchArgs),
}

#[derive(Args, Debug)]
#[group(required = true, multiple = false)]
struct FetchArgs {
    #[arg(help = "Read a plan by the ID supplied by an HCP Terraform run task")]
    #[arg(long)]
    plan: Option<String>,
    #[arg(help = "Read the plan for this run ID")]
    #[arg(long)]
    run: Option<String>,
    #[arg(help = "Read the plan for this health assessment result ID")]
    #[arg(long)]
    assessment: Option<String>,
}

pub async fn run(args: InfraArgs) -> ExitCode {
    let result = match args.command {
        InfraCommand::StripPlan => read_stdin(),
        InfraCommand::FetchPlan(args) => fetch(args).await,
    }
    .and_then(|bytes| infra_plan::artifact(&bytes).map_err(|_| invalid_plan()));
    match result {
        Ok(artifact) => exit::finish_output(output::emit_json(&artifact)),
        Err(error) => exit::report(&error),
    }
}

fn invalid_plan() -> CtError {
    CtError::Usage(
        "Could not read a dated Terraform plan. Run terraform show -json and try again.".into(),
    )
}

fn plan_too_large() -> CtError {
    CtError::Usage("The plan is too large. Check a smaller Terraform stack.".into())
}

fn hcp_unavailable() -> CtError {
    CtError::Transport(
        "Could not read the HCP Terraform plan. Check the ID and the token's access.".into(),
    )
}

fn read_stdin() -> CtResult<Vec<u8>> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_PLAN_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid_plan())?;
    if bytes.len() as u64 > MAX_PLAN_BYTES {
        return Err(plan_too_large());
    }
    Ok(bytes)
}

fn plan_path(args: &FetchArgs) -> CtResult<String> {
    let path = match (&args.plan, &args.run, &args.assessment) {
        (Some(id), None, None) if has_id(id, "plan-") => format!("/api/v2/plans/{id}/json-output"),
        (None, Some(id), None) if has_id(id, "run-") => {
            format!("/api/v2/runs/{id}/plan/json-output")
        }
        (None, None, Some(id)) if has_id(id, "asmtres-") => {
            format!("/api/v2/assessment-results/{id}/json-output")
        }
        _ => {
            return Err(CtError::Usage(
                "Enter an HCP Terraform plan, run, or health assessment result ID.".into(),
            ));
        }
    };
    Ok(path)
}

fn has_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|suffix| {
        (1..=128).contains(&suffix.len()) && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

async fn fetch(args: FetchArgs) -> CtResult<Vec<u8>> {
    let path = plan_path(&args)?;
    let token = std::env::var(TOKEN_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| CtError::Auth("Set TFC_TOKEN on the runner and try again.".into()))?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|_| hcp_unavailable())?;
    let response = client
        .get(format!("{HCP_ORIGIN}{path}"))
        .bearer_auth(token.trim())
        .header(header::ACCEPT, "application/vnd.api+json")
        .send()
        .await
        .map_err(|_| hcp_unavailable())?;
    let response = match response.status() {
        StatusCode::OK => response,
        StatusCode::TEMPORARY_REDIRECT => {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|header| header.to_str().ok())
                .and_then(download_url)
                .ok_or_else(hcp_unavailable)?;
            client
                .get(location)
                .send()
                .await
                .map_err(|_| hcp_unavailable())?
        }
        StatusCode::NO_CONTENT => {
            return Err(CtError::Usage(
                "Wait for the HCP Terraform plan to finish, then try again.".into(),
            ));
        }
        _ => return Err(hcp_unavailable()),
    };
    read_download(response).await
}

fn download_url(location: &str) -> Option<Url> {
    let url = Url::parse(location).ok()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.port().is_none_or(|port| port == 443)
        && url
            .domain()
            .is_some_and(|host| host.contains('.') && !host.ends_with(".localhost")))
    .then_some(url)
}

async fn read_download(mut response: Response) -> CtResult<Vec<u8>> {
    if response.status() != StatusCode::OK {
        return Err(hcp_unavailable());
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_PLAN_BYTES)
    {
        return Err(plan_too_large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| hcp_unavailable())? {
        if (bytes.len() + chunk.len()) as u64 > MAX_PLAN_BYTES {
            return Err(plan_too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drift_fetch_uses_the_hcp_plan_paths() -> CtResult<()> {
        let plan = FetchArgs {
            plan: Some("plan-lab01".into()),
            run: None,
            assessment: None,
        };
        let run = FetchArgs {
            plan: None,
            run: Some("run-lab01".into()),
            assessment: None,
        };
        let assessment = FetchArgs {
            plan: None,
            run: None,
            assessment: Some("asmtres-lab01".into()),
        };
        assert_eq!(plan_path(&plan)?, "/api/v2/plans/plan-lab01/json-output");
        assert_eq!(plan_path(&run)?, "/api/v2/runs/run-lab01/plan/json-output");
        assert_eq!(
            plan_path(&assessment)?,
            "/api/v2/assessment-results/asmtres-lab01/json-output"
        );
        assert!(
            plan_path(&FetchArgs {
                plan: None,
                run: Some("run-a/../plan".into()),
                assessment: None
            })
            .is_err()
        );
        assert!(download_url("https://archivist.terraform.io/v1/object/example").is_some());
        for url in [
            "http://archivist.terraform.io/file",
            "https://user:password@archivist.terraform.io/file",
            "https://127.0.0.1/file",
            "https://archivist.terraform.io:8443/file",
        ] {
            assert!(download_url(url).is_none());
        }
        Ok(())
    }
}
