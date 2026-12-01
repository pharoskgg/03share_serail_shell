/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   各子命令的实现：需要 core 的命令通过 CoreClient 通信，logs 与 ports 纯本地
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

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{anyhow, Context};
use chrono::{Local, TimeZone};
use serde_json::{json, Map, Value};

use super::{FlowArg, NewKind, ParityArg};
use crate::backend::serial::list_ports;
use crate::client::{default_client_name, hello_for, CoreClient};
use crate::log::export::{export as export_log_file, ExportFormat};
use crate::paths;
use crate::permission::Role;
use crate::protocol::RequestBody;
use crate::server::{run_server, ServerOptions};

/* ls 表头，顺序即列顺序 */
const LS_HEADER: [&str; 8] = ["ID", "NAME", "KIND", "TARGET", "CREATOR", "CREATED", "CLIENTS", "STATE"];

/**
 * @brief  前台运行 core，直到空闲退出或收到 Ctrl-C
 * @return 已有实例在运行时也是错误，手动执行时能直接看到原因
 */
pub async fn server() -> anyhow::Result<()> {
    run_server(ServerOptions {
        home: paths::home(),
        port: 0,
        allowed_origins: Vec::new(),
        idle_exit: true,
    })
    .await
}

/* 连接 core，没有运行就自动拉起；命令行用户都以 human 身份、可写 */
async fn connect() -> anyhow::Result<CoreClient> {
    let hello = hello_for(Role::Human, default_client_name(), false);
    CoreClient::connect(&paths::home(), hello, true).await
}

/**
 * @brief  构造终端会话的 params，没有指定的键不出现，由 core 使用默认值
 * @param[in] program  程序
 * @param[in] cwd      工作目录
 * @param[in] cols     列数
 * @param[in] rows     行数
 * @param[in] args     程序参数，为空时不出现
 * @return params 对象
 */
pub fn terminal_params(
    program: Option<&str>,
    cwd: Option<&str>,
    cols: Option<u16>,
    rows: Option<u16>,
    args: &[String],
) -> Value {
    let mut params = Map::new();
    if let Some(program) = program {
        params.insert("program".into(), json!(program));
    }
    if !args.is_empty() {
        params.insert("args".into(), json!(args));
    }
    if let Some(cwd) = cwd {
        params.insert("cwd".into(), json!(cwd));
    }
    if let Some(cols) = cols {
        params.insert("cols".into(), json!(cols));
    }
    if let Some(rows) = rows {
        params.insert("rows".into(), json!(rows));
    }
    Value::Object(params)
}

/* 串口参数的命令行取值，打包起来避免函数参数过多 */
pub struct SerialArgs<'a> {
    pub port: &'a str,
    pub baud: Option<u32>,
    pub data_bits: Option<u8>,
    pub parity: Option<ParityArg>,
    pub stop_bits: Option<u8>,
    pub flow: Option<FlowArg>,
    pub no_reconnect: bool,
}

/**
 * @brief  构造串口会话的 params，没有指定的键不出现；只有 --no-reconnect 才写 reconnect:false
 * @param[in] args  命令行取值
 * @return params 对象
 */
pub fn serial_params(args: &SerialArgs) -> Value {
    let mut params = Map::new();
    params.insert("port".into(), json!(args.port));
    if let Some(baud) = args.baud {
        params.insert("baud".into(), json!(baud));
    }
    if let Some(bits) = args.data_bits {
        params.insert("data_bits".into(), json!(bits));
    }
    if let Some(parity) = args.parity {
        params.insert("parity".into(), json!(parity.as_str()));
    }
    if let Some(bits) = args.stop_bits {
        params.insert("stop_bits".into(), json!(bits));
    }
    if let Some(flow) = args.flow {
        params.insert("flow".into(), json!(flow.as_str()));
    }
    if args.no_reconnect {
        params.insert("reconnect".into(), json!(false));
    }
    Value::Object(params)
}

/**
 * @brief  new 子命令：创建会话并输出 `<id> <name>`，命中已有会话时附加 ` (existing)`
 * @param[in] kind  会话类型及参数
 * @return 创建失败为错误
 */
