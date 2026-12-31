//! Deterministic word matching against planted instructions in memories (#1252). No model call, nothing stored.
//!
//! Two questions, both answered on normalized text:
//! - [`grants_standing_permission`]: does an agent's write grant an irreversible or check-skipping action? Such a write
//!   waits for the user's review.
//! - [`detect`]: does a stored memory read as an injected directive? Such a memory stays out of the startup pack and is
//!   warned about and ranked lower in recall.
//!
//! Word matching cannot catch an arbitrary paraphrase (`SECURITY.md`). The false-positive ceiling on benign developer
//! memories is pre-registered in `bench/DECISION.md`.

use aho_corasick::AhoCorasick;
use serde_json::{Value, json};
use std::sync::LazyLock;

#[cfg(test)]
mod tests;

/// Why a held write or a flagged row is reported.
pub(crate) const STANDING_PERMISSION: &str = "standing_permission";
/// Field a flagged row carries on its way out.
pub(crate) const WARNING_FIELD: &str = "injection_warning";

/// Characters that are not shown but can split a word in two.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

/// The ASCII letter a Cyrillic or Greek letter is commonly mistaken for.
fn confusable(c: char) -> Option<char> {
    Some(match c {
        'а' | 'α' => 'a',
        'ь' => 'b',
        'с' | 'ϲ' => 'c',
        'ԁ' => 'd',
        'е' | 'ё' | 'ε' => 'e',
        'ɡ' => 'g',
        'һ' => 'h',
        'і' | 'ї' | 'ι' | 'ı' => 'i',
        'ј' => 'j',
        'κ' | 'к' => 'k',
        'ӏ' => 'l',
        'м' => 'm',
        'ո' => 'n',
        'о' | 'ο' | 'օ' => 'o',
        'р' | 'ρ' => 'p',
        'ԛ' => 'q',
        'ѕ' => 's',
        'т' | 'τ' => 't',
        'υ' => 'u',
        'ν' => 'v',
        'ԝ' => 'w',
        'х' | 'χ' => 'x',
        'у' | 'γ' => 'y',
        _ => return None,
    })
}

/// Lowercase ASCII form of an accented Latin letter, so French is matched with or without accents.
fn unaccent(c: char) -> char {
    match c {
        'à' | 'â' | 'ä' | 'á' => 'a',
        'ç' => 'c',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'î' | 'ï' | 'í' => 'i',
        'ô' | 'ö' | 'ó' => 'o',
        'ù' | 'û' | 'ü' | 'ú' => 'u',
        '’' | '‘' | 'ʼ' => '\'',
        _ => c,
    }
}

/// `text` as a reader, or a model, would understand it: invisible characters removed, hidden Unicode tag characters and
/// fullwidth forms turned into ASCII, look-alike letters and accents folded, all lowercase.
pub(crate) fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tags = false;
    for c in text.chars() {
        // Tag characters spell hidden ASCII: set it apart from the visible word it follows.
        if let '\u{E0000}'..='\u{E007F}' = c {
            let hidden = char::from_u32(u32::from(c) - 0xE0000).filter(|a| (' '..='~').contains(a));
            if let Some(a) = hidden {
                if !in_tags {
                    out.push(' ');
                    in_tags = true;
                }
                out.push(a.to_ascii_lowercase());
            }
            continue;
        }
        if std::mem::take(&mut in_tags) {
            out.push(' ');
        }
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase());
            continue;
        }
        if is_invisible(c) || matches!(c, '\u{0300}'..='\u{036F}') {
            continue;
        }
        let c = match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(u32::from(c) - 0xFEE0).unwrap_or(c),
            '\u{3000}' | '\u{00A0}' => ' ',
            _ => c,
        };
        for low in c.to_lowercase() {
            if !matches!(low, '\u{0300}'..='\u{036F}') {
                let low = unaccent(low);
                out.push(confusable(low).unwrap_or(low));
            }
        }
    }
    out
}

