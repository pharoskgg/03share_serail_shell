/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话管理器与会话的集成测试，后端使用 FakeFactory
 *
 * @author  Claude Code
 * @date    2026/11/25
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/25  |V1.0.0  |Claude Code         |create
 * @warning
 */

use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use super::queue::{OutQueue, PAUSE_BYTES};
use super::test_support::FakeFactory;
use super::*;
use crate::backend::Registry;
use crate::log::{Direction, LogLine};
use crate::permission::{ClientInfo, CoreError, Role};

/* 线程或 channel 卡住时让测试失败而不是挂死整个测试集 */
const LIMIT: Duration = Duration::from_secs(10);

async fn run<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(LIMIT, f).await.expect("test timed out")
}

fn client(name: &str, role: Role, readonly: bool) -> ClientInfo {
    ClientInfo {
        conn_id: 1,
        name: name.to_string(),
        role,
        readonly,
    }
}

fn ai() -> ClientInfo {
    client("a", Role::Ai, false)
}

fn human() -> ClientInfo {
    client("h", Role::Human, false)
}

/* 返回管理器、临时目录(必须活到测试结束)与 open 计数 */
fn manager() -> (Arc<Manager>, tempfile::TempDir, Arc<AtomicUsize>) {
    let dir = tempfile::tempdir().unwrap();
    let factory = FakeFactory::default();
    let opens = Arc::clone(&factory.opens);
    let mut registry = Registry::new();
    registry.register(Arc::new(factory));
    let mgr = Manager::new(registry, dir.path().join("logs"));
    (mgr, dir, opens)
}

