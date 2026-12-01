/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话日志导出：Text 文本视图与 Raw 原样输出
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

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};

use super::{Direction, LogLine};
use crate::text::TextView;

/* 导出格式：Text 给人和 AI 阅读，Raw 保留日志文件原样用于备份或二次处理；协议里默认 text */
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    #[default]
    Text,
    Raw,
}

/* Text 导出可选字段；默认保持旧版输出，兼容 MCP、CLI 等现有客户端 */
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportOptions {
    pub include_timestamp: bool,
    pub include_actor: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            include_timestamp: true,
            include_actor: true,
        }
    }
}

/**
 * @brief  导出会话日志
 * @param[in]  log_path  JSON Lines 日志文件路径
 * @param[in]  format    导出格式
 * @param[out] out       输出目标
 * @return 读取或写出失败时返回错误；Text 格式下解析失败的行不算错误，会输出 corrupt_line 提示
 */
pub fn export(log_path: &Path, format: ExportFormat, out: &mut dyn Write) -> anyhow::Result<()> {
    export_with_options(log_path, format, ExportOptions::default(), out)
}

/**
 * @brief  按指定字段选项导出会话日志
 * @param[in] log_path  JSON Lines 日志文件路径
 * @param[in] format    导出格式
 * @param[in] options   Text 字段选项；Raw 格式忽略
 * @param[out] out      输出目标
 * @return 读取或写出失败时返回错误
 */
pub fn export_with_options(
    log_path: &Path,
    format: ExportFormat,
    options: ExportOptions,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    match format {
        ExportFormat::Raw => export_raw(log_path, out),
        ExportFormat::Text => export_text(log_path, options, out),
    }
}

/* Raw 直接复制文件字节，连崩溃留下的残缺尾行也原样保留 */
fn export_raw(log_path: &Path, out: &mut dyn Write) -> anyhow::Result<()> {
    let mut file = File::open(log_path)?;
    std::io::copy(&mut file, out)?;
    Ok(())
}

/* 按行读取而不是整体读入，日志可能很大；用 read_until 是为了崩溃留下的非 UTF-8 残行也不会让读取失败 */
fn export_text(log_path: &Path, options: ExportOptions, out: &mut dyn Write) -> anyhow::Result<()> {
    let mut reader = BufReader::new(File::open(log_path)?);
    let mut exporter = TextExporter {
        out,
        options,
        sources: BTreeMap::new(),
        open_line: None,
    };
    let mut buf = Vec::new();
    let mut line_no = 0usize;
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        line_no += 1;
        let content = buf.strip_suffix(b"\n").unwrap_or(&buf);
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        if content.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match serde_json::from_slice::<LogLine>(content) {
            Ok(line) => exporter.handle(line)?,
            Err(_) => exporter.corrupt(line_no)?,
        }
    }
    exporter.finish()
}

/* 来源加方向，每一对各自拥有独立的 TextView，避免不同来源的半个 UTF-8 字符或转义序列互相拼接 */
type SourceKey = (String, Direction);

struct SourceState {
    view: TextView,
    /* 该来源最近一条记录的时间，流结束时补出残留字节需要一个时间戳 */
    last_ts_ms: i64,
}

struct TextExporter<'a> {
    out: &'a mut dyn Write,
    options: ExportOptions,
    sources: BTreeMap<SourceKey, SourceState>,
    /* 当前还没写换行的那一行属于哪个来源；None 表示上一行已结束 */
    open_line: Option<SourceKey>,
}

