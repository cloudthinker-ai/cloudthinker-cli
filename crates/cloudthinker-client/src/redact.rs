const MIN_ENV_VALUE: usize = 8;
const MIN_USER: usize = 3;
const FILE_SUFFIXES: &[&str] = &[
    "json", "log", "rs", "md", "txt", "toml", "sh", "lock", "yml", "yaml", "so", "dll", "exe",
    "js", "ts", "py", "conf", "cfg", "pem", "crt", "key", "tmp", "bak", "db", "sock", "pid", "zip",
    "gz", "tar", "tgz", "xz", "html", "css", "png", "jpg", "rb", "go", "dylib",
];
const SECRET_HEADERS: [&str; 3] = ["authorization", "cookie", "x-api-key"];

/// The one filter for everything a report shows, saves, or sends.
#[derive(Debug, Clone)]
pub struct Redactor {
    home: Option<String>,
    users: Vec<String>,
    env_values: Vec<String>,
    hosts: bool,
}

impl Redactor {
    pub fn new(hosts: bool) -> Self {
        let home = dirs::home_dir()
            .and_then(|path| path.to_str().map(str::to_owned))
            .filter(|home| home.len() > 1);
        let mut env_values: Vec<String> = std::env::vars_os()
            .filter(|(name, _)| name != "_")
            .filter_map(|(_, value)| value.into_string().ok())
            .filter(|value| value.len() >= MIN_ENV_VALUE)
            .collect();
        env_values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        env_values.dedup();
        let home_name = home
            .as_deref()
            .and_then(|home| home.rsplit(['/', '\\']).next())
            .map(str::to_owned);
        let mut users: Vec<String> = ["USER", "USERNAME", "LOGNAME"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok())
            .chain(home_name)
            .filter(|user| user.len() >= MIN_USER)
            .collect();
        users.sort();
        users.dedup();
        Self {
            home,
            users,
            env_values,
            hosts,
        }
    }

    pub fn for_report() -> Self {
        Self::new(true)
    }

    pub fn apply_line(&self, text: &str) -> String {
        quoted(&self.apply(text))
    }

    pub fn apply(&self, text: &str) -> String {
        let mut out = text.to_owned();
        if let Some(home) = &self.home {
            out = out.replace(home.as_str(), "~");
        }
        for value in &self.env_values {
            out = out.replace(value.as_str(), "<env>");
        }
        let out = token_runs(&bearer_words(&header_values(&out)));
        let out = user_runs(&emails(&out), &self.users);
        if self.hosts {
            host_runs(&ipv6(&url_hosts(&out)))
        } else {
            out
        }
    }
}

fn header_cut(line: &str) -> Option<usize> {
    let lower = line.to_ascii_lowercase();
    for name in SECRET_HEADERS {
        let mut from = 0;
        while let Some(found) = lower[from..].find(name) {
            let end = from + found + name.len();
            let rest = line[end..].trim_start_matches(['"', '\'', ' ']);
            if let Some(value) = rest.strip_prefix([':', '=']) {
                return Some(line.len() - value.len());
            }
            from = end;
        }
    }
    None
}

fn header_values(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let body = line.trim_end_matches(['\r', '\n']);
            match header_cut(body) {
                Some(cut) => format!("{} <redacted>{}", &body[..cut], &line[body.len()..]),
                None => line.to_owned(),
            }
        })
        .collect()
}

fn bearer_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut after_bearer = false;
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end_matches(char::is_whitespace);
        let space = &piece[word.len()..];
        if word.is_empty() {
            out.push_str(space);
        } else if after_bearer {
            out.push_str("<token>");
            out.push_str(space);
            after_bearer = false;
        } else {
            after_bearer = word
                .trim_start_matches(['"', '\''])
                .eq_ignore_ascii_case("bearer");
            out.push_str(word);
            out.push_str(space);
        }
    }
    out
}

fn is_run_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
}

fn map_runs(text: &str, mut each: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start: Option<usize> = None;
    let mut flush = |out: &mut String, run: &str| match each(run) {
        Some(replacement) => out.push_str(&replacement),
        None => out.push_str(run),
    };
    for (index, character) in text.char_indices() {
        match (is_run_char(character), start) {
            (true, None) => start = Some(index),
            (false, Some(from)) => {
                flush(&mut out, &text[from..index]);
                out.push(character);
                start = None;
            }
            (false, None) => out.push(character),
            (true, Some(_)) => {}
        }
    }
    if let Some(from) = start {
        flush(&mut out, &text[from..]);
    }
    out
}

const REDACTED_TOKEN_PREFIXES: &[&str] = &["ct_pat_", "ct_sat_", "ct_wit_", "ct_oat_", "ct_ort_"];

fn token_runs(text: &str) -> String {
    map_runs(text, |run| {
        if let Some(at) = REDACTED_TOKEN_PREFIXES
            .iter()
            .filter_map(|prefix| run.find(prefix))
            .min()
        {
            return Some(format!("{}<token>", &run[..at]));
        }
        let jwt = run.starts_with("eyJ") && run.matches('.').count() == 2;
        jwt.then(|| "<token>".to_owned())
    })
}

