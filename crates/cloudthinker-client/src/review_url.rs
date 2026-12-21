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

#[cfg(test)]
mod tests {
    use super::*;

    fn coords(url: &str) -> MrCoordinates {
        parse_mr_url(url).unwrap_or_else(|e| panic!("expected coordinates for {url}, got {e}"))
    }

    #[test]
    fn gitlab_url_parses() {
        let c = coords("https://gitlab.com/group/project/-/merge_requests/42");
        assert_eq!(c.provider, MrProvider::Gitlab);
        assert_eq!(c.project_path, "group/project");
        assert_eq!(c.mr_iid.get(), 42);
    }

    #[test]
    fn github_url_parses() {
        let c = coords("https://github.com/owner/repo/pull/123");
        assert_eq!(c.provider, MrProvider::Github);
        assert_eq!(c.project_path, "owner/repo");
        assert_eq!(c.mr_iid.get(), 123);
    }

    #[test]
    fn ca_rv_ec1_trailing_slash_query_and_self_hosted_host_are_ignored() {
        let base = coords("https://gitlab.com/group/project/-/merge_requests/42");
        let trailing = coords("https://gitlab.com/group/project/-/merge_requests/42/");
        let query = coords("https://gitlab.com/group/project/-/merge_requests/42?tab=diffs");
        let self_hosted =
            coords("https://gitlab.mycompany.internal/group/project/-/merge_requests/42");
        assert_eq!(base, trailing);
        assert_eq!(base, query);
        assert_eq!(base.provider, self_hosted.provider);
        assert_eq!(base.project_path, self_hosted.project_path);
        assert_eq!(base.mr_iid, self_hosted.mr_iid);
    }

    #[test]
    fn ca_rv_ec2_gitlab_subgroup_path() {
        let c = coords("https://gitlab.com/g/sub/repo/-/merge_requests/7");
        assert_eq!(c.provider, MrProvider::Gitlab);
        assert_eq!(c.project_path, "g/sub/repo");
        assert_eq!(c.mr_iid.get(), 7);
    }

    #[test]
    fn ca_rv_ec3_non_numeric_iid_is_usage_error() {
        let err = parse_mr_url("https://gitlab.com/group/project/-/merge_requests/abc")
            .expect_err("non-numeric iid must be rejected");
        assert!(matches!(err, CtError::Usage(_)), "got {err:?}");

        let err = parse_mr_url("https://github.com/owner/repo/pull/abc")
            .expect_err("non-numeric iid must be rejected");
        assert!(matches!(err, CtError::Usage(_)), "got {err:?}");
    }

    #[test]
    fn nonpositive_iids_are_usage_errors() {
        for url in [
            "https://gitlab.com/group/project/-/merge_requests/0",
            "https://gitlab.com/group/project/-/merge_requests/-1",
            "https://github.com/owner/repo/pull/0",
        ] {
            let err = parse_mr_url(url).expect_err("nonpositive iid must be rejected");
            assert!(matches!(err, CtError::Usage(_)), "got {err:?}");
        }
    }

    #[test]
    fn ca_rv_sp1_unrecognized_shape_is_usage_error() {
        let err = parse_mr_url("https://example.com/not-a-review-url")
            .expect_err("unrecognized shape must be rejected");
        assert!(matches!(err, CtError::Usage(_)), "got {err:?}");

        let err = parse_mr_url("not a url at all").expect_err("garbage input must be rejected");
        assert!(matches!(err, CtError::Usage(_)), "got {err:?}");
    }

    #[test]
    fn bitbucket_shaped_url_is_usage_error() {
        let err = parse_mr_url("https://bitbucket.org/owner/repo/pull-requests/9")
            .expect_err("bitbucket shape is unsupported in V1");
        assert!(matches!(err, CtError::Usage(_)), "got {err:?}");
    }

    #[test]
    fn missing_iid_is_usage_error() {
        let err = parse_mr_url("https://gitlab.com/group/project/-/merge_requests")
            .expect_err("missing iid must be rejected");
        assert!(matches!(err, CtError::Usage(_)), "got {err:?}");
    }
}
