use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{CtClient, login_command};
use crate::error::{CtError, CtResult};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatStreamEvent {
    Text { content: String },
    ToolStart { name: String },
    Interrupt,
    Error { message: String },
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamOutcome {
    Completed,
    Failed,
    Interrupted,
    NotActive,
    Disconnected,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RunOutcome {
    Success,
    Cancelled,
    Interrupt,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireStreamEvent {
    #[serde(rename = "TEXT_MESSAGE_CHUNK", alias = "TEXT_MESSAGE_CONTENT")]
    TextDelta {
        delta: String,
        role: Option<String>,
    },
    #[serde(rename = "TOOL_CALL_START", alias = "TOOL_CALL_CHUNK")]
    ToolCallStart {
        #[serde(rename = "toolCallName")]
        name: String,
    },
    #[serde(rename = "RUN_FINISHED")]
    RunFinished {
        outcome: Option<RunOutcome>,
    },
    #[serde(rename = "RUN_ERROR")]
    RunError {
        message: String,
    },
    Text {
        content: Option<String>,
    },
    FsE {
        name: Option<String>,
    },
    Interrupt {},
    Error {
        content: Option<String>,
    },
    Complete {},
    Stopped {},
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum WireFrame {
    Wrapped {
        stream_id: Option<String>,
        event: WireStreamEvent,
    },
    Direct(WireStreamEvent),
}

pub fn parse_sse_id_line(line: &str) -> Option<&str> {
    let payload = line.trim().strip_prefix("id:")?.trim();
    if payload.is_empty() {
        None
    } else {
        Some(payload)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct StreamFrame {
    stream_id: Option<String>,
    event: ChatStreamEvent,
    outcome: Option<StreamOutcome>,
}

fn parse_sse_frame(line: &str) -> Option<StreamFrame> {
    let payload = line.trim().strip_prefix("data:")?.trim();
    if payload.is_empty() {
        return None;
    }
    let frame: WireFrame = serde_json::from_str(payload).ok()?;
    let (stream_id, event) = match frame {
        WireFrame::Wrapped { stream_id, event } => {
            (stream_id.filter(|id| !id.trim().is_empty()), event)
        }
        WireFrame::Direct(event) => (None, event),
    };
    let (event, outcome) = match event {
        WireStreamEvent::TextDelta {
            role: Some(role), ..
        } if role != "assistant" => return None,
        WireStreamEvent::TextDelta { delta: content, .. }
        | WireStreamEvent::Text {
            content: Some(content),
        } if !content.is_empty() => (ChatStreamEvent::Text { content }, None),
        WireStreamEvent::ToolCallStart { name } | WireStreamEvent::FsE { name: Some(name) } => {
            (ChatStreamEvent::ToolStart { name }, None)
        }
        WireStreamEvent::FsE { name: None } => (
            ChatStreamEvent::ToolStart {
                name: "tool".into(),
            },
            None,
        ),
        WireStreamEvent::RunFinished {
            outcome: Some(RunOutcome::Interrupt),
        }
        | WireStreamEvent::Interrupt {} => {
            (ChatStreamEvent::Interrupt, Some(StreamOutcome::Interrupted))
        }
        WireStreamEvent::RunError { message } => (
            ChatStreamEvent::Error { message },
            Some(StreamOutcome::Failed),
        ),
        WireStreamEvent::Error { content } => (
            ChatStreamEvent::Error {
                message: content.unwrap_or_else(|| "The agent run reported an error.".into()),
            },
            None,
        ),
        WireStreamEvent::RunFinished {
            outcome: Some(RunOutcome::Success | RunOutcome::Cancelled) | None,
        }
        | WireStreamEvent::Complete {}
        | WireStreamEvent::Stopped {} => {
            (ChatStreamEvent::Complete, Some(StreamOutcome::Completed))
        }
        WireStreamEvent::TextDelta { .. }
        | WireStreamEvent::Text { .. }
        | WireStreamEvent::Other => return None,
    };
    Some(StreamFrame {
        stream_id,
        event,
        outcome,
    })
}

pub fn parse_sse_data_line(line: &str) -> Option<ChatStreamEvent> {
    parse_sse_frame(line).map(|frame| frame.event)
}

fn deliver_sse_line(
    line: &str,
    pending_sse_id: &mut Option<String>,
    seen_event_id: &mut Option<String>,
    on_event: &mut impl FnMut(ChatStreamEvent),
) -> Option<StreamOutcome> {
    if line.is_empty() {
        *pending_sse_id = None;
        return None;
    }
    let frame = parse_sse_frame(line)?;
    let id = frame.stream_id.or(pending_sse_id.take());
    if let Some((incoming, seen)) = id.as_deref().zip(seen_event_id.as_deref())
        && (incoming == seen
            || stream_position(incoming)
                .zip(stream_position(seen))
                .is_some_and(|(incoming, seen)| incoming <= seen))
    {
        return None;
    }
    on_event(frame.event);
    if id.is_some() {
        *seen_event_id = id;
    }
    frame.outcome
}

fn stream_position(id: &str) -> Option<(u64, u64)> {
    let (timestamp, sequence) = id.split_once('-')?;
    Some((timestamp.parse().ok()?, sequence.parse().ok()?))
}

impl CtClient {
    pub async fn stream_conversation_events<F>(
        &self,
        conversation_id: Uuid,
        last_event_id: Option<&str>,
        mut on_event: F,
    ) -> CtResult<(StreamOutcome, Option<String>)>
    where
        F: FnMut(ChatStreamEvent),
    {
        let access = self.access_token().await?;
        let resp = self
            .open_stream_attempt(&access, conversation_id, last_event_id)
            .await?;
        let resp = if resp.status().as_u16() == 401 && self.store.refresh_enabled() {
            let rotated = self.rotate(&access).await?;
            let retry = self
                .open_stream_attempt(&rotated.access_token, conversation_id, last_event_id)
                .await?;
            if retry.status().as_u16() == 401 {
                return Err(self.record_auth_failure(
                    &rotated.access_token,
                    CtError::Auth(format!(
                        "the API did not accept this sign-in; run `{}` to sign in again",
                        login_command(&self.base_url)
                    )),
                ));
            }
            self.accept_credential(&rotated.access_token);
            retry
        } else if resp.status().as_u16() == 401 {
            return Err(self.record_auth_failure(
                &access,
                CtError::Auth(format!(
                    "the API did not accept this sign-in; run `{}` to sign in again",
                    login_command(&self.base_url)
                )),
            ));
        } else {
            self.accept_credential(&access);
            resp
        };

        let status = resp.status().as_u16();
        if status == 404 {
            return Ok((StreamOutcome::NotActive, last_event_id.map(str::to_string)));
        }
        if status >= 400 {
            let err = crate::error::to_ct_error_at(
                cloudthinker_api::Error::<()>::UnexpectedResponse(resp),
                &self.base_url,
            )
            .await;
            return Err(self.reclassify(err));
        }

        const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
        const MAX_STREAM_BUFFER_BYTES: usize = 4 * 1024 * 1024;

        let mut resp = resp;
        let mut buffer: Vec<u8> = Vec::new();
        let mut seen_event_id = last_event_id.map(str::to_string);
        let mut pending_sse_id: Option<String> = None;
        loop {
            let chunk = match tokio::time::timeout(STREAM_IDLE_TIMEOUT, resp.chunk()).await {
                Ok(Ok(Some(chunk))) => chunk,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    return Err(CtError::Transport(format!("stream read failed: {e}")));
                }
                Err(_) => return Ok((StreamOutcome::Disconnected, seen_event_id)),
            };
            if buffer.len().saturating_add(chunk.len()) > MAX_STREAM_BUFFER_BYTES {
                return Err(CtError::Protocol(
                    "stream event exceeded maximum buffer size".into(),
                ));
            }
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|&byte| byte == b'\n') {
                let raw_line: Vec<u8> = buffer.drain(..=pos).collect();
                let line_bytes = raw_line
                    .strip_suffix(b"\n")
                    .unwrap_or(&raw_line)
                    .strip_suffix(b"\r")
                    .unwrap_or_else(|| raw_line.strip_suffix(b"\n").unwrap_or(&raw_line));
                let line = String::from_utf8_lossy(line_bytes);
                if let Some(id) = parse_sse_id_line(&line) {
                    pending_sse_id = Some(id.to_string());
                    continue;
                }
                if let Some(outcome) = deliver_sse_line(
                    &line,
                    &mut pending_sse_id,
                    &mut seen_event_id,
                    &mut on_event,
                ) {
                    return Ok((outcome, seen_event_id));
                }
            }
        }
        if let Some(outcome) = deliver_sse_line(
            &String::from_utf8_lossy(&buffer),
            &mut pending_sse_id,
            &mut seen_event_id,
            &mut on_event,
        ) {
            return Ok((outcome, seen_event_id));
        }
        Ok((StreamOutcome::Disconnected, seen_event_id))
    }

    async fn open_stream_attempt(
        &self,
        access: &str,
        conversation_id: Uuid,
        last_event_id: Option<&str>,
    ) -> CtResult<reqwest::Response> {
        let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {access}"))
            .map_err(|e| CtError::Auth(format!("invalid token header: {e}")))?;
        bearer.set_sensitive(true);
        let url = format!(
            "{}/api/v1/autonomous-agents/chat/{conversation_id}/reconnect-stream",
            self.base_url
        );
        let http = crate::tls::http_client_builder()
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| CtError::Transport(format!("stream client build: {e}")))?;
        let mut req = http
            .get(url)
            .header(reqwest::header::AUTHORIZATION, bearer)
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if let Some(event_id) = last_event_id {
            req = req.header("Last-Event-ID", event_id);
        }
        req.send()
            .await
            .map_err(|e| CtError::Transport(format!("failed opening chat stream: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::store::EnvTokenStore;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn parses_text_tool_interrupt_error_and_complete_sse_lines() {
        assert_eq!(parse_sse_id_line("id: 1700000000-0"), Some("1700000000-0"));
        assert_eq!(parse_sse_id_line("id:   "), None);
        assert_eq!(
            parse_sse_frame(
                r#"data: {"stream_id":"1700000000-1","event":{"type":"text","content":"Xin chào"}}"#
            ),
            Some(StreamFrame {
                stream_id: Some("1700000000-1".into()),
                event: ChatStreamEvent::Text {
                    content: "Xin chào".into()
                },
                outcome: None,
            })
        );
        assert_eq!(
            parse_sse_frame(r#"data: {"stream_id":"1700000000-2","event":{"type":"heartbeat"}}"#),
            None
        );
        assert_eq!(
            parse_sse_data_line(r#"data: {"type":"text","content":"Hello "}"#),
            Some(ChatStreamEvent::Text {
                content: "Hello ".into()
            })
        );
        assert_eq!(
            parse_sse_data_line(r#"data: {"type":"fs_e","name":"execute_command"}"#),
            Some(ChatStreamEvent::ToolStart {
                name: "execute_command".into()
            })
        );
        assert_eq!(
            parse_sse_data_line(r#"data: {"type":"interrupt","content":{}}"#),
            Some(ChatStreamEvent::Interrupt)
        );
        assert_eq!(
            parse_sse_data_line(r#"data: {"type":"error","content":"boom"}"#),
            Some(ChatStreamEvent::Error {
                message: "boom".into()
            })
        );
        assert_eq!(
            parse_sse_data_line(r#"data: {"type":"complete"}"#),
            Some(ChatStreamEvent::Complete)
        );
        assert_eq!(parse_sse_data_line(r#"data: {"type":"heartbeat"}"#), None);
        assert_eq!(parse_sse_data_line(": keepalive"), None);
    }

    #[tokio::test]
    async fn reconnect_sends_last_event_id_and_tracks_cursor() {
        let server = MockServer::start().await;
        let conv_id = Uuid::new_v4();
        let endpoint = format!("/api/v1/autonomous-agents/chat/{conv_id}/reconnect-stream");

        Mock::given(method("GET"))
            .and(path(&endpoint))
            .and(header("Last-Event-ID", "100-0"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(
                        "data: {\"stream_id\":\"101-0\",\"event\":{\"type\":\"text\",\"content\":\"Xin chào\"}}\n\ndata: {\"stream_id\":\"102-0\",\"event\":{\"type\":\"heartbeat\"}}\n\ndata: {\"stream_id\":\"103-0\",\"event\":{\"type\":\"complete\"}}\n\n",
                    ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = CtClient::new(
            server.uri(),
            std::sync::Arc::new(EnvTokenStore::with_token("tok")),
        )
        .unwrap();
        let mut received = Vec::new();
        let (outcome, cursor) = client
            .stream_conversation_events(conv_id, Some("100-0"), |ev| received.push(ev))
            .await
            .unwrap();
        assert_eq!(outcome, StreamOutcome::Completed);
        assert_eq!(cursor.as_deref(), Some("103-0"));
        assert_eq!(
            received,
            vec![
                ChatStreamEvent::Text {
                    content: "Xin chào".into()
                },
                ChatStreamEvent::Complete
            ]
        );
    }

    const REPLAY: &str = include_str!("../../tests/fixtures/chat-replay.sse");
    const AG_UI_REPLAY: &str = concat!(
        include_str!("../../tests/fixtures/chat-replay-ag-ui.sse"),
        "\n"
    );
    const START_CURSOR: &str = "1699999999999-0";

    async fn replay(
        client: &CtClient,
        server: &MockServer,
        conversation_id: Uuid,
        cursor: &str,
        body: String,
        events: &mut Vec<ChatStreamEvent>,
    ) -> (StreamOutcome, String) {
        let endpoint = format!("/api/v1/autonomous-agents/chat/{conversation_id}/reconnect-stream");
        let response = Mock::given(method("GET"))
            .and(path(endpoint))
            .and(header("Last-Event-ID", cursor))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .expect(1)
            .mount_as_scoped(server)
            .await;

        let (outcome, cursor) = client
            .stream_conversation_events(conversation_id, Some(cursor), |event| events.push(event))
            .await
            .unwrap();
        drop(response);
        (outcome, cursor.unwrap())
    }

    #[tokio::test]
    async fn reconnect_replays_chat_without_redelivering_events() {
        verify_replay(REPLAY).await;
        verify_replay(AG_UI_REPLAY).await;
    }

    async fn verify_replay(body: &str) {
        let server = MockServer::start().await;
        let client = CtClient::new(
            server.uri(),
            std::sync::Arc::new(EnvTokenStore::with_token("replay-test-token")),
        )
        .unwrap();
        let conversation_id = Uuid::new_v4();
        let frames: Vec<_> = body.split_inclusive("\n\n").collect();
        let tool_started = ChatStreamEvent::ToolStart {
            name: "computer_cli_read".into(),
        };
        let interrupt = ChatStreamEvent::Interrupt;
        let answer = ChatStreamEvent::Text {
            content: "Replay finished.".into(),
        };
        let complete = ChatStreamEvent::Complete;
        let delivered = [
            None,
            None,
            Some(tool_started),
            Some(interrupt),
            None,
            None,
            Some(answer),
            Some(complete),
        ];
        assert_eq!(frames.len(), delivered.len());

        for (start, end, starting_cursor, terminal) in [
            (0, 4, START_CURSOR, StreamOutcome::Interrupted),
            (4, 8, "1700000000000-3", StreamOutcome::Completed),
        ] {
            for split in start..end {
                let mut events = Vec::new();
                let interrupted_bytes = frames[start..split].concat()
                    + frames[split].trim_end().strip_suffix('}').unwrap();
                let (outcome, cursor) = replay(
                    &client,
                    &server,
                    conversation_id,
                    starting_cursor,
                    interrupted_bytes,
                    &mut events,
                )
                .await;
                assert_eq!(outcome, StreamOutcome::Disconnected, "split {split}");
                let expected_prefix: Vec<_> =
                    delivered[start..split].iter().flatten().cloned().collect();
                assert_eq!(events, expected_prefix, "split {split}");
                let last_delivery = (start..split).rfind(|&index| delivered[index].is_some());
                let expected_cursor = last_delivery.map_or_else(
                    || starting_cursor.to_owned(),
                    |index| format!("1700000000000-{index}"),
                );
                assert_eq!(cursor, expected_cursor, "split {split}");

                let resume = start.saturating_sub(1);
                let duplicated_bytes: String = frames[resume..end]
                    .iter()
                    .flat_map(|frame| [*frame, *frame])
                    .collect();
                let (outcome, final_cursor) = replay(
                    &client,
                    &server,
                    conversation_id,
                    &cursor,
                    duplicated_bytes,
                    &mut events,
                )
                .await;
                assert_eq!(outcome, terminal, "split {split}");
                assert_eq!(final_cursor, format!("1700000000000-{}", end - 1));
                let expected: Vec<_> = delivered[start..end].iter().flatten().cloned().collect();
                assert_eq!(events, expected, "split {split}");

                if terminal == StreamOutcome::Completed {
                    let (outcome, cursor) = replay(
                        &client,
                        &server,
                        conversation_id,
                        &final_cursor,
                        body.to_owned(),
                        &mut events,
                    )
                    .await;
                    assert_eq!(outcome, StreamOutcome::Disconnected);
                    assert_eq!(cursor, final_cursor);
                    assert_eq!(events, expected, "completed replay after split {split}");
                }
            }
        }
    }
}
