/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话测试共用的假后端 FakeFactory，回显写入、可模拟大流量输出、自行退出与不发 Exited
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

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc::Sender;

use crate::backend::{BackendError, BackendEvent, BackendFactory, SessionBackend};

/* burst 每块大小，与真实后端一次读取的量级相当 */
const BURST_CHUNK: usize = 64 * 1024;

/* 假后端工厂；opens 统计 open 调用次数，用来验证并发去重只打开一次 */
#[derive(Default)]
pub struct FakeFactory {
    pub opens: Arc<AtomicUsize>,
}

impl BackendFactory for FakeFactory {
    fn kind(&self) -> &'static str {
        "fake"
    }

    fn dedupe_key(&self, params: &Value) -> Result<Option<String>, BackendError> {
        Ok(params.get("key").and_then(Value::as_str).map(str::to_string))
    }

    fn open(&self, params: &Value, events: Sender<BackendEvent>) -> Result<Box<dyn SessionBackend>, BackendError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        if params.get("fail").and_then(Value::as_bool) == Some(true) {
            return Err(BackendError::Io("fake open failed".into()));
        }
        /* 打开耗时可调，让并发 create 的测试真正重叠 */
        if let Some(ms) = params.get("open_ms").and_then(Value::as_u64) {
            std::thread::sleep(Duration::from_millis(ms));
        }
        if let Some(total) = params.get("burst").and_then(Value::as_u64) {
            let tx = events.clone();
            std::thread::spawn(move || {
                let mut left = total as usize;
                while left > 0 {
                    let n = left.min(BURST_CHUNK);
                    if tx.blocking_send(BackendEvent::Output(vec![b'x'; n])).is_err() {
                        return;
                    }
                    left -= n;
                }
            });
        }
        if let Some(ms) = params.get("exit_after_ms").and_then(Value::as_u64) {
            let tx = events.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(ms));
                let _ = tx.blocking_send(BackendEvent::Exited(Some(3)));
            });
        }
        let size = if params.get("screen").and_then(Value::as_bool) == Some(true) {
            Some((80, 24))
        } else {
            None
        };
        Ok(Box::new(FakeBackend {
            events: Some(events),
            size,
            no_exit: params.get("no_exit").and_then(Value::as_bool) == Some(true),
        }))
    }
}

/* 假后端；events 为 None 表示已关闭 */
pub struct FakeBackend {
    events: Option<Sender<BackendEvent>>,
    size: Option<(u16, u16)>,
    no_exit: bool,
}

impl SessionBackend for FakeBackend {
    fn kind(&self) -> &'static str {
        "fake"
    }

    fn write(&mut self, data: &[u8]) -> Result<(), BackendError> {
        let tx = self.events.as_ref().ok_or_else(|| BackendError::Io("closed".into()))?;
        tx.blocking_send(BackendEvent::Output(data.to_vec()))
            .map_err(|_| BackendError::Io("receiver gone".into()))
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), BackendError> {
        match self.size {
            Some(_) => {
                self.size = Some((cols, rows));
                Ok(())
            }
            None => Err(BackendError::Unsupported),
        }
    }

    /* no_exit 模拟 Unix 下子进程忽略 SIGHUP：不发 Exited，只丢掉发送端让会话线程最终能结束 */
    fn close(&mut self) -> Result<(), BackendError> {
        if let Some(tx) = self.events.take() {
            if !self.no_exit {
                let _ = tx.blocking_send(BackendEvent::Exited(Some(0)));
            }
        }
        Ok(())
    }

    fn size(&self) -> Option<(u16, u16)> {
        self.size
    }
}
