/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   串口后端：core 独占持有串口，支持断线重连、端口名规范化去重与端口枚举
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

use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc::Sender;

use super::{BackendError, BackendEvent, BackendFactory, ExitGate, SessionBackend};

const DEFAULT_BAUD: u32 = 115200;
const DEFAULT_DATA_BITS: u8 = 8;
const DEFAULT_STOP_BITS: u8 = 1;
const READ_BUF_SIZE: usize = 4096;
const WRITE_CHUNK_BYTES: usize = 6;
const WRITE_CHUNK_DELAY_MS: u64 = 10;

/* 读超时是 write 与 close 能插进来的粒度，超时本身不算错误 */
const READ_TIMEOUT_MS: u64 = 50;
const RECONNECT_INTERVAL_MS: u64 = 1000;
const CLOSE_WAIT_MS: u64 = 200;

/* 重连等待被切成小步，每步检查一次 stop，close 才能在 CLOSE_WAIT_MS 内叫醒睡眠中的读线程 */
const SLEEP_STEP_MS: u64 = 20;

/* write 连续这么久没有写出任何字节就放弃，多半是硬件流控被对端卡住；已经写出的字节不撤回 */
const WRITE_STALL_MS: u64 = 2000;

/* 一次写调用没有进展后的歇息时间，避免 Ok(0) 立即返回的实现把 CPU 打满 */
const WRITE_RETRY_PAUSE_MS: u64 = 5;

/* 可读写的串口抽象；真实串口与测试用的内存串口都实现它。
 * 用 blanket impl 是为了让 serialport 的 Box<dyn SerialPort> 与 mock 不必各写一遍空实现 */
pub trait PortIo: Read + Write + Send {}

impl<T: Read + Write + Send> PortIo for T {}

/* 打开串口的函数；断线重连时会反复调用它，所以是 Fn 而不是 FnOnce */
pub type Opener = Arc<dyn Fn(&SerialParams) -> io::Result<Box<dyn PortIo>> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialParity {
    None,
    Odd,
    Even,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialFlow {
    None,
    Software,
    Hardware,
}

/* 串口 open 参数解析结果；port 已经过规范化 */
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialParams {
    pub port: String,
    pub baud: u32,
    pub data_bits: u8,
    pub parity: SerialParity,
    pub stop_bits: u8,
    pub flow: SerialFlow,
    pub reconnect: bool,
}

fn invalid(msg: impl Into<String>) -> BackendError {
    BackendError::InvalidParams(msg.into())
}

/* Windows 的 COM 口名不区分大小写，并且 \\.\COM3 与 COM3 是同一个口，不规范化就会让去重失效。
 * serialport 打开时会自己补 \\.\ 前缀(COM10 及以上必须有)，所以这里只去掉不再补回 */
#[cfg(windows)]
fn normalize_port(name: &str) -> String {
    name.strip_prefix(r"\\.\").unwrap_or(name).to_uppercase()
}

#[cfg(not(windows))]
fn normalize_port(name: &str) -> String {
    name.to_string()
}

/* null 与缺省等价，方便协议以后加字段；类型不对一律报错 */
fn opt_u64(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u64>, BackendError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid(format!("{key} must be a non-negative integer"))),
    }
}

fn opt_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Result<Option<&'a str>, BackendError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid(format!("{key} must be a string"))),
    }
}

impl SerialParams {
    /**
     * @brief  解析并校验串口 open 参数，未知字段被忽略
     * @param[in] params  open 参数，port 必填，其余有默认值
     * @return 解析结果；缺少 port、类型不对或取值越界为 InvalidParams
     */
    pub fn parse(params: &Value) -> Result<SerialParams, BackendError> {
        let obj = params.as_object().ok_or_else(|| invalid("params must be an object"))?;

        let port = match obj.get("port") {
            Some(Value::String(name)) => normalize_port(name),
            _ => return Err(invalid("port must be a string")),
        };
        if port.is_empty() {
            return Err(invalid("port must not be empty"));
        }

        let baud = match opt_u64(obj, "baud")? {
            None => DEFAULT_BAUD,
            Some(n) => u32::try_from(n)
                .ok()
                .filter(|baud| *baud > 0)
                .ok_or_else(|| invalid("baud must be an integer between 1 and 4294967295"))?,
        };

        let data_bits = match opt_u64(obj, "data_bits")? {
            None => DEFAULT_DATA_BITS,
            Some(n @ 5..=8) => n as u8,
            Some(_) => return Err(invalid("data_bits must be 5, 6, 7 or 8")),
        };

        let stop_bits = match opt_u64(obj, "stop_bits")? {
            None => DEFAULT_STOP_BITS,
            Some(n @ 1..=2) => n as u8,
            Some(_) => return Err(invalid("stop_bits must be 1 or 2")),
        };

        let parity = match opt_str(obj, "parity")? {
            None | Some("none") => SerialParity::None,
            Some("odd") => SerialParity::Odd,
            Some("even") => SerialParity::Even,
            Some(_) => return Err(invalid("parity must be none, odd or even")),
        };

        let flow = match opt_str(obj, "flow")? {
            None | Some("none") => SerialFlow::None,
            Some("software") => SerialFlow::Software,
            Some("hardware") => SerialFlow::Hardware,
            Some(_) => return Err(invalid("flow must be none, software or hardware")),
        };

        let reconnect = match obj.get("reconnect") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(invalid("reconnect must be a boolean")),
        };

        Ok(SerialParams {
            port,
            baud,
            data_bits,
            parity,
            stop_bits,
            flow,
            reconnect,
        })
    }
}

