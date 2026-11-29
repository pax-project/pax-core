//! `--progress`: the library's [`Event`]s, printed on stderr as they
//! happen, so a long run doesn't look hung. For people, a short line for the
//! events worth a glance ([`text_line`]); with `--json`, every event as one
//! `{"progress": <event>}` object per line ([`json_line`]), beside the
//! `{"warning": …}` lines.

use std::sync::Arc;
use std::time::Duration;

use pax_core::events::{Event, EventSink, PaperTask, ProviderTask};

/// A pacer wait shorter than this isn't worth a line: Semantic Scholar's
/// requests are spaced a second apart as a matter of course.
const WAIT_WORTH_NOTING: Duration = Duration::from_secs(2);

/// The sink `--progress` prints through.
pub fn sink(json: bool) -> Arc<dyn EventSink> {
    if json {
        Arc::new(|event: &Event| eprintln!("{}", json_line(event)))
    } else {
        Arc::new(|event: &Event| {
            if let Some(line) = text_line(event) {
                eprintln!("Progress: {line}");
            }
        })
    }
}

pub fn json_line(event: &Event) -> String {
    serde_json::json!({ "progress": event }).to_string()
}

/// What a person is shown for `event`, if anything: provider calls, pages,
/// rate-limit waits and retries, seeds, papers and the commands run. File
/// writes and short pacer waits are left out.
pub fn text_line(event: &Event) -> Option<String> {
    Some(match event {
        Event::ProviderStarted { provider, task } => format!("{provider}: {}", doing(*task)),
        Event::PageReceived {
            provider,
            kept,
            total,
            ..
        } => format!("{provider}: {kept} so far, of {total}"),
        Event::ProviderFinished {
            provider,
            error: Some(error),
            elapsed,
            ..
        } => format!("{provider}: failed after {}: {error}", seconds(*elapsed)),
        Event::ProviderFinished {
            provider,
            works,
            elapsed,
            ..
        } => format!("{provider}: {works} in {}", seconds(*elapsed)),
        Event::Waiting { provider, wait } if *wait >= WAIT_WORTH_NOTING => {
            format!("{provider}: waiting {} for its rate limit", seconds(*wait))
        }
        Event::Retrying {
            provider,
            retry,
            max_retries,
            wait,
            error,
        } => format!(
            "{provider}: {error}; retrying in {} (retry {retry} of {max_retries})",
            seconds(*wait)
        ),
        Event::SeedStarted { index, count, seed } => {
            format!("seed {} of {count}: {seed}", index + 1)
        }
        Event::SeedFinished {
            index,
            count,
            same_as: Some(same_as),
            ..
        } => format!(
            "seed {} of {count}: the same paper as seed {}",
            index + 1,
            same_as + 1
        ),
        Event::SeedFinished {
            index,
            count,
            error: Some(error),
            ..
        } => format!("seed {} of {count}: {error}", index + 1),
        Event::PaperStarted {
            index,
            count,
            citation_key,
            task,
        } => format!(
            "[{}/{count}] {} {citation_key}",
            index + 1,
            paper_doing(*task)
        ),
        Event::PaperFinished {
            index,
            count,
            citation_key,
            error: Some(error),
            ..
        } => format!("[{}/{count}] {citation_key}: {error}", index + 1),
        Event::CommandStarted { program, args } => {
            format!("running {program} {}", args.join(" "))
        }
        _ => return None,
    })
}

fn doing(task: ProviderTask) -> &'static str {
    match task {
        ProviderTask::Search => "searching",
        ProviderTask::AuthorSearch => "searching by author",
        ProviderTask::Doi => "looking up the DOI",
        ProviderTask::Lookup => "looking up the record",
        ProviderTask::References => "fetching references",
        ProviderTask::CitedBy => "fetching citing works",
        ProviderTask::Related => "fetching related works",
        _ => "working",
    }
}

fn paper_doing(task: PaperTask) -> &'static str {
    match task {
        PaperTask::Fetch => "fetching",
        PaperTask::Restore => "restoring",
        PaperTask::Check => "checking",
        PaperTask::Export => "exporting",
        _ => "working on",
    }
}

fn seconds(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pax_core::ProviderId;

    #[test]
    fn a_retry_says_why_how_long_and_how_many_are_left() {
        let event = Event::Retrying {
            provider: ProviderId::SemanticScholar,
            retry: 2,
            max_retries: 5,
            wait: Duration::from_millis(4000),
            error: "Semantic Scholar answered 429".into(),
        };
        assert_eq!(
            text_line(&event).as_deref(),
            Some("semanticscholar: Semantic Scholar answered 429; retrying in 4.0s (retry 2 of 5)")
        );
    }

    #[test]
    fn papers_and_seeds_count_from_one() {
        let paper = Event::PaperStarted {
            index: 0,
            count: 12,
            citation_key: "turing1936".into(),
            task: PaperTask::Fetch,
        };
        assert_eq!(
            text_line(&paper).as_deref(),
            Some("[1/12] fetching turing1936")
        );
        let seed = Event::SeedFinished {
            index: 2,
            count: 3,
            seed: "hoare1978".into(),
            same_as: Some(0),
            error: None,
        };
        assert_eq!(
            text_line(&seed).as_deref(),
            Some("seed 3 of 3: the same paper as seed 1")
        );
    }

    #[test]
    fn short_waits_and_quiet_finishes_are_left_out() {
        let wait = Event::Waiting {
            provider: ProviderId::SemanticScholar,
            wait: Duration::from_secs(1),
        };
        assert_eq!(text_line(&wait), None);
        let seed = Event::SeedFinished {
            index: 0,
            count: 1,
            seed: "hoare1978".into(),
            same_as: None,
            error: None,
        };
        assert_eq!(text_line(&seed), None);
        let written = Event::FileWritten {
            path: "research/papers.nix".into(),
        };
        assert_eq!(text_line(&written), None);
    }

    #[test]
    fn a_json_line_wraps_the_event() {
        let event = Event::Waiting {
            provider: ProviderId::SemanticScholar,
            wait: Duration::from_millis(1500),
        };
        let line: serde_json::Value = serde_json::from_str(&json_line(&event)).unwrap();
        assert_eq!(line["progress"]["event"], "waiting");
        assert_eq!(line["progress"]["wait_ms"], 1500);
    }
}