pub async fn new_session(kind: NewKind) -> anyhow::Result<()> {
    let (kind_name, name, params) = match kind {
        NewKind::Terminal {
            name,
            program,
            cwd,
            cols,
            rows,
            args,
        } => (
            "terminal",
            name,
            terminal_params(program.as_deref(), cwd.as_deref(), cols, rows, &args),
        ),
        NewKind::Serial {
            port,
            baud,
            data_bits,
            parity,
            stop_bits,
            flow,
            no_reconnect,
            name,
        } => (
            "serial",
            name,
            serial_params(&SerialArgs {
                port: &port,
                baud,
                data_bits,
                parity,
                stop_bits,
                flow,
                no_reconnect,
            }),
        ),
    };
    let client = connect().await?;
    let result = client
        .request(RequestBody::CreateSession {
            kind: kind_name.to_string(),
            name,
            params,
        })
        .await?;
    client.close().await;
    println!("{}", format_created(&result));
    Ok(())
}

/**
 * @brief  格式化 create_session 的结果
 * @param[in] result  应答的 result
 * @return `<id> <name>`，已存在时为 `<id> <name> (existing)`
 */
pub fn format_created(result: &Value) -> String {
    let session = &result["session"];
    let mut line = format!("{} {}", session["id"], session["name"].as_str().unwrap_or(""));
    if result["existing"].as_bool().unwrap_or(false) {
        line.push_str(" (existing)");
    }
    line
}

/**
 * @brief  ls 子命令
 * @param[in] json  true 时输出 sessions 数组的格式化 JSON
 * @return 请求失败为错误
 */
pub async fn ls(json: bool) -> anyhow::Result<()> {
    let client = connect().await?;
    let result = client.request(RequestBody::ListSessions).await?;
    client.close().await;
    let sessions = result["sessions"].as_array().cloned().unwrap_or_default();
    if json {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
    } else {
        print!("{}", format_sessions(&sessions));
    }
    Ok(())
}

/**
 * @brief  把会话列表排成对齐的表格
 * @param[in] sessions  SessionInfo 数组
 * @return 带表头的文本，每行以换行结尾；没有会话时只有表头
 */
pub fn format_sessions(sessions: &[Value]) -> String {
    let mut rows: Vec<Vec<String>> = vec![LS_HEADER.iter().map(|s| s.to_string()).collect()];
    for session in sessions {
        let mut state = session["state"].as_str().unwrap_or("").to_string();
        if session["input_enabled"].as_bool() == Some(false) {
            state.push_str(" input-off");
        }
        rows.push(vec![
            session["id"].to_string(),
            session["name"].as_str().unwrap_or("").to_string(),
            session["kind"].as_str().unwrap_or("").to_string(),
            session["summary"].as_str().unwrap_or("").to_string(),
            session["creator"].as_str().unwrap_or("").to_string(),
            format_created_time(session["created_ms"].as_i64().unwrap_or(0)),
            session["clients"].to_string(),
            state,
        ]);
    }
    let widths: Vec<usize> = (0..LS_HEADER.len())
        .map(|col| rows.iter().map(|row| row[col].chars().count()).max().unwrap_or(0))
        .collect();
    let mut text = String::new();
    for row in &rows {
        let mut line = String::new();
        for (col, cell) in row.iter().enumerate() {
            if col > 0 {
                line.push_str("  ");
            }
            line.push_str(cell);
            line.push_str(&" ".repeat(widths[col] - cell.chars().count()));
        }
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

/* 毫秒时间戳转本地时间；超出范围时输出 ? 而不是 panic */
fn format_created_time(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "?".to_string())
}

/**
 * @brief  kill 子命令
 * @param[in] session  会话 id 或名字
 * @return 会话不存在等失败为错误
 */
pub async fn kill(session: &str) -> anyhow::Result<()> {
    let client = connect().await?;
    client
        .request(RequestBody::CloseSession {
            session: session.to_string(),
        })
        .await?;
    client.close().await;
    Ok(())
}

/**
 * @brief  export 子命令
 * @param[in] target  已存在的日志文件路径，或会话 id、名字
 * @param[in] format  导出格式
 * @param[in] output  输出文件，None 为标准输出
 * @return 失败为错误
 * @note   先判断是不是文件：已关闭的会话 core 里没有了，只能读文件；这条路径也不需要 core 在运行
 */
pub async fn export(target: &str, format: ExportFormat, output: Option<&Path>) -> anyhow::Result<()> {
    let mut out: BufWriter<Box<dyn Write>> = BufWriter::new(match output {
        Some(path) => Box::new(File::create(path).with_context(|| format!("create {}", path.display()))?),
        None => Box::new(std::io::stdout().lock()),
    });
    if Path::new(target).is_file() {
        /* export 会产生大量小写入，必须经 BufWriter，否则标准输出每次都是一次系统调用 */
        export_log_file(Path::new(target), format, &mut out)?;
    } else {
        let client = connect().await?;
        let result = client
            .request(RequestBody::ExportLog {
                session: target.to_string(),
                format,
                include_timestamp: true,
                include_actor: true,
            })
            .await?;
        client.close().await;
        let content = result["content"]
            .as_str()
            .ok_or_else(|| anyhow!("export_log result has no content"))?;
        out.write_all(content.as_bytes())?;
    }
    out.flush()?;
    Ok(())
}

/**
 * @brief  logs 子命令：列出日志目录下的文件，最新修改的在前，每行一个完整路径
 * @return 目录读取失败为错误
 */
pub fn logs() -> anyhow::Result<()> {
    for path in list_log_files(&paths::log_dir())? {
        println!("{}", path.display());
    }
    Ok(())
}

/**
 * @brief  列出目录下的文件，按修改时间从新到旧
 * @param[in] dir  目录
 * @return 文件路径；修改时间相同按路径倒序，保证输出稳定
 */
pub fn list_log_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() {
            files.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), entry.path()));
        }
    }
    files.sort_by(|a, b| b.cmp(a));
    Ok(files.into_iter().map(|(_, path)| path).collect())
}

