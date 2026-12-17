use super::{Open, analyzer};
use anyhow::Result;
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};
use tantivy::{
    DocAddress, DocId, Score, SegmentOrdinal, SegmentReader, Term,
    collector::{
        Collector, ComparableDoc, SegmentCollector, TopDocs, TopNComputer,
        sort_key::NaturalComparator,
    },
    columnar::ColumnValues,
    query::{BooleanQuery, Occur, Query, TermQuery},
    schema::IndexRecordOption,
    tokenizer::TokenStream,
};

enum IdBounds {
    Empty,
    Dense { max: usize },
    Sparse { count: usize },
}

fn classify_ids(ids: &HashSet<i64>) -> IdBounds {
    let mut non_neg_count = 0usize;
    let mut max_non_neg = 0i64;
    for &i in ids {
        if i >= 0 {
            non_neg_count += 1;
            if i > max_non_neg {
                max_non_neg = i;
            }
        }
    }
    if non_neg_count == 0 {
        IdBounds::Empty
    } else if (max_non_neg as u64) < (non_neg_count as u64).saturating_mul(64) + 4096 {
        IdBounds::Dense {
            max: max_non_neg as usize,
        }
    } else {
        IdBounds::Sparse {
            count: non_neg_count,
        }
    }
}

fn build_bitset(ids: &HashSet<i64>, max: usize) -> Vec<u64> {
    let mut words = vec![0_u64; max / 64 + 1];
    for &i in ids {
        if i >= 0 {
            words[i as usize / 64] |= 1 << (i % 64);
        }
    }
    words
}

/// Chunk ids a query keeps, built once per query and shared by the collector's per-segment copies.
/// Ids are dense row ids in practice, so one bit per id answers with one load; negative ids, or ids spread over a range far
/// wider than their count, fall back to a sorted list.
pub(super) enum IdFilter {
    Bits(Vec<u64>),
    Sorted(Vec<i64>),
}

impl IdFilter {
    pub(super) fn new(ids: &HashSet<i64>) -> Self {
        match classify_ids(ids) {
            IdBounds::Empty => Self::Bits(Vec::new()),
            IdBounds::Dense { max } => Self::Bits(build_bitset(ids, max)),
            IdBounds::Sparse { count } => {
                let mut values = Vec::with_capacity(count);
                values.extend(ids.iter().copied().filter(|&i| i >= 0));
                values.sort_unstable();
                Self::Sorted(values)
            }
        }
    }

    #[inline]
    fn is_empty_bits(&self) -> bool {
        matches!(self, Self::Bits(words) if words.is_empty())
    }

    #[inline]
    pub(super) fn contains(&self, id: u64) -> bool {
        match self {
            Self::Bits(words) => words
                .get((id / 64) as usize)
                .is_some_and(|word| (word >> (id % 64)) & 1 == 1),
            Self::Sorted(values) => {
                i64::try_from(id).is_ok_and(|value| values.binary_search(&value).is_ok())
            }
        }
    }
}

type HitKey = (Score, std::cmp::Reverse<u64>);

struct IdFilteredTopDocs {
    limit: usize,
    only: Option<Arc<IdFilter>>,
    except: Option<Arc<IdFilter>>,
}

struct IdFilteredSegmentCollector {
    segment_ord: SegmentOrdinal,
    ids: Arc<dyn ColumnValues<u64>>,
    only: Option<Arc<IdFilter>>,
    except: Option<Arc<IdFilter>>,
    computer: TopNComputer<HitKey, DocAddress, NaturalComparator>,
}

impl Collector for IdFilteredTopDocs {
    type Fruit = Vec<ComparableDoc<HitKey, DocAddress>>;
    type Child = IdFilteredSegmentCollector;

