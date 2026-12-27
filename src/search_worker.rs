use std::collections::HashMap;
use std::sync::mpsc;
use std::thread;

use crate::search::SearchQuery;
use crate::{SearchItem, SEARCH_BATCH_SIZE, UNKNOWN_TS, VISIBLE_RESULTS_LIMIT};

pub(crate) enum SearchEvent {
    DeltaApplied {
        corpus_id: u64,
        tracking_id: Option<u64>,
        total: usize,
        stats: crate::corpus::DeltaStats,
    },
    Progress {
        generation: u64,
        scanned: usize,
        total: usize,
    },
    Done {
        generation: u64,
        items: Vec<SearchItem>,
    },
}

pub(crate) enum SearchWorkerMessage {
    SetCorpus {
        items: Vec<SearchItem>,
    },
    ApplyDelta {
        upserts: Vec<SearchItem>,
        deleted_paths: Vec<Box<str>>,
        corpus_id: u64,
        tracking_id: Option<u64>,
        now_unix: i64,
    },
    ClearRecentEvents,
    Run {
        generation: u64,
        query: String,
        latest_only_mode: bool,
        latest_window_secs: i64,
    },
    Cancel,
    Clear,
}

#[derive(Default)]
struct Worker {
    items: Vec<SearchItem>,
    positions: HashMap<Box<str>, usize>,
    recent: HashMap<Box<str>, i64>,
}

pub(crate) fn spawn_search_worker() -> (
    mpsc::Sender<SearchWorkerMessage>,
    mpsc::Receiver<SearchEvent>,
) {
    let (request_tx, request_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut worker = Worker::default();
        let mut next = None;
        while let Some(message) = next.take().or_else(|| request_rx.recv().ok()) {
            next = worker.handle(message, &request_rx, &event_tx);
        }
    });
    (request_tx, event_rx)
}

impl Worker {
    // A message that interrupts a scan is handled here, just like an idle request.
    fn handle(
        &mut self,
        message: SearchWorkerMessage,
        requests: &mpsc::Receiver<SearchWorkerMessage>,
        events: &mpsc::Sender<SearchEvent>,
    ) -> Option<SearchWorkerMessage> {
        match message {
            SearchWorkerMessage::SetCorpus { items } => {
                self.items = items;
                self.positions = crate::corpus::item_positions(&self.items);
                self.recent.clear();
            }
            SearchWorkerMessage::ApplyDelta {
                upserts,
                deleted_paths,
                corpus_id,
                tracking_id,
                now_unix,
            } => {
                for path in &deleted_paths {
                    self.recent.remove(path.as_ref());
                }
                if tracking_id.is_some() {
                    for item in &upserts {
                        let time = if item.modified_unix_secs == UNKNOWN_TS {
                            now_unix
                        } else {
                            item.modified_unix_secs
                        };
                        self.recent.insert(item.path.clone(), time);
                    }
                }
                let stats = crate::corpus::apply_delta(
                    &mut self.items,
                    &mut self.positions,
                    upserts,
                    &deleted_paths,
                );
                let _ = events.send(SearchEvent::DeltaApplied {
                    corpus_id,
                    tracking_id,
                    total: self.items.len(),
                    stats,
                });
            }
            SearchWorkerMessage::ClearRecentEvents => self.recent.clear(),
            SearchWorkerMessage::Clear => *self = Self::default(),
            SearchWorkerMessage::Cancel => {}
            SearchWorkerMessage::Run {
                generation,
                query,
                latest_only_mode,
                latest_window_secs,
            } => {
                let cutoff = latest_only_mode.then(|| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    now - latest_window_secs
                });
                return self.search(generation, &query, cutoff, requests, events);
            }
        }
        None
    }

    fn search(
        &self,
        generation: u64,
        query: &str,
        cutoff: Option<i64>,
        requests: &mpsc::Receiver<SearchWorkerMessage>,
        events: &mpsc::Sender<SearchEvent>,
    ) -> Option<SearchWorkerMessage> {
        let mut parsed = (!query.is_empty()).then(|| SearchQuery::parse(query));
        // Rank borrowed items with a single timestamp lookup. Only clone the final rows.
        let mut matches = Vec::new();
        let total = self.items.len();
        for (batch, chunk) in self.items.chunks(SEARCH_BATCH_SIZE).enumerate() {
            match requests.try_recv() {
                Ok(message) => return Some(message),
                Err(mpsc::TryRecvError::Disconnected) => return None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            for item in chunk {
                let timestamp = if let Some(minimum) = cutoff {
                    match latest_timestamp(item, &self.recent) {
                        Some(ts) if ts >= minimum => ts,
                        _ => continue,
                    }
                } else {
                    0
                };
                if parsed
                    .as_mut()
                    .is_some_and(|query| !query.matches_item(item))
                {
                    continue;
                }
                matches.push((std::cmp::Reverse(timestamp), item));
                if cutoff.is_none() && matches.len() == VISIBLE_RESULTS_LIMIT {
                    break;
                }
            }

            if matches.len() > VISIBLE_RESULTS_LIMIT {
                matches.select_nth_unstable_by_key(VISIBLE_RESULTS_LIMIT, |row| row.0);
                matches.truncate(VISIBLE_RESULTS_LIMIT);
            }

            let scanned = ((batch + 1) * SEARCH_BATCH_SIZE).min(total);
            events
                .send(SearchEvent::Progress {
                    generation,
                    scanned,
                    total,
                })
                .ok()?;
            if cutoff.is_none() && matches.len() == VISIBLE_RESULTS_LIMIT {
                break;
            }
        }
        if cutoff.is_some() {
            matches.sort_by_key(|row| row.0);
        }
        let items = matches.into_iter().map(|(_, item)| item.clone()).collect();
        let _ = events.send(SearchEvent::Done { generation, items });
        None
    }
}

