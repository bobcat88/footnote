use super::{Open, analyzer};
use anyhow::Result;
use std::{collections::BTreeSet, sync::Arc};
use tantivy::{
    Term,
    collector::TopDocs,
    query::{BooleanQuery, Occur, Query, TermQuery},
    schema::IndexRecordOption,
    tokenizer::TokenStream,
};

/// Chunk ids a query keeps, built once per query and shared by the collector's per-segment copies.
/// Ids are dense row ids in practice, so one bit per id answers with one load; negative ids, or ids spread over a range far
/// wider than their count, fall back to a sorted list.
pub(super) enum IdFilter {
    Bits(Vec<u64>),
    Sorted(Vec<i64>),
}

impl IdFilter {
    pub(super) fn new(ids: &std::collections::HashSet<i64>) -> Self {
        let (Some(&min), Some(&max)) = (ids.iter().min(), ids.iter().max()) else {
            return Self::Bits(Vec::new());
        };
        if min >= 0 && (max as u64) < (ids.len() as u64).saturating_mul(64) + 4096 {
            let mut words = vec![0_u64; max as usize / 64 + 1];
            for &i in ids {
                words[i as usize / 64] |= 1 << (i % 64);
            }
            Self::Bits(words)
        } else {
            let mut values: Vec<i64> = ids.iter().copied().collect();
            values.sort_unstable();
            Self::Sorted(values)
        }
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

pub(super) fn query_hits(
    open: &Open,
    query: &str,
    n: usize,
    only: Option<&std::collections::HashSet<i64>>,
    except: Option<&std::collections::HashSet<i64>>,
) -> Result<Vec<(i64, f32)>> {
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
    // Stable tie-break: equal scores rank by chunk id, independent of segment layout.
    let top = TopDocs::with_limit(n.max(1)).tweak_score(|segment: &tantivy::SegmentReader| {
        let ids = segment
            .fast_fields()
            .u64("id")
            .map(|column| column.first_or_default_col(u64::MAX));
        move |doc: tantivy::DocId, score: tantivy::Score| {
            let id = ids.as_ref().map_or(u64::MAX, |column| column.get_val(doc));
            (score, std::cmp::Reverse(id))
        }
    });
    let hits = if only.is_some() || except.is_some_and(|ids| !ids.is_empty()) {
        // FilterCollector clones its predicate per segment, so the set is shared and answers with one load per document.
        let only = only.map(|ids| Arc::new(IdFilter::new(ids)));
        let except = except.map(|ids| Arc::new(IdFilter::new(ids)));
        searcher.search(
            &query,
            &tantivy::collector::FilterCollector::new(
                "id".to_owned(),
                move |id: u64| {
                    only.as_ref().is_none_or(|ids| ids.contains(id))
                        && except.as_ref().is_none_or(|ids| !ids.contains(id))
                },
                top,
            ),
        )?
    } else {
        searcher.search(&query, &top)?
    };

    Ok(hits
        .into_iter()
        // A chunk without an id gets `u64::MAX`; it is skipped, as before.
        .filter(|((_, std::cmp::Reverse(id)), _)| *id != u64::MAX)
        .map(|((score, std::cmp::Reverse(id)), _)| (id as i64, score))
        .collect())
}