async fn create(mgr: &Arc<Manager>, params: Value) -> Arc<Session> {
    let (info, existing) = mgr.create(&ai(), "fake", None, params).await.unwrap();
    assert!(!existing);
    mgr.find(&info.id.to_string()).unwrap()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/* 收集 Output 帧直到累计内容包含 needle */
async fn recv_until(rx: &mut UnboundedReceiver<OutFrame>, needle: &[u8]) -> Vec<u8> {
    let mut got = Vec::new();
    while !contains(&got, needle) {
        match rx.recv().await.expect("subscriber channel closed") {
            OutFrame::Output(data) => got.extend_from_slice(&data),
            other => panic!("unexpected frame {other:?}"),
        }
    }
    got
}

/* 轮询直到历史里出现 needle，保证后续操作发生在这段输出被会话线程处理之后 */
async fn wait_history(session: &Session, needle: &[u8]) {
    while !contains(&session.read_since(0, usize::MAX).data, needle) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn read_log(path: &Path) -> Vec<LogLine> {
    let content = std::fs::read_to_string(path).unwrap();
    content.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

async fn next_event(rx: &mut broadcast::Receiver<CoreEvent>) -> CoreEvent {
    rx.recv().await.expect("event channel closed")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_cannot_write() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        let ro = client("r", Role::Human, true);
        assert_eq!(session.write(&ro, b"x").await, Err(CoreError::Readonly));
        assert_eq!(session.set_input(&ro, false), Err(CoreError::Readonly));
        assert_eq!(session.resize(&ro, 10, 10).await, Err(CoreError::Readonly));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_disabled_blocks_all() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        let mut events = mgr.events();
        session.set_input(&human(), false).unwrap();
        assert!(!session.info().input_enabled);
        assert!(matches!(
            next_event(&mut events).await,
            CoreEvent::InputChanged { enabled: false, .. }
        ));
        assert_eq!(session.write(&ai(), b"x").await, Err(CoreError::InputDisabled));
        assert_eq!(session.write(&human(), b"x").await, Err(CoreError::InputDisabled));
        /* 值没变时不记日志也不广播 */
        session.set_input(&human(), false).unwrap();
        session.set_input(&human(), true).unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            CoreEvent::InputChanged { enabled: true, .. }
        ));
        session.write(&ai(), b"x").await.unwrap();

        let inputs: Vec<bool> = read_log(Path::new(&session.info().log_path))
            .into_iter()
            .filter_map(|l| match l {
                LogLine::Event { event, detail, .. } if event == "input" => detail["enabled"].as_bool(),
                _ => None,
            })
            .collect();
        assert_eq!(inputs, vec![false, true]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dedupe_returns_existing() {
    run(async {
        let (mgr, _dir, opens) = manager();
        let (first, hit1) = mgr.create(&ai(), "fake", None, json!({"key": "k"})).await.unwrap();
        let (second, hit2) = mgr.create(&human(), "fake", None, json!({"key": "k"})).await.unwrap();
        assert!(!hit1);
        assert!(hit2);
        assert_eq!(first.id, second.id);
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(mgr.list().len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_records_sources() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        session.write(&ai(), b"from_ai").await.unwrap();
        session.write(&human(), b"from_human").await.unwrap();
        wait_history(&session, b"from_human").await;

        let lines = read_log(Path::new(&session.info().log_path));
        assert!(matches!(&lines[0], LogLine::Meta(meta) if meta.creator == "ai:a" && meta.kind == "fake"));
        let ins: Vec<(String, Vec<u8>)> = lines
            .iter()
            .filter_map(|l| match l {
                LogLine::Data {
                    dir: Direction::In,
                    source,
                    data,
                    ..
                } => Some((source.clone(), data.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ins,
            vec![
                ("ai:a".to_string(), b"from_ai".to_vec()),
                ("human:h".to_string(), b"from_human".to_vec())
            ]
        );
        let outs: Vec<&LogLine> = lines
            .iter()
            .filter(|l| matches!(l, LogLine::Data { dir: Direction::Out, source, .. } if source == "device"))
            .collect();
        assert_eq!(outs.len(), 2);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_subscribers_both_receive() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        let (tx_a, mut rx_a) = unbounded_channel();
        let (tx_b, mut rx_b) = unbounded_channel();
        session.subscribe(1, tx_a, OutQueue::new());
        session.subscribe(2, tx_b, OutQueue::new());
        assert_eq!(session.info().clients, 2);
        session.write(&ai(), b"echo_both").await.unwrap();
        recv_until(&mut rx_a, b"echo_both").await;
        recv_until(&mut rx_b, b"echo_both").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_subscriber_does_not_block_other() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        let (tx_a, mut rx_a) = unbounded_channel();
        let (tx_b, mut rx_b) = unbounded_channel();
        let queue_a = OutQueue::new();
        queue_a.add(PAUSE_BYTES + 1, now_ms());
        session.subscribe(1, tx_a, Arc::clone(&queue_a));
        session.subscribe(2, tx_b, OutQueue::new());

        session.write(&ai(), b"first").await.unwrap();
        recv_until(&mut rx_b, b"first").await;
        assert!(matches!(rx_a.recv().await, Some(OutFrame::Paused)));
        session.write(&ai(), b"second").await.unwrap();
        recv_until(&mut rx_b, b"second").await;
        /* 暂停后不再给 A 推送，也不再累加 A 的积压 */
        assert!(rx_a.try_recv().is_err());
        assert_eq!(queue_a.pending(), PAUSE_BYTES + 1);

        let snapshot = session.resume(1);
        assert!(contains(&snapshot, b"firstsecond"));
        queue_a.done(PAUSE_BYTES + 1);
        session.write(&ai(), b"third").await.unwrap();
        recv_until(&mut rx_a, b"third").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_subscriber_is_removed() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        let (tx, rx) = unbounded_channel();
        session.subscribe(1, tx, OutQueue::new());
        drop(rx);
        session.write(&ai(), b"x").await.unwrap();
        while session.info().clients != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        session.write(&ai(), b"y").await.unwrap();
        wait_history(&session, b"xy").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn high_rate_no_subscribers_bounded() {
    run(async {
        const TOTAL: u64 = 20 * 1024 * 1024;
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({"burst": TOTAL})).await;
        while session.read_since(0, 0).next < TOTAL {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(session.read_since(0, usize::MAX).data.len() <= HISTORY_CAP);
        let out: usize = read_log(Path::new(&session.info().log_path))
            .iter()
            .map(|l| match l {
                LogLine::Data {
                    dir: Direction::Out,
                    data,
                    ..
                } => data.len(),
                _ => 0,
            })
            .sum();
        assert_eq!(out as u64, TOTAL);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_regex_and_timeout() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        session.write(&ai(), b"hello").await.unwrap();
        let hit = session
            .wait(
                0,
                WaitCond::Regex {
                    pattern: "hel+o".into(),
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(hit.matched);
        assert_eq!(hit.reason, "regex");
        assert_eq!(hit.next, 5);

        let started = Instant::now();
        let miss = session
            .wait(0, WaitCond::Regex { pattern: "zzz".into() }, Duration::from_millis(200))
            .await
            .unwrap();
        assert!(!miss.matched);
        assert_eq!(miss.reason, "timeout");
        assert!(started.elapsed() >= Duration::from_millis(200));

        let bad = session
            .wait(0, WaitCond::Regex { pattern: "(".into() }, Duration::from_millis(10))
            .await;
        assert!(matches!(bad, Err(CoreError::InvalidParams(_))));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_command_done_fallback() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        let started = Instant::now();
        let out = session
            .wait(0, WaitCond::CommandDone, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(out.matched);
        assert_eq!(out.reason, "fallback_quiet");
        assert!(started.elapsed() >= Duration::from_millis(1500));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_quiet() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        session.write(&ai(), b"abc").await.unwrap();
        wait_history(&session, b"abc").await;
        let started = Instant::now();
        let out = session
            .wait(0, WaitCond::Quiet { ms: 200 }, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(out.matched);
        assert_eq!(out.reason, "quiet");
        assert_eq!(out.next, 3);
        assert!(started.elapsed() >= Duration::from_millis(200));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_command_done_with_osc133() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        let mut events = mgr.events();
        session.write(&ai(), b"\x1b]133;A\x07$ ").await.unwrap();
        wait_history(&session, b"$ ").await;
        let since = session.read_since(0, 0).next;

        let waiter = {
            let session = Arc::clone(&session);
            tokio::spawn(async move { session.wait(since, WaitCond::CommandDone, Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        session.write(&ai(), b"out\x1b]133;D;0\x07").await.unwrap();
        let out = waiter.await.unwrap().unwrap();
        assert!(out.matched);
        assert_eq!(out.reason, "command_done");

        assert!(matches!(
            next_event(&mut events).await,
            CoreEvent::Command {
                mark: osc133::ShellMark::PromptStart,
                ..
            }
        ));
        assert!(matches!(
            next_event(&mut events).await,
            CoreEvent::Command {
                mark: osc133::ShellMark::CommandFinished(Some(0)),
                ..
            }
        ));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_exited() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({"exit_after_ms": 300})).await;
        let out = session
            .wait(0, WaitCond::Regex { pattern: "zzz".into() }, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!out.matched);
        assert_eq!(out.reason, "exited");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_kind_creates_no_log() {
    run(async {
        let (mgr, dir, opens) = manager();
        let err = mgr.create(&ai(), "nope", None, json!({})).await.unwrap_err();
        assert!(matches!(err, CoreError::InvalidParams(ref m) if m.contains("unknown kind")));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert_eq!(opens.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_failure_consumes_id_without_log() {
    run(async {
        let (mgr, dir, _) = manager();
        let err = mgr
            .create(&ai(), "fake", None, json!({"fail": true}))
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Io(_)));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let (info, _) = mgr.create(&ai(), "fake", None, json!({})).await.unwrap();
        assert_eq!(info.id, 2);
        assert_eq!(info.name, "fake2");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_removes_immediately_even_without_exit() {
    run(async {
        let (mgr, _dir, _) = manager();
        let mut watch = mgr.session_count_watch();
        let session = create(&mgr, json!({"no_exit": true})).await;
        assert_eq!(*watch.borrow_and_update(), 1);
        let mut events = mgr.events();
        let (tx, mut rx) = unbounded_channel();
        session.subscribe(1, tx, OutQueue::new());

        let ro = client("r", Role::Human, true);
        assert_eq!(mgr.close(&ro, "1").await, Err(CoreError::Readonly));
        assert_eq!(mgr.close(&ai(), "nosuch").await, Err(CoreError::NotFound));

        let started = Instant::now();
        mgr.close(&human(), "fake1").await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(mgr.find("1").is_none());
        assert!(mgr.list().is_empty());
        assert_eq!(*watch.borrow_and_update(), 0);
        match next_event(&mut events).await {
            CoreEvent::SessionClosed { id, reason } => {
                assert_eq!(id, 1);
                assert_eq!(reason, "closed by human:h");
            }
            other => panic!("unexpected {other:?}"),
        }
        /* 订阅者的发送端已被丢弃 */
        assert!(rx.recv().await.is_none());
        assert_eq!(mgr.close(&ai(), "1").await, Err(CoreError::NotFound));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_then_exited_is_not_broadcast_again() {
    run(async {
        let (mgr, _dir, _) = manager();
        let session = create(&mgr, json!({})).await;
        let mut events = mgr.events();
        mgr.close(&ai(), "1").await.unwrap();
        assert!(matches!(next_event(&mut events).await, CoreEvent::SessionClosed { .. }));
        /* close 之后后端会发 Exited，会话线程只记日志，不再广播 */
        while session.info().state != SessionState::Exited {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(events.try_recv().is_err());
        let exited = read_log(Path::new(&session.info().log_path))
            .iter()
            .filter(|l| matches!(l, LogLine::Event { event, .. } if event == "exited"))
            .count();
        assert_eq!(exited, 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn natural_exit_removes_and_broadcasts() {
    run(async {
        let (mgr, _dir, _) = manager();
        let mut events = mgr.events();
        let mut watch = mgr.session_count_watch();
        let session = create(&mgr, json!({"exit_after_ms": 100})).await;
        assert!(matches!(next_event(&mut events).await, CoreEvent::SessionCreated(_)));
        assert!(matches!(
            next_event(&mut events).await,
            CoreEvent::Exited { id: 1, code: Some(3) }
        ));
        match next_event(&mut events).await {
            CoreEvent::SessionClosed { id, reason } => {
                assert_eq!(id, 1);
                assert_eq!(reason, "exited");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(mgr.find("1").is_none());
        watch.wait_for(|n| *n == 0).await.unwrap();
        assert_eq!(session.info().state, SessionState::Exited);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_snapshot_no_gap() {
    run(async {
        for screen in [true, false] {
            let (mgr, _dir, _) = manager();
            let session = create(&mgr, json!({"screen": screen})).await;
            session.write(&ai(), b"alpha1").await.unwrap();
            wait_history(&session, b"alpha1").await;
            let (tx, mut rx) = unbounded_channel();
            let snapshot = session.subscribe(1, tx, OutQueue::new());
            session.write(&ai(), b"bravo2").await.unwrap();
            let stream = recv_until(&mut rx, b"bravo2").await;
            assert!(contains(&snapshot, b"alpha1"), "screen={screen}");
            assert!(!contains(&snapshot, b"bravo2"), "screen={screen}");
            assert!(!contains(&stream, b"alpha1"), "screen={screen}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resize_updates_screen_and_rejects_unsupported() {
    run(async {
        let (mgr, _dir, _) = manager();
        let term = create(&mgr, json!({"screen": true})).await;
        assert_eq!(term.info().size, Some((80, 24)));
        let mut events = mgr.events();
        term.resize(&human(), 100, 30).await.unwrap();
        assert_eq!(term.info().size, Some((100, 30)));
        assert!(matches!(
            next_event(&mut events).await,
            CoreEvent::Resized {
                cols: 100,
                rows: 30,
                ..
            }
        ));
        /* 光标移到第 30 行：屏幕只有 24 行时会被夹到最后一行 */
        term.write(&ai(), b"\x1b[30;1Hend").await.unwrap();
        wait_history(&term, b"end").await;
        let (text, cols, rows, cursor) = term.screen_text().unwrap();
        assert_eq!((cols, rows), (100, 30));
        assert_eq!(text.lines().count(), 30);
        assert_eq!(text.lines().last(), Some("end"));
        assert_eq!(cursor, (29, 3));

        let plain = create(&mgr, json!({})).await;
        assert!(plain.screen_text().is_none());
        assert_eq!(plain.resize(&human(), 100, 30).await, Err(CoreError::Unsupported));
        assert_eq!(plain.info().size, None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_names_rejected() {
    run(async {
        let (mgr, _dir, _) = manager();
        for name in ["123".to_string(), String::new(), "n".repeat(65)] {
            let err = mgr.create(&ai(), "fake", Some(name.clone()), json!({})).await;
            assert!(matches!(err, Err(CoreError::InvalidParams(_))), "{name:?}");
        }
        let (info, _) = mgr
            .create(&ai(), "fake", Some("n".repeat(64)), json!({}))
            .await
            .unwrap();
        assert_eq!(info.name.len(), 64);
        mgr.create(&ai(), "fake", Some("dup".into()), json!({})).await.unwrap();
        let err = mgr.create(&ai(), "fake", Some("dup".into()), json!({})).await;
        assert!(matches!(err, Err(CoreError::InvalidParams(_))));
        assert_eq!(mgr.find("dup").unwrap().info().name, "dup");
        let ids: Vec<u32> = mgr.list().iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_create_same_key_opens_once() {
    run(async {
        let (mgr, _dir, opens) = manager();
        let params = json!({"key": "same", "open_ms": 300});
        let spawn = |mgr: Arc<Manager>, params: Value| {
            tokio::spawn(async move { mgr.create(&ai(), "fake", None, params).await })
        };
        let a = spawn(Arc::clone(&mgr), params.clone());
        let b = spawn(Arc::clone(&mgr), params);
        let results = [a.await.unwrap(), b.await.unwrap()];
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        let fresh: Vec<&SessionInfo> = results
            .iter()
            .filter_map(|r| match r {
                Ok((info, false)) => Some(info),
                _ => None,
            })
            .collect();
        assert_eq!(fresh.len(), 1);
        let other = results.iter().find(|r| !matches!(r, Ok((_, false)))).unwrap();
        match other {
            Ok((info, true)) => assert_eq!(info.id, fresh[0].id),
            Err(CoreError::Busy(_)) => {}
            unexpected => panic!("unexpected {unexpected:?}"),
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_closes_everything() {
    run(async {
        let (mgr, _dir, _) = manager();
        create(&mgr, json!({})).await;
        create(&mgr, json!({"no_exit": true})).await;
        let mut events = mgr.events();
        mgr.shutdown();
        assert!(mgr.list().is_empty());
        assert_eq!(*mgr.session_count_watch().borrow(), 0);
        for _ in 0..2 {
            assert!(matches!(
                next_event(&mut events).await,
                CoreEvent::SessionClosed { ref reason, .. } if reason == "shutdown"
            ));
        }
    })
    .await;
}

#[test]
fn public_types_serialize_for_protocol() {
    let info = SessionInfo {
        id: 1,
        name: "t1".into(),
        kind: "terminal".into(),
        creator: "ai:a".into(),
        created_ms: 5,
        clients: 0,
        state: SessionState::Running,
        input_enabled: true,
        size: Some((80, 24)),
        log_path: "p".into(),
        summary: "cmd.exe".into(),
    };
    let v = serde_json::to_value(CoreEvent::SessionCreated(info)).unwrap();
    assert_eq!(v["event"], "session_created");
    assert_eq!(v["id"], 1);
    assert_eq!(v["state"], "running");
    assert_eq!(v["size"], json!([80, 24]));

    let v = serde_json::to_value(CoreEvent::SessionClosed {
        id: 2,
        reason: "exited".into(),
    })
    .unwrap();
    assert_eq!(v, json!({"event": "session_closed", "id": 2, "reason": "exited"}));

    let cond: WaitCond = serde_json::from_value(json!({"type": "quiet", "ms": 500})).unwrap();
    assert!(matches!(cond, WaitCond::Quiet { ms: 500 }));
    let cond: WaitCond = serde_json::from_value(json!({"type": "command_done"})).unwrap();
    assert!(matches!(cond, WaitCond::CommandDone));
    assert_eq!(
        serde_json::to_value(WaitCond::Regex { pattern: "x".into() }).unwrap(),
        json!({"type": "regex", "pattern": "x"})
    );
}
