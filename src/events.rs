//! Progress events: what the library is doing while a call runs, for a
//! caller to show (a progress line, an MCP progress notification, a TUI
//! spinner). The library never prints; it hands each [`Event`] to the
//! [`EventSink`] in scope, and the sink decides what to show and how.
//!
//! The sink is ambient rather than a parameter, the way `tracing`
//! dispatches: [`observe`] sets it for everything an async call does,
//! [`with_sink`] for a blocking one. So every function reports progress
//! without a twin taking a sink. It's held per thread, so it doesn't follow
//! work onto another one: carry [`current`] into a `spawn_blocking` or
//! `tokio::spawn` and set it again there.
//!
//! Events arrive in order, on the thread doing the work. The library asks
//! providers, seeds and papers one after another, so nesting (a page inside
//! a provider inside a seed) is implied by the started/finished pairs.

use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Serialize, Serializer};

use crate::provider::{ProviderId, SearchPage};

/// Something the library did or is about to do. Serializes as an object
/// tagged by `event`, e.g. `{"event": "page-received", "provider":
/// "openalex", ...}`; durations as whole milliseconds (`*_ms`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Event {
    /// A provider is asked for one thing.
    ProviderStarted {
        #[serde(serialize_with = "display")]
        provider: ProviderId,
        task: ProviderTask,
    },
    /// One page of a paged list came back.
    PageReceived {
        #[serde(serialize_with = "display")]
        provider: ProviderId,
        /// Raw records consumed before this page.
        offset: usize,
        /// Raw records in this page.
        fetched: usize,
        /// Works kept so far, this page's included.
        kept: usize,
        /// The provider's total for the whole list.
        total: u64,
    },
    /// A provider answered, or failed to.
    ProviderFinished {
        #[serde(serialize_with = "display")]
        provider: ProviderId,
        task: ProviderTask,
        /// Works returned; 0 on an error.
        works: usize,
        /// The provider's total, when it reports one.
        #[serde(skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(rename = "elapsed_ms", serialize_with = "millis")]
        elapsed: Duration,
    },
    /// A request is held back to stay under a provider's rate limit.
    Waiting {
        #[serde(serialize_with = "display")]
        provider: ProviderId,
        #[serde(rename = "wait_ms", serialize_with = "millis")]
        wait: Duration,
    },
    /// A request failed in a way worth trying again (rate-limited, or a
    /// server error), and will be, after `wait`.
    Retrying {
        #[serde(serialize_with = "display")]
        provider: ProviderId,
        /// Which retry this is, from 1.
        retry: u32,
        max_retries: u32,
        #[serde(rename = "wait_ms", serialize_with = "millis")]
        wait: Duration,
        error: String,
    },
    /// One seed of a citation or related-works run is being looked up.
    SeedStarted {
        /// From 0, in the order the seeds were given.
        index: usize,
        count: usize,
        seed: String,
    },
    /// One seed's lists are in, or it failed.
    SeedFinished {
        index: usize,
        count: usize,
        seed: String,
        /// The earlier seed that's the same paper, whose lists were copied.
        #[serde(skip_serializing_if = "Option::is_none")]
        same_as: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// One paper of a whole-library operation is being worked on.
    PaperStarted {
        /// From 0, in `papers.nix` order, counting only the papers the
        /// operation works on.
        index: usize,
        count: usize,
        citation_key: String,
        task: PaperTask,
    },
    /// One paper is done, or failed.
    PaperFinished {
        index: usize,
        count: usize,
        citation_key: String,
        task: PaperTask,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A subprocess (`nix`, `gh`, `git`) is starting.
    CommandStarted { program: String, args: Vec<String> },
    /// A subprocess exited, failed to start, or was killed at its timeout.
    CommandFinished {
        program: String,
        success: bool,
        #[serde(rename = "elapsed_ms", serialize_with = "millis")]
        elapsed: Duration,
    },
    /// A library file was written: `papers.nix`, `excluded.nix`, the search
    /// log, an export manifest.
    FileWritten { path: PathBuf },
}

/// What a provider is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ProviderTask {
    Search,
    AuthorSearch,
    /// A record by DOI.
    Doi,
    /// A record by the provider's own id.
    Lookup,
    References,
    CitedBy,
    Related,
}

