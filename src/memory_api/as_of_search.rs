//! Search as of an earlier date, on two independent time axes.
//!
//! *Valid time* is when a memory was true: its own date, or the time it was
//! recorded when it carries none. *Recorded time* is when this store learned
//! it. An as-of search picks the memories that existed on the requested
//! dates, then derives supersession and expiry from those memories alone, so a
//! later correction cannot hide what was believed before it arrived.

use super::*;
use crate::pipeline::{RECORDED_AT_FILTER, SUPERSEDES_RECORDED_AT_FILTER};
use crate::semantic_relations::SemanticRelationStore;
use chrono::DateTime;
use std::borrow::Cow;

/// The dates an as-of search looks from. Both accept an RFC 3339 time or a
/// `YYYY-MM-DD` date, which covers that whole UTC day.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchAsOf {
    /// Return what was true at this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_at: Option<String>,
    /// Use only what had been recorded by this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_at: Option<String>,
}

impl SearchAsOf {
    pub fn is_empty(&self) -> bool {
        self.valid_at.is_none() && self.known_at.is_none()
    }

    /// Reject dates that cannot be read, before any search runs.
    pub fn validate(&self) -> anyhow::Result<()> {
        self.cutoffs().map(|_| ())
    }

    fn cutoffs(&self) -> anyhow::Result<Cutoffs> {
        let parse = |value: &Option<String>, name: &str| {
            value
                .as_deref()
                .map(|value| {
                    parse_instant(value, DayEdge::End).ok_or_else(|| {
                        anyhow::anyhow!("{name} must be an RFC 3339 time or a YYYY-MM-DD date")
                    })
                })
                .transpose()
        };
        Ok(Cutoffs {
            valid_at: parse(&self.valid_at, "valid_at")?,
            known_at: parse(&self.known_at, "known_at")?,
        })
    }
}

#[derive(Clone, Copy)]
struct Cutoffs {
    valid_at: Option<DateTime<Utc>>,
    known_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy)]
enum DayEdge {
    Start,
    End,
}

/// Read a timestamp. A date without a time means the chosen edge of that day.
fn parse_instant(value: &str, edge: DayEdge) -> Option<DateTime<Utc>> {
    let normalized = crate::temporal::normalize_timestamp(value)?;
    if let Ok(instant) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(instant.with_timezone(&Utc));
    }
    let date = NaiveDate::parse_from_str(&normalized, "%Y-%m-%d").ok()?;
    let time = match edge {
        DayEdge::Start => date.and_hms_opt(0, 0, 0)?,
        DayEdge::End => date.and_hms_nano_opt(23, 59, 59, 999_999_999)?,
    };
    Some(DateTime::from_naive_utc_and_offset(time, Utc))
}

fn recorded_at(document: &SourceDocument) -> Option<DateTime<Utc>> {
    parse_instant(document.filters.get(RECORDED_AT_FILTER)?, DayEdge::Start)
}

/// When a memory became true: its own date, else when it was recorded.
fn valid_from(document: &SourceDocument) -> Option<DateTime<Utc>> {
    document
        .timestamp
        .as_deref()
        .and_then(|value| parse_instant(value, DayEdge::Start))
        .or_else(|| recorded_at(document))
}

/// Read a caller-supplied start date as a message timestamp.
pub(crate) fn valid_from_millis(value: &str) -> Option<i64> {
    parse_instant(value, DayEdge::Start).map(|instant| instant.timestamp_millis())
}

/// Both times of a document in RFC 3339, for as-of results.
pub(crate) fn document_times(document: &SourceDocument) -> (Option<String>, Option<String>) {
    let text = |time: DateTime<Utc>| time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    (
        valid_from(document).map(text),
        recorded_at(document).map(text),
    )
}