/* serialport 在 Windows 上把 ERROR_ACCESS_DENIED(被占用)与 ERROR_FILE_NOT_FOUND(不存在)都映射成 NoDevice，
 * 经 io::Error::from 之后都变成 NotFound，调用者无法区分。所以这里重新分类：
 * 占用统一用 PermissionDenied 表示，open 再把它转成 Busy。
 * Windows 上端口还出现在枚举结果里才算占用；Unix 上 NoDevice 只来自 EBUSY 与 flock 失败，一定是占用 */
fn convert_open_error(err: serialport::Error, listed: impl FnOnce() -> bool) -> io::Error {
    match err.kind {
        serialport::ErrorKind::NoDevice if listed() => io::Error::new(ErrorKind::PermissionDenied, err.description),
        serialport::ErrorKind::NoDevice => io::Error::new(ErrorKind::NotFound, err.description),
        _ => io::Error::from(err),
    }
}

fn port_is_listed(name: &str) -> bool {
    serialport::available_ports()
        .map(|ports| ports.iter().any(|info| info.port_name.eq_ignore_ascii_case(name)))
        .unwrap_or(false)
}

/* 真实串口的 opener */
fn open_real(params: &SerialParams) -> io::Result<Box<dyn PortIo>> {
    let data_bits = match params.data_bits {
        5 => serialport::DataBits::Five,
        6 => serialport::DataBits::Six,
        7 => serialport::DataBits::Seven,
        _ => serialport::DataBits::Eight,
    };
    let parity = match params.parity {
        SerialParity::None => serialport::Parity::None,
        SerialParity::Odd => serialport::Parity::Odd,
        SerialParity::Even => serialport::Parity::Even,
    };
    let stop_bits = match params.stop_bits {
        2 => serialport::StopBits::Two,
        _ => serialport::StopBits::One,
    };
    let flow = match params.flow {
        SerialFlow::None => serialport::FlowControl::None,
        SerialFlow::Software => serialport::FlowControl::Software,
        SerialFlow::Hardware => serialport::FlowControl::Hardware,
    };

    let port = serialport::new(params.port.as_str(), params.baud)
        .data_bits(data_bits)
        .parity(parity)
        .stop_bits(stop_bits)
        .flow_control(flow)
        .timeout(Duration::from_millis(READ_TIMEOUT_MS))
        .open()
        .map_err(|e| convert_open_error(e, || cfg!(not(windows)) || port_is_listed(&params.port)))?;
    Ok(Box::new(port))
}

/* 被占用为 Busy，其余打开失败为 Io */
fn map_open_error(name: &str, err: io::Error) -> BackendError {
    match err.kind() {
        ErrorKind::PermissionDenied => BackendError::Busy(name.to_string()),
        _ => BackendError::Io(format!("open {name}: {err}")),
    }
}

/* 串口工厂 */
pub struct SerialFactory {
    opener: Opener,
}

impl SerialFactory {
    /**
     * @brief  创建使用真实 serialport 的工厂
     * @return 新的 SerialFactory
     */
    pub fn new() -> Self {
        Self::with_opener(Arc::new(open_real))
    }

    /**
     * @brief  创建使用自定义 opener 的工厂，供测试注入内存串口
     * @param[in] opener  打开串口的函数，断线重连时也会调用
     * @return 新的 SerialFactory
     */
    pub fn with_opener(opener: Opener) -> Self {
        Self { opener }
    }
}

impl Default for SerialFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendFactory for SerialFactory {
    fn kind(&self) -> &'static str {
        "serial"
    }

    /* 同一个物理口只能被 core 打开一次，所以用规范化后的端口名去重，其他客户端复用同一个会话 */
    fn dedupe_key(&self, params: &Value) -> Result<Option<String>, BackendError> {
        let params = SerialParams::parse(params)?;
        Ok(Some(format!("serial:{}", params.port)))
    }

    /* 摘要是规范化后的端口名；参数非法时 open 会报错，这里给空串即可 */
    fn summary(&self, params: &Value) -> String {
        SerialParams::parse(params).map(|p| p.port).unwrap_or_default()
    }

    fn open(&self, params: &Value, events: Sender<BackendEvent>) -> Result<Box<dyn SessionBackend>, BackendError> {
        let params = SerialParams::parse(params)?;
        let port = (self.opener)(&params).map_err(|e| map_open_error(&params.port, e))?;

        let shared = Arc::new(Shared {
            link: Mutex::new(Link {
                port: Some(port),
                lost: None,
            }),
            stop: AtomicBool::new(false),
            writers_waiting: AtomicUsize::new(0),
            readers_waiting: AtomicUsize::new(0),
            gate: ExitGate::new(),
        });
        /* 读线程结束时 done_tx 被丢弃，close 的 recv_timeout 随之返回 */
        let (done_tx, done_rx) = std_mpsc::channel::<()>();

        let reader = Reader {
            shared: Arc::clone(&shared),
            events,
            params,
            opener: Arc::clone(&self.opener),
        };
        thread::Builder::new()
            .name("serial-reader".to_string())
            .spawn(move || reader_loop(reader, done_tx))
            .map_err(|e| BackendError::Io(e.to_string()))?;

        Ok(Box::new(SerialBackend {
            shared,
            done_rx: Some(done_rx),
            closed: false,
            write_chunk_progress: 0,
        }))
    }
}

/* 端口与断线原因放在同一把锁里：write 失败时由 write 摘掉端口并留下原因，读线程下一轮取走原因并上报，
 * 这样无论是读失败还是写失败，每次断线都只会产生一个 Disconnected */
struct Link {
    port: Option<Box<dyn PortIo>>,
    lost: Option<String>,
}