/// What a whole-library operation does to one paper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum PaperTask {
    /// `sync`: fetch it if it has no hash yet.
    Fetch,
    /// `sync --from`: add its backed-up PDF back to the store.
    Restore,
    /// `check`: verify its artifact still reproduces.
    Check,
    /// `export pdfs`: copy its local artifact out.
    Export,
}

fn display<T: fmt::Display, S: Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn millis<S: Serializer>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u64(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}

/// Receives the library's [`Event`]s. Called on the thread doing the work,
/// so it should return quickly.
pub trait EventSink: Send + Sync {
    fn event(&self, event: &Event);
}

impl<F: Fn(&Event) + Send + Sync> EventSink for F {
    fn event(&self, event: &Event) {
        self(event)
    }
}

thread_local! {
    static SINK: RefCell<Option<Arc<dyn EventSink>>> = const { RefCell::new(None) };
}

/// The sink in scope on this thread, to carry onto another one.
pub fn current() -> Option<Arc<dyn EventSink>> {
    SINK.with(|sink| sink.borrow().clone())
}

/// Runs `f` with `sink` receiving its events, then puts back whatever sink
/// was in scope before, even if `f` panics.
pub fn with_sink<R>(sink: Arc<dyn EventSink>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Arc<dyn EventSink>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SINK.with(|sink| *sink.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(SINK.with(|current| current.borrow_mut().replace(sink)));
    f()
}

/// Awaits `future` with `sink` receiving its events: the sink is in scope
/// whenever the future is polled, on whichever thread polls it.
pub async fn observe<F: Future>(sink: Arc<dyn EventSink>, future: F) -> F::Output {
    let mut future = pin!(future);
    std::future::poll_fn(|cx| with_sink(sink.clone(), || future.as_mut().poll(cx))).await
}

/// Hands the sink in scope the event `event` builds, if there is a sink;
/// with none, nothing is built.
pub(crate) fn emit(event: impl FnOnce() -> Event) {
    if let Some(sink) = current() {
        sink.event(&event());
    }
}

/// Awaits one provider call, reporting it as an [`Event::ProviderStarted`]
/// and an [`Event::ProviderFinished`]; `counts` gives a result's works and
/// total.
pub(crate) async fn reported<T, E: fmt::Display>(
    provider: ProviderId,
    task: ProviderTask,
    counts: impl FnOnce(&T) -> (usize, Option<u64>),
    call: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    emit(|| Event::ProviderStarted { provider, task });
    let start = Instant::now();
    let result = call.await;
    emit(|| {
        let ((works, total), error) = match &result {
            Ok(value) => (counts(value), None),
            Err(e) => ((0, None), Some(e.to_string())),
        };
        Event::ProviderFinished {
            provider,
            task,
            works,
            total,
            error,
            elapsed: start.elapsed(),
        }
    });
    result
}

/// Runs `work` on the `index`-th of `count` papers, reporting it as an
/// [`Event::PaperStarted`] and an [`Event::PaperFinished`] with what
/// `error` makes of its result.
pub(crate) fn paper<R>(
    (index, count): (usize, usize),
    citation_key: &str,
    task: PaperTask,
    error: impl FnOnce(&R) -> Option<String>,
    work: impl FnOnce() -> R,
) -> R {
    emit(|| Event::PaperStarted {
        index,
        count,
        citation_key: citation_key.to_string(),
        task,
    });
    let result = work();
    emit(|| Event::PaperFinished {
        index,
        count,
        citation_key: citation_key.to_string(),
        task,
        error: error(&result),
    });
    result
}

/// [`paper`]'s `error` for a `Result`.
pub(crate) fn error<T, E: fmt::Display>(result: &Result<T, E>) -> Option<String> {
    result.as_ref().err().map(ToString::to_string)
}

/// [`reported`]'s `counts` for a [`SearchPage`].
pub(crate) fn page_counts(page: &SearchPage) -> (usize, Option<u64>) {
    (page.works.len(), page.total)
}

/// [`reported`]'s `counts` for a single record.
pub(crate) fn one<T>(_: &T) -> (usize, Option<u64>) {
    (1, None)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Collects every event, for tests to check.
    #[derive(Default)]
    pub(crate) struct Recorder(Mutex<Vec<Event>>);

    impl Recorder {
        pub(crate) fn events(&self) -> Vec<Event> {
            self.0.lock().unwrap().clone()
        }
    }

    impl EventSink for Recorder {
        fn event(&self, event: &Event) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    fn written(path: &str) -> Event {
        Event::FileWritten { path: path.into() }
    }

    #[test]
    fn without_a_sink_nothing_is_built() {
        emit(|| panic!("no sink, so the event isn't built"));
    }

    #[test]
    fn a_sink_receives_what_runs_inside_its_scope_only() {
        let recorder = Arc::new(Recorder::default());
        emit(|| written("before"));
        with_sink(recorder.clone(), || emit(|| written("inside")));
        emit(|| written("after"));
        assert_eq!(recorder.events(), [written("inside")]);
        assert!(current().is_none());
    }

    #[test]
    fn an_inner_scope_shadows_the_outer_one_until_it_ends() {
        let outer = Arc::new(Recorder::default());
        let inner = Arc::new(Recorder::default());
        with_sink(outer.clone(), || {
            with_sink(inner.clone(), || emit(|| written("inner")));
            emit(|| written("outer"));
        });
        assert_eq!(inner.events(), [written("inner")]);
        assert_eq!(outer.events(), [written("outer")]);
    }

    #[test]
    fn the_scope_ends_when_its_closure_panics() {
        let recorder = Arc::new(Recorder::default());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_sink(recorder.clone(), || panic!("boom"))
        }));
        assert!(result.is_err());
        assert!(current().is_none());
    }

    #[test]
    fn a_closure_is_a_sink() {
        let count = Arc::new(Mutex::new(0));
        let counted = count.clone();
        let sink: Arc<dyn EventSink> = Arc::new(move |_: &Event| *counted.lock().unwrap() += 1);
        with_sink(sink, || emit(|| written("a")));
        assert_eq!(*count.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn an_observed_future_reports_across_its_awaits() {
        let recorder = Arc::new(Recorder::default());
        observe(recorder.clone(), async {
            emit(|| written("first"));
            tokio::task::yield_now().await;
            emit(|| written("second"));
        })
        .await;
        emit(|| written("outside"));
        assert_eq!(recorder.events(), [written("first"), written("second")]);
    }

    #[test]
    fn events_serialize_tagged_with_durations_in_milliseconds() {
        let event = Event::Retrying {
            provider: ProviderId::SemanticScholar,
            retry: 2,
            max_retries: 5,
            wait: Duration::from_millis(2500),
            error: "HTTP 429".into(),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["event"], "retrying");
        assert_eq!(json["provider"], ProviderId::SemanticScholar.to_string());
        assert_eq!(json["wait_ms"], 2500);
        let finished = Event::ProviderFinished {
            provider: ProviderId::OpenAlex,
            task: ProviderTask::CitedBy,
            works: 3,
            total: None,
            error: None,
            elapsed: Duration::from_secs(1),
        };
        let json = serde_json::to_value(&finished).unwrap();
        assert_eq!(json["task"], "cited-by");
        assert_eq!(json["elapsed_ms"], 1000);
        assert!(json.get("total").is_none() && json.get("error").is_none());
    }
}
