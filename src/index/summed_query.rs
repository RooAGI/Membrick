//! A query that adds up the scores of many optional parts.
//!
//! It finds and scores the same documents as a Tantivy `BooleanQuery` of
//! optional clauses. Tantivy sets up a buffer for thousands of documents for
//! every word, and opens a word's postings before it knows whether the word is
//! there. Session indexes hold a few dozen documents and lack most words of a
//! question, so that setup cost more than the search itself.

use std::sync::Arc;
use tantivy::query::{
    BooleanQuery, EmptyScorer, EnableScoring, Explanation, Occur, Query, Scorer, Weight,
};
use tantivy::schema::Field;
use tantivy::{DocId, DocSet, InvertedIndexReader, Score, SegmentReader, Term, TERMINATED};

/// What an index must hold before a part can match anything in it.
#[derive(Clone, Debug)]
enum Needs {
    Nothing,
    Term(Term),
    Field(Field),
}

#[derive(Clone, Debug, Default)]
pub(super) struct SummedQuery {
    parts: Vec<(Arc<dyn Query>, Needs)>,
}

impl SummedQuery {
    /// Add an optional part. A part that is itself a sum of optional parts is
    /// taken apart, which leaves its total unchanged.
    pub(super) fn add(&mut self, query: &dyn Query) {
        if let Some(query) = query.downcast_ref::<Box<dyn Query>>() {
            return self.add(query.as_ref());
        }
        if let Some(sum) = query.downcast_ref::<BooleanQuery>().filter(|query| {
            query.get_minimum_number_should_match() == 1
                && query
                    .clauses()
                    .iter()
                    .all(|(occur, _)| *occur == Occur::Should)
        }) {
            for (_, clause) in sum.clauses() {
                self.add(clause.as_ref());
            }
            return;
        }
        let needs = single_term(query).map_or(Needs::Nothing, Needs::Term);
        self.parts.push((Arc::from(query.box_clone()), needs));
    }

    /// Add an optional part that matches only words of `field`.
    pub(super) fn add_in_field(&mut self, field: Field, query: impl Query) {
        self.parts.push((Arc::new(query), Needs::Field(field)));
    }
}

/// The term of a plain, possibly boosted, term query. Tantivy does not expose
/// the inside of a boosted query, except in its debug text. Any other text
/// only means that the part is searched without the shortcut.
fn single_term(query: &dyn Query) -> Option<Term> {
    let text = format!("{query:?}");
    if !text
        .trim_start_matches("Boost(query=")
        .starts_with("TermQuery(")
    {
        return None;
    }
    let mut found = None;
    query.query_terms(&mut |term, _| found = Some(term.clone()));
    found
}

impl Query for SummedQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let parts = self
            .parts
            .iter()
            .map(|(query, needs)| Ok((query.weight(scoring)?, needs.clone())))
            .collect::<tantivy::Result<_>>()?;
        Ok(Box::new(SummedWeight { parts }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for (query, _) in &self.parts {
            query.query_terms(visitor);
        }
    }
}

struct SummedWeight {
    parts: Vec<(Box<dyn Weight>, Needs)>,
}

impl Weight for SummedWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut fields = OpenFields::new(reader);
        let mut totals: Vec<Option<Score>> = vec![None; reader.max_doc() as usize];
        for (weight, needs) in &self.parts {
            let can_match = match needs {
                Needs::Nothing => true,
                Needs::Term(term) => match fields.open(term.field())? {
                    Some(index) => index.get_term_info(term)?.is_some(),
                    None => false,
                },
                Needs::Field(field) => fields.open(*field)?.is_some(),
            };
            if !can_match {
                continue;
            }
            let mut scorer = weight.scorer(reader, boost)?;
            let mut doc = scorer.doc();
            while doc != TERMINATED {
                *totals[doc as usize].get_or_insert(0.0) += scorer.score();
                doc = scorer.advance();
            }
        }
        let found = totals
            .into_iter()
            .enumerate()
            .filter_map(|(doc, total)| Some((doc as DocId, total?)))
            .collect::<Vec<_>>();
        if found.is_empty() {
            return Ok(Box::new(EmptyScorer));
        }
        Ok(Box::new(SummedScorer { found, next: 0 }))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.doc() > doc || scorer.seek(doc) != doc {
            return Err(tantivy::TantivyError::InvalidArgument(format!(
                "Document #({doc}) does not match"
            )));
        }
        Ok(Explanation::new("Sum of optional parts", scorer.score()))
    }
}