struct Shared {
    /* 读线程与 write 共用端口，双方都只在「一次底层调用」期间持锁：
     * 读线程每次持锁只做一次 read，被 READ_TIMEOUT_MS 限制，所以 write 最多等约 50 ms；
     * write 把数据拆成多次 port.write，每次持锁只做一次调用(受 serialport 写超时限制)，
     * 所以读线程最多等一次写调用，长数据或被流控卡住的写入不会让读线程停读。
     * write 不调用 flush：Windows 的 FlushFileBuffers 不受 COMMTIMEOUTS 约束，Unix 的 tcdrain 会一直阻塞到
     * 数据发完，硬件流控卡住时会在锁内无限等待并拖死整个会话；串口驱动本身会把已提交的字节发出去。
     * 没有用 try_clone 拆成读写两个句柄，是因为 PortIo 不要求可克隆，
     * 这样内存 mock 与真实串口走同一条路径，测试覆盖的就是生产代码 */
    link: Mutex<Link>,
    stop: AtomicBool,
    /* std 的 Mutex 不保证公平，一方释放锁后立刻再抢会饿死另一方：
     * write 排队时读线程让出(yield_to_writers)，读线程排队时 write 在两次写调用之间让出(yield_to_readers)。
     * 计数只覆盖「等锁」这一小段，让出方等待时不持锁，所以不会互相等死 */
    writers_waiting: AtomicUsize,
    readers_waiting: AtomicUsize,
    gate: ExitGate,
}

struct Reader {
    shared: Arc<Shared>,
    events: Sender<BackendEvent>,
    params: SerialParams,
    opener: Opener,
}

enum Step {
    Data(usize),
    Idle,
    Lost(String),
}

/* 读一次：持锁时间不超过一次 read 调用。超时、Ok(0)、被信号打断都不是错误；其他错误视为断线并摘掉端口 */
fn read_step(shared: &Shared, buf: &mut [u8]) -> Step {
    shared.readers_waiting.fetch_add(1, Ordering::AcqRel);
    let mut link = shared.link.lock().unwrap_or_else(|e| e.into_inner());
    shared.readers_waiting.fetch_sub(1, Ordering::AcqRel);
    if let Some(msg) = link.lost.take() {
        return Step::Lost(msg);
    }
    let Some(port) = link.port.as_mut() else {
        return Step::Idle;
    };
    match port.read(buf) {
        Ok(0) => Step::Idle,
        Ok(n) => Step::Data(n),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
            ) =>
        {
            Step::Idle
        }
        Err(e) => {
            link.port = None;
            Step::Lost(e.to_string())
        }
    }
}

fn yield_to_writers(shared: &Shared) {
    while shared.writers_waiting.load(Ordering::Acquire) > 0 && !shared.stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(1));
    }
}

fn yield_to_readers(shared: &Shared) {
    while shared.readers_waiting.load(Ordering::Acquire) > 0 && !shared.stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(1));
    }
}

/* 睡眠 total_ms，每步检查 stop；被 close 叫停返回 false */
fn sleep_unless_stopped(shared: &Shared, total_ms: u64) -> bool {
    let mut slept = 0;
    while slept < total_ms {
        if shared.stop.load(Ordering::Acquire) {
            return false;
        }
        let step = SLEEP_STEP_MS.min(total_ms - slept);
        thread::sleep(Duration::from_millis(step));
        slept += step;
    }
    !shared.stop.load(Ordering::Acquire)
}

/* 每隔 RECONNECT_INTERVAL_MS 重开一次，失败不发任何事件；成功后发 Reconnected。
 * 返回 false 表示应当结束读线程(被 close 叫停或接收端已经没了) */
fn reconnect(reader: &Reader) -> bool {
    loop {
        if !sleep_unless_stopped(&reader.shared, RECONNECT_INTERVAL_MS) {
            return false;
        }
        let Ok(port) = (reader.opener)(&reader.params) else {
            continue;
        };
        {
            let mut link = reader.shared.link.lock().unwrap_or_else(|e| e.into_inner());
            /* 在锁内检查 stop：close 已经叫停时不能再把新打开的端口装回去 */
            if reader.shared.stop.load(Ordering::Acquire) {
                return false;
            }
            link.port = Some(port);
            link.lost = None;
        }
        return reader.events.blocking_send(BackendEvent::Reconnected).is_ok();
    }
}

fn run_reader(reader: &Reader) {
    let shared = &reader.shared;
    let mut buf = [0u8; READ_BUF_SIZE];
    while !shared.stop.load(Ordering::Acquire) {
        match read_step(shared, &mut buf) {
            Step::Data(n) => {
                /* 接收端没了就没有继续占着串口的意义 */
                if !shared.gate.send_output(&reader.events, buf[..n].to_vec()) {
                    return;
                }
            }
            Step::Idle => {}
            Step::Lost(msg) => {
                if reader.events.blocking_send(BackendEvent::Disconnected(msg)).is_err() {
                    return;
                }
                if !reader.params.reconnect || !reconnect(reader) {
                    return;
                }
            }
        }
        yield_to_writers(shared);
    }
}

/* 读线程：所有退出路径都汇合到这里，先释放端口再发 Exited，保证收到 Exited 时端口已经可被重新打开。
 * Exited 只在这一处发送，Output 与 Exited 又来自同一个线程，所以顺序天然成立；
 * 仍然走 ExitGate 是为了和终端后端保持同一套发送约束 */
fn reader_loop(reader: Reader, _done: std_mpsc::Sender<()>) {
    run_reader(&reader);
    let port = reader.shared.link.lock().unwrap_or_else(|e| e.into_inner()).port.take();
    drop(port);
    reader.shared.gate.send_exited(&reader.events, None);
}

