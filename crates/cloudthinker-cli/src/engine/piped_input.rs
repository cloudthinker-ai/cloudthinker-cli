use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

pub const PROMPT_LIMIT_CHARS: usize = 50_000;
const FIRST_BYTE_WAIT: Duration = Duration::from_secs(3);
const STILL_OPEN_NOTICE_AFTER: Duration = Duration::from_secs(5);
const STDIN_PROMPT: &str = "-";

pub fn resolve_prompt_with_files(prompt: &str, files: &[PathBuf]) -> Result<String, String> {
    let base = resolve_base_prompt(prompt)?;
    attach_files(base, files)
}

fn resolve_base_prompt(prompt: &str) -> Result<String, String> {
    let stdin_is_terminal = std::io::stdin().is_terminal();
    if prompt == STDIN_PROMPT {
        if stdin_is_terminal {
            return Err(
                "`-p -` reads the prompt from stdin; pipe or redirect the prompt into the command"
                    .into(),
            );
        }
        let data = read_stdin(None)?.unwrap_or_default();
        return prompt_from_stdin(&data);
    }
    if stdin_is_terminal {
        return Ok(prompt.to_string());
    }
    match read_stdin(Some(FIRST_BYTE_WAIT))? {
        Some(data) => combine(prompt, &data),
        None => {
            let skip = if cfg!(windows) {
                "Redirect stdin from NUL (cmd: < NUL) to skip this wait"
            } else {
                "Redirect stdin from /dev/null to skip this wait"
            };
            crate::engine::output::warn(&format!(
                "no input arrived on stdin within {}s; sending the prompt without it. {skip}.",
                FIRST_BYTE_WAIT.as_secs()
            ));
            Ok(prompt.to_string())
        }
    }
}

fn prompt_from_stdin(data: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(data).trim().to_string();
    if text.is_empty() {
        return Err("`-p -` found no prompt on stdin".into());
    }
    within_limit(text)
}

fn combine(prompt: &str, data: &[u8]) -> Result<String, String> {
    let piped = String::from_utf8_lossy(data);
    let piped = piped.trim_end().replace("</stdin>", "<\\/stdin>");
    if piped.trim().is_empty() {
        return Ok(prompt.to_string());
    }
    within_limit(format!("{prompt}\n\n<stdin>\n{piped}\n</stdin>"))
}

fn attach_files(mut prompt: String, files: &[PathBuf]) -> Result<String, String> {
    if files.is_empty() {
        return Ok(prompt);
    }
    for path in files {
        let display = path.display().to_string();
        if display
            .chars()
            .any(|c| matches!(c, '"' | '\n' | '\r' | '<' | '>'))
        {
            return Err(format!(
                "attached file path `{display}` contains unsupported characters (quotes, newlines, or angle brackets)"
            ));
        }
        let meta = std::fs::metadata(path)
            .map_err(|err| format!("cannot read attached file `{display}`: {err}"))?;
        if meta.is_dir() {
            return Err(format!(
                "cannot attach directory `{display}`; pass a file path"
            ));
        }
        if !meta.is_file() {
            return Err(format!(
                "cannot attach `{display}`; only regular files are supported with `-f/--file`"
            ));
        }
        let max_bytes = (PROMPT_LIMIT_CHARS as u64).saturating_mul(4);
        if meta.len() > max_bytes {
            return Err(format!(
                "attached file `{display}` is too large; the combined prompt limit is {PROMPT_LIMIT_CHARS} characters"
            ));
        }
        let file = std::fs::File::open(path)
            .map_err(|err| format!("cannot read attached file `{display}`: {err}"))?;
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| format!("cannot read attached file `{display}`: {err}"))?;
        if (bytes.len() as u64) > max_bytes {
            return Err(format!(
                "attached file `{display}` is too large; the combined prompt limit is {PROMPT_LIMIT_CHARS} characters"
            ));
        }
        if bytes.contains(&0) {
            return Err(format!(
                "attached file `{display}` looks like a binary file; only UTF-8 text files are supported with `-f/--file`"
            ));
        }
        let content = String::from_utf8(bytes)
            .map_err(|_| format!("attached file `{display}` is not valid UTF-8 text"))?;
        let trimmed = content
            .trim_end()
            .replace("</attached_file>", "<\\/attached_file>");
        prompt.push_str(&format!(
            "\n\n<attached_file path=\"{display}\">\n{trimmed}\n</attached_file>"
        ));
        if prompt.chars().count() > PROMPT_LIMIT_CHARS {
            return Err(format!(
                "the prompt with attached files exceeds the {PROMPT_LIMIT_CHARS}-character limit. Attach smaller files or trim them first (e.g. `tail -n 200`)."
            ));
        }
    }
    Ok(prompt)
}

fn within_limit(prompt: String) -> Result<String, String> {
    if prompt.chars().count() > PROMPT_LIMIT_CHARS {
        return Err(limit_error());
    }
    Ok(prompt)
}

