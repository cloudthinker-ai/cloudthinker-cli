use uuid::Uuid;

use crate::error::{CtError, CtResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebPage {
    Home,
    Vault,
    Connections,
    Chat,
    Review,
    Approvals,
    Incidents,
    Policy,
}

impl WebPage {
    pub fn path(self) -> &'static str {
        match self {
            Self::Home => "/",
            Self::Vault => "/vault",
            Self::Connections => "/connectors",
            Self::Chat => "/chat",
            Self::Review => "/review",
            Self::Approvals => "/policy/approvers",
            Self::Incidents => "/resolve/issues",
            Self::Policy => "/policy",
        }
    }
}

pub fn build_web_url(
    base_url: &str,
    page: WebPage,
    workspace_id: Option<Uuid>,
    extra_query: &[(&str, &str)],
) -> CtResult<String> {
    let mut url = url::Url::parse(base_url)
        .map_err(|error| CtError::Usage(format!("invalid CloudThinker URL: {error}")))?;
    let base_path = url.path().trim_end_matches('/');
    let page_path = page.path();
    let combined = if page_path == "/" {
        if base_path.is_empty() {
            "/".to_string()
        } else {
            format!("{base_path}/")
        }
    } else {
        format!("{base_path}{page_path}")
    };
    url.set_path(&combined);
    url.set_query(None);
    if !extra_query.is_empty() || workspace_id.is_some() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in extra_query {
            pairs.append_pair(key, value);
        }
        if let Some(ws) = workspace_id {
            pairs.append_pair("wsId", &ws.to_string());
        }
    }
    Ok(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_web_url_uses_url_join_and_ws_id_query_seam() {
        let ws = Uuid::from_u128(1);
        assert_eq!(
            build_web_url(
                "https://app.cloudthinker.io/",
                WebPage::Vault,
                Some(ws),
                &[]
            )
            .expect("vault url"),
            "https://app.cloudthinker.io/vault?wsId=00000000-0000-0000-0000-000000000001"
        );
        assert_eq!(
            build_web_url(
                "https://app.cloudthinker.io",
                WebPage::Connections,
                Some(ws),
                &[("tab", "builtin"), ("install", "aws")],
            )
            .expect("connect url"),
            "https://app.cloudthinker.io/connectors?tab=builtin&install=aws&wsId=00000000-0000-0000-0000-000000000001"
        );
        assert_eq!(
            build_web_url("https://app.cloudthinker.io", WebPage::Incidents, None, &[])
                .expect("incidents url"),
            "https://app.cloudthinker.io/resolve/issues"
        );
    }
}
