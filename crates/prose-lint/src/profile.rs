//! What each kind of document is held to.

#[derive(Debug, Clone, Copy)]
pub struct Profile {
    pub name: &'static str,
    /// Longest sentence in words; 0 turns `P9-long` off.
    pub max_words: usize,
    /// Report every em dash. Off, only the document's dash budget is checked.
    pub each_dash: bool,
    pub labels: bool,
    pub triads: bool,
    /// Bold-label bullets in a row before `P15-bold-bullets`; 0 is off.
    pub bold_run: usize,
    pub rhythm: bool,
}

const fn profile(name: &'static str, max_words: usize, bold_run: usize, rhythm: bool) -> Profile {
    Profile {
        name,
        max_words,
        each_dash: true,
        labels: true,
        triads: true,
        bold_run,
        rhythm,
    }
}

pub const PROFILES: [Profile; 8] = [
    profile("general", 35, 8, true),
    profile("agent", 35, 0, false),
    // Feature lists enumerate, and a README's dense reference sentences get more room.
    Profile {
        each_dash: false,
        triads: false,
        ..profile("readme", 50, 0, false)
    },
    // A changelog is a list of titled entries that enumerate what changed.
    Profile {
        each_dash: false,
        labels: false,
        triads: false,
        ..profile("changelog", 0, 0, false)
    },
    profile("blog", 35, 5, true),
    profile("email", 30, 4, true),
    profile("social", 30, 4, false),
    profile("web", 30, 6, true),
];

pub fn find(name: &str) -> Result<Profile, String> {
    PROFILES
        .iter()
        .find(|p| p.name == name)
        .copied()
        .ok_or_else(|| {
            let names: Vec<&str> = PROFILES.iter().map(|p| p.name).collect();
            format!("unknown profile; use one of {}", names.join(", "))
        })
}