fn latest_timestamp(
    item: &SearchItem,
    recent_event_by_path: &HashMap<Box<str>, i64>,
) -> Option<i64> {
    recent_event_by_path
        .get(item.path.as_ref())
        .copied()
        .or((item.modified_unix_secs != UNKNOWN_TS).then_some(item.modified_unix_secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SearchItemKind;

    #[test]
    fn worker_applies_deltas_and_tracks_recent_events() {
        let (tx, rx) = spawn_search_worker();
        let item = |path: &str, ts| SearchItem {
            path: path.into(),
            modified_unix_secs: ts,
            kind: SearchItemKind::File,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        tx.send(SearchWorkerMessage::SetCorpus {
            items: vec![item("a", 0), item("b", 0), item("c", 0)],
        })
        .unwrap();
        tx.send(SearchWorkerMessage::ApplyDelta {
            upserts: vec![item("c", UNKNOWN_TS), item("d", UNKNOWN_TS)],
            deleted_paths: vec!["a".into()],
            corpus_id: 1,
            tracking_id: Some(1),
            now_unix: now,
        })
        .unwrap();
        tx.send(SearchWorkerMessage::ApplyDelta {
            upserts: vec![item("c", UNKNOWN_TS)],
            deleted_paths: vec!["b".into()],
            corpus_id: 1,
            tracking_id: Some(1),
            now_unix: now,
        })
        .unwrap();
        tx.send(SearchWorkerMessage::Run {
            generation: 1,
            query: String::new(),
            latest_only_mode: true,
            latest_window_secs: 60,
        })
        .unwrap();
        let items = loop {
            if let SearchEvent::Done {
                generation: 1,
                items,
            } = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
            {
                break items;
            }
        };
        let mut paths: Vec<_> = items.iter().map(|item| item.path.as_ref()).collect();
        paths.sort_unstable();
        assert_eq!(paths, vec!["c", "d"]);
        tx.send(SearchWorkerMessage::ClearRecentEvents).unwrap();
        tx.send(SearchWorkerMessage::Run {
            generation: 2,
            query: String::new(),
            latest_only_mode: true,
            latest_window_secs: 60,
        })
        .unwrap();
        let items = loop {
            if let SearchEvent::Done {
                generation: 2,
                items,
            } = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
            {
                break items;
            }
        };
        assert!(items.is_empty());
    }

    #[test]
    fn clear_during_search_clears_all_worker_state() {
        let mut worker = Worker::default();
        let (tx, rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        worker.handle(
            SearchWorkerMessage::SetCorpus {
                items: vec![SearchItem {
                    path: "a".into(),
                    modified_unix_secs: 0,
                    kind: SearchItemKind::File,
                }],
            },
            &rx,
            &event_tx,
        );
        worker.recent.insert("a".into(), 1);
        tx.send(SearchWorkerMessage::Clear).unwrap();
        let interrupt = worker.search(1, "", None, &rx, &event_tx).unwrap();
        assert!(events.try_recv().is_err());
        worker.handle(interrupt, &rx, &event_tx);
        assert!(worker.items.is_empty() && worker.positions.is_empty() && worker.recent.is_empty());
    }

    #[test]
    fn new_query_interrupts_previous_query_without_publishing_stale_results() {
        let mut worker = Worker {
            items: vec![SearchItem {
                path: "abc.txt".into(),
                modified_unix_secs: 10,
                kind: SearchItemKind::File,
            }],
            ..Worker::default()
        };
        let (tx, rx) = mpsc::channel();
        let (output, events) = mpsc::channel();
        tx.send(SearchWorkerMessage::Run {
            generation: 2,
            query: "txt".into(),
            latest_only_mode: false,
            latest_window_secs: 0,
        })
        .unwrap();
        let interrupt = worker.search(1, "abc", None, &rx, &output).unwrap();
        worker.handle(interrupt, &rx, &output);
        assert!(matches!(
            events.recv().unwrap(),
            SearchEvent::Progress { generation: 2, .. }
        ));
        assert!(
            matches!(events.recv().unwrap(), SearchEvent::Done { generation: 2, items } if items.len() == 1)
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn searches_substrings_and_paths_for_plain_and_boolean_queries() {
        let corpus: Vec<SearchItem> = [
            "C:\\files\\invoice.pdf",
            "C:\\files\\annual-report.txt",
            "C:\\report\\other.txt",
        ]
        .into_iter()
        .map(|path| SearchItem {
            path: path.into(),
            modified_unix_secs: 0,
            kind: SearchItemKind::File,
        })
        .collect();
        let (_request_tx, request_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();

        let worker = Worker {
            items: corpus,
            ..Worker::default()
        };
        for (query, expected) in [("invoice AND pdf", 1), ("report", 2)] {
            worker.search(1, &query.to_ascii_lowercase(), None, &request_rx, &event_tx);
            let items = event_rx
                .try_iter()
                .find_map(|event| match event {
                    SearchEvent::Done { items, .. } => Some(items),
                    _ => None,
                })
                .unwrap();
            assert_eq!(items.len(), expected, "query: {query}");
        }
    }

    #[test]
    fn latest_results_are_limited_after_sorting() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let count = SEARCH_BATCH_SIZE + VISIBLE_RESULTS_LIMIT + 1;
        let corpus: Vec<SearchItem> = (0..count)
            .map(|i| SearchItem {
                path: format!("C:\\test\\{i}.txt").into(),
                modified_unix_secs: now - (count - 1 - i) as i64,
                kind: SearchItemKind::File,
            })
            .collect();
        let (_request_tx, request_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();

        let worker = Worker {
            items: corpus,
            ..Worker::default()
        };
        worker.search(1, "", Some(now - count as i64 - 60), &request_rx, &event_tx);

        let items = event_rx
            .try_iter()
            .find_map(|event| match event {
                SearchEvent::Done { items, .. } => Some(items),
                _ => None,
            })
            .unwrap();
        assert_eq!(items.len(), VISIBLE_RESULTS_LIMIT);
        assert_eq!(items.first().unwrap().modified_unix_secs, now);
        assert_eq!(
            items.last().unwrap().modified_unix_secs,
            now - VISIBLE_RESULTS_LIMIT as i64 + 1
        );
    }
}
