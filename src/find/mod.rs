//! `footnote find` — unified search across Memory, Library, and Code, plus corpora management.

mod corpora;
mod presence;
mod search;

#[cfg(test)]
#[allow(unused_imports)]
use {corpora::*, presence::*, search::*};
#[cfg(test)]
mod tests;

#[cfg(feature = "library")]
pub(crate) use corpora::build_index;
#[allow(unused_imports)]
pub(crate) use corpora::is_not_found;
#[allow(unused_imports)]
pub use corpora::{
    corpora, corpora_command, corpora_prune, corpora_prune_missing, corpora_reindex,
    corpora_unused, listing, record_corpus, status_corpora, sweep_orphan_indexes,
};
#[cfg(feature = "library")]
pub use corpora::{
    corpora_index, corpora_index_with, ensure_db_in_policy_corpora_dir, register, unregister,
};
pub use search::find;
#[cfg(feature = "code")]
pub use search::{add_block_memories, related, related_memories};
pub(crate) use search::{find_local, find_local_library};
