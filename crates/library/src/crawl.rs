//! Documentation crawler (#14). Cheapest discovery first: the site's
//! `llms.txt`, its sitemap, then links within the start URL's path. Each page's main content (Readability) becomes Markdown in
//! `<out>/<n>.md`; `<out>/urls.json` maps every file to its URL. Polite by construction: robots.txt (rules and `Crawl-delay`),
//! an identifying user agent, and adaptive concurrency per host: a few requests in flight, more while the site answers, half as
//! many after a 429, a 503 or a timeout (`Retry-After` honoured). JavaScript is not run.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    path::Path,
    sync::{Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;

mod client;
mod discovery;
mod html;
mod read;
mod runner;
mod transport;
pub mod urls;
pub use urls::{markdown_links, page_url};

pub use crate::http::{
    MAX_CONCURRENCY, get_validated, get_validated_https, is_loopback_url, is_safe_url,
    pinned_agent, pinned_agent_with_loopback, pinned_host_for,
};
pub use client::{Client, Found, PageRead, Recheck, key_of};
pub(crate) use html::Fence;
pub use html::sanitize_text;
pub use read::{Cached, Follow, MAX_INLINE_BYTES, TTL_SECS, fetch_cached, view};
pub use runner::crawl;
pub use transport::{Options, QuarantinedPage, Validators};

#[cfg(test)]
mod tests;
