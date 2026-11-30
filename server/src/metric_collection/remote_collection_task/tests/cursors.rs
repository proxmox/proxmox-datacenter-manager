use std::collections::VecDeque;
use std::sync::Mutex;

use super::*;

type Point = (&'static str, i64);

struct Export {
    nodes: Option<&'static str>,
    start: i64,
    points: Result<&'static [Point], proxmox_client::Error>,
    ty: pve_api_types::ClusterMetricsDataType,
}

fn cluster(start: i64, points: &'static [Point]) -> Export {
    Export {
        nodes: None,
        start,
        points: Ok(points),
        ty: pve_api_types::ClusterMetricsDataType::Gauge,
    }
}

fn backfill(nodes: &'static str, start: i64, points: &'static [Point]) -> Export {
    Export {
        nodes: Some(nodes),
        ..cluster(start, points)
    }
}

fn failed_backfill(nodes: &'static str, start: i64) -> Export {
    Export {
        points: Err(proxmox_client::Error::Other("backfill timed out")),
        ..backfill(nodes, start, &[])
    }
}

struct Exports(Mutex<VecDeque<Export>>);

impl Exports {
    fn new(exports: impl IntoIterator<Item = Export>) -> Self {
        Self(Mutex::new(exports.into_iter().collect()))
    }

    async fn collect_at(&self, mut status: RemoteStatus, epoch: i64) -> (ClusterMetrics, i64) {
        let start = tokio::time::Instant::now();
        let (writes, received, _) = collect_pve_metrics("pve", &mut status, self, epoch, || {
            epoch + start.elapsed().as_secs() as i64
        })
        .await
        .unwrap();
        self.assert_consumed();
        (writes, received)
    }

    fn assert_consumed(&self) {
        assert!(self.0.lock().unwrap().is_empty(), "missing export request");
    }
}

#[async_trait::async_trait]
impl pve_api_types::client::PveClient for Exports {
    async fn cluster_metrics_export(
        &self,
        _history: Option<bool>,
        _local_only: Option<bool>,
        nodes: Option<String>,
        start: Option<i64>,
    ) -> Result<ClusterMetrics, proxmox_client::Error> {
        let export = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected export");
        assert_eq!(
            (nodes.as_deref(), start),
            (export.nodes, Some(export.start))
        );
        let seconds = if nodes.is_none() { 3 } else { 10 };
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        let data = export
            .points?
            .iter()
            .map(|&(id, timestamp)| ClusterMetricsData {
                id: id.into(),
                metric: "cpu".into(),
                timestamp,
                ty: export.ty,
                value: 0.5,
            })
            .collect();
        Ok(ClusterMetrics { data })
    }
}

impl ContextFactory for Arc<Exports> {
    fn make_client_factory(&self) -> Result<Arc<dyn ClientFactory + Send + Sync>, Error> {
        Ok(Arc::new(TestClientFactory(Some(self.clone()))))
    }
}

fn cursors(nodes: &[(&str, i64)]) -> RemoteStatus {
    RemoteStatus {
        most_recent_datapoint: nodes.iter().map(|(_, ts)| *ts).max().unwrap_or(0),
        node_most_recent_datapoint: nodes.iter().map(|&(node, ts)| (node.into(), ts)).collect(),
        ..Default::default()
    }
}

struct Scrape {
    status: RemoteStatus,
    writes: ClusterMetrics,
    response_ms: f64,
}

impl Scrape {
    fn timestamps(&self, id: &str) -> Vec<i64> {
        self.writes
            .data
            .iter()
            .filter(|dp| dp.id == id)
            .map(|dp| dp.timestamp)
            .collect()
    }
}

async fn scrape(status: RemoteStatus, exports: impl IntoIterator<Item = Export>) -> Scrape {
    scrape_at(status, exports, 10_000).await
}

async fn scrape_at(
    status: RemoteStatus,
    exports: impl IntoIterator<Item = Export>,
    now: i64,
) -> Scrape {
    scrape_with_store(status, exports, now, store_result).await
}

async fn scrape_with_store(
    status: RemoteStatus,
    exports: impl IntoIterator<Item = Export>,
    now: i64,
    store: impl FnOnce(&str, &ClusterMetrics, i64) -> RrdStoreResult,
) -> Scrape {
    let client = Arc::new(Exports::new(exports));
    let app = client.make_pdm_application().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
    let fetch = RemoteMetricCollectionTask::fetch_single_remote(
        app,
        pve_remote("pve"),
        status,
        tx,
        permit,
        || now,
    );
    let record = async {
        let Some(RrdStoreRequest::Pve {
            metrics,
            response_time,
            remote,
            request_at,
            channel,
            ..
        }) = rx.recv().await
        else {
            panic!("expected a PVE store request");
        };
        assert!(channel.send(store(&remote, &metrics, request_at)).is_ok());
        (metrics, response_time)
    };
    let ((_, status), (writes, response_ms)) = tokio::join!(fetch, record);
    client.assert_consumed();
    Scrape {
        status,
        writes,
        response_ms,
    }
}

#[tokio::test(start_paused = true)]
async fn legacy_cursor_seeds_nodes_from_one_cluster_request() {
    let status = RemoteStatus {
        most_recent_datapoint: 1000,
        ..Default::default()
    };
    let tick = scrape(status, [cluster(1000, &[("node/a", 1010)])]).await;
    assert_eq!(tick.status.node_most_recent_datapoint["a"], 1010);
}

#[tokio::test(start_paused = true)]
async fn steady_nodes_share_one_request_within_sixty_seconds() {
    let status = cursors(&[("a", 1000), ("b", 940)]);
    scrape(status, [cluster(940, &[("node/a", 1010), ("node/b", 950)])]).await;
}

#[tokio::test(start_paused = true)]
async fn returning_node_resumes_from_its_last_cursor() {
    let status = cursors(&[("a", 1000), ("b", 900)]);
    let offline = scrape(status, [cluster(1000, &[("node/a", 1100)])]).await;
    let recovered = scrape(
        offline.status,
        [
            cluster(1100, &[("node/b", 1110)]),
            backfill("b", 900, &[("node/b", 910), ("node/b", 1000)]),
        ],
    )
    .await;
    assert_eq!(recovered.timestamps("node/b"), [910, 1000, 1110]);
    assert_eq!(recovered.status.node_most_recent_datapoint["b"], 1110);
}

#[tokio::test(start_paused = true)]
async fn discovery_recovers_a_peer_behind_the_cluster_start() {
    let mut status = cursors(&[("a", 1170), ("b", 800)]);
    // With views every ten seconds, b's clock stays ninety seconds behind the newest a sample.
    for (now, exports) in [
        (1180, vec![cluster(1170, &[("node/a", 1180)])]),
        (1190, vec![cluster(1180, &[("node/a", 1190)])]),
        (
            1200,
            vec![
                cluster(890, &[("node/a", 1200), ("node/b", 1110)]),
                backfill("b", 800, &[("node/b", 810)]),
            ],
        ),
        (1210, vec![cluster(1200, &[("node/a", 1210)])]),
    ] {
        status = scrape_at(status, exports, now).await.status;
    }
    assert_eq!(status.node_most_recent_datapoint["a"], 1210);
    assert_eq!(status.node_most_recent_datapoint["b"], 1110);
}

#[tokio::test(start_paused = true)]
async fn default_cadence_already_covers_discovery_skew() {
    let mut status = cursors(&[("a", 600)]);
    status.last_collection = Some(600);
    for (now, export) in [
        (1200, cluster(600, &[("node/a", 1200)])),
        (1800, cluster(1200, &[("node/a", 1800)])),
    ] {
        status = scrape_at(status, [export], now).await.status;
        assert_eq!(status.node_most_recent_datapoint["a"], now);
    }
}

#[tokio::test(start_paused = true)]
async fn discovery_uses_pdm_elapsed_time_regardless_of_remote_offset() {
    for offset in [-400, 50] {
        for (elapsed, widen) in [(10, true), (NODE_DISCOVERY_SKEW, false)] {
            let last = 1800 - elapsed;
            let leader = last + offset;
            let mut status = cursors(&[("a", leader)]);
            status.last_collection = Some(last);
            let start = if widen {
                leader - NODE_DISCOVERY_SKEW
            } else {
                leader
            };
            scrape_at(status, [cluster(start, &[])], 1800).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn empty_export_keeps_the_leader_for_discovery() {
    let status = cursors(&[("a", 1180), ("b", 900)]);
    let empty = scrape_at(status, [cluster(1180, &[])], 1190).await;
    let recovered = scrape_at(empty.status, [cluster(880, &[("node/b", 1110)])], 1200).await;
    assert_eq!(recovered.status.node_most_recent_datapoint["a"], 1180);
    assert_eq!(recovered.status.node_most_recent_datapoint["b"], 1110);
}

#[tokio::test(start_paused = true)]
async fn new_node_recovers_history_before_the_cluster_cursor() {
    let status = cursors(&[("a", 1000)]);
    let tick = scrape(
        status,
        [
            cluster(1000, &[("node/b", 1010)]),
            backfill("b", 0, &[("node/b", 950)]),
        ],
    )
    .await;
    assert_eq!(tick.timestamps("node/b"), [950, 1010]);
}

#[tokio::test(start_paused = true)]
async fn failed_backfill_withholds_node_and_storage_writes() {
    let tick = scrape(
        cursors(&[("a", 1000), ("b", 900)]),
        [
            cluster(
                1000,
                &[
                    ("node/b", 1010),
                    ("storage/b/local", 1010),
                    ("qemu/42", 1010),
                ],
            ),
            failed_backfill("b", 900),
        ],
    )
    .await;
    assert!(tick.timestamps("node/b").is_empty());
    assert!(tick.timestamps("storage/b/local").is_empty());
    assert_eq!(tick.status.node_most_recent_datapoint["b"], 900);
    assert_eq!(tick.timestamps("qemu/42"), [1010]);
    assert!(tick.status.backfill_retry_after.contains_key("b"));
}

#[tokio::test(start_paused = true)]
async fn removed_node_does_not_cost_another_node_its_backfill() {
    let unknown = || {
        proxmox_client::Error::Api(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Requested node-list contains unknown nodes - b".into(),
        )
    };
    let tick = scrape(
        cursors(&[("a", 1000), ("b", 800), ("c", 900)]),
        [
            cluster(1000, &[("node/b", 1010), ("node/c", 1010)]),
            Export {
                points: Err(unknown()),
                ..backfill("b,c", 800, &[])
            },
            Export {
                points: Err(unknown()),
                ..backfill("b", 800, &[])
            },
            backfill("c", 900, &[("node/c", 910)]),
        ],
    )
    .await;
    assert!(tick.status.backfill_retry_after.contains_key("b"));
    assert!(!tick.status.backfill_retry_after.contains_key("c"));
    assert!(tick.timestamps("node/b").is_empty());
    assert_eq!(tick.timestamps("node/c"), [910, 1010]);
    assert_eq!(tick.status.node_most_recent_datapoint["c"], 1010);
}

#[tokio::test(start_paused = true)]
async fn backfill_retry_does_not_delay_a_returning_peer() {
    let tick = scrape(
        cursors(&[("a", 1000), ("b", 800), ("c", 900)]),
        [
            cluster(1000, &[("node/b", 1010)]),
            failed_backfill("b", 800),
        ],
    )
    .await;
    let retry_at =
        tokio::time::Instant::now() + Duration::from_secs(FAILED_COLLECTION_RETRY_INTERVAL);
    tokio::time::advance(Duration::from_secs(10)).await;
    let tick = scrape(
        tick.status,
        [
            cluster(
                1000,
                &[("node/a", 1020), ("node/b", 1020), ("node/c", 1020)],
            ),
            backfill("c", 900, &[("node/c", 910)]),
        ],
    )
    .await;
    assert_eq!(tick.timestamps("node/a"), [1020]);
    assert!(tick.timestamps("node/b").is_empty());
    assert_eq!(tick.timestamps("node/c"), [910, 1020]);

    // The cluster export takes three seconds, so its reply arrives one second before expiry.
    tokio::time::sleep_until(retry_at - Duration::from_secs(4)).await;
    let waiting = scrape(tick.status, [cluster(1020, &[("storage/b/local", 1030)])]).await;
    assert!(waiting.timestamps("storage/b/local").is_empty());
    assert_eq!(waiting.status.node_most_recent_datapoint["b"], 800);
    tokio::time::sleep_until(retry_at).await;
    let recovered = scrape(
        waiting.status,
        [
            cluster(1020, &[("node/b", 1040)]),
            backfill("b", 800, &[("node/b", 810)]),
        ],
    )
    .await;
    assert_eq!(recovered.timestamps("node/b"), [810, 1040]);
    assert!(recovered.status.backfill_retry_after.is_empty());
}

#[tokio::test(start_paused = true)]
async fn partial_backfill_leaves_only_the_missing_node_for_retry() {
    let status = cursors(&[("a", 1000), ("b", 900), ("c", 910)]);
    let current = &[
        ("node/b", 1010),
        ("node/c", 1010),
        ("storage/c/local", 1010),
    ];
    let partial = scrape(
        status,
        [
            cluster(1000, current),
            backfill("b,c", 900, &[("node/b", 920)]),
        ],
    )
    .await;
    assert_eq!(partial.timestamps("node/b"), [920, 1010]);
    assert!(partial.timestamps("node/c").is_empty());
    assert!(partial.timestamps("storage/c/local").is_empty());

    let retry_at =
        tokio::time::Instant::now() + Duration::from_secs(FAILED_COLLECTION_RETRY_INTERVAL);
    tokio::time::advance(Duration::from_secs(MIN_COLLECTION_INTERVAL)).await;
    let waiting = scrape(partial.status, [cluster(1000, current)]).await;
    assert!(waiting.timestamps("node/c").is_empty());
    assert!(waiting.timestamps("storage/c/local").is_empty());
    assert_eq!(waiting.status.node_most_recent_datapoint["c"], 910);
    assert_eq!(waiting.response_ms, 3000.0);

    tokio::time::sleep_until(retry_at).await;
    let retry = scrape(
        waiting.status,
        [
            cluster(1000, &[("node/c", 1020), ("storage/c/local", 1020)]),
            backfill("c", 910, &[("node/c", 1010), ("storage/c/local", 1010)]),
        ],
    )
    .await;
    assert_eq!(retry.timestamps("node/c"), [1010, 1020]);
    assert_eq!(retry.timestamps("storage/c/local"), [1010, 1020]);
}

#[tokio::test(start_paused = true)]
async fn unsupported_backfill_does_not_release_a_newer_node_sample() {
    let tick = scrape(
        cursors(&[("a", 1000), ("b", 900)]),
        [
            cluster(1000, &[("node/b", 1010)]),
            Export {
                ty: "other".parse().unwrap(),
                ..backfill("b", 900, &[("node/b", 910)])
            },
        ],
    )
    .await;
    assert!(tick.timestamps("node/b").is_empty());
    assert_eq!(tick.status.node_most_recent_datapoint["b"], 900);
}

#[tokio::test(start_paused = true)]
async fn unsupported_cluster_samples_do_not_trigger_a_backfill() {
    let tick = scrape(
        cursors(&[("a", 1000)]),
        [Export {
            ty: "other".parse().unwrap(),
            ..cluster(1000, &[("node/b", 1010)])
        }],
    )
    .await;
    assert_eq!(tick.status.most_recent_datapoint, 1000);
}

#[tokio::test(start_paused = true)]
async fn failed_path_skips_newer_samples_without_blocking_healthy_series() {
    let points = &[
        ("storage/a/local", 1010),
        ("node/a", 1020),
        ("storage/a/local", 1020),
        ("node/b", 1030),
    ];
    let mut attempted = Vec::new();
    let tick = scrape_with_store(
        cursors(&[("a", 1000), ("b", 1000)]),
        [cluster(1000, points)],
        10_000,
        |remote, metrics, at| {
            store_pve_datapoints(remote, metrics, at, |path, _, ts, _| {
                attempted.push((path.to_owned(), ts));
                anyhow::ensure!(!path.contains("/storage/"), "write failed");
                Ok(())
            })
        },
    )
    .await;
    assert_eq!(
        attempted,
        [
            ("pve/pve/storage/a/local/cpu".into(), 1010),
            ("pve/pve/node/a/cpu".into(), 1020),
            ("pve/pve/node/b/cpu".into(), 1030)
        ]
    );
    assert_eq!(tick.status.node_most_recent_datapoint["a"], 1000);
    assert_eq!(tick.status.node_most_recent_datapoint["b"], 1030);
    assert_eq!(tick.status.most_recent_datapoint, 1030);
    let recovered = scrape(tick.status, [cluster(1000, points)]).await;
    assert!(recovered.status.write_retries.is_empty());
    assert_eq!(recovered.status.node_most_recent_datapoint["a"], 1020);
}

#[tokio::test(start_paused = true)]
async fn permanent_guest_write_failure_releases_the_global_cursor() {
    let points = &[("qemu/42", 1010), ("node/a", 1020)];
    let fail_guest = |remote: &str, metrics: &ClusterMetrics, at| {
        store_pve_datapoints(remote, metrics, at, |path, _, _, _| {
            anyhow::ensure!(!path.contains("/qemu/"), "write failed");
            Ok(())
        })
    };
    let status = scrape_with_store(
        cursors(&[("a", 1000)]),
        [cluster(1000, points)],
        10_000,
        fail_guest,
    )
    .await
    .status;
    assert_eq!(status.node_most_recent_datapoint["a"], 1020);
    assert_eq!(status.most_recent_datapoint, 1000);
    let deadline = 10_000 + MAX_NODE_BACKFILL_AGE;
    let held = scrape_with_store(status, [cluster(1000, points)], deadline - 1, fail_guest).await;
    assert_eq!(held.status.most_recent_datapoint, 1000);
    let tick = scrape_with_store(held.status, [cluster(1000, points)], deadline, fail_guest).await;
    assert_eq!(tick.status.most_recent_datapoint, 1020);
    assert!(
        tick.status.write_retries["pve/pve/qemu/42/cpu"]
            .retry_from
            .is_none()
    );
    scrape_with_store(
        tick.status,
        [cluster(1020, &[("qemu/42", 1030)])],
        deadline + 10,
        fail_guest,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn overlap_is_written_once() {
    let tick = scrape(
        cursors(&[("a", 1000), ("b", 900)]),
        [
            cluster(1000, &[("node/b", 1010)]),
            backfill("b", 900, &[("node/b", 910), ("node/b", 1010)]),
        ],
    )
    .await;
    assert_eq!(tick.timestamps("node/b"), [910, 1010]);
}

#[tokio::test(start_paused = true)]
async fn migrated_guest_history_precedes_its_destination_sample() {
    let tick = scrape(
        cursors(&[("destination", 1000), ("source", 900)]),
        [
            cluster(1000, &[("node/source", 1010), ("qemu/42", 1010)]),
            backfill("source", 900, &[("node/source", 990), ("qemu/42", 1000)]),
        ],
    )
    .await;
    assert_eq!(tick.timestamps("qemu/42"), [1000, 1010]);
}

#[tokio::test(start_paused = true)]
async fn long_outages_and_new_nodes_backfill_at_most_thirty_five_minutes() {
    for status in [
        cursors(&[("a", 6000), ("b", 1000)]),
        cursors(&[("a", 6000)]),
    ] {
        let tick = scrape(
            status,
            [
                cluster(6000, &[("storage/b/local", 6600)]),
                backfill("b", 6600 - 35 * 60, &[("storage/b/local", 4800)]),
            ],
        )
        .await;
        assert_eq!(tick.timestamps("storage/b/local"), [4800, 6600]);
    }
}

#[test]
fn prunes_only_cursors_over_a_day_behind() {
    let day = 24 * 60 * 60;
    let mut status = cursors(&[("leader", 2 * day), ("boundary", day), ("older", day - 1)]);
    prune_stale_node_cursors(&mut status, &BTreeSet::new());
    assert_eq!(
        status.node_most_recent_datapoint,
        cursors(&[("leader", 2 * day), ("boundary", day)]).node_most_recent_datapoint
    );
}

#[tokio::test(start_paused = true)]
async fn each_export_filters_against_its_own_receipt_time() {
    let status = cursors(&[("a", 990), ("b", 900), ("c", 910)]);
    // The cluster reply arrives at 1000 and the backfill at 1010. Only the latter may admit 1065.
    let client = Exports::new([
        cluster(990, &[("node/b", 1065), ("node/c", 1000)]),
        backfill("c", 910, &[("node/c", 1065), ("node/c", 1071)]),
    ]);
    let (writes, received) = client.collect_at(status, 997).await;
    assert_eq!(received, 1010);
    let points: Vec<_> = writes
        .data
        .iter()
        .map(|dp| (dp.id.as_str(), dp.timestamp))
        .collect();
    assert_eq!(points, [("node/c", 1000), ("node/c", 1065)]);
}

#[tokio::test(start_paused = true)]
async fn failed_backfill_keeps_the_cluster_receipt_time() {
    let status = cursors(&[("a", 990), ("b", 900)]);
    let client = Exports::new([cluster(990, &[("node/b", 1000)]), failed_backfill("b", 900)]);
    let (_, received) = client.collect_at(status, 997).await;
    assert_eq!(received, 1000);
}

#[tokio::test(start_paused = true)]
async fn response_time_includes_even_a_failed_backfill() {
    for backfill in [
        backfill("b", 900, &[("node/b", 910)]),
        failed_backfill("b", 900),
    ] {
        let tick = scrape(
            cursors(&[("a", 1000), ("b", 900)]),
            [cluster(1000, &[("node/b", 1010)]), backfill],
        )
        .await;
        assert_eq!(tick.response_ms, 13_000.0);
    }
}