impl TextExporter<'_> {
    fn handle(&mut self, line: LogLine) -> anyhow::Result<()> {
        match line {
            LogLine::Meta(meta) => {
                self.close_open_line()?;
                if self.options.include_actor {
                    writeln!(
                        self.out,
                        "# session {} {} {} created by {}",
                        meta.id, meta.name, meta.kind, meta.creator
                    )?;
                } else {
                    writeln!(self.out, "# session {} {} {}", meta.id, meta.name, meta.kind)?;
                }
            }
            LogLine::Data {
                ts_ms,
                dir,
                source,
                data,
            } => {
                let key = (source, dir);
                let state = self.sources.entry(key.clone()).or_insert_with(|| SourceState {
                    view: TextView::new(),
                    last_ts_ms: ts_ms,
                });
                state.last_ts_ms = ts_ms;
                /* core 不转换换行，\r 在导出的文本视图里只会让行首被覆盖，所以这里去掉 */
                let text = state.view.push(&data).replace('\r', "");
                self.write_text(&key, ts_ms, &text)?;
            }
            LogLine::Event { ts_ms, event, detail } => {
                self.close_open_line()?;
                let mut detail = detail;
                if !self.options.include_actor {
                    if let Some(fields) = detail.as_object_mut() {
                        fields.remove("source");
                    }
                }
                if self.options.include_timestamp {
                    writeln!(self.out, "[{}] * {} {}", format_ts(ts_ms), event, detail)?;
                } else {
                    writeln!(self.out, "* {} {}", event, detail)?;
                }
            }
        }
        Ok(())
    }

    /* 日志行解析失败时给出行号，崩溃留下的半行和人为改坏的行都能被定位 */
    fn corrupt(&mut self, line_no: usize) -> anyhow::Result<()> {
        self.close_open_line()?;
        if self.options.include_timestamp {
            writeln!(self.out, "[?] * corrupt_line {}", line_no)?;
        } else {
            writeln!(self.out, "* corrupt_line {}", line_no)?;
        }
        Ok(())
    }

    /* 流结束：先把每个来源解码器里残留的字节输出，再给最后一个未结束的行补换行 */
    fn finish(&mut self) -> anyhow::Result<()> {
        let keys: Vec<SourceKey> = self.sources.keys().cloned().collect();
        for key in keys {
            let Some(state) = self.sources.get_mut(&key) else {
                continue;
            };
            let rest = state.view.finish();
            let ts_ms = state.last_ts_ms;
            self.write_text(&key, ts_ms, &rest)?;
        }
        self.close_open_line()
    }

    /* 结束当前未写换行的行，其他来源或事件要另起一行时调用 */
    fn close_open_line(&mut self) -> anyhow::Result<()> {
        if self.open_line.take().is_some() {
            self.out.write_all(b"\n")?;
        }
        Ok(())
    }

    /* 输出一段文本：仍是同一来源且上一行没结束就接着写，否则先收尾再加前缀 */
    fn write_text(&mut self, key: &SourceKey, ts_ms: i64, text: &str) -> anyhow::Result<()> {
        for segment in text.split_inclusive('\n') {
            if self.open_line.as_ref() != Some(key) {
                self.close_open_line()?;
                match (self.options.include_timestamp, self.options.include_actor) {
                    (true, true) => write!(self.out, "[{}] {} {} ", format_ts(ts_ms), key.0, arrow(key.1))?,
                    (true, false) => write!(self.out, "[{}] {} ", format_ts(ts_ms), arrow(key.1))?,
                    (false, true) => write!(self.out, "{} {} ", key.0, arrow(key.1))?,
                    (false, false) => write!(self.out, "{} ", arrow(key.1))?,
                }
                self.open_line = Some(key.clone());
            }
            self.out.write_all(segment.as_bytes())?;
            if segment.ends_with('\n') {
                self.open_line = None;
            }
        }
        Ok(())
    }
}

/* 输入(写入会话)用 >>，输出(会话产生)用 << */
fn arrow(dir: Direction) -> &'static str {
    match dir {
        Direction::In => ">>",
        Direction::Out => "<<",
    }
}

