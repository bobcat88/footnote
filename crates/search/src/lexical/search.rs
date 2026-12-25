use super::{Open, analyzer};
use crate::records::Include;
use anyhow::Result;
use rustc_hash::FxHashMap;
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};
use tantivy::{
    DocAddress, DocId, IndexReader, Score, SegmentOrdinal, SegmentReader, Term,
    collector::{
        Collector, ComparableDoc, SegmentCollector, TopNComputer, sort_key::NaturalComparator,
    },
    columnar::ColumnValues,
    index::SegmentId,
    query::{BooleanQuery, Occur, Query, TermQuery},
    schema::{Field, IndexRecordOption},
    tokenizer::TokenStream,
};

/// Per-segment fast-field `id` columns and URL-field presence cached on `Open`/reload.
#[derive(Clone)]
pub(super) struct SegmentCache {
    pub(super) id_cols: FxHashMap<SegmentId, Arc<dyn ColumnValues<u64>>>,
    pub(super) has_url_terms: bool,
}

impl SegmentCache {
    pub(super) fn from_reader(reader: &IndexReader, url: Field) -> Self {
        let searcher = reader.searcher();
        let segments = searcher.segment_readers();
        let mut id_cols = FxHashMap::with_capacity_and_hasher(segments.len(), Default::default());
        let mut has_url_terms = false;
        for segment in segments {
            if let Ok(col) = segment.fast_fields().u64("id") {
                id_cols.insert(segment.segment_id(), col.first_or_default_col(u64::MAX));
            }
            if !has_url_terms {
                has_url_terms = segment
                    .inverted_index(url)
                    .map_or(true, |inv| inv.terms().num_terms() > 0);
            }
        }
        Self {
            id_cols,
            has_url_terms,
        }
    }
}

/// Packed bits of a dense [`IdSet`]: bit `id` is set when the set holds `id`.
pub(super) struct BitWords {
    words: Box<[u64]>,
    len: usize,
}

/// Storage of an [`IdSet`]. Ids are dense row ids in practice, so one bit per id answers with one load; negative ids, or ids
/// spread over a range far wider than their count, fall back to a sorted list.
pub(super) enum IdFilter {
    Bits(BitWords),
    Sorted(Box<[i64]>),
}

impl IdFilter {
    pub(super) fn new(ids: &HashSet<i64>) -> Self {
        let (mut max, mut negative) = (0_i64, false);
        for &id in ids {
            negative |= id < 0;
            max = max.max(id);
        }
        if ids.is_empty() {
            Self::Bits(BitWords {
                words: Box::default(),
                len: 0,
            })
        } else if !negative && (max as u64) < (ids.len() as u64).saturating_mul(64) + 4096 {
            let mut words = vec![0_u64; max as usize / 64 + 1];
            for &id in ids {
                words[id as usize / 64] |= 1 << (id % 64);
            }
            Self::Bits(BitWords {
                words: words.into_boxed_slice(),
                len: ids.len(),
            })
        } else {
            let mut values: Box<[i64]> = ids.iter().copied().collect();
            values.sort_unstable();
            Self::Sorted(values)
        }
    }

    /// True when the set can match no chunk row (row ids are never negative).
    #[inline]
    fn has_no_rows(&self) -> bool {
        match self {
            Self::Bits(bits) => bits.words.is_empty(),
            Self::Sorted(values) => values.last().is_none_or(|&id| id < 0),
        }
    }

    #[inline]
    pub(super) fn contains(&self, id: u64) -> bool {
        match self {
            Self::Bits(bits) => bits
                .words
                .get((id / 64) as usize)
                .is_some_and(|word| (word >> (id % 64)) & 1 == 1),
            Self::Sorted(values) => {
                i64::try_from(id).is_ok_and(|value| values.binary_search(&value).is_ok())
            }
        }
    }
}

/// An immutable set of chunk ids, built once and shared behind an `Arc` by every query that ranks within it (#971).
pub struct IdSet {
    repr: IdFilter,
    public_verified: bool,
}

impl IdSet {
    /// A set from unverified ids: searches still exclude private memory from it.
    pub fn new(ids: &HashSet<i64>) -> Self {
        Self {
            repr: IdFilter::new(ids),
            public_verified: false,
        }
    }

    /// A set whose builder selected the ids with a query that excludes private memory. The tag records that; searches
    /// keep their own private-id exclusion either way.
    pub fn new_public_verified(ids: &HashSet<i64>) -> Self {
        Self {
            public_verified: true,
            ..Self::new(ids)
        }
    }

