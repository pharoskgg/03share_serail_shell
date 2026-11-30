/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   attach 集成测试：进程内启动 core，用 run_attach 驱动真实的终端会话
 *
 * @author  Claude Code
 * @date    2026/11/30
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/30  |V1.0.0  |Claude Code         |create
 * @warning
 */

mod common;

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use common::{create_terminal, start_server, stop_server, write_body, Client};
use sharecore::cli::attach::{run_attach, AttachEnd, InputEvent};
use sharecore::client::{hello_for, CoreClient};
use sharecore::log::{Direction, LogLine};
use sharecore::permission::Role;

/* 单个测试的总时限 */
const TEST_LIMIT: Duration = Duration::from_secs(15);

/* 构造一个输出 needle 与键入文本不同的命令：回显里是转义写法，只有真正执行后才会出现完整的 needle */
#[cfg(windows)]
fn echo_command(prefix: &str, suffix: &str) -> String {
    format!("echo {prefix}^{suffix}")
}
#[cfg(unix)]
fn echo_command(prefix: &str, suffix: &str) -> String {
    format!("echo {prefix}''{suffix}")
}

/* 多个任务共用的输出缓冲，充当“本地终端” */
#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    async fn wait_for(&self, needle: &str) {
        while !self.text().contains(needle) {
            sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> InputEvent {
    InputEvent::Key(KeyEvent::new(code, modifiers))
}

/* 把一段文本和回车作为按键送入 */
async fn type_line(tx: &mpsc::Sender<InputEvent>, text: &str) {
    for c in text.chars() {
        tx.send(key(KeyCode::Char(c), KeyModifiers::NONE)).await.unwrap();
    }
    tx.send(key(KeyCode::Enter, KeyModifiers::NONE)).await.unwrap();
}

/* Ctrl+] 然后 d */
async fn press_detach(tx: &mpsc::Sender<InputEvent>) {
    tx.send(key(KeyCode::Char(']'), KeyModifiers::CONTROL)).await.unwrap();
    tx.send(key(KeyCode::Char('d'), KeyModifiers::NONE)).await.unwrap();
}

async fn attach_client(home: &Path) -> CoreClient {
    /* 只读测试也以可写身份连接：这样“不写入”只能来自 run_attach 自己的丢弃，而不是服务端拒绝 */
    CoreClient::connect(home, hello_for(Role::Human, "attacher".to_string(), false), false)
        .await
        .expect("connect attach client")
}

async fn clients_of(other: &mut Client, name: &str) -> u64 {
    let result = other.ok(json!({"type": "list_sessions"})).await;
    let sessions = result["sessions"].as_array().expect("sessions");
    let info = sessions.iter().find(|s| s["name"] == name).expect("session listed");
    info["clients"].as_u64().expect("clients")
}

async fn wait_clients(other: &mut Client, name: &str, count: u64) {
    while clients_of(other, name).await != count {
        sleep(Duration::from_millis(50)).await;
    }
}

async fn export_text(other: &mut Client, name: &str) -> String {
    let result = other.ok(json!({"type": "export_log", "session": name})).await;
    result["content"].as_str().expect("content").to_string()
}

#[tokio::test]
async fn attach_echo_and_detach() {
    timeout(TEST_LIMIT, async {
        let home = tempfile::tempdir().unwrap();
        let (port, server) = start_server(home.path(), false).await;
        let mut other = Client::connect(port, "aiclient", "ai").await;
        other.ok(create_terminal("m1")).await;
        let before = clients_of(&mut other, "m1").await;

        let mut client = attach_client(home.path()).await;
        let (tx, rx) = mpsc::channel(64);
        let buf = SharedBuf::default();
        let mut out = buf.clone();
        let run = run_attach(&mut client, "m1", false, rx, &mut out, Some((100, 30)));
        let driver = async {
            type_line(&tx, &echo_command("attach_o", "k")).await;
            buf.wait_for("attach_ok").await;
            press_detach(&tx).await;
        };
        let (end, ()) = tokio::join!(run, driver);
        assert_eq!(end.unwrap(), AttachEnd::Detached);

        assert_eq!(clients_of(&mut other, "m1").await, before, "unsubscribed on detach");
        /* 对照组：可写的 attach 键入的内容会以 human 身份进日志 */
        loop {
            if export_text(&mut other, "m1").await.contains("human:attacher") {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        other.ok(json!({"type": "close_session", "session": "m1"})).await;
        client.close().await;
        stop_server(server).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn attach_sees_other_clients_input() {
    timeout(TEST_LIMIT, async {
        let home = tempfile::tempdir().unwrap();
        let (port, server) = start_server(home.path(), false).await;
        let mut other = Client::connect(port, "aiclient", "ai").await;
        other.ok(create_terminal("m1")).await;
        let before = clients_of(&mut other, "m1").await;

        let mut client = attach_client(home.path()).await;
        let (tx, rx) = mpsc::channel(64);
        let buf = SharedBuf::default();
        let mut out = buf.clone();
        let run = run_attach(&mut client, "m1", false, rx, &mut out, None);
        let driver = async {
            /* 等 attach 订阅上，确认看到的是实时输出而不是只靠快照 */
            wait_clients(&mut other, "m1", before + 1).await;
            let line = format!("{}\r", echo_command("from_oth", "er"));
            other.ok(write_body("m1", line.as_bytes())).await;
            buf.wait_for("from_other").await;
            press_detach(&tx).await;
        };
        let (end, ()) = tokio::join!(run, driver);
        assert_eq!(end.unwrap(), AttachEnd::Detached);

        other.ok(json!({"type": "close_session", "session": "m1"})).await;
        client.close().await;
        stop_server(server).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn attach_readonly_does_not_write() {
    timeout(TEST_LIMIT, async {
        let home = tempfile::tempdir().unwrap();
        let (port, server) = start_server(home.path(), false).await;
        let mut other = Client::connect(port, "aiclient", "ai").await;
        other.ok(create_terminal("m1")).await;
        let before = clients_of(&mut other, "m1").await;

        let mut client = attach_client(home.path()).await;
        let (tx, rx) = mpsc::channel(64);
        let buf = SharedBuf::default();
        let mut out = buf.clone();
        let run = run_attach(&mut client, "m1", true, rx, &mut out, Some((100, 30)));
        let driver = async {
            wait_clients(&mut other, "m1", before + 1).await;
            type_line(&tx, "echo ro_typed").await;
            tx.send(InputEvent::Paste("echo ro_pasted\r".to_string()))
                .await
                .unwrap();
            tx.send(InputEvent::Resize(80, 24)).await.unwrap();
            /* 之后 AI 的输入作为同步点：它进了日志，说明前面的按键早已被处理完 */
            other.ok(write_body("m1", b"echo ai_marker\r")).await;
            buf.wait_for("ai_marker").await;
            press_detach(&tx).await;
        };
        let (end, ()) = tokio::join!(run, driver);
        assert_eq!(end.unwrap(), AttachEnd::Detached);

        let log = export_text(&mut other, "m1").await;
        assert!(log.contains("ai:aiclient"), "{log}");
        assert!(!log.contains("human:"), "{log}");
        assert!(!buf.text().contains("input disabled"), "readonly must stay silent");

        other.ok(json!({"type": "close_session", "session": "m1"})).await;
        client.close().await;
        stop_server(server).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn attach_ends_when_session_closed() {
    timeout(TEST_LIMIT, async {
        let home = tempfile::tempdir().unwrap();
        let (port, server) = start_server(home.path(), false).await;
        let mut other = Client::connect(port, "aiclient", "ai").await;
        other.ok(create_terminal("m1")).await;
        let before = clients_of(&mut other, "m1").await;

        let mut client = attach_client(home.path()).await;
        /* tx 活到测试末尾，避免输入通道关闭抢在会话结束之前返回 */
        let (tx, rx) = mpsc::channel(64);
        let buf = SharedBuf::default();
        let mut out = buf.clone();
        let run = run_attach(&mut client, "m1", false, rx, &mut out, None);
        let driver = async {
            wait_clients(&mut other, "m1", before + 1).await;
            other.ok(json!({"type": "close_session", "session": "m1"})).await;
        };
        let (end, ()) = tokio::join!(run, driver);
        match end.unwrap() {
            AttachEnd::SessionEnded(reason) => assert!(reason.contains("closed"), "{reason}"),
            unexpected => panic!("unexpected end {unexpected:?}"),
        }
        drop(tx);
        client.close().await;
        stop_server(server).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn attach_ignores_other_session_close() {
    timeout(TEST_LIMIT, async {
        let home = tempfile::tempdir().unwrap();
        let (port, server) = start_server(home.path(), false).await;
        let mut other = Client::connect(port, "aiclient", "ai").await;
        other.ok(create_terminal("m1")).await;
        other.ok(create_terminal("m2")).await;
        let before = clients_of(&mut other, "m1").await;

        let mut client = attach_client(home.path()).await;
        let (tx, rx) = mpsc::channel(64);
        let buf = SharedBuf::default();
        let mut out = buf.clone();
        let run = run_attach(&mut client, "m1", false, rx, &mut out, None);
        let driver = async {
            wait_clients(&mut other, "m1", before + 1).await;
            /* 关掉另一个会话；attach 收到的 session_closed 事件 id 不是自己的，必须忽略 */
            other.ok(json!({"type": "close_session", "session": "m2"})).await;
            /* 之后 m1 的输出仍然到达，说明 attach 没有因此结束 */
            let line = format!("{}\r", echo_command("still_al", "ive"));
            other.ok(write_body("m1", line.as_bytes())).await;
            buf.wait_for("still_alive").await;
            press_detach(&tx).await;
        };
        let (end, ()) = tokio::join!(run, driver);
        assert_eq!(end.unwrap(), AttachEnd::Detached);

        other.ok(json!({"type": "close_session", "session": "m1"})).await;
        client.close().await;
        stop_server(server).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn attach_batches_queued_keys_into_one_write() {
    timeout(TEST_LIMIT, async {
        let home = tempfile::tempdir().unwrap();
        let (port, server) = start_server(home.path(), false).await;
        let mut other = Client::connect(port, "aiclient", "ai").await;
        other.ok(create_terminal("m1")).await;

        let mut client = attach_client(home.path()).await;
        let (tx, rx) = mpsc::channel(512);
        /* 200 个按键在 run_attach 开始处理之前就全部排进队列 */
        let text: String = "0123456789".repeat(20);
        for c in text.chars() {
            tx.try_send(key(KeyCode::Char(c), KeyModifiers::NONE)).unwrap();
        }
        let buf = SharedBuf::default();
        let mut out = buf.clone();
        let run = run_attach(&mut client, "m1", false, rx, &mut out, None);
        let driver = async {
            /* 日志里出现 human 输入后再脱离，这时整批已经写完 */
            loop {
                if export_text(&mut other, "m1").await.contains(&text) {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
            press_detach(&tx).await;
        };
        let (end, ()) = tokio::join!(run, driver);
        assert_eq!(end.unwrap(), AttachEnd::Detached);

        /* 文本导出会合并同一来源的输入，必须用原始记录验证实际写入次数。 */
        let raw = other
            .ok(json!({"type": "export_log", "session": "m1", "format": "raw"}))
            .await;
        let writes: Vec<Vec<u8>> = raw["content"]
            .as_str()
            .unwrap()
            .lines()
            .filter_map(|line| match serde_json::from_str::<LogLine>(line).unwrap() {
                LogLine::Data {
                    dir: Direction::In,
                    source,
                    data,
                    ..
                } if source == "human:attacher" => Some(data),
                _ => None,
            })
            .collect();
        assert_eq!(writes, [text.into_bytes()]);

        other.ok(json!({"type": "close_session", "session": "m1"})).await;
        client.close().await;
        stop_server(server).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn attach_unknown_session_not_found() {
    timeout(TEST_LIMIT, async {
        let home = tempfile::tempdir().unwrap();
        let (_port, server) = start_server(home.path(), false).await;
        let mut client = attach_client(home.path()).await;
        let (_tx, rx) = mpsc::channel(8);
        let mut out = SharedBuf::default();
        let err = run_attach(&mut client, "nope", false, rx, &mut out, None)
            .await
            .expect_err("unknown session");
        assert!(format!("{err:#}").contains("not_found"), "{err:#}");
        client.close().await;
        stop_server(server).await;
    })
    .await
    .expect("test timed out");
}
