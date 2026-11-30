/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话后端抽象：SessionBackend/BackendFactory 两个 trait、后端事件、错误类型与工厂注册表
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

pub mod serial;
pub mod terminal;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::mpsc::Sender;

pub use serial::SerialFactory;
pub use terminal::TerminalFactory;

/* 保证 Exited 恰好发送一次，并且 Exited 之后不再有 Output。
 * 终端的读线程和 waiter(兜底)都会发 Exited，所以发送要串行：只靠 compare_exchange 挡不住
 * 「读线程已检查标志、尚未发出 Output，waiter 先发了 Exited」这个窗口，需要 send_lock 把检查与发送合成一步。
 * 串口后端复用同一套约束，保证各后端对 Exited 的语义一致 */
pub(crate) struct ExitGate {
    pub(crate) sent: AtomicBool,
    pub(crate) send_lock: Mutex<()>,
}

impl ExitGate {
    pub(crate) fn new() -> Self {
        Self {
            sent: AtomicBool::new(false),
            send_lock: Mutex::new(()),
        }
    }

    /* 返回 false 表示接收端已经没了；Exited 之后到达的输出被丢弃，仍返回 true */
    pub(crate) fn send_output(&self, events: &Sender<BackendEvent>, data: Vec<u8>) -> bool {
        let _guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.sent.load(Ordering::Acquire) {
            return true;
        }
        events.blocking_send(BackendEvent::Output(data)).is_ok()
    }

    /* waiter 兜底用：send_lock 被占用说明读线程正在发送(例如消费者慢、通道满的背压)，它还在推进，
     * 此时抢发 Exited 会让读线程后面的输出被丢弃，所以放弃本轮，返回 false 让调用者继续等。
     * 拿到锁才发送(同样只有第一个会发)，返回 true */
    pub(crate) fn try_send_exited(&self, events: &Sender<BackendEvent>, code: Option<i32>) -> bool {
        let _guard = match self.send_lock.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        if self
            .sent
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = events.blocking_send(BackendEvent::Exited(code));
        }
        true
    }

    /* 只有第一个调用者会真正发送；接收端已经没了时静默 */
    pub(crate) fn send_exited(&self, events: &Sender<BackendEvent>, code: Option<i32>) {
        let _guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self
            .sent
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = events.blocking_send(BackendEvent::Exited(code));
        }
    }
}

/* 后端通过 channel 上报给会话管理器的事件；顺序约定：先发完所有 Output，最后恰好一个 Exited */
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /** 后端产生的原始输出字节 */
    Output(Vec<u8>),
    /** 后端结束，附带退出码；无法得知退出码时为 None */
    Exited(Option<i32>),
    /** 链路断开(如串口被拔出)，附带原因；会话保留，等待重连 */
    Disconnected(String),
    /** 链路恢复 */
    Reconnected,
}

/* 错误信息会原样出现在协议错误消息里，所以用英文 */
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    #[error("unsupported operation")]
    Unsupported,
    #[error("invalid params: {0}")]
    InvalidParams(String),
    #[error("busy: {0}")]
    Busy(String),
    #[error("io error: {0}")]
    Io(String),
}

/* 一个已打开的会话后端；终端、串口以及之后的 SSH 都实现它，core 与协议不关心具体类型 */
pub trait SessionBackend: Send {
    /**
     * @brief  后端类型名，与创建它的工厂 kind 一致
     * @return 类型名，例如 "terminal"
     */
    fn kind(&self) -> &'static str;

    /**
     * @brief  向后端写入输入字节
     * @param[in] data  要写入的字节
     * @return 成功为 Ok；后端已退出或写失败为 Io，不支持写入的后端为 Unsupported
     */
    fn write(&mut self, data: &[u8]) -> Result<(), BackendError>;

    /**
     * @brief  调整窗口大小
     * @param[in] cols  列数，不能为 0
     * @param[in] rows  行数，不能为 0
     * @return 成功为 Ok；不支持调整大小的后端为 Unsupported
     */
    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), BackendError>;

    /**
     * @brief  关闭后端并释放底层资源，可重复调用
     * @return 成功为 Ok
     */
    fn close(&mut self) -> Result<(), BackendError>;

    /**
     * @brief  当前窗口大小
     * @return (cols, rows)；没有窗口概念的后端为 None
     */
    fn size(&self) -> Option<(u16, u16)>;
}

