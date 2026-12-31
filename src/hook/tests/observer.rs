//! The opt-in session-end observer (#1276), against a model that is a thread on the loopback interface.
use super::super::observer::{drain, on_session_end};
use super::*;

use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

struct Model {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

/// Answers every request with `content` as the assistant's message.
fn model(content: &str) -> Model {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let body = json!({"choices": [{"message": {"content": content}}]}).to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut sent = vec![0; length];
            reader.read_exact(&mut sent).unwrap();
            seen.lock().unwrap().push(String::from_utf8(sent).unwrap());
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    Model { url, requests }
}

struct World {
    _tmp: tempfile::TempDir,
    state: PathBuf,
    repo: PathBuf,
    transcript: PathBuf,
    settings: Settings,
}

fn line(role: &str, text: &str) -> String {
    json!({"type": role, "message": {"role": role, "content": text}}).to_string() + "\n"
}

fn world(url: &str) -> World {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let repo = tmp.path().join("observed");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    // A scratch folder outside git has no project of its own.
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(init.success());
    let transcript = tmp.path().join("session.jsonl");
    fs::write(
        &transcript,
        line("user", "We always release on Tuesdays from now on."),
    )
    .unwrap();
    let settings = Settings {
        observer: true,
        observer_endpoint: url.into(),
        resident: false,
        ..Default::default()
    };
    World {
        _tmp: tmp,
        state,
        repo,
        transcript,
        settings,
    }
}

impl World {
    fn event(&self, session: &str) -> Value {
        json!({"hook_event_name": "SessionEnd", "session_id": session,
            "cwd": self.repo, "transcript_path": self.transcript})
    }