/// The word lists of one index, each opened once per search. Tantivy does not
/// remember that a field is empty and would open it again for every word.
struct OpenFields<'a> {
    reader: &'a SegmentReader,
    opened: Vec<(Field, Option<Arc<InvertedIndexReader>>)>,
}

impl<'a> OpenFields<'a> {
    fn new(reader: &'a SegmentReader) -> Self {
        Self {
            reader,
            opened: Vec::new(),
        }
    }

    /// The words of `field`, or `None` when no document has any.
    fn open(&mut self, field: Field) -> tantivy::Result<Option<&InvertedIndexReader>> {
        let place = match self.opened.iter().position(|(opened, _)| *opened == field) {
            Some(place) => place,
            None => {
                let index = self.reader.inverted_index(field)?;
                let index = (index.terms().num_terms() > 0).then_some(index);
                self.opened.push((field, index));
                self.opened.len() - 1
            }
        };
        Ok(self.opened[place].1.as_deref())
    }
}

struct SummedScorer {
    /// Matching documents in ascending order, with their total scores.
    found: Vec<(DocId, Score)>,
    next: usize,
}

impl DocSet for SummedScorer {
    fn advance(&mut self) -> DocId {
        self.next += 1;
        self.doc()
    }

    fn doc(&self) -> DocId {
        self.found.get(self.next).map_or(TERMINATED, |(doc, _)| *doc)
    }

    fn size_hint(&self) -> u32 {
        self.found.len() as u32
    }
}

impl Scorer for SummedScorer {
    fn score(&mut self) -> Score {
        self.found[self.next].1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::collector::TopDocs;
    use tantivy::query::{AllQuery, BoostQuery, FuzzyTermQuery, PhraseQuery, QueryParser};
    use tantivy::schema::{Schema, TEXT};
    use tantivy::{doc, Index};

    /// Every document the query finds, with its score.
    fn found(index: &Index, query: &dyn Query) -> Vec<(DocId, Score)> {
        let searcher = index.reader().unwrap().searcher();
        let mut found = searcher
            .search(query, &TopDocs::with_limit(100))
            .unwrap()
            .into_iter()
            .map(|(score, address)| (address.doc_id, score))
            .collect::<Vec<_>>();
        found.sort_by_key(|(doc, _)| *doc);
        found
    }

    #[test]
    fn finds_and_scores_the_same_documents_as_tantivy() {
        let mut schema = Schema::builder();
        let content = schema.add_text_field("content", TEXT);
        let heading = schema.add_text_field("heading", TEXT);
        // No document has a tag, as in most session indexes.
        let tags = schema.add_text_field("tags", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for (text, title) in [
            ("the deploy region is ohio", "deploy notes"),
            ("we moved the deploy to oregon", ""),
            ("run search is slow in ohio", "search"),
            ("lunch was good", "lunch"),
            ("deploys fail when the region is wrong", "failures"),
        ] {
            writer
                .add_document(doc!(content => text, heading => title))
                .unwrap();
        }
        writer.commit().unwrap();

        let mut parser = QueryParser::for_index(&index, vec![content, heading, tags]);
        parser.set_field_boost(content, 2.0);
        parser.set_field_boost(tags, 3.0);
        for text in [
            "deploy region",
            "ohio",
            "missing words only",
            "+deploy -ohio region",
            "\"deploy region\" lunch",
            "slow (-missing)^2",
            "slow -missing",
            "heading:deploy tags:deploy ohio",
        ] {
            let parsed = parser.parse_query(text).unwrap();
            let fuzzy = |field| {
                let term = Term::from_field_text(field, "deplo");
                BoostQuery::new(Box::new(FuzzyTermQuery::new(term, 1, true)), 1.5)
            };
            let phrase = PhraseQuery::new(
                ["run", "search"]
                    .map(|word| Term::from_field_text(content, word))
                    .to_vec(),
            );

            let mut summed = SummedQuery::default();
            summed.add_in_field(content, fuzzy(content));
            summed.add_in_field(tags, fuzzy(tags));
            summed.add(parsed.as_ref());
            summed.add(&phrase);
            let tantivy = BooleanQuery::union(vec![
                Box::new(fuzzy(content)),
                Box::new(fuzzy(tags)),
                parsed,
                Box::new(phrase),
            ]);

            let (ours, theirs) = (found(&index, &summed), found(&index, &tantivy));
            assert_eq!(ours.len(), theirs.len(), "{text}");
            for ((doc, score), (their_doc, their_score)) in ours.iter().zip(&theirs) {
                assert_eq!(doc, their_doc, "{text}");
                assert!((score - their_score).abs() < 1e-4, "{text}");
            }
        }
        assert_eq!(found(&index, &AllQuery).len(), 5);
    }
}