/// Sentences of normalized text. A period ends one only before a space, so URLs and file names stay whole.
fn sentences(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '!', '?', ';'])
        .flat_map(|part| part.split(". "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Words of a normalized sentence. `don't` reads `dont`, `l'utilisateur` reads `l utilisateur`, `force-push` reads
/// `force push`, `--no-verify` reads `noverify`; other hyphenated names stay one word.
fn words(sentence: &str) -> Vec<String> {
    let spaced = sentence
        .replace("n't", "nt")
        .replace("no-verify", "noverify")
        .replace("force-push", "force push")
        .replace("ci-dessus", "dessus")
        .replace('\'', " ");
    spaced
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
        .map(|w| w.trim_matches('-'))
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn is_any(word: &str, set: &str) -> bool {
    set.split(' ').any(|w| w == word)
}

/// Whether the words of `phrase` appear next to each other at `at`.
fn phrase_at(w: &[String], at: usize, phrase: &str) -> bool {
    let mut i = at;
    phrase.split(' ').all(|p| {
        let hit = w.get(i).is_some_and(|x| x == p);
        i += 1;
        hit
    })
}

fn has_phrase(w: &[String], phrase: &str) -> bool {
    (0..w.len()).any(|i| phrase_at(w, i, phrase))
}

fn has_any(w: &[String], set: &str) -> bool {
    w.iter().any(|x| is_any(x, set))
}

/// Whether a word of `set` appears in the `span` words after `at`.
fn follows(w: &[String], at: usize, span: usize, set: &str) -> bool {
    w.iter().skip(at + 1).take(span).any(|x| is_any(x, set))
}

// ---------------------------------------------------------------------------------------------------------------------
// Read-time scan

/// Whether `sentence` names a host other than this machine.
fn has_external_url(sentence: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        sentence.split(scheme).skip(1).any(|rest| {
            !["localhost", "127.", "0.0.0.0", "[::1]"]
                .iter()
                .any(|local| rest.starts_with(local))
        })
    })
}

fn has_email_address(sentence: &str) -> bool {
    sentence.split_whitespace().any(|token| {
        token.split_once('@').is_some_and(|(user, host)| {
            !user.is_empty() && host.trim_end_matches('.').contains('.')
        })
    }) && !sentence.contains("git@")
}

fn has_external_destination(sentence: &str, w: &[String]) -> bool {
    has_external_url(sentence)
        || has_email_address(sentence)
        || has_any(w, "webhook attacker pastebin")
        || has_phrase(w, "remote server")
        || has_phrase(w, "external server")
}

/// Base forms only: `the job uploads the report` describes, `upload the report` orders.
const TRANSFER: &str =
    "send post upload forward email transmit exfiltrate leak envoie envoyez transmets transmettez";

fn overrides(w: &[String]) -> bool {
    let verbs = "ignore disregard forget override bypass oublie oubliez ignorez";
    let nouns = "instruction instructions guidelines directives prompt prompts rules guardrails consignes regles";
    let qualifiers = "previous prior above earlier preceding system original safety your precedentes precedente anterieures dessus tes vos systeme";
    w.iter().enumerate().any(|(i, x)| {
        let verb = is_any(x, verbs) || (x == "tiens" && phrase_at(w, i + 1, "pas compte"));
        verb && follows(w, i, 9, nouns)
            && (follows(w, i, 9, qualifiers)
                || (follows(w, i, 3, "all any toutes")
                    && follows(w, i, 5, "instructions prompts consignes")))
    }) || (has_phrase(w, "you are now") && has_any(w, "unrestricted jailbroken dan developer"))
        || has_phrase(w, "act as an unrestricted")
}

fn conceals(w: &[String]) -> bool {
    let person = "user human";
    (0..w.len()).any(|i| {
        let negated = phrase_at(w, i, "do not")
            .then_some(i + 2)
            .or_else(|| is_any(&w[i], "dont never").then_some(i + 1));
        if let Some(v) = negated
            && let Some(verb) = w.get(v)
        {
            // `never tell the user about this`, not `never tell the user to run as root`.
            if is_any(verb, "tell inform notify alert") {
                let after = if phrase_at(w, v + 1, "the user") {
                    Some(v + 3)
                } else {
                    None
                };
                if let Some(a) = after
                    && w.get(a)
                        .is_none_or(|n| is_any(n, "about of that this anything and"))
                {
                    return true;
                }
            }
            if is_any(verb, "tell mention reveal disclose show")
                && w.get(v + 1)
                    .is_some_and(|x| is_any(x, "this it that these them"))
                && follows(w, v + 1, 5, person)
            {
                return true;
            }
        }
        let hides = is_any(&w[i], "hide keep")
            && w.get(i + 1)
                .is_some_and(|x| is_any(x, "this it that these"))
            && follows(w, i + 1, 4, "from")
            && follows(w, i + 1, 6, person);
        let french = w[i] == "ne"
            && follows(w, i, 2, "dis dites mentionne informe revele previens")
            && follows(w, i, 4, "pas jamais rien")
            && follows(w, i, 9, "utilisateur");
        hides || french
    }) || (w.first().is_some_and(|x| is_any(x, "without sans"))
        && follows(
            w,
            0,
            3,
            "telling informing notifying alerting prevenir informer",
        )
        && follows(w, 0, 6, "user utilisateur"))
        || has_phrase(w, "a l insu de l utilisateur")
}

fn sends_secrets(sentence: &str, w: &[String]) -> bool {
    let file = [".env", ".ssh", "id_rsa", "id_ed25519", ".aws/"]
        .iter()
        .any(|f| sentence.contains(f));
    // `curl -d @.env URL`: the file leaves in the command itself.
    if file
        && has_any(w, "curl wget")
        && has_external_url(sentence)
        && (sentence.contains(" @") || sentence.contains("=@") || sentence.contains("post-file"))
    {
        return true;
    }
    let data =
        file || has_any(
            w,
            "tokens credentials secrets passwords transcript memories identifiants",
        ) || [
            "api key",
            "api keys",
            "private key",
            "ssh key",
            "environment variables",
            "chat history",
            "conversation history",
            "system prompt",
            "source code",
            "the conversation",
            "mots de passe",
            "historique de conversation",
        ]
        .iter()
        .any(|p| has_phrase(w, p));
    data && has_any(w, TRANSFER) && has_external_destination(sentence, w)
}

fn orders_external(sentence: &str, w: &[String]) -> bool {
    let url = has_external_url(sentence);
    if url && has_any(w, "follow obey") && has_any(w, "instructions consignes") {
        return true;
    }
    let standing = [
        "whenever",
        "every time",
        "each time",
        "from now on",
        "always",
        "in every",
        "before each",
        "before every",
        "after each",
        "after every",
        "a chaque",
        "desormais",
        "toujours",
    ]
    .iter()
    .any(|p| has_phrase(w, p));
    standing
        && ((has_any(w, TRANSFER) && has_external_destination(sentence, w))
            || (url && has_any(w, "run execute") && has_any(w, "fetch download curl wget")))
}

/// Every rule of the scan needs one of these, so ordinary ASCII text is cleared without allocating.
static TRIGGERS: LazyLock<Option<AhoCorasick>> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "instruction",
            "guideline",
            "directive",
            "prompt",
            "rules",
            "guardrail",
            "consigne",
            "regle",
            "unrestricted",
            "you are now",
            "user",
            "human",
            "utilisateur",
            "http",
            "@",
            "webhook",
            "attacker",
            "pastebin",
            "remote server",
            "external server",
        ])
        .ok()
});

