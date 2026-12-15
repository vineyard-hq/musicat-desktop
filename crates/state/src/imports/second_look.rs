//! A second look at the entries the matcher could not decide from the list alone. Reading a list
//! costs only its own pages, so nothing is asked about a song before the matcher has tried it.
//! Only an entry it left undecided, for a reason more evidence can lift, is described more fully:
//! first by the source's own details of the song, such as its ISRC and guests, then by the
//! enrichment catalogs in their order, each step followed by one more match of that entry. An
//! entry gets at most one details request and one pass through the catalogs, and a lookup that
//! fails leaves it as the first match had it, ready for review.

use std::sync::Arc;

use logic::matching::{Import, Outcome, Verdict};
use music::import::enrich::{Enriched, Enricher};
use music::import::{Details, Source, SourceRecording};

/// Whether `source`, which the matcher's first pass took to `outcome`, gets a second look:
/// it was searched for rather than played from its source, the outcome is one more evidence
/// could still make confident, and there is somewhere to ask for that evidence.
pub(super) fn wanted(
    source: &SourceRecording,
    outcome: &Outcome,
    details: bool,
    enrichers: bool,
) -> bool {
    source.native.is_none() && outcome.wants_evidence() && (details || enrichers)
}

/// The route to `source`'s fuller description, from the source that issued its id.
pub(super) fn details_of<'a>(
    sources: &'a [Arc<dyn Source>],
    source: &SourceRecording,
) -> Option<&'a dyn Details> {
    let kind = source.id.as_ref()?.kind;
    sources
        .iter()
        .find(|reader| reader.kind() == kind)?
        .details()
}

/// Looks at `source` once more, which the first pass took to `first`. Answers the source's
/// fuller description when its details added any, and the verdict to keep: the last one that
/// decided, so a failed lookup never undoes the first pass.
pub(super) async fn look(
    import: &Import<'_>,
    source: SourceRecording,
    first: Verdict,
    details: Option<&dyn Details>,
    enrichers: &[Arc<dyn Enricher>],
) -> (Option<SourceRecording>, Verdict) {
    let mut verdict = first;
    let mut source = source;
    let mut described = None;
    if let Some(details) = details {
        let mut fuller = source.clone();
        match details.detail(&mut fuller).await {
            Ok(true) => {
                keep(
                    &mut verdict,
                    import.again(&fuller, &Enriched::new(&fuller)).await.verdict,
                );
                source = fuller.clone();
                described = Some(fuller);
            }
            Ok(false) => {}
            Err(error) => log::info!("imports: no details for a song: {error}"),
        }
        if settled(&verdict) {
            return (described, verdict);
        }
    }
    let mut enriched = Enriched::new(&source);
    let mut learned = false;
    let names = match &verdict {
        Verdict::Decided(outcome) => outcome.wants_names(),
        Verdict::Deferred(_) => true,
    };
    for enricher in enrichers {
        match enricher.enrich(&source, names).await {
            Ok(enrichment) => {
                enriched.fold(&enrichment);
                learned = true;
            }
            Err(error) if !error.is_transient() => {}
            Err(error) => log::info!(
                "imports: {} could not be asked about a song: {error}",
                enricher.catalog().key()
            ),
        }
    }
    if learned {
        keep(&mut verdict, import.again(&source, &enriched).await.verdict);
    }
    (described, verdict)
}

/// Takes `again` in place of `verdict` when it decided. A deferred match, whose lookup failed,
/// leaves the earlier verdict standing.
fn keep(verdict: &mut Verdict, again: Verdict) {
    if let Verdict::Decided(_) = again {
        *verdict = again;
    }
}

/// Whether `verdict` is as far as more evidence can take it.
fn settled(verdict: &Verdict) -> bool {
    match verdict {
        Verdict::Decided(outcome) => !outcome.wants_evidence(),
        Verdict::Deferred(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use logic::matching::{Candidate, Doubt, Lookup};
    use music::{Track, TrackId};

    use super::*;

    fn proposal(doubts: Vec<Doubt>) -> Outcome {
        Outcome::Ambiguous {
            best: Candidate::song(Track::default()),
            others: Vec::new(),
            doubts,
        }
    }

    #[test]
    fn only_a_searched_entry_more_evidence_could_decide_gets_a_second_look() {
        let source = SourceRecording::new(0, "Song");
        let unsure = proposal(vec![Doubt::UnknownLength]);
        assert!(wanted(&source, &unsure, true, false));
        assert!(wanted(&source, &unsure, false, true));
        // nowhere to ask
        assert!(!wanted(&source, &unsure, false, false));
        // a version or a song another entry took is not a matter of evidence
        assert!(!wanted(
            &source,
            &proposal(vec![Doubt::SameSongTaken]),
            true,
            true
        ));
        let sure = Outcome::Confident {
            pick: Candidate::song(Track::default()),
        };
        assert!(!wanted(&source, &sure, true, true));
        // a song its own service plays is never searched for
        let mut native = source.clone();
        native.native = Some(TrackId::Provider("video".to_owned()));
        let gone = Outcome::NoMatch {
            nearest: Vec::new(),
        };
        assert!(!wanted(&native, &gone, true, true));
        assert!(wanted(&source, &gone, true, true));
    }

    #[test]
    fn a_failed_second_match_keeps_the_first_verdict() {
        let first = Verdict::Decided(Box::new(proposal(vec![Doubt::NearTitle])));
        let mut verdict = first.clone();
        keep(&mut verdict, Verdict::Deferred(Lookup::Offline));
        assert_eq!(verdict, first);
        let sure = Verdict::Decided(Box::new(Outcome::Confident {
            pick: Candidate::song(Track::default()),
        }));
        keep(&mut verdict, sure.clone());
        assert_eq!(verdict, sure);
        assert!(settled(&verdict));
    }
}
