/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   WebSocket 服务集成测试：握手、共享终端、权限、订阅顺序、发现文件与空闲退出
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

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use common::{create_terminal, start_server, stop_server, url, write_body, Client, LIMIT};
use sharecore::protocol::{FRAME_OUTPUT, FRAME_REPLAY, FRAME_SNAPSHOT};
use sharecore::server::discovery;

/* 握手被拒时取 HTTP 状态码 */
fn http_status(err: WsError) -> u16 {
    match err {
        WsError::Http(resp) => resp.status().as_u16(),
        other => panic!("expected HTTP error, got {other:?}"),
    }
}

/* 轮询直到条件成立；连接清理等是异步的，不能立即断言 */
async fn eventually<F: FnMut(&Value) -> bool>(c: &mut Client, body: Value, mut pred: F) -> Value {
    for _ in 0..50 {
        let r = c.ok(body.clone()).await;
        if pred(&r) {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("condition never held for {body}");
}

#[tokio::test]
async fn two_clients_share_terminal() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        let mut b = Client::connect(port, "b", "human").await;
        a.ok(create_terminal("t")).await;
        let sa = a.subscribe("t").await;
        let sb = b.subscribe("t").await;
        a.ok(write_body("t", b"echo from_a\r")).await;
        b.ok(write_body("t", b"echo from_b\r")).await;
        a.wait_text(sa, &["from_a", "from_b"]).await;
        b.wait_text(sb, &["from_a", "from_b"]).await;
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn readonly_client_rejected() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        a.ok(create_terminal("t")).await;
        let mut r = Client::connect_with(port, "viewer", "human", true).await;
        let resp = r.request(write_body("t", b"x")).await;
        assert_eq!(resp["type"], "error", "{resp}");
        assert_eq!(resp["code"], "readonly");
        assert_eq!(resp["message"], "client is readonly");
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn input_off_rejects() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        a.ok(create_terminal("t")).await;
        a.ok(json!({"type": "set_input", "session": "t", "enabled": false}))
            .await;
        let resp = a.request(write_body("t", b"x")).await;
        assert_eq!(resp["code"], "input_disabled", "{resp}");
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn origin_rejected() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut req = url(port, "/v1").into_client_request().unwrap();
        req.headers_mut()
            .insert("Origin", HeaderValue::from_static("http://evil.example"));
        let err = connect_async(req).await.expect_err("evil origin must be rejected");
        assert_eq!(http_status(err), 403);
        /* 不带 Origin 的非浏览器客户端照常握手 */
        Client::connect(port, "cli", "human").await;
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn wrong_path_404() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let err = connect_async(url(port, "/v2"))
            .await
            .expect_err("wrong path must be rejected");
        assert_eq!(http_status(err), 404);
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn bad_hello_gets_error_then_close() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let (mut ws, _) = connect_async(url(port, "/v1")).await.unwrap();
        let hello = json!({"type": "hello", "version": 1, "name": "x", "role": "ai", "auth": {}});
        ws.send(Message::Text(hello.to_string())).await.unwrap();
        let first = ws.next().await.expect("message").expect("ok message");
        let v: Value = match first {
            Message::Text(t) => serde_json::from_str(&t).unwrap(),
            other => panic!("expected text, got {other:?}"),
        };
        assert_eq!(v["type"], "error", "{v}");
        assert!(v["id"].is_null());
        assert_eq!(v["code"], "bad_request");
        assert_eq!(v["message"], "bad request: auth not supported");
        /* 之后只能是关闭帧或连接结束 */
        match ws.next().await {
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {}
            Some(Ok(other)) => panic!("unexpected message after error: {other:?}"),
        }
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn client_drop_mid_stream() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        a.ok(create_terminal("t")).await;
        let sa = a.subscribe("t").await;
        let mut b = Client::connect(port, "b", "human").await;
        b.subscribe("t").await;
        /* 不发关闭帧，直接丢掉 TCP 连接 */
        drop(b);
        a.ok(write_body("t", b"echo still_alive\r")).await;
        a.wait_text(sa, &["still_alive"]).await;
        eventually(&mut a, json!({"type": "list_sessions"}), |r| {
            r["sessions"][0]["clients"] == 1
        })
        .await;
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn log_has_both_sources() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        let mut b = Client::connect(port, "b", "human").await;
        a.ok(create_terminal("t")).await;
        let sa = a.subscribe("t").await;
        a.ok(write_body("t", b"echo from_a\r")).await;
        b.ok(write_body("t", b"echo from_b\r")).await;
        a.wait_text(sa, &["from_a", "from_b"]).await;
        let r = a
            .ok(json!({"type": "export_log", "session": "t", "format": "text"}))
            .await;
        assert_eq!(r["format"], "text");
        let content = r["content"].as_str().unwrap();
        assert!(content.contains("ai:a >> "), "{content}");
        assert!(content.contains("human:b >> "), "{content}");
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn idle_exit_after_last_close() {
    let home = tempfile::tempdir().unwrap();
    let (port, mut server) = start_server(home.path(), true).await;
    let mut a = timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        a.ok(create_terminal("t")).await;
        a.ok(json!({"type": "close_session", "session": "t"})).await;
        a
    })
    .await
    .expect("test timed out");
    let done = timeout(Duration::from_secs(3), &mut server).await;
    let result = done.expect("run_server did not exit within 3 s").expect("join");
    assert!(result.is_ok(), "{result:?}");
    assert!(!home.path().join("run").join("core.json").exists());
    /* 退出后连接被断开 */
    let _ = timeout(Duration::from_secs(2), a.ws.next()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/* 关闭最后一个会话会立刻触发空闲退出；close_session 的 ok 应答必须先于连接关闭送达 */
#[tokio::test]
async fn close_last_session_reply_arrives_before_exit() {
    let home = tempfile::tempdir().unwrap();
    let (port, mut server) = start_server(home.path(), true).await;
    let mut a = timeout(LIMIT, Client::connect(port, "a", "ai"))
        .await
        .expect("test timed out");
    timeout(LIMIT, a.ok(create_terminal("t")))
        .await
        .expect("test timed out");

    let reply = timeout(LIMIT, a.request(json!({"type": "close_session", "session": "t"})))
        .await
        .expect("test timed out");
    assert_eq!(reply["type"], "ok", "{reply}");

    let done = timeout(Duration::from_secs(3), &mut server).await;
    let result = done.expect("run_server did not exit within 3 s").expect("join");
    assert!(result.is_ok(), "{result:?}");
    assert!(!home.path().join("run").join("core.json").exists());
    /* 应答之后是正常的关闭，而不是连接被直接掐断 */
    let end = timeout(Duration::from_secs(2), async {
        loop {
            match a.ws.next().await {
                Some(Ok(Message::Close(_))) | None => return true,
                Some(Err(_)) => return false,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await
    .expect("connection did not end");
    assert!(end, "connection was dropped without a close frame");
    tokio::time::sleep(Duration::from_millis(500)).await;
}

#[tokio::test]
async fn second_instance_fails_lock() {
    let home = tempfile::tempdir().unwrap();
    let run = home.path().join("run");
    std::fs::create_dir_all(&run).unwrap();
    let held = discovery::acquire_lock(&run).expect("first lock");
    assert!(discovery::acquire_lock(&run).is_err());

    /* 锁被占用时 run_server 报错且不写发现文件 */
    let opts = sharecore::server::ServerOptions {
        home: home.path().to_path_buf(),
        port: 0,
        allowed_origins: Vec::new(),
        idle_exit: false,
    };
    let err = timeout(LIMIT, sharecore::server::run_server(opts))
        .await
        .expect("run_server hung")
        .expect_err("second instance must fail");
    assert!(err.to_string().contains("already running"), "{err}");
    assert!(!run.join("core.json").exists());

    drop(held);
    assert!(discovery::acquire_lock(&run).is_ok());
}

#[tokio::test]
async fn subscribe_gets_snapshot_before_output() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        a.ok(create_terminal("t")).await;
        /* 先让会话产生输出，订阅时快照与实时输出才有机会交错 */
        a.ok(write_body("t", b"echo before_sub\r")).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let id = a.send(json!({"type": "subscribe", "session": "t"})).await;
        let r = a.response(id).await;
        let sub = r["result"]["sub"].as_u64().unwrap() as u32;
        assert_eq!(a.frame_count(sub), 0, "no frame may precede the subscribe response");
        a.ok(write_body("t", b"echo after_sub\r")).await;
        a.wait_text(sub, &["after_sub"]).await;
        let frames: Vec<u8> = a.frames.iter().filter(|f| f.sub == sub).map(|f| f.ty).collect();
        assert!(matches!(frames[0], FRAME_SNAPSHOT | FRAME_REPLAY), "{frames:?}");
        assert_eq!(frames[0], FRAME_SNAPSHOT, "terminal sessions start with a snapshot");
        assert!(frames[1..].iter().all(|t| *t == FRAME_OUTPUT), "{frames:?}");
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn requests_in_order() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        a.ok(create_terminal("t")).await;
        let sa = a.subscribe("t").await;
        /* 两个写请求背靠背发出，不等第一个的应答 */
        let first = a.send(write_body("t", b"echo order_one\r")).await;
        let second = a.send(write_body("t", b"echo order_two\r")).await;
        assert_eq!(a.next_response().await["id"], first);
        assert_eq!(a.next_response().await["id"], second);
        a.wait_text(sa, &["order_one", "order_two"]).await;
        let r = a.ok(json!({"type": "export_log", "session": "t"})).await;
        let content = r["content"].as_str().unwrap();
        /* 同一来源相邻的输入可能被导出成同一行，只拼接 ai:a 的输入部分再比较先后，不受设备回显干扰 */
        let input: String = content
            .lines()
            .filter_map(|l| l.split_once("ai:a >> ").map(|(_, rest)| rest.to_string()))
            .collect::<Vec<_>>()
            .join("\n");
        let one = input
            .find("echo order_one")
            .unwrap_or_else(|| panic!("first write missing: {content}"));
        let two = input
            .find("echo order_two")
            .unwrap_or_else(|| panic!("second write missing: {content}"));
        assert!(one < two, "{content}");
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn wait_does_not_block_other_requests() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        a.ok(create_terminal("t")).await;
        let wait = a
            .send(json!({"type": "wait", "session": "t", "since": 0,
                "cond": {"type": "regex", "pattern": "never_matches_xyz"}, "timeout_ms": 3000}))
            .await;
        let list = a.send(json!({"type": "list_sessions"})).await;
        let first = a.next_response().await;
        assert_eq!(first["id"], list, "{first}");
        let w = a.response(wait).await;
        assert_eq!(w["result"]["matched"], false, "{w}");
        assert_eq!(w["result"]["reason"], "timeout", "{w}");
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}

#[tokio::test]
async fn bad_request_keeps_connection() {
    let home = tempfile::tempdir().unwrap();
    let (port, server) = start_server(home.path(), false).await;
    timeout(LIMIT, async {
        let mut a = Client::connect(port, "a", "ai").await;
        let r = a.request(json!({"type": "format_disk"})).await;
        assert_eq!(r["code"], "bad_request", "{r}");
        a.ws.send(Message::Binary(vec![1, 2, 3])).await.unwrap();
        let r = a.next_response().await;
        assert_eq!(r["code"], "bad_request", "{r}");
        assert!(r["id"].is_null());
        let r = a.request(json!({"type": "screen", "session": "nope"})).await;
        assert_eq!(r["code"], "not_found", "{r}");
        a.ok(json!({"type": "list_sessions"})).await;
    })
    .await
    .expect("test timed out");
    stop_server(server).await;
}
