//! Which segments hold a word or a piece of typed evidence.

use super::catalog::{SegmentConnectionProfile, SegmentRoutingSummary};
use crate::interned_text::InternedText;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The postings of one store. Snapshots and composed views share them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RoutingPostings {
    /// The segments of each word with their weight: highest first, then by id.
    terms: HashMap<InternedText, Vec<(InternedText, f32)>>,
    /// The segments of each `"kind:term"`, by id.
    typed_evidence: HashMap<InternedText, Vec<InternedText>>,
}

impl RoutingPostings {
    pub(super) fn from_parts(
        summaries: &HashMap<String, Arc<SegmentRoutingSummary>>,
        connection_profiles: &HashMap<String, Arc<SegmentConnectionProfile>>,
    ) -> Self {
        let mut postings = Self::default();
        for (segment_id, summary) in summaries {
            let segment_id = InternedText::from(segment_id);
            for (term, weight) in summary_term_weights(summary) {
                postings
                    .terms
                    .entry(term.into())
                    .or_default()
                    .push((segment_id.clone(), weight));
            }
        }
        for segments in postings.terms.values_mut() {
            sort_weighted(segments);
        }
        for (segment_id, profile) in connection_profiles {
            let segment_id = InternedText::from(segment_id);
            for key in typed_evidence_keys(profile) {
                postings
                    .typed_evidence
                    .entry(key.into())
                    .or_default()
                    .push(segment_id.clone());
            }
        }
        for segments in postings.typed_evidence.values_mut() {
            segments.sort();
        }
        postings
    }

    /// Update the words of one segment whose summary changed from `old` to
    /// `new`; either is absent for an added or removed segment. The result is
    /// what [`Self::from_parts`] would build.
    pub(super) fn update_terms(
        &mut self,
        segment_id: &str,
        old: Option<&SegmentRoutingSummary>,
        new: Option<&SegmentRoutingSummary>,
    ) {
        let old_weights = old.map(summary_term_weights).unwrap_or_default();
        let new_weights = new.map(summary_term_weights).unwrap_or_default();
        for term in old_weights.keys() {
            if new_weights.contains_key(term) {
                continue;
            }
            let segments = self
                .terms
                .get_mut(*term)
                .expect("removed segment must be listed for its term");
            segments.retain(|(id, _)| id != segment_id);
            if segments.is_empty() {
                self.terms.remove(*term);
            }
        }
        for (term, weight) in new_weights {
            match old_weights.get(term) {
                Some(old_weight) if old_weight.to_bits() == weight.to_bits() => continue,
                Some(_) => {
                    let segments = self
                        .terms
                        .get_mut(term)
                        .expect("kept segment must be listed for its term");
                    segments
                        .iter_mut()
                        .find(|(id, _)| id == segment_id)
                        .expect("kept segment must be listed for its term")
                        .1 = weight;
                    sort_weighted(segments);
                }
                None => {
                    let segments = self.terms.entry(term.into()).or_default();
                    segments.push((segment_id.into(), weight));
                    sort_weighted(segments);
                }
            }
        }
    }

    /// Like [`Self::update_terms`], for the typed evidence of a segment.
    pub(super) fn update_typed_evidence(
        &mut self,
        segment_id: &str,
        old: Option<&SegmentConnectionProfile>,
        new: Option<&SegmentConnectionProfile>,
    ) {
        let old_keys = old.map(typed_evidence_keys).unwrap_or_default();
        let new_keys = new.map(typed_evidence_keys).unwrap_or_default();
        for key in old_keys.symmetric_difference(&new_keys) {
            if new_keys.contains(key) {
                let segments = self.typed_evidence.entry(key.into()).or_default();
                if let Err(at) = segments.binary_search_by(|id| id.as_str().cmp(segment_id)) {
                    segments.insert(at, segment_id.into());
                }
            } else if let Some(segments) = self.typed_evidence.get_mut(key.as_str()) {
                segments.retain(|id| id != segment_id);
                if segments.is_empty() {
                    self.typed_evidence.remove(key.as_str());
                }
            }
        }
    }
}

/// The postings of a catalog. A view composed from several stores keeps those
/// of each store and puts the store's name in front of its segment ids when it
/// reads them, instead of building everything again under the new names.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct CatalogPostings(Vec<(String, Arc<RoutingPostings>)>);

impl From<RoutingPostings> for CatalogPostings {
    fn from(postings: RoutingPostings) -> Self {
        Self(vec![(String::new(), Arc::new(postings))])
    }
}

