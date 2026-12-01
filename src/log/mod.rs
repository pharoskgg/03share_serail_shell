/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话日志：JSON Lines 记录格式、写入与导出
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

pub mod export;
pub mod writer;

pub use export::{export, export_with_options, ExportFormat, ExportOptions};
pub use writer::LogWriter;

use serde::{Deserialize, Serialize};

/* 数据方向：In 是写入会话(输入)，Out 是会话产生的输出；序列化成 "in"/"out" 方便人直接读日志 */
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    In,
    Out,
}

/* 会话元数据，作为日志第一行写入，之后导出时可以脱离 core 独立还原会话信息 */
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: u32,
    pub name: String,
    pub kind: String,
    pub creator: String,
    /* Unix epoch 毫秒 */
    pub created_ms: i64,
    pub params: serde_json::Value,
}

/* 日志文件中的一行；用 type 字段区分，避免读取时靠行号猜类型 */
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum LogLine {
    Meta(SessionMeta),
    Data {
        /* Unix epoch 毫秒 */
        ts_ms: i64,
        dir: Direction,
        /* 数据来源，如设备本身或 "ai:<name>"、"user:<name>" */
        source: String,
        /* 原始字节；二进制数据不一定是合法 UTF-8，所以用 base64 保存 */
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
    },
    Event {
        /* Unix epoch 毫秒 */
        ts_ms: i64,
        event: String,
        detail: serde_json::Value,
    },
}

/* Vec<u8> 与 base64 字符串互转的 serde 适配 */
pub(crate) mod base64_bytes {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(data))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}