    pub fn public_verified(&self) -> bool {
        self.public_verified
    }

    #[inline]
    pub fn contains_i64(&self, id: i64) -> bool {
        match &self.repr {
            IdFilter::Bits(_) => u64::try_from(id).is_ok_and(|id| self.repr.contains(id)),
            IdFilter::Sorted(values) => values.binary_search(&id).is_ok(),
        }
    }

    #[inline]
    pub fn contains_u64(&self, id: u64) -> bool {
        self.repr.contains(id)
    }

    pub fn len(&self) -> usize {
        match &self.repr {
            IdFilter::Bits(bits) => bits.len,
            IdFilter::Sorted(values) => values.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The ids in ascending order.
    pub fn iter_sorted(&self) -> impl Iterator<Item = i64> + '_ {
        let (words, values): (&[u64], &[i64]) = match &self.repr {
            IdFilter::Bits(bits) => (&bits.words, &[]),
            IdFilter::Sorted(values) => (&[], values),
        };
        words
            .iter()
            .enumerate()
            .flat_map(|(index, &word)| {
                (0..64_usize)
                    .filter(move |bit| (word >> bit) & 1 == 1)
                    .map(move |bit| (index * 64 + bit) as i64)
            })
            .chain(values.iter().copied())
    }
}

type HitKey = (Score, std::cmp::Reverse<u64>);

fn segment_top_n_limit(limit: usize, segment_num_docs: u32) -> usize {
    limit.min(segment_num_docs as usize)
}

struct IdFilteredTopDocs<'a> {
    limit: usize,
    id_cols: &'a FxHashMap<SegmentId, Arc<dyn ColumnValues<u64>>>,
    only: Option<Arc<IdSet>>,
    except: Option<Arc<IdSet>>,
}

struct IdFilteredSegmentCollector {
    segment_ord: SegmentOrdinal,
    ids: Arc<dyn ColumnValues<u64>>,
    only: Option<Arc<IdSet>>,
    except: Option<Arc<IdSet>>,
    computer: TopNComputer<HitKey, DocAddress, NaturalComparator>,
}

impl Collector for IdFilteredTopDocs<'_> {
    type Fruit = Vec<ComparableDoc<HitKey, DocAddress>>;
    type Child = IdFilteredSegmentCollector;

    fn for_segment(
        &self,
        segment_local_id: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        // Reuse cached `id` fast-field column; fall back to opening it (preserves missing-field errors).
        let ids = match self.id_cols.get(&segment.segment_id()) {
            Some(col) => Arc::clone(col),
            None => segment
                .fast_fields()
                .u64("id")?
                .first_or_default_col(u64::MAX),
        };
        Ok(IdFilteredSegmentCollector {
            segment_ord: segment_local_id,
            ids,
            only: self.only.clone(),
            except: self.except.clone(),
            computer: TopNComputer::new_with_comparator(
                segment_top_n_limit(self.limit, segment.num_docs()),
                NaturalComparator,
            ),
        })
    }

    fn requires_scoring(&self) -> bool {
        true
    }

    fn merge_fruits(&self, segment_fruits: Vec<Self::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut computer: TopNComputer<HitKey, DocAddress, NaturalComparator> =
            TopNComputer::new_with_comparator(self.limit, NaturalComparator);
        for fruit in segment_fruits {
            for doc in fruit {
                computer.push(doc.sort_key, doc.doc);
            }
        }
        Ok(computer.into_sorted_vec())
    }
}

impl SegmentCollector for IdFilteredSegmentCollector {
    type Fruit = Vec<ComparableDoc<HitKey, DocAddress>>;

    #[inline]
    fn collect(&mut self, doc: DocId, score: Score) {
        if let Some((min_score, _)) = self.computer.threshold
            && score < min_score
        {
            return;
        }
        let id = self.ids.get_val(doc);
        if id == u64::MAX {
            return;
        }
        if self.only.as_ref().is_some_and(|f| !f.contains_u64(id))
            || self.except.as_ref().is_some_and(|f| f.contains_u64(id))
        {
            return;
        }
        self.computer.push(
            (score, std::cmp::Reverse(id)),
            DocAddress::new(self.segment_ord, doc),
        );
    }

    fn harvest(self) -> Self::Fruit {
        self.computer.into_sorted_vec()
    }
}