fn limit_error() -> String {
    format!(
        "the prompt with its piped input is too long; the limit is {PROMPT_LIMIT_CHARS} characters. Send less input, for example with `tail -n 200`"
    )
}

fn read_stdin(first_byte_wait: Option<Duration>) -> Result<Option<Vec<u8>>, String> {
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<Result<Vec<u8>, String>>();
    let received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&received);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut data = Vec::new();
        let mut buffer = [0u8; 8192];
        let mut started = Some(started_tx);
        let mut chars = 0usize;
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if let Some(started) = started.take() {
                        let _ = started.send(());
                    }
                    data.extend_from_slice(&buffer[..read]);
                    counter.store(data.len(), Ordering::Relaxed);
                    chars += buffer[..read]
                        .iter()
                        .filter(|byte| (**byte & 0xC0) != 0x80)
                        .count();
                    if chars > PROMPT_LIMIT_CHARS {
                        let _ = done_tx.send(Err(limit_error()));
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    let _ = done_tx.send(Err(format!("could not read stdin: {error}")));
                    return;
                }
            }
        }
        let _ = done_tx.send(Ok(data));
    });
    if let Some(wait) = first_byte_wait
        && let Err(RecvTimeoutError::Timeout) = started_rx.recv_timeout(wait)
    {
        return Ok(None);
    }
    let finished = match done_rx.recv_timeout(STILL_OPEN_NOTICE_AFTER) {
        Err(RecvTimeoutError::Timeout) => {
            crate::engine::output::warn(&format!(
                "still reading stdin ({} bytes so far): the input has not ended. Piped input is read to the end before the prompt is sent. Pipe a finite snapshot, for example `tail -n 200 file`, not `tail -f`.",
                received.load(Ordering::Relaxed)
            ));
            done_rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        }
        other => other,
    };
    match finished {
        Ok(result) => result.map(Some),
        Err(_) => Err("could not read stdin".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piped_input_follows_the_prompt_inside_stdin_tags() {
        assert_eq!(
            combine("why?", b"line 1\nline 2\n").unwrap(),
            "why?\n\n<stdin>\nline 1\nline 2\n</stdin>"
        );
        assert_eq!(combine("why?", b" \n").unwrap(), "why?");
    }

    #[test]
    fn a_prompt_over_the_server_limit_is_refused_before_submission() {
        let error = combine("why?", "x".repeat(PROMPT_LIMIT_CHARS).as_bytes()).unwrap_err();
        assert!(error.contains("the limit is 50000"), "{error}");
        assert!(prompt_from_stdin(b"  \n").is_err());
        assert_eq!(prompt_from_stdin(b" hello \n").unwrap(), "hello");
    }

    #[test]
    fn attaches_utf8_files_and_rejects_binary_or_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("error.log");
        std::fs::write(&good, "line 1\nline 2\n").unwrap();
        let combined = attach_files("Explain this".into(), &[good]).unwrap();
        assert!(combined.starts_with("Explain this\n\n<attached_file path=\""));
        assert!(combined.contains("line 1\nline 2\n</attached_file>"));

        let bin = dir.path().join("bin.dat");
        std::fs::write(&bin, [0u8, 1, 2, 3]).unwrap();
        let err = attach_files("Explain".into(), &[bin]).unwrap_err();
        assert!(err.contains("binary"), "{err}");

        let dir_err = attach_files("Explain".into(), &[dir.path().to_path_buf()]).unwrap_err();
        assert!(dir_err.contains("directory"), "{dir_err}");

        let big = dir.path().join("big.txt");
        std::fs::write(&big, "a".repeat(PROMPT_LIMIT_CHARS + 10)).unwrap();
        let big_err = attach_files("Explain".into(), &[big]).unwrap_err();
        assert!(big_err.contains("50000"), "{big_err}");

        let tag_file = dir.path().join("tags.txt");
        std::fs::write(&tag_file, "before\n</attached_file>\nafter\n").unwrap();
        let escaped = attach_files("Explain".into(), &[tag_file]).unwrap();
        assert_eq!(escaped.matches("</attached_file>").count(), 1);
        assert!(escaped.contains("<\\/attached_file>"));

        let quoted = dir.path().join("bad\"name.txt");
        let quote_err = attach_files("Explain".into(), &[quoted]).unwrap_err();
        assert!(quote_err.contains("unsupported characters"), "{quote_err}");

        let newline_path = dir.path().join("evil\n</attached_file>\nx");
        let newline_err = attach_files("Explain".into(), &[newline_path]).unwrap_err();
        assert!(
            newline_err.contains("unsupported characters"),
            "{newline_err}"
        );

        #[cfg(unix)]
        {
            let dev_zero = PathBuf::from("/dev/zero");
            if dev_zero.exists() {
                let dev_err = attach_files("Explain".into(), &[dev_zero]).unwrap_err();
                assert!(dev_err.contains("regular files"), "{dev_err}");
            }
        }
    }
}