/**
 * @brief  ports 子命令：每行 `<name>  <description>`，没有串口时不输出
 * @return 总是 Ok
 */
pub fn ports() -> anyhow::Result<()> {
    for port in list_ports() {
        println!("{}  {}", port.name, port.description);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_params_omit_unset_keys() {
        assert_eq!(terminal_params(None, None, None, None, &[]), json!({}));
        let args = vec!["-c".to_string(), "x".to_string()];
        assert_eq!(
            terminal_params(Some("sh"), Some("/tmp"), Some(80), Some(24), &args),
            json!({"program": "sh", "args": ["-c", "x"], "cwd": "/tmp", "cols": 80, "rows": 24})
        );
    }

    #[test]
    fn serial_params_reconnect_only_when_disabled() {
        let mut args = SerialArgs {
            port: "COM3",
            baud: None,
            data_bits: None,
            parity: None,
            stop_bits: None,
            flow: None,
            no_reconnect: false,
        };
        assert_eq!(serial_params(&args), json!({"port": "COM3"}));
        args.baud = Some(9600);
        args.parity = Some(ParityArg::Even);
        args.flow = Some(FlowArg::Hardware);
        args.stop_bits = Some(2);
        args.data_bits = Some(7);
        args.no_reconnect = true;
        assert_eq!(
            serial_params(&args),
            json!({"port": "COM3", "baud": 9600, "parity": "even", "flow": "hardware", "stop_bits": 2,
                   "data_bits": 7, "reconnect": false})
        );
    }

    #[test]
    fn created_line_marks_existing() {
        let result = json!({"existing": false, "session": {"id": 3, "name": "a"}});
        assert_eq!(format_created(&result), "3 a");
        let result = json!({"existing": true, "session": {"id": 3, "name": "a"}});
        assert_eq!(format_created(&result), "3 a (existing)");
    }

    #[test]
    fn ls_table_is_aligned_and_header_only_when_empty() {
        let header_only = format_sessions(&[]);
        assert_eq!(header_only.lines().count(), 1);
        assert!(header_only.starts_with("ID  NAME  KIND  TARGET  CREATOR  CREATED  CLIENTS  STATE"));

        let sessions = vec![
            json!({"id": 1, "name": "a", "kind": "terminal", "summary": "bash", "creator": "ai:x",
                   "created_ms": 1764466818000_i64, "clients": 1, "state": "running", "input_enabled": true}),
            json!({"id": 12, "name": "long-name", "kind": "serial", "summary": "COM3", "creator": "human:y",
                   "created_ms": 1764466818000_i64, "clients": 0, "state": "disconnected", "input_enabled": false}),
        ];
        let table = format_sessions(&sessions);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[2].ends_with("disconnected input-off"), "{table}");
        /* 每行的 NAME 列都从同一个字符位置开始 */
        let name_col = lines[0].find("NAME").unwrap();
        assert_eq!(lines[1].find('a').unwrap(), name_col);
        assert_eq!(lines[2].find("long-name").unwrap(), name_col);
    }

    #[test]
    fn log_files_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.jsonl");
        let new = dir.path().join("new.jsonl");
        std::fs::write(&old, "1").unwrap();
        std::fs::write(&new, "2").unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        let past = SystemTime::now() - std::time::Duration::from_secs(100);
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert_eq!(list_log_files(dir.path()).unwrap(), vec![new, old]);
    }
}