/* 本地时区、毫秒精度；时间戳超出 chrono 范围时用 ? 占位，保证导出不因一条坏记录中断 */
fn format_ts(ts_ms: i64) -> String {
    match Local.timestamp_millis_opt(ts_ms).single() {
        Some(time) => time.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        None => "?".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{Direction, LogLine, LogWriter, SessionMeta};
    use chrono::{Local, TimeZone};
    use std::fs;

    const BASE_MS: i64 = 1_700_000_000_000;

    fn new_writer(dir: &Path) -> LogWriter {
        let meta = SessionMeta {
            id: 3,
            name: "dev".to_string(),
            kind: "serial".to_string(),
            creator: "user:kgg".to_string(),
            created_ms: BASE_MS,
            params: serde_json::json!({}),
        };
        LogWriter::create(dir, &meta).unwrap()
    }

    fn put(writer: &mut LogWriter, offset_ms: i64, dir: Direction, source: &str, data: &[u8]) {
        writer
            .write(&LogLine::Data {
                ts_ms: BASE_MS + offset_ms,
                dir,
                source: source.to_string(),
                data: data.to_vec(),
            })
            .unwrap();
    }

    fn export_text(path: &Path) -> String {
        let mut out = Vec::new();
        export(path, ExportFormat::Text, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    /* 同来源同方向的半行要接在同一行，换来源后才开新行，且 \r 被去掉 */
    #[test]
    fn export_text_merges_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = new_writer(dir.path());
        put(&mut writer, 1, Direction::Out, "device", b"hel");
        put(&mut writer, 2, Direction::Out, "device", b"lo\n");
        put(&mut writer, 3, Direction::In, "ai:t", b"ls\r");

        let text = export_text(writer.path());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{:?}", text);
        assert_eq!(lines[0], "# session 3 dev serial created by user:kgg");
        assert!(lines[1].ends_with("device << hello"), "{:?}", lines[1]);
        assert!(lines[2].ends_with("ai:t >> ls"), "{:?}", lines[2]);
        assert!(text.ends_with('\n'));
        assert!(!text.contains('\r'));
    }

    #[test]
    fn export_text_strips_ansi() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = new_writer(dir.path());
        put(&mut writer, 1, Direction::Out, "device", b"\x1b[32mok\x1b[0m\n");

        let text = export_text(writer.path());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with("<< ok"), "{:?}", lines[1]);
    }

    #[test]
    fn export_raw_is_identical() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = new_writer(dir.path());
        put(&mut writer, 1, Direction::Out, "device", b"\x1b[32mok\x1b[0m\r\n");
        put(&mut writer, 2, Direction::In, "ai:t", &[0xFF, 0x00]);

        let mut out = Vec::new();
        export(writer.path(), ExportFormat::Raw, &mut out).unwrap();
        assert_eq!(out, fs::read(writer.path()).unwrap());
    }

    /* 时间前缀用本地时区、毫秒精度；这里用同样的 chrono 调用算期望值，避免测试依赖机器时区 */
    #[test]
    fn export_text_prefix_uses_local_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = new_writer(dir.path());
        put(&mut writer, 123, Direction::Out, "device", b"x\n");

        let stamp = Local
            .timestamp_millis_opt(BASE_MS + 123)
            .unwrap()
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let text = export_text(writer.path());
        let expected = format!("[{}] device << x", stamp);
        assert_eq!(text.lines().nth(1).unwrap(), expected);
    }

    /* 其他来源插入后，之前没结束的行要先换行，再给新记录加前缀 */
    #[test]
    fn export_text_interleaved_sources_split_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = new_writer(dir.path());
        put(&mut writer, 1, Direction::Out, "device", b"a");
        put(&mut writer, 2, Direction::In, "ai:t", b"b\n");
        put(&mut writer, 3, Direction::Out, "device", b"c\n");

        let text = export_text(writer.path());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{:?}", text);
        assert!(lines[1].ends_with("device << a"));
        assert!(lines[2].ends_with("ai:t >> b"));
        assert!(lines[3].ends_with("device << c"));
    }

    /* 来源 A 的半个 UTF-8 字符不能和来源 B 的字节拼成一个字符 */
    #[test]
    fn export_text_keeps_sources_separate() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = new_writer(dir.path());
        put(&mut writer, 1, Direction::Out, "device", &[0xE4, 0xB8]);
        put(&mut writer, 2, Direction::In, "ai:t", &[0xAD]);

        let text = export_text(writer.path());
        assert!(!text.contains('中'), "{:?}", text);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{:?}", text);
        assert!(lines[1].ends_with("ai:t >> \\xAD"), "{:?}", lines[1]);
        assert!(lines[2].ends_with("device << \\xE4\\xB8"), "{:?}", lines[2]);
    }

    /* 文件末尾残留的半个字符接在该来源还没结束的那一行后面 */
    #[test]
    fn export_text_flushes_trailing_partial_on_same_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = new_writer(dir.path());
        put(&mut writer, 1, Direction::Out, "device", b"ab\xE4");

        let text = export_text(writer.path());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{:?}", text);
        assert!(lines[1].ends_with("device << ab\\xE4"), "{:?}", lines[1]);
        assert!(text.ends_with('\n'));
    }

    /* Event 按 JSON 输出，崩溃留下的半行不能让导出失败 */
    #[test]
    fn export_text_event_and_corrupt_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = new_writer(dir.path());
        put(&mut writer, 1, Direction::Out, "device", b"abc");
        writer
            .write(&LogLine::Event {
                ts_ms: BASE_MS + 2,
                event: "connected".to_string(),
                detail: serde_json::json!({"port": "COM3"}),
            })
            .unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(writer.path()).unwrap();
        file.write_all(b"{\"type\":\"data\",\"ts_ms\":").unwrap();
        drop(file);

        let text = export_text(writer.path());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{:?}", text);
        assert!(lines[1].ends_with("device << abc"));
        assert!(lines[2].ends_with("* connected {\"port\":\"COM3\"}"), "{:?}", lines[2]);
        assert_eq!(lines[3], "[?] * corrupt_line 4");
        assert!(text.ends_with('\n'));
    }
}
