use cloudthinker_client::{CredentialProvenance, CredentialSource, CtError};

pub const OPENING_LOGIN: &str = "You are not logged in. Opening the CloudThinker login now.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    LogInFirst,
    ReplaceEnvToken,
    RenewStoredLogin,
}

impl Hint {
    pub fn text(self, login: &str) -> String {
        match self {
            Hint::LogInFirst => {
                format!("Run `{login}` on a machine with a browser, then run this command again.")
            }
            Hint::ReplaceEnvToken => format!(
                "The credential in CLOUDTHINKER_TOKEN is rejected. Replace it, or unset it and run `{login}`."
            ),
            Hint::RenewStoredLogin => {
                format!("Your stored login was rejected. Run `{login}` to renew it, then retry.")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Report,
    Tell(Hint),
    LogIn,
}

pub fn needs_login(error: &CtError) -> bool {
    match error {
        CtError::Auth(_) | CtError::ObsoleteCredentials { .. } => true,
        CtError::Api { status, .. } => *status == 401,
        _ => false,
    }
}

pub fn explain(error: &CtError, plan: Plan, login: &str) -> Option<(String, String)> {
    match plan {
        Plan::Report => None,
        Plan::Tell(hint) => Some((error.to_string(), hint.text(login))),
        Plan::LogIn => Some((error.to_string(), OPENING_LOGIN.to_string())),
    }
}

pub fn plan(error: &CtError, provenance: CredentialProvenance, interactive: bool) -> Plan {
    if !needs_login(error) {
        return Plan::Report;
    }
    if matches!(
        provenance,
        CredentialProvenance::Present(CredentialSource::Environment)
            | CredentialProvenance::Stale(CredentialSource::Environment)
    ) {
        return Plan::Tell(Hint::ReplaceEnvToken);
    }
    if !interactive {
        if provenance == CredentialProvenance::Stale(CredentialSource::Stored) {
            return Plan::Tell(Hint::RenewStoredLogin);
        }
        return Plan::Tell(Hint::LogInFirst);
    }
    Plan::LogIn
}
