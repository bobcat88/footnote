#[path = "../common/mod.rs"]
mod common;
#[path = "../support/mod.rs"]
mod support;

#[cfg(all(feature = "library", feature = "code"))]
mod docs_auto;
mod docs_bundle;
mod docs_cache;
mod docs_embed;
#[cfg(feature = "library")]
mod docs_fetch_on_miss;
mod docs_refresh;
#[cfg(feature = "library")]
mod library_pdf;