fn url_hosts(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '<' | '>' | ')')
            })
            .unwrap_or(tail.len());
        out.push_str("<host>");
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn is_hostname(run: &str) -> bool {
    let run = run.trim_end_matches('.');
    let parts: Vec<&str> = run.split('.').collect();
    if parts.len() < 2 || parts.iter().any(|part| part.is_empty()) {
        return false;
    }
    let Some(last) = parts.last() else {
        return false;
    };
    let ipv4 = parts.len() == 4
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    let named = last.len() >= 2
        && last.bytes().all(|b| b.is_ascii_alphabetic())
        && !FILE_SUFFIXES.contains(&last.to_ascii_lowercase().as_str())
        && parts.iter().all(|part| !part.contains('_'));
    ipv4 || named
}

fn host_runs(text: &str) -> String {
    map_runs(text, |run| is_hostname(run).then(|| "<host>".to_owned()))
}

fn user_runs(text: &str, users: &[String]) -> String {
    if users.is_empty() {
        return text.to_owned();
    }
    map_runs(text, |run| {
        users
            .iter()
            .any(|user| user.eq_ignore_ascii_case(run))
            .then(|| "<user>".to_owned())
    })
}

fn is_email_char(character: char) -> bool {
    is_run_char(character) || character == '+'
}

fn emails(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        let start = rest[..at]
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_email_char(*c))
            .last()
            .map_or(at, |(index, _)| index);
        let end = rest[at + 1..]
            .char_indices()
            .find(|(_, c)| !is_run_char(*c))
            .map_or(rest.len(), |(index, _)| at + 1 + index);
        let domain = rest[at + 1..end].trim_end_matches('.');
        out.push_str(&rest[..start]);
        if start < at && domain.contains('.') {
            out.push_str("<email>");
            out.push_str(&rest[at + 1 + domain.len()..end]);
        } else {
            out.push_str(&rest[start..end]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn ipv6(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start: Option<usize> = None;
    let candidate = |c: char| c.is_ascii_hexdigit() || matches!(c, ':' | '.');
    let flush = |out: &mut String, run: &str| {
        let address = run.trim_end_matches(['.', ':']);
        let groups = address.split(':').filter(|group| !group.is_empty()).count();
        if address.len() >= 6
            && groups >= 2
            && address.matches(':').count() >= 2
            && address.parse::<std::net::Ipv6Addr>().is_ok()
        {
            out.push_str("<ip>");
            out.push_str(&run[address.len()..]);
        } else {
            out.push_str(run);
        }
    };
    for (index, character) in text.char_indices() {
        match (candidate(character), start) {
            (true, None) => start = Some(index),
            (false, Some(from)) => {
                flush(&mut out, &text[from..index]);
                out.push(character);
                start = None;
            }
            (false, None) => out.push(character),
            (true, Some(_)) => {}
        }
    }
    if let Some(from) = start {
        flush(&mut out, &text[from..]);
    }
    out
}

fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(['"', '\'', '`']) {
        let quote = &rest[open..open + 1];
        let after = &rest[open + 1..];
        let Some(close) = after.find(quote) else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push_str(quote);
        out.push_str("<text>");
        out.push_str(quote);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::Redactor;

    fn report_redactor() -> Redactor {
        Redactor {
            home: Some("/home/jane.doe".to_owned()),
            users: vec!["jane.doe".to_owned()],
            env_values: vec!["s3cr3t-env-value".to_owned()],
            hosts: true,
        }
    }

    #[test]
    fn each_kind_of_personal_or_secret_text_is_removed() {
        let redactor = report_redactor();
        let cases = [
            ("Authorization: Bearer abc", "abc"),
            ("retry with Bearer opaque-token-1", "opaque-token-1"),
            ("cookie: session=abc123", "session=abc123"),
            ("token ct_pat_PLANTED99", "ct_pat_PLANTED99"),
            ("token ct_sat_PLANTED99", "ct_sat_PLANTED99"),
            ("token ct_wit_PLANTED99", "ct_wit_PLANTED99"),
            ("token ct_oat_PLANTED99", "ct_oat_PLANTED99"),
            ("token ct_ort_PLANTED99", "ct_ort_PLANTED99"),
            ("jwt eyJhbGciOi.eyJzdWIiOi.c2ln", "eyJhbGciOi"),
            ("value s3cr3t-env-value set", "s3cr3t-env-value"),
            ("file /home/jane.doe/notes.txt", "/home/jane.doe"),
            ("signed in as jane.doe", "jane.doe"),
            ("mail jane@example.com now", "jane@example.com"),
            ("reach https://acme.internal:8443/api", "acme.internal"),
            ("server git.acme-corp.com is down", "acme-corp.com"),
            ("from 10.20.30.40 port 22", "10.20.30.40"),
            (
                "from fe80::1ff:fe23:4567:890a here",
                "fe80::1ff:fe23:4567:890a",
            ),
        ];
        for (input, secret) in cases {
            let out = redactor.apply(input);
            assert!(!out.contains(secret), "{secret} survived in {out}");
        }
    }

    #[test]
    fn quoted_names_leave_error_lines() {
        let out = report_redactor().apply_line("Workspace \"Acme Prod\" not found in 'eu-team'");
        assert_eq!(out, "Workspace \"<text>\" not found in '<text>'");
    }

    #[test]
    fn ordinary_words_and_file_names_stay() {
        let line = "panic at src/main.rs:12 in chat.rs: 10:20:30 time, reqwest::Error";
        assert_eq!(report_redactor().apply(line), line);
    }
}