#[cfg(test)]
pub(super) type ScoredPairs = Vec<(u64, Score)>;

#[cfg(test)]
pub(super) fn collect_with_synthetic_scores(
    ids: Arc<dyn ColumnValues<u64>>,
    limit: usize,
    scored_docs: &[(DocId, Score)],
) -> (ScoredPairs, ScoredPairs) {
    let mut pruned = IdFilteredSegmentCollector {
        segment_ord: 0,
        ids: Arc::clone(&ids),
        only: None,
        except: None,
        computer: TopNComputer::new_with_comparator(limit, NaturalComparator),
    };
    let mut reference: TopNComputer<HitKey, DocAddress, NaturalComparator> =
        TopNComputer::new_with_comparator(limit, NaturalComparator);
    for &(doc, score) in scored_docs {
        pruned.collect(doc, score);
        let id = ids.get_val(doc);
        if id != u64::MAX {
            reference.push((score, std::cmp::Reverse(id)), DocAddress::new(0, doc));
        }
    }
    let to_pairs = |v: Vec<ComparableDoc<HitKey, DocAddress>>| -> Vec<(u64, Score)> {
        v.into_iter()
            .map(|d| (d.sort_key.1.0, d.sort_key.0))
            .collect()
    };
    (
        to_pairs(pruned.harvest()),
        to_pairs(reference.into_sorted_vec()),
    )
}

thread_local! {
    static QUERY_ANALYZER: std::cell::RefCell<tantivy::tokenizer::TextAnalyzer> =
        std::cell::RefCell::new(analyzer());
}

fn tokens(text: &str) -> Vec<String> {
    QUERY_ANALYZER.with(|cell| {
        let mut analyzer = cell.borrow_mut();
        let mut stream = analyzer.token_stream(text);
        let mut result = Vec::new();
        while stream.advance() {
            result.push(stream.token().text.clone());
        }
        result
    })
}

pub(super) fn tail_hits(
    c: &rusqlite::Connection,
    state: (&Open, &tantivy::Searcher),
    seq: i64,
    query: &str,
    n: usize,
    only: Option<Include<'_>>,
    except: Option<&HashSet<i64>>,
) -> Result<Vec<(i64, f32)>> {
    use tantivy::query::Bm25StatisticsProvider;
    let (open, searcher) = state;
    let terms: BTreeSet<_> = tokens(query).into_iter().collect();
    if terms.is_empty() || n == 0 {
        return Ok(Vec::new());
    }
    let has_sources = open
        .has_sources
        .unwrap_or_else(|| super::build::has_sources_table(c));
    let sql = if has_sources {
        "SELECT c.id,c.heading,c.text,COALESCE(s.path,'') FROM chunks c LEFT JOIN sources s ON s.id=c.source_id WHERE c.id>?1 AND c.id<=?2 ORDER BY c.id"
    } else {
        "SELECT id,heading,text,'' FROM chunks WHERE id>?1 AND id<=?2 ORDER BY id"
    };
    let mut statement = c.prepare_cached(sql)?;
    let mut rows = statement.query([open.built_seq, seq])?;
    let mut urls = crate::store::Urls::new();
    let mut tail = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let heading: String = row.get(1)?;
        let body: String = row.get(2)?;
        let path: String = row.get(3)?;
        let slug = if path.is_empty() {
            String::new()
        } else {
            crate::store::source_url(&path, &mut urls)
                .map(|url| super::build::url_slug(&url))
                .unwrap_or_default()
        };
        tail.push((id, tokens(&format!("{heading}\n{body}")), tokens(&slug)));
    }
    let docs = searcher.total_num_docs()? + tail.len() as u64;
    let mut stats = Vec::new();
    for (field, url_field) in [(open.body, false), (open.url, true)] {
        let count = searcher.total_num_tokens(field)?
            + tail
                .iter()
                .map(|(_, body, url)| if url_field { url.len() } else { body.len() } as u64)
                .sum::<u64>();
        let avg = (count as f32 / docs.max(1) as f32).max(1.0);
        for term in &terms {
            let df = searcher.doc_freq(&Term::from_field_text(field, term))?
                + tail
                    .iter()
                    .filter(|(_, body, url)| if url_field { url } else { body }.contains(term))
                    .count() as u64;
            if df > 0 {
                let weight =
                    tantivy::query::Bm25Weight::for_one_term_without_explain(df, docs, avg);
                stats.push((url_field, term, weight));
            }
        }
    }
    let mut hits = query_hits_with_searcher(open, searcher, query, n, only, except)?;
    for (id, body, url) in &tail {
        if only.is_some_and(|ids| !ids.contains(*id)) || except.is_some_and(|ids| ids.contains(id))
        {
            continue;
        }
        let mut score = 0.0;
        for (is_url, term, weight) in &stats {
            let words = if *is_url { url } else { body };
            let freq = words.iter().filter(|word| *word == *term).count();
            if freq == 0 {
                continue;
            }
            let tf = if *is_url { 1 } else { freq as u32 };
            let norm = tantivy::fieldnorm::FieldNormReader::fieldnorm_to_id(words.len() as u32);
            score += weight.score(norm, tf);
        }
        if score > 0.0 {
            hits.push((*id, score));
        }
    }
    hits.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    hits.truncate(n);
    Ok(hits)
}