impl CatalogPostings {
    /// The postings of a catalog that was not composed.
    pub(super) fn single(&self) -> Option<&RoutingPostings> {
        match self.0.as_slice() {
            [(prefix, postings)] if prefix.is_empty() => Some(postings),
            _ => None,
        }
    }

    pub(super) fn add_store(&mut self, namespace: &str, store: &Self) {
        for (prefix, postings) in &store.0 {
            self.0
                .push((format!("{namespace}:{prefix}"), Arc::clone(postings)));
        }
    }

    /// How many segments hold `term`.
    pub(super) fn segment_count(&self, term: &str) -> usize {
        self.0
            .iter()
            .filter_map(|(_, postings)| postings.terms.get(term))
            .map(Vec::len)
            .sum()
    }

    pub(super) fn is_only_segment(&self, term: &str, segment_id: &str) -> bool {
        self.segment_count(term) == 1
            && self.0.iter().any(|(prefix, postings)| {
                segment_id.strip_prefix(prefix.as_str()).is_some_and(|id| {
                    postings
                        .terms
                        .get(term)
                        .is_some_and(|segments| segments[0].0 == *id)
                })
            })
    }

    /// The first `limit` segments that hold `term`: highest weight first, then
    /// by id.
    pub(super) fn heaviest_segments(&self, term: &str, limit: usize) -> Vec<(String, f32)> {
        let mut found = Vec::new();
        for (prefix, postings) in &self.0 {
            let segments = postings.terms.get(term).into_iter().flatten();
            found.extend(
                segments
                    .take(limit)
                    .map(|(id, weight)| (format!("{prefix}{id}"), *weight)),
            );
        }
        if self.0.len() > 1 {
            found.sort_by(compare_weighted);
            found.truncate(limit);
        }
        found
    }

    /// The first `limit` segments with this typed evidence, by id.
    pub(super) fn segments_with_evidence(&self, key: &str, limit: usize) -> Vec<String> {
        let mut found = Vec::new();
        for (prefix, postings) in &self.0 {
            let segments = postings.typed_evidence.get(key).into_iter().flatten();
            found.extend(segments.take(limit).map(|id| format!("{prefix}{id}")));
        }
        if self.0.len() > 1 {
            found.sort();
            found.truncate(limit);
        }
        found
    }

    /// Every word and every `"kind:term"` with its segments in stored order
    /// and weights as bits.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(super) fn snapshot(&self) -> (Vec<(String, Vec<(String, u32)>)>, Vec<(String, Vec<String>)>) {
        let mut terms = HashSet::new();
        let mut evidence = HashSet::new();
        for (_, postings) in &self.0 {
            terms.extend(postings.terms.keys().cloned());
            evidence.extend(postings.typed_evidence.keys().cloned());
        }
        let mut terms = terms
            .into_iter()
            .map(|term| {
                let segments = self.heaviest_segments(&term, usize::MAX);
                let segments = segments.into_iter().map(|(id, weight)| (id, weight.to_bits()));
                (term.to_string(), segments.collect())
            })
            .collect::<Vec<_>>();
        terms.sort();
        let mut evidence = evidence
            .into_iter()
            .map(|key| (key.to_string(), self.segments_with_evidence(&key, usize::MAX)))
            .collect::<Vec<_>>();
        evidence.sort();
        (terms, evidence)
    }
}

fn compare_weighted<T: Ord>(left: &(T, f32), right: &(T, f32)) -> Ordering {
    right
        .1
        .total_cmp(&left.1)
        .then_with(|| left.0.cmp(&right.0))
}

fn sort_weighted(segments: &mut [(InternedText, f32)]) {
    segments.sort_by(compare_weighted);
}

/// The words of a summary with their weight for choosing segments.
fn summary_term_weights(summary: &SegmentRoutingSummary) -> HashMap<&str, f32> {
    let mut weights = HashMap::new();
    for term in summary
        .terms
        .keys()
        .chain(summary.entities.keys())
        .chain(summary.topics.keys())
        .chain(summary.local_memory.keys())
    {
        weights
            .entry(term.as_str())
            .or_insert_with(|| summary.local_term_weight(term));
    }
    weights
}

/// The `"kind:term"` keys of a connection profile.
pub(super) fn typed_evidence_keys(profile: &SegmentConnectionProfile) -> HashSet<String> {
    [
        ("person", &profile.people),
        ("subject", &profile.subjects),
        ("time", &profile.times),
        ("action", &profile.actions),
        ("object", &profile.objects),
    ]
    .iter()
    .flat_map(|(kind, terms)| terms.iter().map(move |term| format!("{kind}:{term}")))
    .collect()
}
