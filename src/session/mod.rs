/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话模块入口：历史缓冲、OSC 133 识别、屏幕模型、慢客户端队列、会话与会话管理器，以及对外的公共类型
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

pub mod history;
pub mod live;
pub mod manager;
pub mod osc133;
pub mod queue;
pub mod screen;
pub mod wait;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use live::Session;
pub use manager::Manager;
pub use wait::{WaitCond, WaitOutcome};

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use serde::Serialize;

use osc133::ShellMark;

/* 每个会话保留的历史字节数 */
pub const HISTORY_CAP: usize = 4 * 1024 * 1024;

/* 会话运行状态 */
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    Running,
    Disconnected,
    Exited,
}

/* 会话对外展示的信息；size 为 [cols, rows]，没有窗口概念的会话为 null */
#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: u32,
    pub name: String,
    pub kind: String,
    pub creator: String,
    pub created_ms: i64,
    pub clients: usize,
    pub state: SessionState,
    pub input_enabled: bool,
    pub size: Option<(u16, u16)>,
    pub log_path: String,
    /* 终端是程序名，串口是端口名，由各后端工厂给出 */
    pub summary: String,
}

/* 广播给所有连接的事件；JSON 用 event 字段区分 */
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum CoreEvent {
    SessionCreated(SessionInfo),
    SessionClosed { id: u32, reason: String },
    Exited { id: u32, code: Option<i32> },
    Disconnected { id: u32, reason: String },
    Reconnected { id: u32 },
    InputChanged { id: u32, enabled: bool },
    Resized { id: u32, cols: u16, rows: u16 },
    Command { id: u32, mark: ShellMark },
}

/* 推给单个订阅者的帧；Output 用 Arc 共享，多个订阅者不必各拷一份 */
#[derive(Debug)]
pub enum OutFrame {
    Output(Arc<Vec<u8>>),
    Snapshot(Vec<u8>),
    Replay(Vec<u8>),
    Paused,
}

static START: OnceLock<Instant> = OnceLock::new();

/**
 * @brief  进程内单调时钟，供 OutQueue 计算积压年龄和 wait 计算静默时长
 * @return 自进程首次调用以来的毫秒数
 */
pub fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/* 持锁期间 panic 不会让数据处于半更新状态到不可用的程度，与 OutQueue 一致直接取回 */
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}
