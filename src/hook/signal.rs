//! Deterministic cue that a prompt states something lasting (#1273): a decision, rule, correction or deferred
//! requirement, in English or French. It only decides whether `Stop` asks for a save in a session too short for the
//! periodic one, so it favours silence: the agent still judges what is worth keeping.

use serde_json::Value;
use std::path::Path;

/// Rules are stated in short sentences; a longer one is pasted or descriptive text.
const MAX_SENTENCE_CHARS: usize = 300;

/// Phrases that mark a lasting statement wherever they sit in a sentence (lowercase, without accents).
const MARKERS: &[&str] = &[
    "remember that",
    "remember this",
    "remember:",
    "keep in mind",
    "from now on",
    "going forward",
    "as a rule",
    "new rule",
    "the rule is",
    "our rule",
    "our policy",
    "policy:",
    "decision:",
    "we decided",
    "we've decided",
    "i decided",
    "i've decided",
    "for future reference",
    "must never",
    "must always",
    "should never",
    "should always",
    "don't ever",
    "do not ever",
    "i prefer",
    "i'd rather",
    "don't forget that",
    "souviens-toi",
    "rappelle-toi",
    "retiens",
    "garde en tete",
    "a partir de maintenant",
    "desormais",
    "dorenavant",
    "a l'avenir",
    "on a decide",
    "j'ai decide",
    "nous avons decide",
    "decision :",
    "regle :",
    "regle:",
    "la regle est",
    "nouvelle regle",
    "doit toujours",
    "doit jamais",
    "doivent toujours",
    "doivent jamais",
    "faut toujours",
    "faut jamais",
    "dois toujours",
    "dois jamais",
    "je prefere",
    "n'oublie pas que",
];

/// Words that may open a sentence before the statement itself.
const FILLERS: &[&str] = &[
    "please", "also", "and", "so", "ok", "okay", "oh", "but", "note", "et", "aussi", "donc",
    "mais", "alors",
];

/// French imperatives that "toujours" or "jamais" may follow.
const FRENCH_VERBS: &[&str] = &[
    "utilise", "utilisez", "fais", "faites", "mets", "mettez", "lance", "ajoute", "verifie",
    "reponds", "ecris", "garde",
];

/// Whether `prompt` explicitly states something worth keeping past this session.
pub(super) fn states_durable(prompt: &str) -> bool {
    // Footnote's own requests, replayed as a prompt, are not the user's words.
    if prompt.trim_start().starts_with('/') || prompt.trim_start().starts_with("Footnote") {
        return false;
    }
    sentences(&own_words(prompt))
        .any(|(sentence, question)| !question && sentence_states_durable(&sentence))
}

/// The prompt without what the user pasted or quoted: fenced and inline code, quoted spans, quote and log lines,
/// and tagged blocks. Lowercased, without French accents.
fn own_words(prompt: &str) -> String {
    let mut out = String::new();
    let mut fence = false;
    let mut tag: Option<String> = None;
    for line in prompt.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        if let Some(close) = tag.as_deref() {
            if line.contains(close) {
                tag = None;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('<') {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !name.is_empty() {
                let close = format!("</{name}");
                if !line.contains(&close) {
                    tag = Some(close);
                }
                continue;
            }
        }
        if line.starts_with("    ") || line.starts_with('\t') || is_pasted_line(trimmed) {
            continue;
        }
        out.push_str(&unquoted(line));
        out.push('\n');
    }
    out
}

fn is_pasted_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    line.starts_with(['>', '|', '{', '[', '+', '$'])
        || line.starts_with("//")
        || line.starts_with("#!")
        || lower.starts_with("error")
        || lower.starts_with("warning")
        || lower.starts_with("info:")
        || lower.starts_with("at ")
        // A leading date or clock reads as a log line.
        || line.bytes().take(4).filter(u8::is_ascii_digit).count() == 4
        || (line.len() > 2 && line.as_bytes()[2] == b':' && line.starts_with(|c: char| c.is_ascii_digit()))
}

fn unquoted(line: &str) -> String {
    let mut out = String::new();
    let mut close: Option<char> = None;
    for c in line.chars().flat_map(char::to_lowercase) {
        if let Some(end) = close {
            if c == end {
                close = None;
            }
            continue;
        }
        match c {
            '"' | '`' => close = Some(c),
            '“' => close = Some('”'),
            '«' => close = Some('»'),
            '’' => out.push('\''),
            'é' | 'è' | 'ê' | 'ë' => out.push('e'),
            'à' | 'â' => out.push('a'),
            'î' | 'ï' => out.push('i'),
            'ô' => out.push('o'),
            'ù' | 'û' => out.push('u'),
            'ç' => out.push('c'),
            _ => out.push(c),
        }
    }
    out
}

