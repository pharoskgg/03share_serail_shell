/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话日志写入：JSON Lines，每行直接落到文件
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

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{Local, TimeZone};

use super::{LogLine, SessionMeta};

/* 会话日志写入器；直接持有 File 而不是 BufWriter，进程被杀时不会丢掉缓冲区里的记录 */
#[derive(Debug)]
pub struct LogWriter {
    file: File,
    path: PathBuf,
}

impl LogWriter {
    /**
     * @brief  在日志目录下创建会话日志文件，并写入 Meta 作为首行
     * @param[in] dir   日志目录，不存在时会创建
     * @param[in] meta  会话元数据；文件名由 created_ms(本地时区)、kind、name、id 组成
     * @return 日志写入器；文件已存在或无法创建时返回错误
     */
    pub fn create(dir: &Path, meta: &SessionMeta) -> anyhow::Result<LogWriter> {
        std::fs::create_dir_all(dir)?;
        let created = Local
            .timestamp_millis_opt(meta.created_ms)
            .single()
            .ok_or_else(|| anyhow::anyhow!("invalid created_ms: {}", meta.created_ms))?;
        /* name 由用户指定，非白名单字符一律替换，避免路径分隔符让文件写出日志目录 */
        let safe_name: String = meta
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let file_name = format!(
            "{}-{}-{}-{}.jsonl",
            created.format("%Y%m%d-%H%M%S"),
            meta.kind,
            safe_name,
            meta.id
        );
        let path = dir.join(file_name);
        /* create_new：同名文件已存在说明 id 或时间冲突，直接报错而不是覆盖别的会话的日志 */
        let file = OpenOptions::new().write(true).create_new(true).open(&path)?;
        let mut writer = LogWriter { file, path };
        writer.write(&LogLine::Meta(meta.clone()))?;
        Ok(writer)
    }

    /**
     * @brief  追加一行记录；整行(JSON 加换行)一次 write_all 写入，不经过用户态缓冲
     * @param[in] line  要写入的记录
     * @return 写入失败时返回错误
     */
    pub fn write(&mut self, line: &LogLine) -> anyhow::Result<()> {
        let mut buf = serde_json::to_vec(line)?;
        buf.push(b'\n');
        /* 整行一次 write_all，进程中途被杀时最多留下一个残缺的尾行，而不是交错的半条记录 */
        self.file.write_all(&buf)?;
        Ok(())
    }

    /**
     * @brief  把已写入的数据刷到磁盘，由会话管理器每秒调用一次
     * @return 刷盘失败时返回错误
     */
    pub fn sync(&mut self) -> anyhow::Result<()> {
        /* 只需要数据落盘，文件元数据(mtime)不重要，用 sync_data 比 sync_all 少一次元数据写 */
        self.file.sync_data()?;
        Ok(())
    }

    /**
     * @brief  日志文件路径
     * @return 日志文件的完整路径
     */
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Direction;
    use std::fs;

    fn sample_meta() -> SessionMeta {
        SessionMeta {
            id: 7,
            name: "my tty/1".to_string(),
            kind: "serial".to_string(),
            creator: "user:kgg".to_string(),
            created_ms: 1_700_000_000_000,
            params: serde_json::json!({"baud": 115200}),
        }
    }

    /* 写 Meta + 两条 Data 后按行读回；读取发生在 sync 之前，证明每行写入后立即对文件可见 */
    #[test]
    fn writer_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let meta = sample_meta();
        let mut writer = LogWriter::create(dir.path(), &meta).unwrap();
        let first = LogLine::Data {
            ts_ms: 1_700_000_000_001,
            dir: Direction::Out,
            source: "device".to_string(),
            data: b"hello\r\n".to_vec(),
        };
        let second = LogLine::Data {
            ts_ms: 1_700_000_000_002,
            dir: Direction::In,
            source: "ai:t".to_string(),
            data: vec![0x00, 0xFF, 0x1B],
        };
        writer.write(&first).unwrap();
        writer.write(&second).unwrap();

        let content = fs::read_to_string(writer.path()).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3);
        let parsed: Vec<LogLine> = lines.iter().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(parsed, vec![LogLine::Meta(meta), first, second]);

        /* 直接检查 JSON 结构：type 小写、方向小写、data 是 base64 字符串 */
        let raw: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(raw["type"], "data");
        assert_eq!(raw["dir"], "out");
        assert_eq!(raw["data"], "aGVsbG8NCg==");
        assert!(content.ends_with('\n'));

        writer.sync().unwrap();
    }

    /* 文件名中的非法字符(空格、斜杠)必须替换，否则 name 能让日志写出目录之外 */
    #[test]
    fn create_names_file_by_meta() {
        let dir = tempfile::tempdir().unwrap();
        let writer = LogWriter::create(dir.path(), &sample_meta()).unwrap();
        let name = writer.path().file_name().unwrap().to_str().unwrap().to_string();
        assert!(name.ends_with("-serial-my_tty_1-7.jsonl"), "{}", name);
        let stamp = &name[..15];
        assert!(stamp
            .bytes()
            .enumerate()
            .all(|(i, b)| if i == 8 { b == b'-' } else { b.is_ascii_digit() }));
        assert_eq!(writer.path().parent().unwrap(), dir.path());
    }
}