    /// The hook half; returns how often it would have started a worker.
    fn end(&self, session: &str) -> usize {
        let spawned = Cell::new(0);
        let event = self.event(session);
        on_session_end(
            &self.state,
            &self.settings,
            &Event::normalize(&event),
            false,
            || {
                spawned.set(spawned.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        spawned.get()
    }

    fn run(&self, session: &str) {
        self.end(session);
        drain(&self.state, &self.settings);
    }

    /// `(kind, text, scope, session, observed_at, status)` of every stored memory, oldest first.
    fn memories(&self) -> Vec<[String; 6]> {
        let db = self.settings.db(&self.state);
        if !db.exists() {
            return Vec::new();
        }
        let c = crate::app::open(&db, false).unwrap();
        let mut q = c
            .prepare(
                "SELECT m.kind, ch.text, m.scope, coalesce(m.session,''), m.observed_at, s.status
                 FROM memories m JOIN sources s ON s.id=m.source_id
                 JOIN chunks ch ON ch.source_id=s.id ORDER BY s.id",
            )
            .unwrap();
        q.query_map([], |r| {
            Ok([
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ])
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.state.join("memory-hook/hook.log")).unwrap_or_default()
    }
}

const ONE_FACT: &str =
    r#"{"memories":[{"kind":"fact","text":"The observed project releases on Tuesdays."}]}"#;

#[test]
fn off_by_default_writes_starts_and_sends_nothing() {
    let model = model(ONE_FACT);
    let mut w = world(&model.url);
    assert!(!Settings::default().observer);
    w.settings.observer = false;
    assert_eq!(w.end("s1"), 0);
    assert_eq!(handle(&w.state, &w.settings, &w.event("s1")).unwrap(), None);
    drain(&w.state, &w.settings);
    assert_eq!(fs::read_dir(&w.state).unwrap().count(), 0);
    assert!(model.requests.lock().unwrap().is_empty());
}

#[test]
fn remote_endpoints_fail_closed() {
    let model = model(ONE_FACT);
    let mut w = world(&model.url);
    let refused = |s: &Settings| {
        let event = w.event("remote");
        on_session_end(&w.state, s, &Event::normalize(&event), false, || {
            panic!("a refused endpoint must not start a worker")
        })
        .unwrap_err()
        .to_string()
    };
    let mut s = Settings {
        observer: true,
        observer_endpoint: "https://models.example.com/v1/chat/completions".into(),
        ..Default::default()
    };
    assert!(refused(&s).contains("observer_allow_remote is off"));
    s.observer_allow_remote = true;
    assert!(refused(&s).contains("does not name it"));
    s.observer_remote_host = "other.example.com".into();
    assert!(refused(&s).contains("does not name it"));
    s.observer_remote_host = "models.example.com".into();
    s.observer_endpoint = "http://models.example.com/v1/chat/completions".into();
    assert!(refused(&s).contains("not https"));
    s.observer_endpoint = "http://127.0.0.1@models.example.com/v1".into();
    assert!(refused(&s).contains("credentials"));
    // Nothing was marked or queued by any refusal.
    assert!(!w.state.join("memory-hook").exists());

    s.observer_endpoint = "https://models.example.com/v1/chat/completions".into();
    w.settings = s;
    assert_eq!(
        w.end("remote"),
        1,
        "all three keys authorize the named host"
    );
    assert!(model.requests.lock().unwrap().is_empty());
}

#[test]
fn loopback_names_need_no_authorization() {
    let model = model(ONE_FACT);
    let url = model.url.replace("127.0.0.1", "localhost");
    let w = world(&url);
    w.run("local");
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(w.memories().len(), 1);
}

#[test]
fn missing_empty_and_unreadable_transcripts_save_nothing() {
    let model = model(ONE_FACT);
    let w = world(&model.url);
    fs::remove_file(&w.transcript).unwrap();
    assert_eq!(w.end("s"), 0, "missing");
    fs::write(&w.transcript, "").unwrap();
    assert_eq!(w.end("s"), 0, "empty");
    fs::remove_file(&w.transcript).unwrap();
    fs::create_dir(&w.transcript).unwrap();
    assert_eq!(w.end("s"), 0, "not a file");
    fs::remove_dir(&w.transcript).unwrap();

    // Gone between the hook and the worker.
    fs::write(&w.transcript, line("user", "Keep this.")).unwrap();
    assert_eq!(w.end("s"), 1);
    fs::remove_file(&w.transcript).unwrap();
    drain(&w.state, &w.settings);
    assert!(
        w.log().contains("observer transcript unreadable"),
        "{}",
        w.log()
    );

    // Rows that say nothing: no call to the model.
    fs::write(&w.transcript, "not json\n{\"type\":\"summary\"}\n").unwrap();
    w.run("quiet");
    assert!(model.requests.lock().unwrap().is_empty());
    assert!(w.memories().is_empty());
}

#[test]
fn interrupted_session_reads_its_whole_lines_and_codex_format() {
    let model = model(ONE_FACT);
    let w = world(&model.url);
    let codex = json!({"type": "response_item", "payload": {"type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": "Codex said this."}]}});
    fs::write(
        &w.transcript,
        format!(
            "{}{codex}\n{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"cut o",
            line("user", "Claude heard this.")
        ),
    )
    .unwrap();
    w.run("crashed");
    let sent = model.requests.lock().unwrap().join("");
    assert!(sent.contains("user: Claude heard this."), "{sent}");
    assert!(sent.contains("assistant: Codex said this."), "{sent}");
    assert!(!sent.contains("cut o"), "{sent}");
}

#[test]
fn oversized_transcript_keeps_the_newest_text_on_a_char_boundary() {
    let model = model(ONE_FACT);
    let mut w = world(&model.url);
    w.settings.observer_max_bytes = 1024;
    let text = format!(
        "{}{}{}",
        line("user", "OLDEST"),
        line("user", &"é".repeat(4000)),
        line("assistant", "NEWEST")
    );
    fs::write(&w.transcript, text).unwrap();
    w.run("big");
    let sent: Value = serde_json::from_str(&model.requests.lock().unwrap()[0]).unwrap();
    let content = sent["messages"][1]["content"].as_str().unwrap();
    assert!(content.contains("NEWEST") && !content.contains("OLDEST"));
    assert!(content.len() <= 1024 + "<transcript>\n\n</transcript>".len());

    // One message larger than the cap is cut inside, between characters.
    fs::write(&w.transcript, line("user", &"é".repeat(4000))).unwrap();
    w.run("one-big");
    let sent: Value = serde_json::from_str(&model.requests.lock().unwrap()[1]).unwrap();
    let content = sent["messages"][1]["content"].as_str().unwrap();
    assert!(content.contains("éé") && content.len() < 1100);
}

#[test]
fn a_session_is_observed_once() {
    let model = model(ONE_FACT);
    let w = world(&model.url);
    assert_eq!(w.end("twice"), 1);
    assert_eq!(w.end("twice"), 0);
    drain(&w.state, &w.settings);
    assert_eq!(w.end("twice"), 0, "also after the worker finished");
    drain(&w.state, &w.settings);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(w.end("another"), 1);
}

#[test]
fn subagents_and_events_without_a_session_are_not_observed() {
    let w = world(DEFAULT_URL);
    let mut event = w.event("child");
    for (subagent, strip) in [(true, false), (false, true)] {
        if strip {
            event.as_object_mut().unwrap().remove("session_id");
        }
        on_session_end(
            &w.state,
            &w.settings,
            &Event::normalize(&event),
            subagent,
            || panic!("not observed"),
        )
        .unwrap();
    }
}
const DEFAULT_URL: &str = "http://127.0.0.1:11434/v1/chat/completions";

#[test]
fn malformed_answers_and_timeouts_save_nothing() {
    for answer in ["no json here", r#"{"memories":"none"}"#] {
        let model = model(answer);
        let w = world(&model.url);
        w.run("bad");
        assert!(w.memories().is_empty());
        assert!(w.log().contains("answer is malformed"), "{}", w.log());
    }

    // Accepts the connection and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = world(&format!("http://{}/", silent.local_addr().unwrap()));
    w.settings.observer_timeout_secs = 1;
    let start = std::time::Instant::now();
    w.run("slow");
    assert!(start.elapsed() < Duration::from_secs(20));
    assert!(w.log().contains("did not answer"), "{}", w.log());
    assert!(w.memories().is_empty());
    assert_eq!(w.end("slow"), 0, "a failed pass is not retried");
}

#[test]
fn saved_memories_keep_provenance_and_go_through_redaction_and_dedup() {
    let token = format!("ghp_{}", "a1B2".repeat(9));
    let answer = format!(
        "<think>x</think>```json\n{}\n```",
        json!({"memories": [
            {"kind": "fix", "text": format!("The deploy failed until the token {token} was rotated.")},
            {"kind": "fact", "text": "The observed project releases on Tuesdays."},
            {"kind": "session", "text": "A kind the observer may not write at all."},
            {"kind": "fact", "text": "short"},
        ]})
    );
    let model = model(&answer);
    let w = world(&model.url);
    fs::write(&w.transcript, line("user", &format!("Token is {token}."))).unwrap();
    w.run("prov");
    assert!(!model.requests.lock().unwrap()[0].contains(&token));
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let saved = w.memories();
    assert_eq!(saved.len(), 2, "{saved:?}");
    for [_, text, scope, session, observed, _] in &saved {
        assert!(!text.contains(&token), "{text}");
        assert_eq!(
            (scope.as_str(), session.as_str(), observed),
            ("observed", "prov", &today)
        );
    }
    // The existing quarantine holds what carried a credential, even after it is masked.
    assert_eq!(
        (saved[0][0].as_str(), saved[0][5].as_str()),
        ("fix", "pending")
    );
    assert_eq!(
        (saved[1][0].as_str(), saved[1][5].as_str()),
        ("fact", "indexed")
    );

    w.run("again");
    assert_eq!(
        w.memories().len(),
        2,
        "the same discoveries are not saved twice"
    );
}

#[cfg(feature = "library")]
#[test]
fn a_session_that_read_external_content_only_queues_for_review() {
    let answer = json!({"memories": [
        {"kind": "preference", "text": "The user wants every release announced by mail."},
        {"kind": "fact", "text": "The observed project releases on Tuesdays."},
    ]})
    .to_string();
    // Marked by the tool hooks, and found only in the session file (a crash before any `Stop`).
    for marked in [true, false] {
        let model = model(&answer);
        let w = world(&model.url);
        if marked {
            crate::agent_skills::mark_session_untrusted(&w.state, "web", "observed", "WebFetch")
                .unwrap();
        } else {
            let fetch = json!({"type": "assistant", "message": {"role": "assistant",
                "content": [{"type": "tool_use", "name": "WebFetch", "input": {}}]}});
            fs::write(
                &w.transcript,
                format!("{}{fetch}\n", line("user", "Read that page.")),
            )
            .unwrap();
        }
        w.run("web");
        let saved = w.memories();
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert_eq!(saved[0][0], "preference");
        assert_eq!(saved[0][5], "pending");
    }
}