    fn for_segment(
        &self,
        segment_local_id: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        // Open the `id` fast field once per segment for both filtering and tie-breaking.
        let ids = segment
            .fast_fields()
            .u64("id")?
            .first_or_default_col(u64::MAX);
        Ok(IdFilteredSegmentCollector {
            segment_ord: segment_local_id,
            ids,
            only: self.only.clone(),
            except: self.except.clone(),
            computer: TopNComputer::new_with_comparator(self.limit, NaturalComparator),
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
        let id = self.ids.get_val(doc);
        if id == u64::MAX {
            return;
        }
        if self.only.as_ref().is_some_and(|f| !f.contains(id))
            || self.except.as_ref().is_some_and(|f| f.contains(id))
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

pub(super) fn query_hits(
    open: &Open,
    query: &str,
    n: usize,
    only: Option<&HashSet<i64>>,
    except: Option<&HashSet<i64>>,
) -> Result<Vec<(i64, f32)>> {
    if n == 0 {
        return Ok(vec![]);
    }
    let mut analyzer = analyzer();
    let mut terms = BTreeSet::new();
    let mut stream = analyzer.token_stream(query);
    while stream.advance() {
        terms.insert(stream.token().text.clone());
    }
    if terms.is_empty() {
        return Ok(vec![]);
    }

    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(terms.len() * 2);
    for term in &terms {
        clauses.push((
            Occur::Should,
            Box::new(TermQuery::new(
                Term::from_field_text(open.body, term),
                IndexRecordOption::WithFreqs,
            )) as Box<dyn Query>,
        ));
        // Unweighted URL-slug signal (#48): matches crawled documentation URL segments without affecting repos or memory.
        clauses.push((
            Occur::Should,
            Box::new(TermQuery::new(
                Term::from_field_text(open.url, term),
                IndexRecordOption::Basic,
            )) as Box<dyn Query>,
        ));
    }

    let searcher = open.reader.searcher();
    let query = BooleanQuery::new(clauses);
    // Validate the fast field before the collector so a missing column remains an error.
    for segment in searcher.segment_readers() {
        segment.fast_fields().u64("id")?;
    }

    let only_filter = only.map(|ids| Arc::new(IdFilter::new(ids)));
    if only_filter.as_ref().is_some_and(|f| f.is_empty_bits()) {
        return Ok(vec![]);
    }
    let except_filter = except
        .map(IdFilter::new)
        .filter(|f| !f.is_empty_bits())
        .map(Arc::new);

    if only_filter.is_none() && except_filter.is_none() {
        // Stable tie-break: equal scores rank by chunk id, independent of segment layout.
        let top = TopDocs::with_limit(n).tweak_score(|segment: &SegmentReader| {
            let ids = segment
                .fast_fields()
                .u64("id")
                .map(|column| column.first_or_default_col(u64::MAX));
            move |doc: DocId, score: Score| {
                let id = ids.as_ref().map_or(u64::MAX, |column| column.get_val(doc));
                (score, std::cmp::Reverse(id))
            }
        });
        let hits = searcher.search(&query, &top)?;
        return Ok(hits
            .into_iter()
            // A chunk without an id gets `u64::MAX`; it is skipped, as before.
            .filter(|((_, std::cmp::Reverse(id)), _)| *id != u64::MAX)
            .map(|((score, std::cmp::Reverse(id)), _)| (id as i64, score))
            .collect());
    }

    let collector = IdFilteredTopDocs {
        limit: n,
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
        for only in [None, Some(&ids)] {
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
        Open {
            dir: PathBuf::new(),
            built_seq: 0,
            db_id: None,
            cipher_salt: None,
            reader,
            body,
            url,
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
                    (Some(&ids), None)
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
            let actual =
                query_hits(&open, "alpha beta", 20, only.as_ref(), except.as_ref()).unwrap();
            assert_eq!(actual, expected, "case {name}");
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
        let open = Open {
            dir: PathBuf::new(),
            built_seq: 0,
            db_id: None,
            cipher_salt: None,
            reader,
            body,
            url,
        };
        let empty = HashSet::new();
        let neg: HashSet<i64> = [-1, -2].into_iter().collect();
        assert!(query_hits(&open, "alpha", 10, Some(&empty), None).is_err());
        assert!(query_hits(&open, "alpha", 10, Some(&neg), None).is_err());
    }
}
