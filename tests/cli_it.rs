/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   CLI 集成测试：启动真实的 sharecore 可执行文件，覆盖自动拉起、过期发现文件、日志导出
 *
 * @author  Claude Code
 * @date    2026/11/30
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/30  |V1.0.0  |Claude Code         |create
 *  2026/11/30  |V1.1.0  |Claude Code         |TestHome 移入 tests/common
 * @warning
 */

mod common;

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use common::TestHome;

#[cfg(windows)]
const SHELL: &str = "cmd.exe";
#[cfg(unix)]
const SHELL: &str = "/bin/sh";

#[test]
fn autostart_and_ls() {
    let home = TestHome::new();
    let created = home.ok(&["new", "terminal", "--name", "t1", "--program", SHELL]);
    let fields: Vec<&str> = created.split_whitespace().collect();
    assert_eq!(fields.len(), 2, "{created}");
    assert!(fields[0].parse::<u32>().is_ok(), "{created}");
    assert_eq!(fields[1], "t1");
    assert!(home.core_json().exists());

    let listing = home.ok(&["ls"]);
    let mut lines = listing.lines();
    let header: Vec<&str> = lines.next().unwrap().split_whitespace().collect();
    /* CREATED 的值含日期和时间两段，所以只比较表头 */
    assert_eq!(
        header,
        ["ID", "NAME", "KIND", "TARGET", "CREATOR", "CREATED", "CLIENTS", "STATE"]
    );
    let row = lines.next().unwrap();
    assert!(
        row.contains("t1") && row.contains("terminal") && row.contains("running"),
        "{listing}"
    );

    let json: Value = serde_json::from_str(&home.ok(&["ls", "--json"])).unwrap();
    assert_eq!(json[0]["name"], "t1");

    /* 经 core 导出仍在列表中的会话 */
    assert!(home.ok(&["export", "t1"]).contains("# session"));

    home.ok(&["kill", "t1"]);
    assert!(
        home.wait_core_gone(),
        "core.json still exists after the last session closed"
    );
}

#[test]
fn stale_discovery_restarts() {
    let home = TestHome::new();
    /* 绑定后立即释放，得到一个当前没有人监听的端口 */
    let dead_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    fs::create_dir_all(home.path().join("run")).unwrap();
    fs::write(
        home.core_json(),
        format!(r#"{{"port":{dead_port},"pid":1,"version":"0.0.0"}}"#),
    )
    .unwrap();

    home.ok(&["ls"]);
    let text = fs::read_to_string(home.core_json()).unwrap();
    let discovery: Value = serde_json::from_str(&text).unwrap();
    assert_ne!(discovery["port"].as_u64().unwrap(), dead_port as u64, "{text}");

    home.ok(&["new", "terminal", "--name", "s", "--program", SHELL]);
    home.ok(&["kill", "s"]);
    assert!(home.wait_core_gone());
}

#[test]
fn export_closed_session_by_path() {
    let home = TestHome::new();
    home.ok(&["new", "terminal", "--name", "e1", "--program", SHELL]);
    home.ok(&["kill", "e1"]);
    assert!(home.wait_core_gone());

    let logs = home.ok(&["logs"]);
    let path = logs
        .lines()
        .next()
        .expect("logs lists at least one file")
        .trim()
        .to_string();
    assert!(Path::new(&path).is_file(), "{logs}");

    let text = home.ok(&["export", &path]);
    assert!(text.contains("# session"), "{text}");

    let raw = home.ok(&["export", &path, "--format", "raw"]);
    let first = raw.lines().next().unwrap();
    assert!(serde_json::from_str::<Value>(first).is_ok(), "{first}");

    let target = home.path().join("exported.txt");
    home.ok(&["export", &path, "-o", target.to_str().unwrap()]);
    assert!(fs::read_to_string(&target).unwrap().contains("# session"));

    /* 导出本地文件不应该拉起 core */
    assert!(!home.core_json().exists());
}

/* 调用方用管道捕获输出(脚本、$(...)、AI 工具)时，自动拉起的 core 不能持有管道写端，否则读端要等 core 退出才有 EOF */
#[test]
fn piped_output_returns_promptly() {
    use std::io::Read;

    let home = TestHome::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_sharecore"))
        .args(["new", "terminal", "--name", "p", "--program", SHELL])
        .env("SHARECORE_HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
    });

    let start = Instant::now();
    let limit = Duration::from_secs(10);
    let Ok(buf) = rx.recv_timeout(limit) else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("stdout pipe did not reach EOF within {limit:?}: the core holds the pipe");
    };
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > limit {
            let _ = child.kill();
            panic!("cli did not exit within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = String::from_utf8_lossy(&buf).into_owned();
    assert!(output.contains(" p"), "{output}");

    home.ok(&["kill", "p"]);
    assert!(home.wait_core_gone());
}

#[test]
fn ports_and_logs_do_not_start_core() {
    let home = TestHome::new();
    assert_eq!(home.cli(&["ports"]).code, Some(0));
    assert_eq!(home.cli(&["logs"]).code, Some(0));
    assert!(!home.core_json().exists());
}

#[test]
fn kill_unknown_session_fails() {
    let home = TestHome::new();
    home.ok(&["new", "terminal", "--name", "k1", "--program", SHELL]);

    let out = home.cli(&["kill", "nope"]);
    assert_ne!(out.code, Some(0));
    assert!(out.stderr.contains("not_found"), "{}", out.stderr);
    assert!(out.stderr.starts_with("error: "), "{}", out.stderr);

    /* 既不是会话也不是文件的 export 参数同样报 not_found */
    let out = home.cli(&["export", "nope"]);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("not_found"), "{}", out.stderr);

    home.ok(&["kill", "k1"]);
    assert!(home.wait_core_gone());
}