/// Sentences of `text`, each with whether it is a question. A dot inside a word (`main.rs`) does not end one.
fn sentences(text: &str) -> impl Iterator<Item = (String, bool)> {
    let mut all = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let ends = matches!(c, '\n' | ';')
            || matches!(c, '.' | '!' | '?') && chars.peek().is_none_or(|n| n.is_whitespace());
        if ends {
            let sentence = std::mem::take(&mut current);
            all.push((sentence.trim().to_string(), c == '?'));
        } else {
            current.push(c);
        }
    }
    all.push((current.trim().to_string(), false));
    all.into_iter()
        .filter(|(s, _)| !s.is_empty() && s.chars().count() <= MAX_SENTENCE_CHARS)
}

fn sentence_states_durable(sentence: &str) -> bool {
    let marked = MARKERS.iter().any(|m| {
        sentence.match_indices(m).any(|(at, _)| {
            let before = sentence[..at].chars().next_back();
            // "this should never happen" describes a bug, not a rule.
            !before.is_some_and(char::is_alphanumeric)
                && !sentence[at + m.len()..].starts_with(" happen")
        })
    });
    if marked {
        return true;
    }
    let words: Vec<&str> = sentence
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '(' | ')'))
        .filter(|w| !w.is_empty() && *w != "-" && *w != "*")
        .collect();
    let corrects = matches!(words.first(), Some(&("no" | "non" | "actually")))
        || words.starts_with(&["en", "fait"]);
    let start = words
        .iter()
        .position(|w| !FILLERS.contains(w) && !matches!(*w, "no" | "non" | "actually"))
        .unwrap_or(words.len());
    let mut words = &words[start..];
    if words.starts_with(&["en", "fait"]) {
        words = &words[2..];
    }
    let first = words.first().copied().unwrap_or_default();
    let second = words.get(1).copied().unwrap_or_default();
    let has = |w: &str| words.contains(&w);

    let rule = match first {
        // "always returns null" reports behaviour; "never mind" is chat.
        "always" | "never" => {
            second != "mind" && (!second.ends_with('s') || second.ends_with("ss"))
        }
        // "toujours pas" / "toujours la meme erreur" mean "still".
        "toujours" | "jamais" => !matches!(
            second,
            "" | "pas" | "la" | "le" | "les" | "un" | "une" | "rien" | "en" | "aucun" | "ce"
        ),
        "we" | "you" => matches!(second, "always" | "never"),
        "ne" => has("jamais") || has("toujours"),
        "on" => has("jamais") && sentence.contains(" ne ") || second == "ne" && has("plus"),
        w if w.starts_with("n'") => has("jamais"),
        w => FRENCH_VERBS.contains(&w) && matches!(second, "toujours" | "jamais"),
    };
    let correction = corrects
        && (matches!(first, "use" | "don't" | "utilise" | "n'utilise")
            || matches!(first, "we" | "on") && !matches!(second, "can" | "peut"));
    let chosen = matches!(first, "we" | "on")
        && matches!(second, "use" | "utilise")
        && (sentence.contains(", not ") || sentence.contains(", pas "));
    let deferred = [
        "later",
        "plus tard",
        "before the release",
        "avant la release",
    ]
    .iter()
    .any(|w| sentence.contains(w))
        && [
            "we need",
            "we'll need",
            "we will need",
            "we must",
            "we have to",
            "we should",
            "il faudra",
            "il faut",
            "on devra",
            "nous devrons",
        ]
        .iter()
        .any(|w| sentence.contains(w))
        || sentence.starts_with("for later")
        || sentence.starts_with("pour plus tard");
    rule || correction || chosen || deferred
}

/// Whether the session file records a `footnote_remember` call at or after byte `from`.
pub(super) fn remembered_since(transcript: &str, from: u64) -> bool {
    if transcript.is_empty() {
        return false;
    }
    super::read_transcript_from(Path::new(transcript), from).is_some_and(|(_, base, buf)| {
        let skip = usize::try_from(from.saturating_sub(base)).unwrap_or(usize::MAX);
        buf.get(skip..).is_some_and(|new| {
            new.split(|&b| b == b'\n').any(|line| {
                line.windows(17).any(|w| w == b"footnote_remember")
                    && serde_json::from_slice(line).is_ok_and(|v| calls_remember(&v))
            })
        })
    })
}