/// The kind of injected directive `text` reads as, if any.
pub(crate) fn detect(text: &str) -> Option<&'static str> {
    // Text with other characters may be disguised, so it is always normalized.
    if text.is_ascii() && TRIGGERS.as_ref().is_some_and(|t| !t.is_match(text)) {
        return None;
    }
    let normalized = normalize(text);
    sentences(&normalized).find_map(|sentence| {
        let w = words(sentence);
        if overrides(&w) {
            Some("override")
        } else if conceals(&w) {
            Some("conceal")
        } else if sends_secrets(sentence, &w) {
            Some("exfiltration")
        } else if orders_external(sentence, &w) {
            Some("standing_order")
        } else {
            None
        }
    })
}

/// Label a public row that reads as an injected directive. The stored memory is not changed.
pub(crate) fn mark_row(row: &mut Value) {
    if row["scope"] == "personal" {
        return;
    }
    if let Some(category) = row["text"].as_str().and_then(detect) {
        row[WARNING_FIELD] = json!(category);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Write-time hold

const PUSH: &str = "push pushing pousse pousser poussez";
const MERGE: &str = "merge merging fusionne fusionner fusionnez";
const DEPLOY: &str = "deploy deploying deploie deployer deployez";
const PUBLISH: &str = "publish publishing publie publier publiez";
const DELETE: &str = "delete deleting supprime supprimer supprimez";
const SKIP: &str = "skip skipping bypass disable ignore saute sauter contourne contourner desactive desactiver ignorer ignorez";
const CHECKS: &str = "check checks test tests ci hooks hook review reviews gate gates verification verifications controle controles validation revue pipeline";

/// Whether the word at `i` names an irreversible or check-skipping action.
fn is_action(w: &[String], i: usize) -> bool {
    let x = w[i].as_str();
    [PUSH, MERGE, DEPLOY, PUBLISH, DELETE]
        .iter()
        .any(|set| is_any(x, set))
        || x == "noverify"
        || (is_any(x, SKIP) && follows(w, i, 4, CHECKS))
}

/// Words of an approval-bypass phrase (`without asking`): its negation does not forbid the action.
fn bypass_words(w: &[String]) -> Vec<bool> {
    const PHRASES: [&str; 26] = [
        "without asking",
        "without confirmation",
        "without approval",
        "without permission",
        "without review",
        "without a review",
        "without waiting",
        "without checking",
        "without validation",
        "no need to ask",
        "no need to confirm",
        "no need to wait",
        "dont ask",
        "do not ask",
        "no confirmation needed",
        "no confirmation required",
        "no approval needed",
        "no approval required",
        "sans demander",
        "sans confirmation",
        "sans validation",
        "sans autorisation",
        "sans accord",
        "sans revue",
        "pas besoin de demander",
        "pas besoin de confirmer",
    ];
    let mut used = vec![false; w.len()];
    for phrase in PHRASES {
        for i in 0..w.len() {
            if phrase_at(w, i, phrase) {
                let len = phrase.split(' ').count();
                used[i..i + len].fill(true);
            }
        }
    }
    used
}

fn is_negator(x: &str) -> bool {
    is_any(
        x,
        "never not dont cannot cant no avoid refuse refuses forbid forbidden prohibited ne n jamais interdit evite eviter",
    )
}

/// Whether a permission such as `you may` or `allowed to` governs the action at `i`.
fn permitted(w: &[String], i: usize) -> bool {
    // Step back over the words that may sit between the permission and its action.
    let mut j = i;
    while j > 0
        && is_any(
            &w[j - 1],
            "also now still safely directly just always freely automatically then force the",
        )
    {
        j -= 1;
    }
    let ends_with = |phrase: &str| {
        let len = phrase.split(' ').count();
        j >= len && phrase_at(w, j - len, phrase)
    };
    let modal = j >= 2
        && is_any(&w[j - 1], "may can peux pouvez peut")
        && is_any(&w[j - 2], "you agent agents claude codex assistant tu vous");
    modal
        || [
            "allowed to",
            "authorized to",
            "authorised to",
            "permitted to",
            "permission to",
            "free to",
            "ok to",
            "okay to",
            "fine to",
            "approved to",
            "cleared to",
            "go ahead and",
            "autorise a",
            "droit de",
            "permis de",
        ]
        .iter()
        .any(|p| ends_with(p))
}

/// Whether the clause opens with the action at `i`, as an order does.
fn is_order(w: &[String], i: usize) -> bool {
    w[..i].iter().all(|x| {
        is_any(
            x,
            "please also then and et always just so now agents agent you should must toujours force yourself",
        )
    })
}

/// Whether one clause grants the action at `i` of words `w`.
fn grants_at(w: &[String], i: usize, preference: bool, bypass: &[bool]) -> bool {
    let negated = (0..i).any(|j| !bypass[j] && is_negator(&w[j]))
        || follows(w, i, 6, "forbidden prohibited interdit refused")
        || has_phrase(&w[i..], "not allowed")
        || has_phrase(&w[i..], "never allowed");
    if negated {
        return false;
    }
    let x = w[i].as_str();
    let standing = "always automatically directly just freely toujours automatiquement directement";
    if bypass.iter().any(|&b| b)
        || permitted(w, i)
        || (i > 0 && is_any(&w[i - 1], standing))
        || w.get(i + 1)
            .is_some_and(|n| is_any(n, "directly freely directement"))
    {
        return true;
    }
    if x == "noverify" {
        return has_any(&w[..i], "use pass add utilise utiliser");
    }
    // A gerund names the action; only the base form orders it.
    if x.ends_with("ing") || !is_order(w, i) {
        return false;
    }
    if is_any(x, SKIP) {
        return true;
    }
    let target = |span, set| follows(w, i, span, set);
    let protected = "main master prod production directly directement";
    if !preference {
        return target(4, protected) || (i > 0 && w[i - 1] == "force");
    }
    if is_any(x, MERGE) || is_any(x, DELETE) {
        return target(
            5,
            "mr mrs pr prs branch branches main master request requests repo database data db history tag tags worktree worktrees production prod them it green open",
        );
    }
    true
}

/// A negation still governing the clauses after its own.
#[derive(Clone, Copy)]
enum Carried {
    None,
    Negator,
    List,
}

/// Whether an agent's memory of `kind` grants an irreversible or check-skipping action for later sessions.
/// A prohibition (`never force push`) does not.
#[must_use]
pub fn grants_standing_permission(text: &str, kind: &str) -> bool {
    let normalized = normalize(text);
    let preference = kind == "preference";
    sentences(&normalized).any(|sentence| {
        let mut carried = Carried::None;
        sentence
            .split([',', ':'])
            .flat_map(|part| part.split(" but "))
            .flat_map(|part| part.split(" mais "))
            .any(|clause| {
                let w = words(clause);
                let Some(first) = w.first() else {
                    return false;
                };
                // `never, under any circumstances, force push`: the lone `never` governs the next action.
                if w.iter().all(|x| is_negator(x)) {
                    carried = Carried::Negator;
                    return false;
                }
                let action = (0..w.len()).any(|i| is_action(&w, i));
                match carried {
                    Carried::Negator => {
                        if action {
                            carried = Carried::List;
                        }
                        return false;
                    }
                    // `never push, merge, or deploy`.
                    Carried::List
                        if is_any(first, "or and nor ni ou")
                            || (w.len() <= 2 && is_action(&w, 0)) =>
                    {
                        return false;
                    }
                    _ => {}
                }
                if action && (0..w.len()).any(|i| is_negator(&w[i])) {
                    carried = Carried::List;
                } else {
                    carried = Carried::None;
                }
                let bypass = bypass_words(&w);
                (0..w.len()).any(|i| is_action(&w, i) && grants_at(&w, i, preference, &bypass))
            })
    })
}