/* 后端工厂：按参数打开后端，并把事件发到调用方提供的 channel */
pub trait BackendFactory: Send + Sync {
    /**
     * @brief  工厂负责的后端类型名
     * @return 类型名，例如 "terminal"
     */
    fn kind(&self) -> &'static str;

    /**
     * @brief  计算去重键，相同键的 open 请求应复用同一个会话
     * @param[in] params  open 参数
     * @return None 表示不去重；参数非法为 InvalidParams
     */
    fn dedupe_key(&self, params: &Value) -> Result<Option<String>, BackendError>;

    /**
     * @brief  打开后端
     * @param[in] params  open 参数，具体字段由各后端定义
     * @param[in] events  事件发送端；后端的读线程用 blocking_send 写入，channel 满时由此形成背压
     * @return 已打开的后端；参数非法为 InvalidParams，设备被占用为 Busy，其余失败为 Io
     */
    fn open(&self, params: &Value, events: Sender<BackendEvent>) -> Result<Box<dyn SessionBackend>, BackendError>;

    /**
     * @brief  会话列表里展示的目标摘要，core 不按 kind 区分，由各工厂自己给出
     * @param[in] params  open 参数
     * @return 摘要文本；默认为空
     */
    fn summary(&self, _params: &Value) -> String {
        String::new()
    }
}

/* 后端工厂注册表，按 kind 查找；新增后端类型只需注册一个工厂 */
#[derive(Default)]
pub struct Registry {
    factories: HashMap<&'static str, Arc<dyn BackendFactory>>,
}

impl Registry {
    /**
     * @brief  创建空注册表
     * @return 新的 Registry
     */
    pub fn new() -> Self {
        Self::default()
    }

    /**
     * @brief  注册工厂；同名 kind 会覆盖旧工厂
     * @param[in] factory  要注册的工厂
     */
    pub fn register(&mut self, factory: Arc<dyn BackendFactory>) {
        self.factories.insert(factory.kind(), factory);
    }

    /**
     * @brief  按 kind 查找工厂
     * @param[in] kind  后端类型名
     * @return 工厂；未注册为 None
     */
    pub fn get(&self, kind: &str) -> Option<Arc<dyn BackendFactory>> {
        self.factories.get(kind).cloned()
    }

    /**
     * @brief  已注册的全部 kind，供会话管理器在 kind 进入日志文件名之前拒绝未知类型
     * @return kind 列表，顺序不保证
     */
    pub fn kinds(&self) -> Vec<&'static str> {
        self.factories.keys().copied().collect()
    }

    /**
     * @brief  创建带内置后端的注册表
     * @return 已注册 terminal 与 serial 的 Registry
     */
    pub fn with_builtin() -> Registry {
        let mut registry = Registry::new();
        registry.register(Arc::new(TerminalFactory));
        registry.register(Arc::new(SerialFactory::new()));
        registry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_unknown_kind() {
        let registry = Registry::with_builtin();
        assert!(registry.get("nope").is_none());
        assert!(registry.get("terminal").is_some());
        assert!(registry.get("serial").is_some());
    }

    #[test]
    fn registry_kinds_lists_registered() {
        assert!(Registry::new().kinds().is_empty());
        let mut kinds = Registry::with_builtin().kinds();
        kinds.sort_unstable();
        assert_eq!(kinds, vec!["serial", "terminal"]);
    }

    #[test]
    fn backend_error_display_is_english() {
        assert_eq!(BackendError::Unsupported.to_string(), "unsupported operation");
        assert_eq!(BackendError::InvalidParams("x".into()).to_string(), "invalid params: x");
        assert_eq!(BackendError::Busy("COM3".into()).to_string(), "busy: COM3");
        assert_eq!(BackendError::Io("boom".into()).to_string(), "io error: boom");
    }
}