/* 串口会话 */
pub struct SerialBackend {
    shared: Arc<Shared>,
    done_rx: Option<std_mpsc::Receiver<()>>,
    closed: bool,
    /* 跨多次 write 调用累计已发送字节，避免短输入分段绕过节流 */
    write_chunk_progress: usize,
}

impl SessionBackend for SerialBackend {
    fn kind(&self) -> &'static str {
        "serial"
    }

    fn write(&mut self, data: &[u8]) -> Result<(), BackendError> {
        if self.closed {
            return Err(BackendError::Io("closed".to_string()));
        }
        let shared = &self.shared;
        let mut offset = 0;
        let mut last_progress = Instant::now();
        while offset < data.len() {
            let chunk_end = (offset + WRITE_CHUNK_BYTES - self.write_chunk_progress).min(data.len());
            let mut progressed = 0;
            /* 每轮只在一次 port.write 期间持锁，读线程可以在两轮之间插进来 */
            let no_progress = {
                shared.writers_waiting.fetch_add(1, Ordering::AcqRel);
                let mut link = shared.link.lock().unwrap_or_else(|e| e.into_inner());
                shared.writers_waiting.fetch_sub(1, Ordering::AcqRel);

                let Some(port) = link.port.as_mut() else {
                    return Err(BackendError::Io("disconnected".to_string()));
                };
                match port.write(&data[offset..chunk_end]) {
                    Ok(n) if n > 0 => {
                        offset += n;
                        progressed = n;
                        last_progress = Instant::now();
                        false
                    }
                    /* Windows 的 WriteFile 超时会报告 0 字节，std 的 write_all 会把它变成 WriteZero；
                     * 这些都只说明发送被卡住(多半是流控)，端口还在，不当作断线 */
                    Ok(_) => true,
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::WriteZero | ErrorKind::Interrupted
                        ) =>
                    {
                        true
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        link.port = None;
                        link.lost = Some(msg.clone());
                        return Err(BackendError::Io(msg));
                    }
                }
            };
            if no_progress {
                if last_progress.elapsed() >= Duration::from_millis(WRITE_STALL_MS) {
                    return Err(BackendError::Io("write stalled".to_string()));
                }
                thread::sleep(Duration::from_millis(WRITE_RETRY_PAUSE_MS));
            } else if progressed > 0 {
                self.write_chunk_progress += progressed;
                if self.write_chunk_progress == WRITE_CHUNK_BYTES {
                    self.write_chunk_progress = 0;
                    /* 累计发送 6 字节后在锁外等待，让设备有时间处理接收缓冲 */
                    thread::sleep(Duration::from_millis(WRITE_CHUNK_DELAY_MS));
                }
            }
            yield_to_readers(shared);
        }
        Ok(())
    }

    fn resize(&mut self, _cols: u16, _rows: u16) -> Result<(), BackendError> {
        Err(BackendError::Unsupported)
    }

    /* 叫停读线程并最多等 CLOSE_WAIT_MS；读线程自己释放端口并发 Exited。
     * 超时只说明读线程还在退出路上(例如事件通道满、消费者慢)，它之后仍会发 Exited，所以这里不报错 */
    fn close(&mut self) -> Result<(), BackendError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.shared.stop.store(true, Ordering::Release);
        if let Some(done_rx) = self.done_rx.take() {
            let _ = done_rx.recv_timeout(Duration::from_millis(CLOSE_WAIT_MS));
        }
        /* 兜底释放端口；锁被卡住的读线程占着时不能等，读线程返回后会自己释放 */
        if let Ok(mut link) = self.shared.link.try_lock() {
            link.port = None;
        }
        Ok(())
    }

    fn size(&self) -> Option<(u16, u16)> {
        None
    }
}