pub(super) fn query_hits(
    open: &Open,
    query: &str,
    n: usize,
    only: Option<Include<'_>>,
    except: Option<&HashSet<i64>>,
) -> Result<Vec<(i64, f32)>> {
    query_hits_with_searcher(open, &open.reader.searcher(), query, n, only, except)
}

fn query_hits_with_searcher(
    open: &Open,
    searcher: &tantivy::Searcher,
    query: &str,
    n: usize,
    only: Option<Include<'_>>,
    except: Option<&HashSet<i64>>,
) -> Result<Vec<(i64, f32)>> {
    if n == 0 {
        return Ok(vec![]);
    }
    let mut terms = BTreeSet::new();
    QUERY_ANALYZER.with(|cell| {
        let mut analyzer = cell.borrow_mut();
        let mut stream = analyzer.token_stream(query);
        while stream.advance() {
            let text = &stream.token().text;
            if !terms.contains(text.as_str()) {
                terms.insert(text.clone());
            }
        }
    });
    if terms.is_empty() {
        return Ok(vec![]);
    }

    let has_url_terms = open.segments.has_url_terms;
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(if has_url_terms {
        terms.len() * 2
    } else {
        terms.len()
    });
    for term in &terms {
        clauses.push((
            Occur::Should,
            Box::new(TermQuery::new(
                Term::from_field_text(open.body, term),
                IndexRecordOption::WithFreqs,
            )) as Box<dyn Query>,
        ));
        if has_url_terms {
            // Unweighted URL-slug signal (#48): matches crawled documentation URL segments without affecting repos or memory.
            clauses.push((
                Occur::Should,
                Box::new(TermQuery::new(
                    Term::from_field_text(open.url, term),
                    IndexRecordOption::Basic,
                )) as Box<dyn Query>,
            ));
        }
    }

    let query = BooleanQuery::new(clauses);

    // A shared set is used as is; a raw include-list is packed for this query.
    let only_filter = only.map(|include| match include {
        Include::Set(set) => Arc::clone(set),
        Include::Hash(ids) => Arc::new(IdSet::new(ids)),
    });
    if only_filter.as_ref().is_some_and(|f| f.repr.has_no_rows()) {
        for segment in searcher.segment_readers() {
            if !open.segments.id_cols.contains_key(&segment.segment_id()) {
                segment.fast_fields().u64("id")?;
            }
        }
        return Ok(vec![]);
    }
    let except_filter = except
        .map(IdSet::new)
        .filter(|f| !f.repr.has_no_rows())
        .map(Arc::new);

    let collector = IdFilteredTopDocs {
        limit: n,
        id_cols: &open.segments.id_cols,
        only: only_filter,
        except: except_filter,
    };
    let hits = searcher.search(&query, &collector)?;

    Ok(hits
        .into_iter()
        .map(|doc| (doc.sort_key.1.0 as i64, doc.sort_key.0))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexical::analyzer::{ANALYZER, schema};
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use tantivy::{Index, doc};

    #[test]
    fn zero_limit_returns_no_hits_with_or_without_filters() {
        let open = build_test_open(8, 1);
        let ids = HashSet::from([0, 4]);
        for only in [None, Some(Include::Hash(&ids))] {
            assert!(
                !query_hits(&open, "alpha", 1, only, None)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                query_hits(&open, "alpha", 0, only, None)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    fn build_test_open(num_docs: u64, segments: u64) -> Open {
        let (schema, id_field, body, url) = schema();
        let index = Index::create_in_ram(schema);
        index.tokenizers().register(ANALYZER, analyzer());
        let mut writer = index.writer(30_000_000).unwrap();
        let seg_size = (num_docs / segments.max(1)).max(1);
        for i in 0..num_docs {
            let body_text = if i % 4 == 0 {
                format!("alpha beta gamma doc {i}")
            } else if i % 2 == 0 {
                format!("beta gamma delta doc {i}")
            } else {
                format!("gamma epsilon doc {i}")
            };
            writer
                .add_document(doc!(
                    id_field => i,
                    body => body_text,
                    url => format!("https://example.test/doc/{i}")
                ))
                .unwrap();
            if (i + 1) % seg_size == 0 && i + 1 < num_docs {
                writer.commit().unwrap();
            }
        }
        writer.commit().unwrap();
        let reader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let segments = SegmentCache::from_reader(&reader, url);
        Open {
            dir: PathBuf::new(),
            db_path: None,
            built_seq: 0,
            db_id: None,
            cipher_salt: None,
            reader,
            body,
            url,
            meta_stamp: None,
            segments,
            has_sources: None,
        }
    }

    fn percentile_us(samples: &mut [Duration], pct: f64) -> f64 {
        samples.sort_unstable();
        let idx = ((samples.len() - 1) as f64 * pct).round() as usize;
        samples[idx].as_secs_f64() * 1_000_000.0
    }

    fn measure_us(warmups: usize, runs: usize, mut f: impl FnMut()) -> (f64, f64, f64) {
        for _ in 0..warmups {
            f();
        }
        let mut samples = Vec::with_capacity(runs);
        for _ in 0..runs {
            let t0 = Instant::now();
            f();
            samples.push(t0.elapsed());
        }
        let p50 = percentile_us(&mut samples, 0.50);
        let p95 = percentile_us(&mut samples, 0.95);
        let max = samples.last().unwrap().as_secs_f64() * 1_000_000.0;
        (p50, p95, max)
    }

    fn make_ids(count: usize, shape: &str) -> HashSet<i64> {
        let mut set = HashSet::with_capacity(count);
        match shape {
            "dense" => {
                for i in 0..count {
                    set.insert(i as i64);
                }
            }
            "sparse" => {
                for i in 0..count {
                    set.insert((i as i64) * 100_000 + 7);
                }
            }
            "negative" => {
                for i in 0..count {
                    set.insert(-((i as i64) + 1));
                }
            }
            "excl_dense" => {
                for i in 0..count {
                    set.insert((i as i64) * 2);
                }
            }
            _ => unreachable!("unknown shape {shape}"),
        }
        set
    }

    /// Run with:
    /// `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_lexical_filter -- --ignored --nocapture`
    #[test]
    #[ignore = "microbenchmark: set FOOTNOTE_RUN_BENCHES=1 to run"]
    fn bench_lexical_filter() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none_or(|v| v != "1") {
            eprintln!("skipping bench_lexical_filter (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        let open = build_test_open(20_000, 4);
        let warmups = 5;
        let runs = 30;
        println!(
            "{:<10} {:<12} {:>10} {:>10} {:>10} | {:>10} {:>10} {:>10}",
            "count",
            "shape",
            "setup_p50",
            "setup_p95",
            "setup_max",
            "exec_p50",
            "exec_p95",
            "exec_max"
        );
        for &count in &[0_usize, 10, 1_000, 100_000] {
            let shapes: &[&str] = if count == 0 {
                &["dense", "excl_dense"]
            } else {
                &["dense", "sparse", "negative", "excl_dense"]
            };
            for &shape in shapes {
                let ids = make_ids(count, shape);
                let is_excl = shape == "excl_dense";
                let (setup_p50, setup_p95, setup_max) = measure_us(warmups, runs, || {
                    let f = IdFilter::new(&ids);
                    std::hint::black_box(f);
                });
                let (only, except) = if is_excl {
                    (None, Some(&ids))
                } else {
                    (Some(Include::Hash(&ids)), None)
                };
                let (exec_p50, exec_p95, exec_max) = measure_us(warmups, runs, || {
                    let hits = query_hits(&open, "alpha beta", 20, only, except).unwrap();
                    std::hint::black_box(hits);
                });
                println!(
                    "{:<10} {:<12} {:>10.2} {:>10.2} {:>10.2} | {:>10.2} {:>10.2} {:>10.2}",
                    count, shape, setup_p50, setup_p95, setup_max, exec_p50, exec_p95, exec_max
                );
            }
        }
    }

    #[test]
    fn filtered_query_hits_equivalence_dense_sparse_negative_empty_and_exclusion() {
        let open = build_test_open(200, 4);
        let all = query_hits(&open, "alpha beta", 500, None, None).unwrap();
        assert!(!all.is_empty());

        type FilterCase<'a> = (&'a str, Option<HashSet<i64>>, Option<HashSet<i64>>);
        let cases: Vec<FilterCase<'_>> = vec![
            ("empty_only", Some(HashSet::new()), None),
            ("empty_except", None, Some(HashSet::new())),
            ("dense_only", Some((0..50).collect()), None),
            (
                "sparse_only",
                Some([4_i64, 100_000_000, 24, 999_999].into_iter().collect()),
                None,
            ),
            (
                "negative_only",
                Some([-1_i64, -50, -1000].into_iter().collect()),
                None,
            ),
            (
                "mixed_negative_and_positive_only",
                Some([-5_i64, 0, 8, 16, -2].into_iter().collect()),
                None,
            ),
            ("dense_except", None, Some((0..100).step_by(2).collect())),
            (
                "sparse_except",
                None,
                Some([0_i64, 4, 10_000_000].into_iter().collect()),
            ),
            (
                "negative_except",
                None,
                Some([-1_i64, -2].into_iter().collect()),
            ),
            (
                "both_only_and_except",
                Some((0..100).collect()),
                Some((0..100).step_by(3).collect()),
            ),
        ];

        for (name, only, except) in cases {
            let expected: Vec<(i64, f32)> = all
                .iter()
                .copied()
                .filter(|(id, _)| {
                    only.as_ref().is_none_or(|s| s.contains(id))
                        && except.as_ref().is_none_or(|s| !s.contains(id))
                })
                .take(20)
                .collect();
            let raw = only.as_ref().map(Include::Hash);
            let actual = query_hits(&open, "alpha beta", 20, raw, except.as_ref()).unwrap();
            assert_eq!(actual, expected, "case {name}");
            // A prebuilt shared set ranks exactly as the raw include-list does.
            if let Some(ids) = only.as_ref() {
                let set = Arc::new(IdSet::new(ids));
                let shared = Some(Include::Set(&set));
                let actual = query_hits(&open, "alpha beta", 20, shared, except.as_ref()).unwrap();
                assert_eq!(actual, expected, "case {name} (shared set)");
                let mut sorted: Vec<i64> = ids.iter().copied().collect();
                sorted.sort_unstable();
                assert_eq!(set.iter_sorted().collect::<Vec<_>>(), sorted, "case {name}");
                assert_eq!(set.len(), ids.len(), "case {name}");
                assert_eq!(set.is_empty(), ids.is_empty(), "case {name}");
                for &id in &sorted {
                    assert!(set.contains_i64(id), "case {name} id {id}");
                }
                assert!(!set.contains_i64(i64::MIN) && !set.contains_u64(u64::MAX));
            }
        }
    }

    #[test]
    fn missing_id_fast_field_still_errors_with_empty_or_negative_filter() {
        let mut b = tantivy::schema::Schema::builder();
        let body = b.add_text_field("body", tantivy::schema::TEXT);
        let url = b.add_text_field("url", tantivy::schema::TEXT);
        let index = Index::create_in_ram(b.build());
        let mut writer = index.writer(15_000_000).unwrap();
        writer
            .add_document(doc!(body => "alpha", url => "https://example.test/1"))
            .unwrap();
        writer.commit().unwrap();
        let reader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let segments = SegmentCache::from_reader(&reader, url);
        let open = Open {
            dir: PathBuf::new(),
            db_path: None,
            built_seq: 0,
            db_id: None,
            cipher_salt: None,
            reader,
            body,
            url,
            meta_stamp: None,
            segments,
            has_sources: None,
        };
        let empty = HashSet::new();
        let neg: HashSet<i64> = [-1, -2].into_iter().collect();
        assert!(query_hits(&open, "alpha", 10, Some(Include::Hash(&empty)), None).is_err());
        assert!(query_hits(&open, "alpha", 10, Some(Include::Hash(&neg)), None).is_err());
    }

    #[test]
    fn segment_top_n_limit_clamps_to_segment_num_docs() {
        assert_eq!(segment_top_n_limit(1000, 5), 5);
        assert_eq!(segment_top_n_limit(5, 1000), 5);
    }
}