/// What one as-of search can see.
pub(crate) struct AsOfView {
    pub(crate) requested: SearchAsOf,
    /// Memories that existed, were not replaced or expired, and match the
    /// caller's filters.
    pub(super) allowed: HashSet<String>,
    /// Relations between the memories that existed, whatever the filters.
    pub(crate) relations: SemanticRelationStore,
    /// Relative phrases such as "last week" resolve against the as-of date.
    pub(super) reference_date: String,
    known_at: Option<DateTime<Utc>>,
}

impl AsOfView {
    /// Whether the store knew by the cutoff which memory this one replaces.
    pub(super) fn knows_replacement_link(&self, document: &SourceDocument) -> bool {
        link_was_known(document, self.known_at)
    }
}

/// A link added after the replacement itself was stored has its own recorded
/// time. Without one, the link is as old as the document.
fn link_was_known(document: &SourceDocument, known_at: Option<DateTime<Utc>>) -> bool {
    let Some(known_at) = known_at else {
        return true;
    };
    document
        .filters
        .get(SUPERSEDES_RECORDED_AT_FILTER)
        .and_then(|value| parse_instant(value, DayEdge::Start))
        .is_none_or(|linked| linked <= known_at)
}

impl MemoryService {
    /// Resolve an as-of request against the current snapshot, or `None` when
    /// the request names no date and ordinary search applies.
    pub(super) fn as_of_view(
        &self,
        as_of: &SearchAsOf,
        filters: &BTreeMap<String, String>,
        filter_ast: Option<&Mem0FilterExpr>,
    ) -> anyhow::Result<Option<AsOfView>> {
        let Cutoffs { valid_at, known_at } = as_of.cutoffs()?;
        // With only a recorded time, look from that moment on both axes for
        // expiry and relative dates.
        let Some(instant) = valid_at.or(known_at) else {
            return Ok(None);
        };
        let existing = self
            .store
            .source_documents()
            .into_iter()
            .filter(|document| !is_session_observation(document))
            // Rejected means it was never right, so no date brings it back.
            .filter(|document| !crate::source::is_rejected(&document.filters))
            .filter(|document| {
                known_at.is_none_or(|cutoff| {
                    recorded_at(document).is_some_and(|recorded| recorded <= cutoff)
                }) && valid_at.is_none_or(|cutoff| {
                    valid_from(document).is_some_and(|started| started <= cutoff)
                })
            })
            .map(|document| {
                if link_was_known(document, known_at) {
                    return Cow::Borrowed(document);
                }
                let mut unlinked = document.clone();
                unlinked.filters.remove("supersedes_id");
                Cow::Owned(unlinked)
            })
            .collect::<Vec<_>>();
        let replaced = existing
            .iter()
            .filter_map(|document| {
                Some((
                    document.filters.get(USER_FILTER)?.as_str(),
                    document.filters.get("supersedes_id")?.as_str(),
                ))
            })
            .collect::<HashSet<_>>();
        let instant_ms = instant.timestamp_millis();
        let allowed = existing
            .iter()
            .filter(|document| {
                let expired = document
                    .filters
                    .get("expires_at_ms")
                    .and_then(|value| value.parse::<i64>().ok())
                    .is_some_and(|expires_at| expires_at <= instant_ms);
                let is_replaced = document.filters.get(USER_FILTER).is_some_and(|user| {
                    replaced.contains(&(user.as_str(), document.doc_id.as_str()))
                });
                !expired
                    && !is_replaced
                    && filters
                        .iter()
                        .all(|(key, value)| document.filters.get(key) == Some(value))
                    && filter_ast.is_none_or(|ast| ast.matches(document))
            })
            .map(|document| document.doc_id.clone())
            .collect();
        let relations = self
            .store
            .semantic_relations_among(existing.iter().map(AsRef::as_ref))?;
        Ok(Some(AsOfView {
            requested: as_of.clone(),
            allowed,
            relations,
            reference_date: instant.format("%Y-%m-%d").to_string(),
            known_at,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: i64 = 86_400_000;

    fn service() -> MemoryService {
        MemoryService::in_memory(crate::default_production_pipeline_options())
    }

    fn id(request_id: &str) -> String {
        memory_document_id("user-a", request_id, 0)
    }

    fn millis(date: &str) -> i64 {
        valid_from_millis(date).unwrap()
    }

    fn message(content: &str, valid_from: Option<&str>, replaces: Option<&str>) -> Message {
        Message {
            role: "user".into(),
            timestamp: valid_from.map(millis),
            content: content.into(),
            expires_at_ms: None,
            supersedes_id: replaces.map(id),
        }
    }

    fn add(service: &mut MemoryService, user: &str, request_id: &str, message: Message) {
        service
            .add(AddRequest {
                request_id: request_id.into(),
                messages: vec![message],
                user_id: user.into(),
                session_id: "session-a".into(),
            })
            .unwrap();
    }

    /// A moment that everything stored so far precedes and everything stored
    /// next follows.
    fn moment() -> String {
        let pause = std::time::Duration::from_millis(5);
        std::thread::sleep(pause);
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        std::thread::sleep(pause);
        now
    }

    fn request(query: &str) -> SearchRequest {
        SearchRequest {
            query: query.into(),
            options: None,
            user_id: "user-a".into(),
            top_k: 10,
            session_id: None,
            scope: None,
            filters: None,
            reference_date: None,
        }
    }

    fn search(
        service: &mut MemoryService,
        query: &str,
        valid_at: Option<&str>,
        known_at: Option<&str>,
    ) -> Vec<SearchMemory> {
        let as_of = SearchAsOf {
            valid_at: valid_at.map(str::to_string),
            known_at: known_at.map(str::to_string),
        };
        service.search_as_of(request(query), &as_of).unwrap().data
    }

    fn found(
        service: &mut MemoryService,
        query: &str,
        valid_at: Option<&str>,
        known_at: Option<&str>,
    ) -> Vec<String> {
        let mut ids = search(service, query, valid_at, known_at)
            .into_iter()
            .map(|hit| hit.id)
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    #[test]
    fn valid_time_and_recorded_time_answer_different_questions() {
        let mut service = service();
        add(
            &mut service,
            "user-a",
            "old",
            message("deploy region is Oregon", Some("2026-01-01"), None),
        );
        let before_correction = moment();
        // Learned later, about a change that had already happened.
        add(
            &mut service,
            "user-a",
            "new",
            message("deploy region is Ohio", Some("2026-02-01"), Some("old")),
        );
        let query = "deploy region";
        let (old, new) = (vec![id("old")], vec![id("new")]);

        assert_eq!(found(&mut service, query, None, None), new);
        // True in January, whatever we learned since.
        assert_eq!(found(&mut service, query, Some("2026-01-15"), None), old);
        // True in March according to what we know today...
        assert_eq!(found(&mut service, query, Some("2026-03-01"), None), new);
        // ...and according to what we believed before the correction.
        assert_eq!(
            found(
                &mut service,
                query,
                Some("2026-03-01"),
                Some(&before_correction)
            ),
            old
        );
        assert_eq!(
            found(&mut service, query, None, Some(&before_correction)),
            old
        );
        // Nothing was true yet, and nothing was recorded yet.
        assert!(found(&mut service, query, Some("2025-12-31"), None).is_empty());
        assert!(found(&mut service, query, None, Some("2020-01-01")).is_empty());
    }

    #[test]
    fn a_date_covers_its_whole_day() {
        let mut service = service();
        let mut noon = message("standup moved to noon", None, None);
        noon.timestamp = Some(millis("2026-01-10") + DAY_MS / 2);
        add(&mut service, "user-a", "noon", noon);
        let query = "standup";
        assert_eq!(
            found(&mut service, query, Some("2026-01-10"), None),
            [id("noon")]
        );
        assert!(found(&mut service, query, Some("2026-01-10T09:00:00Z"), None).is_empty());
        assert!(found(&mut service, query, Some("2026-01-09"), None).is_empty());
    }

    #[test]
    fn inferred_replacement_is_judged_at_the_requested_time() {
        let mut service = service();
        add(
            &mut service,
            "user-a",
            "old",
            message("timeout: 100", Some("2026-01-01"), None),
        );
        add(
            &mut service,
            "user-a",
            "new",
            message("timeout: 150", Some("2026-02-01"), None),
        );
        let hits = search(&mut service, "timeout", Some("2026-01-15"), None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id("old"));
        // The later value must not leak through the claim details either.
        assert!(hits[0]
            .claim_states
            .iter()
            .all(|state| { state.status == crate::semantic_relations::SemanticStatus::Current }));
        assert!(!serde_json::to_string(&hits).unwrap().contains("150"));
        assert_eq!(hits[0].valid_from.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert!(hits[0].recorded_at.is_some());
    }

    #[test]
    fn a_link_added_later_is_not_backdated_to_its_document() {
        let mut service = service();
        for request_id in ["first", "second"] {
            add(
                &mut service,
                "user-a",
                request_id,
                message(&format!("{request_id} cache policy"), None, None),
            );
        }
        let before_link = moment();
        assert!(service
            .supersede("user-a", &id("second"), &id("first"))
            .unwrap());
        let query = "cache policy";
        let mut both = vec![id("first"), id("second")];
        both.sort();
        assert_eq!(found(&mut service, query, None, None), [id("second")]);
        assert_eq!(found(&mut service, query, None, Some(&before_link)), both);
        assert!(search(&mut service, query, None, Some(&before_link))
            .iter()
            .all(|hit| hit.supersedes_id.is_none()));
        // Writing the same link again must not make it look newer.
        let after_link = moment();
        assert!(service
            .supersede("user-a", &id("second"), &id("first"))
            .unwrap());
        assert_eq!(
            found(&mut service, query, None, Some(&after_link)),
            [id("second")]
        );
    }

    #[test]
    fn expired_memories_return_for_the_time_they_were_live() {
        let mut service = service();
        let mut code = message("temporary door note", Some("2026-01-01"), None);
        code.expires_at_ms = Some(millis("2026-02-01") as u64);
        add(&mut service, "user-a", "door", code);
        let query = "temporary door note";
        assert!(found(&mut service, query, None, None).is_empty());
        assert_eq!(
            found(&mut service, query, Some("2026-01-15"), None),
            [id("door")]
        );
        assert!(found(&mut service, query, Some("2026-02-15"), None).is_empty());
    }

    #[test]
    fn as_of_search_keeps_owners_and_filters_apart() {
        let mut service = service();
        add(
            &mut service,
            "user-a",
            "mine",
            message("garden plan roses", Some("2026-01-01"), None),
        );
        // Another user naming this memory must not retire it.
        add(
            &mut service,
            "user-b",
            "theirs",
            message("garden plan tulips", Some("2026-01-01"), Some("mine")),
        );
        assert_eq!(
            found(&mut service, "garden plan", Some("2026-03-01"), None),
            [id("mine")]
        );
        let mut filtered = request("garden plan");
        filtered.filters = Some(BTreeMap::from([("part".to_string(), "2".to_string())]));
        let as_of = SearchAsOf {
            valid_at: Some("2026-03-01".into()),
            known_at: None,
        };
        assert!(service
            .search_as_of(filtered, &as_of)
            .unwrap()
            .data
            .is_empty());
    }

    #[test]
    fn unreadable_dates_are_errors() {
        for bad in ["", "last week", "2026-13-01", "2026"] {
            let as_of = SearchAsOf {
                valid_at: Some(bad.into()),
                known_at: None,
            };
            let error = as_of.validate().unwrap_err().to_string();
            assert!(error.contains("valid_at"), "{bad:?}: {error}");
        }
        assert!(SearchAsOf::default().validate().is_ok());
    }
}
