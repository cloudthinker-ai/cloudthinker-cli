use std::num::NonZeroU64;

use crate::error::{CtError, CtResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MrProvider {
    Gitlab,
    Github,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MrCoordinates {
    pub provider: MrProvider,
    pub project_path: String,
    pub mr_iid: NonZeroU64,
}

pub fn parse_mr_url(url: &str) -> CtResult<MrCoordinates> {
    let parsed = url::Url::parse(url).map_err(|_| unparseable(url))?;
    let path = parsed.path().trim_end_matches('/');
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    if let Some(idx) = segments.iter().position(|s| *s == "-")
        && segments.get(idx + 1) == Some(&"merge_requests")
    {
        return build_coordinates(
            &segments[..idx],
            segments.get(idx + 2).copied(),
            MrProvider::Gitlab,
            url,
        );
    }

    if let Some(idx) = segments.iter().position(|s| *s == "pull") {
        return build_coordinates(
            &segments[..idx],
            segments.get(idx + 1).copied(),
            MrProvider::Github,
            url,
        );
    }

    Err(unparseable(url))
}

fn build_coordinates(
    project_segments: &[&str],
    iid_segment: Option<&str>,
    provider: MrProvider,
    url: &str,
) -> CtResult<MrCoordinates> {
    let project_path = project_segments.join("/");
    let mr_iid = iid_segment
        .ok_or_else(|| unparseable(url))?
        .parse::<u64>()
        .map_err(|_| unparseable(url))?;
    let mr_iid = NonZeroU64::new(mr_iid).ok_or_else(|| unparseable(url))?;
    if project_path.is_empty() {
        return Err(unparseable(url));
    }
    Ok(MrCoordinates {
        provider,
        project_path,
        mr_iid,
    })
}

fn unparseable(url: &str) -> CtError {
    CtError::Usage(format!(
        "could not parse a GitLab/GitHub merge-request URL: {url}"
    ))
}
