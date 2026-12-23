pub const LOGIN_MODE_ENV_VAR: &str = "CLOUDTHINKER_LOGIN";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginEnvironment {
    pub device_auth_flag: bool,
    pub mode_override: Option<String>,
    pub ssh: bool,
    pub browser_helper: bool,
    pub display: bool,
    pub wsl: bool,
    pub platform: Platform,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFlow {
    Browser,
    Device,
    HeadlessDevice(&'static str),
}

impl LoginEnvironment {
    pub fn from_process(device_auth_flag: bool) -> Self {
        let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let ssh = set("SSH_CONNECTION") || set("SSH_CLIENT") || set("SSH_TTY");
        Self {
            device_auth_flag,
            mode_override: std::env::var(LOGIN_MODE_ENV_VAR).ok(),
            ssh,
            browser_helper: set("BROWSER") && (!ssh || set("VSCODE_IPC_HOOK_CLI")),
            display: set("DISPLAY") || set("WAYLAND_DISPLAY"),
            wsl: set("WSL_DISTRO_NAME") || set("WSL_INTEROP"),
            platform: if cfg!(target_os = "linux") {
                Platform::Linux
            } else {
                Platform::Other
            },
        }
    }
}

pub fn explicit(environment: &LoginEnvironment) -> Option<LoginFlow> {
    if environment.device_auth_flag {
        return Some(LoginFlow::Device);
    }
    match environment
        .mode_override
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("browser") => Some(LoginFlow::Browser),
        Some("device") => Some(LoginFlow::Device),
        _ => None,
    }
}

pub fn choose(environment: &LoginEnvironment) -> LoginFlow {
    if let Some(flow) = explicit(environment) {
        return flow;
    }
    if environment.browser_helper || environment.wsl {
        return LoginFlow::Browser;
    }
    if environment.ssh {
        return LoginFlow::HeadlessDevice("SSH session");
    }
    if environment.platform == Platform::Linux && !environment.display {
        return LoginFlow::HeadlessDevice("no display");
    }
    LoginFlow::Browser
}

pub fn switch_line(reason: &str) -> String {
    format!(
        "No local browser detected ({reason}). Using device-code login. Set {LOGIN_MODE_ENV_VAR}=browser to use the browser callback instead."
    )
}