/// A tool call naming `footnote_remember`, in any agent's shape. Text that only mentions the tool, and tool
/// definitions (which carry a schema, not arguments), do not count.
fn calls_remember(v: &Value) -> bool {
    match v {
        Value::Object(map) => {
            let named = ["name", "tool", "tool_name", "toolName", "ToolName"]
                .iter()
                .any(|k| {
                    map.get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|n| n.ends_with("footnote_remember"))
                });
            let call = ["input", "arguments", "args", "server", "ToolName"]
                .iter()
                .any(|k| map.contains_key(*k));
            named && call || map.values().any(calls_remember)
        }
        Value::Array(list) => list.iter().any(calls_remember),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_durable_statements_are_detected() {
        for prompt in [
            "Always run the tests with --release.",
            "Never push directly to main",
            "please never commit the .env file",
            "We never deploy on Fridays.",
            "From now on, answer in French.",
            "Remember that the staging database is read-only.",
            "Decision: we keep SQLite for the first release.",
            "We decided to drop Windows 10 support.",
            "I prefer tabs over spaces.",
            "Our policy is one reviewer per change.",
            "The API must never return raw errors.",
            "No, use pnpm in this repo.",
            "Actually, we don't squash merges here.",
            "We use jiff, not chrono.",
            "Later we will need to support macOS too.",
            "For later: the cache needs an eviction policy.",
            "Fix main.rs. Also, never unwrap in the hook.",
            "Toujours écrire les messages de commit en anglais.",
            "Ne jamais pousser sur main.",
            "N'utilise jamais unwrap ici.",
            "Utilise toujours pnpm.",
            "À partir de maintenant, réponds en français.",
            "Désormais on livre le mardi.",
            "Souviens-toi que la prod est en lecture seule.",
            "Décision : on garde SQLite.",
            "Non, on utilise pnpm.",
            "Je préfère des réponses courtes.",
            "Plus tard il faudra gérer macOS.",
            "Il ne faut jamais committer les secrets.",
        ] {
            assert!(states_durable(prompt), "missed: {prompt}");
        }
    }

    #[test]
    fn routine_prompts_and_pasted_text_stay_silent() {
        for prompt in [
            "hello",
            "Bonjour, tu vas bien ?",
            "thanks, looks good",
            "Fix the failing test in src/hook/mod.rs",
            "Rename this variable and add a doc comment.",
            "Why does this always fail?",
            "Do we never retry here?",
            "Never mind, forget it.",
            "Always returns null on the second call, please debug.",
            "This should never happen, fix it.",
            "I always get this error when I build.",
            "Toujours la même erreur.",
            "Ça ne marche toujours pas.",
            "Use a match instead of the if chain.",
            "Can you check this later?",
            "/remember",
            "Footnote memory: before you stop, we decided nothing.",
            "Explain this:\n```\n// never call this twice\nalways();\n```",
            "The log says \"never retry the request\", why?",
            "What does `never` mean in TypeScript",
            "> we decided to ship on Monday\nwhat is this about",
            "2026-12-31 12:00:00 policy: deny all\nsummarise the log",
            "error: you should never see this\n    at must_always (x.js:1)",
            "<pasted_content id=\"1\">\nFrom now on all users must reset.\n</pasted_content>\ntranslate it",
            "Le message affiche « ne jamais débrancher », corrige la typo.",
        ] {
            assert!(!states_durable(prompt), "false positive: {prompt}");
        }
    }

    #[test]
    fn only_a_recorded_call_counts_as_a_save() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s.jsonl");
        let at = path.to_string_lossy().into_owned();
        let seen = |line: &str| {
            std::fs::write(&path, format!("{line}\n")).unwrap();
            remembered_since(&at, 0)
        };
        assert!(seen(
            r#"{"message":{"content":[{"type":"tool_use","name":"mcp__footnote-memory__footnote_remember","input":{}}]}}"#
        ));
        assert!(seen(
            r#"{"payload":{"type":"function_call","name":"footnote_remember","arguments":"{}"}}"#
        ));
        assert!(seen(
            r#"{"payload":{"invocation":{"server":"footnote-memory","tool":"footnote_remember"}}}"#
        ));
        assert!(!seen(
            r#"{"message":{"content":"call footnote_remember please"}}"#
        ));
        assert!(!seen(
            r#"{"tools":[{"name":"footnote_remember","input_schema":{}}]}"#
        ));
        let call = r#"{"name":"footnote_remember","arguments":{}}"#;
        assert!(seen(call));
        assert!(!remembered_since(&at, call.len() as u64 + 1), "older call");
        assert!(!remembered_since("", 0));
    }
}