/* 管理器异常退出时也不能一直占着串口 */
impl Drop for SerialBackend {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/* 串口枚举结果 */
#[derive(Debug, Clone, Serialize)]
pub struct PortInfo {
    pub name: String,
    pub description: String,
}

/* USB 口优先显示产品名，有厂商时附在括号里；两者都没有时退回 "usb" */
fn describe_port_type(port_type: &serialport::SerialPortType) -> String {
    match port_type {
        serialport::SerialPortType::UsbPort(usb) => match (&usb.product, &usb.manufacturer) {
            (Some(product), Some(manufacturer)) => format!("{product} ({manufacturer})"),
            (Some(product), None) => product.clone(),
            (None, Some(manufacturer)) => manufacturer.clone(),
            (None, None) => "usb".to_string(),
        },
        serialport::SerialPortType::PciPort => "pci".to_string(),
        serialport::SerialPortType::BluetoothPort => "bluetooth".to_string(),
        serialport::SerialPortType::Unknown => "unknown".to_string(),
    }
}

/**
 * @brief  枚举系统中的串口
 * @return 串口列表；枚举失败时为空
 */
pub fn list_ports() -> Vec<PortInfo> {
    serialport::available_ports()
        .map(|ports| {
            ports
                .into_iter()
                .map(|info| PortInfo {
                    name: info.port_name,
                    description: describe_port_type(&info.port_type),
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use tokio::sync::mpsc::error::TryRecvError;
    use tokio::sync::mpsc::{channel, Receiver};
    use tokio::time::timeout;

    /* 重连或读线程卡住时让测试失败而不是挂死整个测试集 */
    const LIMIT: Duration = Duration::from_secs(10);

    /* 模拟真实串口 50 ms 读超时的节奏，但取小一点让测试更快 */
    const MOCK_READ_DELAY: Duration = Duration::from_millis(10);

    /* 内存串口的共享状态：测试通过它脚本化读结果、观察写入内容与端口是否被释放 */
    struct MockState {
        reads: VecDeque<io::Result<Vec<u8>>>,
        written: Vec<u8>,
        /* 下一次 write 返回该错误，只生效一次 */
        write_error: Option<ErrorKind>,
        /* 每次 write 最多接受的字节数，None 为全部接受 */
        write_limit: Option<usize>,
        /* 每次 write 调用的耗时，模拟低波特率下慢速发送 */
        write_delay: Duration,
        /* 为 true 时 write 一律返回 Ok(0)，模拟流控把发送卡死 */
        write_zero: bool,
        flush_calls: usize,
        dropped: bool,
    }

    type MockHandle = Arc<Mutex<MockState>>;

    struct MockPort {
        state: MockHandle,
    }

    impl Read for MockPort {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let next = self.state.lock().unwrap().reads.pop_front();
            match next {
                Some(Ok(data)) => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    if n < data.len() {
                        self.state.lock().unwrap().reads.push_front(Ok(data[n..].to_vec()));
                    }
                    Ok(n)
                }
                Some(Err(e)) => Err(e),
                None => {
                    /* 睡眠必须在锁外：测试线程要能随时读取 written */
                    thread::sleep(MOCK_READ_DELAY);
                    Err(io::Error::from(ErrorKind::TimedOut))
                }
            }
        }
    }

    impl Write for MockPort {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let (delay, zero, limit) = {
                let mut state = self.state.lock().unwrap();
                if let Some(kind) = state.write_error.take() {
                    return Err(io::Error::new(kind, "write failed"));
                }
                (state.write_delay, state.write_zero, state.write_limit)
            };
            /* 睡眠必须在锁外：读线程要能同时从同一份状态里取读结果 */
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            let mut state = self.state.lock().unwrap();
            if zero {
                return Ok(0);
            }
            let n = limit.map_or(data.len(), |l| l.min(data.len()));
            state.written.extend_from_slice(&data[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.state.lock().unwrap().flush_calls += 1;
            Ok(())
        }
    }

    impl Drop for MockPort {
        fn drop(&mut self) {
            self.state.lock().unwrap().dropped = true;
        }
    }

    fn new_mock(reads: Vec<io::Result<Vec<u8>>>) -> MockHandle {
        Arc::new(Mutex::new(MockState {
            reads: reads.into(),
            written: Vec::new(),
            write_error: None,
            write_limit: None,
            write_delay: Duration::ZERO,
            write_zero: false,
            flush_calls: 0,
            dropped: false,
        }))
    }

    fn unplugged() -> io::Result<Vec<u8>> {
        Err(io::Error::new(ErrorKind::BrokenPipe, "unplugged"))
    }

    fn missing() -> io::Result<MockHandle> {
        Err(io::Error::new(ErrorKind::NotFound, "no such port"))
    }

    /* script 按 opener 的调用序号(从 0 开始，首次 open 也算)决定这次打开成功还是失败，
     * 返回的计数器让测试能断言重连尝试的次数 */
    fn scripted_opener(
        script: impl Fn(usize) -> io::Result<MockHandle> + Send + Sync + 'static,
    ) -> (Opener, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let opener: Opener = Arc::new(move |_params: &SerialParams| {
            let index = counter.fetch_add(1, Ordering::SeqCst);
            script(index).map(|state| Box::new(MockPort { state }) as Box<dyn PortIo>)
        });
        (opener, calls)
    }

    fn open_serial(opener: Opener, params: Value) -> (Box<dyn SessionBackend>, Receiver<BackendEvent>) {
        let (tx, rx) = channel(256);
        let backend = SerialFactory::with_opener(opener)
            .open(&params, tx)
            .expect("open serial backend");
        (backend, rx)
    }

    async fn next_event(rx: &mut Receiver<BackendEvent>) -> BackendEvent {
        timeout(LIMIT, rx.recv())
            .await
            .expect("timed out waiting for an event")
            .expect("event channel closed")
    }

    /* Exited 之后读线程必须已经退出，通道随之关闭；多余的事件会在这里暴露 */
    async fn assert_channel_closed(rx: &mut Receiver<BackendEvent>) {
        let next = timeout(LIMIT, rx.recv()).await.expect("reader thread did not stop");
        assert_eq!(next, None);
    }

    #[test]
    fn serial_params_defaults() {
        let params = SerialParams::parse(&json!({ "port": "COM3", "unknown_key": 1 })).unwrap();
        assert_eq!(
            params,
            SerialParams {
                port: "COM3".to_string(),
                baud: 115200,
                data_bits: 8,
                parity: SerialParity::None,
                stop_bits: 1,
                flow: SerialFlow::None,
                reconnect: true,
            }
        );
        assert!(matches!(
            SerialParams::parse(&json!({ "port": "COM3", "baud": 0 })),
            Err(BackendError::InvalidParams(_))
        ));
    }

    #[test]
    fn serial_params_explicit_values() {
        let params = SerialParams::parse(&json!({
            "port": "COM3", "baud": 9600, "data_bits": 7, "parity": "even",
            "stop_bits": 2, "flow": "hardware", "reconnect": false
        }))
        .unwrap();
        assert_eq!(params.baud, 9600);
        assert_eq!(params.data_bits, 7);
        assert_eq!(params.parity, SerialParity::Even);
        assert_eq!(params.stop_bits, 2);
        assert_eq!(params.flow, SerialFlow::Hardware);
        assert!(!params.reconnect);

        let odd = SerialParams::parse(&json!({ "port": "COM3", "parity": "odd", "flow": "software" })).unwrap();
        assert_eq!(odd.parity, SerialParity::Odd);
        assert_eq!(odd.flow, SerialFlow::Software);
    }

    #[test]
    fn serial_invalid_params() {
        let (opener, calls) = scripted_opener(|_| missing());
        let factory = SerialFactory::with_opener(opener);
        for params in [
            json!({}),
            json!(null),
            json!("COM3"),
            json!({ "port": 3 }),
            json!({ "port": "" }),
            json!({ "port": "COM3", "baud": 0 }),
            json!({ "port": "COM3", "baud": "fast" }),
            json!({ "port": "COM3", "baud": 115200.5 }),
            json!({ "port": "COM3", "data_bits": 9 }),
            json!({ "port": "COM3", "data_bits": 4 }),
            json!({ "port": "COM3", "parity": "mark" }),
            json!({ "port": "COM3", "stop_bits": 3 }),
            json!({ "port": "COM3", "flow": "rts" }),
            json!({ "port": "COM3", "reconnect": "yes" }),
        ] {
            let (tx, _rx) = channel(8);
            let err = factory.open(&params, tx).err();
            assert!(
                matches!(err, Some(BackendError::InvalidParams(_))),
                "params {params}: {err:?}"
            );
            assert!(
                matches!(factory.dedupe_key(&params), Err(BackendError::InvalidParams(_))),
                "dedupe_key {params}"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "opener must not run for invalid params"
        );
    }

    #[test]
    fn serial_dedupe_key_uses_port() {
        let factory = SerialFactory::new();
        assert_eq!(
            factory.dedupe_key(&json!({ "port": "COM3", "baud": 9600 })),
            Ok(Some("serial:COM3".to_string()))
        );
    }

    #[test]
    fn serial_summary_is_port() {
        let factory = SerialFactory::new();
        assert_eq!(factory.summary(&json!({ "port": "COM3" })), "COM3");
        assert_eq!(factory.summary(&json!({ "baud": 9600 })), "");
    }

    #[cfg(windows)]
    #[test]
    fn serial_dedupe_case() {
        let factory = SerialFactory::new();
        assert_eq!(
            factory.dedupe_key(&json!({ "port": "com3" })),
            Ok(Some("serial:COM3".to_string()))
        );
        assert_eq!(
            factory.dedupe_key(&json!({ "port": r"\\.\COM3" })),
            Ok(Some("serial:COM3".to_string()))
        );
        assert_eq!(
            SerialParams::parse(&json!({ "port": r"\\.\com10" })).unwrap().port,
            "COM10"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn serial_dedupe_keeps_name_on_unix() {
        let factory = SerialFactory::new();
        assert_eq!(
            factory.dedupe_key(&json!({ "port": "/dev/ttyUSB0" })),
            Ok(Some("serial:/dev/ttyUSB0".to_string()))
        );
    }

    #[test]
    fn serial_kind_resize_and_size() {
        let mock = new_mock(vec![]);
        let (opener, _) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (mut backend, _rx) = open_serial(opener, json!({ "port": "COM3" }));
        assert_eq!(backend.kind(), "serial");
        assert_eq!(SerialFactory::new().kind(), "serial");
        assert_eq!(backend.size(), None);
        assert_eq!(backend.resize(80, 24), Err(BackendError::Unsupported));
    }

    #[tokio::test]
    async fn serial_output_and_write() {
        let mock = new_mock(vec![Ok(b"boot>".to_vec())]);
        let probe = Arc::clone(&mock);
        let (opener, _) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        assert_eq!(next_event(&mut rx).await, BackendEvent::Output(b"boot>".to_vec()));
        backend.write(b"x").unwrap();
        assert_eq!(probe.lock().unwrap().written, b"x");
    }

    #[tokio::test]
    async fn serial_reconnect() {
        let first = new_mock(vec![unplugged()]);
        let second = new_mock(vec![]);
        let second_probe = Arc::clone(&second);
        let (opener, calls) = scripted_opener(move |index| match index {
            0 => Ok(Arc::clone(&first)),
            1 => missing(),
            _ => Ok(Arc::clone(&second)),
        });
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        assert_eq!(
            next_event(&mut rx).await,
            BackendEvent::Disconnected("unplugged".to_string())
        );
        assert_eq!(backend.write(b"x"), Err(BackendError::Io("disconnected".to_string())));

        let started = Instant::now();
        assert_eq!(next_event(&mut rx).await, BackendEvent::Reconnected);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "reconnect took {:?}",
            started.elapsed()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        backend.write(b"y").unwrap();
        assert_eq!(second_probe.lock().unwrap().written, b"y");
    }

    #[tokio::test]
    async fn serial_single_disconnected_event() {
        let first = new_mock(vec![unplugged()]);
        let second = new_mock(vec![]);
        let (opener, calls) = scripted_opener(move |index| match index {
            0 => Ok(Arc::clone(&first)),
            1..=2 => missing(),
            _ => Ok(Arc::clone(&second)),
        });
        let (_backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        let mut events = Vec::new();
        loop {
            let event = next_event(&mut rx).await;
            let reconnected = event == BackendEvent::Reconnected;
            events.push(event);
            if reconnected {
                break;
            }
        }
        assert_eq!(
            events,
            vec![
                BackendEvent::Disconnected("unplugged".to_string()),
                BackendEvent::Reconnected
            ]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn serial_no_reconnect_exits() {
        let mock = new_mock(vec![unplugged()]);
        let (opener, calls) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3", "reconnect": false }));

        assert_eq!(
            next_event(&mut rx).await,
            BackendEvent::Disconnected("unplugged".to_string())
        );
        assert_eq!(next_event(&mut rx).await, BackendEvent::Exited(None));
        assert_channel_closed(&mut rx).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no reopen without reconnect");
        assert_eq!(backend.write(b"x"), Err(BackendError::Io("disconnected".to_string())));
        assert!(backend.close().is_ok());
    }

    #[tokio::test]
    async fn serial_write_error_disconnects() {
        let first = new_mock(vec![]);
        first.lock().unwrap().write_error = Some(ErrorKind::BrokenPipe);
        let second = new_mock(vec![]);
        let second_probe = Arc::clone(&second);
        let (opener, _) = scripted_opener(move |index| match index {
            0 => Ok(Arc::clone(&first)),
            _ => Ok(Arc::clone(&second)),
        });
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        assert!(matches!(backend.write(b"x"), Err(BackendError::Io(_))));
        assert!(matches!(next_event(&mut rx).await, BackendEvent::Disconnected(_)));
        assert_eq!(next_event(&mut rx).await, BackendEvent::Reconnected);

        backend.write(b"z").unwrap();
        assert_eq!(second_probe.lock().unwrap().written, b"z");
    }

    #[tokio::test]
    async fn serial_close_stops_within_wait() {
        let mock = new_mock(vec![]);
        let probe = Arc::clone(&mock);
        let (opener, _) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        /* close 返回前读线程已经发出 Exited(done 在 Exited 之后才断开)，所以这里不能再等，
         * 只有立即 try_recv 就拿到，才说明读线程在 CLOSE_WAIT_MS 内真的停了 */
        let started = Instant::now();
        backend.close().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "close took {:?}",
            started.elapsed()
        );
        assert_eq!(rx.try_recv(), Ok(BackendEvent::Exited(None)));
        assert_channel_closed(&mut rx).await;
        assert!(probe.lock().unwrap().dropped, "close must release the port");

        assert!(backend.close().is_ok());
        assert!(matches!(backend.write(b"x"), Err(BackendError::Io(_))));
    }

    #[tokio::test]
    async fn serial_drop_sends_exited() {
        let mock = new_mock(vec![]);
        let probe = Arc::clone(&mock);
        let (opener, _) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        drop(backend);
        assert_eq!(next_event(&mut rx).await, BackendEvent::Exited(None));
        assert_channel_closed(&mut rx).await;
        assert!(probe.lock().unwrap().dropped);
    }

    #[tokio::test]
    async fn serial_close_while_reconnecting() {
        let first = new_mock(vec![unplugged()]);
        let (opener, calls) = scripted_opener(move |index| match index {
            0 => Ok(Arc::clone(&first)),
            _ => missing(),
        });
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));
        assert!(matches!(next_event(&mut rx).await, BackendEvent::Disconnected(_)));

        /* 等第一次重开失败(opener 被调用 2 次)，再多等 100 ms，确保读线程正处在下一轮重连等待中。
         * 如果等待退化成一次 1 s 的睡眠，close 会在约 200 ms 超时返回，此时 Exited 还没发出，下面的 try_recv 会失败 */
        timeout(LIMIT, async {
            while calls.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("reconnect attempt did not happen");
        tokio::time::sleep(Duration::from_millis(100)).await;

        let started = Instant::now();
        backend.close().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "close took {:?}",
            started.elapsed()
        );
        assert_eq!(rx.try_recv(), Ok(BackendEvent::Exited(None)));
        assert_channel_closed(&mut rx).await;

        let after_close = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(RECONNECT_INTERVAL_MS + 500)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            after_close,
            "opener still called after close"
        );
    }

    /* 接收端消失后读线程要自行退出并释放串口，不能一直占着端口。
     * 预置足够多的读结果，保证无论接收端何时被丢弃，读线程都会遇到一次发送失败 */
    #[tokio::test]
    async fn serial_receiver_dropped_stops_quietly() {
        let mock = new_mock((0..50).map(|_| Ok(b"x".to_vec())).collect());
        let probe = Arc::clone(&mock);
        let (opener, _) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (tx, rx) = channel(8);
        let weak = tx.downgrade();
        let mut backend = SerialFactory::with_opener(opener)
            .open(&json!({ "port": "COM3" }), tx)
            .unwrap();
        drop(rx);

        timeout(LIMIT, async {
            while weak.upgrade().is_some() || !probe.lock().unwrap().dropped {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("reader still holds the sender or the port after the receiver was dropped");

        assert!(backend.close().is_ok());
    }

    /* 读线程每轮都会重新抢端口锁；没有让位机制时 write 可能长时间拿不到锁 */
    #[test]
    fn serial_write_not_starved_by_reader() {
        let mock = new_mock(vec![]);
        let probe = Arc::clone(&mock);
        let (opener, _) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (tx, _rx) = channel(8);
        let mut backend = SerialFactory::with_opener(opener)
            .open(&json!({ "port": "COM3" }), tx)
            .unwrap();

        let started = Instant::now();
        for _ in 0..20 {
            backend.write(b"a").unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "writes took {:?}",
            started.elapsed()
        );
        assert_eq!(probe.lock().unwrap().written.len(), 20);
    }

    /* flush 在 Windows 上是 FlushFileBuffers(不受超时约束)、Unix 上是 tcdrain(阻塞到发完)，
     * 流控卡住时会在端口锁内无限等待，所以 write 路径一次都不能调用它 */
    #[test]
    fn serial_write_without_flush() {
        let mock = new_mock(vec![]);
        let probe = Arc::clone(&mock);
        let (opener, _) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (tx, _rx) = channel(8);
        let mut backend = SerialFactory::with_opener(opener)
            .open(&json!({ "port": "COM3" }), tx)
            .unwrap();

        backend.write(b"hello").unwrap();
        backend.write(b"").unwrap();
        let state = probe.lock().unwrap();
        assert_eq!(state.written, b"hello");
        assert_eq!(state.flush_calls, 0, "write must not call flush");
    }

    /* 长数据慢速写入期间读线程不能停读：mock 每次只收 1 字节且每次耗时 20 ms，50 字节要约 1 s。
     * 如果 write 持锁写完整个缓冲区，读线程的数据要等到 write 返回之后才会变成 Output */
    #[tokio::test]
    async fn serial_write_interleaves_with_reads() {
        let mock = new_mock(vec![]);
        {
            let mut state = mock.lock().unwrap();
            state.write_limit = Some(1);
            state.write_delay = Duration::from_millis(20);
        }
        let probe = Arc::clone(&mock);
        let (opener, _) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        let write_done = Arc::new(AtomicBool::new(false));
        let writer = {
            let write_done = Arc::clone(&write_done);
            thread::spawn(move || {
                let result = backend.write(&[b'w'; 50]);
                write_done.store(true, Ordering::SeqCst);
                (backend, result)
            })
        };

        tokio::time::sleep(Duration::from_millis(150)).await;
        probe.lock().unwrap().reads.push_back(Ok(b"boot>".to_vec()));
        assert_eq!(next_event(&mut rx).await, BackendEvent::Output(b"boot>".to_vec()));
        assert!(
            !write_done.load(Ordering::SeqCst),
            "Output only arrived after the long write returned"
        );

        let (_backend, result) = writer.join().unwrap();
        assert_eq!(result, Ok(()));
        assert_eq!(probe.lock().unwrap().written.len(), 50);
    }

    /* write 连续 WRITE_STALL_MS 没有进展(Ok(0))时报错返回，但端口还在，不是断线；
     * 对端放行后同一个会话可以继续写 */
    #[tokio::test]
    async fn serial_write_stall_is_not_disconnect() {
        let mock = new_mock(vec![]);
        mock.lock().unwrap().write_zero = true;
        let probe = Arc::clone(&mock);
        let (opener, calls) = scripted_opener(move |_| Ok(Arc::clone(&mock)));
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        let started = Instant::now();
        let err = backend.write(b"abc").unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(&err, BackendError::Io(msg) if msg.contains("stalled")),
            "{err:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(WRITE_STALL_MS),
            "returned too early: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(5), "returned too late: {elapsed:?}");

        assert_eq!(
            rx.try_recv(),
            Err(TryRecvError::Empty),
            "a stalled write must not disconnect"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a stalled write must not reopen the port"
        );

        probe.lock().unwrap().write_zero = false;
        backend.write(b"abc").unwrap();
        assert_eq!(probe.lock().unwrap().written, b"abc");
    }

    /* 真正的写错误仍然是断线：write 返回 Io，随后恰好一个 Disconnected，重开失败期间没有别的事件 */
    #[tokio::test]
    async fn serial_write_error_still_disconnects() {
        let first = new_mock(vec![]);
        first.lock().unwrap().write_error = Some(ErrorKind::BrokenPipe);
        let (opener, _) = scripted_opener(move |index| match index {
            0 => Ok(Arc::clone(&first)),
            _ => missing(),
        });
        let (mut backend, mut rx) = open_serial(opener, json!({ "port": "COM3" }));

        assert!(matches!(backend.write(b"x"), Err(BackendError::Io(_))));
        assert!(matches!(next_event(&mut rx).await, BackendEvent::Disconnected(_)));
        assert!(
            timeout(Duration::from_millis(1500), rx.recv()).await.is_err(),
            "unexpected extra event after the single Disconnected"
        );
        assert_eq!(backend.write(b"y"), Err(BackendError::Io("disconnected".to_string())));
    }

    #[test]
    fn serial_open_errors_map_to_busy_and_io() {
        let busy_opener: Opener = Arc::new(|_: &SerialParams| Err(io::Error::from(ErrorKind::PermissionDenied)));
        let (tx, _rx) = channel(8);
        let err = SerialFactory::with_opener(busy_opener)
            .open(&json!({ "port": "COM3" }), tx)
            .err();
        assert_eq!(err, Some(BackendError::Busy("COM3".to_string())));

        let missing_opener: Opener = Arc::new(|_: &SerialParams| Err(io::Error::new(ErrorKind::NotFound, "gone")));
        let (tx, _rx) = channel(8);
        let err = SerialFactory::with_opener(missing_opener)
            .open(&json!({ "port": "COM3" }), tx)
            .err();
        assert_eq!(err, Some(BackendError::Io("open COM3: gone".to_string())));
    }

    #[test]
    fn describe_port_type_prefers_product() {
        use serialport::{SerialPortType, UsbPortInfo};
        let usb = |manufacturer: Option<&str>, product: Option<&str>| {
            SerialPortType::UsbPort(UsbPortInfo {
                vid: 1,
                pid: 2,
                serial_number: None,
                manufacturer: manufacturer.map(str::to_string),
                product: product.map(str::to_string),
            })
        };
        assert_eq!(
            describe_port_type(&usb(Some("FTDI"), Some("USB Serial"))),
            "USB Serial (FTDI)"
        );
        assert_eq!(describe_port_type(&usb(None, Some("USB Serial"))), "USB Serial");
        assert_eq!(describe_port_type(&usb(Some("FTDI"), None)), "FTDI");
        assert_eq!(describe_port_type(&usb(None, None)), "usb");
        assert_eq!(describe_port_type(&SerialPortType::PciPort), "pci");
        assert_eq!(describe_port_type(&SerialPortType::BluetoothPort), "bluetooth");
        assert_eq!(describe_port_type(&SerialPortType::Unknown), "unknown");
    }

    /* 唯一接触真实操作系统 API 的测试：只要求能返回，不对结果做假设 */
    #[test]
    fn list_ports_does_not_panic() {
        let _ = list_ports();
    }
}
